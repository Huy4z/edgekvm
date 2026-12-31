//! 假共享边捕获：可编排输入/跨边/逃生热键事件，并观测抓取掩码、共享边与归还光标调用。

use std::sync::{Arc, Mutex};

use kvm_event::InputEvent;
use kvm_layout::{EdgeSide, ScreenId};
use tokio::sync::mpsc;

use crate::{CaptureCapabilities, CaptureEvent, EdgeInputCapture, EdgePortalSegment, GrabMask, PlatformError};

/// 一次 `release_to_local` 调用的记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseCall {
    pub screen_id: ScreenId,
    pub x: i32,
    pub y: i32,
}

#[derive(Default)]
struct CaptureState {
    grab_mask: GrabMask,
    edge_portals: Vec<EdgePortalSegment>,
    releases: Vec<ReleaseCall>,
}

pub struct MockEdgeCapture {
    rx: mpsc::Receiver<CaptureEvent>,
    state: Arc<Mutex<CaptureState>>,
    capabilities: CaptureCapabilities,
}

#[derive(Clone)]
pub struct MockEdgeCaptureHandle {
    tx: mpsc::Sender<CaptureEvent>,
    state: Arc<Mutex<CaptureState>>,
}

impl MockEdgeCapture {
    /// 创建默认支持独立抓取掩码与共享边捕获的假捕获端。
    pub fn new() -> (Self, MockEdgeCaptureHandle) {
        Self::with_capabilities(CaptureCapabilities::FULL)
    }

    /// 创建上报指定能力的假捕获端（用于验证 Linux 兜底路径的能力声明）。
    pub fn with_capabilities(capabilities: CaptureCapabilities) -> (Self, MockEdgeCaptureHandle) {
        let (tx, rx) = mpsc::channel(256);
        let state = Arc::new(Mutex::new(CaptureState::default()));
        (Self { rx, state: state.clone(), capabilities }, MockEdgeCaptureHandle { tx, state })
    }
}

impl MockEdgeCaptureHandle {
    pub async fn push_event(&self, event: CaptureEvent) {
        self.tx.send(event).await.expect("mock capture receiver dropped");
    }

    pub async fn push_input(&self, event: InputEvent) {
        self.push_event(CaptureEvent::Input(event)).await;
    }

    pub async fn push_edge_crossed(
        &self,
        edge_id: impl Into<String>,
        screen_id: impl Into<ScreenId>,
        edge: EdgeSide,
        norm_pos_milli: u16,
    ) {
        self.push_event(CaptureEvent::EdgeCrossed {
            edge_id: edge_id.into(),
            screen_id: screen_id.into(),
            edge,
            norm_pos_milli,
        })
        .await;
    }

    pub async fn trigger_escape_hotkey(&self) {
        self.push_event(CaptureEvent::EscapeHotkeyTriggered).await;
    }

    pub async fn trigger_local_activity(&self) {
        self.push_event(CaptureEvent::LocalActivity).await;
    }

    pub fn grab_mask(&self) -> GrabMask {
        self.state.lock().unwrap().grab_mask
    }

    pub fn pointer_grabbed(&self) -> bool {
        self.grab_mask().pointer
    }

    pub fn keyboard_grabbed(&self) -> bool {
        self.grab_mask().keyboard
    }

    pub fn edge_portals(&self) -> Vec<EdgePortalSegment> {
        self.state.lock().unwrap().edge_portals.clone()
    }

    pub fn release_calls(&self) -> Vec<ReleaseCall> {
        self.state.lock().unwrap().releases.clone()
    }
}

impl EdgeInputCapture for MockEdgeCapture {
    async fn next_event(&mut self) -> Result<CaptureEvent, PlatformError> {
        self.rx.recv().await.ok_or(PlatformError::Closed)
    }

    fn set_grab_mask(&mut self, mask: GrabMask) -> Result<(), PlatformError> {
        self.state.lock().unwrap().grab_mask = mask;
        Ok(())
    }

    fn update_edge_portals(&mut self, segments: &[EdgePortalSegment]) -> Result<(), PlatformError> {
        self.state.lock().unwrap().edge_portals = segments.to_vec();
        Ok(())
    }

    fn release_to_local(&mut self, screen_id: &ScreenId, x: i32, y: i32) -> Result<(), PlatformError> {
        self.state.lock().unwrap().releases.push(ReleaseCall { screen_id: screen_id.clone(), x, y });
        Ok(())
    }

    fn capabilities(&self) -> CaptureCapabilities {
        self.capabilities
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_event::keycode::KEY_A;

    impl MockEdgeCapture {
        fn set_mask(&mut self, mask: GrabMask) {
            EdgeInputCapture::set_grab_mask(self, mask).unwrap();
        }
    }

    #[tokio::test]
    async fn mock_capture_records_independent_grab_modalities() {
        let (mut cap, handle) = MockEdgeCapture::new();
        assert_eq!(handle.grab_mask(), GrabMask::NONE);
        assert!(!handle.pointer_grabbed());
        assert!(!handle.keyboard_grabbed());

        cap.set_mask(GrabMask::POINTER);
        assert!(handle.pointer_grabbed());
        assert!(!handle.keyboard_grabbed());

        cap.set_mask(GrabMask::KEYBOARD);
        assert!(!handle.pointer_grabbed());
        assert!(handle.keyboard_grabbed());

        cap.set_mask(GrabMask::BOTH);
        assert!(handle.pointer_grabbed());
        assert!(handle.keyboard_grabbed());
    }

    #[tokio::test]
    async fn mock_capture_records_edge_portals_and_release_calls() {
        let (mut cap, handle) = MockEdgeCapture::new();
        let segments = vec![EdgePortalSegment {
            edge_id: "edge-1".into(),
            screen_id: ScreenId::from("main"),
            side: EdgeSide::Right,
            x1: 1920,
            y1: 0,
            x2: 1920,
            y2: 1080,
        }];
        cap.update_edge_portals(&segments).unwrap();
        assert_eq!(handle.edge_portals(), segments);

        cap.release_to_local(&ScreenId::from("main"), 12, 34).unwrap();
        let calls = handle.release_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].screen_id, ScreenId::from("main"));
        assert_eq!((calls[0].x, calls[0].y), (12, 34));
    }

    #[tokio::test]
    async fn mock_capture_streams_input_edge_crossing_escape_and_activity() {
        let (mut cap, handle) = MockEdgeCapture::new();
        handle.push_input(InputEvent::Key { code: KEY_A, pressed: true }).await;
        handle.push_edge_crossed("edge-1", "main", EdgeSide::Right, 500).await;
        handle.trigger_escape_hotkey().await;
        handle.trigger_local_activity().await;

        assert_eq!(
            cap.next_event().await.unwrap(),
            CaptureEvent::Input(InputEvent::Key { code: KEY_A, pressed: true })
        );
        assert_eq!(
            cap.next_event().await.unwrap(),
            CaptureEvent::EdgeCrossed {
                edge_id: "edge-1".into(),
                screen_id: ScreenId::from("main"),
                edge: EdgeSide::Right,
                norm_pos_milli: 500,
            }
        );
        assert_eq!(cap.next_event().await.unwrap(), CaptureEvent::EscapeHotkeyTriggered);
        assert_eq!(cap.next_event().await.unwrap(), CaptureEvent::LocalActivity);
    }

    #[test]
    fn mock_capture_reports_configured_capabilities() {
        let caps = CaptureCapabilities { independent_pointer_keyboard_grab: true, edge_portal_capture: false };
        let (cap, _handle) = MockEdgeCapture::with_capabilities(caps);
        assert_eq!(cap.capabilities(), caps);
        let (full, _handle) = MockEdgeCapture::new();
        assert_eq!(full.capabilities(), CaptureCapabilities::FULL);
    }
}
