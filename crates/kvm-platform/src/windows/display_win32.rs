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
    let ok = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    if ok == 0 {
        tracing::debug!("SetProcessDpiAwarenessContext(PMv2) returned 0 (already set or unsupported)");
    }
}

unsafe extern "system" fn monitor_enum_proc(monitor: HMONITOR, _hdc: HDC, _rect: *mut RECT, lparam: LPARAM) -> BOOL {
    let screens = unsafe { &mut *(lparam as *mut Vec<PhysicalScreen>) };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    let ok = unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo as *mut _) };
    if ok == 0 {
        return 1;
    }
    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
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

unsafe extern "system" fn display_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CLOSE => {
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut DisplayThreadState;
            if !state_ptr.is_null() {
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
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn run_display_thread(
    state: Box<DisplayThreadState>,
    ready_tx: std::sync::mpsc::Sender<Result<(), String>>,
    hwnd_slot: Arc<AtomicIsize>,
) {
    let class_name: Vec<u16> = WINDOW_CLASS_NAME.encode_utf16().chain(std::iter::once(0)).collect();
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
    let registered = unsafe { RegisterClassExW(&wc) };
    if registered == 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(1410) {
            let _ = ready_tx.send(Err(format!("RegisterClassExW failed: {err}")));
            return;
        }
    }
    // 必须是不可见顶层窗口（而非 HWND_MESSAGE），否则收不到 WM_DISPLAYCHANGE 广播。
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
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize) };
    hwnd_slot.store(hwnd as isize, Ordering::SeqCst);
    if ready_tx.send(Ok(())).is_err() {
        unsafe { DestroyWindow(hwnd) };
        drop(unsafe { Box::from_raw(state_ptr) });
        hwnd_slot.store(0, Ordering::SeqCst);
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
    hwnd_slot.store(0, Ordering::SeqCst);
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
            unsafe { PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0) };
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
