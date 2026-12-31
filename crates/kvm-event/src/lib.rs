//! 统一输入事件定义。
//!
//! 线缆上和各模块之间只流通这里定义的事件，键码一律使用 Linux evdev 键码（u16），
//! 这样 Linux 端零转换，将来 Windows 端只需做一次扫描码查表。
//! 本 crate 不依赖任何操作系统接口，可在任意平台测试。

#![forbid(unsafe_code)]

pub mod device;
pub mod keycode;

pub use device::{DeviceId, OsKind};

/// 滚轮方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScrollAxis {
    Vertical,
    Horizontal,
}

/// 一个已经规范化的输入事件。
///
/// 鼠标移动用相对位移（和内核 evdev 一致），不携带屏幕坐标。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputEvent {
    MouseMotion {
        dx: i16,
        dy: i16,
    },
    /// `button` 为 evdev 按钮码，例如 `BTN_LEFT = 0x110`。
    MouseButton {
        button: u16,
        pressed: bool,
    },
    /// `value` 以“滚轮格”为单位，正数向上/向右。
    MouseScroll {
        axis: ScrollAxis,
        value: i16,
    },
    /// `code` 为 evdev 键码，例如 `KEY_A = 30`。不传自动连发（由接收端系统自己处理）。
    Key {
        code: u16,
        pressed: bool,
    },
}

impl InputEvent {
    /// 是否是“按下/抬起”类事件（需要防卡键守卫跟踪）。
    pub fn press_state(&self) -> Option<(PressKind, u16, bool)> {
        match *self {
            InputEvent::Key { code, pressed } => Some((PressKind::Key, code, pressed)),
            InputEvent::MouseButton { button, pressed } => Some((PressKind::Button, button, pressed)),
            _ => None,
        }
    }
}

/// 区分键盘按键与鼠标按钮（注入时要走不同的虚拟设备）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PressKind {
    Key,
    Button,
}
