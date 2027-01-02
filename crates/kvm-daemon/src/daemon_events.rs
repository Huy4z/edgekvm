//! 后台引擎的平台、网络、配对、剪贴板与发现寻回事件处理器。

use std::net::SocketAddr;
use std::time::Instant;

use kvm_core::PeerMessage;
use kvm_event::DeviceId;
use kvm_layout::{EdgeSide, ScreenId};
use kvm_platform::{CaptureEvent, DisplayGroupProvider, EdgeInputCapture, InputInjector, TextClipboard};
use kvm_proto::Frame;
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
    let message = match PeerMessage::try_from(frame) {
        Ok(msg) => msg,
        Err(err) => {
            debug!(?from, %err, "ignoring non-peer-group wire frame after running peer admission gate");
            let actions = rt.engine.on_unsupported_message(from, now);
            if !actions.is_empty() {
                rt.apply_actions(actions, now).await;
            }
            return;
        }
    };
    let is_membership = matches!(message, PeerMessage::MembershipSync { .. });
    let is_layout = matches!(message, PeerMessage::DisplayGroupUpdate(_) | PeerMessage::LayoutSnapshot(_));
    let had_group = rt.engine.workspace().group(&from).is_some();

    let actions = rt.engine.on_message(from, message, now);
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, RwLock};
    use std::time::Duration;

    use kvm_core::{HEARTBEAT_TIMEOUT, PeerGroupEngine};
    use kvm_event::OsKind;
    use kvm_layout::{DisplayGroup, Screen, ScreenKind};
    use kvm_platform::{GrabMask as PlatformGrabMask, NullCapture, NullClipboard, NullDisplayGroup, NullInjector};
    use kvm_transport::{
        DiscoveryConfig, Identity, InMemoryDiscoveryHub, LocalPairingInfo, PairingConfig, PeerPool, PeerPoolConfig,
        SharedTrustStore, TrustStore, TrustedPeer,
    };
    use tokio::sync::{broadcast, mpsc};

    use super::*;
    use crate::config::DaemonConfig;
    use crate::daemon_actions::PlatformBundle;
    use crate::daemon_clipboard::LocalClipboardCache;
    use crate::daemon_pairing::PairingManager;

    #[tokio::test]
    async fn legacy_frame_still_enforces_revoked_gate_and_refreshes_liveness() {
        let local_id_obj = Identity::generate().unwrap();
        let local_id = local_id_obj.fingerprint.device_id();
        let peer_id = DeviceId([0x42; 32]);
        let dir = std::env::temp_dir().join(format!("edgekvm-legacy-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut store = TrustStore::open(dir.join("trusted_peers.json")).unwrap();
        store
            .upsert_trusted(TrustedPeer {
                device_id: peer_id,
                display_name: "Peer".to_string(),
                last_addrs: Vec::new(),
                paired_at_unix: 1,
                revoked: false,
            })
            .unwrap();
        let trust: SharedTrustStore = Arc::new(RwLock::new(store));

        let pool =
            Arc::new(PeerPool::bind(local_id_obj.clone(), "127.0.0.1:0", PeerPoolConfig::default()).await.unwrap());
        let hub = InMemoryDiscoveryHub::new();
        let disc_cfg =
            DiscoveryConfig::new(local_id, "Local".to_string(), OsKind::Linux, pool.local_addr().port(), trust.clone());
        let discovery = Arc::new(hub.register(disc_cfg, Vec::new()));

        let t_connect = Instant::now() - (HEARTBEAT_TIMEOUT - Duration::from_millis(200));
        let group = DisplayGroup::new(
            local_id,
            ScreenId::from("main"),
            vec![Screen {
                id: ScreenId::from("main"),
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
                scale_milli: 1000,
                kind: ScreenKind::Single,
            }],
        );
        let mut engine = PeerGroupEngine::new(local_id, "Local", group, t_connect);
        let _ = engine.pair_device(peer_id, "Peer", Vec::new());
        let _ = engine.on_peer_connected(peer_id, t_connect);

        let (clipboard_tx, _clipboard_rx) = mpsc::unbounded_channel();
        let (pairing_tx, _pairing_rx) = mpsc::unbounded_channel();
        let (events_tx, _events_rx) = broadcast::channel(16);
        let pairing = PairingManager::new(
            Arc::new(local_id_obj),
            LocalPairingInfo {
                display_name: "Local".to_string(),
                os_kind: OsKind::Linux,
                tcp_port: pool.local_addr().port(),
            },
            PairingConfig::default(),
            Arc::new(AtomicBool::new(true)),
            trust.clone(),
            pairing_tx,
        );
        let mut rt = DaemonRuntime {
            config: DaemonConfig::new(&dir, "Local"),
            local_id,
            engine,
            pool,
            trust: trust.clone(),
            discovery,
            platform: PlatformBundle {
                display: NullDisplayGroup,
                capture: NullCapture,
                injector: NullInjector,
                clipboard: NullClipboard,
            },
            pairing,
            clipboard_cache: LocalClipboardCache::default(),
            clipboard_tx,
            events_tx,
            last_grab: PlatformGrabMask::NONE,
            last_edge_portals: Vec::new(),
            recent_layout_conflict: None,
            last_discovery_reconnect: Instant::now(),
            discovery_reconnect_inflight: false,
        };

        // Legacy frame from a connected trusted peer refreshes last_rx so it does not time out at t_connect + HEARTBEAT_TIMEOUT + 100ms.
        handle_peer_frame(&mut rt, peer_id, Frame::Hello { version: 1 }).await;
        let tick = rt.engine.on_tick(t_connect + HEARTBEAT_TIMEOUT + Duration::from_millis(100));
        assert!(
            !tick.iter().any(|a| matches!(a, kvm_core::CoreAction::DisconnectPeer { peer, .. } if *peer == peer_id)),
            "legacy frame must refresh peer heartbeat liveness: {tick:?}"
        );
        assert!(rt.engine.is_peer_connected(&peer_id));

        // If the peer is revoked in membership, a legacy frame still triggers Revoked disconnect and revokes in TrustStore.
        let _ = rt.engine.membership_mut().remove_device(peer_id);
        handle_peer_frame(&mut rt, peer_id, Frame::Enter { serial: 7 }).await;
        assert!(!rt.engine.is_peer_connected(&peer_id), "revoked peer must be disconnected even on legacy frames");
        assert!(!lock_trust_read(&trust).is_trusted(peer_id), "revoked peer must be revoked in TrustStore");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
