//! `PeerGroupEngine` 的入站领域消息分发、抢占裁决、同时进入对冲与一跳移交。

use std::cmp::Ordering;
use std::time::Instant;

use kvm_event::{DeviceId, InputEvent};
use kvm_layout::{EdgeSide, ScreenId};

use crate::actions::{CoreAction, PeerDisconnectReason};
use crate::engine::PeerGroupEngine;
use crate::key_guard::channel_for_event;
use crate::layout_sync::{DigestOutcome, LayoutSyncOutcome};
use crate::message::{ControlChannel, PEER_PROTOCOL_VERSION, PeerMessage, RevokeReason};
use crate::peer_group::IncomingPointerCursor;
use crate::routing::{FocusMode, MotionStep, map_entry_to_screen, step_pointer_on_workspace};

impl PeerGroupEngine {
    /// 校验入站消息来源权限并刷新已连接对端的心跳时间。
    fn admit_incoming_peer(&mut self, from: DeviceId, now: Instant) -> Result<(), Vec<CoreAction>> {
        if self.membership.is_revoked(&from) {
            return Err(self.disconnect_peer_internal(from, PeerDisconnectReason::Revoked, now));
        }
        if self.membership.is_pending_approval(&from) {
            return Err(self.disconnect_peer_internal(from, PeerDisconnectReason::PendingApproval, now));
        }
        if !self.is_peer_connected(&from) {
            return Err(Vec::new());
        }
        if let Some(peer) = self.peers.get_mut(&from.0) {
            peer.last_rx = now;
        }
        Ok(())
    }

    /// 收到无法映射为当前领域消息的远端帧（如旧版单连接帧）时，仍执行撤销/待审批断连门禁与心跳刷新。
    pub fn on_unsupported_message(&mut self, from: DeviceId, now: Instant) -> Vec<CoreAction> {
        match self.admit_incoming_peer(from, now) {
            Ok(()) => Vec::new(),
            Err(actions) => actions,
        }
    }

    /// 处理来自远端设备 `from` 的一条领域对等消息。
    pub fn on_message(&mut self, from: DeviceId, message: PeerMessage, now: Instant) -> Vec<CoreAction> {
        if let Err(actions) = self.admit_incoming_peer(from, now) {
            return actions;
        }

        let mut out = Vec::new();
        match message {
            PeerMessage::PeerHello { version, capabilities, device_id, .. } => {
                if version != PEER_PROTOCOL_VERSION || device_id != from {
                    return self.disconnect_peer_internal(from, PeerDisconnectReason::VersionMismatch(version), now);
                }
                if let Some(peer) = self.peers.get_mut(&from.0) {
                    peer.handshake_ready = true;
                    peer.capabilities = capabilities;
                }
            }
            PeerMessage::Ping { nonce } => {
                out.push(CoreAction::Send { to: from, message: PeerMessage::Pong { nonce } });
            }
            PeerMessage::Pong { nonce } => {
                if let Some(peer) = self.peers.get_mut(&from.0)
                    && let Some((n, sent_at)) = peer.ping_inflight
                    && n == nonce
                {
                    peer.rtt = Some(now.saturating_duration_since(sent_at));
                    peer.ping_inflight = None;
                }
            }
            PeerMessage::PointerEnter { serial, target_screen, entry_edge, norm_pos_milli } => {
                self.on_incoming_pointer_enter(from, serial, target_screen, entry_edge, norm_pos_milli, &mut out);
            }
            PeerMessage::PointerLeave { serial } => {
                if self.incoming_pointer_lease == Some((from, serial)) {
                    for ev in self.inbound_keys.release_channel(from, ControlChannel::Pointer) {
                        out.push(CoreAction::Inject(ev));
                    }
                    self.incoming_pointer_lease = None;
                    self.incoming_pointer_cursor = None;
                }
            }
            PeerMessage::FocusAcquire { serial, target_screen } => {
                self.on_incoming_focus_acquire(from, serial, target_screen, &mut out);
            }
            PeerMessage::FocusRelease { serial } => {
                if self.incoming_keyboard_lease == Some((from, serial)) {
                    for ev in self.inbound_keys.release_channel(from, ControlChannel::Keyboard) {
                        out.push(CoreAction::Inject(ev));
                    }
                    self.incoming_keyboard_lease = None;
                    self.incoming_focused_screen = None;
                }
            }
            PeerMessage::ControlRevoked { channel, serial, reason } => {
                self.on_control_revoked(from, channel, serial, reason, &mut out);
            }
            PeerMessage::Handoff { target_device, target_screen, entry_edge, norm_pos_milli } => {
                self.on_handoff(from, target_device, target_screen, entry_edge, norm_pos_milli, now, &mut out);
            }
            PeerMessage::Input { event, .. } => self.on_incoming_input(from, event, &mut out),
            PeerMessage::Ack { .. } => {}
            PeerMessage::DisplayGroupUpdate(group) => {
                let res = if group.device_id == from {
                    self.layout_sync.apply_remote_display_group(from, group)
                } else if group.device_id != self.local_device && !self.is_peer_connected(&group.device_id) {
                    self.layout_sync.apply_cached_display_group(group)
                } else {
                    Ok(crate::layout_sync::DisplayGroupOutcome::RejectedWrongAuthor)
                };
                if res.is_ok() {
                    self.ensure_valid_pointer_focus(&mut out);
                }
            }
            PeerMessage::LayoutSnapshot(snapshot) => match self.layout_sync.apply_remote_snapshot(snapshot) {
                LayoutSyncOutcome::Accepted { forward, conflict } => {
                    out.extend(self.broadcast_message(forward, Some(from)));
                    if let Some(notice) = conflict {
                        out.push(CoreAction::LayoutConflict(notice));
                    }
                    self.ensure_valid_pointer_focus(&mut out);
                }
                LayoutSyncOutcome::LocalNewer { reply } => out.push(CoreAction::Send { to: from, message: reply }),
                LayoutSyncOutcome::Ignored | LayoutSyncOutcome::RejectedInvalid(_) => {}
            },
            PeerMessage::LayoutDigest { rev, author_id, sha256 } => {
                match self.layout_sync.on_remote_digest(rev, author_id, sha256) {
                    DigestOutcome::UpToDate => {}
                    DigestOutcome::NeedSnapshot(req) | DigestOutcome::LocalNewer(req) => {
                        out.push(CoreAction::Send { to: from, message: req });
                    }
                }
            }
            PeerMessage::LayoutRequest => {
                out.push(CoreAction::Send { to: from, message: self.layout_sync.snapshot_message() });
            }
            PeerMessage::MembershipSync { rev, author_id, members } => {
                self.on_membership_sync(from, rev, author_id, members, now, &mut out);
            }
            PeerMessage::ClipboardOffer(meta) => {
                let _ = self.clipboard.on_remote_offer(
                    meta.rev,
                    meta.owner,
                    meta.byte_len,
                    meta.sha256,
                    self.switches.can_sync_clipboard(),
                );
            }
            PeerMessage::ClipboardFetch { rev, owner } => {
                match self.clipboard.can_serve_fetch(rev, owner, self.switches.can_sync_clipboard()) {
                    Ok(()) => out.push(CoreAction::ServeClipboard { to: from, rev }),
                    Err(reason) => out.push(CoreAction::RejectClipboard { to: from, rev, reason }),
                }
            }
        }

        self.sync_grab_mask(&mut out);
        out
    }

    /// 平台共享边触发的入站光标跨边事件：作为中间设备不中继，直接向当前控制方发一跳 `Handoff`。
    pub fn on_incoming_edge_handoff(
        &mut self,
        target_device: DeviceId,
        target_screen: ScreenId,
        entry_edge: EdgeSide,
        norm_pos_milli: u16,
    ) -> Vec<CoreAction> {
        let Some((controller, _serial)) = self.incoming_pointer_lease else {
            return Vec::new();
        };
        if self.inbound_keys.has_pressed(controller, ControlChannel::Pointer) {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.emit_handoff_to_controller(controller, target_device, target_screen, entry_edge, norm_pos_milli, &mut out);
        out
    }

    fn on_incoming_pointer_enter(
        &mut self,
        from: DeviceId,
        serial: u32,
        target_screen: ScreenId,
        entry_edge: EdgeSide,
        norm_pos_milli: u16,
        out: &mut Vec<CoreAction>,
    ) {
        if !self.switches.can_accept_incoming_control() {
            out.push(CoreAction::Send {
                to: from,
                message: PeerMessage::ControlRevoked {
                    channel: ControlChannel::Pointer,
                    serial,
                    reason: RevokeReason::Disabled,
                },
            });
            return;
        }

        if self.routing.pointer_device == from {
            match self.local_device.0.cmp(&from.0) {
                Ordering::Greater => {
                    out.push(CoreAction::Send {
                        to: from,
                        message: PeerMessage::ControlRevoked {
                            channel: ControlChannel::Pointer,
                            serial,
                            reason: RevokeReason::Preempted,
                        },
                    });
                    return;
                }
                Ordering::Less | Ordering::Equal => {
                    self.outbound_keys.release_channel(from, ControlChannel::Pointer);
                    self.return_pointer_to_local(out);
                }
            }
        }

        if let Some((old_peer, old_serial)) = self.incoming_pointer_lease
            && old_peer != from
        {
            for ev in self.inbound_keys.release_channel(old_peer, ControlChannel::Pointer) {
                out.push(CoreAction::Inject(ev));
            }
            out.push(CoreAction::Send {
                to: old_peer,
                message: PeerMessage::ControlRevoked {
                    channel: ControlChannel::Pointer,
                    serial: old_serial,
                    reason: RevokeReason::Preempted,
                },
            });
        }

        self.incoming_pointer_lease = Some((from, serial));
        if let Some(landing) =
            map_entry_to_screen(self.workspace(), &self.local_device, &target_screen, entry_edge, norm_pos_milli)
        {
            self.incoming_pointer_cursor =
                Some(IncomingPointerCursor { screen_id: landing.screen_id.clone(), world_xy: landing.world_xy });
            out.push(CoreAction::MovePointerAbsolute {
                screen_id: landing.screen_id,
                x: landing.local_xy.0,
                y: landing.local_xy.1,
            });
        }
        out.push(CoreAction::Send { to: from, message: PeerMessage::Ack { serial } });
    }

    fn on_incoming_focus_acquire(
        &mut self,
        from: DeviceId,
        serial: u32,
        target_screen: ScreenId,
        out: &mut Vec<CoreAction>,
    ) {
        if !self.switches.can_accept_incoming_control() {
            out.push(CoreAction::Send {
                to: from,
                message: PeerMessage::ControlRevoked {
                    channel: ControlChannel::Keyboard,
                    serial,
                    reason: RevokeReason::Disabled,
                },
            });
            return;
        }

        if self.routing.focused_device == from {
            match self.local_device.0.cmp(&from.0) {
                Ordering::Greater => {
                    out.push(CoreAction::Send {
                        to: from,
                        message: PeerMessage::ControlRevoked {
                            channel: ControlChannel::Keyboard,
                            serial,
                            reason: RevokeReason::Preempted,
                        },
                    });
                    return;
                }
                Ordering::Less | Ordering::Equal => {
                    self.outbound_keys.release_channel(from, ControlChannel::Keyboard);
                    self.return_focus_to_local(out);
                }
            }
        }

        if let Some((old_peer, old_serial)) = self.incoming_keyboard_lease
            && old_peer != from
        {
            for ev in self.inbound_keys.release_channel(old_peer, ControlChannel::Keyboard) {
                out.push(CoreAction::Inject(ev));
            }
            out.push(CoreAction::Send {
                to: old_peer,
                message: PeerMessage::ControlRevoked {
                    channel: ControlChannel::Keyboard,
                    serial: old_serial,
                    reason: RevokeReason::Preempted,
                },
            });
        }

        self.incoming_keyboard_lease = Some((from, serial));
        self.incoming_focused_screen = Some(target_screen);
        out.push(CoreAction::Send { to: from, message: PeerMessage::Ack { serial } });
        out.extend(self.request_clipboard_fetch());
    }

    fn on_control_revoked(
        &mut self,
        from: DeviceId,
        channel: ControlChannel,
        serial: u32,
        reason: RevokeReason,
        out: &mut Vec<CoreAction>,
    ) {
        match channel {
            ControlChannel::Pointer
                if self.routing.pointer_device == from && (serial == self.outbound_pointer_serial || serial == 0) =>
            {
                self.outbound_keys.release_channel(from, ControlChannel::Pointer);
                self.return_pointer_to_local(out);
                out.push(CoreAction::ControlRevokedNotice { peer: from, channel, reason });
            }
            ControlChannel::Keyboard
                if self.routing.focused_device == from && (serial == self.outbound_keyboard_serial || serial == 0) =>
            {
                self.outbound_keys.release_channel(from, ControlChannel::Keyboard);
                self.return_focus_to_local(out);
                out.push(CoreAction::ControlRevokedNotice { peer: from, channel, reason });
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_handoff(
        &mut self,
        from: DeviceId,
        target_device: DeviceId,
        target_screen: ScreenId,
        entry_edge: EdgeSide,
        norm_pos_milli: u16,
        now: Instant,
        out: &mut Vec<CoreAction>,
    ) {
        if self.routing.pointer_device != from {
            return;
        }
        self.release_outbound_pointer(true, now, out);

        if target_device == self.local_device {
            if let Some(landing) =
                map_entry_to_screen(self.workspace(), &self.local_device, &target_screen, entry_edge, norm_pos_milli)
            {
                self.routing.pointer_device = self.local_device;
                self.routing.pointer_screen = landing.screen_id.clone();
                self.routing.pointer_xy = landing.world_xy;
                out.push(CoreAction::MovePointerAbsolute {
                    screen_id: landing.screen_id.clone(),
                    x: landing.local_xy.0,
                    y: landing.local_xy.1,
                });
                if self.routing.focus_mode == FocusMode::Follow {
                    self.request_focus_switch(self.local_device, landing.screen_id, now, out);
                }
            } else {
                self.return_pointer_to_local(out);
                if self.routing.focus_mode == FocusMode::Follow {
                    let s = self.routing.pointer_screen.clone();
                    self.request_focus_switch(self.local_device, s, now, out);
                }
            }
            return;
        }

        if self.switches.can_share_outbound() && self.is_peer_connected(&target_device) {
            let world_xy =
                map_entry_to_screen(self.workspace(), &target_device, &target_screen, entry_edge, norm_pos_milli)
                    .map_or((0, 0), |l| l.world_xy);
            self.switch_pointer_to(
                target_device,
                target_screen.clone(),
                entry_edge,
                norm_pos_milli,
                world_xy,
                now,
                out,
            );
            if self.routing.focus_mode == FocusMode::Follow {
                self.request_focus_switch(target_device, target_screen, now, out);
            }
        } else {
            self.return_pointer_to_local(out);
        }
    }

    fn on_incoming_input(&mut self, from: DeviceId, event: InputEvent, out: &mut Vec<CoreAction>) {
        let ch = channel_for_event(&event);
        let authorized = match ch {
            ControlChannel::Pointer => self.incoming_pointer_lease.is_some_and(|(p, _)| p == from),
            ControlChannel::Keyboard => self.incoming_keyboard_lease.is_some_and(|(p, _)| p == from),
        };
        if !authorized || !self.inbound_keys.track(from, ch, &event) {
            return;
        }
        out.push(CoreAction::Inject(event));

        if let InputEvent::MouseMotion { dx, dy } = event
            && let Some(cursor) = self.incoming_pointer_cursor.clone()
        {
            let mut dummy_edge = None;
            let mut dummy_prog = 0;
            let step = step_pointer_on_workspace(
                self.workspace(),
                &self.local_device,
                &cursor.screen_id,
                cursor.world_xy,
                dx,
                dy,
                false,
                self.inbound_keys.has_pressed(from, ControlChannel::Pointer),
                false,
                1,
                &mut dummy_edge,
                &mut dummy_prog,
            );
            match step {
                MotionStep::Stay { screen_id, world_xy } => {
                    self.incoming_pointer_cursor = Some(IncomingPointerCursor { screen_id, world_xy });
                }
                MotionStep::BlockedFocusLocked { world_xy }
                | MotionStep::BlockedEdgeBuffer { world_xy, .. }
                | MotionStep::BlockedHeldButton { world_xy } => {
                    self.incoming_pointer_cursor =
                        Some(IncomingPointerCursor { screen_id: cursor.screen_id, world_xy });
                }
                MotionStep::Crossed(crossing) => {
                    self.emit_handoff_to_controller(
                        from,
                        crossing.to.device_id,
                        crossing.to.screen_id,
                        crossing.to.side,
                        crossing.norm_pos_milli,
                        out,
                    );
                }
            }
        }
    }
}
