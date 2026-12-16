//! 平台输入捕获与注入抽象。
//!
//! 上层状态机和事件循环只面向 [`InputCapture`] 和 [`InputEmulation`] 编程：
//! - Linux 下默认走内核 `evdev` + `uinput`（一期主路径）；
//! - 自动化测试走 [`mock`] 内存假设备；
//! - 单机调试或单向模式可搭配 [`NullCapture`] / [`NullEmulation`]；
//! - Windows 后端保留扩展位，二期按需补齐。

use std::future::Future;

use kvm_event::InputEvent;
use thiserror::Error;

pub mod mock;

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(target_os = "windows")]
pub mod windows;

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
}

/// 捕获本机物理键鼠输入，并支持按需独占抓取（吞掉本地响应）。
pub trait InputCapture: Send {
    /// 等待下一个规范化输入事件。实现必须支持在 `tokio::select!` 中安全取消。
    fn next_event(&mut self) -> impl Future<Output = Result<InputEvent, PlatformError>> + Send;

    /// `true` 表示独占抓取物理设备（发往远端）；`false` 表示归还给本机桌面。
    fn set_grab(&mut self, grab: bool) -> Result<(), PlatformError>;
}

/// 把远端传来的输入事件注入到本机操作系统。
pub trait InputEmulation: Send {
    fn inject(&mut self, event: InputEvent) -> Result<(), PlatformError>;
}

/// 空捕获端：永远不产生事件（用于仅接收模式或单机调试）。
#[derive(Debug, Default)]
pub struct NullCapture;

impl InputCapture for NullCapture {
    async fn next_event(&mut self) -> Result<InputEvent, PlatformError> {
        std::future::pending().await
    }

    fn set_grab(&mut self, _grab: bool) -> Result<(), PlatformError> {
        Ok(())
    }
}

/// 空注入端：丢弃所有注入事件（用于仅发送模式或单机调试）。
#[derive(Debug, Default)]
pub struct NullEmulation;

impl InputEmulation for NullEmulation {
    fn inject(&mut self, event: InputEvent) -> Result<(), PlatformError> {
        tracing::debug!(?event, "null emulation dropped event");
        Ok(())
    }
}
