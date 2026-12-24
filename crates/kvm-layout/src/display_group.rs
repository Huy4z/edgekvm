//! 本机屏组：单台设备从操作系统读取到的全部物理屏幕，作为不可拆改的刚体。

use kvm_proto::{DeviceId, ScreenId, ScreenKind, WireDisplayGroup, WireScreen};

/// 逻辑坐标系下的轴对齐矩形。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn right(&self) -> i32 {
        self.x + self.w
    }

    pub const fn bottom(&self) -> i32 {
        self.y + self.h
    }

    /// 两矩形水平方向的重合宽度（可能为负）。
    pub const fn overlap_width(&self, other: &Rect) -> i32 {
        let right = if self.right() < other.right() { self.right() } else { other.right() };
        let left = if self.x > other.x { self.x } else { other.x };
        right - left
    }

    /// 两矩形垂直方向的重合高度（可能为负）。
    pub const fn overlap_height(&self, other: &Rect) -> i32 {
        let bottom = if self.bottom() < other.bottom() { self.bottom() } else { other.bottom() };
        let top = if self.y > other.y { self.y } else { other.y };
        bottom - top
    }

    /// 是否具有正面积重叠；仅相切（面积为 0）不算重叠。
    pub const fn overlaps(&self, other: &Rect) -> bool {
        self.overlap_width(other) > 0 && self.overlap_height(other) > 0
    }

    pub const fn area(&self) -> i64 {
        self.w as i64 * self.h as i64
    }

    pub const fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px <= self.right() && py >= self.y && py <= self.bottom()
    }

    /// 合并两个矩形为最小外接包围盒。
    pub fn union(&self, other: &Rect) -> Rect {
        let x1 = self.x.min(other.x);
        let y1 = self.y.min(other.y);
        let x2 = self.right().max(other.right());
        let y2 = self.bottom().max(other.bottom());
        Rect::new(x1, y1, x2 - x1, y2 - y1)
    }
}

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

/// 屏幕定义的别名，对齐规格中的 `ScreenDef` 命名。
pub type ScreenDef = Screen;

impl Screen {
    pub fn scale(&self) -> f32 {
        self.scale_milli as f32 / 1000.0
    }

    /// 屏幕在给定本机屏组原点下的世界逻辑矩形。
    pub const fn world_rect(&self, origin_x: i32, origin_y: i32) -> Rect {
        Rect::new(origin_x + self.x, origin_y + self.y, self.w, self.h)
    }

    /// 屏幕世界矩形的统一字段视图。
    pub fn world_screen(&self, device_id: DeviceId, origin_x: i32, origin_y: i32) -> WorldScreen {
        WorldScreen {
            device_id,
            screen_id: self.id.clone(),
            x: origin_x + self.x,
            y: origin_y + self.y,
            w: self.w,
            h: self.h,
            scale_milli: self.scale_milli,
            kind: self.kind,
        }
    }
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

/// 世界坐标下的一块屏幕矩形。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldScreen {
    pub device_id: DeviceId,
    pub screen_id: ScreenId,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub scale_milli: u32,
    pub kind: ScreenKind,
}

impl WorldScreen {
    pub const fn rect(&self) -> Rect {
        Rect::new(self.x, self.y, self.w, self.h)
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

impl DisplayGroup {
    pub fn new(device_id: DeviceId, primary: ScreenId, screens: Vec<Screen>) -> Self {
        Self { device_id, display_rev: 0, online: true, primary, screens }
    }

    pub fn screen(&self, screen_id: &ScreenId) -> Option<&Screen> {
        self.screens.iter().find(|s| &s.id == screen_id)
    }

    /// 主屏幕，若主屏已不在列表中则退回第一块屏幕。
    pub fn primary_screen(&self) -> Option<&Screen> {
        self.screen(&self.primary).or_else(|| self.screens.first())
    }

    /// 所有屏幕在本机屏组局部坐标下的并集包围盒。
    pub fn local_bounds(&self) -> Option<Rect> {
        self.screens_bounds(0, 0)
    }

    /// 所有屏幕在世界坐标下的并集包围盒。
    pub fn world_bounds(&self, origin_x: i32, origin_y: i32) -> Option<Rect> {
        self.screens_bounds(origin_x, origin_y)
    }

    fn screens_bounds(&self, origin_x: i32, origin_y: i32) -> Option<Rect> {
        let mut iter = self.screens.iter();
        let first = iter.next()?;
        let mut bounds = first.world_rect(origin_x, origin_y);
        for screen in iter {
            bounds = bounds.union(&screen.world_rect(origin_x, origin_y));
        }
        Some(bounds)
    }

    /// 刚体整体移动到 `(origin_x, origin_y)` 后的世界屏幕矩形列表。
    pub fn world_screens(&self, origin_x: i32, origin_y: i32) -> Vec<WorldScreen> {
        self.screens.iter().map(|s| s.world_screen(self.device_id, origin_x, origin_y)).collect()
    }

    /// 屏幕组合签名：按屏幕标识与逻辑尺寸/位置/缩放排序拼接，用于拔插记忆。
    pub fn combo_signature(&self) -> String {
        let mut parts: Vec<String> = self
            .screens
            .iter()
            .map(|s| format!("{}:{}x{}@{},{}*{}/{}", s.id, s.w, s.h, s.x, s.y, s.scale_milli, s.kind.to_wire()))
            .collect();
        parts.sort();
        parts.join("+")
    }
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
