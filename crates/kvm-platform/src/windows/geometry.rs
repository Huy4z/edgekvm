//! Windows 物理像素 / PMv2 逻辑坐标换算、外轮廓边缘命中与全虚拟桌面绝对坐标归一化。

use std::time::{Duration, Instant};

use kvm_event::DeviceId;
use kvm_layout::{DisplayGroup, Rect, Screen};
use kvm_layout::{EdgeSide, ScreenId, ScreenKind};

use crate::EdgePortalSegment;

/// 非抓取状态下 `WM_MOUSEMOVE` 上报 `LocalActivity` 的最小节流间隔，避免本机正常移动鼠标时事件泛滥。
pub const DEFAULT_LOCAL_ACTIVITY_THROTTLE: Duration = Duration::from_millis(100);

/// 轻量时间节流器：用于限制 `WM_MOUSEMOVE` 触发 `LocalActivity` 的频率。
#[derive(Debug, Clone)]
pub struct LocalActivityThrottle {
    min_interval: Duration,
    last_emitted: Option<Instant>,
}

impl LocalActivityThrottle {
    pub const fn new(min_interval: Duration) -> Self {
        Self { min_interval, last_emitted: None }
    }

    pub fn should_emit(&mut self, now: Instant) -> bool {
        let allow = self.last_emitted.is_none_or(|prev| now.saturating_duration_since(prev) >= self.min_interval);
        if allow {
            self.last_emitted = Some(now);
        }
        allow
    }

    pub fn reset(&mut self) {
        self.last_emitted = None;
    }
}

impl Default for LocalActivityThrottle {
    fn default() -> Self {
        Self::new(DEFAULT_LOCAL_ACTIVITY_THROTTLE)
    }
}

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

/// 把逻辑坐标系下的共享边线段转换为 PMv2 物理像素坐标，供 `WH_MOUSE_LL` 直接与 `MSLLHOOKSTRUCT.pt` 比对。
///
/// - 左/上边映射到物理屏的 `phys.x` / `phys.y`；
/// - 右/下边映射到物理屏的 `phys.right() - 1` / `phys.bottom() - 1`（最外侧像素），
///   这样光标停在屏内最边缘点击滚动条不会误触，向外推 1 像素（`to.0 > right - 1`）即精准触发。
pub fn logical_edge_portals_to_physical(
    screens: &[PhysicalScreen],
    segments: &[EdgePortalSegment],
) -> Vec<EdgePortalSegment> {
    let Some(group) = build_display_group(DeviceId::default(), screens, 0) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(segments.len());
    for seg in segments {
        let Some(phys) = screens.iter().find(|s| s.id == seg.screen_id) else {
            continue;
        };
        let Some(logical) = group.screen(&seg.screen_id) else {
            continue;
        };
        let mapped = match seg.side {
            EdgeSide::Left | EdgeSide::Right => {
                let px = if seg.side == EdgeSide::Left { phys.x } else { phys.right().saturating_sub(1) };
                let (py1, py2) = map_span(seg.y1, seg.y2, logical.y, logical.h, phys.y, phys.h);
                if py2 <= py1 {
                    continue;
                }
                EdgePortalSegment {
                    edge_id: seg.edge_id.clone(),
                    screen_id: seg.screen_id.clone(),
                    side: seg.side,
                    x1: px,
                    y1: py1,
                    x2: px,
                    y2: py2,
                }
            }
            EdgeSide::Top | EdgeSide::Bottom => {
                let py = if seg.side == EdgeSide::Top { phys.y } else { phys.bottom().saturating_sub(1) };
                let (px1, px2) = map_span(seg.x1, seg.x2, logical.x, logical.w, phys.x, phys.w);
                if px2 <= px1 {
                    continue;
                }
                EdgePortalSegment {
                    edge_id: seg.edge_id.clone(),
                    screen_id: seg.screen_id.clone(),
                    side: seg.side,
                    x1: px1,
                    y1: py,
                    x2: px2,
                    y2: py,
                }
            }
        };
        out.push(mapped);
    }
    out
}

fn map_span(s1: i32, s2: i32, log_origin: i32, log_len: i32, phys_origin: i32, phys_len: i32) -> (i32, i32) {
    let (lo, hi) = (s1.min(s2), s1.max(s2));
    let denom = log_len.max(1) as f64;
    let t1 = ((lo - log_origin) as f64 / denom).clamp(0.0, 1.0);
    let t2 = ((hi - log_origin) as f64 / denom).clamp(0.0, 1.0);
    let p1 = phys_origin + (t1 * phys_len as f64).round() as i32;
    let p2 = phys_origin + (t2 * phys_len as f64).round() as i32;
    (p1.clamp(phys_origin, phys_origin + phys_len), p2.clamp(phys_origin, phys_origin + phys_len))
}

pub fn detect_outer_contour_edge_crossing(
    portals: &[EdgePortalSegment],
    from: (i32, i32),
    to: (i32, i32),
) -> Option<EdgeCrossingHit> {
    let mut best: Option<(i32, EdgeCrossingHit)> = None;
    for portal in portals {
        let vertical = portal.x1 == portal.x2;
        let horizontal = portal.y1 == portal.y2;
        if vertical == horizontal {
            continue;
        }
        let (crossed, norm_pos_milli, length) = if vertical {
            let pos = portal.x1;
            let crossed = match portal.side {
                EdgeSide::Right => from.0 <= pos && to.0 > pos,
                EdgeSide::Left => from.0 >= pos && to.0 < pos,
                _ => false,
            };
            if !crossed || to.0 == from.0 {
                continue;
            }
            let fraction = (pos - from.0) as f64 / (to.0 - from.0) as f64;
            let y_cross = from.1 as f64 + (to.1 - from.1) as f64 * fraction;
            let (lo, hi) = (portal.y1.min(portal.y2), portal.y1.max(portal.y2));
            if y_cross < lo as f64 || y_cross > hi as f64 || hi <= lo {
                continue;
            }
            let t = ((y_cross - lo as f64) / (hi - lo) as f64).clamp(0.0, 1.0);
            (true, (t * 1000.0).round() as u16, hi - lo)
        } else {
            let pos = portal.y1;
            let crossed = match portal.side {
                EdgeSide::Bottom => from.1 <= pos && to.1 > pos,
                EdgeSide::Top => from.1 >= pos && to.1 < pos,
                _ => false,
            };
            if !crossed || to.1 == from.1 {
                continue;
            }
            let fraction = (pos - from.1) as f64 / (to.1 - from.1) as f64;
            let x_cross = from.0 as f64 + (to.0 - from.0) as f64 * fraction;
            let (lo, hi) = (portal.x1.min(portal.x2), portal.x1.max(portal.x2));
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
                    edge_id: portal.edge_id.clone(),
                    screen_id: portal.screen_id.clone(),
                    side: portal.side,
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
#[path = "geometry_tests.rs"]
mod tests;
