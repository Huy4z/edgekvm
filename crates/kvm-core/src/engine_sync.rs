//! `PeerGroupEngine` 的连接生命周期、成员管理、排布编辑与文本剪贴板入口。

use std::time::Instant;

use kvm_layout::{DisplayGroup, HotplugResult, LayoutError, SnapResult};
use kvm_proto::{DeviceId, Frame, PROTOCOL_VERSION, WireMember};

use crate::actions::{CoreAction, PeerDisconnectReason};
use crate::clipboard::{ClipboardError, LocalClipboardOutcome};
use crate::engine::PeerGroupEngine;
use crate::membership::MembershipSyncOutcome;
use crate::peer_group::{HEARTBEAT_TIMEOUT, PING_INTERVAL, PeerConnectionState};

impl PeerGroupEngine {
    /// 在工作区中添加一台设备的本机屏组（初始化或测试摆放）。
    pub fn add_device_to_workspace(&mut self, group: DisplayGroup, x: i32, y: i32) -> Result<(), LayoutError> {
        self.layout_sync.add_device(group, x, y)
    }

    /// 通过 6 位配对码完成直接配对，清除旧墓碑并向已连接在线成员广播 `MembershipSync`。
    pub fn pair_device(
        &mut self,
        device_id: DeviceId,
        display_name: impl Into<String>,
        last_addrs: Vec<String>,
    ) -> Vec<CoreAction> {
        let sync = self.membership.pair_device(device_id, display_name, last_addrs);
        self.broadcast_frame(sync, None)
    }

    /// 同意待审批的群内新引入设备，并广播最新成员列表。
    pub fn approve_pending_peer(&mut self, device_id: DeviceId) -> Vec<CoreAction> {
        match self.membership.approve_pending(device_id) {
            Some(sync) => self.broadcast_frame(sync, None),
            None => Vec::new(),
        }
    }

    /// 拒绝待审批的群内新引入设备。
    pub fn reject_pending_peer(&mut self, device_id: &DeviceId) -> bool {
        self.membership.reject_pending(device_id)
    }

    /// 移除群内指定设备（写入撤销墓碑、向全群广播，若在线则立即断开并释放键位）。
    pub fn remove_device(&mut self, device_id: DeviceId, now: Instant) -> Vec<CoreAction> {
        let Some(sync) = self.membership.remove_device(device_id) else {
            return Vec::new();
        };
        let mut out = self.broadcast_frame(sync, None);
        if device_id != self.local_device && self.is_peer_connected(&device_id) {
            out.extend(self.disconnect_peer_internal(device_id, PeerDisconnectReason::Revoked, now));
        }
        out
    }

    /// 本机主动退出信任设备群：向所有在线成员广播本机撤销墓碑，随后释放并断开全部连接。
    pub fn self_leave(&mut self, now: Instant) -> Vec<CoreAction> {
        let sync = self.membership.self_leave();
        let mut out = self.broadcast_frame(sync, None);
        let all_peers = self.connected_peers();
        for peer in all_peers {
            out.extend(self.disconnect_peer_internal(peer, PeerDisconnectReason::SelfLeft, now));
        }
        out
    }

    /// 拖动工作区内某台设备的本机屏组，并向所有已连接成员广播整份 `LayoutSnapshot`。
    pub fn drag_device(
        &mut self,
        device_id: &DeviceId,
        target_x: i32,
        target_y: i32,
    ) -> Result<(SnapResult, Vec<CoreAction>), LayoutError> {
        let (res, snap) = self.layout_sync.drag_device(device_id, target_x, target_y)?;
        let actions = self.broadcast_frame(snap, None);
        Ok((res, actions))
    }

    /// 本机屏组变更（热插拔）：更新工作区并广播单写权威 `DisplayGroupUpdate`。
    pub fn update_local_display_group(
        &mut self,
        new_group: DisplayGroup,
    ) -> Result<(HotplugResult, Vec<CoreAction>), LayoutError> {
        let (res, frame) = self.layout_sync.update_local_display_group(new_group)?;
        let mut actions = self.broadcast_frame(frame, None);
        self.ensure_valid_pointer_focus(&mut actions);
        Ok((res, actions))
    }

    /// 本机文本剪贴板变化：通过两层防回环检查，若为新内容则向全群广播极轻 `ClipboardOffer`。
    pub fn on_local_clipboard_changed(
        &mut self,
        text: &str,
        self_write_marker: bool,
    ) -> (LocalClipboardOutcome, Vec<CoreAction>) {
        let outcome = self.clipboard.on_local_text_changed(text, self_write_marker, self.switches.can_sync_clipboard());
        let actions = match outcome {
            LocalClipboardOutcome::EmitOffer(meta) => self.broadcast_frame(meta.to_frame(), None),
            _ => Vec::new(),
        };
        (outcome, actions)
    }

    /// 慢通道收到远端剪贴板正文：登记两层防回环并发出 `ApplyLocalClipboard`。
    pub fn on_remote_clipboard_text_received(
        &mut self,
        rev: u64,
        owner: DeviceId,
        text: String,
    ) -> Result<Vec<CoreAction>, ClipboardError> {
        let Some(sha256) =
            self.clipboard.on_remote_text_received(rev, owner, &text, self.switches.can_sync_clipboard())?
        else {
            return Ok(Vec::new());
        };
        Ok(vec![CoreAction::ApplyLocalClipboard { rev, owner, text, sha256 }])
    }

    /// 本机剪贴板实际写入确认成功后调用：正式标记远端 offer 已应用。
    pub fn on_remote_clipboard_apply_succeeded(&mut self, rev: u64, owner: DeviceId, sha256: [u8; 32]) {
        self.clipboard.on_remote_apply_succeeded(rev, owner, sha256);
    }

    /// 本机剪贴板写入失败/被覆盖/被禁用跳过时调用：保留未应用状态，允许后续再次按需拉取。
    pub fn on_remote_clipboard_apply_failed(&mut self, rev: u64, owner: DeviceId, sha256: [u8; 32]) {
        self.clipboard.on_remote_apply_failed(rev, owner, sha256);
    }

    /// 粘贴前或焦点切回本机时按需拉取远端剪贴板正文。
    pub fn request_clipboard_fetch(&mut self) -> Vec<CoreAction> {
        match self.clipboard.request_fetch_if_needed(self.switches.can_sync_clipboard()) {
            Some((to, frame)) if self.is_peer_connected(&to) => vec![CoreAction::Send { to, frame }],
            Some(_) => {
                self.clipboard.clear_pending_fetch();
                Vec::new()
            }
            None => Vec::new(),
        }
    }

    /// 新远端设备完成 mTLS 建连。
    pub fn on_peer_connected(&mut self, peer: DeviceId, now: Instant) -> Vec<CoreAction> {
        if peer == self.local_device {
            return Vec::new();
        }
        if self.membership.is_revoked(&peer) {
            return vec![CoreAction::DisconnectPeer { peer, reason: PeerDisconnectReason::Revoked }];
        }
        if self.membership.is_pending_approval(&peer) {
            return vec![CoreAction::DisconnectPeer { peer, reason: PeerDisconnectReason::PendingApproval }];
        }
        if !self.membership.is_trusted(&peer) {
            return vec![CoreAction::DisconnectPeer { peer, reason: PeerDisconnectReason::Untrusted }];
        }

        self.peers.insert(peer.0, PeerConnectionState::new(peer, now));
        let _ = self.layout_sync.workspace_mut().set_online(&peer, true);

        let mut out = vec![CoreAction::Send {
            to: peer,
            frame: Frame::PeerHello {
                version: PROTOCOL_VERSION,
                capabilities: 0,
                device_id: self.local_device,
                display_name: self.display_name.clone(),
            },
        }];
        for dg in self.layout_sync.known_display_group_frames(Some(peer)) {
            out.push(CoreAction::Send { to: peer, frame: dg });
        }
        out.push(CoreAction::Send { to: peer, frame: self.layout_sync.digest_frame() });
        out.push(CoreAction::Send { to: peer, frame: self.membership.sync_frame() });
        if self.switches.can_sync_clipboard()
            && let Some(offer) = self.clipboard.latest_local().copied()
        {
            out.push(CoreAction::Send { to: peer, frame: offer.to_frame() });
        }
        out
    }

    /// 某台远端设备断开连接：只清理该设备的入站/出站键位与租约，绝不影响其余设备。
    pub fn on_peer_disconnected(&mut self, peer: DeviceId, now: Instant) -> Vec<CoreAction> {
        let mut out = Vec::new();
        self.cleanup_peer_state(peer, now, &mut out);
        out
    }

    /// 某台远端设备快通道发送队列满产生背压：立刻只断开该设备并释放其键位。
    pub fn on_peer_backpressure(&mut self, peer: DeviceId, now: Instant) -> Vec<CoreAction> {
        self.disconnect_peer_internal(peer, PeerDisconnectReason::Backpressure, now)
    }

    /// 定时器滴答：每 1 秒向已连接成员发心跳，超过 3 秒无回包只断开超时成员。
    pub fn on_tick(&mut self, now: Instant) -> Vec<CoreAction> {
        let mut out = Vec::new();
        let mut timed_out = Vec::new();

        for peer in self.peers.values_mut() {
            if now.duration_since(peer.last_rx) > HEARTBEAT_TIMEOUT {
                timed_out.push(peer.device_id);
                continue;
            }
            if now.duration_since(peer.last_ping) >= PING_INTERVAL {
                peer.last_ping = now;
                peer.ping_nonce = peer.ping_nonce.wrapping_add(1);
                if peer.ping_inflight.is_none() {
                    peer.ping_inflight = Some((peer.ping_nonce, now));
                }
                let nonce = peer.ping_inflight.map_or(peer.ping_nonce, |(n, _)| n);
                out.push(CoreAction::Send { to: peer.device_id, frame: Frame::Ping { nonce } });
            }
        }

        for peer in timed_out {
            out.extend(self.disconnect_peer_internal(peer, PeerDisconnectReason::HeartbeatTimeout, now));
        }
        out
    }

    pub(crate) fn on_membership_sync(
        &mut self,
        from: DeviceId,
        rev: u64,
        author_id: DeviceId,
        members: Vec<WireMember>,
        now: Instant,
        out: &mut Vec<CoreAction>,
    ) {
        match self.membership.apply_sync(rev, author_id, members, self.switches.auto_trust_peer_introduced()) {
            MembershipSyncOutcome::Accepted { forward, reply, newly_revoked, newly_pending, .. } => {
                out.extend(self.broadcast_frame(forward, Some(from)));
                if let Some(merged_reply) = reply {
                    out.push(CoreAction::Send { to: from, frame: merged_reply });
                }
                for pending in newly_pending {
                    out.push(CoreAction::PendingPeerApproval(pending));
                }
                for revoked_id in newly_revoked {
                    if revoked_id == self.local_device {
                        let all = self.connected_peers();
                        for p in all {
                            out.extend(self.disconnect_peer_internal(p, PeerDisconnectReason::Revoked, now));
                        }
                        break;
                    }
                    if self.is_peer_connected(&revoked_id) {
                        out.extend(self.disconnect_peer_internal(revoked_id, PeerDisconnectReason::Revoked, now));
                    }
                }
            }
            MembershipSyncOutcome::LocalNewer { reply } => {
                out.push(CoreAction::Send { to: from, frame: reply });
            }
            MembershipSyncOutcome::Ignored => {}
        }
    }
}
