//! 平台能力抽象：本机屏组读取、共享边捕获、键鼠注入与文本剪贴板。
//!
//! 上层状态机和事件循环只面向四个正交接口编程：
//! - [`DisplayGroupProvider`] 读取**本机屏组**及变更通知；
//! - [`EdgeInputCapture`] 捕获**共享边**与输入事件，支持鼠标/键盘独立抓取掩码；
//! - [`InputInjector`] 注入键鼠、绝对入口落点与全量松键释放；
//! - [`TextClipboard`] 读写并监听纯文本剪贴板。
//!
//! 自动化测试走 `mock`（启用 `test-utils` feature）内存假设备；单机调试可用 [`NullCapture`] /
//! [`NullInjector`] / [`NullDisplayGroup`] / [`NullClipboard`]。

use thiserror::Error;

pub mod traits;

mod null;

pub use null::*;
pub use traits::*;

#[cfg(any(test, feature = "test-utils"))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub mod mock;

pub mod wayland;
pub mod windows;

#[cfg(target_os = "linux")]
pub mod linux_fallback;

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("permission denied opening {path}: {hint}")]
    PermissionDenied { path: String, hint: &'static str },
    #[error("no usable keyboard or mouse devices found under /dev/input")]
    NoDevices,
    #[error("capture stream closed")]
    Closed,
    #[error("platform I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsupported platform feature: {0}")]
    Unsupported(&'static str),
    #[error("desktop portal/backend unavailable: {0}")]
    Unavailable(String),
    #[error("input queue is full (backpressure)")]
    Backpressure,
    #[error("operation timed out: {0}")]
    Timeout(&'static str),
    #[error("clipboard payload {byte_len} bytes exceeds limit {max_bytes} bytes")]
    ClipboardTooLarge { byte_len: usize, max_bytes: usize },
}
