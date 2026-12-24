//! 纯逻辑外轮廓 **共享边** 屏障规划器（不依赖桌面环境，跨平台单测）。
//!
//! 输入 `DisplayGroup` 与候选 [`BarrierSegment`]（半开区间 `[x1, x2)` / `[y1, y2)`），
//! 输出可提交给 `org.freedesktop.portal.InputCapture.SetPointerBarriers` 的
//! 单屏外轮廓屏障线段（含端点坐标约定），并严格扣除同一设备屏幕之间的内接缝。

use kvm_layout::{Axis, DisplayGroup, Screen};
use kvm_proto::{EdgeSide, ScreenId};

use crate::BarrierSegment;

/// 归还光标时至少向屏内偏移的逻辑像素数（防回弹）。
pub const DEFAULT_ANTI_BOUNCE_OFFSET: i32 = 2;

/// 单条可提交给门户的指针屏障。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortalBarrier {
    pub barrier_id: u32,
    pub edge_id: String,
    pub screen_id: ScreenId,
    pub side: EdgeSide,
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
}

impl PortalBarrier {
    pub fn axis(&self) -> Axis {
        if self.x1 == self.x2 { Axis::Vertical } else { Axis::Horizontal }
    }
}

/// 规划外轮廓门户屏障：逐屏裁剪、拆分并扣除内接缝，按输入顺序分配非零 `barrier_id`。
pub fn plan_portal_barriers(group: &DisplayGroup, segments: &[BarrierSegment]) -> Vec<PortalBarrier> {
    let mut out = Vec::new();
    let mut next_id = 1u32;
    for seg in segments {
        let Some(screen) = group.screen(&seg.screen_id) else { continue };
        let Some((axis, pos, side_lo, side_hi, start, end)) = candidate_span(screen, seg) else { continue };
        let mut intervals = vec![(start.max(side_lo), end.min(side_hi))];
        intervals.retain(|(a, b)| b > a);

        for other in &group.screens {
            if other.id == screen.id {
                continue;
            }
            let touches_line = match axis {
                Axis::Vertical => other.x == pos || other.x + other.w == pos,
                Axis::Horizontal => other.y == pos || other.y + other.h == pos,
            };
            if !touches_line {
                continue;
            }
            let (occ_lo, occ_hi) = match axis {
                Axis::Vertical => (other.y, other.y + other.h),
                Axis::Horizontal => (other.x, other.x + other.w),
            };
            intervals = subtract_interval(intervals, (occ_lo, occ_hi));
        }

        for (a, b) in intervals {
            // 门户坐标含端点：半开区间 [a, b) -> 闭区间 [a, b-1]。
            let (x1, y1, x2, y2) = match axis {
                Axis::Vertical => (pos, a, pos, b - 1),
                Axis::Horizontal => (a, pos, b - 1, pos),
            };
            out.push(PortalBarrier {
                barrier_id: next_id,
                edge_id: seg.edge_id.clone(),
                screen_id: seg.screen_id.clone(),
                side: seg.side,
                x1,
                y1,
                x2,
                y2,
            });
            next_id = next_id.saturating_add(1);
        }
    }
    out
}

/// 计算归还本机时的防回弹逻辑坐标（向触发边反方向偏移至少 2 逻辑像素）。
pub fn anti_bounce_release(screen: &Screen, side: EdgeSide, cursor_x: f64, cursor_y: f64) -> (i32, i32) {
    anti_bounce_release_with_offset(screen, side, cursor_x, cursor_y, DEFAULT_ANTI_BOUNCE_OFFSET)
}

/// 按指定最小向内偏移计算防回弹坐标。
pub fn anti_bounce_release_with_offset(
    screen: &Screen,
    side: EdgeSide,
    cursor_x: f64,
    cursor_y: f64,
    min_offset: i32,
) -> (i32, i32) {
    let off = min_offset.max(1);
    let (min_x, max_x) = interior_span(screen.x, screen.w, off);
    let (min_y, max_y) = interior_span(screen.y, screen.h, off);
    let mut rx = round_clamp(cursor_x, min_x, max_x);
    let mut ry = round_clamp(cursor_y, min_y, max_y);
    match side {
        EdgeSide::Left => rx = min_x,
        EdgeSide::Right => rx = max_x,
        EdgeSide::Top => ry = min_y,
        EdgeSide::Bottom => ry = max_y,
    }
    (rx, ry)
}

/// 根据 `Activated` 信号里的 `barrier_id`（或为 0 时按最近距离）定位触发的屏障。
pub fn resolve_triggered_barrier(
    barriers: &[PortalBarrier],
    barrier_id: u32,
    cursor_x: f64,
    cursor_y: f64,
) -> Option<&PortalBarrier> {
    if barrier_id != 0
        && let Some(hit) = barriers.iter().find(|b| b.barrier_id == barrier_id)
    {
        return Some(hit);
    }
    barriers.iter().min_by(|a, b| {
        point_distance_sq(a, cursor_x, cursor_y)
            .total_cmp(&point_distance_sq(b, cursor_x, cursor_y))
            .then_with(|| a.barrier_id.cmp(&b.barrier_id))
    })
}

/// 屏障上的归一化触发位置（0..=1000），用于跨设备入口比例换算。
pub fn activation_norm_pos_milli(barrier: &PortalBarrier, cursor_x: f64, cursor_y: f64) -> u16 {
    let (coord, start, end) = match barrier.axis() {
        Axis::Vertical => (cursor_y, barrier.y1.min(barrier.y2), barrier.y1.max(barrier.y2)),
        Axis::Horizontal => (cursor_x, barrier.x1.min(barrier.x2), barrier.x1.max(barrier.x2)),
    };
    if end <= start {
        return 0;
    }
    let t = ((coord - start as f64) / (end - start) as f64).clamp(0.0, 1.0);
    (t * 1000.0).round().clamp(0.0, 1000.0) as u16
}

fn candidate_span(screen: &Screen, seg: &BarrierSegment) -> Option<(Axis, i32, i32, i32, i32, i32)> {
    match seg.side {
        EdgeSide::Left | EdgeSide::Right => {
            let pos = match seg.side {
                EdgeSide::Left => screen.x,
                _ => screen.x + screen.w,
            };
            if seg.x1 != pos || seg.x2 != pos {
                return None;
            }
            Some((Axis::Vertical, pos, screen.y, screen.y + screen.h, seg.y1, seg.y2))
        }
        EdgeSide::Top | EdgeSide::Bottom => {
            let pos = match seg.side {
                EdgeSide::Top => screen.y,
                _ => screen.y + screen.h,
            };
            if seg.y1 != pos || seg.y2 != pos {
                return None;
            }
            Some((Axis::Horizontal, pos, screen.x, screen.x + screen.w, seg.x1, seg.x2))
        }
    }
}

fn subtract_interval(intervals: Vec<(i32, i32)>, occluded: (i32, i32)) -> Vec<(i32, i32)> {
    let (o1, o2) = occluded;
    if o2 <= o1 {
        return intervals;
    }
    let mut next = Vec::with_capacity(intervals.len() + 1);
    for (a, b) in intervals {
        if o2 <= a || o1 >= b {
            next.push((a, b));
            continue;
        }
        if o1 > a {
            next.push((a, o1.min(b)));
        }
        if o2 < b {
            next.push((o2.max(a), b));
        }
    }
    next.retain(|(a, b)| b > a);
    next
}

fn interior_span(origin: i32, size: i32, off: i32) -> (i32, i32) {
    let first = origin.saturating_add(off);
    let last = origin.saturating_add(size).saturating_sub(off);
    if first > last {
        let center = origin.saturating_add(size / 2);
        (center, center)
    } else {
        (first, last)
    }
}

fn round_clamp(value: f64, min: i32, max: i32) -> i32 {
    if !value.is_finite() {
        return min;
    }
    let rounded = value.round();
    if rounded < min as f64 {
        min
    } else if rounded > max as f64 {
        max
    } else {
        rounded as i32
    }
}

fn point_distance_sq(barrier: &PortalBarrier, x: f64, y: f64) -> f64 {
    match barrier.axis() {
        Axis::Vertical => {
            let lo = barrier.y1.min(barrier.y2) as f64;
            let hi = barrier.y1.max(barrier.y2) as f64;
            let dx = x - barrier.x1 as f64;
            let dy = if y < lo {
                lo - y
            } else if y > hi {
                y - hi
            } else {
                0.0
            };
            dx * dx + dy * dy
        }
        Axis::Horizontal => {
            let lo = barrier.x1.min(barrier.x2) as f64;
            let hi = barrier.x1.max(barrier.x2) as f64;
            let dy = y - barrier.y1 as f64;
            let dx = if x < lo {
                lo - x
            } else if x > hi {
                x - hi
            } else {
                0.0
            };
            dx * dx + dy * dy
        }
    }
}

#[cfg(test)]
#[path = "barrier_planner_tests.rs"]
mod tests;
