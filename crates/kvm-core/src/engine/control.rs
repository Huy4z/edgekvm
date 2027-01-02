//! `PeerGroupEngine` 的内部租约切换、按来源清理与抓取掩码同步辅助方法。

use std::time::{Duration, Instant};

use kvm_event::{DeviceId, InputEvent};
use kvm_layout::{EdgeSide, ScreenId};

use super::{PeerGroupEngine, PointerTarget};
use crate::actions::{CoreAction, PeerDisconnectReason};
use crate::message::{ControlChannel, PeerMessage, RevokeReason};
use crate::routing::{
    DEFAULT_EDGE_BUFFER_THRESHOLD, FocusMode, map_entry_to_screen, primary_screen_center, screen_world_rect,
};

/// 平台共享边触发模式下，连续推入同一共享边的有效时间窗口。
const EDGE_BUFFER_TOUCH_WINDOW: Duration = Duration::from_millis(450);

impl PeerGroupEngine {
    /// 平台层上报本机光标触发了外轮廓共享边：切出指针到对端设备。
    ///
    /// 若开启了 `routing.edge_buffer`，同一 `(edge_id, screen_id)` 首次触发会被缓冲拦截
    /// （由上层平台立即 `release_to_local` 归还本地光标），需在短时间窗口内再次向该共享边推入才跨屏。
    pub fn on_local_edge_crossed(
        &mut self,
        edge_id: &str,
        screen_id: &ScreenId,
        edge: EdgeSide,
        norm_pos_milli: u16,
        now: Instant,
    ) -> Vec<CoreAction> {
        if !self.switches.can_share_outbound()
            || self.routing.pointer_device != self.local_device
            || self.routing.focus_locked
            || self.held.has_held_buttons()
        {
            return Vec::new();
        }
        let found = self.workspace().shared_edges().into_iter().find(|se| {
            se.id == edge_id
                || se.endpoint_for(&self.local_device).is_some_and(|ep| &ep.screen_id == screen_id && ep.side == edge)
        });
        let Some(shared) = found else {
            return Vec::new();
        };
        let Some(other) = shared.other_endpoint(&self.local_device).cloned() else {
            return Vec::new();
        };
        if other.device_id == self.local_device || !self.is_peer_connected(&other.device_id) {
            return Vec::new();
        }
        if self.routing.edge_buffer {
            let key = format!("{}:{}", shared.id, screen_id.as_str());
            let within_window = self.routing.edge_buffer_edge_id.as_deref() == Some(key.as_str())
                && self
                    .edge_buffer_last_hit
                    .is_some_and(|prev| now.saturating_duration_since(prev) <= EDGE_BUFFER_TOUCH_WINDOW);
            if !within_window {
                self.routing.edge_buffer_edge_id = Some(key);
                self.routing.edge_buffer_progress = 0;
            }
            self.routing.edge_buffer_progress = self.routing.edge_buffer_progress.saturating_add(1);
            self.edge_buffer_last_hit = Some(now);
            let required_hits =
                ((self.routing.edge_buffer_threshold.max(1) - 1) / DEFAULT_EDGE_BUFFER_THRESHOLD + 2).max(2);
            if self.routing.edge_buffer_progress < required_hits {
                return Vec::new();
            }
            self.routing.clear_edge_buffer();
            self.edge_buffer_last_hit = None;
        }
        let world_xy =
            map_entry_to_screen(self.workspace(), &other.device_id, &other.screen_id, other.side, norm_pos_milli)
                .map_or((0, 0), |l| l.world_xy);
        let mut out = Vec::new();
        let target = PointerTarget {
            device_id: other.device_id,
            screen_id: other.screen_id.clone(),
            entry_edge: other.side,
            norm_pos_milli,
        };
        self.switch_pointer_to(target, world_xy, now, &mut out);
        if self.routing.focus_mode == FocusMode::Follow {
            self.request_focus_switch(other.device_id, other.screen_id, now, &mut out);
        }
        self.sync_grab_mask(&mut out);
        out
    }

    pub(super) fn emit_handoff_to_controller(
        &mut self,
        controller: DeviceId,
        target: PointerTarget,
        out: &mut Vec<CoreAction>,
    ) {
        for ev in self.inbound_keys.release_channel(controller, ControlChannel::Pointer) {
            out.push(CoreAction::Inject(ev));
        }
        self.incoming_pointer_lease = None;
        self.incoming_pointer_cursor = None;
        out.push(CoreAction::Send {
            to: controller,
            message: PeerMessage::Handoff {
                target_device: target.device_id,
                target_screen: target.screen_id,
                entry_edge: target.entry_edge,
                norm_pos_milli: target.norm_pos_milli,
            },
        });
    }

    pub(super) fn request_focus_switch(
        &mut self,
        target_device: DeviceId,
        target_screen: ScreenId,
        now: Instant,
        out: &mut Vec<CoreAction>,
    ) {
        if self.routing.focused_device == target_device && self.routing.focused_screen == target_screen {
            self.pending_focus_switch = None;
            return;
        }
        if self.held.has_held_keys() {
            self.pending_focus_switch = Some((target_device, target_screen));
            return;
        }
        self.apply_focus_switch(target_device, target_screen, now, out);
    }

    pub(super) fn try_complete_pending_focus(&mut self, now: Instant, out: &mut Vec<CoreAction>) {
        if self.held.has_held_keys() {
            return;
        }
        let Some((target_device, target_screen)) = self.pending_focus_switch.take() else {
            return;
        };
        if target_device != self.local_device && !self.is_peer_connected(&target_device) {
            return;
        }
        self.apply_focus_switch(target_device, target_screen, now, out);
    }

    pub(super) fn apply_focus_switch(
        &mut self,
        target_device: DeviceId,
        target_screen: ScreenId,
        now: Instant,
        out: &mut Vec<CoreAction>,
    ) {
        if self.routing.focused_device != target_device {
            self.release_outbound_keyboard(true, now, out);
            self.routing.focused_device = target_device;
            self.routing.focused_screen = target_screen.clone();
            if target_device != self.local_device {
                let serial = self.alloc_serial();
                self.outbound_keyboard_serial = serial;
                out.push(CoreAction::Send {
                    to: target_device,
                    message: PeerMessage::FocusAcquire { serial, target_screen },
                });
            } else {
                out.extend(self.request_clipboard_fetch());
            }
        } else {
            self.routing.focused_screen = target_screen;
        }
    }

    pub(super) fn switch_pointer_to(
        &mut self,
        target: PointerTarget,
        world_xy: (i32, i32),
        now: Instant,
        out: &mut Vec<CoreAction>,
    ) {
        if self.routing.pointer_device != target.device_id {
            self.release_outbound_pointer(true, now, out);
            self.routing.pointer_device = target.device_id;
            self.routing.pointer_screen = target.screen_id.clone();
            self.routing.pointer_xy = world_xy;
            if target.device_id != self.local_device {
                let serial = self.alloc_serial();
                self.outbound_pointer_serial = serial;
                out.push(CoreAction::Send {
                    to: target.device_id,
                    message: PeerMessage::PointerEnter {
                        serial,
                        target_screen: target.screen_id,
                        entry_edge: target.entry_edge,
                        norm_pos_milli: target.norm_pos_milli,
                    },
                });
            }
        } else {
            self.routing.pointer_screen = target.screen_id;
            self.routing.pointer_xy = world_xy;
        }
    }

    pub(super) fn release_outbound_pointer(&mut self, notify_peer: bool, now: Instant, out: &mut Vec<CoreAction>) {
        let old_peer = self.routing.pointer_device;
        if old_peer == self.local_device {
            return;
        }
        let releases = self.outbound_keys.release_channel(old_peer, ControlChannel::Pointer);
        if notify_peer && self.is_peer_connected(&old_peer) {
            for ev in releases {
                out.push(self.make_input_message(old_peer, ev, now));
            }
            out.push(CoreAction::Send {
                to: old_peer,
                message: PeerMessage::PointerLeave { serial: self.outbound_pointer_serial },
            });
        }
    }

    pub(super) fn release_outbound_keyboard(&mut self, notify_peer: bool, now: Instant, out: &mut Vec<CoreAction>) {
        let old_peer = self.routing.focused_device;
        if old_peer == self.local_device {
            return;
        }
        let releases = self.outbound_keys.release_channel(old_peer, ControlChannel::Keyboard);
        if notify_peer && self.is_peer_connected(&old_peer) {
            for ev in releases {
                out.push(self.make_input_message(old_peer, ev, now));
            }
            out.push(CoreAction::Send {
                to: old_peer,
                message: PeerMessage::FocusRelease { serial: self.outbound_keyboard_serial },
            });
        }
    }

    pub(super) fn revoke_incoming_lease(
        &mut self,
        channel: ControlChannel,
        reason: RevokeReason,
        out: &mut Vec<CoreAction>,
    ) {
        let lease = match channel {
            ControlChannel::Pointer => {
                self.incoming_pointer_cursor = None;
                self.incoming_pointer_lease.take()
            }
            ControlChannel::Keyboard => {
                self.incoming_focused_screen = None;
                self.incoming_keyboard_lease.take()
            }
        };
        let Some((peer, serial)) = lease else {
            return;
        };
        for ev in self.inbound_keys.release_channel(peer, channel) {
            out.push(CoreAction::Inject(ev));
        }
        if self.is_peer_connected(&peer) {
            out.push(CoreAction::Send { to: peer, message: PeerMessage::ControlRevoked { channel, serial, reason } });
        }
    }

    pub(super) fn reclaim_all_incoming_leases(&mut self, out: &mut Vec<CoreAction>) {
        self.revoke_incoming_lease(ControlChannel::Pointer, RevokeReason::LocalActivity, out);
        self.revoke_incoming_lease(ControlChannel::Keyboard, RevokeReason::LocalActivity, out);
    }

    pub(super) fn return_pointer_to_local(&mut self, _out: &mut Vec<CoreAction>) {
        self.routing.pointer_device = self.local_device;
        if let Some((screen, xy)) = primary_screen_center(self.workspace(), &self.local_device) {
            self.routing.pointer_screen = screen;
            self.routing.pointer_xy = xy;
        }
    }

    pub(super) fn return_focus_to_local(&mut self, out: &mut Vec<CoreAction>) {
        let was_remote = self.routing.focused_device != self.local_device;
        self.routing.focused_device = self.local_device;
        if let Some((screen, _)) = primary_screen_center(self.workspace(), &self.local_device) {
            self.routing.focused_screen = screen;
        }
        if was_remote {
            out.extend(self.request_clipboard_fetch());
        }
    }

    pub(super) fn disconnect_peer_internal(
        &mut self,
        peer: DeviceId,
        reason: PeerDisconnectReason,
        now: Instant,
    ) -> Vec<CoreAction> {
        let mut out = Vec::new();
        self.cleanup_peer_state(peer, now, &mut out);
        out.push(CoreAction::DisconnectPeer { peer, reason });
        out
    }

    pub(super) fn cleanup_peer_state(&mut self, peer: DeviceId, _now: Instant, out: &mut Vec<CoreAction>) {
        self.peers.remove(&peer.0);
        let _ = self.layout_sync.workspace_mut().set_online(&peer, false);

        for (_ch, ev) in self.inbound_keys.release_source(peer) {
            out.push(CoreAction::Inject(ev));
        }
        if self.incoming_pointer_lease.is_some_and(|(p, _)| p == peer) {
            self.incoming_pointer_lease = None;
            self.incoming_pointer_cursor = None;
        }
        if self.incoming_keyboard_lease.is_some_and(|(p, _)| p == peer) {
            self.incoming_keyboard_lease = None;
            self.incoming_focused_screen = None;
        }

        self.outbound_keys.release_source(peer);
        if self.routing.pointer_device == peer {
            self.return_pointer_to_local(out);
        }
        if self.routing.focused_device == peer {
            self.return_focus_to_local(out);
        }
        if self.pending_focus_switch.as_ref().is_some_and(|(d, _)| *d == peer) {
            self.pending_focus_switch = None;
        }
        self.sync_grab_mask(out);
    }

    pub(super) fn ensure_valid_pointer_focus(&mut self, out: &mut Vec<CoreAction>) {
        let ptr_rect = self
            .workspace()
            .group(&self.routing.pointer_device)
            .filter(|g| g.online && g.screen(&self.routing.pointer_screen).is_some())
            .and_then(|_| {
                screen_world_rect(self.workspace(), &self.routing.pointer_device, &self.routing.pointer_screen)
            });
        match ptr_rect {
            Some((_, rect)) => {
                if !rect.contains(self.routing.pointer_xy.0, self.routing.pointer_xy.1) {
                    self.routing.pointer_xy = (rect.x + rect.w / 2, rect.y + rect.h / 2);
                }
            }
            None => self.return_pointer_to_local(out),
        }
        let foc_ok = self
            .workspace()
            .group(&self.routing.focused_device)
            .is_some_and(|g| g.online && g.screen(&self.routing.focused_screen).is_some());
        if !foc_ok {
            self.return_focus_to_local(out);
        }
        self.sync_grab_mask(out);
    }

    pub(super) fn sync_grab_mask(&mut self, out: &mut Vec<CoreAction>) {
        let desired = self.grab_mask();
        if desired != self.last_grab {
            self.last_grab = desired;
            out.push(CoreAction::SetGrab(desired));
        }
    }

    pub(super) fn broadcast_message(&self, message: PeerMessage, exclude: Option<DeviceId>) -> Vec<CoreAction> {
        self.peers
            .values()
            .filter(|p| exclude != Some(p.device_id))
            .map(|p| CoreAction::Send { to: p.device_id, message: message.clone() })
            .collect()
    }

    pub(super) fn alloc_serial(&mut self) -> u32 {
        self.next_serial = self.next_serial.wrapping_add(1);
        if self.next_serial == 0 {
            self.next_serial = 1;
        }
        self.next_serial
    }

    pub(super) fn make_input_message(&mut self, to: DeviceId, event: InputEvent, now: Instant) -> CoreAction {
        self.next_seq = self.next_seq.wrapping_add(1);
        let ts_us = now.saturating_duration_since(self.epoch).as_micros() as u64;
        CoreAction::Send { to, message: PeerMessage::Input { seq: self.next_seq, ts_us, event } }
    }
}
