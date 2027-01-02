//! `PeerGroupEngine` 的本机物理输入路由、快捷键直切与不可关闭逃生热键处理。

use std::time::Instant;

use kvm_event::InputEvent;
use kvm_event::keycode::{KEY_1, KEY_LEFTALT};

use super::{PeerGroupEngine, PointerTarget};
use crate::actions::{CoreAction, GrabMask};
use crate::message::{ControlChannel, RevokeReason};
use crate::routing::{EdgeBufferStep, FocusMode, MotionStep, PointerStepInput, step_pointer_on_workspace};

impl PeerGroupEngine {
    /// 不可关闭的逃生热键处理：立刻把指针与焦点归还本机、释放全部抓取并清空全部已按下键位。
    pub fn emergency_escape(&mut self, now: Instant) -> Vec<CoreAction> {
        let mut out = Vec::new();
        self.routing.clear_edge_buffer();
        self.edge_buffer_last_hit = None;
        self.pending_focus_switch = None;
        self.suppressed_shortcut_keys.clear();
        self.held.clear();

        self.release_outbound_pointer(true, now, &mut out);
        self.release_outbound_keyboard(true, now, &mut out);

        for (peer, _ch, ev) in self.outbound_keys.release_all() {
            if self.is_peer_connected(&peer) {
                out.push(self.make_input_message(peer, ev, now));
            }
        }

        self.revoke_incoming_lease(ControlChannel::Pointer, RevokeReason::EscapeHotkey, &mut out);
        self.revoke_incoming_lease(ControlChannel::Keyboard, RevokeReason::EscapeHotkey, &mut out);
        for (_peer, _ch, ev) in self.inbound_keys.release_all() {
            out.push(CoreAction::Inject(ev));
        }

        self.return_pointer_to_local(&mut out);
        self.return_focus_to_local(&mut out);

        self.last_grab = GrabMask::NONE;
        out.push(CoreAction::SetGrab(GrabMask::NONE));
        out
    }

    /// 平台层上报本机物理键鼠活动：立刻收回所有入站控制租约并释放对应注入键位。
    pub fn on_local_activity(&mut self) -> Vec<CoreAction> {
        let mut out = Vec::new();
        self.reclaim_all_incoming_leases(&mut out);
        self.sync_grab_mask(&mut out);
        out
    }

    /// 处理本机捕获到的一条物理输入事件。
    pub fn on_local_input(&mut self, event: InputEvent, now: Instant) -> Vec<CoreAction> {
        if self.held.observe(&event) {
            return self.emergency_escape(now);
        }

        let mut out = Vec::new();
        if is_active_physical_input(&event) {
            self.reclaim_all_incoming_leases(&mut out);
        }

        if let InputEvent::Key { code, pressed } = event {
            if !pressed && self.suppressed_shortcut_keys.remove(&code) {
                self.try_complete_pending_focus(now, &mut out);
                self.sync_grab_mask(&mut out);
                return out;
            }
            if pressed
                && let Some(idx) = shortcut_digit_index(code)
                && self.held.held_keys().len() == 2
                && self.held.held_keys().contains(&KEY_LEFTALT)
            {
                self.suppressed_shortcut_keys.insert(code);
                let order = self.shortcut_device_order();
                if let Some(&target) = order.get(idx) {
                    out.extend(self.switch_focus_to_device_inner(target, true, now));
                }
                self.sync_grab_mask(&mut out);
                return out;
            }
        }

        if !self.switches.can_share_outbound() {
            self.try_complete_pending_focus(now, &mut out);
            return out;
        }

        match event {
            InputEvent::MouseMotion { dx, dy } => self.handle_local_mouse_motion(dx, dy, now, &mut out),
            InputEvent::MouseScroll { .. } => {
                if self.routing.pointer_device != self.local_device {
                    out.push(self.make_input_message(self.routing.pointer_device, event, now));
                }
            }
            InputEvent::MouseButton { pressed, .. } => {
                if pressed
                    && self.routing.focus_mode == FocusMode::Click
                    && (self.routing.focused_device != self.routing.pointer_device
                        || self.routing.focused_screen != self.routing.pointer_screen)
                {
                    let dev = self.routing.pointer_device;
                    let screen = self.routing.pointer_screen.clone();
                    self.request_focus_switch(dev, screen, now, &mut out);
                }
                if self.routing.pointer_device != self.local_device
                    && self.outbound_keys.track(self.routing.pointer_device, ControlChannel::Pointer, &event)
                {
                    out.push(self.make_input_message(self.routing.pointer_device, event, now));
                }
            }
            InputEvent::Key { pressed, .. } => {
                if self.routing.focused_device != self.local_device {
                    let allow_send = self.pending_focus_switch.is_none() || !pressed;
                    if allow_send
                        && self.outbound_keys.track(self.routing.focused_device, ControlChannel::Keyboard, &event)
                    {
                        out.push(self.make_input_message(self.routing.focused_device, event, now));
                    }
                }
                if !pressed {
                    self.try_complete_pending_focus(now, &mut out);
                }
            }
        }

        self.sync_grab_mask(&mut out);
        out
    }

    fn handle_local_mouse_motion(&mut self, dx: i16, dy: i16, now: Instant, out: &mut Vec<CoreAction>) {
        if self.routing.pointer_device != self.local_device {
            out.push(self.make_input_message(self.routing.pointer_device, InputEvent::MouseMotion { dx, dy }, now));
            return;
        }

        let input = PointerStepInput {
            device_id: &self.local_device,
            screen_id: &self.routing.pointer_screen,
            from: self.routing.pointer_xy,
            delta: (dx, dy),
            focus_locked: self.routing.focus_locked,
            held_button: self.held.has_held_buttons(),
        };
        let edge_buffer = self.routing.edge_buffer.then_some(EdgeBufferStep {
            threshold: self.routing.edge_buffer_threshold,
            edge_id: &mut self.routing.edge_buffer_edge_id,
            progress: &mut self.routing.edge_buffer_progress,
        });
        let step = step_pointer_on_workspace(self.layout_sync.workspace(), input, edge_buffer);

        match step {
            MotionStep::Stay { screen_id, world_xy } => {
                self.routing.pointer_screen = screen_id.clone();
                self.routing.pointer_xy = world_xy;
                if self.routing.focus_mode == FocusMode::Follow && self.routing.focused_device == self.local_device {
                    self.routing.focused_screen = screen_id;
                }
            }
            MotionStep::BlockedFocusLocked { world_xy }
            | MotionStep::BlockedEdgeBuffer { world_xy, .. }
            | MotionStep::BlockedHeldButton { world_xy } => {
                self.routing.pointer_xy = world_xy;
            }
            MotionStep::Crossed(crossing) => {
                let target_dev = crossing.to.device_id;
                if target_dev != self.local_device && self.is_peer_connected(&target_dev) {
                    let target = PointerTarget {
                        device_id: target_dev,
                        screen_id: crossing.to.screen_id.clone(),
                        entry_edge: crossing.to.side,
                        norm_pos_milli: crossing.norm_pos_milli,
                    };
                    self.switch_pointer_to(target, (crossing.target_world_x, crossing.target_world_y), now, out);
                    if self.routing.focus_mode == FocusMode::Follow {
                        self.request_focus_switch(target_dev, crossing.to.screen_id, now, out);
                    }
                } else {
                    self.routing.pointer_xy = (crossing.target_world_x, crossing.target_world_y);
                }
            }
        }
    }
}

const fn shortcut_digit_index(code: u16) -> Option<usize> {
    const KEY_9: u16 = KEY_1 + 8;
    if code >= KEY_1 && code <= KEY_9 { Some((code - KEY_1) as usize) } else { None }
}

const fn is_active_physical_input(ev: &InputEvent) -> bool {
    match *ev {
        InputEvent::MouseMotion { dx, dy } => dx != 0 || dy != 0,
        InputEvent::MouseScroll { value, .. } => value != 0,
        InputEvent::MouseButton { pressed, .. } | InputEvent::Key { pressed, .. } => pressed,
    }
}
