//! Linux 平台实现：`evdev`（捕获 + `EVIOCGRAB` 独占抓取）+ `uinput`（虚拟设备注入）。
//!
//! 关键工程细节：
//! 1. **防自捕获回环**：虚拟设备统一以 `"EdgeKVM "` 命名，扫描 `/dev/input/event*` 时跳过该前缀。
//! 2. **相对位移合并**：内核把一次鼠标斜向移动拆成 `REL_X`、`REL_Y`、`SYN_REPORT` 三条事件；
//!    翻译器攒到 `SYN_REPORT` 再合并成一帧 `MouseMotion { dx, dy }`，直接省掉一半网络包。
//! 3. **过滤长按连发**：`EV_KEY` 的 `value == 2`（repeat）直接忽略，由接收端桌面环境自己做连发。
//! 4. **硬编码逃生热键**：在最底层的设备读取任务里直接监听 `LeftCtrl + LeftAlt + Backspace`，
//!    即使上层状态机或网络卡死也能立刻 `ungrab` 归还本机控制权。

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, Device, EventType, InputEvent as RawEvent, KeyCode, RelativeAxisCode, SynchronizationCode};
use kvm_event::keycode::{KEY_BACKSPACE, KEY_LEFTALT, KEY_LEFTCTRL};
use kvm_event::{InputEvent, ScrollAxis};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::{InputCapture, InputEmulation, PlatformError};

pub const VIRTUAL_PREFIX: &str = "EdgeKVM ";
pub const VIRTUAL_KBD_NAME: &str = "EdgeKVM Virtual Keyboard";
pub const VIRTUAL_MOUSE_NAME: &str = "EdgeKVM Virtual Mouse";

/// 紧急逃生热键：LeftCtrl + LeftAlt + Backspace。
/// 在设备读取层直接触发，不依赖上层事件循环。
const EMERGENCY_KEYS: [u16; 3] = [KEY_LEFTCTRL, KEY_LEFTALT, KEY_BACKSPACE];

const INPUT_GROUP_HINT: &str =
    "run `sudo usermod -aG input $USER` (then re-login or `newgrp input`), or run with `sudo` for a quick test";
const UINPUT_HINT: &str =
    "ensure `/dev/uinput` is readable/writable (e.g. udev rule `KERNEL==\"uinput\", GROUP=\"input\", MODE=\"0660\"` or `sudo`)";

const EVENT_QUEUE: usize = 2048;

/// 探测到的单个输入设备摘要（用于 `edgekvm check` 展示与过滤）。
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub path: PathBuf,
    pub name: String,
    pub is_keyboard: bool,
    pub is_mouse: bool,
}

/// 环境自检结果：权限状态 + 可用设备列表。
#[derive(Debug)]
pub struct EnvironmentCheck {
    pub uinput_ok: bool,
    pub uinput_error: Option<String>,
    pub event_nodes_total: usize,
    pub event_nodes_denied: usize,
    pub devices: Vec<DeviceInfo>,
}

/// 判断一个 evdev 设备是否属于真正的键盘（排除仅带 Power/Volume 键的杂项设备）。
fn is_real_keyboard(dev: &Device) -> bool {
    let Some(keys) = dev.supported_keys() else {
        return false;
    };
    keys.contains(KeyCode::KEY_A)
        && keys.contains(KeyCode::KEY_Z)
        && keys.contains(KeyCode::KEY_ENTER)
        && keys.contains(KeyCode::KEY_SPACE)
}

/// 判断一个 evdev 设备是否属于相对坐标鼠标（具备 X/Y 相对轴与左键）。
fn is_real_mouse(dev: &Device) -> bool {
    let has_rel = dev.supported_relative_axes().is_some_and(|axes| {
        axes.contains(RelativeAxisCode::REL_X) && axes.contains(RelativeAxisCode::REL_Y)
    });
    let has_btn = dev.supported_keys().is_some_and(|keys| keys.contains(KeyCode::BTN_LEFT));
    has_rel && has_btn
}

fn is_our_virtual_device(dev: &Device) -> bool {
    dev.name().is_some_and(|n| n.starts_with(VIRTUAL_PREFIX))
}

/// 检查 `/dev/uinput` 与 `/dev/input/event*` 权限并枚举可用键鼠。
pub fn check_environment() -> EnvironmentCheck {
    let (uinput_ok, uinput_error) = match std::fs::OpenOptions::new().read(true).write(true).open("/dev/uinput") {
        Ok(_) => (true, None),
        Err(e) => (false, Some(e.to_string())),
    };

    let mut event_nodes_total = 0;
    let mut event_nodes_denied = 0;
    let mut devices = Vec::new();

    if let Ok(entries) = std::fs::read_dir("/dev/input") {
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|s| s.starts_with("event"))
            })
            .collect();
        paths.sort();

        for path in paths {
            event_nodes_total += 1;
            match Device::open(&path) {
                Ok(dev) => {
                    if is_our_virtual_device(&dev) {
                        continue;
                    }
                    let is_keyboard = is_real_keyboard(&dev);
                    let is_mouse = is_real_mouse(&dev);
                    if is_keyboard || is_mouse {
                        let name = dev.name().unwrap_or("<unnamed>").to_string();
                        devices.push(DeviceInfo { path, name, is_keyboard, is_mouse });
                    }
                }
                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                    event_nodes_denied += 1;
                }
                Err(_) => {}
            }
        }
    }

    EnvironmentCheck {
        uinput_ok,
        uinput_error,
        event_nodes_total,
        event_nodes_denied,
        devices,
    }
}

/// 把原始 `evdev` 事件流翻译为规范化 [`InputEvent`]（纯逻辑，可直接单测）。
#[derive(Debug, Default)]
pub struct EvdevTranslator {
    pending_dx: i32,
    pending_dy: i32,
}

impl EvdevTranslator {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一条内核事件，把产出的 0..N 个规范化事件追加到 `out`。
    pub fn push(&mut self, ev: RawEvent, out: &mut Vec<InputEvent>) {
        match ev.event_type() {
            EventType::RELATIVE => {
                let code = RelativeAxisCode(ev.code());
                let val = ev.value();
                match code {
                    RelativeAxisCode::REL_X => self.pending_dx = self.pending_dx.saturating_add(val),
                    RelativeAxisCode::REL_Y => self.pending_dy = self.pending_dy.saturating_add(val),
                    RelativeAxisCode::REL_WHEEL if val != 0 => {
                        out.push(InputEvent::MouseScroll {
                            axis: ScrollAxis::Vertical,
                            value: clamp_i16(val),
                        });
                    }
                    RelativeAxisCode::REL_HWHEEL if val != 0 => {
                        out.push(InputEvent::MouseScroll {
                            axis: ScrollAxis::Horizontal,
                            value: clamp_i16(val),
                        });
                    }
                    _ => {}
                }
            }
            EventType::SYNCHRONIZATION if ev.code() == SynchronizationCode::SYN_REPORT.0 => {
                if self.pending_dx != 0 || self.pending_dy != 0 {
                    out.push(InputEvent::MouseMotion {
                        dx: clamp_i16(self.pending_dx),
                        dy: clamp_i16(self.pending_dy),
                    });
                    self.pending_dx = 0;
                    self.pending_dy = 0;
                }
            }
            EventType::KEY => {
                // value: 0 = 抬起, 1 = 按下, 2 = 长按自动连发（丢弃，由接收端系统生成）
                let pressed = match ev.value() {
                    0 => false,
                    1 => true,
                    _ => return,
                };
                let code = ev.code();
                if (0x110..=0x117).contains(&code) {
                    out.push(InputEvent::MouseButton { button: code, pressed });
                } else if (1..=248).contains(&code) {
                    out.push(InputEvent::Key { code, pressed });
                }
            }
            _ => {}
        }
    }
}

fn clamp_i16(v: i32) -> i16 {
    v.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrabCmd {
    Ungrab,
    Grab,
    EmergencyStop,
}

/// Linux `evdev` 捕获器：为每个物理键鼠设备启动一个非阻塞 `AsyncFd` 读取任务。
pub struct LinuxCapture {
    rx: mpsc::Receiver<InputEvent>,
    grab_tx: watch::Sender<GrabCmd>,
    emergency_triggered: Arc<AtomicBool>,
    tasks: Vec<JoinHandle<()>>,
    devices: Vec<DeviceInfo>,
}

impl LinuxCapture {
    /// 打开指定设备路径；若 `only_paths` 为空则自动发现全部物理键鼠。
    pub fn open(only_paths: &[PathBuf]) -> Result<Self, PlatformError> {
        let opened = open_devices(only_paths)?;
        let (tx, rx) = mpsc::channel(EVENT_QUEUE);
        let (grab_tx, grab_rx) = watch::channel(GrabCmd::Ungrab);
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

            info!(device = %label, keyboard = info.is_keyboard, mouse = info.is_mouse, "attached input device");
            devices.push(info);

            tasks.push(tokio::spawn(run_device_task(
                label,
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

impl InputCapture for LinuxCapture {
    async fn next_event(&mut self) -> Result<InputEvent, PlatformError> {
        self.rx.recv().await.ok_or(PlatformError::Closed)
    }

    fn set_grab(&mut self, grab: bool) -> Result<(), PlatformError> {
        if grab && self.emergency_triggered() {
            warn!("refusing to grab after emergency escape was triggered");
            return Ok(());
        }
        let cmd = if grab { GrabCmd::Grab } else { GrabCmd::Ungrab };
        let _ = self.grab_tx.send(cmd);
        Ok(())
    }
}

impl Drop for LinuxCapture {
    fn drop(&mut self) {
        let _ = self.grab_tx.send(GrabCmd::Ungrab);
        for t in &self.tasks {
            t.abort();
        }
    }
}

async fn run_device_task(
    label: String,
    mut stream: evdev::EventStream,
    tx: mpsc::Sender<InputEvent>,
    mut grab_rx: watch::Receiver<GrabCmd>,
    grab_tx: watch::Sender<GrabCmd>,
    emergency: Arc<AtomicBool>,
) {
    let mut translator = EvdevTranslator::new();
    let mut batch = Vec::with_capacity(4);
    let mut held_keys: HashSet<u16> = HashSet::new();
    let mut is_grabbed = false;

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

                // 底层逃生检测：独立于上层状态机
                if raw.event_type() == EventType::KEY {
                    match raw.value() {
                        1 => {
                            held_keys.insert(raw.code());
                            if is_grabbed && EMERGENCY_KEYS.iter().all(|k| held_keys.contains(k)) {
                                warn!(device = %label, "EMERGENCY ESCAPE (LeftCtrl+LeftAlt+Backspace): releasing all grabs");
                                emergency.store(true, Ordering::SeqCst);
                                let _ = stream.device_mut().ungrab();
                                let _ = grab_tx.send(GrabCmd::EmergencyStop);
                                return;
                            }
                        }
                        0 => {
                            held_keys.remove(&raw.code());
                        }
                        _ => {}
                    }
                }

                batch.clear();
                translator.push(raw, &mut batch);
                for event in batch.drain(..) {
                    match tx.try_send(event) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            debug!(device = %label, "capture event queue full, dropping event");
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            break;
                        }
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
                    GrabCmd::Grab | GrabCmd::Ungrab => {
                        let want = cmd == GrabCmd::Grab;
                        if want != is_grabbed {
                            let res = if want {
                                stream.device_mut().grab()
                            } else {
                                stream.device_mut().ungrab()
                            };
                            match res {
                                Ok(()) => {
                                    is_grabbed = want;
                                    debug!(device = %label, grabbed = want, "updated EVIOCGRAB");
                                }
                                Err(e) => {
                                    warn!(device = %label, want, error = %e, "EVIOCGRAB ioctl failed");
                                }
                            }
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

fn open_devices(only_paths: &[PathBuf]) -> Result<Vec<(DeviceInfo, Device)>, PlatformError> {
    if !only_paths.is_empty() {
        let mut out = Vec::with_capacity(only_paths.len());
        for path in only_paths {
            let dev = open_single(path)?;
            let name = dev.name().unwrap_or("<unnamed>").to_string();
            let info = DeviceInfo {
                path: path.clone(),
                name,
                is_keyboard: is_real_keyboard(&dev),
                is_mouse: is_real_mouse(&dev),
            };
            out.push((info, dev));
        }
        return Ok(out);
    }

    let mut paths: Vec<PathBuf> = std::fs::read_dir("/dev/input")?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|s| s.starts_with("event"))
        })
        .collect();
    paths.sort();

    let mut out = Vec::new();
    let mut denied_any = false;
    for path in paths {
        match Device::open(&path) {
            Ok(dev) => {
                if is_our_virtual_device(&dev) {
                    continue;
                }
                let is_keyboard = is_real_keyboard(&dev);
                let is_mouse = is_real_mouse(&dev);
                if is_keyboard || is_mouse {
                    let name = dev.name().unwrap_or("<unnamed>").to_string();
                    out.push((DeviceInfo { path, name, is_keyboard, is_mouse }, dev));
                }
            }
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                denied_any = true;
            }
            Err(_) => {}
        }
    }

    if out.is_empty() {
        if denied_any {
            return Err(PlatformError::PermissionDenied {
                path: "/dev/input/event*".into(),
                hint: INPUT_GROUP_HINT,
            });
        }
        return Err(PlatformError::NoDevices);
    }
    Ok(out)
}

fn open_single(path: &Path) -> Result<Device, PlatformError> {
    Device::open(path).map_err(|e| match e.kind() {
        ErrorKind::PermissionDenied => PlatformError::PermissionDenied {
            path: path.display().to_string(),
            hint: INPUT_GROUP_HINT,
        },
        _ => PlatformError::Io(e),
    })
}

/// Linux `uinput` 注入器：拆成虚拟键盘和虚拟鼠标两个设备，便于 `libinput` 分别应用键位和指针加速。
pub struct LinuxEmulation {
    keyboard: VirtualDevice,
    mouse: VirtualDevice,
}

impl LinuxEmulation {
    pub fn open() -> Result<Self, PlatformError> {
        let mut keys = AttributeSet::<KeyCode>::new();
        for code in 1..=248u16 {
            keys.insert(KeyCode(code));
        }
        let keyboard = VirtualDevice::builder()
            .map_err(map_uinput_err)?
            .name(VIRTUAL_KBD_NAME)
            .with_keys(&keys)
            .map_err(map_uinput_err)?
            .build()
            .map_err(map_uinput_err)?;

        let mut buttons = AttributeSet::<KeyCode>::new();
        for code in 0x110..=0x117u16 {
            buttons.insert(KeyCode(code));
        }
        let mut axes = AttributeSet::<RelativeAxisCode>::new();
        axes.insert(RelativeAxisCode::REL_X);
        axes.insert(RelativeAxisCode::REL_Y);
        axes.insert(RelativeAxisCode::REL_WHEEL);
        axes.insert(RelativeAxisCode::REL_HWHEEL);

        let mouse = VirtualDevice::builder()
            .map_err(map_uinput_err)?
            .name(VIRTUAL_MOUSE_NAME)
            .with_keys(&buttons)
            .map_err(map_uinput_err)?
            .with_relative_axes(&axes)
            .map_err(map_uinput_err)?
            .build()
            .map_err(map_uinput_err)?;

        info!("created uinput virtual keyboard and mouse");
        Ok(Self { keyboard, mouse })
    }
}

fn map_uinput_err(e: std::io::Error) -> PlatformError {
    if e.kind() == ErrorKind::PermissionDenied {
        PlatformError::PermissionDenied {
            path: "/dev/uinput".into(),
            hint: UINPUT_HINT,
        }
    } else {
        PlatformError::Io(e)
    }
}

impl InputEmulation for LinuxEmulation {
    fn inject(&mut self, event: InputEvent) -> Result<(), PlatformError> {
        match event {
            InputEvent::MouseMotion { dx, dy } => {
                let mut evs = [RawEvent::new(0, 0, 0); 2];
                let mut n = 0;
                if dx != 0 {
                    evs[n] = RawEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_X.0, dx as i32);
                    n += 1;
                }
                if dy != 0 {
                    evs[n] = RawEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_Y.0, dy as i32);
                    n += 1;
                }
                if n > 0 {
                    self.mouse.emit(&evs[..n])?;
                }
            }
            InputEvent::MouseButton { button, pressed } => {
                if (0x110..=0x117).contains(&button) {
                    self.mouse.emit(&[RawEvent::new(EventType::KEY.0, button, pressed as i32)])?;
                }
            }
            InputEvent::MouseScroll { axis, value } => {
                if value != 0 {
                    let code = match axis {
                        ScrollAxis::Vertical => RelativeAxisCode::REL_WHEEL.0,
                        ScrollAxis::Horizontal => RelativeAxisCode::REL_HWHEEL.0,
                    };
                    self.mouse.emit(&[RawEvent::new(EventType::RELATIVE.0, code, value as i32)])?;
                }
            }
            InputEvent::Key { code, pressed } => {
                if (1..=248).contains(&code) {
                    self.keyboard.emit(&[RawEvent::new(EventType::KEY.0, code, pressed as i32)])?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_event::keycode::{BTN_LEFT, KEY_A};

    #[test]
    fn coalesces_rel_xy_on_syn_report() {
        let mut t = EvdevTranslator::new();
        let mut out = Vec::new();
        t.push(RawEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_X.0, 4), &mut out);
        t.push(RawEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_Y.0, -7), &mut out);
        assert!(out.is_empty(), "must wait for SYN_REPORT");
        t.push(RawEvent::new(EventType::SYNCHRONIZATION.0, SynchronizationCode::SYN_REPORT.0, 0), &mut out);
        assert_eq!(out, vec![InputEvent::MouseMotion { dx: 4, dy: -7 }]);

        // 连续 SYN_REPORT 不应重复发出 0 位移
        out.clear();
        t.push(RawEvent::new(EventType::SYNCHRONIZATION.0, SynchronizationCode::SYN_REPORT.0, 0), &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn clamps_extreme_relative_delta() {
        let mut t = EvdevTranslator::new();
        let mut out = Vec::new();
        t.push(RawEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_X.0, 100_000), &mut out);
        t.push(RawEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_Y.0, -100_000), &mut out);
        t.push(RawEvent::new(EventType::SYNCHRONIZATION.0, SynchronizationCode::SYN_REPORT.0, 0), &mut out);
        assert_eq!(out, vec![InputEvent::MouseMotion { dx: i16::MAX, dy: i16::MIN }]);
    }

    #[test]
    fn ignores_key_repeat_and_separates_buttons() {
        let mut t = EvdevTranslator::new();
        let mut out = Vec::new();
        t.push(RawEvent::new(EventType::KEY.0, KEY_A, 1), &mut out);
        t.push(RawEvent::new(EventType::KEY.0, KEY_A, 2), &mut out); // repeat -> ignored
        t.push(RawEvent::new(EventType::KEY.0, KEY_A, 0), &mut out);
        t.push(RawEvent::new(EventType::KEY.0, BTN_LEFT, 1), &mut out);
        t.push(RawEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_WHEEL.0, -1), &mut out);
        assert_eq!(
            out,
            vec![
                InputEvent::Key { code: KEY_A, pressed: true },
                InputEvent::Key { code: KEY_A, pressed: false },
                InputEvent::MouseButton { button: BTN_LEFT, pressed: true },
                InputEvent::MouseScroll { axis: ScrollAxis::Vertical, value: -1 },
            ]
        );
    }
}
