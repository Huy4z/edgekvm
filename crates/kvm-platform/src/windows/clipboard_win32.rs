//! Windows 纯文本剪贴板：`HWND_MESSAGE` 隐藏窗 + `AddClipboardFormatListener` + 重试读写。

use std::io;
use std::ptr;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, RemoveClipboardFormatListener,
    SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetMessageW, GetWindowLongPtrW,
    HWND_MESSAGE, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SetWindowLongPtrW, TranslateMessage, WM_APP,
    WM_CLIPBOARDUPDATE, WM_DESTROY, WNDCLASSEXW,
};

use super::clipboard_logic::{
    CF_EDGEKVM_SELF_NAME, ClipboardFilter, ClipboardObservation, RetryPolicy, retry_with_backoff,
    windows_clipboard_to_wire, wire_to_windows_clipboard_utf16,
};
use crate::{ClipboardChange, PlatformError, TextClipboard};

const CF_UNICODETEXT: u32 = 13;
const WINDOW_CLASS_NAME: &str = "EdgeKVMClipboardWindow";
const WM_CLIPBOARD_STOP: u32 = WM_APP + 1;

struct ClipboardShared {
    hwnd: AtomicIsize,
    self_format: AtomicU32,
}

#[derive(Clone)]
struct ClipboardRuntime {
    hwnd: HWND,
    self_format: u32,
    filter: Arc<Mutex<ClipboardFilter>>,
    events: UnboundedSender<ClipboardChange>,
    retry: RetryPolicy,
}

struct ClipboardLock;

impl Drop for ClipboardLock {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

fn open_clipboard(hwnd: HWND, policy: &RetryPolicy) -> Option<ClipboardLock> {
    retry_with_backoff(
        policy,
        || {
            if unsafe { OpenClipboard(hwnd) } != 0 { Some(ClipboardLock) } else { None }
        },
        thread::sleep,
    )
}

fn read_contents_locked(self_format: u32) -> (Option<String>, bool) {
    let has_marker = self_format != 0 && unsafe { IsClipboardFormatAvailable(self_format) } != 0;
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
        return (None, has_marker);
    }
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
    if handle.is_null() {
        return (None, has_marker);
    }
    let size = unsafe { GlobalSize(handle) };
    if size < 2 {
        return (None, has_marker);
    }
    let raw = unsafe { GlobalLock(handle) }.cast::<u16>();
    if raw.is_null() {
        return (None, has_marker);
    }
    let units = unsafe { std::slice::from_raw_parts(raw, size / 2) };
    let text = windows_clipboard_to_wire(units);
    unsafe { GlobalUnlock(handle) };
    (text, has_marker)
}

fn write_contents_locked(self_format: u32, text: &str) -> Result<(), PlatformError> {
    if unsafe { EmptyClipboard() } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let units = wire_to_windows_clipboard_utf16(text);
    let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, units.len() * std::mem::size_of::<u16>()) };
    if hmem.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    let ptr = unsafe { GlobalLock(hmem) }.cast::<u16>();
    if ptr.is_null() {
        unsafe { GlobalFree(hmem) };
        return Err(io::Error::last_os_error().into());
    }
    unsafe {
        ptr::copy_nonoverlapping(units.as_ptr(), ptr, units.len());
        GlobalUnlock(hmem);
    }
    if unsafe { SetClipboardData(CF_UNICODETEXT, hmem) }.is_null() {
        unsafe { GlobalFree(hmem) };
        return Err(io::Error::last_os_error().into());
    }
    if self_format != 0 {
        let marker = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, 1) };
        if !marker.is_null() {
            let marker_ptr = unsafe { GlobalLock(marker) }.cast::<u8>();
            if marker_ptr.is_null() {
                unsafe { GlobalFree(marker) };
            } else {
                unsafe {
                    *marker_ptr = 1;
                    GlobalUnlock(marker);
                }
                if unsafe { SetClipboardData(self_format, marker) }.is_null() {
                    unsafe { GlobalFree(marker) };
                }
            }
        }
    }
    Ok(())
}

fn handle_clipboard_update(runtime: &ClipboardRuntime) {
    let sequence = u64::from(unsafe { GetClipboardSequenceNumber() });
    let Some(_lock) = open_clipboard(runtime.hwnd, &runtime.retry) else {
        tracing::debug!("OpenClipboard failed after bounded retries; dropping update");
        return;
    };
    let (text, has_marker) = read_contents_locked(runtime.self_format);
    let Some(text) = text else {
        return;
    };
    let observation =
        runtime.filter.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).observe(sequence, has_marker, &text);
    if let ClipboardObservation::External { text, sequence } = observation {
        let _ = runtime.events.send(ClipboardChange { text, sequence });
    }
}

unsafe extern "system" fn clipboard_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            let runtime_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const ClipboardRuntime;
            if !runtime_ptr.is_null() {
                handle_clipboard_update(unsafe { &*runtime_ptr });
            }
            0
        }
        WM_CLIPBOARD_STOP => {
            unsafe {
                RemoveClipboardFormatListener(hwnd);
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn run_clipboard_thread(
    shared: Arc<ClipboardShared>,
    filter: Arc<Mutex<ClipboardFilter>>,
    events: UnboundedSender<ClipboardChange>,
    ready_tx: std::sync::mpsc::Sender<Result<(), String>>,
) {
    let class_name: Vec<u16> = WINDOW_CLASS_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(clipboard_wnd_proc),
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
            let _ = ready_tx.send(Err(format!("RegisterClassExW failed: {err}")));
            return;
        }
    }
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            ptr::null_mut(),
            hinstance,
            ptr::null(),
        )
    };
    if hwnd.is_null() {
        let _ = ready_tx.send(Err(format!("CreateWindowExW failed: {}", io::Error::last_os_error())));
        return;
    }
    let format_units: Vec<u16> = CF_EDGEKVM_SELF_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    let self_format = unsafe { RegisterClipboardFormatW(format_units.as_ptr()) };
    if self_format == 0 {
        let message = format!("RegisterClipboardFormatW failed: {}", io::Error::last_os_error());
        unsafe { DestroyWindow(hwnd) };
        let _ = ready_tx.send(Err(message));
        return;
    }
    if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
        let message = format!("AddClipboardFormatListener failed: {}", io::Error::last_os_error());
        unsafe { DestroyWindow(hwnd) };
        let _ = ready_tx.send(Err(message));
        return;
    }
    shared.hwnd.store(hwnd as isize, Ordering::SeqCst);
    shared.self_format.store(self_format, Ordering::SeqCst);
    let runtime = ClipboardRuntime { hwnd, self_format, filter, events, retry: RetryPolicy::default() };
    let runtime_ptr = Box::into_raw(Box::new(runtime));
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, runtime_ptr as isize) };
    if ready_tx.send(Ok(())).is_err() {
        unsafe {
            RemoveClipboardFormatListener(hwnd);
            DestroyWindow(hwnd);
        }
        shared.hwnd.store(0, Ordering::SeqCst);
        drop(unsafe { Box::from_raw(runtime_ptr) });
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
    shared.hwnd.store(0, Ordering::SeqCst);
    drop(unsafe { Box::from_raw(runtime_ptr) });
}

/// Windows 纯文本剪贴板实现，内部完成自写标记与序列号去重。
pub struct WindowsTextClipboard {
    rx: UnboundedReceiver<ClipboardChange>,
    shared: Arc<ClipboardShared>,
    filter: Arc<Mutex<ClipboardFilter>>,
    thread: Option<JoinHandle<()>>,
}

impl WindowsTextClipboard {
    pub fn open() -> Result<Self, PlatformError> {
        let (events_tx, rx) = unbounded_channel();
        let filter = Arc::new(Mutex::new(ClipboardFilter::new()));
        let shared = Arc::new(ClipboardShared { hwnd: AtomicIsize::new(0), self_format: AtomicU32::new(0) });
        let thread_shared = shared.clone();
        let thread_filter = filter.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread = thread::Builder::new()
            .name("edgekvm-win-clipboard".into())
            .spawn(move || run_clipboard_thread(thread_shared, thread_filter, events_tx, ready_tx))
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
        Ok(Self { rx, shared, filter, thread: Some(thread) })
    }
}

impl TextClipboard for WindowsTextClipboard {
    async fn read_text(&self) -> Result<Option<String>, PlatformError> {
        let hwnd = self.shared.hwnd.load(Ordering::SeqCst) as HWND;
        if hwnd.is_null() {
            return Err(PlatformError::Closed);
        }
        let self_format = self.shared.self_format.load(Ordering::SeqCst);
        let Some(_lock) = open_clipboard(hwnd, &RetryPolicy::default()) else {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "OpenClipboard failed after bounded retries").into());
        };
        let (text, _) = read_contents_locked(self_format);
        Ok(text)
    }

    async fn write_text(&mut self, text: &str) -> Result<(), PlatformError> {
        let hwnd = self.shared.hwnd.load(Ordering::SeqCst) as HWND;
        if hwnd.is_null() {
            return Err(PlatformError::Closed);
        }
        let self_format = self.shared.self_format.load(Ordering::SeqCst);
        let Some(_lock) = open_clipboard(hwnd, &RetryPolicy::default()) else {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "OpenClipboard failed after bounded retries").into());
        };
        write_contents_locked(self_format, text)?;
        self.filter.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).note_self_write(text);
        Ok(())
    }

    async fn next_change(&mut self) -> Result<ClipboardChange, PlatformError> {
        self.rx.recv().await.ok_or(PlatformError::Closed)
    }
}

impl Drop for WindowsTextClipboard {
    fn drop(&mut self) {
        let hwnd = self.shared.hwnd.swap(0, Ordering::SeqCst);
        if hwnd != 0 {
            unsafe { PostMessageW(hwnd as HWND, WM_CLIPBOARD_STOP, 0, 0) };
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
