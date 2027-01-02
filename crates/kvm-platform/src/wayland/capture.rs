//! `InputCapture` 门户 + EIS 捕获适配器：外轮廓共享边、会话恢复与逃生热键。

use kvm_event::DeviceId;
use kvm_layout::ScreenId;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::warn;

use super::capture_actor::{CaptureActor, CaptureCommand, establish_session, run_capture_actor};
use super::capture_logic::{CaptureRecoveryState, EisCaptureTranslator, WAYLAND_CAPTURE_CAPABILITIES};
use super::display::query_group;
use super::edge_portal_planner::plan_edge_portals;
use super::portal::PortalClient;
use super::session::RestoreTokenStore;
use crate::linux_fallback::EscapeHotkeyDetector;
use crate::{CaptureCapabilities, CaptureEvent, EdgeInputCapture, EdgePortalSegment, GrabMask, PlatformError};

const EVENT_QUEUE: usize = 2048;

/// Ubuntu GNOME Wayland 捕获适配器句柄。
pub struct WaylandEdgeCapture {
    cmd_tx: mpsc::UnboundedSender<CaptureCommand>,
    event_rx: mpsc::Receiver<CaptureEvent>,
    task: JoinHandle<()>,
}

impl WaylandEdgeCapture {
    /// 建立 InputCapture 会话、EIS Receiver 与初始空共享边配置并 Enable。
    pub async fn open(
        client: PortalClient,
        device_id: DeviceId,
        token_store: RestoreTokenStore,
    ) -> Result<Self, PlatformError> {
        let group = query_group(client.connection(), device_id, 1).await?;
        let (session, signals, eis, zone_set) = establish_session(&client, &token_store).await?;
        let (event_tx, event_rx) = mpsc::channel(EVENT_QUEUE);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut actor = CaptureActor {
            client,
            device_id,
            token_store,
            group,
            session,
            signals,
            eis: Some(eis),
            zone_set,
            desired_segments: Vec::new(),
            portals: Vec::new(),
            recovery: CaptureRecoveryState::new(),
            translator: EisCaptureTranslator::new(),
            escape: EscapeHotkeyDetector::new(),
            grab_mask: GrabMask::BOTH,
            active_activation: None,
            active_side: None,
            active_screen: None,
            event_tx,
        };
        actor.recovery.on_session_ready(zone_set);
        let planned = plan_edge_portals(&actor.group, &actor.desired_segments);
        let failed = actor.session.set_edge_portals(&planned, zone_set).await?;
        if !failed.is_empty() {
            warn!(?failed, "portal rejected initial edge portals");
        }
        actor.session.enable().await?;
        actor.portals = planned;
        let task = tokio::spawn(run_capture_actor(actor, cmd_rx));
        Ok(Self { cmd_tx, event_rx, task })
    }
}

impl Drop for WaylandEdgeCapture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl EdgeInputCapture for WaylandEdgeCapture {
    async fn next_event(&mut self) -> Result<CaptureEvent, PlatformError> {
        self.event_rx.recv().await.ok_or(PlatformError::Closed)
    }

    fn set_grab_mask(&mut self, mask: GrabMask) -> Result<(), PlatformError> {
        self.cmd_tx.send(CaptureCommand::SetGrabMask(mask)).map_err(|_| PlatformError::Closed)
    }

    fn update_edge_portals(&mut self, segments: &[EdgePortalSegment]) -> Result<(), PlatformError> {
        self.cmd_tx.send(CaptureCommand::UpdatePortals(segments.to_vec())).map_err(|_| PlatformError::Closed)
    }

    fn release_to_local(&mut self, screen_id: &ScreenId, x: i32, y: i32) -> Result<(), PlatformError> {
        self.cmd_tx
            .send(CaptureCommand::ReleaseToLocal { screen_id: screen_id.clone(), x, y })
            .map_err(|_| PlatformError::Closed)
    }

    fn capabilities(&self) -> CaptureCapabilities {
        WAYLAND_CAPTURE_CAPABILITIES
    }
}
