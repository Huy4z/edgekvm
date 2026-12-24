//! 鼠标所在屏与焦点屏幕的正交路由状态。

use kvm_event::InputEvent;
use kvm_proto::ScreenId;

/// 焦点屏幕的切换方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusMode {
    /// 默认：鼠标跨共享边只切换鼠标所在屏，点击后才切换焦点屏幕。
    Click,
    /// 焦点屏幕跟随鼠标所在屏一起切换。
    Follow,
}

/// 跨屏路由状态：鼠标所在屏与焦点屏幕各自独立。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingState {
    /// 鼠标所在屏。
    pub pointer_screen: ScreenId,
    /// 鼠标在逻辑坐标系中的位置。
    pub pointer_xy: (i32, i32),
    /// 焦点屏幕。
    pub focused_screen: ScreenId,
    pub focus_mode: FocusMode,
    /// 焦点锁定：开启后鼠标滑到共享边也不切换设备。
    pub focus_locked: bool,
    /// 边缘缓冲：开启后需向共享边额外推入一小段距离才跨屏。
    pub edge_buffer: bool,
    /// 快捷键直切时是否同时把鼠标移到目标屏幕中心。
    pub shortcut_move_cursor: bool,
}

impl RoutingState {
    pub fn new(initial_screen: ScreenId) -> Self {
        Self {
            pointer_screen: initial_screen.clone(),
            pointer_xy: (0, 0),
            focused_screen: initial_screen,
            focus_mode: FocusMode::Click,
            focus_locked: false,
            edge_buffer: false,
            shortcut_move_cursor: false,
        }
    }

    /// 把本地相对鼠标位移累积到鼠标所在屏的逻辑坐标上。
    pub fn apply_pointer_motion(&mut self, dx: i16, dy: i16) {
        self.pointer_xy =
            (self.pointer_xy.0.saturating_add(i32::from(dx)), self.pointer_xy.1.saturating_add(i32::from(dy)));
    }

    /// 应用一条本地输入事件中的鼠标位移（其余事件不改变坐标）。
    pub fn observe_local_event(&mut self, event: &InputEvent) {
        if let InputEvent::MouseMotion { dx, dy } = event {
            self.apply_pointer_motion(*dx, *dy);
        }
    }
}
