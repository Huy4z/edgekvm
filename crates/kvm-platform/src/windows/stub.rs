//! 非 Windows 构建下的占位实现：保持 4 个平台类型在 Linux 也可被引用，但明确返回 `Unsupported`。

use kvm_event::InputEvent;
use kvm_layout::DisplayGroup;
use kvm_layout::ScreenId;

use crate::{
    CaptureCapabilities, CaptureEvent, ClipboardChange, DisplayGroupProvider, EdgeInputCapture, EdgePortalSegment,
    GrabMask, InputInjector, PlatformError, TextClipboard,
};

const UNSUPPORTED_DISPLAY: &str = "Windows display group provider requires a Windows target";
const UNSUPPORTED_CAPTURE: &str = "Windows edge input capture requires a Windows target";
const UNSUPPORTED_INJECT: &str = "Windows input injector requires a Windows target";
const UNSUPPORTED_CLIPBOARD: &str = "Windows text clipboard requires a Windows target";

pub struct WindowsDisplayGroupProvider;

impl WindowsDisplayGroupProvider {
    pub fn open() -> Result<Self, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_DISPLAY))
    }
}

impl DisplayGroupProvider for WindowsDisplayGroupProvider {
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

    fn update_edge_portals(&mut self, _segments: &[EdgePortalSegment]) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_CAPTURE))
    }

    fn release_to_local(&mut self, _screen_id: &ScreenId, _x: i32, _y: i32) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_CAPTURE))
    }

    fn capabilities(&self) -> CaptureCapabilities {
        CaptureCapabilities::FULL
    }
}

pub struct WindowsInputInjector;

impl WindowsInputInjector {
    pub fn open() -> Result<Self, PlatformError> {
        Err(PlatformError::Unsupported(UNSUPPORTED_INJECT))
    }
}

impl InputInjector for WindowsInputInjector {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn non_windows_stubs_report_unsupported() {
        assert!(matches!(WindowsDisplayGroupProvider::open(), Err(PlatformError::Unsupported(_))));
        assert!(matches!(WindowsEdgeCapture::open(), Err(PlatformError::Unsupported(_))));
        assert!(matches!(WindowsInputInjector::open(), Err(PlatformError::Unsupported(_))));
        assert!(matches!(WindowsTextClipboard::open(), Err(PlatformError::Unsupported(_))));
    }
}
