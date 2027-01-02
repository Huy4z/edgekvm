//! Windows 10/11 平台适配：跨平台纯逻辑子模块 + `cfg(target_os = "windows")` Win32 实现。
//!
//! 纯逻辑子模块（扫描码、DPI 几何、注入状态机、剪贴板防回环）在所有平台都编译并跑单测；
//! Win32 FFI 模块只在 Windows 目标上编译，并在 Linux 下通过 `x86_64-pc-windows-gnu`
//! 交叉编译检查。
//!
//! Windows 权限边界（UIPI）：常规使用只需当前用户权限；普通完整性进程无法向管理员提权窗口
//! （任务管理器、管理员 PowerShell 等）注入键鼠，也无法触达 UAC 安全桌面与 `Win+L` 锁屏。
//! 此时 `SendInput` 返回 0，注入层只做有界重试并返回 [`crate::PlatformError::PermissionDenied`]，
//! 附带 [`injector_logic::UIPI_PERMISSION_HINT`] 提示，绝不无限重试。

pub mod capture_logic;
pub mod clipboard_logic;
pub mod geometry;
pub mod injector_logic;
pub mod scancode;

pub use injector_logic::UIPI_PERMISSION_HINT;

/// 写入注入事件 `dwExtraInfo` 的魔数，供低级钩子识别并放行本进程注入。
pub const EDGEKVM_MAGIC: usize = 0x4544_4745_4B56_4D00;

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod capture_hooks;
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod capture_win32;
#[cfg(target_os = "windows")]
mod clipboard_client;
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod clipboard_win32;
#[cfg(target_os = "windows")]
mod clipboard_worker;
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod display_win32;
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod injector_win32;

#[cfg(target_os = "windows")]
pub use capture_win32::WindowsEdgeCapture;
#[cfg(target_os = "windows")]
pub use clipboard_client::WindowsTextClipboard;
#[cfg(target_os = "windows")]
pub use display_win32::WindowsDisplayGroupProvider;
#[cfg(target_os = "windows")]
pub use injector_win32::WindowsInputInjector;

#[cfg(not(target_os = "windows"))]
mod stub;
#[cfg(not(target_os = "windows"))]
pub use stub::{WindowsDisplayGroupProvider, WindowsEdgeCapture, WindowsInputInjector, WindowsTextClipboard};
