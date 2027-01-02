//! 严格防重叠：把重叠的本机屏组推到最近的合法位置（含凹槽与离线占位阻挡）。

use std::collections::BTreeSet;

use crate::display_group::{DisplayGroup, Rect};
use crate::edges::PlacedGroup;

const MAX_PUSH_ITERATIONS: usize = 64;

/// 重叠推开结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlapResolution {
    pub x: i32,
    pub y: i32,
    pub pushed: bool,
    pub still_overlap: bool,
}

pub(crate) fn shifted(rects: &[Rect], dx: i32, dy: i32) -> Vec<Rect> {
    rects.iter().map(|r| Rect::new(r.x + dx, r.y + dy, r.w, r.h)).collect()
}

pub(crate) fn overlaps_any(rects: &[Rect], obstacles: &[Rect]) -> bool {
    rects.iter().any(|m| obstacles.iter().any(|o| m.overlaps(o)))
}

pub(crate) fn local_rects(group: &DisplayGroup) -> Vec<Rect> {
    group.world_screens(0, 0).iter().map(|s| s.rect()).collect()
}

/// 障碍矩形按几何键（x、y、w、h）与设备/屏幕标识确定性排序，
/// 使等距候选与重叠推开结果不随设备插入顺序漂移。
fn sorted_rects(out: &mut [Rect]) {
    out.sort_by_key(|r| (r.x, r.y, r.w, r.h));
}

pub(crate) fn obstacle_rects(others: &[PlacedGroup<'_>]) -> Vec<Rect> {
    let mut out = Vec::new();
    for placed in others {
        out.extend(placed.group.world_screens(placed.x, placed.y).iter().map(|s| s.rect()));
    }
    sorted_rects(&mut out);
    out
}

pub(crate) fn online_obstacle_rects(others: &[PlacedGroup<'_>]) -> Vec<Rect> {
    let mut out = Vec::new();
    for placed in others {
        if !placed.group.online {
            continue;
        }
        out.extend(placed.group.world_screens(placed.x, placed.y).iter().map(|s| s.rect()));
    }
    sorted_rects(&mut out);
    out
}

/// 把重叠的本机屏组推到最近的合法位置（允许贴进凹槽，不产生空气墙）。
///
/// 先用按较小重叠轴逐次推开，若仍未收敛则在所有贴边候选与远离候选里选最近合法点。
/// `others` 中的所有设备（含离线占位）都是不可重叠障碍。
pub fn resolve_overlap_position(
    moving: &DisplayGroup,
    start_x: i32,
    start_y: i32,
    others: &[PlacedGroup<'_>],
) -> OverlapResolution {
    let rel = local_rects(moving);
    let obstacles = obstacle_rects(others);
    let mut x = start_x;
    let mut y = start_y;
    let mut pushed = false;

    for _ in 0..MAX_PUSH_ITERATIONS {
        let current = shifted(&rel, x, y);
        let Some((mi, oi)) = find_overlap(&current, &obstacles) else {
            break;
        };
        let m = &current[mi];
        let o = &obstacles[oi];
        let ov_x = m.overlap_width(o);
        let ov_y = m.overlap_height(o);
        if ov_x <= ov_y {
            let mcx2 = 2 * m.x + m.w;
            let ocx2 = 2 * o.x + o.w;
            let dir = if mcx2 < ocx2 {
                -1
            } else if mcx2 > ocx2 {
                1
            } else {
                -1
            };
            x += dir * ov_x;
        } else {
            let mcy2 = 2 * m.y + m.h;
            let ocy2 = 2 * o.y + o.h;
            let dir = if mcy2 < ocy2 {
                -1
            } else if mcy2 > ocy2 {
                1
            } else {
                -1
            };
            y += dir * ov_y;
        }
        pushed = true;
    }

    let final_rects = shifted(&rel, x, y);
    if !overlaps_any(&final_rects, &obstacles) {
        return OverlapResolution { x, y, pushed, still_overlap: false };
    }

    if let Some((fx, fy)) = nearest_non_overlapping(&rel, &obstacles, start_x, start_y) {
        return OverlapResolution {
            x: fx,
            y: fy,
            pushed: (fx, fy) != (start_x, start_y) || pushed,
            still_overlap: false,
        };
    }
    OverlapResolution { x, y, pushed, still_overlap: true }
}

fn find_overlap(rects: &[Rect], obstacles: &[Rect]) -> Option<(usize, usize)> {
    for (mi, m) in rects.iter().enumerate() {
        for (oi, o) in obstacles.iter().enumerate() {
            if m.overlaps(o) {
                return Some((mi, oi));
            }
        }
    }
    None
}

fn nearest_non_overlapping(rel: &[Rect], obstacles: &[Rect], start_x: i32, start_y: i32) -> Option<(i32, i32)> {
    let mut xs = BTreeSet::new();
    let mut ys = BTreeSet::new();
    xs.insert(start_x);
    ys.insert(start_y);

    for m in rel {
        for o in obstacles {
            xs.insert(o.x - (m.x + m.w));
            xs.insert(o.right() - m.x);
            ys.insert(o.y - (m.y + m.h));
            ys.insert(o.bottom() - m.y);
        }
    }
    if let (Some(first_m), Some(first_o)) = (rel.first(), obstacles.first()) {
        let mut min_lx = first_m.x;
        let mut max_rx = first_m.right();
        let mut min_ty = first_m.y;
        let mut max_by = first_m.bottom();
        for r in rel {
            min_lx = min_lx.min(r.x);
            max_rx = max_rx.max(r.right());
            min_ty = min_ty.min(r.y);
            max_by = max_by.max(r.bottom());
        }
        let mut min_ol = first_o.x;
        let mut max_or = first_o.right();
        let mut min_ot = first_o.y;
        let mut max_ob = first_o.bottom();
        for o in obstacles {
            min_ol = min_ol.min(o.x);
            max_or = max_or.max(o.right());
            min_ot = min_ot.min(o.y);
            max_ob = max_ob.max(o.bottom());
        }
        // Escape candidates far outside the bounding box of all obstacles.
        xs.insert(max_or - min_lx);
        xs.insert(min_ol - max_rx);
        ys.insert(max_ob - min_ty);
        ys.insert(min_ot - max_by);
    }

    let legal = |cx: i32, cy: i32| -> bool {
        let rects = shifted(rel, cx, cy);
        !overlaps_any(&rects, obstacles)
    };
    let distance = |cx: i32, cy: i32| -> i64 {
        let dx = i64::from(cx - start_x);
        let dy = i64::from(cy - start_y);
        dx * dx + dy * dy
    };

    let mut best: Option<(i32, i32)> = None;
    let consider = |cx: i32, cy: i32, best: &mut Option<(i32, i32)>| {
        if !legal(cx, cy) {
            return;
        }
        let replace = match *best {
            None => true,
            Some((bx, by)) => {
                let d = distance(cx, cy);
                let bd = distance(bx, by);
                d < bd || (d == bd && (cx, cy) < (bx, by))
            }
        };
        if replace {
            *best = Some((cx, cy));
        }
    };

    for &cx in &xs {
        consider(cx, start_y, &mut best);
    }
    for &cy in &ys {
        consider(start_x, cy, &mut best);
    }
    if best.is_none() {
        for &cx in &xs {
            for &cy in &ys {
                consider(cx, cy, &mut best);
            }
        }
    }
    best
}
