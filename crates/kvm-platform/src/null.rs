//! 空实现：用于仅接收/仅发送模式、单机调试或测试占位。

use std::future::pending;

use kvm_event::DeviceId;
use kvm_event::InputEvent;
use kvm_layout::DisplayGroup;
use kvm_layout::ScreenId;

use crate::{
    CaptureCapabilities, CaptureEvent, ClipboardChange, DisplayGroupProvider, EdgeInputCapture, EdgePortalSegment,
    GrabMask, InputInjector, PlatformError, TextClipboard,
};

/// 空本机屏组提供者：返回空屏组，永不上报变化。
#[derive(Debug, Default)]
pub struct NullDisplayGroup;

impl DisplayGroupProvider for NullDisplayGroup {
    async fn current_display_group(&self) -> Result<DisplayGroup, PlatformError> {
        Ok(DisplayGroup::new(DeviceId::default(), ScreenId::default(), Vec::new()))
    }

    async fn next_change(&mut self) -> Result<DisplayGroup, PlatformError> {
        pending::<Result<DisplayGroup, PlatformError>>().await
    }
}

/// 空捕获端：永远不产生事件，抓取与共享边调用都是无操作。
#[derive(Debug, Default)]
pub struct NullCapture;

impl EdgeInputCapture for NullCapture {
    async fn next_event(&mut self) -> Result<CaptureEvent, PlatformError> {
        pending::<Result<CaptureEvent, PlatformError>>().await
    }

    fn set_grab_mask(&mut self, _mask: GrabMask) -> Result<(), PlatformError> {
        Ok(())
    }

    fn update_edge_portals(&mut self, _segments: &[EdgePortalSegment]) -> Result<(), PlatformError> {
        Ok(())
    }

    fn release_to_local(&mut self, _screen_id: &ScreenId, _x: i32, _y: i32) -> Result<(), PlatformError> {
        Ok(())
    }

    fn capabilities(&self) -> CaptureCapabilities {
        CaptureCapabilities::default()
    }
}

/// 空注入端：丢弃所有注入事件。
#[derive(Debug, Default)]
pub struct NullInjector;

impl InputInjector for NullInjector {
    fn inject(&mut self, event: InputEvent) -> Result<(), PlatformError> {
        tracing::debug!(?event, "null injector dropped event");
        Ok(())
    }

    fn warp_pointer(&mut self, screen_id: &ScreenId, logical_x: i32, logical_y: i32) -> Result<(), PlatformError> {
        tracing::debug!(%screen_id, logical_x, logical_y, "null injector skipped pointer warp");
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), PlatformError> {
        Ok(())
    }
}

/// 空文本剪贴板：读取恒为空，写入无操作，永不通知变化。
#[derive(Debug, Default)]
pub struct NullClipboard;

impl TextClipboard for NullClipboard {
    async fn read_text(&self) -> Result<Option<String>, PlatformError> {
        Ok(None)
    }

    async fn write_text(&mut self, _text: &str) -> Result<(), PlatformError> {
        Ok(())
    }

    async fn next_change(&mut self) -> Result<ClipboardChange, PlatformError> {
        pending::<Result<ClipboardChange, PlatformError>>().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn null_injector_accepts_events_warps_and_release_all() {
        let mut injector = NullInjector;
        injector.inject(InputEvent::MouseMotion { dx: 1, dy: 2 }).unwrap();
        injector.warp_pointer(&ScreenId::from("main"), 10, 20).unwrap();
        injector.release_all().unwrap();
    }

    #[tokio::test]
    async fn null_display_and_clipboard_report_empty_state_and_never_change() {
        let mut display = NullDisplayGroup;
        let group = display.current_display_group().await.unwrap();
        assert!(group.screens.is_empty());
        assert!(tokio::time::timeout(Duration::from_millis(10), display.next_change()).await.is_err());

        let mut clipboard = NullClipboard;
        assert_eq!(clipboard.read_text().await.unwrap(), None);
        clipboard.write_text("ignored").await.unwrap();
        assert_eq!(clipboard.read_text().await.unwrap(), None);
        assert!(tokio::time::timeout(Duration::from_millis(10), clipboard.next_change()).await.is_err());
    }

    #[tokio::test]
    async fn null_capture_is_always_silent_and_accepts_control_calls() {
        let mut capture = NullCapture;
        assert_eq!(capture.capabilities(), CaptureCapabilities::default());
        capture.set_grab_mask(GrabMask::BOTH).unwrap();
        capture.update_edge_portals(&[]).unwrap();
        capture.release_to_local(&ScreenId::from("main"), 0, 0).unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(10), capture.next_event()).await.is_err());
    }
}
