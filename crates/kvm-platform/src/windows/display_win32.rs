//! Windows 本机屏组读取：PMv2 + `EnumDisplayMonitors`/`GetDpiForMonitor` + 隐藏顶层窗热插拔监听。

use std::io;
use std::ptr;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use kvm_event::DeviceId;
use kvm_layout::DisplayGroup;
use kvm_layout::ScreenId;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetMessageW, GetWindowLongPtrW,
    MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SetWindowLongPtrW, TranslateMessage, WM_CLOSE, WM_DESTROY,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows_sys::core::BOOL;

use super::geometry::{self, PhysicalScreen};
use crate::{DisplayGroupProvider, PlatformError};

const MONITORINFOF_PRIMARY: u32 = 1;
const WINDOW_CLASS_NAME: &str = "EdgeKVMDisplayChangeWindow";

/// 开启 Per-Monitor DPI Awareness v2，避免 Windows 将屏幕/光标坐标虚拟化为 96 DPI 假坐标。
pub(crate) fn enable_per_monitor_v2() {
    // SAFETY: `SetProcessDpiAwarenessContext` 只接受预定义常量上下文句柄（不指向进程内存），
    // 无指针参数与所有权转移；返回值 0 表示失败（已设置或不支持），下方仅记录调试日志。
    let ok = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    if ok == 0 {
        tracing::debug!("SetProcessDpiAwarenessContext(PMv2) returned 0 (already set or unsupported)");
    }
}

/// `EnumDisplayMonitors` 的监视器枚举回调。
///
/// # Safety
/// 只能由 `EnumDisplayMonitors` 在同一线程同步回调，且 `lparam` 必须是 `enumerate_physical_screens`
/// 传入的、指向栈上 `Vec<PhysicalScreen>` 的指针（回调期间有效且独占可变借用）：
/// - `monitor` 是系统提供的有效 `HMONITOR`，仅在本次回调期间有效；
/// - `_hdc`/`_rect` 为系统提供且本函数不读取。
unsafe extern "system" fn monitor_enum_proc(monitor: HMONITOR, _hdc: HDC, _rect: *mut RECT, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` 由调用方 `enumerate_physical_screens` 传入为 `&mut screens as *mut _ as LPARAM`，
    // 指向调用栈上存活的 `Vec<PhysicalScreen>`；`EnumDisplayMonitors` 在本线程同步回调，期间该
    // 独占借用未被其他代码访问，因此可安全重建唯一的 `&mut Vec<PhysicalScreen>` 并向其 push。
    let screens = unsafe { &mut *(lparam as *mut Vec<PhysicalScreen>) };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `info.monitorInfo` 是栈上已初始化且 `cbSize` 正确的 `MONITORINFOEXW`；
    // `GetMonitorInfoW` 只向该缓冲区写入（最大不超过 `cbSize` 声明的大小），`monitor` 本次回调内有效。
    let ok = unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo as *mut _) };
    if ok == 0 {
        return 1;
    }
    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    // SAFETY: `dpi_x`/`dpi_y` 是栈上有效可写 `u32`；`monitor` 本次回调内有效，`MDT_EFFECTIVE_DPI` 为
    // 常量模式枚举值。返回 HRESULT，下方按 `>= 0` 判断成功并对异常值回落 96 DPI。
    let hr = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    let dpi = if hr >= 0 && dpi_x >= 48 { dpi_x } else { 96 };
    let len = info.szDevice.iter().position(|&unit| unit == 0).unwrap_or(info.szDevice.len());
    let id = String::from_utf16_lossy(&info.szDevice[..len]);
    let rc = info.monitorInfo.rcMonitor;
    screens.push(PhysicalScreen {
        id: ScreenId::from(id),
        x: rc.left,
        y: rc.top,
        w: rc.right - rc.left,
        h: rc.bottom - rc.top,
        dpi,
        primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
    });
    1
}

/// 枚举当前物理像素坐标下的所有屏幕（含负坐标与各屏有效 DPI）。
pub(crate) fn enumerate_physical_screens() -> Result<Vec<PhysicalScreen>, PlatformError> {
    let mut screens: Vec<PhysicalScreen> = Vec::new();
    // SAFETY: 空 `HDC` 与空裁剪矩形指针表示枚举全部屏幕；回调 `monitor_enum_proc` 与 `lparam`（指向
    // 栈上存活的 `Vec<PhysicalScreen>` 的可变指针）满足其前置条件，且 `EnumDisplayMonitors` 在返回前
    // 同步完成全部回调，回调结束后不再保留 `lparam`。
    let ok = unsafe {
        EnumDisplayMonitors(
            ptr::null_mut(),
            ptr::null(),
            Some(monitor_enum_proc),
            &mut screens as *mut Vec<PhysicalScreen> as LPARAM,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error().into());
    }
    if screens.is_empty() {
        return Err(PlatformError::Io(io::Error::other("EnumDisplayMonitors returned no screens")));
    }
    screens
        .sort_by(|left, right| right.primary.cmp(&left.primary).then_with(|| left.id.as_str().cmp(right.id.as_str())));
    Ok(screens)
}

fn build_current_group(device_id: DeviceId, display_rev: u64) -> Result<DisplayGroup, PlatformError> {
    let screens = enumerate_physical_screens()?;
    geometry::build_display_group(device_id, &screens, display_rev)
        .ok_or_else(|| PlatformError::Io(io::Error::other("no screens available for display group")))
}

struct DisplayThreadState {
    device_id: DeviceId,
    rev: Arc<AtomicU64>,
    latest: Arc<Mutex<DisplayGroup>>,
    tx: UnboundedSender<DisplayGroup>,
}

/// 显示变化消息窗的窗口过程。
///
/// # Safety
/// 只能由 Win32 在创建该窗口的线程（专用显示消息线程）派发调用：
/// - `hwnd` 是本线程创建的隐藏顶层窗口句柄；
/// - `GWLP_USERDATA` 槽位在窗口存续期间保存 `run_display_thread` 用 `Box::into_raw` 写入的
///   `&mut DisplayThreadState` 裸指针，并在窗口销毁后由该线程 `Box::from_raw` 回收。
unsafe extern "system" fn display_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CLOSE => {
            // SAFETY: `hwnd` 是本窗口过程对应的本线程窗口；销毁后不再有消息派发到本过程。
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            // SAFETY: `PostQuitMessage` 无指针参数，向本线程消息队列投递 WM_QUIT 以结束消息循环。
            unsafe { PostQuitMessage(0) };
            0
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            // SAFETY: `GetWindowLongPtrW` 读取本窗口 `GWLP_USERDATA` 槽位；该槽位由本线程在窗口创建
            // 时写入 `Box::into_raw(DisplayThreadState)`，并在窗口销毁后由同一线程回收。
            let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut DisplayThreadState;
            if !state_ptr.is_null() {
                // SAFETY: `state_ptr` 指向本线程通过 `Box::into_raw` 产出的有效 `DisplayThreadState`；
                // 窗口过程与消息循环都在同一线程执行，不会产生别名可变借用，且在回收前使用。
                let state = unsafe { &mut *state_ptr };
                let rev = state.rev.fetch_add(1, Ordering::SeqCst).saturating_add(1);
                match build_current_group(state.device_id, rev) {
                    Ok(group) => {
                        if let Ok(mut latest) = state.latest.lock() {
                            *latest = group.clone();
                        }
                        let _ = state.tx.send(group);
                    }
                    Err(err) => tracing::warn!("failed to re-enumerate Windows displays: {err}"),
                }
            }
            0
        }
        // SAFETY: 未处理的窗口消息按 Win32 约定原样转发给 `DefWindowProcW`；窗口与线程上下文一致。
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn run_display_thread(
    state: Box<DisplayThreadState>,
    ready_tx: std::sync::mpsc::Sender<Result<(), String>>,
    hwnd_slot: Arc<AtomicIsize>,
) {
    let class_name: Vec<u16> = WINDOW_CLASS_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `GetModuleHandleW(null)` 返回当前进程主模块句柄（空指针表示当前进程），只读句柄值，
    // 不涉及借用或所有权转移。
    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(display_wnd_proc),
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
    // SAFETY: `wc.lpszClassName` 指向本线程栈上以 NUL 结尾的 UTF-16 `class_name`（调用期间存活）；
    // `RegisterClassExW` 复制类名，错误码 1410 表示类已注册，可忽略并继续创建窗口。
    let registered = unsafe { RegisterClassExW(&wc) };
    if registered == 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(1410) {
            let _ = ready_tx.send(Err(format!("RegisterClassExW failed: {err}")));
            return;
        }
    }
    // 必须是不可见顶层窗口（而非 HWND_MESSAGE），否则收不到 WM_DISPLAYCHANGE 广播。
    // SAFETY: `class_name` 是以 NUL 结尾、在本线程栈上存活的有效 UTF-16 字符串且已用同一 `hinstance`
    // 注册；`WS_POPUP` + `WS_EX_TOOLWINDOW` 创建不可见顶层总窗口，父窗口/菜单/参数均传空值；
    // 窗口在本线程消息循环期间保持存活。
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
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
    let state_ptr = Box::into_raw(state);
    // SAFETY: `hwnd` 是本线程创建的窗口；`state_ptr` 是 `Box::into_raw` 产出的唯一所有权指针，
    // 在窗口销毁并结束消息循环后才由下方 `Box::from_raw` 回收，因此存入 `GWLP_USERDATA` 期间有效；
    // 仅本线程窗口过程读取它。
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize) };
    hwnd_slot.store(hwnd as isize, Ordering::SeqCst);
    if ready_tx.send(Ok(())).is_err() {
        // SAFETY: 调用方已放弃：先销毁本线程窗口，再回收 `state_ptr`（窗口销毁后不再有窗口过程回调
        // 访问它）。
        unsafe { DestroyWindow(hwnd) };
        // SAFETY: `state_ptr` 是 `Box::into_raw` 产出的唯一所有权指针，此前只存入已销毁窗口的槽位。
        drop(unsafe { Box::from_raw(state_ptr) });
        hwnd_slot.store(0, Ordering::SeqCst);
        return;
    }
    let mut msg = MSG::default();
    loop {
        // SAFETY: `msg` 是栈上有效可写的 `MSG`；`GetMessageW` 阻塞取本线程消息（`WM_DISPLAYCHANGE`/
        // `WM_DPICHANGED`/`WM_CLOSE` 等），空 hwnd 与 0 过滤范围表示接收本线程所有窗口消息。
        let ret = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
        if ret <= 0 {
            break;
        }
        // SAFETY: `msg` 已由 `GetMessageW` 填充；`TranslateMessage`/`DispatchMessageW` 在本线程
        // 派发给 `display_wnd_proc`，符合窗口过程线程归属约束。
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    // 退出消息循环不代表窗口必然已销毁（可能因错误、WM_QUIT 或外部销毁退出）：先清回调关联、
    // 销毁仍存活的窗口，确保窗口过程不会在 `state_ptr` 回收后继续被调用。
    // SAFETY: `hwnd` 是本线程创建的窗口；`IsWindow` 判断其是否仍存活，若存活则清空 `GWLP_USERDATA`
    // 并销毁（销毁后不再派发消息到窗口过程）；所有操作在本线程、窗口句柄有效范围内。
    unsafe {
        if windows_sys::Win32::UI::WindowsAndMessaging::IsWindow(hwnd) != 0 {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DestroyWindow(hwnd);
        }
    }
    hwnd_slot.store(0, Ordering::SeqCst);
    // SAFETY: 窗口已销毁（或从未存活于循环之后）且 `GWLP_USERDATA` 已清空，不再有窗口过程访问
    // `state_ptr`；`state_ptr` 由本函数唯一所有，`Box::from_raw` 回收其堆内存。
    drop(unsafe { Box::from_raw(state_ptr) });
}

/// Windows 本机屏组提供者：枚举物理屏幕并监听 `WM_DISPLAYCHANGE` / `WM_DPICHANGED`。
pub struct WindowsDisplayGroupProvider {
    rx: UnboundedReceiver<DisplayGroup>,
    latest: Arc<Mutex<DisplayGroup>>,
    hwnd_slot: Arc<AtomicIsize>,
    thread: Option<JoinHandle<()>>,
}

impl WindowsDisplayGroupProvider {
    pub fn open() -> Result<Self, PlatformError> {
        Self::with_device_id(DeviceId::default())
    }

    pub fn with_device_id(device_id: DeviceId) -> Result<Self, PlatformError> {
        enable_per_monitor_v2();
        let initial = build_current_group(device_id, 1)?;
        let latest = Arc::new(Mutex::new(initial));
        let rev = Arc::new(AtomicU64::new(1));
        let (tx, rx) = unbounded_channel();
        let hwnd_slot = Arc::new(AtomicIsize::new(0));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread_state = Box::new(DisplayThreadState { device_id, rev, latest: latest.clone(), tx });
        let thread_hwnd_slot = hwnd_slot.clone();
        let thread = thread::Builder::new()
            .name("edgekvm-display".into())
            .spawn(move || run_display_thread(thread_state, ready_tx, thread_hwnd_slot))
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
        Ok(Self { rx, latest, hwnd_slot, thread: Some(thread) })
    }
}

impl DisplayGroupProvider for WindowsDisplayGroupProvider {
    async fn current_display_group(&self) -> Result<DisplayGroup, PlatformError> {
        let latest = self.latest.lock().map_err(|_| PlatformError::Closed)?;
        Ok(latest.clone())
    }

    async fn next_change(&mut self) -> Result<DisplayGroup, PlatformError> {
        self.rx.recv().await.ok_or(PlatformError::Closed)
    }
}

impl Drop for WindowsDisplayGroupProvider {
    fn drop(&mut self) {
        let hwnd = self.hwnd_slot.swap(0, Ordering::SeqCst);
        if hwnd != 0 {
            // SAFETY: `hwnd` 是显示消息线程发布到 `hwnd_slot` 的有效窗口句柄值；`PostMessageW`
            // 只投递不携带指针的 `WM_CLOSE`，由该线程窗口过程销毁窗口并退出消息循环。
            unsafe { PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0) };
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
