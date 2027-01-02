//! `DaemonRuntime` 运行期辅助操作（成员同步到信任库/连接池、有界异步确认、状态快照、指针归还、排布广播与关停 flush）。

use std::net::SocketAddr;
use std::time::Instant;

use anyhow::anyhow;
use kvm_event::DeviceId;
use kvm_layout::{ScreenId, world_to_screen_local};
use kvm_platform::{DisplayGroupProvider, EdgeInputCapture, GrabMask as PlatformGrabMask, InputInjector};
use kvm_proto::Frame;
use kvm_transport::{PendingTrustWrite, TrustedPeer, unix_now_secs};
use tokio::sync::oneshot;
use tracing::warn;

use super::{DaemonRuntime, lock_trust_write};
use crate::config::{DaemonStateFile, SavedWorkspaceLayout};
use crate::daemon_pairing::parse_peer_addrs;
use crate::daemon_state::DaemonEvent;
use crate::daemon_trust::{await_trust_persist, retry_and_flush_trust_async};

impl<D, C, I> DaemonRuntime<D, C, I>
where
    D: DisplayGroupProvider,
    C: EdgeInputCapture,
    I: InputInjector,
{
    /// 把「等待信任落盘确认再回复调用方」移出事件循环热路径，受有界信号量限制。
    pub(super) fn spawn_reply_after_trust_persist(
        &self,
        persist: anyhow::Result<Option<PendingTrustWrite>>,
        reply: oneshot::Sender<anyhow::Result<()>>,
    ) {
        let pending = match persist {
            Ok(Some(pending)) => pending,
            Ok(None) => {
                let _ = reply.send(Ok(()));
                return;
            }
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };
        let Ok(permit) = self.persist_confirm_sem.clone().try_acquire_owned() else {
            let _ = reply.send(Err(anyhow!("too many pending trust persistence confirmations")));
            return;
        };
        tokio::spawn(async move {
            let _permit = permit;
            let res = await_trust_persist(Some(pending)).await;
            let _ = reply.send(res);
        });
    }

    /// 配对完成后在事件循环外等待信任落盘确认：仅在落盘真正成功后才发出 `PairingCompleted`；
    /// 落盘失败则发出 `PairingFailed`（绝不在落盘失败后仍报成功）。
    pub(super) fn spawn_pairing_confirm(
        &self,
        persist: anyhow::Result<Option<PendingTrustWrite>>,
        session_id: u64,
        peer_device_id: DeviceId,
        peer_name: String,
    ) {
        let events_tx = self.events_tx.clone();
        let pending = match persist {
            Ok(pending) => pending,
            Err(err) => {
                let _ = events_tx.send(DaemonEvent::PairingFailed {
                    session_id,
                    reason: format!("trust store persistence failed: {err}"),
                });
                let _ = events_tx.send(DaemonEvent::StateChanged);
                return;
            }
        };
        let Ok(permit) = self.persist_confirm_sem.clone().try_acquire_owned() else {
            let _ = events_tx.send(DaemonEvent::PairingFailed {
                session_id,
                reason: "too many pending trust persistence confirmations".to_string(),
            });
            let _ = events_tx.send(DaemonEvent::StateChanged);
            return;
        };
        tokio::spawn(async move {
            let _permit = permit;
            match await_trust_persist(pending).await {
                Ok(()) => {
                    let _ = events_tx.send(DaemonEvent::PairingCompleted { peer_device_id, peer_name });
                }
                Err(err) => {
                    let _ = events_tx.send(DaemonEvent::PairingFailed {
                        session_id,
                        reason: format!("trust store persistence failed: {err}"),
                    });
                }
            }
            let _ = events_tx.send(DaemonEvent::StateChanged);
        });
    }

    /// 把 `PeerGroupEngine::membership` 同步到 `TrustStore` 与 `PeerPool`（内存与连接池立即生效）。
    /// 提交错误绝不丢弃，且存在未落盘脏状态时主动重试完整快照，向调用方返回真实待确认句柄或错误。
    pub(super) fn sync_membership_to_transport(&mut self) -> anyhow::Result<Option<PendingTrustWrite>> {
        if self.engine.membership().is_revoked(&self.local_id) {
            let (all_known, submit_res) = {
                let mut store = lock_trust_write(&self.trust);
                let ids: Vec<DeviceId> = store.peers().map(|p| p.device_id).collect();
                let mut last_err = None;
                for &peer in &ids {
                    if store.is_trusted(peer)
                        && let Err(err) = store.revoke(peer)
                    {
                        last_err = Some(err);
                    }
                }
                let res = match last_err {
                    Some(err) => Err(err),
                    None => store.retry_if_dirty(),
                };
                (ids, res)
            };
            for peer in all_known {
                self.pool.revoke_peer(peer);
            }
            for peer in self.pool.connected_peers() {
                self.pool.revoke_peer(peer.device_id);
            }
            return submit_res.map_err(anyhow::Error::from);
        }

        let mut pool_revokes: Vec<DeviceId> = Vec::new();
        let mut pool_upserts: Vec<(DeviceId, Vec<SocketAddr>)> = Vec::new();
        let submit_res = {
            let mut store = lock_trust_write(&self.trust);
            let mut last_err = None;
            for member in self.engine.membership().members() {
                if member.device_id == self.local_id {
                    continue;
                }
                if member.revoked {
                    if store.is_trusted(member.device_id)
                        && let Err(err) = store.revoke(member.device_id)
                    {
                        last_err = Some(err);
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
                    if was_revoked && let Err(err) = store.clear_revocation_on_re_pair(member.device_id) {
                        last_err = Some(err);
                    }
                    let paired_at_unix = existing
                        .as_ref()
                        .filter(|record| !record.revoked)
                        .map_or_else(unix_now_secs, |record| record.paired_at_unix);
                    if let Err(err) = store.upsert_trusted(TrustedPeer {
                        device_id: member.device_id,
                        display_name: member.display_name.clone(),
                        last_addrs: addrs.clone(),
                        paired_at_unix,
                        revoked: false,
                    }) {
                        last_err = Some(err);
                    }
                }
                pool_upserts.push((member.device_id, addrs));
            }
            match last_err {
                Some(err) => Err(err),
                None => store.retry_if_dirty(),
            }
        };
        for peer in pool_revokes {
            self.pool.revoke_peer(peer);
        }
        for (peer, addrs) in pool_upserts {
            self.pool.upsert_trusted_peer(peer, addrs);
        }
        submit_res.map_err(anyhow::Error::from)
    }

    pub(super) fn persist_state(&self) {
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
        let _ = self.persister.save(state);
    }

    pub(super) fn local_return_position(&self) -> (ScreenId, i32, i32) {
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

    pub(super) fn broadcast_layout_digest(&self) {
        let digest = Frame::LayoutDigest {
            rev: self.engine.workspace().layout.rev,
            author_id: self.engine.workspace().layout.author_id,
            sha256: kvm_core::compute_layout_digest(&self.engine.workspace().layout),
        };
        for peer in self.engine.connected_peers() {
            let _ = self.pool.try_send(peer, digest.clone());
        }
    }

    pub(super) async fn shutdown_cleanup(&mut self, shutdown_reply: Option<oneshot::Sender<anyhow::Result<()>>>) {
        let now = Instant::now();
        let escape = self.engine.emergency_escape(now);
        self.apply_actions(escape, now).await;
        let _ = self.platform.capture.set_grab_mask(PlatformGrabMask::NONE);
        let _ = self.platform.injector.release_all();
        self.clipboard.shutdown().await;
        self.persist_state();

        // 关停路径在完成状态与信任库落盘（含脏快照重试）后才回复调用方，并透传失败原因。
        let state_flush = self.persister.flush_async().await;
        let trust_flush = retry_and_flush_trust_async(self.trust.clone()).await;
        let shutdown_res = match (state_flush, trust_flush) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(e), Ok(())) => {
                warn!(error = %e, "failed to flush daemon state on shutdown");
                Err(anyhow!("failed to flush daemon state on shutdown: {e}"))
            }
            (Ok(()), Err(e)) => {
                warn!(error = %e, "failed to flush trust store on shutdown");
                Err(anyhow!("failed to flush trust store on shutdown: {e}"))
            }
            (Err(se), Err(te)) => {
                warn!(state_err = %se, trust_err = %te, "failed to flush daemon state and trust store on shutdown");
                Err(anyhow!("shutdown flush failed: state={se}; trust={te}"))
            }
        };
        if let Some(reply) = shutdown_reply {
            let _ = reply.send(shutdown_res);
        }
    }
}
