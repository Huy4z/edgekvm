//! 跨越共享边时的归一化落点换算、向屏内防回弹偏移与坐标互转。

use kvm_event::DeviceId;
use thiserror::Error;

use crate::types::{EdgeSide, ScreenId};

use crate::config::LayoutConfig;
use crate::display_group::DisplayGroup;
use crate::edges::{Axis, EdgeEndpoint, PlacedGroup, SharedEdge};
use crate::workspace::Workspace;

/// 跨边输入的定位方式：沿重合段归一化比例，或世界坐标点。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CrossingPoint {
    /// 沿共享边重合段归一化位置 `t ∈ [0.0, 1.0]`。
    Normalized(f32),
    /// 世界逻辑坐标点，沿边的重合轴投影得到归一化比例。
    World { x: i32, y: i32 },
}

/// 跨过共享边后的目标屏幕落点（含防回弹向屏内偏移）。
#[derive(Debug, Clone, PartialEq)]
pub struct EdgeCrossing {
    pub edge_id: String,
    pub axis: Axis,
    pub from: EdgeEndpoint,
    pub to: EdgeEndpoint,
    /// 沿共享边重合段的归一化比例（夹在 0..=1）。
    pub t: f32,
    /// 协议使用的 0..=1000 归一化位置。
    pub norm_pos_milli: u16,
    /// 相对目标屏幕左上角的逻辑坐标。
    pub target_local_x: i32,
    pub target_local_y: i32,
    /// 相对目标设备本机屏组原点的逻辑坐标。
    pub target_device_x: i32,
    pub target_device_y: i32,
    /// 世界逻辑坐标。
    pub target_world_x: i32,
    pub target_world_y: i32,
}

/// 跨边换算失败的原因。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CrossingError {
    #[error("source device is not an endpoint of the edge")]
    SourceNotEndpoint,
    #[error("target device or screen is unavailable")]
    TargetUnavailable,
    #[error("crossing point is invalid")]
    InvalidPosition,
}

/// 把 `0..=1000` 的协议归一化位置换算为 `0.0..=1.0`。
pub fn norm_pos_to_t(norm_pos_milli: u16) -> f32 {
    norm_pos_milli.min(1000) as f32 / 1000.0
}

/// 把 `0.0..=1.0` 归一化比例换算为 `0..=1000` 的协议位置。
pub fn t_to_norm_pos(t: f32) -> u16 {
    if t.is_nan() {
        return 0;
    }
    (t.clamp(0.0, 1.0) * 1000.0).round() as u16
}

/// 设备本机屏组局部坐标 → 世界逻辑坐标。
pub const fn device_local_to_world(origin_x: i32, origin_y: i32, local_x: i32, local_y: i32) -> (i32, i32) {
    (origin_x + local_x, origin_y + local_y)
}

/// 世界逻辑坐标 → 设备本机屏组局部坐标。
pub const fn world_to_device_local(origin_x: i32, origin_y: i32, world_x: i32, world_y: i32) -> (i32, i32) {
    (world_x - origin_x, world_y - origin_y)
}

/// 屏幕内局部坐标 → 世界逻辑坐标。
pub fn screen_local_to_world(
    group: &DisplayGroup,
    origin_x: i32,
    origin_y: i32,
    screen_id: &ScreenId,
    local_x: i32,
    local_y: i32,
) -> Option<(i32, i32)> {
    let screen = group.screen(screen_id)?;
    Some((origin_x + screen.x + local_x, origin_y + screen.y + local_y))
}

/// 世界逻辑坐标 → 屏幕内局部坐标。
pub fn world_to_screen_local(
    group: &DisplayGroup,
    origin_x: i32,
    origin_y: i32,
    screen_id: &ScreenId,
    world_x: i32,
    world_y: i32,
) -> Option<(i32, i32)> {
    let screen = group.screen(screen_id)?;
    Some((world_x - (origin_x + screen.x), world_y - (origin_y + screen.y)))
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
    let raw = value.round() as i32;
    raw.clamp(inward, length - inward)
}

/// 根据共享边与归一化位置换算对端屏幕入口落点。
///
/// 比例 `t` 沿共享边的重合段归一化，再按相同比例映射到目标屏幕整条边的逻辑长度，
/// 因此混合 DPI（如 4K 150% 与 1080p 100%）之间不会漂移；落点从目标屏幕边界向屏内
/// 至少偏移 `config.inward_offset`（至少 1px），避免鼠标立刻触发原路返回边。
pub fn cross_edge(
    edge: &SharedEdge,
    from_device: &DeviceId,
    point: CrossingPoint,
    groups: &[PlacedGroup<'_>],
    config: &LayoutConfig,
) -> Result<EdgeCrossing, CrossingError> {
    let from = edge.endpoint_for(from_device).ok_or(CrossingError::SourceNotEndpoint)?.clone();
    let to = edge.other_endpoint(from_device).ok_or(CrossingError::SourceNotEndpoint)?.clone();
    if edge.length <= 0 {
        return Err(CrossingError::InvalidPosition);
    }

    let t = match point {
        CrossingPoint::Normalized(t) => {
            if !t.is_finite() {
                return Err(CrossingError::InvalidPosition);
            }
            t.clamp(0.0, 1.0)
        }
        CrossingPoint::World { x, y } => {
            let raw = match edge.axis {
                Axis::Vertical => (y - edge.y1) as f32 / edge.length as f32,
                Axis::Horizontal => (x - edge.x1) as f32 / edge.length as f32,
            };
            raw.clamp(0.0, 1.0)
        }
    };

    let target_placed = groups
        .iter()
        .find(|p| p.group.device_id == to.device_id && p.group.online)
        .ok_or(CrossingError::TargetUnavailable)?;
    let screen = target_placed.group.screen(&to.screen_id).ok_or(CrossingError::TargetUnavailable)?;
    let inward = config.effective_inward_offset();

    let (local_x, local_y) = match edge.axis {
        Axis::Vertical => {
            let x = match from.side {
                EdgeSide::Right => inset_from_start(screen.w, inward),
                EdgeSide::Left => inset_from_end(screen.w, inward),
                _ => return Err(CrossingError::InvalidPosition),
            };
            let y = clamp_inset(t * screen.h as f32, screen.h, inward);
            (x, y)
        }
        Axis::Horizontal => {
            let y = match from.side {
                EdgeSide::Bottom => inset_from_start(screen.h, inward),
                EdgeSide::Top => inset_from_end(screen.h, inward),
                _ => return Err(CrossingError::InvalidPosition),
            };
            let x = clamp_inset(t * screen.w as f32, screen.w, inward);
            (x, y)
        }
    };

    let device_x = screen.x + local_x;
    let device_y = screen.y + local_y;
    let (world_x, world_y) = device_local_to_world(target_placed.x, target_placed.y, device_x, device_y);

    Ok(EdgeCrossing {
        edge_id: edge.id.clone(),
        axis: edge.axis,
        from,
        to,
        t,
        norm_pos_milli: t_to_norm_pos(t),
        target_local_x: local_x,
        target_local_y: local_y,
        target_device_x: device_x,
        target_device_y: device_y,
        target_world_x: world_x,
        target_world_y: world_y,
    })
}

impl Workspace {
    /// 在当前工作区快照下把共享边落点换算到对端屏幕。
    pub fn map_crossing(
        &self,
        edge: &SharedEdge,
        from_device: &DeviceId,
        point: CrossingPoint,
    ) -> Result<EdgeCrossing, CrossingError> {
        let placed = self.placed_groups();
        cross_edge(edge, from_device, point, &placed, &self.config)
    }
}
