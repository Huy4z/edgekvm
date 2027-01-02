//! 信任设备群无 IO 核心状态机（`PeerGroupEngine`）：构造、开关、查询与快捷键直切。

mod control;
mod input;
mod message;
mod sync;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use kvm_event::DeviceId;
use kvm_layout::{DisplayGroup, EdgeSide, LayoutConfig, ScreenId, Workspace};

use crate::actions::{CoreAction, GrabMask};
use crate::clipboard::ClipboardState;
use crate::key_guard::{KeyGuard, LocalHeldState};
use crate::layout_sync::LayoutSync;
use crate::membership::MembershipState;
use crate::message::{ControlChannel, GroupMember, RevokeReason};
use crate::peer_group::TrustedPeerGroup;
use crate::routing::{FocusMode, RoutingState, primary_screen_center};
use crate::switches::LocalSwitches;

/// 一条已连接远端设备的轻量握手状态（心跳与断连检测统一由 `kvm-transport::PeerPool` 承担）。
#[derive(Debug, Clone)]
struct PeerConnectionState {
    device_id: DeviceId,
    handshake_ready: bool,
    capabilities: u64,
}

impl PeerConnectionState {
    const fn new(device_id: DeviceId) -> Self {
        Self { device_id, handshake_ready: false, capabilities: 0 }
    }
}

/// 被控端追踪的入站鼠标虚拟位置（用于无中继的一跳移交检测）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct IncomingPointerCursor {
    screen_id: ScreenId,
    world_xy: (i32, i32),
}

/// 跨共享边切入目标设备时的入口描述。
#[derive(Debug, Clone)]
struct PointerTarget {
    device_id: DeviceId,
    screen_id: ScreenId,
    entry_edge: EdgeSide,
    norm_pos_milli: u16,
}

/// 单台设备的信任设备群对等状态机（纯逻辑，零 IO）。
#[derive(Debug, Clone)]
pub struct PeerGroupEngine {
    local_device: DeviceId,
    display_name: String,
    epoch: Instant,
    switches: LocalSwitches,
    routing: RoutingState,
    layout_sync: LayoutSync,
    membership: MembershipState,
    clipboard: ClipboardState,
    peers: BTreeMap<[u8; 32], PeerConnectionState>,
    held: LocalHeldState,
    outbound_keys: KeyGuard,
    inbound_keys: KeyGuard,
    last_grab: GrabMask,
    outbound_pointer_serial: u32,
    outbound_keyboard_serial: u32,
    incoming_pointer_lease: Option<(DeviceId, u32)>,
    incoming_keyboard_lease: Option<(DeviceId, u32)>,
    incoming_pointer_cursor: Option<IncomingPointerCursor>,
    incoming_focused_screen: Option<ScreenId>,
    pending_focus_switch: Option<(DeviceId, ScreenId)>,
    suppressed_shortcut_keys: BTreeSet<u16>,
    edge_buffer_last_hit: Option<Instant>,
    next_serial: u32,
    next_seq: u32,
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

    /// 启动阶段恢复持久化的全局排布快照，并在恢复后重新对齐本机鼠标与焦点不变量。
    pub fn restore_workspace(&mut self, restore: impl FnOnce(&mut Workspace, DeviceId)) {
        restore(self.layout_sync.workspace_mut(), self.local_device);
        let mut ignored = Vec::new();
        self.ensure_valid_pointer_focus(&mut ignored);
    }

    pub fn membership(&self) -> &MembershipState {
        &self.membership
    }

    /// 启动阶段从持久化信任名单预加载成员记录（不递增成员版本号）。
    pub fn seed_member(&mut self, member: GroupMember) {
        self.membership.seed_member(member);
    }

    pub fn clipboard(&self) -> &ClipboardState {
        &self.clipboard
    }

    /// 慢通道拉取失败或被拒绝时清空在途拉取标记，允许后续再次按需拉取。
    pub fn clear_pending_clipboard_fetch(&mut self) {
        self.clipboard.clear_pending_fetch();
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

    fn switch_focus_to_device_inner(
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
            let target = PointerTarget {
                device_id: target_device,
                screen_id: target_screen,
                entry_edge: EdgeSide::Left,
                norm_pos_milli: 500,
            };
            self.switch_pointer_to(target, center_xy, now, &mut out);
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
}
