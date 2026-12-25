//! Windows 低级鼠标/键盘钩子与 Raw Input 回调（运行在独立消息线程）。
//!
//! 钩子回调内保持零阻塞：只做原子读取、`try_lock` 与无界队列投递，
//! 绝不等待网络或慢锁（Windows 会静默摘除超时的低级钩子）。

use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use kvm_event::InputEvent;
use kvm_event::keycode::{
    BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE, KEY_BACKSPACE, KEY_LEFTALT, KEY_LEFTCTRL,
};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTHEADER, RID_INPUT, RIM_TYPEMOUSE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, ClipCursor, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetCursorPos, GetSystemMetrics,
    GetWindowLongPtrW, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, LLMHF_INJECTED, MSLLHOOKSTRUCT,
    PostQuitMessage, RI_MOUSE_BUTTON_4_DOWN, RI_MOUSE_BUTTON_4_UP, RI_MOUSE_BUTTON_5_DOWN, RI_MOUSE_BUTTON_5_UP,
    RI_MOUSE_HWHEEL, RI_MOUSE_LEFT_BUTTON_DOWN, RI_MOUSE_LEFT_BUTTON_UP, RI_MOUSE_MIDDLE_BUTTON_DOWN,
    RI_MOUSE_MIDDLE_BUTTON_UP, RI_MOUSE_RIGHT_BUTTON_DOWN, RI_MOUSE_RIGHT_BUTTON_UP, RI_MOUSE_WHEEL, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SetCursorPos, ShowCursor, WM_APP, WM_DESTROY, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN,
    WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_SYSKEYDOWN, WM_SYSKEYUP,
    WM_XBUTTONDOWN,
};

use super::EDGEKVM_MAGIC;
use super::geometry::{self, LocalActivityThrottle};
use super::scancode;
use crate::{CaptureEvent, EdgePortalSegment};

pub(crate) const WM_CAPTURE_GRAB_CHANGED: u32 = WM_APP + 1;
pub(crate) const WM_CAPTURE_STOP: u32 = WM_APP + 2;
const WHEEL_DELTA: i32 = 120;

pub(crate) struct CaptureShared {
    pub(crate) pointer_grabbed: AtomicBool,
    pub(crate) keyboard_grabbed: AtomicBool,
    pub(crate) edge_portals: Mutex<Vec<EdgePortalSegment>>,
    pub(crate) events: tokio::sync::mpsc::UnboundedSender<CaptureEvent>,
    pub(crate) hwnd: AtomicIsize,
}

pub(crate) struct HookRuntime {
    pub(crate) shared: Arc<CaptureShared>,
    prev_mouse: Option<(i32, i32)>,
    held_keys: HashSet<u16>,
    escape_latched: bool,
    applied_pointer_grab: bool,
    local_activity_throttle: LocalActivityThrottle,
}

impl HookRuntime {
    pub(crate) fn new(shared: Arc<CaptureShared>, prev_mouse: Option<(i32, i32)>) -> Self {
        Self {
            shared,
            prev_mouse,
            held_keys: HashSet::new(),
            escape_latched: false,
            applied_pointer_grab: false,
            local_activity_throttle: LocalActivityThrottle::default(),
        }
    }
}

thread_local! {
    static ACTIVE_RUNTIME: Cell<*mut HookRuntime> = const { Cell::new(ptr::null_mut()) };
}

pub(crate) fn install_runtime(runtime: *mut HookRuntime) {
    ACTIVE_RUNTIME.with(|cell| cell.set(runtime));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureDecision {
    Pass,
    Swallow,
}

fn with_runtime<R>(f: impl FnOnce(&mut HookRuntime) -> R) -> Option<R> {
    ACTIVE_RUNTIME.with(|cell| {
        let runtime = cell.get();
        if runtime.is_null() { None } else { Some(f(unsafe { &mut *runtime })) }
    })
}

pub(crate) fn current_cursor_pos() -> Option<(i32, i32)> {
    let mut point = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut point) } != 0 { Some((point.x, point.y)) } else { None }
}

fn apply_pointer_grab(runtime: &mut HookRuntime) {
    let grabbed = runtime.shared.pointer_grabbed.load(Ordering::SeqCst);
    if grabbed && !runtime.applied_pointer_grab {
        // Win32 ShowCursor 仅作用于当前隐藏消息线程，无法隐藏其他进程窗口上的系统光标；
        // 因此同时将系统光标停泊到虚拟桌面左上角并以 1×1 ClipCursor 锁定，避免在本地应用上晃动干扰。
        let mut attempts = 0;
        while attempts < 16 && unsafe { ShowCursor(0) } >= 0 {
            attempts += 1;
        }
        let park_x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        let park_y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        let clip =
            RECT { left: park_x, top: park_y, right: park_x.saturating_add(1), bottom: park_y.saturating_add(1) };
        unsafe {
            SetCursorPos(park_x, park_y);
            ClipCursor(&clip);
        }
        runtime.prev_mouse = current_cursor_pos();
    } else if !grabbed && runtime.applied_pointer_grab {
        unsafe { ClipCursor(ptr::null()) };
        let mut attempts = 0;
        while attempts < 16 && unsafe { ShowCursor(1) } < 0 {
            attempts += 1;
        }
        runtime.prev_mouse = current_cursor_pos();
        runtime.local_activity_throttle.reset();
    }
    runtime.applied_pointer_grab = grabbed;
}

pub(crate) unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) };
    }
    let decision = with_runtime(|runtime| {
        let info = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        if info.flags & LLMHF_INJECTED != 0 || info.dwExtraInfo == EDGEKVM_MAGIC {
            return CaptureDecision::Pass;
        }
        if runtime.shared.pointer_grabbed.load(Ordering::Relaxed) {
            return CaptureDecision::Swallow;
        }
        let msg = wparam as u32;
        let current = (info.pt.x, info.pt.y);
        let previous = runtime.prev_mouse.replace(current);
        if msg == WM_MOUSEMOVE {
            let mut crossed = false;
            if let Some(previous) = previous
                && let Ok(portals) = runtime.shared.edge_portals.try_lock()
                && let Some(hit) = geometry::detect_outer_contour_edge_crossing(&portals, previous, current)
            {
                crossed = true;
                let _ = runtime.shared.events.send(CaptureEvent::EdgeCrossed {
                    edge_id: hit.edge_id,
                    screen_id: hit.screen_id,
                    edge: hit.side,
                    norm_pos_milli: hit.norm_pos_milli,
                });
            }
            if !crossed
                && previous.is_some_and(|prev| prev != current)
                && runtime.local_activity_throttle.should_emit(Instant::now())
            {
                let _ = runtime.shared.events.send(CaptureEvent::LocalActivity);
            }
        } else if matches!(
            msg,
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN | WM_MOUSEWHEEL | WM_MOUSEHWHEEL
        ) {
            let _ = runtime.shared.events.send(CaptureEvent::LocalActivity);
        }
        CaptureDecision::Pass
    });
    match decision {
        Some(CaptureDecision::Swallow) => 1,
        _ => unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) },
    }
}

pub(crate) unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) };
    }
    let decision = with_runtime(|runtime| {
        let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        if info.flags & LLKHF_INJECTED != 0 || info.dwExtraInfo == EDGEKVM_MAGIC {
            return CaptureDecision::Pass;
        }
        let msg = wparam as u32;
        let pressed = match msg {
            WM_KEYDOWN | WM_SYSKEYDOWN => true,
            WM_KEYUP | WM_SYSKEYUP => false,
            _ => return CaptureDecision::Pass,
        };
        let extended = (info.flags & LLKHF_EXTENDED) != 0;
        let evdev = scancode::hook_to_evdev(info.scanCode, extended, info.vkCode as u16);
        if let Some(key) = evdev {
            if pressed {
                runtime.held_keys.insert(key);
            } else {
                runtime.held_keys.remove(&key);
            }
        }
        let chord = runtime.held_keys.contains(&KEY_LEFTCTRL)
            && runtime.held_keys.contains(&KEY_LEFTALT)
            && runtime.held_keys.contains(&KEY_BACKSPACE);
        if chord {
            if !runtime.escape_latched {
                runtime.escape_latched = true;
                let _ = runtime.shared.events.send(CaptureEvent::EscapeHotkeyTriggered);
            }
        } else {
            runtime.escape_latched = false;
        }
        if runtime.shared.keyboard_grabbed.load(Ordering::Relaxed) {
            if let Some(key) = evdev {
                let _ = runtime.shared.events.send(CaptureEvent::Input(InputEvent::Key { code: key, pressed }));
            }
            return CaptureDecision::Swallow;
        }
        if pressed {
            let _ = runtime.shared.events.send(CaptureEvent::LocalActivity);
        }
        CaptureDecision::Pass
    });
    match decision {
        Some(CaptureDecision::Swallow) => 1,
        _ => unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) },
    }
}

unsafe fn handle_raw_input(runtime: &mut HookRuntime, lparam: LPARAM) {
    let hraw = lparam as HRAWINPUT;
    let header_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
    let mut size = 0u32;
    unsafe { GetRawInputData(hraw, RID_INPUT, ptr::null_mut(), &mut size, header_size) };
    if size == 0 {
        return;
    }
    let mut buffer = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
    let mut size_read = size;
    let read =
        unsafe { GetRawInputData(hraw, RID_INPUT, buffer.as_mut_ptr().cast::<c_void>(), &mut size_read, header_size) };
    if read == u32::MAX || read < header_size {
        return;
    }
    let raw = unsafe { &*(buffer.as_ptr().cast::<RAWINPUT>()) };
    if raw.header.dwType != RIM_TYPEMOUSE || !runtime.shared.pointer_grabbed.load(Ordering::Relaxed) {
        return;
    }
    let mouse = unsafe { raw.data.mouse };
    let flags = u32::from(unsafe { mouse.Anonymous.Anonymous.usButtonFlags });
    let button_data = i32::from(unsafe { mouse.Anonymous.Anonymous.usButtonData } as i16);
    if mouse.usFlags & MOUSE_MOVE_ABSOLUTE == 0 {
        let dx = mouse.lLastX.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let dy = mouse.lLastY.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        if dx != 0 || dy != 0 {
            let _ = runtime.shared.events.send(CaptureEvent::Input(InputEvent::MouseMotion { dx, dy }));
        }
    }
    let button_events = [
        (RI_MOUSE_LEFT_BUTTON_DOWN, BTN_LEFT, true),
        (RI_MOUSE_LEFT_BUTTON_UP, BTN_LEFT, false),
        (RI_MOUSE_RIGHT_BUTTON_DOWN, BTN_RIGHT, true),
        (RI_MOUSE_RIGHT_BUTTON_UP, BTN_RIGHT, false),
        (RI_MOUSE_MIDDLE_BUTTON_DOWN, BTN_MIDDLE, true),
        (RI_MOUSE_MIDDLE_BUTTON_UP, BTN_MIDDLE, false),
        (RI_MOUSE_BUTTON_4_DOWN, BTN_SIDE, true),
        (RI_MOUSE_BUTTON_4_UP, BTN_SIDE, false),
        (RI_MOUSE_BUTTON_5_DOWN, BTN_EXTRA, true),
        (RI_MOUSE_BUTTON_5_UP, BTN_EXTRA, false),
    ];
    for (flag, button, pressed) in button_events {
        if flags & flag != 0 {
            let _ = runtime.shared.events.send(CaptureEvent::Input(InputEvent::MouseButton { button, pressed }));
        }
    }
    let notches = (button_data / WHEEL_DELTA).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    if notches != 0 && flags & RI_MOUSE_WHEEL != 0 {
        let _ = runtime.shared.events.send(CaptureEvent::Input(InputEvent::MouseScroll {
            axis: kvm_event::ScrollAxis::Vertical,
            value: notches,
        }));
    }
    if notches != 0 && flags & RI_MOUSE_HWHEEL != 0 {
        let _ = runtime.shared.events.send(CaptureEvent::Input(InputEvent::MouseScroll {
            axis: kvm_event::ScrollAxis::Horizontal,
            value: notches,
        }));
    }
}

pub(crate) unsafe extern "system" fn capture_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_INPUT => {
            let runtime = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut HookRuntime;
            if !runtime.is_null() {
                unsafe { handle_raw_input(&mut *runtime, lparam) };
            }
            0
        }
        WM_CAPTURE_GRAB_CHANGED => {
            let runtime = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut HookRuntime;
            if !runtime.is_null() {
                apply_pointer_grab(unsafe { &mut *runtime });
            }
            0
        }
        WM_CAPTURE_STOP => {
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            unsafe {
                ClipCursor(ptr::null());
                PostQuitMessage(0);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
