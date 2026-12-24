//! 本机屏组：单台设备从操作系统读取到的全部物理屏幕，作为不可拆改的刚体。

use kvm_proto::{DeviceId, ScreenId, ScreenKind, WireDisplayGroup, WireScreen};

/// 一块物理屏幕的逻辑视觉矩形与缩放倍率。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    pub id: ScreenId,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// 缩放倍率 × 1000（例如 1500 表示 150%）。
    pub scale_milli: u32,
    pub kind: ScreenKind,
}

impl From<WireScreen> for Screen {
    fn from(s: WireScreen) -> Self {
        Self { id: s.id, x: s.x, y: s.y, w: s.w, h: s.h, scale_milli: s.scale_milli, kind: s.kind }
    }
}

impl From<Screen> for WireScreen {
    fn from(s: Screen) -> Self {
        Self { id: s.id, x: s.x, y: s.y, w: s.w, h: s.h, scale_milli: s.scale_milli, kind: s.kind }
    }
}

/// 单台设备的本机屏组。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayGroup {
    pub device_id: DeviceId,
    pub display_rev: u64,
    pub online: bool,
    pub primary: ScreenId,
    pub screens: Vec<Screen>,
}

impl From<WireDisplayGroup> for DisplayGroup {
    fn from(g: WireDisplayGroup) -> Self {
        Self {
            device_id: g.device_id,
            display_rev: g.display_rev,
            online: g.online,
            primary: g.primary,
            screens: g.screens.into_iter().map(Screen::from).collect(),
        }
    }
}

impl From<DisplayGroup> for WireDisplayGroup {
    fn from(g: DisplayGroup) -> Self {
        Self {
            device_id: g.device_id,
            display_rev: g.display_rev,
            online: g.online,
            primary: g.primary,
            screens: g.screens.into_iter().map(WireScreen::from).collect(),
        }
    }
}
