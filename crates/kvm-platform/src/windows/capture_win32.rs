//! Windows 共享边捕获：独立消息线程 + `WH_MOUSE_LL`/`WH_KEYBOARD_LL` + Raw Input (`RIDEV_INPUTSINK`)。

use std::io;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use kvm_layout::ScreenId;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::{RAWINPUTDEVICE, RIDEV_INPUTSINK, RIDEV_REMOVE, RegisterRawInputDevices};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetMessageW, HHOOK, IsWindow, MSG, PostMessageW,
    RegisterClassExW, SetCursorPos, SetWindowLongPtrW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};

use super::capture_hooks::{
    CaptureShared, HookRuntime, WM_CAPTURE_GRAB_CHANGED, WM_CAPTURE_STOP, capture_wnd_proc, current_cursor_pos,
    install_runtime, keyboard_hook_proc, mouse_hook_proc,
};
use super::display_win32::enumerate_physical_screens;
use super::geometry::{self, PhysicalScreen};
use crate::{CaptureCapabilities, CaptureEvent, EdgeInputCapture, EdgePortalSegment, GrabMask, PlatformError};

const WINDOW_CLASS_NAME: &str = "EdgeKVMInputCaptureWindow";

fn register_window_class(class_name: &[u16]) -> Result<(), String> {
    // SAFETY: `GetModuleHandleW(null)` 返回当前进程主模块句柄（空指针表示当前进程），只读句柄值，
    // 不涉及借用或所有权转移；返回的 `hinstance` 用于下方的窗口类注册。
    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(capture_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: ptr::null_mut(),
        hCursor: ptr::null_mut(),
        hbrBackground: ptr::null_mut(),
        lpszMenuName: ptr::null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: ptr::null_mut(),
    };
    // SAFETY: `wc.lpszClassName` 指向调用方传入的、以 NUL 结尾的 UTF-16 `class_name` 切片，在调用期间存活；
    // `RegisterClassExW` 复制类名并忽略重复注册（错误码 1410）。
    if unsafe { RegisterClassExW(&wc) } == 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(1410) {
            return Err(format!("RegisterClassExW failed: {err}"));
        }
    }
    Ok(())
}

fn remove_raw_input() {
    let remove =
        RAWINPUTDEVICE { usUsagePage: 0x01, usUsage: 0x02, dwFlags: RIDEV_REMOVE, hwndTarget: ptr::null_mut() };
    // SAFETY: `remove` 是栈上有效只读的 `RAWINPUTDEVICE`，`nDevices = 1` 与数组长度一致，
    // `cbSize` 使用本结构体的真实大小；`RIDEV_REMOVE` 只注销鼠标原始输入，不保留 `hwndTarget` 引用。
    unsafe { RegisterRawInputDevices(&remove, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32) };
}

/// 统一清理本线程捕获窗口、钩子、Raw Input 与 `GWLP_USERDATA`/`ACTIVE_RUNTIME` 槽位。
/// 保证在 `Box<HookRuntime>` 释放之前先断开所有回调指针并销毁仍存活的窗口。
fn cleanup_capture_resources(
    shared: &CaptureShared,
    hwnd: HWND,
    mouse_hook: HHOOK,
    keyboard_hook: HHOOK,
    raw_input_registered: bool,
) {
    install_runtime(ptr::null_mut());
    if !mouse_hook.is_null() {
        // SAFETY: `mouse_hook` 是本线程通过 `SetWindowsHookExW` 成功安装的句柄，在此成对卸载。
        unsafe { UnhookWindowsHookEx(mouse_hook) };
    }
    if !keyboard_hook.is_null() {
        // SAFETY: `keyboard_hook` 是本线程通过 `SetWindowsHookExW` 成功安装的句柄，在此成对卸载。
        unsafe { UnhookWindowsHookEx(keyboard_hook) };
    }
    if raw_input_registered {
        remove_raw_input();
    }
    // SAFETY: `hwnd` 是本线程创建的窗口句柄；`IsWindow` 确认窗口尚未销毁后，先将 `GWLP_USERDATA`
    // 置 0 再调用 `DestroyWindow`，确保销毁阶段的窗口消息与后续代码都不会再解引用 `HookRuntime`。
    unsafe {
        if IsWindow(hwnd) != 0 {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DestroyWindow(hwnd);
        }
    }
    shared.hwnd.store(0, Ordering::SeqCst);
}

fn run_capture_thread(shared: Arc<CaptureShared>, ready_tx: std::sync::mpsc::Sender<Result<(), String>>) {
    let class_name: Vec<u16> = WINDOW_CLASS_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    if let Err(message) = register_window_class(&class_name) {
        let _ = ready_tx.send(Err(message));
        return;
    }
    // SAFETY: `GetModuleHandleW(null)` 返回当前进程主模块句柄，无指针解引用。
    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
    // SAFETY: `class_name` 是以 NUL 结尾、在本函数栈上存活的有效 UTF-16 字符串；类名已在
    // `register_window_class` 中用同一 `hinstance` 注册；`WS_POPUP` 隐藏消息窗接收 `WM_INPUT`，
    // 父窗口/菜单/参数均传空值。窗口在整个消息循环期间保持存活。
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
            class_name.as_ptr(),
            class_name.as_ptr(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            ptr::null_mut(),
            ptr::null_mut(),
            hinstance,
            ptr::null(),
        )
    };
    if hwnd.is_null() {
        let _ = ready_tx.send(Err(format!("CreateWindowExW failed: {}", io::Error::last_os_error())));
        return;
    }
    shared.hwnd.store(hwnd as isize, Ordering::SeqCst);
    let mut runtime = Box::new(HookRuntime::new(shared.clone(), current_cursor_pos()));
    let runtime_ptr = &mut *runtime as *mut HookRuntime;
    // SAFETY: `hwnd` 是本线程刚创建的窗口；`runtime_ptr` 指向本线程栈上 `Box<HookRuntime>` 的堆分配，
    // 在退出前（任意错误路径或正常退出）都会经 `cleanup_capture_resources` 清空 `GWLP_USERDATA` 并销毁
    // 窗口后再释放 `Box<HookRuntime>`，因此指针在窗口存续期间始终有效。
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, runtime_ptr as isize) };
    install_runtime(runtime_ptr);

    let rid = RAWINPUTDEVICE { usUsagePage: 0x01, usUsage: 0x02, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd };
    // SAFETY: `rid` 是栈上有效只读的 `RAWINPUTDEVICE`，`nDevices = 1` 且 `cbSize` 为真实大小；
    // `hwndTarget` 指向本线程创建的窗口，`RIDEV_INPUTSINK` 使后台窗口也能收到 `WM_INPUT`。
    if unsafe { RegisterRawInputDevices(&rid, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32) } == 0 {
        let message = format!("RegisterRawInputDevices failed: {}", io::Error::last_os_error());
        cleanup_capture_resources(&shared, hwnd, ptr::null_mut(), ptr::null_mut(), false);
        drop(runtime);
        let _ = ready_tx.send(Err(message));
        return;
    }
    // SAFETY: 低级钩子必须在安装它的线程上运行消息循环，本函数就是专用消息线程；`mouse_hook_proc` 是
    // 与 `unsafe extern "system" fn` 签名匹配的 `HOOKPROC`，`hinstance` 为当前进程模块句柄，
    // `thread_id = 0` 表示全局低级钩子。返回值按 Win32 约定在下方判空与释放。
    let mouse_hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), hinstance, 0) };
    // SAFETY: 同上，`keyboard_hook_proc` 为匹配签名的 `HOOKPROC`；与鼠标钩子共享同一 `hinstance`。
    let keyboard_hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), hinstance, 0) };
    if mouse_hook.is_null() || keyboard_hook.is_null() {
        let message = format!("SetWindowsHookExW failed: {}", io::Error::last_os_error());
        cleanup_capture_resources(&shared, hwnd, mouse_hook, keyboard_hook, true);
        drop(runtime);
        let _ = ready_tx.send(Err(message));
        return;
    }
    if ready_tx.send(Ok(())).is_err() {
        cleanup_capture_resources(&shared, hwnd, mouse_hook, keyboard_hook, true);
        drop(runtime);
        return;
    }
    let mut msg = MSG::default();
    loop {
        // SAFETY: `msg` 是栈上有效可写的 `MSG`；`GetMessageW` 阻塞取本线程消息（含钩子回调消息与
        // `WM_INPUT`），空 hwnd 与 0 过滤范围表示接收本线程所有窗口消息；`ret <= 0` 时退出循环。
        let ret = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
        if ret <= 0 {
            break;
        }
        // SAFETY: `msg` 已由 `GetMessageW` 填充；`TranslateMessage`/`DispatchMessageW` 在本线程派发，
        // 会触发钩子回调（`mouse_hook_proc`/`keyboard_hook_proc`）与 `capture_wnd_proc`。
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    cleanup_capture_resources(&shared, hwnd, mouse_hook, keyboard_hook, true);
    drop(runtime);
}

/// Windows 共享边捕获实现，支持独立的鼠标/键盘抓取掩码与原始位移读取。
pub struct WindowsEdgeCapture {
    rx: UnboundedReceiver<CaptureEvent>,
    shared: Arc<CaptureShared>,
    physical_screens: Vec<PhysicalScreen>,
    thread: Option<JoinHandle<()>>,
}

impl WindowsEdgeCapture {
    pub fn open() -> Result<Self, PlatformError> {
        let physical_screens = enumerate_physical_screens().unwrap_or_default();
        let (events, rx) = unbounded_channel();
        let shared = Arc::new(CaptureShared {
            pointer_grabbed: AtomicBool::new(false),
            keyboard_grabbed: AtomicBool::new(false),
            edge_portals: Mutex::new(Vec::new()),
            events,
            hwnd: AtomicIsize::new(0),
        });
        let thread_shared = shared.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = thread::Builder::new()
            .name("edgekvm-win-input".into())
            .spawn(move || run_capture_thread(thread_shared, ready_tx))
            .map_err(PlatformError::Io)?;
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(message)) => {
                let _ = thread.join();
                return Err(PlatformError::Io(io::Error::other(message)));
            }
            Err(_) => {
                let _ = thread.join();
                return Err(PlatformError::Closed);
            }
        }
        Ok(Self { rx, shared, physical_screens, thread: Some(thread) })
    }
}

impl EdgeInputCapture for WindowsEdgeCapture {
    async fn next_event(&mut self) -> Result<CaptureEvent, PlatformError> {
        self.rx.recv().await.ok_or(PlatformError::Closed)
    }

    fn set_grab_mask(&mut self, mask: GrabMask) -> Result<(), PlatformError> {
        self.shared.pointer_grabbed.store(mask.pointer, Ordering::SeqCst);
        self.shared.keyboard_grabbed.store(mask.keyboard, Ordering::SeqCst);
        let hwnd = self.shared.hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            // SAFETY: `hwnd` 是从 `shared.hwnd` 读取的、由捕获消息线程创建并发布的窗口句柄值；
            // 非零已在上方判断；`PostMessageW` 只投递不携带指针的消息到该窗口线程的消息队列。
            unsafe { PostMessageW(hwnd as HWND, WM_CAPTURE_GRAB_CHANGED, 0, 0) };
        }
        Ok(())
    }

    fn update_edge_portals(&mut self, segments: &[EdgePortalSegment]) -> Result<(), PlatformError> {
        if let Ok(screens) = enumerate_physical_screens() {
            self.physical_screens = screens;
        }
        let physical = if self.physical_screens.is_empty() {
            segments.to_vec()
        } else {
            geometry::logical_edge_portals_to_physical(&self.physical_screens, segments)
        };
        let mut portals = self.shared.edge_portals.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *portals = physical;
        Ok(())
    }

    fn release_to_local(&mut self, screen_id: &ScreenId, x: i32, y: i32) -> Result<(), PlatformError> {
        let screens = enumerate_physical_screens()?;
        let screen = screens
            .iter()
            .find(|screen| &screen.id == screen_id)
            .ok_or(PlatformError::Unsupported("release_to_local target screen is not present on Windows desktop"))?;
        let (physical_x, physical_y) = geometry::logical_to_physical_point(screen, x, y);
        let margin =
            geometry::ANTI_BOUNCE_INWARD_PX.min((screen.w - 1).max(0) / 2).min((screen.h - 1).max(0) / 2).max(0);
        let clamped_x = physical_x.clamp(screen.x + margin, screen.right() - 1 - margin);
        let clamped_y = physical_y.clamp(screen.y + margin, screen.bottom() - 1 - margin);
        // SAFETY: `SetCursorPos` 只接受两个像素坐标整数，无指针参数；坐标已夹紧到该屏幕物理范围内，
        // 返回 0 表示失败并转为携带 `last_os_error` 的 `PlatformError`。
        if unsafe { SetCursorPos(clamped_x, clamped_y) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    fn capabilities(&self) -> CaptureCapabilities {
        CaptureCapabilities::FULL
    }
}

impl Drop for WindowsEdgeCapture {
    fn drop(&mut self) {
        let hwnd = self.shared.hwnd.swap(0, Ordering::SeqCst);
        if hwnd != 0 {
            // SAFETY: `hwnd` 是捕获消息线程发布到 `shared.hwnd` 的有效窗口句柄值；`PostMessageW`
            // 只投递 `WM_CAPTURE_STOP` 给该窗口线程，由 `capture_wnd_proc` 销毁窗口并退出消息循环，
            // 不涉及指针参数。
            unsafe { PostMessageW(hwnd as HWND, WM_CAPTURE_STOP, 0, 0) };
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
