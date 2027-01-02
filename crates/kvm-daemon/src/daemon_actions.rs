//! 后台引擎指令处理、核心动作执行、信任名单/连接池同步与非阻塞持久化确认。
//!
//! 并发纪律（H3）：
//! - 事件循环内**绝不** `.await` 磁盘落盘确认：内存状态与 `PeerPool` 断开/拒绝立即生效；
//! - 需要等待落盘确认的响应（移除设备、主动退群、审批入群、配对完成）交给有界异步完成路径；
//! - 持久化提交失败绝不吞掉或复用旧版本误报成功：保留 `TrustStore` 脏标记并如实透传错误；
//! - 关停命令把 `reply` 交回 `run_loop`，在完成全部 `flush` 后才回复并传播任何落盘失败。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use kvm_core::{CoreAction, PeerDisconnectReason, PeerGroupEngine};
use kvm_platform::{
    DisplayGroupProvider, EdgeInputCapture, EdgePortalSegment, GrabMask as PlatformGrabMask, InputInjector,
};
use kvm_proto::{ClipboardRejectReason, DeviceId};
use kvm_transport::{DisconnectReason, LanDiscovery, PeerPool, SendError, SharedTrustStore};
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot};
use tracing::{debug, warn};

use crate::config::DaemonConfig;
use crate::daemon_clipboard::{
    ClipboardBackend, ClipboardTaskEvent, ClipboardWriteJob, LocalClipboardCache, spawn_reject_clipboard,
    spawn_serve_clipboard,
};
use crate::daemon_handle::DaemonCommand;
use crate::daemon_pairing::PairingManager;
use crate::daemon_state::{
    DaemonEvent, LayoutConflictSummary, PendingApprovalSummary, build_daemon_snapshot, build_workspace_snapshot,
    compute_local_edge_portals,
};
pub(crate) use crate::daemon_trust::{lock_trust_read, lock_trust_write};
use crate::persist::StatePersister;

const GRACEFUL_FLUSH_WAIT: Duration = Duration::from_millis(25);
pub(crate) const MAX_CONCURRENT_PERSIST_CONFIRMS: usize = 32;

/// 装配到后台引擎的四项正交平台能力。
pub struct PlatformBundle<D, C, I, B> {
    pub display: D,
    pub capture: C,
    pub injector: I,
    pub clipboard: B,
}

/// 运行期使用的平台能力集合（剪贴板已移交给独立 actor）。
pub(crate) struct RuntimePlatform<D, C, I> {
    pub(crate) display: D,
    pub(crate) capture: C,
    pub(crate) injector: I,
}

pub(crate) struct DaemonRuntime<D, C, I> {
    pub(crate) config: DaemonConfig,
    pub(crate) local_id: DeviceId,
    pub(crate) engine: PeerGroupEngine,
    pub(crate) pool: Arc<PeerPool>,
    pub(crate) trust: SharedTrustStore,
    pub(crate) discovery: Arc<dyn LanDiscovery>,
    pub(crate) platform: RuntimePlatform<D, C, I>,
    /// 剪贴板后端 actor 句柄（异步、保序、有界写入，配置更新原子无阻塞）。
    pub(crate) clipboard: ClipboardBackend,
    pub(crate) pairing: PairingManager,
    pub(crate) clipboard_cache: LocalClipboardCache,
    pub(crate) clipboard_tx: mpsc::UnboundedSender<ClipboardTaskEvent>,
    pub(crate) events_tx: broadcast::Sender<DaemonEvent>,
    /// 单路径、单写者异步落盘执行器：`persist_state()` 只入队，不阻塞事件循环。
    pub(crate) persister: StatePersister,
    /// 有界信任持久化确认任务许可，防止慢磁盘下派生无界等待任务。
    pub(crate) persist_confirm_sem: Arc<Semaphore>,
    pub(crate) last_grab: PlatformGrabMask,
    pub(crate) last_edge_portals: Vec<EdgePortalSegment>,
    pub(crate) recent_layout_conflict: Option<LayoutConflictSummary>,
    pub(crate) last_discovery_reconnect: Instant,
    pub(crate) discovery_reconnect_inflight: bool,
}

impl<D, C, I> DaemonRuntime<D, C, I>
where
    D: DisplayGroupProvider,
    C: EdgeInputCapture,
    I: InputInjector,
{
    pub(crate) fn emit(&self, event: DaemonEvent) {
        let _ = self.events_tx.send(event);
    }

    /// 处理一条控制指令；若为关停指令则返回调用方 `reply` 通道，由 `run_loop` 在 `flush` 后回复。
    pub(crate) async fn handle_command(&mut self, cmd: DaemonCommand) -> Option<oneshot::Sender<anyhow::Result<()>>> {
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
                if accept {
                    let actions = self.engine.approve_pending_peer(device_id);
                    let persist = self.sync_membership_to_transport();
                    self.apply_actions(actions, now).await;
                    self.persist_state();
                    self.emit(DaemonEvent::StateChanged);
                    self.spawn_reply_after_trust_persist(persist, reply);
                } else if self.engine.reject_pending_peer(&device_id) {
                    self.emit(DaemonEvent::StateChanged);
                    let _ = reply.send(Ok(()));
                } else {
                    let _ = reply.send(Err(anyhow!("pending peer not found")));
                }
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
                let persist = self.sync_membership_to_transport();
                self.sync_edge_portals();
                self.persist_state();
                self.emit(DaemonEvent::StateChanged);
                // 内存撤销与 PeerPool 断连已立即生效；仅落盘确认在事件循环外异步完成。
                self.spawn_reply_after_trust_persist(persist, reply);
            }
            DaemonCommand::SelfLeave { reply } => {
                let actions = self.engine.self_leave(now);
                self.apply_actions(actions, now).await;
                let persist = self.sync_membership_to_transport();
                let escape = self.engine.emergency_escape(now);
                self.apply_actions(escape, now).await;
                let _ = self.platform.injector.release_all();
                self.sync_edge_portals();
                self.persist_state();
                self.emit(DaemonEvent::StateChanged);
                self.spawn_reply_after_trust_persist(persist, reply);
            }
            DaemonCommand::PatchSwitches { patch, reply } => {
                let next = patch.apply_to(self.engine.switches());
                self.pairing.set_allow_discovery_and_pairing(next.allow_discovery_and_pairing);
                self.clipboard.set_sync_enabled(next.can_sync_clipboard());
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
                    // 原子配置更新：绝不跨慢写入等待后端锁。
                    self.clipboard.set_max_bytes(max_bytes);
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
                return Some(reply);
            }
        }
        None
    }

    pub(crate) async fn apply_actions(&mut self, actions: Vec<CoreAction>, now: Instant) {
        let mut sent_peers: HashSet<DeviceId> = HashSet::new();
        let mut disconnects: Vec<(DeviceId, PeerDisconnectReason)> = Vec::new();
        let mut backpressure_peers: Vec<DeviceId> = Vec::new();

        for action in actions {
            match action {
                CoreAction::Send { to, frame } => {
                    sent_peers.insert(to);
                    if let Err(err) = self.pool.try_send(to, frame) {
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
                    match self.platform.capture.set_grab_mask(next) {
                        Ok(()) => {
                            self.last_grab = next;
                        }
                        Err(err) => {
                            warn!(?next, error = %err, "failed to update grab mask; retaining previous grab state");
                            if !next.is_any() {
                                self.last_grab = PlatformGrabMask::NONE;
                            }
                        }
                    }
                    if prev_pointer && !self.last_grab.pointer {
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
                CoreAction::ApplyLocalClipboard { rev, owner, text, sha256 } => {
                    let byte_len = text.len();
                    self.clipboard.submit_write(ClipboardWriteJob { rev, owner, sha256, byte_len, text });
                }
            }
        }

        if disconnects.iter().any(|(peer, _)| sent_peers.contains(peer)) {
            tokio::time::sleep(GRACEFUL_FLUSH_WAIT).await;
        }
        for (peer, reason) in disconnects {
            match reason {
                PeerDisconnectReason::Revoked
                | PeerDisconnectReason::SelfLeft
                | PeerDisconnectReason::Untrusted
                | PeerDisconnectReason::PendingApproval => {
                    // 立即更新内存撤销状态并断开连接，绝不等待磁盘落盘。
                    if reason == PeerDisconnectReason::Revoked {
                        let mut store = lock_trust_write(&self.trust);
                        if let Err(err) = store.revoke(peer) {
                            warn!(?peer, error = %err, "failed to enqueue trust revocation; dirty flag retained");
                        }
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
}
