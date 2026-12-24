//! Windows 物理像素 / PMv2 逻辑坐标换算、外轮廓边缘命中与全虚拟桌面绝对坐标归一化。

use kvm_layout::{DisplayGroup, Rect, Screen};
use kvm_proto::{DeviceId, EdgeSide, ScreenId, ScreenKind};

use crate::BarrierSegment;

pub const REFERENCE_DPI: u32 = 96;
pub const MIN_INWARD_OFFSET_PX: i32 = 1;
pub const ANTI_BOUNCE_INWARD_PX: i32 = 2;
pub const VIRTUAL_DESKTOP_MAX_COORD: i32 = 65535;

/// 一块屏幕的物理像素矩形与有效 DPI（`GetDpiForMonitor`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalScreen {
    pub id: ScreenId,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub dpi: u32,
    pub primary: bool,
}

impl PhysicalScreen {
    pub const fn right(&self) -> i32 {
        self.x + self.w
    }

    pub const fn bottom(&self) -> i32 {
        self.y + self.h
    }

    /// 缩放倍率 × 1000（96 DPI = 1000，144 DPI = 1500）。
    pub const fn scale_milli(&self) -> u32 {
        ((self.dpi as u64 * 1000 + 48) / 96) as u32
    }
}

/// 整个 Windows 虚拟桌面的物理像素范围，允许负原点。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDesktop {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// 物理外轮廓边缘命中结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeCrossingHit {
    pub edge_id: String,
    pub screen_id: ScreenId,
    pub side: EdgeSide,
    pub norm_pos_milli: u16,
}

fn scale_from_physical(value: i32, dpi: u32) -> i32 {
    let dpi = dpi.max(1) as i64;
    ((value as i64 * REFERENCE_DPI as i64 + dpi / 2) / dpi) as i32
}

fn scale_to_physical(value: i32, dpi: u32) -> i32 {
    let dpi = dpi.max(1) as i64;
    ((value as i64 * dpi + REFERENCE_DPI as i64 / 2) / REFERENCE_DPI as i64) as i32
}

pub fn physical_to_logical_size(w: i32, h: i32, dpi: u32) -> (i32, i32) {
    (scale_from_physical(w, dpi).max(1), scale_from_physical(h, dpi).max(1))
}

fn logical_size(screen: &PhysicalScreen) -> (i32, i32) {
    physical_to_logical_size(screen.w, screen.h, screen.dpi)
}

fn logical_rects(screens: &[PhysicalScreen], primary_idx: usize) -> Vec<Rect> {
    let mut placed: Vec<Option<Rect>> = vec![None; screens.len()];
    let primary = &screens[primary_idx];
    let (pw, ph) = logical_size(primary);
    placed[primary_idx] = Some(Rect::new(0, 0, pw, ph));

    loop {
        let mut progressed = false;
        for i in 0..screens.len() {
            if placed[i].is_some() {
                continue;
            }
            let screen = &screens[i];
            let (lw, lh) = logical_size(screen);
            let mut chosen = None;
            for j in 0..screens.len() {
                if i == j {
                    continue;
                }
                let Some(anchor) = placed[j] else { continue };
                let target = &screens[j];
                let candidate = if screen.right() == target.x {
                    let y = align_y(screen, target, &anchor, lh);
                    Some(Rect::new(anchor.x - lw, y, lw, lh))
                } else if screen.x == target.right() {
                    let y = align_y(screen, target, &anchor, lh);
                    Some(Rect::new(anchor.right(), y, lw, lh))
                } else if screen.bottom() == target.y {
                    let x = align_x(screen, target, &anchor, lw);
                    Some(Rect::new(x, anchor.y - lh, lw, lh))
                } else if screen.y == target.bottom() {
                    let x = align_x(screen, target, &anchor, lw);
                    Some(Rect::new(x, anchor.bottom(), lw, lh))
                } else {
                    None
                };
                if let Some(candidate) = candidate {
                    chosen = Some(candidate);
                    break;
                }
            }
            if let Some(rect) = chosen {
                placed[i] = Some(rect);
                progressed = true;
            }
        }
        if placed.iter().all(Option::is_some) {
            break;
        }
        if !progressed {
            // 与主屏物理上不相邻的屏幕退化为按主屏缩放比例定位，避免死循环。
            let anchor = placed[primary_idx].unwrap_or(Rect::new(0, 0, pw, ph));
            for (i, screen) in screens.iter().enumerate() {
                if placed[i].is_none() {
                    let (lw, lh) = logical_size(screen);
                    let x = anchor.x + (screen.x - primary.x) * REFERENCE_DPI as i32 / primary.dpi.max(1) as i32;
                    let y = anchor.y + (screen.y - primary.y) * REFERENCE_DPI as i32 / primary.dpi.max(1) as i32;
                    placed[i] = Some(Rect::new(x, y, lw, lh));
                }
            }
            break;
        }
    }
    placed.into_iter().flatten().collect()
}

fn align_y(screen: &PhysicalScreen, target: &PhysicalScreen, anchor: &Rect, lh: i32) -> i32 {
    if screen.y == target.y {
        anchor.y
    } else if screen.bottom() == target.bottom() {
        anchor.bottom() - lh
    } else if screen.y * 2 + screen.h == target.y * 2 + target.h {
        anchor.y + (anchor.h - lh) / 2
    } else {
        anchor.y + (screen.y - target.y) * anchor.h / target.h.max(1)
    }
}

fn align_x(screen: &PhysicalScreen, target: &PhysicalScreen, anchor: &Rect, lw: i32) -> i32 {
    if screen.x == target.x {
        anchor.x
    } else if screen.right() == target.right() {
        anchor.right() - lw
    } else if screen.x * 2 + screen.w == target.x * 2 + target.w {
        anchor.x + (anchor.w - lw) / 2
    } else {
        anchor.x + (screen.x - target.x) * anchor.w / target.w.max(1)
    }
}

pub fn physical_to_logical_rect(screen: &PhysicalScreen, primary: &PhysicalScreen) -> Rect {
    if screen == primary {
        let (pw, ph) = logical_size(primary);
        return Rect::new(0, 0, pw, ph);
    }
    let pair = [primary.clone(), screen.clone()];
    logical_rects(&pair, 0).into_iter().nth(1).unwrap_or_else(|| {
        let (lw, lh) = logical_size(screen);
        Rect::new(0, 0, lw, lh)
    })
}

pub fn logical_to_physical_local(screen: &PhysicalScreen, logical_x: i32, logical_y: i32) -> (i32, i32) {
    let px = scale_to_physical(logical_x.max(0), screen.dpi).clamp(0, screen.w.saturating_sub(1));
    let py = scale_to_physical(logical_y.max(0), screen.dpi).clamp(0, screen.h.saturating_sub(1));
    (px, py)
}

pub fn logical_to_physical_point(screen: &PhysicalScreen, logical_x: i32, logical_y: i32) -> (i32, i32) {
    let (px, py) = logical_to_physical_local(screen, logical_x, logical_y);
    (screen.x + px, screen.y + py)
}

pub fn build_display_group(device_id: DeviceId, screens: &[PhysicalScreen], display_rev: u64) -> Option<DisplayGroup> {
    let primary_idx = screens.iter().position(|s| s.primary).unwrap_or(0);
    if screens.is_empty() {
        return None;
    }
    let primary = screens[primary_idx].id.clone();
    let rects = logical_rects(screens, primary_idx);
    let single = screens.len() == 1;
    let out_screens = screens
        .iter()
        .zip(rects)
        .map(|(physical, rect)| Screen {
            id: physical.id.clone(),
            x: rect.x,
            y: rect.y,
            w: rect.w,
            h: rect.h,
            scale_milli: physical.scale_milli(),
            kind: if single {
                ScreenKind::Single
            } else if physical.primary {
                ScreenKind::Internal
            } else {
                ScreenKind::External
            },
        })
        .collect();
    Some(DisplayGroup { device_id, display_rev, online: true, primary, screens: out_screens })
}

pub fn detect_outer_contour_edge_crossing(
    barriers: &[BarrierSegment],
    from: (i32, i32),
    to: (i32, i32),
) -> Option<EdgeCrossingHit> {
    let mut best: Option<(i32, EdgeCrossingHit)> = None;
    for barrier in barriers {
        let vertical = barrier.x1 == barrier.x2;
        let horizontal = barrier.y1 == barrier.y2;
        if vertical == horizontal {
            continue;
        }
        let (crossed, norm_pos_milli, length) = if vertical {
            let pos = barrier.x1;
            let crossed = match barrier.side {
                EdgeSide::Right => from.0 <= pos && to.0 > pos,
                EdgeSide::Left => from.0 >= pos && to.0 < pos,
                _ => false,
            };
            if !crossed || to.0 == from.0 {
                continue;
            }
            let fraction = (pos - from.0) as f64 / (to.0 - from.0) as f64;
            let y_cross = from.1 as f64 + (to.1 - from.1) as f64 * fraction;
            let (lo, hi) = (barrier.y1.min(barrier.y2), barrier.y1.max(barrier.y2));
            if y_cross < lo as f64 || y_cross > hi as f64 || hi <= lo {
                continue;
            }
            let t = ((y_cross - lo as f64) / (hi - lo) as f64).clamp(0.0, 1.0);
            (true, (t * 1000.0).round() as u16, hi - lo)
        } else {
            let pos = barrier.y1;
            let crossed = match barrier.side {
                EdgeSide::Bottom => from.1 <= pos && to.1 > pos,
                EdgeSide::Top => from.1 >= pos && to.1 < pos,
                _ => false,
            };
            if !crossed || to.1 == from.1 {
                continue;
            }
            let fraction = (pos - from.1) as f64 / (to.1 - from.1) as f64;
            let x_cross = from.0 as f64 + (to.0 - from.0) as f64 * fraction;
            let (lo, hi) = (barrier.x1.min(barrier.x2), barrier.x1.max(barrier.x2));
            if x_cross < lo as f64 || x_cross > hi as f64 || hi <= lo {
                continue;
            }
            let t = ((x_cross - lo as f64) / (hi - lo) as f64).clamp(0.0, 1.0);
            (true, (t * 1000.0).round() as u16, hi - lo)
        };
        if !crossed {
            continue;
        }
        if best.as_ref().is_none_or(|(best_len, _)| length > *best_len) {
            best = Some((
                length,
                EdgeCrossingHit {
                    edge_id: barrier.edge_id.clone(),
                    screen_id: barrier.screen_id.clone(),
                    side: barrier.side,
                    norm_pos_milli,
                },
            ));
        }
    }
    best.map(|(_, hit)| hit)
}

pub fn offset_inward_from_edge(
    screen: &PhysicalScreen,
    side: EdgeSide,
    x: i32,
    y: i32,
    requested_offset: i32,
) -> (i32, i32) {
    let max_margin = ((screen.w.min(screen.h) - 1) / 2).max(0);
    let offset = requested_offset.max(MIN_INWARD_OFFSET_PX).min(max_margin);
    let mut nx = x.clamp(screen.x, screen.right().saturating_sub(1));
    let mut ny = y.clamp(screen.y, screen.bottom().saturating_sub(1));
    match side {
        EdgeSide::Left => nx = nx.max(screen.x + offset),
        EdgeSide::Right => nx = nx.min(screen.right() - offset),
        EdgeSide::Top => ny = ny.max(screen.y + offset),
        EdgeSide::Bottom => ny = ny.min(screen.bottom() - offset),
    }
    (nx.clamp(screen.x, screen.right().saturating_sub(1)), ny.clamp(screen.y, screen.bottom().saturating_sub(1)))
}

fn normalize_axis(pos: i32, origin: i32, extent: i32) -> i32 {
    if extent <= 1 {
        return 0;
    }
    let max = extent as i64 - 1;
    let offset = (pos as i64 - origin as i64).clamp(0, max);
    let scaled = (offset * VIRTUAL_DESKTOP_MAX_COORD as i64 + max / 2) / max;
    scaled.clamp(0, VIRTUAL_DESKTOP_MAX_COORD as i64) as i32
}

pub fn virtual_desktop_absolute(desktop: &VirtualDesktop, physical_x: i32, physical_y: i32) -> (i32, i32) {
    (normalize_axis(physical_x, desktop.x, desktop.w), normalize_axis(physical_y, desktop.y, desktop.h))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_layout::outer_contour_segments;

    fn screen(id: &str, x: i32, y: i32, w: i32, h: i32, dpi: u32, primary: bool) -> PhysicalScreen {
        PhysicalScreen { id: ScreenId::from(id), x, y, w, h, dpi, primary }
    }

    #[test]
    fn converts_mixed_dpi_screens_to_logical_visual_rects() {
        let main = screen("main", 0, 0, 1920, 1080, 96, true);
        let uhd = screen("uhd", 1920, 0, 3840, 2160, 144, false);
        assert_eq!(main.scale_milli(), 1000);
        assert_eq!(uhd.scale_milli(), 1500);
        assert_eq!(physical_to_logical_rect(&main, &main), Rect::new(0, 0, 1920, 1080));
        assert_eq!(physical_to_logical_rect(&uhd, &main), Rect::new(1920, 0, 2560, 1440));

        // 主屏在右侧 150%，左侧 1080p 100% 时负坐标逻辑原点仍然正确。
        let uhd_primary = screen("uhd", 0, 0, 3840, 2160, 144, true);
        let left = screen("left", -1920, 0, 1920, 1080, 96, false);
        assert_eq!(physical_to_logical_rect(&uhd_primary, &uhd_primary), Rect::new(0, 0, 2560, 1440));
        assert_eq!(physical_to_logical_rect(&left, &uhd_primary), Rect::new(-1920, 0, 1920, 1080));
    }

    #[test]
    fn maps_logical_local_point_to_physical_pixels_with_clamping() {
        let uhd = screen("uhd", 1920, 0, 3840, 2160, 144, false);
        assert_eq!(logical_to_physical_local(&uhd, 0, 0), (0, 0));
        assert_eq!(logical_to_physical_local(&uhd, 1280, 720), (1920, 1080));
        assert_eq!(logical_to_physical_local(&uhd, 2560, 1440), (3839, 2159));
        assert_eq!(logical_to_physical_point(&uhd, 1280, 720), (3840, 1080));
    }

    #[test]
    fn builds_display_group_with_scale_and_primary_kind() {
        let main = screen("main", 0, 0, 1920, 1080, 96, true);
        let uhd = screen("uhd", 1920, 0, 3840, 2160, 144, false);
        let group = build_display_group(DeviceId([5; 32]), &[uhd, main.clone()], 7).unwrap();
        assert_eq!(group.device_id, DeviceId([5; 32]));
        assert_eq!(group.display_rev, 7);
        assert_eq!(group.primary, main.id);
        assert_eq!(group.screens.len(), 2);
        let uhd_logical = group.screen(&ScreenId::from("uhd")).unwrap();
        assert_eq!((uhd_logical.x, uhd_logical.y, uhd_logical.w, uhd_logical.h), (1920, 0, 2560, 1440));
        assert_eq!(uhd_logical.scale_milli, 1500);
        assert_eq!(uhd_logical.kind, ScreenKind::External);
        let main_logical = group.screen(&ScreenId::from("main")).unwrap();
        assert_eq!(main_logical.kind, ScreenKind::Internal);
        assert!(build_display_group(DeviceId::default(), &[], 0).is_none());
    }

    #[test]
    fn single_screen_group_uses_single_kind() {
        let solo = screen("solo", 0, 0, 1920, 1080, 96, true);
        let group = build_display_group(DeviceId([1; 32]), &[solo], 0).unwrap();
        assert_eq!(group.screens[0].kind, ScreenKind::Single);
    }

    #[test]
    fn detects_inverted_t_outer_contour_and_ignores_internal_seam() {
        let top = screen("top", 200, -100, 200, 100, 96, false);
        let bottom = screen("bottom", 0, 0, 600, 200, 96, true);
        let group = build_display_group(DeviceId([3; 32]), &[top, bottom], 1).unwrap();
        let barriers: Vec<BarrierSegment> = outer_contour_segments(&group)
            .iter()
            .enumerate()
            .map(|(idx, seg)| BarrierSegment::from_contour(format!("edge-{idx}"), seg))
            .collect();

        // 倒 T 凹槽左侧暴露的外轮廓横边：x=50 向上穿过 bottom 顶边。
        let hit = detect_outer_contour_edge_crossing(&barriers, (50, 5), (50, -5)).unwrap();
        assert_eq!(hit.screen_id, ScreenId::from("bottom"));
        assert_eq!(hit.side, EdgeSide::Top);
        assert_eq!(hit.norm_pos_milli, 250);

        // x=300 处于两块屏幕的内部接缝，外轮廓不包含该段，绝不触发边缘跨屏。
        assert!(detect_outer_contour_edge_crossing(&barriers, (300, 5), (300, -5)).is_none());

        // 向外（反向）移动不触发。
        assert!(detect_outer_contour_edge_crossing(&barriers, (50, -5), (50, 5)).is_none());
    }

    #[test]
    fn l_shape_right_edge_hit_uses_physical_coordinates() {
        let tall = screen("left", 0, 0, 60, 240, 96, true);
        let wide = screen("bottom", 60, 160, 200, 80, 96, false);
        let group = build_display_group(DeviceId([4; 32]), &[tall, wide], 1).unwrap();
        let barriers: Vec<BarrierSegment> = outer_contour_segments(&group)
            .iter()
            .enumerate()
            .map(|(idx, seg)| BarrierSegment::from_contour(format!("edge-{idx}"), seg))
            .collect();
        let hit = detect_outer_contour_edge_crossing(&barriers, (255, 200), (265, 200)).unwrap();
        assert_eq!(hit.screen_id, ScreenId::from("bottom"));
        assert_eq!(hit.side, EdgeSide::Right);
        assert_eq!(hit.norm_pos_milli, 500);
    }

    #[test]
    fn normalizes_negative_virtual_desktop_into_u16_range() {
        let vd = VirtualDesktop { x: -1920, y: -1080, w: 3840, h: 2160 };
        assert_eq!(virtual_desktop_absolute(&vd, -1920, -1080), (0, 0));
        assert_eq!(virtual_desktop_absolute(&vd, 1919, 1079), (65535, 65535));
        assert_eq!(virtual_desktop_absolute(&vd, 0, 0), (32776, 32783));
        assert_eq!(virtual_desktop_absolute(&vd, -960, -540), (16388, 16391));
        assert_eq!(virtual_desktop_absolute(&vd, -5000, 9000), (0, 65535));

        let small = VirtualDesktop { x: -100, y: -100, w: 201, h: 201 };
        assert_eq!(virtual_desktop_absolute(&small, -100, -100), (0, 0));
        assert_eq!(virtual_desktop_absolute(&small, 0, 0), (32768, 32768));
        assert_eq!(virtual_desktop_absolute(&small, 100, 100), (65535, 65535));
    }

    #[test]
    fn offsets_released_cursor_inward_against_bounce() {
        let s = screen("main", 0, 0, 1920, 1080, 96, true);
        assert_eq!(offset_inward_from_edge(&s, EdgeSide::Right, 1919, 500, ANTI_BOUNCE_INWARD_PX), (1918, 500));
        assert_eq!(offset_inward_from_edge(&s, EdgeSide::Left, 0, 500, 0), (1, 500));
        assert_eq!(offset_inward_from_edge(&s, EdgeSide::Top, 500, 0, 2), (500, 2));
        assert_eq!(offset_inward_from_edge(&s, EdgeSide::Bottom, 500, 1079, 2), (500, 1078));
        assert_eq!(offset_inward_from_edge(&s, EdgeSide::Right, 100, 9999, 2), (100, 1079));
    }
}
