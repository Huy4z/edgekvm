//! Linux `evdev` 兜底捕获器：按设备分流捕获/本地回注，并保留底层逃生热键。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use evdev::EventType;
use kvm_layout::ScreenId;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use super::discovery::{DeviceInfo, open_devices};
use super::injector::UinputDevices;
use super::router::{DeviceRoutePlan, EscapeHotkeyDetector, RouteDecision};
use super::translator::EvdevTranslator;
use crate::{CaptureCapabilities, CaptureEvent, EdgeInputCapture, EdgePortalSegment, GrabMask, PlatformError};

const EVENT_QUEUE: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrabCmd {
    SetMask(GrabMask),
    EmergencyStop,
}

/// Linux `evdev` 捕获器：为每个物理键鼠设备启动一个非阻塞读取任务。
pub struct LinuxFallbackCapture {
    rx: mpsc::Receiver<CaptureEvent>,
    grab_tx: watch::Sender<GrabCmd>,
    emergency_triggered: Arc<AtomicBool>,
    tasks: Vec<JoinHandle<()>>,
    devices: Vec<DeviceInfo>,
}

impl LinuxFallbackCapture {
    /// 兜底路径支持鼠标/键盘独立掩码（复合设备分流回注），但不支持 OS 共享边触发区。
    pub const CAPABILITIES: CaptureCapabilities =
        CaptureCapabilities { independent_pointer_keyboard_grab: true, edge_portal_capture: false };

    /// 打开指定设备路径；若 `only_paths` 为空则自动发现全部物理键鼠。
    pub fn open(only_paths: &[PathBuf]) -> Result<Self, PlatformError> {
        let opened = open_devices(only_paths)?;
        let (tx, rx) = mpsc::channel(EVENT_QUEUE);
        let (grab_tx, grab_rx) = watch::channel(GrabCmd::SetMask(GrabMask::NONE));
        let emergency_triggered = Arc::new(AtomicBool::new(false));
        let mut tasks = Vec::with_capacity(opened.len());
        let mut devices = Vec::with_capacity(opened.len());

        for (info, dev) in opened {
            let stream = dev.into_event_stream()?;
            let dev_tx = tx.clone();
            let dev_grab_rx = grab_rx.clone();
            let dev_grab_tx = grab_tx.clone();
            let emergency = emergency_triggered.clone();
            let label = format!("{} ({})", info.name, info.path.display());
            let is_keyboard = info.is_keyboard;
            let is_mouse = info.is_mouse;

            info!(device = %label, keyboard = is_keyboard, mouse = is_mouse, "attached input device");
            devices.push(info);

            tasks.push(tokio::spawn(run_device_task(
                label,
                is_keyboard,
                is_mouse,
                stream,
                dev_tx,
                dev_grab_rx,
                dev_grab_tx,
                emergency,
            )));
        }

        Ok(Self { rx, grab_tx, emergency_triggered, tasks, devices })
    }

    pub fn devices(&self) -> &[DeviceInfo] {
        &self.devices
    }

    /// 如果触发了硬编码紧急逃生热键，返回 `true`。
    pub fn emergency_triggered(&self) -> bool {
        self.emergency_triggered.load(Ordering::SeqCst)
    }
}

impl EdgeInputCapture for LinuxFallbackCapture {
    async fn next_event(&mut self) -> Result<CaptureEvent, PlatformError> {
        self.rx.recv().await.ok_or(PlatformError::Closed)
    }

    fn set_grab_mask(&mut self, mask: GrabMask) -> Result<(), PlatformError> {
        if mask.is_any() && self.emergency_triggered() {
            warn!("refusing to grab after emergency escape was triggered");
            return Ok(());
        }
        let _ = self.grab_tx.send(GrabCmd::SetMask(mask));
        Ok(())
    }

    fn update_edge_portals(&mut self, _segments: &[EdgePortalSegment]) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("Linux evdev fallback cannot register OS edge portals"))
    }

    fn release_to_local(&mut self, _screen_id: &ScreenId, _x: i32, _y: i32) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("Linux evdev fallback cannot warp pointer to local screen"))
    }

    fn capabilities(&self) -> CaptureCapabilities {
        Self::CAPABILITIES
    }
}

impl Drop for LinuxFallbackCapture {
    fn drop(&mut self) {
        let _ = self.grab_tx.send(GrabCmd::SetMask(GrabMask::NONE));
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_device_task(
    label: String,
    is_keyboard: bool,
    is_mouse: bool,
    mut stream: evdev::EventStream,
    tx: mpsc::Sender<CaptureEvent>,
    mut grab_rx: watch::Receiver<GrabCmd>,
    grab_tx: watch::Sender<GrabCmd>,
    emergency: Arc<AtomicBool>,
) {
    let mut translator = EvdevTranslator::new();
    let mut batch = Vec::with_capacity(8);
    let mut escape = EscapeHotkeyDetector::new();
    let mut plan = DeviceRoutePlan::for_device(is_keyboard, is_mouse, GrabMask::NONE);
    let mut is_grabbed = false;
    let mut reinjector: Option<UinputDevices> = None;
    let mut reinject_open_failed = false;

    loop {
        tokio::select! {
            ev = stream.next_event() => {
                let raw = match ev {
                    Ok(raw) => raw,
                    Err(e) => {
                        warn!(device = %label, error = %e, "input device read error (unplugged?)");
                        break;
                    }
                };

                // 底层逃生检测：独立于上层状态机，三键组合必须在设备读取层直接生效。
                if raw.event_type() == EventType::KEY {
                    let pressed = match raw.value() {
                        0 => Some(false),
                        1 => Some(true),
                        _ => None,
                    };
                    if let Some(pressed) = pressed {
                        let triggered = escape.on_key(raw.code(), pressed);
                        if triggered && is_grabbed {
                            warn!(device = %label, "EMERGENCY ESCAPE (LeftCtrl+LeftAlt+Backspace): releasing all grabs");
                            emergency.store(true, Ordering::SeqCst);
                            let _ = stream.device_mut().ungrab();
                            let _ = grab_tx.send(GrabCmd::EmergencyStop);
                            let _ = tx.try_send(CaptureEvent::EscapeHotkeyTriggered);
                            return;
                        }
                    }
                }

                batch.clear();
                translator.push(raw, &mut batch);
                for event in batch.drain(..) {
                    match plan.decide(&event) {
                        RouteDecision::Emit => match tx.try_send(CaptureEvent::Input(event)) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                debug!(device = %label, "capture event queue full, dropping event");
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => return,
                        },
                        RouteDecision::ReinjectLocal => {
                            if reinjector.is_none() && !reinject_open_failed {
                                match UinputDevices::open() {
                                    Ok(devices) => reinjector = Some(devices),
                                    Err(e) => {
                                        reinject_open_failed = true;
                                        warn!(
                                            device = %label,
                                            error = %e,
                                            "failed to open uinput for local modality re-injection"
                                        );
                                    }
                                }
                            }
                            if let Some(devices) = reinjector.as_mut()
                                && let Err(e) = devices.emit(event)
                            {
                                warn!(
                                    device = %label,
                                    error = %e,
                                    "failed to re-inject ungrabbed modality locally"
                                );
                            }
                        }
                        RouteDecision::Drop => {}
                    }
                }
            }
            changed = grab_rx.changed() => {
                let cmd = match changed {
                    Ok(()) => *grab_rx.borrow_and_update(),
                    Err(_) => GrabCmd::EmergencyStop,
                };
                match cmd {
                    GrabCmd::EmergencyStop => {
                        if is_grabbed {
                            let _ = stream.device_mut().ungrab();
                        }
                        return;
                    }
                    GrabCmd::SetMask(mask) => {
                        let new_plan = DeviceRoutePlan::for_device(is_keyboard, is_mouse, mask);
                        let want = new_plan.grab_device;
                        if want != is_grabbed {
                            let res = if want {
                                stream.device_mut().grab()
                            } else {
                                stream.device_mut().ungrab()
                            };
                            match res {
                                Ok(()) => {
                                    is_grabbed = want;
                                    plan = new_plan;
                                    debug!(
                                        device = %label,
                                        grabbed = want,
                                        pointer = mask.pointer,
                                        keyboard = mask.keyboard,
                                        "updated EVIOCGRAB"
                                    );
                                }
                                Err(e) => {
                                    warn!(device = %label, want, error = %e, "EVIOCGRAB ioctl failed");
                                    let fallback = if is_grabbed { GrabMask::BOTH } else { GrabMask::NONE };
                                    plan = DeviceRoutePlan::for_device(is_keyboard, is_mouse, fallback);
                                }
                            }
                        } else {
                            plan = new_plan;
                        }
                    }
                }
            }
        }
    }

    if is_grabbed {
        let _ = stream.device_mut().ungrab();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CaptureCapabilities;

    #[test]
    fn fallback_capture_capabilities_mark_limitations() {
        assert_eq!(
            LinuxFallbackCapture::CAPABILITIES,
            CaptureCapabilities { independent_pointer_keyboard_grab: true, edge_portal_capture: false }
        );
    }
}
