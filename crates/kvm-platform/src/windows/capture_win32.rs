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
    CreateWindowExW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetMessageW, MSG, PostMessageW, RegisterClassExW,
    SetCursorPos, SetWindowLongPtrW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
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
    unsafe { RegisterRawInputDevices(&remove, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32) };
}

fn run_capture_thread(shared: Arc<CaptureShared>, ready_tx: std::sync::mpsc::Sender<Result<(), String>>) {
    let class_name: Vec<u16> = WINDOW_CLASS_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    if let Err(message) = register_window_class(&class_name) {
        let _ = ready_tx.send(Err(message));
        return;
    }
    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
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
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, runtime_ptr as isize) };
    install_runtime(runtime_ptr);

    let rid = RAWINPUTDEVICE { usUsagePage: 0x01, usUsage: 0x02, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd };
    if unsafe { RegisterRawInputDevices(&rid, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32) } == 0 {
        let message = format!("RegisterRawInputDevices failed: {}", io::Error::last_os_error());
        install_runtime(ptr::null_mut());
        unsafe { DestroyWindow(hwnd) };
        shared.hwnd.store(0, Ordering::SeqCst);
        let _ = ready_tx.send(Err(message));
        return;
    }
    let mouse_hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), hinstance, 0) };
    let keyboard_hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), hinstance, 0) };
    if mouse_hook.is_null() || keyboard_hook.is_null() {
        let message = format!("SetWindowsHookExW failed: {}", io::Error::last_os_error());
        install_runtime(ptr::null_mut());
        if !mouse_hook.is_null() {
            unsafe { UnhookWindowsHookEx(mouse_hook) };
        }
        if !keyboard_hook.is_null() {
            unsafe { UnhookWindowsHookEx(keyboard_hook) };
        }
        remove_raw_input();
        unsafe { DestroyWindow(hwnd) };
        shared.hwnd.store(0, Ordering::SeqCst);
        let _ = ready_tx.send(Err(message));
        return;
    }
    if ready_tx.send(Ok(())).is_err() {
        install_runtime(ptr::null_mut());
        unsafe {
            UnhookWindowsHookEx(mouse_hook);
            UnhookWindowsHookEx(keyboard_hook);
            DestroyWindow(hwnd);
        }
        shared.hwnd.store(0, Ordering::SeqCst);
        return;
    }
    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
        if ret <= 0 {
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    install_runtime(ptr::null_mut());
    unsafe {
        UnhookWindowsHookEx(mouse_hook);
        UnhookWindowsHookEx(keyboard_hook);
    }
    remove_raw_input();
    unsafe { DestroyWindow(hwnd) };
    shared.hwnd.store(0, Ordering::SeqCst);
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
            unsafe { PostMessageW(hwnd as HWND, WM_CAPTURE_STOP, 0, 0) };
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
