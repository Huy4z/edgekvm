//! `org.gnome.Mutter.DisplayConfig.GetCurrentState` 纯逻辑解析器。
//!
//! 不依赖 D-Bus 库：把 Mutter 返回的物理屏幕模式与逻辑屏幕排布折算成
//! [`DisplayGroup`]（逻辑视觉尺寸、缩放倍率、旋转与主屏标识）。

use std::fmt;

use kvm_event::DeviceId;
use kvm_layout::{DisplayGroup, Screen};
use kvm_layout::{ScreenId, ScreenKind};

/// Mutter 逻辑排布模式（`GetCurrentState` 的 `layout-mode` 属性）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MutterLayoutMode {
    /// 逻辑坐标：逻辑尺寸 = 按 transform 旋转后的物理模式尺寸 / scale。
    #[default]
    Logical,
    /// 物理坐标：逻辑尺寸 = 按 transform 旋转后的物理模式尺寸，不除以 scale。
    Physical,
}

/// 单个物理屏幕模式。
#[derive(Debug, Clone, PartialEq)]
pub struct MutterMonitorMode {
    pub id: String,
    pub width: i32,
    pub height: i32,
    pub refresh_rate: f64,
    pub preferred_scale: f64,
    pub supported_scales: Vec<f64>,
    pub is_current: bool,
    pub is_preferred: bool,
}

/// 单个物理屏幕。
#[derive(Debug, Clone, PartialEq)]
pub struct MutterMonitor {
    pub connector: String,
    pub vendor: String,
    pub product: String,
    pub serial: String,
    pub modes: Vec<MutterMonitorMode>,
    pub is_builtin: bool,
    pub display_name: Option<String>,
}

/// 单个逻辑屏幕（可能由多块物理屏克隆组成）。
#[derive(Debug, Clone, PartialEq)]
pub struct MutterLogicalMonitor {
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub transform: u32,
    pub primary: bool,
    pub connectors: Vec<String>,
}

/// `GetCurrentState` 的纯数据快照。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MutterState {
    pub serial: u32,
    pub layout_mode: MutterLayoutMode,
    pub monitors: Vec<MutterMonitor>,
    pub logical_monitors: Vec<MutterLogicalMonitor>,
}

/// 解析失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutterParseError {
    NoLogicalMonitors,
    MissingMonitor(String),
    MissingMode(String),
    InvalidScale(String),
    InvalidTransform(String, u32),
    InvalidDimensions(String),
}

impl fmt::Display for MutterParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoLogicalMonitors => write!(f, "Mutter state has no logical monitors"),
            Self::MissingMonitor(c) => write!(f, "logical monitor references unknown connector {c}"),
            Self::MissingMode(c) => write!(f, "monitor {c} has no usable mode"),
            Self::InvalidScale(c) => write!(f, "monitor {c} has invalid scale"),
            Self::InvalidTransform(c, t) => write!(f, "monitor {c} has invalid transform {t}"),
            Self::InvalidDimensions(c) => write!(f, "monitor {c} has invalid mode dimensions"),
        }
    }
}

impl std::error::Error for MutterParseError {}

/// transform 值是否会交换宽高（Wayland `wl_output.transform` 语义）。
pub const fn transform_swaps_axes(transform: u32) -> bool {
    matches!(transform, 1 | 3 | 5 | 7)
}

/// 把 Mutter `GetCurrentState` 快照折算为逻辑坐标的 [`DisplayGroup`]。
pub fn logical_monitors_to_display_group(
    state: &MutterState,
    device_id: DeviceId,
    display_rev: u64,
) -> Result<DisplayGroup, MutterParseError> {
    if state.logical_monitors.is_empty() {
        return Err(MutterParseError::NoLogicalMonitors);
    }
    let screen_count = state.logical_monitors.len();
    let mut screens = Vec::with_capacity(screen_count);
    let mut primary: Option<ScreenId> = None;

    for lm in &state.logical_monitors {
        let connector = lm.connectors.first().ok_or_else(|| MutterParseError::MissingMonitor("<empty>".into()))?;
        if lm.transform > 7 {
            return Err(MutterParseError::InvalidTransform(connector.clone(), lm.transform));
        }
        let monitor = state
            .monitors
            .iter()
            .find(|m| &m.connector == connector)
            .ok_or_else(|| MutterParseError::MissingMonitor(connector.clone()))?;
        let mode = select_mode(monitor).ok_or_else(|| MutterParseError::MissingMode(connector.clone()))?;
        if mode.width <= 0 || mode.height <= 0 {
            return Err(MutterParseError::InvalidDimensions(connector.clone()));
        }
        if !lm.scale.is_finite() || lm.scale <= 0.0 {
            return Err(MutterParseError::InvalidScale(connector.clone()));
        }

        let (mut phys_w, mut phys_h) = (mode.width, mode.height);
        if transform_swaps_axes(lm.transform) {
            std::mem::swap(&mut phys_w, &mut phys_h);
        }
        let (w, h) = match state.layout_mode {
            MutterLayoutMode::Logical => {
                ((phys_w as f64 / lm.scale).round() as i32, (phys_h as f64 / lm.scale).round() as i32)
            }
            MutterLayoutMode::Physical => (phys_w, phys_h),
        };
        if w <= 0 || h <= 0 {
            return Err(MutterParseError::InvalidDimensions(connector.clone()));
        }

        let id = ScreenId::from(connector.clone());
        if lm.primary {
            primary = Some(id.clone());
        }
        let kind = if screen_count == 1 {
            ScreenKind::Single
        } else if monitor.is_builtin || ["eDP", "LVDS", "DSI"].iter().any(|prefix| connector.starts_with(prefix)) {
            ScreenKind::Internal
        } else {
            ScreenKind::External
        };
        let scale_milli = (lm.scale * 1000.0).round().clamp(1.0, u32::MAX as f64) as u32;
        screens.push(Screen { id, x: lm.x, y: lm.y, w, h, scale_milli, kind });
    }

    let primary = primary.unwrap_or_else(|| screens[0].id.clone());
    let mut group = DisplayGroup::new(device_id, primary, screens);
    group.display_rev = display_rev;
    Ok(group)
}

fn select_mode(monitor: &MutterMonitor) -> Option<&MutterMonitorMode> {
    monitor
        .modes
        .iter()
        .find(|m| m.is_current)
        .or_else(|| monitor.modes.iter().find(|m| m.is_preferred))
        .or_else(|| monitor.modes.first())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(id: &str, w: i32, h: i32, current: bool, preferred: bool) -> MutterMonitorMode {
        MutterMonitorMode {
            id: id.into(),
            width: w,
            height: h,
            refresh_rate: 60.0,
            preferred_scale: 1.0,
            supported_scales: vec![1.0],
            is_current: current,
            is_preferred: preferred,
        }
    }

    fn monitor(connector: &str, modes: Vec<MutterMonitorMode>, builtin: bool) -> MutterMonitor {
        MutterMonitor {
            connector: connector.into(),
            vendor: "Vendor".into(),
            product: "Panel".into(),
            serial: "0".into(),
            modes,
            is_builtin: builtin,
            display_name: Some(format!("Display {connector}")),
        }
    }

    fn logical(x: i32, y: i32, scale: f64, transform: u32, primary: bool, connectors: &[&str]) -> MutterLogicalMonitor {
        MutterLogicalMonitor {
            x,
            y,
            scale,
            transform,
            primary,
            connectors: connectors.iter().map(|c| (*c).to_string()).collect(),
        }
    }

    #[test]
    fn parses_4k_150_percent_plus_rotated_portrait_into_logical_group() {
        let state = MutterState {
            serial: 42,
            layout_mode: MutterLayoutMode::Logical,
            monitors: vec![
                monitor(
                    "eDP-1",
                    vec![mode("pref", 3840, 2400, false, true), mode("current", 3840, 2160, true, false)],
                    true,
                ),
                monitor("DP-1", vec![mode("fhd", 1920, 1080, true, true)], false),
            ],
            logical_monitors: vec![logical(0, 0, 1.5, 0, true, &["eDP-1"]), logical(2560, 0, 1.0, 1, false, &["DP-1"])],
        };
        let group = logical_monitors_to_display_group(&state, DeviceId([9; 32]), 7).unwrap();
        assert_eq!(group.device_id, DeviceId([9; 32]));
        assert_eq!(group.display_rev, 7);
        assert!(group.online);
        assert_eq!(group.primary, ScreenId::from("eDP-1"));
        assert_eq!(group.screens.len(), 2);

        let edp = group.screen(&ScreenId::from("eDP-1")).unwrap();
        assert_eq!((edp.x, edp.y, edp.w, edp.h), (0, 0, 2560, 1440));
        assert_eq!(edp.scale_milli, 1500);
        assert_eq!(edp.kind, ScreenKind::Internal);

        let dp = group.screen(&ScreenId::from("DP-1")).unwrap();
        assert_eq!((dp.x, dp.y, dp.w, dp.h), (2560, 0, 1080, 1920));
        assert_eq!(dp.scale_milli, 1000);
        assert_eq!(dp.kind, ScreenKind::External);
    }

    #[test]
    fn parses_fractional_125_and_270_rotation_with_negative_offsets() {
        let state = MutterState {
            serial: 9,
            layout_mode: MutterLayoutMode::Logical,
            monitors: vec![
                monitor("HDMI-1", vec![mode("4k", 3840, 2160, true, true)], false),
                monitor("DP-2", vec![mode("fhd", 1920, 1080, true, true)], false),
            ],
            logical_monitors: vec![
                logical(0, 0, 1.25, 2, false, &["HDMI-1"]),
                logical(-1080, 0, 1.0, 3, true, &["DP-2"]),
            ],
        };
        let group = logical_monitors_to_display_group(&state, DeviceId([2; 32]), 1).unwrap();
        // 3840x2160 @125% = 3072x1728；180° 不交换宽高。
        let hdmi = group.screen(&ScreenId::from("HDMI-1")).unwrap();
        assert_eq!((hdmi.x, hdmi.y, hdmi.w, hdmi.h), (0, 0, 3072, 1728));
        assert_eq!(hdmi.scale_milli, 1250);
        // 1920x1080 旋转 270° = 1080x1920，主屏在负坐标保持原样。
        let dp = group.screen(&ScreenId::from("DP-2")).unwrap();
        assert_eq!((dp.x, dp.y, dp.w, dp.h), (-1080, 0, 1080, 1920));
        assert_eq!(group.primary, ScreenId::from("DP-2"));
    }

    #[test]
    fn supports_inverted_t_primary_fallback_and_prefers_current_mode() {
        let state = MutterState {
            serial: 1,
            layout_mode: MutterLayoutMode::Logical,
            monitors: vec![
                monitor(
                    "eDP-1",
                    vec![mode("big", 2560, 1600, false, true), mode("panel", 1920, 1200, true, false)],
                    true,
                ),
                monitor("DP-1", vec![mode("ext", 1920, 1080, true, true)], false),
            ],
            logical_monitors: vec![
                logical(0, 120, 1.0, 0, false, &["eDP-1"]),
                logical(384, 0, 1.0, 0, false, &["DP-1"]),
            ],
        };
        let group = logical_monitors_to_display_group(&state, DeviceId([3; 32]), 0).unwrap();
        // 没有 primary 标记时退回第一块逻辑屏。
        assert_eq!(group.primary, ScreenId::from("eDP-1"));
        // is_current 优先于 is_preferred。
        let edp = group.screen(&ScreenId::from("eDP-1")).unwrap();
        assert_eq!((edp.w, edp.h), (1920, 1200));
        let dp = group.screen(&ScreenId::from("DP-1")).unwrap();
        assert_eq!((dp.x, dp.y, dp.w, dp.h), (384, 0, 1920, 1080));
        assert_eq!(dp.kind, ScreenKind::External);
    }

    #[test]
    fn physical_layout_mode_keeps_physical_dimensions_and_single_screen_kind() {
        let state = MutterState {
            serial: 2,
            layout_mode: MutterLayoutMode::Physical,
            monitors: vec![monitor("HDMI-1", vec![mode("4k", 3840, 2160, true, true)], false)],
            logical_monitors: vec![logical(0, 0, 1.5, 0, true, &["HDMI-1"])],
        };
        let group = logical_monitors_to_display_group(&state, DeviceId([4; 32]), 0).unwrap();
        let scr = &group.screens[0];
        assert_eq!((scr.w, scr.h), (3840, 2160));
        assert_eq!(scr.scale_milli, 1500);
        assert_eq!(scr.kind, ScreenKind::Single);
    }

    #[test]
    fn fallback_mode_selection_and_transform_validation() {
        let state = MutterState {
            serial: 3,
            layout_mode: MutterLayoutMode::Logical,
            monitors: vec![monitor(
                "DP-1",
                vec![mode("preferred", 1920, 1080, false, true), mode("other", 1280, 720, false, false)],
                false,
            )],
            logical_monitors: vec![logical(0, 0, 1.0, 5, true, &["DP-1"])],
        };
        let group = logical_monitors_to_display_group(&state, DeviceId([5; 32]), 0).unwrap();
        // 无 current 标记时选 preferred；transform=5（90° 翻转）交换宽高。
        assert_eq!((group.screens[0].w, group.screens[0].h), (1080, 1920));

        let mut bad = state.clone();
        bad.logical_monitors[0].transform = 9;
        assert_eq!(
            logical_monitors_to_display_group(&bad, DeviceId([5; 32]), 0),
            Err(MutterParseError::InvalidTransform("DP-1".into(), 9))
        );

        let mut empty = state.clone();
        empty.logical_monitors.clear();
        assert_eq!(
            logical_monitors_to_display_group(&empty, DeviceId([5; 32]), 0),
            Err(MutterParseError::NoLogicalMonitors)
        );

        let mut missing = state.clone();
        missing.monitors.clear();
        assert_eq!(
            logical_monitors_to_display_group(&missing, DeviceId([5; 32]), 0),
            Err(MutterParseError::MissingMonitor("DP-1".into()))
        );
    }

    #[test]
    fn transform_swaps_axes_helper_matches_wayland_values() {
        assert!(!transform_swaps_axes(0));
        assert!(transform_swaps_axes(1));
        assert!(!transform_swaps_axes(2));
        assert!(transform_swaps_axes(3));
        assert!(!transform_swaps_axes(4));
        assert!(transform_swaps_axes(5));
        assert!(!transform_swaps_axes(6));
        assert!(transform_swaps_axes(7));
    }
}
