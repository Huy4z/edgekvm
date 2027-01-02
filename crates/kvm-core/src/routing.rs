//! 鼠标所在屏与焦点屏幕的正交路由状态、共享边穿越检测与入口落点换算。

use kvm_event::InputEvent;
use kvm_layout::{
    Axis, CrossingPoint, DisplayGroup, EdgeCrossing, Rect, SharedEdge, Workspace, norm_pos_to_t, screen_local_to_world,
};
use kvm_proto::{DeviceId, EdgeSide, ScreenId};

use serde::{Deserialize, Serialize};

/// 默认边缘缓冲推入距离阈值（逻辑像素，对齐已验证原型 `EDGE_BUFFER_THRESHOLD = 14`）。
pub const DEFAULT_EDGE_BUFFER_THRESHOLD: i32 = 14;

/// 焦点屏幕的切换方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FocusMode {
    /// 默认：鼠标跨共享边只切换鼠标所在屏，点击后才切换焦点屏幕。
    Click,
    /// 焦点屏幕跟随鼠标所在屏一起切换。
    Follow,
}

/// 跨屏路由状态：鼠标所在屏与焦点屏幕各自独立。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingState {
    /// 当前鼠标所在设备。
    pub pointer_device: DeviceId,
    /// 鼠标所在屏。
    pub pointer_screen: ScreenId,
    /// 鼠标在世界逻辑坐标系中的位置。
    pub pointer_xy: (i32, i32),
    /// 当前焦点屏幕所属设备。
    pub focused_device: DeviceId,
    /// 焦点屏幕。
    pub focused_screen: ScreenId,
    pub focus_mode: FocusMode,
    /// 焦点锁定：开启后鼠标滑到共享边也不切换设备。
    pub focus_locked: bool,
    /// 边缘缓冲：开启后需向共享边额外推入一定距离才跨屏。
    pub edge_buffer: bool,
    /// 边缘缓冲触发阈值（逻辑像素）。
    pub edge_buffer_threshold: i32,
    /// 当前正在累积缓冲推入的共享边标识。
    pub edge_buffer_edge_id: Option<String>,
    /// 当前共享边上已累积的推入距离。
    pub edge_buffer_progress: i32,
    /// 快捷键直切时是否同时把鼠标移到目标屏幕中心。
    pub shortcut_move_cursor: bool,
}

impl RoutingState {
    pub fn new(initial_screen: ScreenId) -> Self {
        Self::for_device(DeviceId::default(), initial_screen, (0, 0))
    }

    pub fn for_device(device_id: DeviceId, initial_screen: ScreenId, xy: (i32, i32)) -> Self {
        Self {
            pointer_device: device_id,
            pointer_screen: initial_screen.clone(),
            pointer_xy: xy,
            focused_device: device_id,
            focused_screen: initial_screen,
            focus_mode: FocusMode::Click,
            focus_locked: false,
            edge_buffer: false,
            edge_buffer_threshold: DEFAULT_EDGE_BUFFER_THRESHOLD,
            edge_buffer_edge_id: None,
            edge_buffer_progress: 0,
            shortcut_move_cursor: false,
        }
    }

    /// 清空边缘缓冲累积进度。
    pub fn clear_edge_buffer(&mut self) {
        self.edge_buffer_edge_id = None;
        self.edge_buffer_progress = 0;
    }

    /// 把本地相对鼠标位移累积到鼠标所在屏的逻辑坐标上。
    pub fn apply_pointer_motion(&mut self, dx: i16, dy: i16) {
        self.pointer_xy =
            (self.pointer_xy.0.saturating_add(i32::from(dx)), self.pointer_xy.1.saturating_add(i32::from(dy)));
    }

    /// 应用一条本地输入事件中的鼠标位移（其余事件不改变坐标）。
    pub fn observe_local_event(&mut self, event: &InputEvent) {
        if let InputEvent::MouseMotion { dx, dy } = event {
            self.apply_pointer_motion(*dx, *dy);
        }
    }
}

/// 一步相对鼠标移动在全局排布上的几何判定结果。
#[derive(Debug, Clone, PartialEq)]
pub enum MotionStep {
    /// 留在当前设备内（可能已跨过本机内部多屏接缝）。
    Stay { screen_id: ScreenId, world_xy: (i32, i32) },
    /// 被焦点锁定拦截在共享边内侧。
    BlockedFocusLocked { world_xy: (i32, i32) },
    /// 被边缘缓冲拦住，尚未达到推入阈值。
    BlockedEdgeBuffer { edge_id: String, progress: i32, threshold: i32, world_xy: (i32, i32) },
    /// 被按住的鼠标按钮拦截在当前屏幕内（指针跨屏仅等待鼠标按钮松开）。
    BlockedHeldButton { world_xy: (i32, i32) },
    /// 成功跨过共享边，落到目标设备与目标屏幕。
    Crossed(EdgeCrossing),
}

struct CrossCandidate {
    edge: SharedEdge,
    cross_x: i32,
    cross_y: i32,
    past: i32,
    clamped_xy: (i32, i32),
}

/// 解析一台设备在世界坐标下的指定屏幕矩形（若缺失则回退到主屏）。
pub fn screen_world_rect(
    workspace: &Workspace,
    device_id: &DeviceId,
    screen_id: &ScreenId,
) -> Option<(ScreenId, Rect)> {
    let group = workspace.group(device_id)?;
    let (ox, oy) = workspace.placement_xy(device_id)?;
    let screen = group.screen(screen_id).or_else(|| group.primary_screen())?;
    Some((screen.id.clone(), screen.world_rect(ox, oy)))
}

/// 返回设备主屏中心点在世界坐标下的位置。
pub fn primary_screen_center(workspace: &Workspace, device_id: &DeviceId) -> Option<(ScreenId, (i32, i32))> {
    let group = workspace.group(device_id)?;
    let (ox, oy) = workspace.placement_xy(device_id)?;
    let screen = group.primary_screen()?;
    let rect = screen.world_rect(ox, oy);
    Some((screen.id.clone(), (rect.x + rect.w / 2, rect.y + rect.h / 2)))
}

/// 跨边入口在目标屏幕内的局部落点与世界坐标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryLanding {
    pub screen_id: ScreenId,
    pub local_xy: (i32, i32),
    pub world_xy: (i32, i32),
}

/// 根据协议入口边和 `0..=1000` 归一化位置，计算本机目标屏幕内的落点（含防回弹向屏内偏移）。
pub fn map_entry_to_screen(
    workspace: &Workspace,
    device_id: &DeviceId,
    target_screen: &ScreenId,
    entry_edge: EdgeSide,
    norm_pos_milli: u16,
) -> Option<EntryLanding> {
    let group = workspace.group(device_id)?;
    let (ox, oy) = workspace.placement_xy(device_id)?;
    let screen = group.screen(target_screen).or_else(|| group.primary_screen())?;
    let inward = workspace.config().effective_inward_offset();
    let t = norm_pos_to_t(norm_pos_milli);

    let (local_x, local_y) = match entry_edge {
        EdgeSide::Left => (inset_from_start(screen.w, inward), clamp_inset(t * screen.h as f32, screen.h, inward)),
        EdgeSide::Right => (inset_from_end(screen.w, inward), clamp_inset(t * screen.h as f32, screen.h, inward)),
        EdgeSide::Top => (clamp_inset(t * screen.w as f32, screen.w, inward), inset_from_start(screen.h, inward)),
        EdgeSide::Bottom => (clamp_inset(t * screen.w as f32, screen.w, inward), inset_from_end(screen.h, inward)),
    };
    let world_xy = screen_local_to_world(group, ox, oy, &screen.id, local_x, local_y)?;
    Some(EntryLanding { screen_id: screen.id.clone(), local_xy: (local_x, local_y), world_xy })
}

fn inset_from_start(length: i32, inward: i32) -> i32 {
    if length <= inward * 2 { length / 2 } else { inward }
}

fn inset_from_end(length: i32, inward: i32) -> i32 {
    if length <= inward * 2 { length / 2 } else { length - inward }
}

fn clamp_inset(value: f32, length: i32, inward: i32) -> i32 {
    if length <= inward * 2 {
        return length / 2;
    }
    (value.round() as i32).clamp(inward, length - inward)
}

/// 在全局排布上推进一步相对鼠标移动，检测是否跨过共享边或切换本机内部屏幕。
#[allow(clippy::too_many_arguments)]
pub fn step_pointer_on_workspace(
    workspace: &Workspace,
    device_id: &DeviceId,
    screen_id: &ScreenId,
    from: (i32, i32),
    dx: i16,
    dy: i16,
    focus_locked: bool,
    held_button: bool,
    edge_buffer: bool,
    edge_buffer_threshold: i32,
    edge_buffer_edge_id: &mut Option<String>,
    edge_buffer_progress: &mut i32,
) -> MotionStep {
    let to = (from.0.saturating_add(i32::from(dx)), from.1.saturating_add(i32::from(dy)));
    let Some((cur_screen, src_rect)) = screen_world_rect(workspace, device_id, screen_id) else {
        *edge_buffer_edge_id = None;
        *edge_buffer_progress = 0;
        return MotionStep::Stay { screen_id: screen_id.clone(), world_xy: to };
    };

    let edges = workspace.shared_edges();
    if let Some(cand) = find_cross_candidate(&edges, device_id, &cur_screen, &src_rect, from, to) {
        if held_button {
            *edge_buffer_edge_id = None;
            *edge_buffer_progress = 0;
            return MotionStep::BlockedHeldButton { world_xy: cand.clamped_xy };
        }
        if focus_locked {
            *edge_buffer_edge_id = None;
            *edge_buffer_progress = 0;
            return MotionStep::BlockedFocusLocked { world_xy: cand.clamped_xy };
        }
        if edge_buffer {
            let threshold = edge_buffer_threshold.max(1);
            if edge_buffer_edge_id.as_deref() != Some(cand.edge.id.as_str()) {
                *edge_buffer_edge_id = Some(cand.edge.id.clone());
                *edge_buffer_progress = 0;
            }
            *edge_buffer_progress = edge_buffer_progress.saturating_add(cand.past.max(0));
            if *edge_buffer_progress < threshold {
                return MotionStep::BlockedEdgeBuffer {
                    edge_id: cand.edge.id,
                    progress: *edge_buffer_progress,
                    threshold,
                    world_xy: cand.clamped_xy,
                };
            }
        }
        if let Ok(crossing) =
            workspace.map_crossing(&cand.edge, device_id, CrossingPoint::World { x: cand.cross_x, y: cand.cross_y })
        {
            *edge_buffer_edge_id = None;
            *edge_buffer_progress = 0;
            return MotionStep::Crossed(crossing);
        }
    }

    // 未推向共享边时清空边缘缓冲，支持单台设备内部多屏自然滑过内接缝。
    *edge_buffer_edge_id = None;
    *edge_buffer_progress = 0;

    if let Some((group, (ox, oy))) = workspace.group(device_id).zip(workspace.placement_xy(device_id))
        && let Some(landed) = find_internal_screen_at(group, ox, oy, to.0, to.1)
    {
        return MotionStep::Stay { screen_id: landed, world_xy: to };
    }

    let clamped = (to.0.clamp(src_rect.x, src_rect.right()), to.1.clamp(src_rect.y, src_rect.bottom()));
    MotionStep::Stay { screen_id: cur_screen, world_xy: clamped }
}

fn find_internal_screen_at(group: &DisplayGroup, ox: i32, oy: i32, wx: i32, wy: i32) -> Option<ScreenId> {
    if !group.online {
        return None;
    }
    group.screens.iter().find(|s| s.world_rect(ox, oy).contains(wx, wy)).map(|s| s.id.clone())
}

fn find_cross_candidate(
    edges: &[SharedEdge],
    device_id: &DeviceId,
    screen_id: &ScreenId,
    src_rect: &Rect,
    from: (i32, i32),
    to: (i32, i32),
) -> Option<CrossCandidate> {
    let mut best: Option<CrossCandidate> = None;
    for edge in edges {
        let Some(ep) = edge.endpoint_for(device_id) else {
            continue;
        };
        if &ep.screen_id != screen_id {
            continue;
        }
        let cand = match edge.axis {
            Axis::Vertical => check_vertical(edge, ep.side, src_rect, from, to),
            Axis::Horizontal => check_horizontal(edge, ep.side, src_rect, from, to),
        };
        if let Some(c) = cand {
            let replace = match &best {
                None => true,
                Some(prev) => c.edge.length > prev.edge.length,
            };
            if replace {
                best = Some(c);
            }
        }
    }
    best
}

fn check_vertical(
    edge: &SharedEdge,
    src_side: EdgeSide,
    src_rect: &Rect,
    from: (i32, i32),
    to: (i32, i32),
) -> Option<CrossCandidate> {
    let past = match src_side {
        EdgeSide::Right if from.0 <= edge.pos && to.0 > edge.pos => to.0 - edge.pos,
        EdgeSide::Left if from.0 >= edge.pos && to.0 < edge.pos => edge.pos - to.0,
        _ => return None,
    };
    let dx = to.0 - from.0;
    let yc = if dx == 0 {
        from.1
    } else {
        let frac = (edge.pos - from.0) as f32 / dx as f32;
        (from.1 as f32 + (to.1 - from.1) as f32 * frac).round() as i32
    };
    if yc < edge.y1 || yc > edge.y2 {
        return None;
    }
    let cross_y = yc.clamp(edge.y1, edge.y2);
    let clamped_y = cross_y.clamp(src_rect.y, src_rect.bottom());
    let clamped_x = edge.pos.clamp(src_rect.x, src_rect.right());
    Some(CrossCandidate { edge: edge.clone(), cross_x: edge.pos, cross_y, past, clamped_xy: (clamped_x, clamped_y) })
}

fn check_horizontal(
    edge: &SharedEdge,
    src_side: EdgeSide,
    src_rect: &Rect,
    from: (i32, i32),
    to: (i32, i32),
) -> Option<CrossCandidate> {
    let past = match src_side {
        EdgeSide::Bottom if from.1 <= edge.pos && to.1 > edge.pos => to.1 - edge.pos,
        EdgeSide::Top if from.1 >= edge.pos && to.1 < edge.pos => edge.pos - to.1,
        _ => return None,
    };
    let dy = to.1 - from.1;
    let xc = if dy == 0 {
        from.0
    } else {
        let frac = (edge.pos - from.1) as f32 / dy as f32;
        (from.0 as f32 + (to.0 - from.0) as f32 * frac).round() as i32
    };
    if xc < edge.x1 || xc > edge.x2 {
        return None;
    }
    let cross_x = xc.clamp(edge.x1, edge.x2);
    let clamped_x = cross_x.clamp(src_rect.x, src_rect.right());
    let clamped_y = edge.pos.clamp(src_rect.y, src_rect.bottom());
    Some(CrossCandidate { edge: edge.clone(), cross_x, cross_y: edge.pos, past, clamped_xy: (clamped_x, clamped_y) })
}
