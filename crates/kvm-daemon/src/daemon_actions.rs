//! 后台引擎指令处理、核心动作执行、信任名单/连接池同步与原子落盘。

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use kvm_core::{ClipboardRejectReason, CoreAction, PeerDisconnectReason, PeerGroupEngine};
use kvm_event::DeviceId;
use kvm_layout::{ScreenId, world_to_screen_local};
use kvm_platform::{
    DisplayGroupProvider, EdgeInputCapture, EdgePortalSegment, GrabMask as PlatformGrabMask, InputInjector,
    TextClipboard,
};
use kvm_proto::Frame;
use kvm_transport::{
    DisconnectReason, LanDiscovery, PeerPool, SendError, SharedTrustStore, TrustedPeer, unix_now_secs,
};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, warn};

use crate::config::{DaemonConfig, DaemonStateFile, SavedWorkspaceLayout};
use crate::daemon_clipboard::{ClipboardTaskEvent, LocalClipboardCache, spawn_reject_clipboard, spawn_serve_clipboard};
use crate::daemon_handle::DaemonCommand;
use crate::daemon_pairing::{PairingManager, parse_peer_addrs};
use crate::daemon_state::{
    DaemonEvent, LayoutConflictSummary, PendingApprovalSummary, build_daemon_snapshot, build_workspace_snapshot,
    compute_local_edge_portals,
};

const GRACEFUL_FLUSH_WAIT: Duration = Duration::from_millis(25);

/// 装配到后台引擎的四项正交平台能力。
pub struct PlatformBundle<D, C, I, B> {
    pub display: D,
    pub capture: C,
    pub injector: I,
    pub clipboard: B,
}

pub(crate) fn lock_trust_read(trust: &SharedTrustStore) -> std::sync::RwLockReadGuard<'_, kvm_transport::TrustStore> {
    match trust.read() {
        Ok(guard) => guard,
        Err(poisoned) => {
            warn!("trust store read lock poisoned; recovering inner state");
            poisoned.into_inner()
        }
    }
}

pub(crate) fn lock_trust_write(trust: &SharedTrustStore) -> std::sync::RwLockWriteGuard<'_, kvm_transport::TrustStore> {
    match trust.write() {
        Ok(guard) => guard,
        Err(poisoned) => {
            warn!("trust store write lock poisoned; recovering inner state");
            poisoned.into_inner()
        }
    }
}

pub(crate) struct DaemonRuntime<D, C, I, B> {
    pub(crate) config: DaemonConfig,
    pub(crate) local_id: DeviceId,
    pub(crate) engine: PeerGroupEngine,
    pub(crate) pool: Arc<PeerPool>,
    pub(crate) trust: SharedTrustStore,
    pub(crate) discovery: Arc<dyn LanDiscovery>,
    pub(crate) platform: PlatformBundle<D, C, I, B>,
    pub(crate) pairing: PairingManager,
    pub(crate) clipboard_cache: LocalClipboardCache,
    pub(crate) clipboard_tx: mpsc::UnboundedSender<ClipboardTaskEvent>,
    pub(crate) events_tx: broadcast::Sender<DaemonEvent>,
    pub(crate) last_grab: PlatformGrabMask,
    pub(crate) last_edge_portals: Vec<EdgePortalSegment>,
    pub(crate) recent_layout_conflict: Option<LayoutConflictSummary>,
    pub(crate) last_discovery_reconnect: Instant,
    pub(crate) discovery_reconnect_inflight: bool,
}

impl<D, C, I, B> DaemonRuntime<D, C, I, B>
where
    D: DisplayGroupProvider,
    C: EdgeInputCapture,
    I: InputInjector,
    B: TextClipboard,
{
    pub(crate) fn emit(&self, event: DaemonEvent) {
        let _ = self.events_tx.send(event);
    }

    pub(crate) async fn handle_command(&mut self, cmd: DaemonCommand) -> bool {
        let now = Instant::now();
        match cmd {
            DaemonCommand::Snapshot { reply } => {
                let snap = build_daemon_snapshot(
                    &self.engine,
                    &self.pool,
                    &self.trust,
                    &self.config.display_name,
                    self.pairing.pending_summaries(),
                    self.recent_layout_conflict.clone(),
                    self.platform.capture.capabilities(),
                );
                let _ = reply.send(snap);
            }
            DaemonCommand::ScanNearby { reply } => {
                let discovery = self.discovery.clone();
                let timeout = self.config.discovery_scan_timeout;
                tokio::spawn(async move {
                    let res = discovery.scan(timeout).await.map_err(anyhow::Error::from);
                    let _ = reply.send(res);
                });
            }
            DaemonCommand::StartPairing { target, reply } => {
                let default_port = self.pool.local_addr().port();
                self.pairing.spawn_initiator(target, self.discovery.clone(), default_port, reply);
            }
            DaemonCommand::RespondPairing { session_id, accept, reply } => {
                let _ = reply.send(self.pairing.respond(session_id, accept));
            }
            DaemonCommand::ApprovePendingPeer { device_id, accept, reply } => {
                let res = if accept {
                    let actions = self.engine.approve_pending_peer(device_id);
                    self.sync_membership_to_transport();
                    self.apply_actions(actions, now).await;
                    self.persist_state();
                    self.emit(DaemonEvent::StateChanged);
                    Ok(())
                } else if self.engine.reject_pending_peer(&device_id) {
                    self.emit(DaemonEvent::StateChanged);
                    Ok(())
                } else {
                    Err(anyhow!("pending peer not found"))
                };
                let _ = reply.send(res);
            }
            DaemonCommand::DragDevice { device_id, x, y, reply } => {
                let res = match self.engine.drag_device(&device_id, x, y) {
                    Ok((_snap_res, actions)) => {
                        self.apply_actions(actions, now).await;
                        self.sync_edge_portals();
                        self.persist_state();
                        self.emit(DaemonEvent::StateChanged);
                        Ok(build_workspace_snapshot(self.engine.workspace()))
                    }
                    Err(err) => Err(anyhow::Error::from(err)),
                };
                let _ = reply.send(res);
            }
            DaemonCommand::RemoveDevice { device_id, reply } => {
                let actions = self.engine.remove_device(device_id, now);
                self.apply_actions(actions, now).await;
                self.sync_membership_to_transport();
                self.sync_edge_portals();
                self.persist_state();
                self.emit(DaemonEvent::StateChanged);
                let _ = reply.send(Ok(()));
            }
            DaemonCommand::SelfLeave { reply } => {
                let actions = self.engine.self_leave(now);
                self.apply_actions(actions, now).await;
                self.sync_membership_to_transport();
                let escape = self.engine.emergency_escape(now);
                self.apply_actions(escape, now).await;
                let _ = self.platform.injector.release_all();
                self.sync_edge_portals();
                self.persist_state();
                self.emit(DaemonEvent::StateChanged);
                let _ = reply.send(Ok(()));
            }
            DaemonCommand::PatchSwitches { patch, reply } => {
                let next = patch.apply_to(self.engine.switches());
                self.pairing.set_allow_discovery_and_pairing(next.allow_discovery_and_pairing);
                let actions = self.engine.set_switches(next, now);
                self.apply_actions(actions, now).await;
                self.sync_edge_portals();
                self.persist_state();
                self.emit(DaemonEvent::StateChanged);
                let _ = reply.send(Ok(()));
            }
            DaemonCommand::UpdateRouting { patch, reply } => {
                let mut actions = Vec::new();
                if let Some(mode) = patch.focus_mode {
                    actions.extend(self.engine.set_focus_mode(mode, now));
                }
                if let Some(locked) = patch.focus_locked {
                    self.engine.set_focus_locked(locked);
                }
                if let Some(enabled) = patch.edge_buffer {
                    self.engine.set_edge_buffer(enabled);
                }
                if let Some(threshold) = patch.edge_buffer_threshold {
                    self.engine.set_edge_buffer_threshold(threshold);
                }
                if let Some(enabled) = patch.shortcut_move_cursor {
                    self.engine.set_shortcut_move_cursor(enabled);
                }
                if let Some(max_bytes) = patch.clipboard_max_bytes {
                    self.engine.set_clipboard_max_bytes(max_bytes);
                    self.pool.set_max_clipboard_bytes(max_bytes);
                    self.platform.clipboard.set_max_bytes(max_bytes);
                }
                if !actions.is_empty() {
                    self.apply_actions(actions, now).await;
                }
                if patch.focus_locked.is_some() {
                    self.sync_edge_portals();
                }
                self.persist_state();
                self.emit(DaemonEvent::StateChanged);
                let _ = reply.send(Ok(()));
            }
            DaemonCommand::SwitchFocusToDevice { device_id, reply } => {
                let actions = self.engine.switch_focus_to_device(device_id, now);
                self.apply_actions(actions, now).await;
                self.emit(DaemonEvent::StateChanged);
                let _ = reply.send(Ok(()));
            }
            DaemonCommand::RequestClipboardFetch { reply } => {
                let actions = self.engine.request_clipboard_fetch();
                self.apply_actions(actions, now).await;
                let _ = reply.send(Ok(()));
            }
            DaemonCommand::SetLocalPointerXy { x, y, reply } => {
                self.engine.set_local_pointer_xy(x, y);
                let _ = reply.send(Ok(()));
            }
            DaemonCommand::Shutdown { reply } => {
                let _ = reply.send(Ok(()));
                return true;
            }
        }
        false
    }

    pub(crate) async fn apply_actions(&mut self, actions: Vec<CoreAction>, now: Instant) {
        let mut sent_peers: HashSet<DeviceId> = HashSet::new();
        let mut disconnects: Vec<(DeviceId, PeerDisconnectReason)> = Vec::new();
        let mut backpressure_peers: Vec<DeviceId> = Vec::new();

        for action in actions {
            match action {
                CoreAction::Send { to, message } => {
                    sent_peers.insert(to);
                    if let Err(err) = self.pool.try_send(to, Frame::from(message)) {
                        debug!(?to, ?err, "fast channel send failed");
                        if err == SendError::Full {
                            backpressure_peers.push(to);
                        }
                    }
                }
                CoreAction::Inject(event) => {
                    if let Err(err) = self.platform.injector.inject(event) {
                        warn!(error = %err, "failed to inject input event");
                    }
                }
                CoreAction::MovePointerAbsolute { screen_id, x, y } => {
                    if let Err(err) = self.platform.injector.warp_pointer(&screen_id, x, y) {
                        warn!(%screen_id, x, y, error = %err, "failed to warp pointer");
                    }
                }
                CoreAction::SetGrab(mask) => {
                    let next = PlatformGrabMask { pointer: mask.pointer, keyboard: mask.keyboard };
                    let prev_pointer = self.last_grab.pointer;
                    if let Err(err) = self.platform.capture.set_grab_mask(next) {
                        warn!(?next, error = %err, "failed to update grab mask");
                    }
                    self.last_grab = next;
                    if prev_pointer && !next.pointer {
                        let (screen_id, lx, ly) = self.local_return_position();
                        if let Err(err) = self.platform.capture.release_to_local(&screen_id, lx, ly) {
                            debug!(%screen_id, lx, ly, error = %err, "release_to_local failed");
                        }
                    }
                }
                CoreAction::DisconnectPeer { peer, reason } => {
                    disconnects.push((peer, reason));
                }
                CoreAction::LayoutConflict(notice) => {
                    let summary = LayoutConflictSummary::from(notice);
                    self.recent_layout_conflict = Some(summary.clone());
                    self.emit(DaemonEvent::LayoutConflict(summary));
                }
                CoreAction::PendingPeerApproval(member) => {
                    self.emit(DaemonEvent::PendingPeerApproval(PendingApprovalSummary::from(&member)));
                }
                CoreAction::ControlRevokedNotice { peer, channel, reason } => {
                    self.emit(DaemonEvent::ControlRevoked { peer, channel, reason });
                }
                CoreAction::ServeClipboard { to, rev } => {
                    if let Some(text) = self.clipboard_cache.get(rev) {
                        spawn_serve_clipboard(
                            self.pool.clone(),
                            self.local_id,
                            to,
                            rev,
                            text,
                            self.clipboard_tx.clone(),
                        );
                    } else {
                        spawn_reject_clipboard(
                            self.pool.clone(),
                            to,
                            rev,
                            ClipboardRejectReason::NotFound,
                            self.clipboard_tx.clone(),
                        );
                    }
                }
                CoreAction::RejectClipboard { to, rev, reason } => {
                    spawn_reject_clipboard(self.pool.clone(), to, rev, reason, self.clipboard_tx.clone());
                }
                CoreAction::ApplyLocalClipboard { rev, owner, text, .. } => {
                    let byte_len = text.len();
                    if let Err(err) = self.platform.clipboard.write_text(&text).await {
                        warn!(rev, ?owner, error = %err, "failed to write synced clipboard text");
                    } else {
                        self.emit(DaemonEvent::ClipboardSynced { rev, owner, byte_len });
                    }
                }
            }
        }

        // 若本批动作同时对某设备发了帧（如 MembershipSync）又紧接着断连，给写任务留出短暂冲刷窗口。
        if disconnects.iter().any(|(peer, _)| sent_peers.contains(peer)) {
            tokio::time::sleep(GRACEFUL_FLUSH_WAIT).await;
        }
        for (peer, reason) in disconnects {
            match reason {
                PeerDisconnectReason::Revoked
                | PeerDisconnectReason::SelfLeft
                | PeerDisconnectReason::Untrusted
                | PeerDisconnectReason::PendingApproval => {
                    if reason == PeerDisconnectReason::Revoked {
                        let mut store = lock_trust_write(&self.trust);
                        let _ = store.revoke(peer);
                    }
                    self.pool.revoke_peer(peer);
                }
                PeerDisconnectReason::HeartbeatTimeout => {
                    self.pool.disconnect_peer(peer, DisconnectReason::HeartbeatTimeout);
                }
                PeerDisconnectReason::Backpressure => {
                    self.pool.disconnect_peer(peer, DisconnectReason::Backpressure);
                }
                PeerDisconnectReason::VersionMismatch(_) => {
                    self.pool.disconnect_peer(peer, DisconnectReason::PeerClosed);
                }
            }
            self.sync_edge_portals();
        }

        for peer in backpressure_peers {
            if self.engine.is_peer_connected(&peer) {
                let follow_up = self.engine.on_peer_backpressure(peer, now);
                Box::pin(self.apply_actions(follow_up, now)).await;
            }
        }
    }

    /// 把 `PeerGroupEngine::membership` 同步到 `TrustStore` 与 `PeerPool`（包含新增信任、地址更新与撤销墓碑）。
    pub(crate) fn sync_membership_to_transport(&mut self) {
        if self.engine.membership().is_revoked(&self.local_id) {
            let all_known: Vec<DeviceId> = {
                let mut store = lock_trust_write(&self.trust);
                let ids: Vec<DeviceId> = store.peers().map(|p| p.device_id).collect();
                for &peer in &ids {
                    if store.is_trusted(peer) {
                        let _ = store.revoke(peer);
                    }
                }
                ids
            };
            for peer in all_known {
                self.pool.revoke_peer(peer);
            }
            for peer in self.pool.connected_peers() {
                self.pool.revoke_peer(peer.device_id);
            }
            return;
        }

        let mut pool_revokes: Vec<DeviceId> = Vec::new();
        let mut pool_upserts: Vec<(DeviceId, Vec<SocketAddr>)> = Vec::new();
        {
            let mut store = lock_trust_write(&self.trust);
            for member in self.engine.membership().members() {
                if member.device_id == self.local_id {
                    continue;
                }
                if member.revoked {
                    if store.is_trusted(member.device_id) {
                        let _ = store.revoke(member.device_id);
                    }
                    pool_revokes.push(member.device_id);
                    continue;
                }

                let mut addrs: Vec<SocketAddr> = parse_peer_addrs(&member.last_addrs);
                let existing = store.peer(member.device_id).cloned();
                if let Some(ref record) = existing {
                    for addr in &record.last_addrs {
                        if !addrs.contains(addr) {
                            addrs.push(*addr);
                        }
                    }
                }
                let unchanged = existing.as_ref().is_some_and(|record| {
                    !record.revoked && record.display_name == member.display_name && record.last_addrs == addrs
                });
                if !unchanged {
                    let was_revoked = existing.as_ref().is_some_and(|record| record.revoked);
                    if was_revoked {
                        let _ = store.clear_revocation_on_re_pair(member.device_id);
                    }
                    let paired_at_unix = existing
                        .as_ref()
                        .filter(|record| !record.revoked)
                        .map_or_else(unix_now_secs, |record| record.paired_at_unix);
                    let _ = store.upsert_trusted(TrustedPeer {
                        device_id: member.device_id,
                        display_name: member.display_name.clone(),
                        last_addrs: addrs.clone(),
                        paired_at_unix,
                        revoked: false,
                    });
                }
                pool_upserts.push((member.device_id, addrs));
            }
        }
        for peer in pool_revokes {
            self.pool.revoke_peer(peer);
        }
        for (peer, addrs) in pool_upserts {
            self.pool.upsert_trusted_peer(peer, addrs);
        }
    }

    pub(crate) fn sync_edge_portals(&mut self) {
        let next = compute_local_edge_portals(
            self.engine.workspace(),
            &self.local_id,
            self.engine.routing().focus_locked,
            self.engine.switches().can_share_outbound(),
        );
        if next != self.last_edge_portals {
            if let Err(err) = self.platform.capture.update_edge_portals(&next) {
                debug!(error = %err, "failed to update edge portals");
            }
            self.last_edge_portals = next;
        }
    }

    pub(crate) fn persist_state(&self) {
        let r = self.engine.routing();
        let state = DaemonStateFile {
            version: 1,
            display_name: self.config.display_name.clone(),
            switches: self.engine.switches(),
            focus_mode: r.focus_mode,
            focus_locked: r.focus_locked,
            edge_buffer: r.edge_buffer,
            edge_buffer_threshold: r.edge_buffer_threshold,
            shortcut_move_cursor: r.shortcut_move_cursor,
            clipboard_max_bytes: self.engine.clipboard().max_bytes(),
            layout: Some(SavedWorkspaceLayout::from_workspace(self.engine.workspace())),
        };
        if let Err(err) = state.save_atomic(&self.config.state_path()) {
            warn!(error = %err, "failed to persist daemon_state.json");
        }
    }

    pub(crate) fn local_return_position(&self) -> (ScreenId, i32, i32) {
        let r = self.engine.routing();
        let ws = self.engine.workspace();
        if let Some(group) = ws.group(&self.local_id)
            && let Some((ox, oy)) = ws.placement_xy(&self.local_id)
            && let Some((lx, ly)) =
                world_to_screen_local(group, ox, oy, &r.pointer_screen, r.pointer_xy.0, r.pointer_xy.1)
        {
            return (r.pointer_screen.clone(), lx, ly);
        }
        (r.pointer_screen.clone(), r.pointer_xy.0, r.pointer_xy.1)
    }

    pub(crate) fn broadcast_layout_digest(&self) {
        let digest = Frame::LayoutDigest {
            rev: self.engine.workspace().layout.rev,
            author_id: self.engine.workspace().layout.author_id,
            sha256: kvm_core::compute_layout_digest(&self.engine.workspace().layout),
        };
        for peer in self.engine.connected_peers() {
            let _ = self.pool.try_send(peer, digest.clone());
        }
    }
}
