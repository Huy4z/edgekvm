//! Windows 纯文本剪贴板：`HWND_MESSAGE` 隐藏窗 + `AddClipboardFormatListener` + 专用 OS 线程。
//!
//! 线程模型（所有权单一、无跨 FFI 借用）：
//! - `ClipThreadState` 只存在于 `run_clipboard_thread` 的栈帧局部变量中，**从不借给 Win32 回调**；
//! - 窗口过程 `clipboard_wnd_proc` 只做两件事：`WM_CLIPBOARDUPDATE` 置位原子标志，
//!   `WM_CLIPBOARD_STOP` 销毁窗口；它不创建任何 `&mut`、不访问状态；
//! - 阻塞式 Win32 调用只在专用 OS 线程 `edgekvm-win-clipboard` 上执行；停止后立即拒绝所有未开始请求；
//! - 事件通道使用原子合并的最新值通道（绝无空通知假 `Closed`），读写上限为独立原子配置。

use std::io;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use tokio::sync::mpsc::Receiver;
use tokio::sync::oneshot;
use windows_sys::Win32::Foundation::{GlobalFree, HWND, LPARAM, LRESULT, WPARAM};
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
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetWindowLongPtrW, HWND_MESSAGE,
    IsWindow, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage, QS_ALLINPUT,
    RegisterClassExW, SetWindowLongPtrW, TranslateMessage, WM_APP, WM_CLIPBOARDUPDATE, WM_DESTROY, WM_QUIT,
    WNDCLASSEXW,
};

use super::clipboard_client::ClipboardShared;
use super::clipboard_logic::{
    CF_EDGEKVM_SELF_NAME, ClipboardFilter, LatestEventSender, RetryPolicy, check_write_within_limit,
    retry_with_backoff, scan_and_decode_utf16, wire_to_windows_clipboard_utf16,
};
use super::clipboard_worker::{
    ClipThreadState, handle_clipboard_request, handle_clipboard_update, notify_clipboard_update, reject_request_closed,
};
use crate::{ClipboardChange, PlatformError};

const WINDOW_CLASS_NAME: &str = "EdgeKVMClipboardWindow";
const WM_CLIPBOARD_STOP: u32 = WM_APP + 1;
const WM_CLIPBOARD_WAKE: u32 = WM_APP + 2;
const CF_UNICODETEXT: u32 = 13;
pub(super) const REQUEST_QUEUE: usize = 8;
static CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);

pub(super) enum ClipboardRequest {
    Read { reply: oneshot::Sender<Result<Option<String>, PlatformError>> },
    Write { text: String, reply: oneshot::Sender<Result<(), PlatformError>> },
}

pub(super) struct ClipboardLock;

impl Drop for ClipboardLock {
    fn drop(&mut self) {
        // SAFETY: `ClipboardLock` 仅在 `open_clipboard` 成功返回后构造，当前线程持有 `OpenClipboard`
        // 打开的剪贴板锁；`CloseClipboard` 在同一线程配对释放，无指针参数。
        unsafe { CloseClipboard() };
    }
}

pub(super) fn clipboard_sequence_number() -> u64 {
    // SAFETY: `GetClipboardSequenceNumber` 无参数，仅返回单调递增序列号，不涉及指针或所有权。
    u64::from(unsafe { GetClipboardSequenceNumber() })
}

pub(super) fn open_clipboard(hwnd: HWND, policy: &RetryPolicy) -> Option<ClipboardLock> {
    retry_with_backoff(
        policy,
        || {
            // SAFETY: `hwnd` 是当前剪贴板消息线程创建的 `HWND_MESSAGE` 窗口句柄；`OpenClipboard`
            // 只接收句柄值且由本专用线程调用，退避 `thread::sleep` 也在该线程执行。
            if unsafe { OpenClipboard(hwnd) } != 0 { Some(ClipboardLock) } else { None }
        },
        thread::sleep,
    )
}

/// 在已持有剪贴板锁的前提下读取 `CF_UNICODETEXT`：
/// 与跨平台纯逻辑共享 `scan_and_decode_utf16`：超大 `GlobalSize` 在 `GlobalLock` 前拦截；
/// 锁定后先用受限裸指针逐单元读取至首个 NUL（先校验 `isize::MAX` 与分配范围），
/// 确认有效前缀后再拷贝并立即 `GlobalUnlock`，最后按完整规范化 UTF-8 字节数判限。
pub(super) fn read_contents_locked(
    self_format: u32,
    max_bytes: usize,
) -> Result<(Option<String>, bool), PlatformError> {
    // SAFETY: 当前线程已持有 `ClipboardLock`；`IsClipboardFormatAvailable` 仅接受格式 ID。
    let has_marker = self_format != 0 && unsafe { IsClipboardFormatAvailable(self_format) } != 0;
    // SAFETY: 同上，`CF_UNICODETEXT` 为系统格式常量，无指针参数。
    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
        return Ok((None, has_marker));
    }
    // SAFETY: 持有剪贴板锁时 `GetClipboardData` 返回系统托管的 HGLOBAL（不转移所有权），
    // 在 `CloseClipboard` 之前有效；空句柄在下方判空。
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
    if handle.is_null() {
        return Ok((None, has_marker));
    }
    // SAFETY: `handle` 为刚取得的有效 HGLOBAL，`GlobalSize` 只查询分配字节容量，不加锁不转移所有权。
    let size = unsafe { GlobalSize(handle) };
    let text = scan_and_decode_utf16(size, max_bytes, |capacity_units| {
        let alloc_units = size / std::mem::size_of::<u16>();
        let max_addressable_units = (isize::MAX as usize) / std::mem::size_of::<u16>();
        let scan_limit = capacity_units.min(alloc_units);
        if scan_limit > max_addressable_units {
            return Err(PlatformError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "clipboard CF_UNICODETEXT scan range exceeds addressable isize::MAX",
            )));
        }
        // SAFETY: 持有剪贴板锁且 `handle` 有效；`GlobalLock` 返回只读内存指针并由下方同线程
        // `GlobalUnlock` 配对解锁，锁期间系统不会修改该缓冲区。
        let raw = unsafe { GlobalLock(handle) }.cast::<u16>();
        if raw.is_null() {
            return Ok(None);
        }
        // 先用受限裸指针逐单元扫描至首个 NUL，绝不直接按 `GlobalSize` 构造 `&[u16]`
        // （`GlobalSize` 无法证明首个 NUL 之后的填充字节已初始化）。
        let mut end: Option<usize> = None;
        let mut index = 0usize;
        while index < scan_limit {
            // SAFETY: 已在循环前确认 `scan_limit <= size / 2` 且 `scan_limit * 2 <= isize::MAX`，
            // `index < scan_limit` 保证 `raw.add(index)` 位于有效分配内且不溢出 `isize`；
            // 使用 `read_unaligned` 逐单元安全读取该 `u16`。
            let unit = unsafe { raw.add(index).read_unaligned() };
            if unit == 0 {
                end = Some(index);
                break;
            }
            index += 1;
        }
        let prefix = match end {
            None => Err(PlatformError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "clipboard CF_UNICODETEXT has no NUL terminator within the allowed capacity",
            ))),
            Some(0) => Ok(None),
            Some(end) => {
                // `0..end` 已逐单元读取验证为已初始化非零码元且 `end <= scan_limit <= max_addressable_units`。
                let mut copied = Vec::with_capacity(end);
                if (raw as usize).is_multiple_of(std::mem::align_of::<u16>()) {
                    // SAFETY: `raw` 对齐到 `u16`，`0..end` 均已逐单元读取验证已初始化且位于
                    // `GlobalLock` 锁定的 `GlobalSize` 分配内（`end * 2 <= isize::MAX`），只在解锁前只读拷贝。
                    let slice = unsafe { std::slice::from_raw_parts(raw, end) };
                    copied.extend_from_slice(slice);
                } else {
                    for i in 0..end {
                        // SAFETY: 同上，`i < end <= scan_limit <= max_addressable_units`，逐单元复制。
                        copied.push(unsafe { raw.add(i).read_unaligned() });
                    }
                }
                Ok(Some(copied))
            }
        };
        // SAFETY: 与上方 `GlobalLock` 在同一线程配对解锁同一 HGLOBAL；解锁后不再访问 `raw`。
        unsafe { GlobalUnlock(handle) };
        prefix
    })?;
    Ok((text, has_marker))
}

fn alloc_moveable_bytes(bytes: &[u8], zero_init: bool) -> Result<*mut core::ffi::c_void, PlatformError> {
    let flags = if zero_init { GMEM_MOVEABLE | GMEM_ZEROINIT } else { GMEM_MOVEABLE };
    // SAFETY: `GlobalAlloc` 按给定长度分配可移动全局内存；调用方负责在未移交 `SetClipboardData` 时 `GlobalFree`。
    let hmem = unsafe { GlobalAlloc(flags, bytes.len()) };
    if hmem.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: `hmem` 是刚分配的有效 HGLOBAL，`GlobalLock` 返回可写指针；失败时立即 `GlobalFree`。
    let ptr = unsafe { GlobalLock(hmem) }.cast::<u8>();
    if ptr.is_null() {
        // SAFETY: `hmem` 尚未移交系统，本函数负责释放。
        unsafe { GlobalFree(hmem) };
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: `ptr` 指向 `bytes.len()` 字节独立可写内存，与 `bytes` 不重叠，拷贝后同线程立即解锁。
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        GlobalUnlock(hmem);
    }
    Ok(hmem)
}

pub(super) fn write_contents_locked(self_format: u32, text: &str, max_bytes: usize) -> Result<(), PlatformError> {
    check_write_within_limit(text, max_bytes)?;
    let units = wire_to_windows_clipboard_utf16(text);
    let byte_len = units
        .len()
        .checked_mul(std::mem::size_of::<u16>())
        .ok_or(PlatformError::ClipboardTooLarge { byte_len: usize::MAX, max_bytes })?;
    // SAFETY: `GlobalAlloc(GMEM_MOVEABLE, byte_len)` 按校验后的字节长度分配可移动全局内存。
    let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) };
    if hmem.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: `hmem` 是刚分配的有效 HGLOBAL，`GlobalLock` 返回可写指针。
    let dst = unsafe { GlobalLock(hmem) }.cast::<u16>();
    if dst.is_null() {
        // SAFETY: 尚未移交 `SetClipboardData`，失败路径释放 `hmem`。
        unsafe { GlobalFree(hmem) };
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: `dst` 覆盖 `units.len()` 个可写 `u16`，与 `units` 不重叠，写入后同线程立即解锁。
    unsafe {
        ptr::copy_nonoverlapping(units.as_ptr(), dst, units.len());
        GlobalUnlock(hmem);
    }
    let marker = if self_format != 0 { alloc_moveable_bytes(&[1u8], true).ok() } else { None };
    // SAFETY: 调用方已持有剪贴板锁；`EmptyClipboard` 无指针参数，文本与标记已就绪后才清空旧内容。
    if unsafe { EmptyClipboard() } == 0 {
        // SAFETY: `hmem` 与 `marker` 均未移交系统，失败路径释放。
        unsafe {
            GlobalFree(hmem);
            if let Some(m) = marker {
                GlobalFree(m);
            }
        }
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: `hmem` 已解锁；`SetClipboardData` 成功时系统接管所有权，返回空指针时由本函数释放。
    if unsafe { SetClipboardData(CF_UNICODETEXT, hmem) }.is_null() {
        // SAFETY: 失败路径释放未移交的 `hmem` 与 `marker`。
        unsafe {
            GlobalFree(hmem);
            if let Some(m) = marker {
                GlobalFree(m);
            }
        }
        return Err(io::Error::last_os_error().into());
    }
    if let Some(m) = marker {
        // SAFETY: 成功后系统接管 `m` 的所有权，失败时由本函数释放。
        if unsafe { SetClipboardData(self_format, m) }.is_null() {
            // SAFETY: 未移交系统，释放以免泄漏。
            unsafe { GlobalFree(m) };
        }
    }
    Ok(())
}

/// 剪贴板消息窗的窗口过程（`HWND_MESSAGE` 窗口）。
///
/// # Safety
/// 仅由 Win32 在创建该窗口的专用消息线程派发调用；`GWLP_USERDATA` 仅存放指向栈上 `Arc<ClipboardShared>`
/// 的只读指针（窗口销毁前清零，且窗口过程仅执行原子写，不访问任何 `&mut` 状态）。
unsafe extern "system" fn clipboard_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            // SAFETY: 读取本线程窗口 `GWLP_USERDATA` 中的 `*const ClipboardShared`（窗口销毁前有效）。
            let shared_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const ClipboardShared;
            if !shared_ptr.is_null() {
                // SAFETY: `shared_ptr` 指向活到窗口销毁之后的 `ClipboardShared`，且仅执行原子写入。
                notify_clipboard_update(unsafe { &*shared_ptr });
            }
            0
        }
        WM_CLIPBOARD_STOP => {
            // SAFETY: `hwnd` 是本线程窗口；先清 `GWLP_USERDATA`、移监听再销毁窗口。
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                RemoveClipboardFormatListener(hwnd);
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            // SAFETY: 清零 `GWLP_USERDATA` 并投递 `WM_QUIT` 结束本线程消息循环。
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                PostQuitMessage(0);
            }
            0
        }
        // SAFETY: 未处理消息原样转发给 `DefWindowProcW`，线程上下文一致。
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn register_window_class(
    class_name: &[u16],
    hinstance: windows_sys::Win32::Foundation::HINSTANCE,
) -> Result<(), String> {
    if CLASS_REGISTERED.load(Ordering::SeqCst) {
        return Ok(());
    }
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
    // SAFETY: `wc.lpszClassName` 指向以 NUL 结尾且调用期存活的 UTF-16 `class_name`；错误 1410 表示已注册。
    if unsafe { RegisterClassExW(&wc) } == 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(1410) {
            return Err(format!("RegisterClassExW failed: {err}"));
        }
    }
    CLASS_REGISTERED.store(true, Ordering::SeqCst);
    Ok(())
}

fn run_clipboard_thread(
    shared: Arc<ClipboardShared>,
    events_tx: LatestEventSender<Result<ClipboardChange, PlatformError>>,
    requests_rx: Receiver<ClipboardRequest>,
    ready_tx: std::sync::mpsc::Sender<Result<(), String>>,
) {
    struct ExitNotifier(Arc<ClipboardShared>);
    impl Drop for ExitNotifier {
        fn drop(&mut self) {
            self.0.mark_exited();
        }
    }
    let _exit_notifier = ExitNotifier(shared.clone());

    let class_name: Vec<u16> = WINDOW_CLASS_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `GetModuleHandleW(null)` 返回当前进程主模块句柄，无指针解引用。
    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
    if let Err(message) = register_window_class(&class_name, hinstance) {
        let _ = ready_tx.send(Err(message));
        return;
    }
    // SAFETY: `class_name` 以 NUL 结尾且本调用期存活；`HWND_MESSAGE` 在本线程创建隐藏消息窗。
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
    // SAFETY: `format_units` 是以 NUL 结尾的 UTF-16 字符串，仅在调用期间只读访问。
    let self_format = unsafe { RegisterClipboardFormatW(format_units.as_ptr()) };
    if self_format == 0 {
        let message = format!("RegisterClipboardFormatW failed: {}", io::Error::last_os_error());
        // SAFETY: `hwnd` 是本线程刚创建的窗口，失败路径销毁。
        unsafe { DestroyWindow(hwnd) };
        let _ = ready_tx.send(Err(message));
        return;
    }
    // SAFETY: `hwnd` 是本线程窗口，向本线程消息队列登记剪贴板变化监听。
    if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
        let message = format!("AddClipboardFormatListener failed: {}", io::Error::last_os_error());
        // SAFETY: 登记失败，销毁本线程创建的窗口。
        unsafe { DestroyWindow(hwnd) };
        let _ = ready_tx.send(Err(message));
        return;
    }
    let shared_ptr = Arc::as_ptr(&shared);
    // SAFETY: `shared` 由本栈帧 `Arc` 保活到窗口销毁之后，窗口过程仅读取原子字段。
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, shared_ptr as isize) };
    shared.hwnd.store(hwnd as isize, Ordering::SeqCst);
    shared.self_format.store(self_format, Ordering::SeqCst);
    if ready_tx.send(Ok(())).is_err() {
        // SAFETY: 调用方已放弃；清理 `GWLP_USERDATA`、移除监听并销毁窗口。
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            RemoveClipboardFormatListener(hwnd);
            DestroyWindow(hwnd);
        }
        shared.hwnd.store(0, Ordering::SeqCst);
        return;
    }
    let mut state = ClipThreadState {
        hwnd,
        self_format,
        filter: ClipboardFilter::new(),
        events_tx,
        requests_rx,
        retry: RetryPolicy::default(),
        shared: shared.clone(),
    };
    loop {
        if shared.stop_requested.load(Ordering::SeqCst) {
            break;
        }
        if shared.woken.swap(false, Ordering::SeqCst) {
            handle_clipboard_update(&mut state);
        }
        while let Ok(request) = state.requests_rx.try_recv() {
            handle_clipboard_request(&mut state, request);
            if shared.stop_requested.load(Ordering::SeqCst) {
                break;
            }
        }
        if shared.stop_requested.load(Ordering::SeqCst) {
            break;
        }
        // SAFETY: 句柄数组为空（`nCount = 0`），仅等待本线程消息队列，100ms 超时保证定期检查停止标志。
        let _ = unsafe { MsgWaitForMultipleObjects(0, ptr::null(), 0, QS_ALLINPUT, 100) };
        if shared.stop_requested.load(Ordering::SeqCst) {
            break;
        }
        let mut msg = MSG::default();
        // SAFETY: `msg` 是栈上有效可写 `MSG`，`PeekMessageW` 非阻塞取出本线程消息。
        while unsafe { PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            if msg.message == WM_QUIT {
                shared.stop_requested.store(true, Ordering::SeqCst);
                break;
            }
            // SAFETY: `msg` 已由 `PeekMessageW` 填充，在本线程派发给 `clipboard_wnd_proc`。
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    // 停止后立即拒绝全部尚未开始的排队请求（不再发起阻塞式 OpenClipboard）。
    state.requests_rx.close();
    while let Ok(request) = state.requests_rx.try_recv() {
        reject_request_closed(request);
    }
    // SAFETY: 若窗口尚未销毁，清零 `GWLP_USERDATA`、移除监听并销毁，确保退出后无悬空回调。
    unsafe {
        if IsWindow(hwnd) != 0 {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            RemoveClipboardFormatListener(hwnd);
            DestroyWindow(hwnd);
        }
    }
    shared.hwnd.store(0, Ordering::SeqCst);
}

pub(super) fn spawn_clipboard_thread(
    shared: Arc<ClipboardShared>,
    events_tx: LatestEventSender<Result<ClipboardChange, PlatformError>>,
    requests_rx: Receiver<ClipboardRequest>,
) -> std::io::Result<JoinHandle<()>> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let thread = thread::Builder::new()
        .name("edgekvm-win-clipboard".into())
        .spawn(move || run_clipboard_thread(shared, events_tx, requests_rx, ready_tx))?;
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(thread),
        Ok(Err(message)) => {
            let _ = thread.join();
            Err(io::Error::other(message))
        }
        Err(_) => {
            let _ = thread.join();
            Err(io::Error::other("clipboard thread exited before ready"))
        }
    }
}

pub(super) fn post_wake(hwnd: isize) -> bool {
    let hwnd = hwnd as HWND;
    if hwnd.is_null() {
        return false;
    }
    // SAFETY: `hwnd` 是本模块专用剪贴板线程发布的有效窗口句柄值，已在上方判空；
    // `PostMessageW` 仅向该窗口线程投递无指针参数的 `WM_CLIPBOARD_WAKE`。
    unsafe { PostMessageW(hwnd, WM_CLIPBOARD_WAKE, 0, 0) != 0 }
}

pub(super) fn post_stop(hwnd: isize) -> bool {
    let hwnd = hwnd as HWND;
    if hwnd.is_null() {
        return false;
    }
    // SAFETY: `hwnd` 是专用剪贴板线程发布的有效窗口句柄值；`PostMessageW` 仅投递 `WM_CLIPBOARD_STOP`。
    unsafe { PostMessageW(hwnd, WM_CLIPBOARD_STOP, 0, 0) != 0 }
}
