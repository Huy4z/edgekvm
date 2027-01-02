//! `DaemonRuntime` 的平台、网络、配对、文本剪贴板与发现寻回事件处理器。

use std::net::SocketAddr;
use std::time::Instant;

use kvm_core::{LocalClipboardOutcome, PeerMessage};
use kvm_event::DeviceId;
use kvm_layout::{DisplayGroup, EdgeSide, ScreenId};
use kvm_platform::{
    CaptureEvent, ClipboardChange, DisplayGroupProvider, EdgeInputCapture, InputInjector, PlatformError, TextClipboard,
};
use kvm_proto::Frame;
use kvm_transport::{DiscoveryReport, PeerEvent};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::{DaemonRuntime, lock_trust_read, lock_trust_write};
use crate::daemon_clipboard::ClipboardTaskEvent;
use crate::daemon_pairing::PairingTaskEvent;
use crate::daemon_state::DaemonEvent;

pub(super) type DiscoveryScanMessage = Result<DiscoveryReport, String>;

fn rejected_crossing_local_xy(
    group: Option<&DisplayGroup>,
    screen_id: &ScreenId,
    edge: EdgeSide,
    norm_pos_milli: u16,
) -> (i32, i32) {
    let Some(screen) = group.and_then(|g| g.screen(screen_id).or_else(|| g.primary_screen())) else {
        return (0, 0);
    };
    let t = f64::from(norm_pos_milli.min(1000)) / 1000.0;
    let max_x = screen.w.saturating_sub(1).max(0);
    let max_y = screen.h.saturating_sub(1).max(0);
    match edge {
        EdgeSide::Left => (0, (t * f64::from(max_y)).round() as i32),
        EdgeSide::Right => (max_x, (t * f64::from(max_y)).round() as i32),
        EdgeSide::Top => ((t * f64::from(max_x)).round() as i32, 0),
        EdgeSide::Bottom => ((t * f64::from(max_x)).round() as i32, max_y),
    }
}

impl<D, C, I, B> DaemonRuntime<D, C, I, B>
where
    D: DisplayGroupProvider,
    C: EdgeInputCapture,
    I: InputInjector,
    B: TextClipboard,
{
    pub(super) async fn handle_capture_event(&mut self, ev: CaptureEvent) {
        let now = Instant::now();
        match ev {
            CaptureEvent::Input(input) => {
                let actions = self.engine.on_local_input(input, now);
                self.apply_actions(actions, now).await;
            }
            CaptureEvent::EdgeCrossed { edge_id, screen_id, edge, norm_pos_milli } => {
                let was_grabbed = self.last_grab.pointer;
                let actions = if self.engine.incoming_pointer_lease().is_some() {
                    if let Some(shared) = self.engine.workspace().shared_edges().into_iter().find(|se| se.id == edge_id)
                        && let Some(other) = shared.other_endpoint(&self.local_id).cloned()
                    {
                        self.engine.on_incoming_edge_handoff(
                            other.device_id,
                            other.screen_id,
                            other.side,
                            norm_pos_milli,
                        )
                    } else {
                        Vec::new()
                    }
                } else {
                    self.engine.on_local_edge_crossed(&edge_id, &screen_id, edge, norm_pos_milli, now)
                };
                self.apply_actions(actions, now).await;
                // 若本次跨边被拦截而未建立远端指针抓取，必须立即向平台释放激活，避免 GNOME Wayland 永久困住键鼠。
                if !was_grabbed && !self.last_grab.pointer {
                    let (lx, ly) = rejected_crossing_local_xy(
                        self.engine.workspace().group(&self.local_id),
                        &screen_id,
                        edge,
                        norm_pos_milli,
                    );
                    if let Err(err) = self.platform.capture.release_to_local(&screen_id, lx, ly) {
                        debug!(%screen_id, lx, ly, error = %err, "release_to_local after rejected edge crossing failed");
                    }
                }
            }
            CaptureEvent::EscapeHotkeyTriggered => {
                let actions = self.engine.emergency_escape(now);
                self.apply_actions(actions, now).await;
                let _ = self.platform.injector.release_all();
                self.emit(DaemonEvent::StateChanged);
            }
            CaptureEvent::LocalActivity => {
                let actions = self.engine.on_local_activity();
                self.apply_actions(actions, now).await;
            }
            CaptureEvent::SessionReset => {
                let actions = self.engine.emergency_escape(now);
                self.apply_actions(actions, now).await;
                let _ = self.platform.injector.release_all();
                self.sync_edge_portals();
                self.emit(DaemonEvent::StateChanged);
            }
        }
    }

    pub(super) async fn handle_peer_event(&mut self, event: PeerEvent) {
        let now = Instant::now();
        match event {
            PeerEvent::Connected { device_id, peer_addr, initiated_by_local } => {
                if initiated_by_local {
                    let mut store = lock_trust_write(&self.trust);
                    let _ = store.update_addrs_verified(device_id, peer_addr);
                } else {
                    self.refresh_responder_peer_ip(device_id, peer_addr);
                }
                let actions = self.engine.on_peer_connected(device_id, now);
                self.apply_actions(actions, now).await;
                self.sync_edge_portals();
                self.emit(DaemonEvent::PeerConnected { device_id, peer_addr });
                self.emit(DaemonEvent::StateChanged);
            }
            PeerEvent::Disconnected { device_id, reason } => {
                let actions = self.engine.on_peer_disconnected(device_id, now);
                self.apply_actions(actions, now).await;
                self.sync_edge_portals();
                self.emit(DaemonEvent::PeerDisconnected { device_id, reason: format!("{reason:?}") });
                self.emit(DaemonEvent::StateChanged);
            }
        }
    }

    pub(super) async fn handle_peer_frame(&mut self, from: DeviceId, frame: Frame) {
        let now = Instant::now();
        let message = match PeerMessage::try_from(frame) {
            Ok(msg) => msg,
            Err(err) => {
                debug!(?from, %err, "ignoring non-peer-group wire frame after running peer admission gate");
                let actions = self.engine.on_unsupported_message(from, now);
                if !actions.is_empty() {
                    self.apply_actions(actions, now).await;
                }
                return;
            }
        };
        let is_membership = matches!(message, PeerMessage::MembershipSync { .. });
        let is_layout = matches!(message, PeerMessage::DisplayGroupUpdate(_) | PeerMessage::LayoutSnapshot(_));
        let had_group = self.engine.workspace().group(&from).is_some();

        let actions = self.engine.on_message(from, message, now);
        self.apply_actions(actions, now).await;

        if is_membership {
            self.sync_membership_to_transport();
            self.persist_state();
            self.emit(DaemonEvent::StateChanged);
        }
        if is_layout {
            self.sync_edge_portals();
            if !had_group && self.engine.workspace().group(&from).is_some() {
                self.broadcast_layout_digest();
            }
            self.persist_state();
            self.emit(DaemonEvent::StateChanged);
        }
    }

    pub(super) async fn handle_pairing_event(&mut self, event: PairingTaskEvent) {
        match event {
            PairingTaskEvent::PromptReady { summary, decision_tx, ready_tx } => {
                self.pairing.on_prompt_ready(summary.clone(), decision_tx);
                self.emit(DaemonEvent::PairingRequested(summary));
                self.emit(DaemonEvent::StateChanged);
                if let Some(tx) = ready_tx {
                    let _ = tx.send(());
                }
            }
            PairingTaskEvent::Completed { session_id, outcome } => {
                self.pairing.finish_session(session_id);
                let now = Instant::now();
                let actions = self.engine.pair_device(
                    outcome.peer_device_id,
                    outcome.peer_name.clone(),
                    vec![outcome.peer_addr.to_string()],
                );
                self.sync_membership_to_transport();
                self.apply_actions(actions, now).await;
                self.persist_state();
                self.emit(DaemonEvent::PairingCompleted {
                    peer_device_id: outcome.peer_device_id,
                    peer_name: outcome.peer_name,
                });
                self.emit(DaemonEvent::StateChanged);
            }
            PairingTaskEvent::Failed { session_id, reason } => {
                self.pairing.finish_session(session_id);
                self.emit(DaemonEvent::PairingFailed { session_id, reason });
                self.emit(DaemonEvent::StateChanged);
            }
        }
    }

    pub(super) async fn handle_clipboard_task_event(
        &mut self,
        event: ClipboardTaskEvent,
        disc_tx: &mpsc::UnboundedSender<DiscoveryScanMessage>,
    ) {
        match event {
            ClipboardTaskEvent::Completed { text } => {
                match self.engine.on_remote_clipboard_text_received(text.rev, text.owner, text.text) {
                    Ok(actions) => self.apply_actions(actions, Instant::now()).await,
                    Err(err) => debug!(error = %err, "rejected completed clipboard payload"),
                }
            }
            ClipboardTaskEvent::Rejected { from, rev, reason } => {
                self.engine.clear_pending_clipboard_fetch();
                self.emit(DaemonEvent::ClipboardRejected { from, rev, reason });
            }
            ClipboardTaskEvent::Failed { from, reason } => {
                self.engine.clear_pending_clipboard_fetch();
                debug!(?from, %reason, "slow clipboard transfer failed");
            }
            ClipboardTaskEvent::SlowDialFailed { to, reason } => {
                debug!(?to, %reason, "slow channel dial failed; triggering discovery address refresh");
                self.spawn_discovery_scan(disc_tx);
            }
        }
    }

    pub(super) async fn handle_display_group_change(&mut self, mut new_group: DisplayGroup) {
        new_group.device_id = self.local_id;
        new_group.online = true;
        match self.engine.update_local_display_group(new_group) {
            Ok((_res, actions)) => {
                self.apply_actions(actions, Instant::now()).await;
                self.sync_edge_portals();
                self.persist_state();
                self.emit(DaemonEvent::StateChanged);
            }
            Err(err) => warn!(error = %err, "failed to apply local display group change"),
        }
    }

    /// 处理本机剪贴板变化；返回 `false` 表示后端不再支持监听，主循环应关闭剪贴板监听分支。
    pub(super) async fn handle_local_clipboard_change(&mut self, clip: Result<ClipboardChange, PlatformError>) -> bool {
        match clip {
            Ok(change) => {
                let (outcome, actions) = self.engine.on_local_clipboard_changed(&change.text, false);
                match outcome {
                    LocalClipboardOutcome::EmitOffer(meta) => {
                        self.clipboard_cache.store(meta.rev, change.text);
                        self.apply_actions(actions, Instant::now()).await;
                    }
                    LocalClipboardOutcome::TooLarge { byte_len, max_bytes } => {
                        self.emit(DaemonEvent::ClipboardSkipped { byte_len, max_bytes });
                    }
                    _ => {}
                }
                true
            }
            Err(PlatformError::ClipboardTooLarge { byte_len, max_bytes }) => {
                if self.engine.switches().can_sync_clipboard() {
                    self.emit(DaemonEvent::ClipboardSkipped { byte_len, max_bytes });
                }
                true
            }
            Err(PlatformError::Unsupported(reason)) => {
                warn!(%reason, "clipboard watch unsupported by backend; disabling clipboard watch branch");
                false
            }
            Err(err) => {
                warn!(error = %err, "clipboard watch ended with error; disabling clipboard watch branch");
                false
            }
        }
    }

    /// 当响应方观察到发起方连接来源 IP 变更时，保留其已知监听端口并把新 IP 置前同步到信任库与连接池，
    /// 避免发起方 DHCP 换 IP 后响应方回拨慢通道继续打到旧 IP。
    fn refresh_responder_peer_ip(&self, device_id: DeviceId, peer_addr: SocketAddr) {
        let mut updated_addrs: Option<Vec<SocketAddr>> = None;
        {
            let mut store = lock_trust_write(&self.trust);
            if let Some(record) = store.peer(device_id)
                && let Some(&first) = record.last_addrs.first()
                && first.ip() != peer_addr.ip()
            {
                let refreshed = SocketAddr::new(peer_addr.ip(), first.port());
                let mut addrs = vec![refreshed];
                for addr in &record.last_addrs {
                    if !addrs.contains(addr) {
                        addrs.push(*addr);
                    }
                }
                let _ = store.update_addrs_verified(device_id, refreshed);
                updated_addrs = Some(addrs);
            }
        }
        if let Some(addrs) = updated_addrs {
            self.pool.upsert_trusted_peer(device_id, addrs);
        }
    }

    fn spawn_discovery_scan(&mut self, disc_tx: &mpsc::UnboundedSender<DiscoveryScanMessage>) {
        if self.discovery_reconnect_inflight {
            return;
        }
        self.last_discovery_reconnect = Instant::now();
        self.discovery_reconnect_inflight = true;
        let discovery = self.discovery.clone();
        let timeout = self.config.discovery_scan_timeout;
        let tx = disc_tx.clone();
        tokio::spawn(async move {
            let outcome = discovery.scan(timeout).await.map_err(|err| err.to_string());
            let _ = tx.send(outcome);
        });
    }

    pub(super) fn maybe_trigger_discovery_reconnect(&mut self, disc_tx: &mpsc::UnboundedSender<DiscoveryScanMessage>) {
        if self.discovery_reconnect_inflight
            || self.last_discovery_reconnect.elapsed() < self.config.discovery_reconnect_interval
        {
            return;
        }
        let has_offline_trusted =
            self.engine.membership().trusted_peers().into_iter().any(|peer_id| !self.pool.is_connected(peer_id));
        if !has_offline_trusted {
            return;
        }
        self.spawn_discovery_scan(disc_tx);
    }

    pub(super) fn handle_discovery_report(&self, report: DiscoveryReport) {
        for peer in report.peers {
            if !self.engine.membership().is_trusted(&peer.device_id) {
                continue;
            }
            let candidate = peer.socket_addr();
            let mut addrs = vec![candidate];
            let mut primary_matches = false;
            {
                // ADR-0001：未鉴权 UDP 发现报文仅作为拨号候选地址，绝不写入 TrustStore；
                // 只有在 mTLS 验证对端 32 字节指纹（PeerEvent::Connected）后才刷新持久化地址缓存。
                let store = lock_trust_read(&self.trust);
                if let Some(record) = store.peer(peer.device_id) {
                    primary_matches = record.last_addrs.first().copied() == Some(candidate);
                    for addr in &record.last_addrs {
                        if !addrs.contains(addr) {
                            addrs.push(*addr);
                        }
                    }
                }
            }
            if !self.pool.is_connected(peer.device_id) || !primary_matches {
                self.pool.upsert_trusted_peer(peer.device_id, addrs);
            }
        }
    }
}
