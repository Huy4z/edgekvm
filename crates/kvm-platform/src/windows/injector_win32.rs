//! Windows 键鼠注入：`SendInput` 硬件扫描码 + 亚像素余数累加 + 软件连发定时线程 + UIPI 保护。

use std::collections::HashSet;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use kvm_event::{InputEvent, ScrollAxis};
use kvm_layout::ScreenId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SetCursorPos,
};

use super::EDGEKVM_MAGIC;
use super::display_win32::enumerate_physical_screens;
use super::geometry::{self, VirtualDesktop};
use super::injector_logic::{
    KeyRepeatState, MotionAccumulator, RepeatConfig, SendInputGuard, SendInputOutcome, SendInputPolicy,
    UIPI_PERMISSION_HINT,
};
use super::scancode::{self, WinMouseButton, WinScan};
use crate::{InputInjector, PlatformError};

const WHEEL_DELTA: i32 = 120;

struct InjectorCore {
    tracked_keys: HashSet<u16>,
    tracked_buttons: HashSet<u16>,
    motion: MotionAccumulator,
    repeat: KeyRepeatState,
    guard: SendInputGuard,
}

struct SharedState {
    core: InjectorCore,
    stopped: bool,
}

/// Windows 键鼠注入器，实现 [`InputInjector`]。
pub struct WindowsInputInjector {
    shared: Arc<Mutex<SharedState>>,
    wake: Arc<Condvar>,
    start: Instant,
    repeat_thread: Option<JoinHandle<()>>,
}

impl WindowsInputInjector {
    pub fn open() -> Result<Self, PlatformError> {
        Self::new()
    }

    pub fn new() -> Result<Self, PlatformError> {
        let shared = Arc::new(Mutex::new(SharedState {
            core: InjectorCore {
                tracked_keys: HashSet::new(),
                tracked_buttons: HashSet::new(),
                motion: MotionAccumulator::new(),
                repeat: KeyRepeatState::new(RepeatConfig::default()),
                guard: SendInputGuard::new(SendInputPolicy::default()),
            },
            stopped: false,
        }));
        let wake = Arc::new(Condvar::new());
        let start = Instant::now();
        let thread_shared = shared.clone();
        let thread_wake = wake.clone();
        let repeat_thread = thread::Builder::new()
            .name("edgekvm-win-repeat".into())
            .spawn(move || repeat_loop(thread_shared, thread_wake, start))
            .map_err(PlatformError::Io)?;
        Ok(Self { shared, wake, start, repeat_thread: Some(repeat_thread) })
    }

    /// 注入带小数部分的鼠标位移（用于分数 DPI 缩放换算），余数累积不丢失。
    pub fn inject_motion_fractional(&mut self, dx: f64, dy: f64) -> Result<(), PlatformError> {
        let mut state = lock_state(&self.shared);
        inject_motion_locked(&mut state.core, dx, dy)
    }
}

fn lock_state(shared: &Mutex<SharedState>) -> MutexGuard<'_, SharedState> {
    shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn send_inputs_raw(inputs: &[INPUT]) -> u32 {
    if inputs.is_empty() {
        return 0;
    }
    // SAFETY: `inputs` 是调用方保证存活的已初始化 `INPUT` 切片，长度与 `cInputs` 一致；
    // `cbSize` 直接取 `size_of::<INPUT>()`，与本次编译目标 ABI 的结构体大小一致
    // （x86_64 上为 40 字节、x86 上为 28 字节，均满足 SendInput 要求 `sizeof(INPUT)` 的约定），
    // 绝不硬编码字面量；`SendInput` 只在调用期间读取该数组，不会保留指针。
    // 返回 0 表示被 UIPI 阻断或失败。
    unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) }
}

fn send_inputs_checked(core: &mut InjectorCore, inputs: &[INPUT]) -> Result<(), PlatformError> {
    if inputs.is_empty() {
        return Ok(());
    }
    let expected = inputs.len() as u32;
    match core.guard.send(|| send_inputs_raw(inputs), expected) {
        SendInputOutcome::Delivered { .. } => Ok(()),
        SendInputOutcome::BlockedByUipi { notice, .. } => {
            tracing::warn!("{notice}");
            Err(PlatformError::PermissionDenied { path: "SendInput (UIPI)".into(), hint: UIPI_PERMISSION_HINT })
        }
    }
}

fn keyboard_input(scan: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: 0, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: EDGEKVM_MAGIC },
        },
    }
}

fn mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: mouse_data, dwFlags: flags, time: 0, dwExtraInfo: EDGEKVM_MAGIC },
        },
    }
}

fn key_inputs_for(scan: WinScan, pressed: bool) -> Vec<INPUT> {
    match scan {
        WinScan::Scan { code, extended } => {
            let mut flags = KEYEVENTF_SCANCODE;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            vec![keyboard_input(code as u16, flags)]
        }
        WinScan::Pause => scancode::pause_sequence(pressed)
            .into_iter()
            .map(|step| {
                let mut flags = KEYEVENTF_SCANCODE;
                if step.key_up {
                    flags |= KEYEVENTF_KEYUP;
                }
                keyboard_input(step.scan as u16, flags)
            })
            .collect(),
    }
}

fn mouse_button_flags(button: WinMouseButton, pressed: bool) -> (u32, u32) {
    match button {
        WinMouseButton::Left => (if pressed { MOUSEEVENTF_LEFTDOWN } else { MOUSEEVENTF_LEFTUP }, 0),
        WinMouseButton::Right => (if pressed { MOUSEEVENTF_RIGHTDOWN } else { MOUSEEVENTF_RIGHTUP }, 0),
        WinMouseButton::Middle => (if pressed { MOUSEEVENTF_MIDDLEDOWN } else { MOUSEEVENTF_MIDDLEUP }, 0),
        WinMouseButton::X1 => {
            (if pressed { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, button.xbutton_id().unwrap_or(1))
        }
        WinMouseButton::X2 => {
            (if pressed { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, button.xbutton_id().unwrap_or(2))
        }
    }
}

fn inject_motion_locked(core: &mut InjectorCore, dx: f64, dy: f64) -> Result<(), PlatformError> {
    let (mx, my) = core.motion.push(dx, dy);
    if mx == 0 && my == 0 {
        return Ok(());
    }
    let input = mouse_input(mx, my, 0, MOUSEEVENTF_MOVE);
    send_inputs_checked(core, &[input])
}

fn send_key_event(core: &mut InjectorCore, code: u16, pressed: bool) -> Result<(), PlatformError> {
    let Some(scan) = scancode::evdev_to_scan(code) else {
        tracing::debug!("ignoring unmapped evdev key code {code} on Windows");
        return Ok(());
    };
    let inputs = key_inputs_for(scan, pressed);
    send_inputs_checked(core, &inputs)
}

impl InputInjector for WindowsInputInjector {
    fn inject(&mut self, event: InputEvent) -> Result<(), PlatformError> {
        let mut state = lock_state(&self.shared);
        let core = &mut state.core;
        match event {
            InputEvent::MouseMotion { dx, dy } => inject_motion_locked(core, f64::from(dx), f64::from(dy)),
            InputEvent::MouseButton { button, pressed } => {
                let Some(win_button) = scancode::evdev_to_button(button) else {
                    tracing::debug!("ignoring unmapped evdev mouse button {button} on Windows");
                    return Ok(());
                };
                let (flags, data) = mouse_button_flags(win_button, pressed);
                let input = mouse_input(0, 0, data, flags);
                send_inputs_checked(core, &[input])?;
                if pressed {
                    core.tracked_buttons.insert(button);
                } else {
                    core.tracked_buttons.remove(&button);
                }
                Ok(())
            }
            InputEvent::MouseScroll { axis, value } => {
                let delta = (i64::from(value) * i64::from(WHEEL_DELTA)).clamp(i64::from(i32::MIN), i64::from(i32::MAX));
                let delta = delta as i32;
                if delta == 0 {
                    return Ok(());
                }
                let flags = match axis {
                    ScrollAxis::Vertical => MOUSEEVENTF_WHEEL,
                    ScrollAxis::Horizontal => MOUSEEVENTF_HWHEEL,
                };
                let input = mouse_input(0, 0, delta as u32, flags);
                send_inputs_checked(core, &[input])
            }
            InputEvent::Key { code, pressed } => {
                send_key_event(core, code, pressed)?;
                if pressed {
                    core.tracked_keys.insert(code);
                    core.repeat.on_key_down(code, self.start.elapsed());
                } else {
                    core.tracked_keys.remove(&code);
                    core.repeat.on_key_up(code);
                }
                drop(state);
                self.wake.notify_all();
                Ok(())
            }
        }
    }

    fn warp_pointer(&mut self, screen_id: &ScreenId, logical_x: i32, logical_y: i32) -> Result<(), PlatformError> {
        let screens = enumerate_physical_screens()?;
        let screen = screens
            .iter()
            .find(|screen| &screen.id == screen_id)
            .ok_or(PlatformError::Unsupported("warp_pointer target screen is not present on this Windows desktop"))?;
        let (physical_x, physical_y) = geometry::logical_to_physical_point(screen, logical_x, logical_y);
        // SAFETY: `SetCursorPos` 只接受两个像素坐标整数，无指针参数；坐标为已换算的物理桌面坐标，
        // 返回 0 时回退到 `SendInput` 绝对位移路径。
        if unsafe { SetCursorPos(physical_x, physical_y) } != 0 {
            return Ok(());
        }
        // 四个 `GetSystemMetrics` 调用只接受系统度量索引常量（无指针参数），分别返回虚拟桌面
        // 原点与整体宽高；数值随后交给 `virtual_desktop_absolute` 做溢出安全的归一化换算。
        // SAFETY: `GetSystemMetrics` 只读取系统度量常量，无指针参数：虚拟桌面原点 X 坐标。
        let desktop_x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        // SAFETY: 读取虚拟桌面原点 Y 坐标常量，无指针参数。
        let desktop_y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        // SAFETY: 读取虚拟桌面整体宽度常量，无指针参数。
        let desktop_w = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
        // SAFETY: 读取虚拟桌面整体高度常量，无指针参数。
        let desktop_h = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
        let desktop = VirtualDesktop { x: desktop_x, y: desktop_y, w: desktop_w, h: desktop_h };
        let (norm_x, norm_y) = geometry::virtual_desktop_absolute(&desktop, physical_x, physical_y);
        let input = mouse_input(norm_x, norm_y, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK);
        let mut state = lock_state(&self.shared);
        send_inputs_checked(&mut state.core, &[input])
    }

    fn release_all(&mut self) -> Result<(), PlatformError> {
        let mut state = lock_state(&self.shared);
        let core = &mut state.core;
        core.repeat.release_all();
        core.motion.reset();
        let keys: Vec<u16> = core.tracked_keys.drain().collect();
        let buttons: Vec<u16> = core.tracked_buttons.drain().collect();
        let mut first_error = None;
        for code in keys {
            if let Err(err) = send_key_event(core, code, false)
                && first_error.is_none()
            {
                first_error = Some(err);
            }
        }
        for button in buttons {
            if let Some(win_button) = scancode::evdev_to_button(button) {
                let (flags, data) = mouse_button_flags(win_button, false);
                let input = mouse_input(0, 0, data, flags);
                if let Err(err) = send_inputs_checked(core, &[input])
                    && first_error.is_none()
                {
                    first_error = Some(err);
                }
            }
        }
        drop(state);
        self.wake.notify_all();
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

fn repeat_loop(shared: Arc<Mutex<SharedState>>, wake: Arc<Condvar>, start: Instant) {
    loop {
        let mut state = lock_state(&shared);
        if state.stopped {
            break;
        }
        let now = start.elapsed();
        let Some(deadline) = state.core.repeat.next_deadline() else {
            state = wake.wait(state).unwrap_or_else(|poisoned| poisoned.into_inner());
            continue;
        };
        if now < deadline {
            let wait_for = deadline - now;
            let (guard, _) = wake.wait_timeout(state, wait_for).unwrap_or_else(|poisoned| poisoned.into_inner());
            drop(guard);
            continue;
        }
        if let Some(code) = state.core.repeat.on_tick(now) {
            let result = send_key_event(&mut state.core, code, true);
            if let Err(err) = result {
                tracing::warn!("software key repeat stopped after SendInput failure: {err}");
                state.core.repeat.cancel();
            }
        }
    }
}

impl Drop for WindowsInputInjector {
    fn drop(&mut self) {
        {
            let mut state = lock_state(&self.shared);
            state.stopped = true;
            state.core.repeat.disconnect();
        }
        self.wake.notify_all();
        if let Some(thread) = self.repeat_thread.take() {
            let _ = thread.join();
        }
    }
}
