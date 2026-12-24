//! 后台引擎的平台、网络、配对、剪贴板与发现寻回事件处理器。

use std::time::Instant;

use kvm_platform::{CaptureEvent, DisplayGroupProvider, EdgeInputCapture, InputInjector, TextClipboard};
use kvm_proto::{DeviceId, Frame};
use kvm_transport::{DiscoveryReport, PeerEvent};
use tokio::sync::mpsc;
use tracing::debug;

use crate::daemon_actions::DaemonRuntime;
use crate::daemon_clipboard::ClipboardTaskEvent;
use crate::daemon_pairing::PairingTaskEvent;
use crate::daemon_state::DaemonEvent;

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
            rt.sync_barriers();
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
            if initiated_by_local && let Ok(mut store) = rt.trust.write() {
                let _ = store.update_addrs_verified(device_id, peer_addr);
            }
            let actions = rt.engine.on_peer_connected(device_id, now);
            rt.apply_actions(actions, now).await;
            rt.sync_barriers();
            rt.emit(DaemonEvent::PeerConnected { device_id, peer_addr });
            rt.emit(DaemonEvent::StateChanged);
        }
        PeerEvent::Disconnected { device_id, reason } => {
            let actions = rt.engine.on_peer_disconnected(device_id, now);
            rt.apply_actions(actions, now).await;
            rt.sync_barriers();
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
        rt.sync_barriers();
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
    }
}

pub(crate) fn maybe_trigger_discovery_reconnect<D, C, I, B>(
    rt: &mut DaemonRuntime<D, C, I, B>,
    disc_tx: &mpsc::UnboundedSender<DiscoveryReport>,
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
    rt.last_discovery_reconnect = Instant::now();
    rt.discovery_reconnect_inflight = true;
    let discovery = rt.discovery.clone();
    let timeout = rt.config.discovery_scan_timeout;
    let tx = disc_tx.clone();
    tokio::spawn(async move {
        if let Ok(report) = discovery.scan(timeout).await {
            let _ = tx.send(report);
        }
    });
}

pub(crate) fn handle_discovery_report<D, C, I, B>(rt: &mut DaemonRuntime<D, C, I, B>, report: DiscoveryReport) {
    for peer in report.peers {
        if !rt.engine.membership().is_trusted(&peer.device_id) || rt.pool.is_connected(peer.device_id) {
            continue;
        }
        let candidate = peer.socket_addr();
        let mut addrs = vec![candidate];
        if let Ok(store) = rt.trust.read()
            && let Some(record) = store.peer(peer.device_id)
        {
            for addr in &record.last_addrs {
                if !addrs.contains(addr) {
                    addrs.push(*addr);
                }
            }
        }
        rt.pool.upsert_trusted_peer(peer.device_id, addrs);
    }
}
