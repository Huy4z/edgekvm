//! Windows 低级鼠标/键盘钩子与 Raw Input 回调（运行在独立消息线程）。
//!
//! 钩子回调内保持零阻塞：只做原子读取、`try_lock` 与无界队列投递，
//! 绝不等待网络或慢锁（Windows 会静默摘除超时的低级钩子）。

use std::cell::Cell;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use kvm_event::InputEvent;
use kvm_event::keycode::{BTN_EXTRA, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUTHEADER, RAWMOUSE, RID_INPUT, RIM_TYPEMOUSE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, ClipCursor, DefWindowProcW, DestroyWindow, GWLP_USERDATA, GetCursorPos, GetSystemMetrics,
    GetWindowLongPtrW, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, LLMHF_INJECTED, MSLLHOOKSTRUCT,
    PostQuitMessage, RI_MOUSE_BUTTON_4_DOWN, RI_MOUSE_BUTTON_4_UP, RI_MOUSE_BUTTON_5_DOWN, RI_MOUSE_BUTTON_5_UP,
    RI_MOUSE_HWHEEL, RI_MOUSE_LEFT_BUTTON_DOWN, RI_MOUSE_LEFT_BUTTON_UP, RI_MOUSE_MIDDLE_BUTTON_DOWN,
    RI_MOUSE_MIDDLE_BUTTON_UP, RI_MOUSE_RIGHT_BUTTON_DOWN, RI_MOUSE_RIGHT_BUTTON_UP, RI_MOUSE_WHEEL, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SetCursorPos, SetWindowLongPtrW, ShowCursor, WM_APP, WM_DESTROY, WM_INPUT, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_SYSKEYDOWN,
    WM_SYSKEYUP, WM_XBUTTONDOWN,
};

use super::EDGEKVM_MAGIC;
use super::capture_logic::{HookDisposition, WindowsKeyboardHookLogic};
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
    keyboard_logic: WindowsKeyboardHookLogic,
    applied_pointer_grab: bool,
    local_activity_throttle: LocalActivityThrottle,
}

impl HookRuntime {
    pub(crate) fn new(shared: Arc<CaptureShared>, prev_mouse: Option<(i32, i32)>) -> Self {
        Self {
            shared,
            prev_mouse,
            keyboard_logic: WindowsKeyboardHookLogic::new(),
            applied_pointer_grab: false,
            local_activity_throttle: LocalActivityThrottle::default(),
        }
    }
}

thread_local! {
    /// 当前线程的 `HookRuntime` 指针（只在安装钩子的线程可见）。
    static ACTIVE_RUNTIME: Cell<*mut HookRuntime> = const { Cell::new(ptr::null_mut()) };
    /// 重入保护：钩子回调/窗口过程重入时（例如回调内触发 SendMessage 再回到本线程）若再次借用
    /// `HookRuntime` 将破坏独占性；用 `Cell<bool>` 标记“正在借用中”，重入时直接跳过处理。
    static RUNTIME_IN_USE: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn install_runtime(runtime: *mut HookRuntime) {
    ACTIVE_RUNTIME.with(|cell| cell.set(runtime));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureDecision {
    Pass,
    Swallow,
}

/// 在同一线程的重入保护下独占借用 `HookRuntime`：钩子回调与窗口过程全部走此入口，
/// 杜绝嵌套回调（如 `SetCursorPos`/`ClipCursor` 触发同步钩子）产生别名 `&mut HookRuntime`。
///
/// # Safety
/// `runtime` 必须为空指针，或指向当前消息线程栈上 `Box<HookRuntime>` 分配且仍存活的实例
/// （在 `install_runtime(null)` 与清空 `GWLP_USERDATA` 之前有效）。
unsafe fn with_guarded_runtime<R>(runtime: *mut HookRuntime, f: impl FnOnce(&mut HookRuntime) -> R) -> Option<R> {
    if runtime.is_null() {
        return None;
    }
    let entered = RUNTIME_IN_USE.with(|flag| flag.replace(true));
    if entered {
        return None;
    }
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            RUNTIME_IN_USE.with(|flag| flag.set(false));
        }
    }
    let _reset = Reset;
    // SAFETY: 调用方保证 `runtime` 非空且指向本线程存活的 `HookRuntime`；本线程上所有
    // `&mut HookRuntime` 借用均经由 `RUNTIME_IN_USE` 串行互斥，无并发线程与重入别名。
    Some(f(unsafe { &mut *runtime }))
}

fn with_runtime<R>(f: impl FnOnce(&mut HookRuntime) -> R) -> Option<R> {
    let runtime = ACTIVE_RUNTIME.with(Cell::get);
    // SAFETY: `ACTIVE_RUNTIME` 仅由当前消息线程的 `install_runtime` 写入指向本线程 `Box<HookRuntime>`
    // 的指针，并在窗口销毁和释放 `Box` 之前置空。
    unsafe { with_guarded_runtime(runtime, f) }
}

pub(crate) fn current_cursor_pos() -> Option<(i32, i32)> {
    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: `point` 是栈上有效可写的 `POINT`，`GetCursorPos` 只向该指针写入坐标，不越界；
    // 返回值非 0 表示成功，此时 `point` 已被填充。
    if unsafe { GetCursorPos(&mut point) } != 0 { Some((point.x, point.y)) } else { None }
}

fn apply_pointer_grab(runtime: &mut HookRuntime) {
    let grabbed = runtime.shared.pointer_grabbed.load(Ordering::SeqCst);
    if grabbed && !runtime.applied_pointer_grab {
        // Win32 ShowCursor 仅作用于当前隐藏消息线程，无法隐藏其他进程窗口上的系统光标；
        // 因此同时将系统光标停泊到虚拟桌面左上角并以 1×1 ClipCursor 锁定，避免在本地应用上晃动干扰。
        let mut attempts = 0;
        // SAFETY: `ShowCursor` 只接受显示计数增量，无指针参数；按 Win32 约定计数 < 0 才隐藏光标，
        // 循环上限 16 次保证有界，不会无限调用。
        while attempts < 16 && unsafe { ShowCursor(0) } >= 0 {
            attempts += 1;
        }
        // SAFETY: `GetSystemMetrics` 只接受系统度量索引常量，无指针参数，返回虚拟屏原点坐标。
        let park_x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        // SAFETY: 同上，另一个系统度量索引常量，无指针参数。
        let park_y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        let clip =
            RECT { left: park_x, top: park_y, right: park_x.saturating_add(1), bottom: park_y.saturating_add(1) };
        // SAFETY: `park_x`/`park_y` 来自当前虚拟桌面度量；`clip` 是栈上有效只读 `RECT`（1×1，坐标经 saturating_add
        // 避免溢出），`ClipCursor` 只在调用期间读取该矩形并在本线程生效，返回后 `clip` 不再被系统引用。
        unsafe {
            SetCursorPos(park_x, park_y);
            ClipCursor(&clip);
        }
        runtime.prev_mouse = current_cursor_pos();
    } else if !grabbed && runtime.applied_pointer_grab {
        // SAFETY: 空 `RECT` 指针是 `ClipCursor` 约定的“解除剪裁区域”调用，无指针解引用。
        unsafe { ClipCursor(ptr::null()) };
        let mut attempts = 0;
        // SAFETY: `ShowCursor` 只接受显示计数增量，无指针参数；递增计数直到 >= 0（恢复显示），
        // 循环上限 16 次保证有界，不会无限调用。
        while attempts < 16 && unsafe { ShowCursor(1) } < 0 {
            attempts += 1;
        }
        runtime.prev_mouse = current_cursor_pos();
        runtime.local_activity_throttle.reset();
    }
    runtime.applied_pointer_grab = grabbed;
}

/// `WH_MOUSE_LL` 低级鼠标钩子过程。
///
/// # Safety
/// 只能由 `SetWindowsHookExW(WH_MOUSE_LL, ...)` 在安装钩子的线程（专用捕获消息线程）回调：
/// - `code < 0` 时系统不要求 `lparam` 指向有效数据，且必须先原样转发 `CallNextHookEx`；
/// - `code >= 0` 时 `lparam` 是系统提供的 `*const MSLLHOOKSTRUCT`，仅在本次回调期间有效。
pub(crate) unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        // SAFETY: 按 Win32 钩子约定，`code < 0` 时必须原样把参数转发给 `CallNextHookEx`；
        // `null` 的 hook 句柄表示调用链中的下一个钩子，不访问 `lparam`。
        return unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) };
    }
    let decision = with_runtime(|runtime| {
        // SAFETY: `code >= 0` 时系统保证 `lparam` 是指向 `MSLLHOOKSTRUCT` 的有效指针，其生命周期
        // 覆盖本次钩子回调；只在本回调内读取，且以共享引用借用（不修改系统结构）。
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
        // SAFETY: 未吞并的钩子事件必须按 Win32 约定原样转发给调用链中的下一个钩子；
        // `code >= 0` 时 `lparam` 是系统提供的有效指针，此处不解引用。
        _ => unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) },
    }
}

/// `WH_KEYBOARD_LL` 低级键盘钩子过程。
///
/// # Safety
/// 只能由 `SetWindowsHookExW(WH_KEYBOARD_LL, ...)` 在安装钩子的线程（专用捕获消息线程）回调：
/// - `code < 0` 时系统不要求 `lparam` 指向有效数据，且必须先原样转发 `CallNextHookEx`；
/// - `code >= 0` 时 `lparam` 是系统提供的 `*const KBDLLHOOKSTRUCT`，仅在本次回调期间有效。
pub(crate) unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        // SAFETY: 按 Win32 钩子约定，`code < 0` 时必须原样把参数转发给 `CallNextHookEx`，
        // 该分支不解引用 `lparam`。
        return unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) };
    }
    let decision = with_runtime(|runtime| {
        // SAFETY: `code >= 0` 时系统保证 `lparam` 是指向 `KBDLLHOOKSTRUCT` 的有效指针，
        // 其生命周期覆盖本次钩子回调；只在本回调内读取，且以共享引用借用。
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
        let grabbed = runtime.shared.keyboard_grabbed.load(Ordering::Relaxed);
        let outcome = runtime.keyboard_logic.on_key(evdev, pressed, grabbed);
        for event in outcome.events {
            let _ = runtime.shared.events.send(event);
        }
        match outcome.disposition {
            HookDisposition::Pass => CaptureDecision::Pass,
            HookDisposition::Swallow => CaptureDecision::Swallow,
        }
    });
    match decision {
        Some(CaptureDecision::Swallow) => 1,
        // SAFETY: 未吞并的钩子事件必须原样转发给调用链中的下一个钩子；此处不解引用 `lparam`。
        _ => unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) },
    }
}

/// 解析 `WM_INPUT` 的 `lparam` 原始输入句柄并向事件流投递鼠标位移/按键/滚轮事件。
///
/// # Safety
/// 只能在窗口过程 `capture_wnd_proc` 的 `WM_INPUT` 分支调用：
/// - `lparam` 是系统提供的 `HRAWINPUT` 句柄，仅在本次 `WM_INPUT` 消息处理期间有效；
/// - `runtime` 必须是当前线程窗口 `GWLP_USERDATA` 指向的有效 `HookRuntime`（由消息线程独占）。
unsafe fn handle_raw_input(runtime: &mut HookRuntime, lparam: LPARAM) {
    let hraw = lparam as HRAWINPUT;
    let header_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
    let mut size = 0u32;
    // SAFETY: 第一次调用 `GetRawInputData` 只查询缓冲区所需字节数：`hraw` 是当前消息有效的
    // `HRAWINPUT`，输出缓冲区传空指针且 `size` 为栈上有效可写变量，按 Win32 约定返回所需大小。
    unsafe { GetRawInputData(hraw, RID_INPUT, ptr::null_mut(), &mut size, header_size) };
    if size == 0 || size < header_size {
        return;
    }
    // 以 `usize` 为单位分配，保证缓冲区对齐满足 Windows 要求且容量 >= `size` 字节。
    let mut buffer = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
    let mut size_read = size;
    // SAFETY: `buffer`（容量 >= `size` 字节）与 `size_read` 均为本函数栈上/堆上有效可写内存，
    // `GetRawInputData` 会最多写入 `size_read` 字节且不超过该缓冲区；`hraw` 本次消息内有效。
    let read =
        unsafe { GetRawInputData(hraw, RID_INPUT, buffer.as_mut_ptr().cast::<c_void>(), &mut size_read, header_size) };
    if read == u32::MAX || read < header_size {
        return;
    }
    let available = (read as usize).min(buffer.len() * std::mem::size_of::<usize>());
    // 先只读取已验证长度的 `RAWINPUTHEADER`（`available >= size_of::<RAWINPUTHEADER>()`）。
    // SAFETY: `buffer` 对齐到 `usize`（满足 `RAWINPUTHEADER` 的对齐），且前 `available` 字节由
    // `GetRawInputData` 写入有效数据；`available >= size_of::<RAWINPUTHEADER>()` 已在上方判定。
    let header = unsafe { &*(buffer.as_ptr().cast::<RAWINPUTHEADER>()) };
    if header.dwType != RIM_TYPEMOUSE {
        return;
    }
    // 再按类型检查鼠标负载长度：`RAWINPUTHEADER` 之后必须完整容纳一个 `RAWMOUSE`（即 `RAWINPUT`
    // 联合体的 mouse 成员），且不能超出本次返回的 `available` 字节与分配范围。
    let header_bytes = std::mem::size_of::<RAWINPUTHEADER>();
    let mouse_bytes = std::mem::size_of::<RAWMOUSE>();
    let Some(payload_end) = header_bytes.checked_add(mouse_bytes) else { return };
    if payload_end > available {
        return;
    }
    if !runtime.shared.pointer_grabbed.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: 已确认 `available >= size_of::<RAWINPUTHEADER>() + size_of::<RAWMOUSE>()`，
    // 且 `buffer` 按字节解释覆盖整个负载；偏移 `size_of::<RAWINPUTHEADER>()` 之后按 Win32 的
    // `RAWINPUT` 布局是联合体的 `mouse` 成员，`read_unaligned` 按位复制读取 POD 值，
    // 不创建引用、不要求对齐、不超出已校验的 `available` 范围。
    let mouse = unsafe { ptr::read_unaligned(buffer.as_ptr().cast::<u8>().add(header_bytes).cast::<RAWMOUSE>()) };
    // 以下只读取该已复制 `RAWMOUSE` 值的 POD 字段（值语义，不再访问原始缓冲区）。
    // SAFETY: `mouse` 的联合体 `Anonymous` 在鼠标类型下活跃成员为含 `usButtonFlags` 的结构体；
    // 字段为 POD `u16`，读取不会越界或产生无效引用。
    let flags = u32::from(unsafe { mouse.Anonymous.Anonymous.usButtonFlags });
    // SAFETY: 同上的活跃联合体成员读取，`usButtonData` 是 POD `u16`，按有符号 16 位解释滚轮增量。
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

/// 捕获消息窗的窗口过程（`HWND_MESSAGE` 窗口）。
///
/// # Safety
/// 只能由 Win32 在创建该窗口的线程（专用捕获消息线程）派发调用：
/// - `hwnd` 是本线程创建的窗口句柄；
/// - `GWLP_USERDATA` 槽位在窗口存续期间存放 `*mut HookRuntime`（由 `run_capture_thread` 写入，
///   在 `WM_DESTROY` 以及退出清理的 `DestroyWindow` 之前置空，且 `Box<HookRuntime>` 活到窗口销毁之后）；
/// - 所有需要 `&mut HookRuntime` 的分支统一经过 `with_guarded_runtime`（共享 `RUNTIME_IN_USE` 重入保护）。
pub(crate) unsafe extern "system" fn capture_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_INPUT => {
            // SAFETY: `GetWindowLongPtrW` 读取本线程窗口 `GWLP_USERDATA`，该槽位仅存放本线程存活
            // `Box<HookRuntime>` 的指针或空值，并在 `WM_DESTROY`/销毁前清零。
            let runtime = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut HookRuntime;
            // SAFETY: `runtime` 来自本窗口 `GWLP_USERDATA`，生命周期覆盖窗口存续期；`with_guarded_runtime`
            // 用 `RUNTIME_IN_USE` 防止与低级钩子回调重入形成别名可变引用；`lparam` 为本次 WM_INPUT 的有效句柄。
            unsafe {
                with_guarded_runtime(runtime, |rt| handle_raw_input(rt, lparam));
            }
            0
        }
        WM_CAPTURE_GRAB_CHANGED => {
            // SAFETY: 同 `WM_INPUT`，读取本线程窗口 `GWLP_USERDATA` 中的指针或空值。
            let runtime = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut HookRuntime;
            // SAFETY: 同 `WM_INPUT`，通过 `with_guarded_runtime` 保证 `apply_pointer_grab`（内部会调用
            // `SetCursorPos`/`ClipCursor`）期间即使同步触发低级钩子也不会产生别名 `&mut HookRuntime`。
            unsafe {
                with_guarded_runtime(runtime, apply_pointer_grab);
            }
            0
        }
        WM_CAPTURE_STOP => {
            // SAFETY: `hwnd` 是本线程创建的窗口句柄；先清 `GWLP_USERDATA` 再销毁窗口，避免销毁阶段回调访问。
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            // SAFETY: 清零 `GWLP_USERDATA`、解除 `ClipCursor` 并投递 `WM_QUIT` 结束本线程消息循环；
            // `hwnd` 为本线程窗口，其余调用无指针解引用。
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                ClipCursor(ptr::null());
                PostQuitMessage(0);
            }
            0
        }
        // SAFETY: 未处理的窗口消息按 Win32 约定原样转发给 `DefWindowProcW`；窗口与线程上下文一致。
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
