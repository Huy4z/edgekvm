//! Windows 平台占位（二期扩展：PMv2 + 低级钩子/Raw Input + `SendInput` + 剪贴板监听）。
//!
//! 目标能力与 Wayland 主路径一致（独立键鼠抓取掩码 + OS 边缘屏障）；当前所有入口
//! 干净返回 [`PlatformError::Unsupported`]，等待 #21 填充真实 Win32 实现。

use kvm_event::InputEvent;
use kvm_layout::DisplayGroup;
use kvm_proto::ScreenId;

use crate::{
    BarrierSegment, CaptureCapabilities, CaptureEvent, ClipboardChange, DisplayGroupProvider, EdgeInputCapture,
    GrabMask, InputInjector, PlatformError, TextClipboard,
};

const UNSUPPORTED_DISPLAY: &str = "Windows display group provider is planned for Phase 2";
const UNSUPPORTED_CAPTURE: &str = "Windows edge input capture is planned for Phase 2";
const UNSUPPORTED_INJECT: &str = "Windows input injector is planned for Phase 2";
const UNSUPPORTED_CLIPBOARD: &str = "Windows text clipboard is planned for Phase 2";

pub struct WindowsDisplayGroup;

impl WindowsDisplayGroup {
    pub fn open() -> Result<Self, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_DISPLAY))
    }
}

impl DisplayGroupProvider for WindowsDisplayGroup {
    async fn current_display_group(&self) -> Result<DisplayGroup, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_DISPLAY))
    }

    async fn next_change(&mut self) -> Result<DisplayGroup, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_DISPLAY))
    }
}

pub struct WindowsEdgeCapture;

impl WindowsEdgeCapture {
    pub fn open() -> Result<Self, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_CAPTURE))
    }
}

impl EdgeInputCapture for WindowsEdgeCapture {
    async fn next_event(&mut self) -> Result<CaptureEvent, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_CAPTURE))
    }

    fn set_grab_mask(&mut self, _mask: GrabMask) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_CAPTURE))
    }

    fn update_barriers(&mut self, _segments: &[BarrierSegment]) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_CAPTURE))
    }

    fn release_to_local(&mut self, _screen_id: &ScreenId, _x: i32, _y: i32) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_CAPTURE))
    }

    fn capabilities(&self) -> CaptureCapabilities {
        CaptureCapabilities::FULL
    }
}

pub struct WindowsInjector;

impl WindowsInjector {
    pub fn open() -> Result<Self, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_INJECT))
    }
}

impl InputInjector for WindowsInjector {
    fn inject(&mut self, _event: InputEvent) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_INJECT))
    }

    fn warp_pointer(&mut self, _screen_id: &ScreenId, _logical_x: i32, _logical_y: i32) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_INJECT))
    }

    fn release_all(&mut self) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_INJECT))
    }
}

pub struct WindowsTextClipboard;

impl WindowsTextClipboard {
    pub fn open() -> Result<Self, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_CLIPBOARD))
    }
}

impl TextClipboard for WindowsTextClipboard {
    async fn read_text(&self) -> Result<Option<String>, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_CLIPBOARD))
    }

    async fn write_text(&mut self, _text: &str) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_CLIPBOARD))
    }

    async fn next_change(&mut self) -> Result<ClipboardChange, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_CLIPBOARD))
    }
}
