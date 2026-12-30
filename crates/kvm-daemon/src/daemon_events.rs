//! 后台引擎的平台、网络、配对、剪贴板与发现寻回事件处理器。

use std::net::SocketAddr;
use std::time::Instant;

use kvm_platform::{CaptureEvent, DisplayGroupProvider, EdgeInputCapture, InputInjector, TextClipboard};
use kvm_proto::{DeviceId, EdgeSide, Frame, ScreenId};
use kvm_transport::{DiscoveryReport, PeerEvent};
use tokio::sync::mpsc;
use tracing::debug;

use crate::daemon_actions::{DaemonRuntime, lock_trust_read, lock_trust_write};
use crate::daemon_clipboard::ClipboardTaskEvent;
use crate::daemon_pairing::PairingTaskEvent;
use crate::daemon_state::DaemonEvent;

pub(crate) type DiscoveryScanMessage = Result<DiscoveryReport, String>;

fn rejected_crossing_local_xy(
    group: Option<&kvm_layout::DisplayGroup>,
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

pub(crate) async fn handle_capture_event<D, C, I, B>(rt: &mut DaemonRuntime<D, C, I, B>, ev: CaptureEvent)
where
    D: DisplayGroupProvider,
    C: EdgeInputCapture,
    I: InputInjector,
    B: TextClipboard,
{
    let now = Instant::now();
    match ev {
        CaptureEvent::Input(input) => {
            let actions = rt.engine.on_local_input(input, now);
            rt.apply_actions(actions, now).await;
        }
        CaptureEvent::EdgeCrossed { edge_id, screen_id, edge, norm_pos_milli } => {
            let was_grabbed = rt.last_grab.pointer;
            let actions = if rt.engine.incoming_pointer_lease().is_some() {
                if let Some(shared) = rt.engine.workspace().shared_edges().into_iter().find(|se| se.id == edge_id)
                    && let Some(other) = shared.other_endpoint(&rt.local_id).cloned()
                {
                    rt.engine.on_incoming_edge_handoff(other.device_id, other.screen_id, other.side, norm_pos_milli)
                } else {
                    Vec::new()
                }
            } else {
                rt.engine.on_local_edge_crossed(&edge_id, &screen_id, edge, norm_pos_milli, now)
            };
            rt.apply_actions(actions, now).await;
            // 若本次跨边被拦截而未建立远端指针抓取，必须立即向平台释放激活，避免 GNOME Wayland 永久困住键鼠。
            if !was_grabbed && !rt.last_grab.pointer {
                let (lx, ly) = rejected_crossing_local_xy(
                    rt.engine.workspace().group(&rt.local_id),
                    &screen_id,
                    edge,
                    norm_pos_milli,
                );
                if let Err(err) = rt.platform.capture.release_to_local(&screen_id, lx, ly) {
                    debug!(%screen_id, lx, ly, error = %err, "release_to_local after rejected edge crossing failed");
                }
            }
        }
        CaptureEvent::EscapeHotkeyTriggered => {
            let actions = rt.engine.emergency_escape(now);
            rt.apply_actions(actions, now).await;
            let _ = rt.platform.injector.release_all();
            rt.emit(DaemonEvent::StateChanged);
        }
        CaptureEvent::LocalActivity => {
            let actions = rt.engine.on_local_activity();
            rt.apply_actions(actions, now).await;
        }
        CaptureEvent::SessionReset => {
            let actions = rt.engine.emergency_escape(now);
            rt.apply_actions(actions, now).await;
            let _ = rt.platform.injector.release_all();
            rt.sync_edge_portals();
            rt.emit(DaemonEvent::StateChanged);
        }
    }
}

pub(crate) async fn handle_peer_event<D, C, I, B>(rt: &mut DaemonRuntime<D, C, I, B>, event: PeerEvent)
where
    D: DisplayGroupProvider,
    C: EdgeInputCapture,
    I: InputInjector,
    B: TextClipboard,
{
    let now = Instant::now();
    match event {
        PeerEvent::Connected { device_id, peer_addr, initiated_by_local } => {
            if initiated_by_local {
                let mut store = lock_trust_write(&rt.trust);
                let _ = store.update_addrs_verified(device_id, peer_addr);
            } else {
                refresh_responder_peer_ip(rt, device_id, peer_addr);
            }
            let actions = rt.engine.on_peer_connected(device_id, now);
            rt.apply_actions(actions, now).await;
            rt.sync_edge_portals();
            rt.emit(DaemonEvent::PeerConnected { device_id, peer_addr });
            rt.emit(DaemonEvent::StateChanged);
        }
        PeerEvent::Disconnected { device_id, reason } => {
            let actions = rt.engine.on_peer_disconnected(device_id, now);
            rt.apply_actions(actions, now).await;
            rt.sync_edge_portals();
            rt.emit(DaemonEvent::PeerDisconnected { device_id, reason: format!("{reason:?}") });
            rt.emit(DaemonEvent::StateChanged);
        }
    }
}

pub(crate) async fn handle_peer_frame<D, C, I, B>(rt: &mut DaemonRuntime<D, C, I, B>, from: DeviceId, frame: Frame)
where
    D: DisplayGroupProvider,
    C: EdgeInputCapture,
    I: InputInjector,
    B: TextClipboard,
{
    let now = Instant::now();
    let is_membership = matches!(frame, Frame::MembershipSync { .. });
    let is_layout = matches!(frame, Frame::DisplayGroupUpdate(_) | Frame::LayoutSnapshot { .. });
    let had_group = rt.engine.workspace().group(&from).is_some();

    let actions = rt.engine.on_frame(from, frame, now);
    rt.apply_actions(actions, now).await;

    if is_membership {
        rt.sync_membership_to_transport();
        rt.persist_state();
        rt.emit(DaemonEvent::StateChanged);
    }
    if is_layout {
        rt.sync_edge_portals();
        if !had_group && rt.engine.workspace().group(&from).is_some() {
            rt.broadcast_layout_digest();
        }
        rt.persist_state();
        rt.emit(DaemonEvent::StateChanged);
    }
}

pub(crate) async fn handle_pairing_event<D, C, I, B>(rt: &mut DaemonRuntime<D, C, I, B>, event: PairingTaskEvent)
where
    D: DisplayGroupProvider,
    C: EdgeInputCapture,
    I: InputInjector,
    B: TextClipboard,
{
    match event {
        PairingTaskEvent::PromptReady { summary, decision_tx, ready_tx } => {
            rt.pairing.on_prompt_ready(summary.clone(), decision_tx);
            rt.emit(DaemonEvent::PairingRequested(summary));
            rt.emit(DaemonEvent::StateChanged);
            if let Some(tx) = ready_tx {
                let _ = tx.send(());
            }
        }
        PairingTaskEvent::Completed { session_id, outcome } => {
            rt.pairing.finish_session(session_id);
            let now = Instant::now();
            let actions = rt.engine.pair_device(
                outcome.peer_device_id,
                outcome.peer_name.clone(),
                vec![outcome.peer_addr.to_string()],
            );
            rt.sync_membership_to_transport();
            rt.apply_actions(actions, now).await;
            rt.persist_state();
            rt.emit(DaemonEvent::PairingCompleted {
                peer_device_id: outcome.peer_device_id,
                peer_name: outcome.peer_name,
            });
            rt.emit(DaemonEvent::StateChanged);
        }
        PairingTaskEvent::Failed { session_id, reason } => {
            rt.pairing.finish_session(session_id);
            rt.emit(DaemonEvent::PairingFailed { session_id, reason });
            rt.emit(DaemonEvent::StateChanged);
        }
    }
}

pub(crate) async fn handle_clipboard_task_event<D, C, I, B>(
    rt: &mut DaemonRuntime<D, C, I, B>,
    event: ClipboardTaskEvent,
    disc_tx: &mpsc::UnboundedSender<DiscoveryScanMessage>,
) where
    D: DisplayGroupProvider,
    C: EdgeInputCapture,
    I: InputInjector,
    B: TextClipboard,
{
    match event {
        ClipboardTaskEvent::Completed { text } => {
            match rt.engine.on_remote_clipboard_text_received(text.rev, text.owner, text.text) {
                Ok(actions) => rt.apply_actions(actions, Instant::now()).await,
                Err(err) => debug!(error = %err, "rejected completed clipboard payload"),
            }
        }
        ClipboardTaskEvent::Rejected { from, rev, reason } => {
            rt.engine.clipboard_mut().clear_pending_fetch();
            rt.emit(DaemonEvent::ClipboardRejected { from, rev, reason });
        }
        ClipboardTaskEvent::Failed { from, reason } => {
            rt.engine.clipboard_mut().clear_pending_fetch();
            debug!(?from, %reason, "slow clipboard transfer failed");
        }
        ClipboardTaskEvent::SlowDialFailed { to, reason } => {
            debug!(?to, %reason, "slow channel dial failed; triggering discovery address refresh");
            spawn_discovery_scan(rt, disc_tx);
        }
    }
}

/// 当响应方观察到发起方连接来源 IP 变更时，保留其已知监听端口并把新 IP 置前同步到信任库与连接池，
/// 避免发起方 DHCP 换 IP 后响应方回拨慢通道继续打到旧 IP。
fn refresh_responder_peer_ip<D, C, I, B>(rt: &DaemonRuntime<D, C, I, B>, device_id: DeviceId, peer_addr: SocketAddr) {
    let mut updated_addrs: Option<Vec<SocketAddr>> = None;
    {
        let mut store = lock_trust_write(&rt.trust);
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
        rt.pool.upsert_trusted_peer(device_id, addrs);
    }
}

fn spawn_discovery_scan<D, C, I, B>(
    rt: &mut DaemonRuntime<D, C, I, B>,
    disc_tx: &mpsc::UnboundedSender<DiscoveryScanMessage>,
) {
    if rt.discovery_reconnect_inflight {
        return;
    }
    rt.last_discovery_reconnect = Instant::now();
    rt.discovery_reconnect_inflight = true;
    let discovery = rt.discovery.clone();
    let timeout = rt.config.discovery_scan_timeout;
    let tx = disc_tx.clone();
    tokio::spawn(async move {
        let outcome = discovery.scan(timeout).await.map_err(|err| err.to_string());
        let _ = tx.send(outcome);
    });
}

pub(crate) fn maybe_trigger_discovery_reconnect<D, C, I, B>(
    rt: &mut DaemonRuntime<D, C, I, B>,
    disc_tx: &mpsc::UnboundedSender<DiscoveryScanMessage>,
) {
    if rt.discovery_reconnect_inflight || rt.last_discovery_reconnect.elapsed() < rt.config.discovery_reconnect_interval
    {
        return;
    }
    let has_offline_trusted =
        rt.engine.membership().trusted_peers().into_iter().any(|peer_id| !rt.pool.is_connected(peer_id));
    if !has_offline_trusted {
        return;
    }
    spawn_discovery_scan(rt, disc_tx);
}

pub(crate) fn handle_discovery_report<D, C, I, B>(rt: &mut DaemonRuntime<D, C, I, B>, report: DiscoveryReport) {
    for peer in report.peers {
        if !rt.engine.membership().is_trusted(&peer.device_id) {
            continue;
        }
        let candidate = peer.socket_addr();
        let mut addrs = vec![candidate];
        let mut primary_matches = false;
        {
            // ADR-0001：未鉴权 UDP 发现报文仅作为拨号候选地址，绝不写入 TrustStore；
            // 只有在 mTLS 验证对端 32 字节指纹（PeerEvent::Connected）后才刷新持久化地址缓存。
            let store = lock_trust_read(&rt.trust);
            if let Some(record) = store.peer(peer.device_id) {
                primary_matches = record.last_addrs.first().copied() == Some(candidate);
                for addr in &record.last_addrs {
                    if !addrs.contains(addr) {
                        addrs.push(*addr);
                    }
                }
            }
        }
        if !rt.pool.is_connected(peer.device_id) || !primary_matches {
            rt.pool.upsert_trusted_peer(peer.device_id, addrs);
        }
    }
}
