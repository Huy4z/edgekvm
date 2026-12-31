//! 拖拽磁吸、边角对齐、严格防重叠推开与悬空判定。

use kvm_proto::DeviceId;

use crate::config::LayoutConfig;
use crate::display_group::DisplayGroup;
use crate::edges::{Axis, PlacedGroup, SharedEdge, compute_shared_edges};
use crate::error::LayoutError;
use crate::overlap::{
    local_rects, obstacle_rects, online_obstacle_rects, overlaps_any, resolve_overlap_position, shifted,
};
use crate::workspace::Workspace;

const GUIDE_MARGIN: i32 = 12;
const CORNER_GUIDE_MARGIN: i32 = 16;
const CORNER_SCORE_BONUS: i32 = 8;
const TWO_EDGE_BONUS: i32 = 4;
const MAX_TOP_VERTICALS: usize = 3;
const MAX_TOP_HORIZONTALS: usize = 3;
const MAX_TOP_CORNERS: usize = 8;

/// 磁吸类型：贴边或轻微角对齐。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapKind {
    Edge,
    Corner,
}

/// 磁吸参考线，供控制界面绘制对齐提示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapGuide {
    pub axis: Axis,
    pub pos: i32,
    pub a: i32,
    pub b: i32,
}

/// 一次拖拽放置计算的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapResult {
    pub x: i32,
    pub y: i32,
    pub snapped: Option<SnapKind>,
    pub guides: Vec<SnapGuide>,
    pub overlap_attempted: bool,
    pub resolved: bool,
    pub rejected: bool,
    pub detached: bool,
    pub shared_edge_count: usize,
    pub total_shared_edge_count: usize,
    pub shared_edges: Vec<SharedEdge>,
}

fn edges_with_moved(
    moving: &DisplayGroup,
    x: i32,
    y: i32,
    others: &[PlacedGroup<'_>],
    config: &LayoutConfig,
) -> Vec<SharedEdge> {
    let mut all: Vec<PlacedGroup<'_>> = others.to_vec();
    all.push(PlacedGroup::new(moving, x, y));
    compute_shared_edges(&all, config).into_iter().filter(|e| e.involves(&moving.device_id)).collect()
}

#[derive(Debug, Clone)]
struct VerticalCand {
    dx: i32,
    guide: SnapGuide,
}

#[derive(Debug, Clone)]
struct HorizontalCand {
    dy: i32,
    guide: SnapGuide,
}

#[derive(Debug, Clone)]
struct CornerCand {
    dx: i32,
    dy: i32,
    guides: Vec<SnapGuide>,
    score: i32,
}

#[derive(Debug, Clone)]
struct Candidate {
    dx: i32,
    dy: i32,
    kind: SnapKind,
    guides: Vec<SnapGuide>,
    score: i32,
}

/// 对目标位置执行磁吸贴边、角对齐、严格防重叠与悬空判定。
///
/// `others` 必须不包含正在移动的设备。离线设备作为不可重叠障碍参与阻挡，
/// 但不参与磁吸候选生成（离线占位不产生共享边）。
pub fn snap_and_resolve(
    moving: &DisplayGroup,
    current: (i32, i32),
    target: (i32, i32),
    others: &[PlacedGroup<'_>],
    config: &LayoutConfig,
) -> SnapResult {
    let rel = local_rects(moving);
    let obstacle_rects = obstacle_rects(others);
    let online_obstacles = online_obstacle_rects(others);
    let raw_rects = shifted(&rel, target.0, target.1);
    let raw_overlap = overlaps_any(&raw_rects, &obstacle_rects);

    let mut verticals = Vec::new();
    let mut horizontals = Vec::new();
    let mut corners = Vec::new();
    let corner_limit = ((config.snap_distance * 3) / 4).min(config.corner_snap_limit);

    for m in &raw_rects {
        let m_l = m.x;
        let m_r = m.right();
        let m_t = m.y;
        let m_b = m.bottom();
        for o in &online_obstacles {
            let o_l = o.x;
            let o_r = o.right();
            let o_t = o.y;
            let o_b = o.bottom();

            if m.overlap_height(o) >= config.min_overlap {
                let dx_left = o_l - m_r;
                if dx_left.abs() <= config.snap_distance {
                    verticals.push(VerticalCand {
                        dx: dx_left,
                        guide: SnapGuide {
                            axis: Axis::Vertical,
                            pos: o_l,
                            a: m_t.min(o_t) - GUIDE_MARGIN,
                            b: m_b.max(o_b) + GUIDE_MARGIN,
                        },
                    });
                }
                let dx_right = o_r - m_l;
                if dx_right.abs() <= config.snap_distance {
                    verticals.push(VerticalCand {
                        dx: dx_right,
                        guide: SnapGuide {
                            axis: Axis::Vertical,
                            pos: o_r,
                            a: m_t.min(o_t) - GUIDE_MARGIN,
                            b: m_b.max(o_b) + GUIDE_MARGIN,
                        },
                    });
                }
            }

            if m.overlap_width(o) >= config.min_overlap {
                let dy_up = o_t - m_b;
                if dy_up.abs() <= config.snap_distance {
                    horizontals.push(HorizontalCand {
                        dy: dy_up,
                        guide: SnapGuide {
                            axis: Axis::Horizontal,
                            pos: o_t,
                            a: m_l.min(o_l) - GUIDE_MARGIN,
                            b: m_r.max(o_r) + GUIDE_MARGIN,
                        },
                    });
                }
                let dy_down = o_b - m_t;
                if dy_down.abs() <= config.snap_distance {
                    horizontals.push(HorizontalCand {
                        dy: dy_down,
                        guide: SnapGuide {
                            axis: Axis::Horizontal,
                            pos: o_b,
                            a: m_l.min(o_l) - GUIDE_MARGIN,
                            b: m_r.max(o_r) + GUIDE_MARGIN,
                        },
                    });
                }
            }

            let m_corners = [(m_l, m_t), (m_r, m_t), (m_l, m_b), (m_r, m_b)];
            let o_corners = [(o_l, o_t), (o_r, o_t), (o_l, o_b), (o_r, o_b)];
            for (mcx, mcy) in m_corners {
                for (ocx, ocy) in o_corners {
                    let cdx = ocx - mcx;
                    let cdy = ocy - mcy;
                    if cdx.abs() <= corner_limit && cdy.abs() <= corner_limit && (cdx != 0 || cdy != 0) {
                        corners.push(CornerCand {
                            dx: cdx,
                            dy: cdy,
                            guides: vec![
                                SnapGuide {
                                    axis: Axis::Vertical,
                                    pos: ocx,
                                    a: m_t.min(o_t) - CORNER_GUIDE_MARGIN,
                                    b: m_b.max(o_b) + CORNER_GUIDE_MARGIN,
                                },
                                SnapGuide {
                                    axis: Axis::Horizontal,
                                    pos: ocy,
                                    a: m_l.min(o_l) - CORNER_GUIDE_MARGIN,
                                    b: m_r.max(o_r) + CORNER_GUIDE_MARGIN,
                                },
                            ],
                            score: cdx.abs() + cdy.abs() + CORNER_SCORE_BONUS,
                        });
                    }
                }
            }
        }
    }

    // 排序键带确定性次序，避免等距候选受输入（设备插入）顺序影响：
    // 竖直/水平轴候选按 |差值|、引导线坐标、边缘线位置、再按差值正负排序；
    // 边候选与角候选再按分数、偏移量排序。
    verticals.sort_by_key(|v| (v.dx.abs(), v.guide.pos, v.guide.a, v.guide.b, v.dx));
    horizontals.sort_by_key(|h| (h.dy.abs(), h.guide.pos, h.guide.a, h.guide.b, h.dy));
    corners.sort_by_key(|c| (c.score, c.dx, c.dy, c.guides[0].pos, c.guides[1].pos));

    let v_top = &verticals[..verticals.len().min(MAX_TOP_VERTICALS)];
    let h_top = &horizontals[..horizontals.len().min(MAX_TOP_HORIZONTALS)];
    let mut candidates = Vec::new();
    for v in v_top {
        candidates.push(Candidate {
            dx: v.dx,
            dy: 0,
            kind: SnapKind::Edge,
            guides: vec![v.guide.clone()],
            score: v.dx.abs(),
        });
    }
    for h in h_top {
        candidates.push(Candidate {
            dx: 0,
            dy: h.dy,
            kind: SnapKind::Edge,
            guides: vec![h.guide.clone()],
            score: h.dy.abs(),
        });
    }
    for v in v_top {
        for h in h_top {
            candidates.push(Candidate {
                dx: v.dx,
                dy: h.dy,
                kind: SnapKind::Edge,
                guides: vec![v.guide.clone(), h.guide.clone()],
                score: v.dx.abs() + h.dy.abs() - TWO_EDGE_BONUS,
            });
        }
    }
    for c in corners.iter().take(MAX_TOP_CORNERS) {
        candidates.push(Candidate {
            dx: c.dx,
            dy: c.dy,
            kind: SnapKind::Corner,
            guides: c.guides.clone(),
            score: c.score,
        });
    }
    candidates.sort_by_key(|c| {
        let kind_order = match c.kind {
            SnapKind::Edge => 0,
            SnapKind::Corner => 1,
        };
        (c.score, kind_order, c.dx, c.dy)
    });

    let mut chosen: Option<Candidate> = None;
    for cand in candidates {
        let fx = target.0 + cand.dx;
        let fy = target.1 + cand.dy;
        let test_rects = shifted(&rel, fx, fy);
        if overlaps_any(&test_rects, &obstacle_rects) {
            continue;
        }
        if cand.kind == SnapKind::Edge && edges_with_moved(moving, fx, fy, others, config).is_empty() {
            continue;
        }
        chosen = Some(cand);
        break;
    }

    let mut fx = target.0;
    let mut fy = target.1;
    let mut snapped = None;
    let mut guides = Vec::new();
    if let Some(c) = chosen {
        fx = target.0 + c.dx;
        fy = target.1 + c.dy;
        snapped = Some(c.kind);
        guides = c.guides;
    }

    let mut resolved = false;
    let mut rejected = false;
    let snapped_rects = shifted(&rel, fx, fy);
    if overlaps_any(&snapped_rects, &obstacle_rects) {
        let res = resolve_overlap_position(moving, fx, fy, others);
        if res.still_overlap {
            fx = current.0;
            fy = current.1;
            snapped = None;
            guides.clear();
            rejected = true;
        } else {
            fx = res.x;
            fy = res.y;
            resolved = res.pushed;
            guides.clear();
        }
    }

    let mut all: Vec<PlacedGroup<'_>> = others.to_vec();
    all.push(PlacedGroup::new(moving, fx, fy));
    let merged_edges = compute_shared_edges(&all, config);
    let total_shared_edge_count = merged_edges.len();
    let moving_edges: Vec<SharedEdge> = merged_edges.into_iter().filter(|e| e.involves(&moving.device_id)).collect();
    let shared_edge_count = moving_edges.len();
    let detached = moving.online && shared_edge_count == 0;

    SnapResult {
        x: fx,
        y: fy,
        snapped,
        guides,
        overlap_attempted: raw_overlap,
        resolved,
        rejected,
        detached,
        shared_edge_count,
        total_shared_edge_count,
        shared_edges: moving_edges,
    }
}

impl Workspace {
    /// 把指定设备的本机屏组整体拖到目标位置，执行磁吸与严格防重叠。
    pub fn drag_device(
        &mut self,
        device_id: &DeviceId,
        target_x: i32,
        target_y: i32,
    ) -> Result<SnapResult, LayoutError> {
        let idx = self.device_index(device_id).ok_or(LayoutError::UnknownDevice(*device_id))?;
        if !self.slots[idx].group.online {
            return Err(LayoutError::OfflineDevice(*device_id));
        }
        let (cur_x, cur_y) = self.placement_xy(device_id).ok_or(LayoutError::MissingPlacement(*device_id))?;
        let result = {
            let moving = &self.slots[idx].group;
            let others: Vec<PlacedGroup<'_>> = self
                .slots
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != idx)
                .filter_map(|(_, slot)| {
                    let (x, y) = self.placement_xy(&slot.group.device_id)?;
                    Some(PlacedGroup::new(&slot.group, x, y))
                })
                .collect();
            snap_and_resolve(moving, (cur_x, cur_y), (target_x, target_y), &others, &self.config)
        };
        self.set_placement_xy(device_id, result.x, result.y);
        self.record_anchor(idx, result.x, result.y);
        Ok(result)
    }
}
