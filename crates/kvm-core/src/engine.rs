//! 信任设备群无 IO 核心状态机（`PeerGroupEngine`）：构造、开关、正交路由、快捷键与逃生热键。

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use kvm_event::keycode::{KEY_1, KEY_LEFTALT};
use kvm_event::{DeviceId, InputEvent};
use kvm_layout::{DisplayGroup, EdgeSide, LayoutConfig, ScreenId, Workspace};

use crate::actions::{CoreAction, GrabMask};
use crate::clipboard::ClipboardState;
use crate::key_guard::{KeyGuard, LocalHeldState};
use crate::layout_sync::LayoutSync;
use crate::membership::MembershipState;
use crate::message::{ControlChannel, RevokeReason};
use crate::peer_group::{IncomingPointerCursor, PeerConnectionState, TrustedPeerGroup};
use crate::routing::{FocusMode, MotionStep, RoutingState, primary_screen_center, step_pointer_on_workspace};
use crate::switches::LocalSwitches;

/// 单台设备的信任设备群对等状态机（纯逻辑，零 IO）。
#[derive(Debug, Clone)]
pub struct PeerGroupEngine {
    pub(crate) local_device: DeviceId,
    pub(crate) display_name: String,
    pub(crate) epoch: Instant,
    pub(crate) switches: LocalSwitches,
    pub(crate) routing: RoutingState,
    pub(crate) layout_sync: LayoutSync,
    pub(crate) membership: MembershipState,
    pub(crate) clipboard: ClipboardState,
    pub(crate) peers: BTreeMap<[u8; 32], PeerConnectionState>,
    pub(crate) held: LocalHeldState,
    pub(crate) outbound_keys: KeyGuard,
    pub(crate) inbound_keys: KeyGuard,
    pub(crate) last_grab: GrabMask,
    pub(crate) outbound_pointer_serial: u32,
    pub(crate) outbound_keyboard_serial: u32,
    pub(crate) incoming_pointer_lease: Option<(DeviceId, u32)>,
    pub(crate) incoming_keyboard_lease: Option<(DeviceId, u32)>,
    pub(crate) incoming_pointer_cursor: Option<IncomingPointerCursor>,
    pub(crate) incoming_focused_screen: Option<ScreenId>,
    pub(crate) pending_focus_switch: Option<(DeviceId, ScreenId)>,
    pub(crate) suppressed_shortcut_keys: BTreeSet<u16>,
    pub(crate) edge_buffer_last_hit: Option<Instant>,
    pub(crate) next_serial: u32,
    pub(crate) next_seq: u32,
}

impl PeerGroupEngine {
    pub fn new(
        local_device: DeviceId,
        display_name: impl Into<String>,
        local_group: DisplayGroup,
        now: Instant,
    ) -> Self {
        Self::with_layout_config(local_device, display_name, local_group, LayoutConfig::default(), now)
    }

    pub fn with_layout_config(
        local_device: DeviceId,
        display_name: impl Into<String>,
        local_group: DisplayGroup,
        config: LayoutConfig,
        now: Instant,
    ) -> Self {
        let name = display_name.into();
        let primary = local_group.primary_screen().map(|s| s.id.clone()).unwrap_or_else(|| local_group.primary.clone());
        let center = local_group.primary_screen().map(|s| (s.x + s.w / 2, s.y + s.h / 2)).unwrap_or((0, 0));
        let layout_sync = LayoutSync::with_config(local_device, local_group, config);
        let membership = MembershipState::new(local_device, name.clone());
        let clipboard = ClipboardState::new(local_device);
        let routing = RoutingState::for_device(local_device, primary, center);
        Self {
            local_device,
            display_name: name,
            epoch: now,
            switches: LocalSwitches::default(),
            routing,
            layout_sync,
            membership,
            clipboard,
            peers: BTreeMap::new(),
            held: LocalHeldState::new(),
            outbound_keys: KeyGuard::new(),
            inbound_keys: KeyGuard::new(),
            last_grab: GrabMask::NONE,
            outbound_pointer_serial: 0,
            outbound_keyboard_serial: 0,
            incoming_pointer_lease: None,
            incoming_keyboard_lease: None,
            incoming_pointer_cursor: None,
            incoming_focused_screen: None,
            pending_focus_switch: None,
            suppressed_shortcut_keys: BTreeSet::new(),
            edge_buffer_last_hit: None,
            next_serial: 0,
            next_seq: 0,
        }
    }

    pub const fn local_device(&self) -> DeviceId {
        self.local_device
    }

    pub fn routing(&self) -> &RoutingState {
        &self.routing
    }

    pub const fn switches(&self) -> LocalSwitches {
        self.switches
    }

    pub fn grab_mask(&self) -> GrabMask {
        GrabMask {
            pointer: self.routing.pointer_device != self.local_device,
            keyboard: self.routing.focused_device != self.local_device,
        }
    }

    pub fn workspace(&self) -> &Workspace {
        self.layout_sync.workspace()
    }

    pub fn workspace_mut(&mut self) -> &mut Workspace {
        self.layout_sync.workspace_mut()
    }

    pub fn membership(&self) -> &MembershipState {
        &self.membership
    }

    pub fn membership_mut(&mut self) -> &mut MembershipState {
        &mut self.membership
    }

    pub fn clipboard(&self) -> &ClipboardState {
        &self.clipboard
    }

    pub fn clipboard_mut(&mut self) -> &mut ClipboardState {
        &mut self.clipboard
    }

    pub fn outbound_key_guard(&self) -> &KeyGuard {
        &self.outbound_keys
    }

    pub fn inbound_key_guard(&self) -> &KeyGuard {
        &self.inbound_keys
    }

    pub const fn incoming_pointer_lease(&self) -> Option<(DeviceId, u32)> {
        self.incoming_pointer_lease
    }

    pub const fn incoming_keyboard_lease(&self) -> Option<(DeviceId, u32)> {
        self.incoming_keyboard_lease
    }

    pub fn connected_peers(&self) -> Vec<DeviceId> {
        self.peers.values().map(|p| p.device_id).collect()
    }

    pub fn is_peer_connected(&self, peer: &DeviceId) -> bool {
        self.peers.contains_key(&peer.0)
    }

    pub fn trusted_peer_group(&self) -> TrustedPeerGroup {
        TrustedPeerGroup { layout: self.workspace().layout_snapshot(), members: self.membership.members() }
    }

    pub fn set_local_pointer_xy(&mut self, x: i32, y: i32) {
        self.routing.pointer_xy = (x, y);
        self.routing.clear_edge_buffer();
        self.edge_buffer_last_hit = None;
    }

    pub fn set_focus_locked(&mut self, locked: bool) {
        self.routing.focus_locked = locked;
        self.routing.clear_edge_buffer();
        self.edge_buffer_last_hit = None;
    }

    pub fn set_edge_buffer(&mut self, enabled: bool) {
        self.routing.edge_buffer = enabled;
        self.routing.clear_edge_buffer();
        self.edge_buffer_last_hit = None;
    }

    pub fn set_edge_buffer_threshold(&mut self, threshold: i32) {
        self.routing.edge_buffer_threshold = threshold.max(1);
        self.routing.clear_edge_buffer();
        self.edge_buffer_last_hit = None;
    }

    pub fn set_shortcut_move_cursor(&mut self, enabled: bool) {
        self.routing.shortcut_move_cursor = enabled;
    }

    pub fn set_clipboard_max_bytes(&mut self, max_bytes: usize) {
        self.clipboard.set_max_bytes(max_bytes);
    }

    /// 切换焦点模式（`Click` / `Follow`）；切到 `Follow` 时立即把焦点对齐到当前鼠标所在屏。
    pub fn set_focus_mode(&mut self, mode: FocusMode, now: Instant) -> Vec<CoreAction> {
        self.routing.focus_mode = mode;
        self.routing.clear_edge_buffer();
        self.edge_buffer_last_hit = None;
        let mut out = Vec::new();
        if mode == FocusMode::Follow {
            let target_dev = self.routing.pointer_device;
            let target_screen = self.routing.pointer_screen.clone();
            self.request_focus_switch(target_dev, target_screen, now, &mut out);
        }
        self.sync_grab_mask(&mut out);
        out
    }

    /// 更新本机 5 项独立功能开关；关闭入站控制或开启暂停共享时会立刻释放受影响租约与键位。
    pub fn set_switches(&mut self, next: LocalSwitches, now: Instant) -> Vec<CoreAction> {
        self.switches = next;
        let mut out = Vec::new();
        if next.pause_local_sharing {
            self.release_outbound_pointer(true, now, &mut out);
            self.release_outbound_keyboard(true, now, &mut out);
            self.return_pointer_to_local(&mut out);
            self.return_focus_to_local(&mut out);
            self.pending_focus_switch = None;
            self.revoke_incoming_lease(ControlChannel::Pointer, RevokeReason::Disabled, &mut out);
            self.revoke_incoming_lease(ControlChannel::Keyboard, RevokeReason::Disabled, &mut out);
            self.sync_grab_mask(&mut out);
        } else if !next.allow_incoming_control {
            self.revoke_incoming_lease(ControlChannel::Pointer, RevokeReason::Disabled, &mut out);
            self.revoke_incoming_lease(ControlChannel::Keyboard, RevokeReason::Disabled, &mut out);
        }
        out
    }

    /// 返回 `LeftAlt + 1..9` 快捷键使用的稳定设备序号列表：本机固定为 `1`（下标 0），其余按 `DeviceId` 升序。
    pub fn shortcut_device_order(&self) -> Vec<DeviceId> {
        let mut order = vec![self.local_device];
        let mut others: Vec<DeviceId> =
            self.workspace().groups().map(|g| g.device_id).filter(|d| *d != self.local_device).collect();
        others.sort_by_key(|d| d.0);
        order.extend(others);
        order
    }

    /// 快捷键直切焦点屏幕到指定设备（支持悬空无共享边设备，遵守 `shortcut_move_cursor`）。
    pub fn switch_focus_to_device(&mut self, target_device: DeviceId, now: Instant) -> Vec<CoreAction> {
        self.switch_focus_to_device_inner(target_device, false, now)
    }

    pub(crate) fn switch_focus_to_device_inner(
        &mut self,
        target_device: DeviceId,
        force_immediate: bool,
        now: Instant,
    ) -> Vec<CoreAction> {
        if target_device != self.local_device
            && (!self.switches.can_share_outbound() || !self.is_peer_connected(&target_device))
        {
            return Vec::new();
        }
        let Some((target_screen, center_xy)) = primary_screen_center(self.workspace(), &target_device) else {
            return Vec::new();
        };

        let mut out = Vec::new();
        self.routing.clear_edge_buffer();
        self.edge_buffer_last_hit = None;
        if force_immediate {
            self.pending_focus_switch = None;
            self.apply_focus_switch(target_device, target_screen.clone(), now, &mut out);
        } else {
            self.request_focus_switch(target_device, target_screen.clone(), now, &mut out);
        }

        let move_cursor = self.routing.focus_mode == FocusMode::Follow || self.routing.shortcut_move_cursor;
        if move_cursor && !self.held.has_held_buttons() {
            self.switch_pointer_to(target_device, target_screen, EdgeSide::Left, 500, center_xy, now, &mut out);
        }
        self.sync_grab_mask(&mut out);
        out
    }

    /// 按快捷键设备序号直切焦点屏幕。
    pub fn switch_focus_to_index(&mut self, index: usize, order: &[DeviceId], now: Instant) -> Vec<CoreAction> {
        let Some(&target) = order.get(index) else {
            return Vec::new();
        };
        self.switch_focus_to_device(target, now)
    }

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

        let step = step_pointer_on_workspace(
            self.layout_sync.workspace(),
            &self.local_device,
            &self.routing.pointer_screen,
            self.routing.pointer_xy,
            dx,
            dy,
            self.routing.focus_locked,
            self.held.has_held_buttons(),
            self.routing.edge_buffer,
            self.routing.edge_buffer_threshold,
            &mut self.routing.edge_buffer_edge_id,
            &mut self.routing.edge_buffer_progress,
        );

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
                    self.switch_pointer_to(
                        target_dev,
                        crossing.to.screen_id.clone(),
                        crossing.to.side,
                        crossing.norm_pos_milli,
                        (crossing.target_world_x, crossing.target_world_y),
                        now,
                        out,
                    );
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
