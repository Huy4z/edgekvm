//! Linux `evdev` 兜底捕获器：按设备分流捕获/本地回注，并保留底层逃生热键。
//!
//! 逃生热键（`LeftCtrl + LeftAlt + Backspace`）语义（ADR-0003）：
//! - 任何物理键盘设备检测到三键组合时，通过 `control_tx` 串行递增全局 `escape_gen` 并归零掩码，
//!   通知**全部**设备（含独立鼠标）立刻解除 `EVIOCGRAB` 并松开虚拟设备已按键；
//! - `escape_gen` 与普通 `mask_seq` 分离：后到的 `SetMask(NONE)` 不会覆盖未处理的 `escape_gen`；
//! - 每台设备实际完成释放（或失败超限后关闭设备释放 fd）并更新确认代次后，上层调用
//!   [`EdgeInputCapture::reset_after_escape`] 才允许重新抓取；
//! - 按 `escape_gen` 丢弃逃生前积压的旧输入；触发组合的最后一击被消费且不残留吞键标记。

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use evdev::InputEvent as RawEvdevEvent;
use kvm_event::InputEvent;
use kvm_layout::ScreenId;
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::capture_task::run_device_task;
use super::discovery::{DeviceInfo, open_devices};
use super::injector::UinputDevices;
use crate::{CaptureCapabilities, CaptureEvent, EdgeInputCapture, EdgePortalSegment, GrabMask, PlatformError};

const EVENT_QUEUE: usize = 2048;

/// 主捕获器向所有设备任务发布的控制快照：`escape_gen` 与 `mask_seq` 在同一临界区更新且互不覆盖。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ControlSnapshot {
    pub mask: GrabMask,
    pub mask_seq: u64,
    pub escape_gen: u64,
}

/// 携带逃生代次的事件；消费方据此丢弃逃生前积压的旧输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaggedEvent {
    pub(crate) generation: u64,
    pub(crate) event: CaptureEvent,
}

/// 每台设备任务的释放确认状态：所有存活设备都确认完成当前 `escape_gen` 释放后才允许重新抓取。
#[derive(Debug, Default)]
pub(crate) struct DeviceReleaseState {
    acked_escape_gen: AtomicU64,
    exited: AtomicBool,
}

impl DeviceReleaseState {
    pub(crate) fn ack_escape(&self, generation: u64) {
        self.acked_escape_gen.fetch_max(generation, Ordering::SeqCst);
    }

    pub(crate) fn mark_exited(&self) {
        self.exited.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_released_for(&self, generation: u64) -> bool {
        self.exited.load(Ordering::SeqCst) || self.acked_escape_gen.load(Ordering::SeqCst) >= generation
    }
}

pub(crate) fn all_devices_released(states: &[Arc<DeviceReleaseState>], generation: u64) -> bool {
    states.iter().all(|s| s.is_released_for(generation))
}

/// 可控设备 ioctl + 事件流抽象（生产用 `evdev::EventStream`，单测用可控替身）。
pub(crate) trait CaptureDeviceStream: Send + 'static {
    type Error: std::fmt::Debug + Send;
    fn next_raw_event(&mut self) -> impl Future<Output = Result<RawEvdevEvent, Self::Error>> + Send;
    fn grab(&mut self) -> Result<(), Self::Error>;
    fn ungrab(&mut self) -> Result<(), Self::Error>;
}

impl CaptureDeviceStream for evdev::EventStream {
    type Error = std::io::Error;

    async fn next_raw_event(&mut self) -> Result<RawEvdevEvent, std::io::Error> {
        self.next_event().await
    }

    fn grab(&mut self) -> Result<(), std::io::Error> {
        self.device_mut().grab()
    }

    fn ungrab(&mut self) -> Result<(), std::io::Error> {
        self.device_mut().ungrab()
    }
}

/// 本地回注虚拟设备抽象（生产用 `UinputDevices`，单测用可控替身覆盖写入/松键失败）。
pub(crate) trait LocalReinjector: Send + 'static {
    fn emit(&mut self, event: InputEvent) -> Result<(), PlatformError>;
    fn release_held(&mut self, keys: &[u16], buttons: &[u16]) -> Result<(), PlatformError>;
}

impl LocalReinjector for UinputDevices {
    fn emit(&mut self, event: InputEvent) -> Result<(), PlatformError> {
        UinputDevices::emit(self, event)
    }

    fn release_held(&mut self, keys: &[u16], buttons: &[u16]) -> Result<(), PlatformError> {
        UinputDevices::release_held(self, keys, buttons)
    }
}

pub(crate) trait ReinjectorFactory: Send + 'static {
    type Device: LocalReinjector;
    fn open(&mut self) -> Result<Self::Device, PlatformError>;
}

pub(crate) struct UinputFactory;

impl ReinjectorFactory for UinputFactory {
    type Device = UinputDevices;
    fn open(&mut self) -> Result<UinputDevices, PlatformError> {
        UinputDevices::open()
    }
}

/// Linux `evdev` 捕获器：为每个物理键鼠设备启动一个非阻塞读取任务。
pub struct LinuxFallbackCapture {
    rx: mpsc::Receiver<TaggedEvent>,
    control_tx: watch::Sender<ControlSnapshot>,
    escape_rx: watch::Receiver<u64>,
    ack_escape_gen: u64,
    released_gen: Arc<AtomicU64>,
    device_states: Arc<[Arc<DeviceReleaseState>]>,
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
        let mut specs = Vec::with_capacity(opened.len());
        let mut devices = Vec::with_capacity(opened.len());
        for (info, dev) in opened {
            let stream = dev.into_event_stream()?;
            let label = format!("{} ({})", info.name, info.path.display());
            info!(device = %label, keyboard = info.is_keyboard, mouse = info.is_mouse, "attached input device");
            specs.push((label, info.is_keyboard, info.is_mouse, stream, UinputFactory));
            devices.push(info);
        }
        Ok(Self::from_streams(specs, devices, EVENT_QUEUE))
    }

    pub(crate) fn from_streams<D, F>(
        specs: Vec<(String, bool, bool, D, F)>,
        devices: Vec<DeviceInfo>,
        queue_capacity: usize,
    ) -> Self
    where
        D: CaptureDeviceStream,
        F: ReinjectorFactory,
    {
        let (tx, rx) = mpsc::channel(queue_capacity.max(1));
        let initial = ControlSnapshot { mask: GrabMask::NONE, mask_seq: 0, escape_gen: 0 };
        let (control_tx, _control_rx) = watch::channel(initial);
        let (escape_tx, escape_rx) = watch::channel(0u64);
        let released_gen = Arc::new(AtomicU64::new(0));
        let release_notify = Arc::new(Notify::new());
        let state_vec: Vec<Arc<DeviceReleaseState>> =
            (0..specs.len()).map(|_| Arc::new(DeviceReleaseState::default())).collect();
        let device_states: Arc<[Arc<DeviceReleaseState>]> = Arc::from(state_vec);
        let mut tasks = Vec::with_capacity(specs.len());
        for ((label, is_keyboard, is_mouse, stream, factory), state) in
            specs.into_iter().zip(device_states.iter().cloned())
        {
            let control_rx = control_tx.subscribe();
            tasks.push(tokio::spawn(run_device_task(
                label,
                is_keyboard,
                is_mouse,
                stream,
                factory,
                tx.clone(),
                control_tx.clone(),
                control_rx,
                escape_tx.clone(),
                state,
                device_states.clone(),
                release_notify.clone(),
            )));
        }
        Self { rx, control_tx, escape_rx, ack_escape_gen: 0, released_gen, device_states, tasks, devices }
    }

    pub fn devices(&self) -> &[DeviceInfo] {
        &self.devices
    }

    pub fn current_escape_gen(&self) -> u64 {
        self.control_tx.borrow().escape_gen
    }

    /// 触发逃生热键且尚未由上层复位时返回 `true`。
    pub fn emergency_triggered(&self) -> bool {
        self.current_escape_gen() > self.released_gen.load(Ordering::SeqCst)
    }

    /// 所有存活设备均已完成 `generation` 对应的抓取与虚拟键释放时返回 `true`。
    pub fn all_devices_released(&self, generation: u64) -> bool {
        all_devices_released(&self.device_states, generation)
    }

    fn publish_mask(&self, mask: GrabMask) {
        self.control_tx.send_modify(|snap| {
            snap.mask_seq = snap.mask_seq.wrapping_add(1);
            snap.mask = mask;
        });
    }
}

impl EdgeInputCapture for LinuxFallbackCapture {
    async fn next_event(&mut self) -> Result<CaptureEvent, PlatformError> {
        let latest = *self.escape_rx.borrow_and_update();
        if latest > self.ack_escape_gen {
            self.ack_escape_gen = latest;
            return Ok(CaptureEvent::EscapeHotkeyTriggered);
        }
        loop {
            tokio::select! {
                biased;
                changed = self.escape_rx.changed() => {
                    if changed.is_err() {
                        return Err(PlatformError::Closed);
                    }
                    let g = *self.escape_rx.borrow_and_update();
                    if g > self.ack_escape_gen {
                        self.ack_escape_gen = g;
                        return Ok(CaptureEvent::EscapeHotkeyTriggered);
                    }
                }
                ev = self.rx.recv() => {
                    let Some(tagged) = ev else { return Err(PlatformError::Closed); };
                    let latest = *self.escape_rx.borrow_and_update();
                    if latest > self.ack_escape_gen {
                        self.ack_escape_gen = latest;
                        return Ok(CaptureEvent::EscapeHotkeyTriggered);
                    }
                    if tagged.generation < self.ack_escape_gen {
                        continue;
                    }
                    return Ok(tagged.event);
                }
            }
        }
    }

    fn set_grab_mask(&mut self, mask: GrabMask) -> Result<(), PlatformError> {
        if mask.is_any() && self.emergency_triggered() {
            warn!(escape_gen = self.current_escape_gen(), "refusing to grab until escape reset is acknowledged");
            return Err(PlatformError::Backpressure);
        }
        // 上层复位后即保留目标掩码到 `control_tx`：若仍有设备在重试 `ungrab`，
        // 各设备任务会暂缓 `grab()`，待全部设备完成释放后自动应用，不再永久丢失抓取请求。
        self.publish_mask(mask);
        Ok(())
    }

    fn reset_after_escape(&mut self) {
        self.released_gen.fetch_max(self.ack_escape_gen, Ordering::SeqCst);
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
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[cfg(test)]
#[path = "linux_capture_tests.rs"]
mod tests;
