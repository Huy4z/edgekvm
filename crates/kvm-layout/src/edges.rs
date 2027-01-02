//! 不同在线设备之间的外轮廓共享边计算，以及单台设备的外轮廓线段。

use std::fmt::Write as _;

use kvm_event::DeviceId;

use crate::types::{EdgeSide, ScreenId};

use crate::config::LayoutConfig;
use crate::display_group::{DisplayGroup, Rect};

/// 共享边轴线方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Axis {
    Vertical,
    Horizontal,
}

/// 一条共享边的某一端：属于哪台设备、哪块屏幕、朝哪一侧。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EdgeEndpoint {
    pub device_id: DeviceId,
    pub screen_id: ScreenId,
    pub side: EdgeSide,
}

/// 两个不同在线设备外轮廓紧贴且重合长度达标的一段共享边。
///
/// 端点 `a` 固定为左/上侧设备，`b` 固定为右/下侧设备，与输入顺序无关。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SharedEdge {
    pub id: String,
    pub axis: Axis,
    pub pos: i32,
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
    pub length: i32,
    pub a: EdgeEndpoint,
    pub b: EdgeEndpoint,
}

/// 共享边的别名，对齐规格中的 `EdgePortal` 术语。
pub type EdgePortal = SharedEdge;

impl SharedEdge {
    pub fn involves(&self, device_id: &DeviceId) -> bool {
        &self.a.device_id == device_id || &self.b.device_id == device_id
    }

    pub fn endpoint_for(&self, device_id: &DeviceId) -> Option<&EdgeEndpoint> {
        if &self.a.device_id == device_id {
            Some(&self.a)
        } else if &self.b.device_id == device_id {
            Some(&self.b)
        } else {
            None
        }
    }

    pub fn other_endpoint(&self, device_id: &DeviceId) -> Option<&EdgeEndpoint> {
        if &self.a.device_id == device_id {
            Some(&self.b)
        } else if &self.b.device_id == device_id {
            Some(&self.a)
        } else {
            None
        }
    }
}

/// 单台设备外轮廓上的一段暴露边框（不含单台设备内部屏幕接缝）。
///
/// 区间语义为半开区间 `[x1, x2)` / `[y1, y2)`，`length` 等于终点减起点。
/// 竖边 `x1 == x2`，横边 `y1 == y2`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContourSegment {
    pub screen_id: ScreenId,
    pub side: EdgeSide,
    pub axis: Axis,
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
    pub length: i32,
}

/// 带世界坐标摆位的本机屏组借用视图。
#[derive(Debug, Clone, Copy)]
pub struct PlacedGroup<'a> {
    pub group: &'a DisplayGroup,
    pub x: i32,
    pub y: i32,
}

impl<'a> PlacedGroup<'a> {
    pub const fn new(group: &'a DisplayGroup, x: i32, y: i32) -> Self {
        Self { group, x, y }
    }
}

fn device_tag(device_id: &DeviceId) -> String {
    let mut out = String::with_capacity(DeviceId::LEN * 2);
    for byte in device_id.0 {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn make_edge(axis: Axis, pos: i32, start: i32, end: i32, a: EdgeEndpoint, b: EdgeEndpoint) -> SharedEdge {
    let (x1, y1, x2, y2, length) = match axis {
        Axis::Vertical => (pos, start, pos, end, end - start),
        Axis::Horizontal => (start, pos, end, pos, end - start),
    };
    let axis_tag = match axis {
        Axis::Vertical => 'v',
        Axis::Horizontal => 'h',
    };
    let id = format!(
        "{axis_tag}:{}:{}~{}:{}@{pos}",
        device_tag(&a.device_id),
        a.screen_id,
        device_tag(&b.device_id),
        b.screen_id
    );
    SharedEdge { id, axis, pos, x1, y1, x2, y2, length, a, b }
}

/// 计算所有不同在线设备之间的共享边。
///
/// - 同一设备内部屏幕之间的接缝永不生成共享边；
/// - 离线设备不参与；
/// - 角碰或重合长度小于 `min_overlap` 不生成；
/// - 凹形（倒 T/L 形）外轮廓可自然形成多段共享边。
pub fn compute_shared_edges(groups: &[PlacedGroup<'_>], config: &LayoutConfig) -> Vec<SharedEdge> {
    let mut screens = Vec::new();
    for placed in groups {
        if !placed.group.online {
            continue;
        }
        screens.extend(placed.group.world_screens(placed.x, placed.y));
    }

    let mut edges = Vec::new();
    for i in 0..screens.len() {
        for j in (i + 1)..screens.len() {
            let a = &screens[i];
            let b = &screens[j];
            if a.device_id == b.device_id {
                continue;
            }
            let ra = a.rect();
            let rb = b.rect();
            if ra.overlaps(&rb) {
                continue;
            }

            // 垂直紧贴：左侧设备右缘对右侧设备左缘。
            if (ra.right() - rb.x).abs() <= config.touch_eps {
                emit_vertical(&mut edges, a, &ra, b, &rb, config);
            } else if (rb.right() - ra.x).abs() <= config.touch_eps {
                emit_vertical(&mut edges, b, &rb, a, &ra, config);
            }

            // 水平紧贴：上方设备下缘对下方设备上缘。
            if (ra.bottom() - rb.y).abs() <= config.touch_eps {
                emit_horizontal(&mut edges, a, &ra, b, &rb, config);
            } else if (rb.bottom() - ra.y).abs() <= config.touch_eps {
                emit_horizontal(&mut edges, b, &rb, a, &ra, config);
            }
        }
    }
    edges.sort_by(|left, right| left.id.cmp(&right.id));
    edges
}

fn emit_vertical(
    out: &mut Vec<SharedEdge>,
    left: &crate::display_group::WorldScreen,
    lr: &Rect,
    right: &crate::display_group::WorldScreen,
    rr: &Rect,
    config: &LayoutConfig,
) {
    let y1 = lr.y.max(rr.y);
    let y2 = lr.bottom().min(rr.bottom());
    if y2 - y1 >= config.min_overlap {
        let pos = (lr.right() + rr.x) / 2;
        let a = EdgeEndpoint { device_id: left.device_id, screen_id: left.screen_id.clone(), side: EdgeSide::Right };
        let b = EdgeEndpoint { device_id: right.device_id, screen_id: right.screen_id.clone(), side: EdgeSide::Left };
        out.push(make_edge(Axis::Vertical, pos, y1, y2, a, b));
    }
}

fn emit_horizontal(
    out: &mut Vec<SharedEdge>,
    top: &crate::display_group::WorldScreen,
    tr: &Rect,
    bottom: &crate::display_group::WorldScreen,
    br: &Rect,
    config: &LayoutConfig,
) {
    let x1 = tr.x.max(br.x);
    let x2 = tr.right().min(br.right());
    if x2 - x1 >= config.min_overlap {
        let pos = (tr.bottom() + br.y) / 2;
        let a = EdgeEndpoint { device_id: top.device_id, screen_id: top.screen_id.clone(), side: EdgeSide::Bottom };
        let b = EdgeEndpoint { device_id: bottom.device_id, screen_id: bottom.screen_id.clone(), side: EdgeSide::Top };
        out.push(make_edge(Axis::Horizontal, pos, x1, x2, a, b));
    }
}

fn subtract_intervals(start: i32, end: i32, occluded: &[(i32, i32)]) -> Vec<(i32, i32)> {
    let mut remaining = vec![(start, end)];
    for &(o1, o2) in occluded {
        if o2 <= o1 || o2 <= start || o1 >= end {
            continue;
        }
        let mut next = Vec::new();
        for (a, b) in remaining {
            if o2 <= a || o1 >= b {
                next.push((a, b));
            } else {
                if o1 > a {
                    next.push((a, o1.min(b)));
                }
                if o2 < b {
                    next.push((o2.max(a), b));
                }
            }
        }
        remaining = next;
    }
    remaining.retain(|(a, b)| b > a);
    remaining
}

/// 计算单台设备外轮廓上未被同设备其他屏幕遮挡的边框线段（设备本地坐标）。
///
/// 单台设备内部屏幕之间的内接缝会被扣除，只保留真实外轮廓；
/// 平台层可直接用这些线段注册操作系统共享边触发区。
pub fn outer_contour_segments(group: &DisplayGroup) -> Vec<ContourSegment> {
    outer_contour_segments_at(group, 0, 0)
}

/// 同 [`outer_contour_segments`]，但把线段平移到给定的本机屏组世界原点。
pub fn outer_contour_segments_at(group: &DisplayGroup, origin_x: i32, origin_y: i32) -> Vec<ContourSegment> {
    let mut segments = Vec::new();
    for (idx, screen) in group.screens.iter().enumerate() {
        let others = group.screens.iter().enumerate().filter(|(i, _)| *i != idx).map(|(_, s)| s);
        let left = screen.x;
        let right = screen.x + screen.w;
        let top = screen.y;
        let bottom = screen.y + screen.h;

        for side in [EdgeSide::Left, EdgeSide::Right, EdgeSide::Top, EdgeSide::Bottom] {
            let (axis, pos, start, end, occluded) = match side {
                EdgeSide::Left => {
                    let occ: Vec<(i32, i32)> = others
                        .clone()
                        .filter(|t| t.x + t.w == left)
                        .map(|t| (t.y.max(top), (t.y + t.h).min(bottom)))
                        .filter(|(a, b)| b > a)
                        .collect();
                    (Axis::Vertical, left, top, bottom, occ)
                }
                EdgeSide::Right => {
                    let occ: Vec<(i32, i32)> = others
                        .clone()
                        .filter(|t| t.x == right)
                        .map(|t| (t.y.max(top), (t.y + t.h).min(bottom)))
                        .filter(|(a, b)| b > a)
                        .collect();
                    (Axis::Vertical, right, top, bottom, occ)
                }
                EdgeSide::Top => {
                    let occ: Vec<(i32, i32)> = others
                        .clone()
                        .filter(|t| t.y + t.h == top)
                        .map(|t| (t.x.max(left), (t.x + t.w).min(right)))
                        .filter(|(a, b)| b > a)
                        .collect();
                    (Axis::Horizontal, top, left, right, occ)
                }
                EdgeSide::Bottom => {
                    let occ: Vec<(i32, i32)> = others
                        .clone()
                        .filter(|t| t.y == bottom)
                        .map(|t| (t.x.max(left), (t.x + t.w).min(right)))
                        .filter(|(a, b)| b > a)
                        .collect();
                    (Axis::Horizontal, bottom, left, right, occ)
                }
            };
            for (a, b) in subtract_intervals(start, end, &occluded) {
                let seg = match axis {
                    Axis::Vertical => ContourSegment {
                        screen_id: screen.id.clone(),
                        side,
                        axis,
                        x1: origin_x + pos,
                        y1: origin_y + a,
                        x2: origin_x + pos,
                        y2: origin_y + b,
                        length: b - a,
                    },
                    Axis::Horizontal => ContourSegment {
                        screen_id: screen.id.clone(),
                        side,
                        axis,
                        x1: origin_x + a,
                        y1: origin_y + pos,
                        x2: origin_x + b,
                        y2: origin_y + pos,
                        length: b - a,
                    },
                };
                segments.push(seg);
            }
        }
    }
    segments
}
