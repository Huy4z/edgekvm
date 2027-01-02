//! Linux 兜底路径的纯逻辑路由：复合键鼠设备分流与底层逃生热键检测。

use std::collections::HashSet;

use kvm_event::InputEvent;
use kvm_event::keycode::{KEY_BACKSPACE, KEY_LEFTALT, KEY_LEFTCTRL};

use crate::GrabMask;

/// 输入事件所属的键鼠通道。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputModality {
    Keyboard,
    Pointer,
}

impl InputModality {
    pub const fn of(event: &InputEvent) -> Self {
        match event {
            InputEvent::Key { .. } => Self::Keyboard,
            InputEvent::MouseMotion { .. } | InputEvent::MouseButton { .. } | InputEvent::MouseScroll { .. } => {
                Self::Pointer
            }
        }
    }
}

/// 单个规范化输入事件的处理去向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteDecision {
    /// 送往上层捕获事件流（未抓取的设备仅作本地热键镜像；抓取的通道发往远端）。
    Emit,
    /// 设备整机被 `EVIOCGRAB` 抓取但该通道未抓取：通过 `uinput` 回注本机。
    ReinjectLocal,
    /// 与设备能力不匹配，丢弃。
    Drop,
}

/// 单个物理设备在给定抓取掩码下的分流方案。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeviceRoutePlan {
    /// 是否对整台设备调用 `EVIOCGRAB`。
    pub grab_device: bool,
    /// 键盘事件是否上报捕获事件流。
    pub emit_keyboard: bool,
    /// 鼠标事件是否上报捕获事件流。
    pub emit_pointer: bool,
    /// 未抓取的键盘通道是否回注本机。
    pub reinject_keyboard: bool,
    /// 未抓取的鼠标通道是否回注本机。
    pub reinject_pointer: bool,
}

impl DeviceRoutePlan {
    /// 根据设备暴露的能力（键盘/鼠标）与目标抓取掩码计算分流方案。
    ///
    /// - 只有设备具备且掩码要求的通道才会触发整机抓取；
    /// - 复合设备被整机抓取时，未抓取的通道回注本机，避免丢失本地打字或鼠标移动；
    /// - 未整机抓取的设备由系统直接处理，同时镜像事件给上层用于识别本地热键。
    pub fn for_device(is_keyboard: bool, is_mouse: bool, mask: GrabMask) -> Self {
        let grabbed_keyboard = mask.keyboard && is_keyboard;
        let grabbed_pointer = mask.pointer && is_mouse;
        let grab_device = grabbed_keyboard || grabbed_pointer;
        if !grab_device {
            Self {
                grab_device: false,
                emit_keyboard: is_keyboard,
                emit_pointer: is_mouse,
                reinject_keyboard: false,
                reinject_pointer: false,
            }
        } else {
            Self {
                grab_device: true,
                emit_keyboard: grabbed_keyboard,
                emit_pointer: grabbed_pointer,
                reinject_keyboard: is_keyboard && !grabbed_keyboard,
                reinject_pointer: is_mouse && !grabbed_pointer,
            }
        }
    }

    pub fn decide(&self, event: &InputEvent) -> RouteDecision {
        let (emit, reinject) = match InputModality::of(event) {
            InputModality::Keyboard => (self.emit_keyboard, self.reinject_keyboard),
            InputModality::Pointer => (self.emit_pointer, self.reinject_pointer),
        };
        if emit {
            RouteDecision::Emit
        } else if reinject {
            RouteDecision::ReinjectLocal
        } else {
            RouteDecision::Drop
        }
    }
}

/// 逃生热键当前按住的键集合：由 `EscapeHotkeyDetector` 提供给设备任务，
/// 用于在逃生瞬间补发抬起事件、避免按键残留在系统或远端。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EscapeHeldKeys {
    held: HashSet<u16>,
}

impl EscapeHeldKeys {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    pub fn len(&self) -> usize {
        self.held.len()
    }

    /// 记录一次按键按下/抬起；与逃生检测器共享同一套键位合法性判断。
    pub fn observe(&mut self, code: u16, pressed: bool) {
        if !EMERGENCY_KEYS.contains(&code) {
            return;
        }
        if pressed {
            self.held.insert(code);
        } else {
            self.held.remove(&code);
        }
    }

    /// 按固定顺序返回当前按住的键（`LeftCtrl`、`LeftAlt`、`Backspace`）。
    pub fn codes(&self) -> Vec<u16> {
        EMERGENCY_KEYS.iter().copied().filter(|code| self.held.contains(code)).collect()
    }

    pub fn clear(&mut self) {
        self.held.clear();
    }
}

const EMERGENCY_KEYS: [u16; 3] = [KEY_LEFTCTRL, KEY_LEFTALT, KEY_BACKSPACE];

/// 不可关闭的底层逃生热键检测器：`左Ctrl + 左Alt + 退格键`。
#[derive(Debug, Default)]
pub struct EscapeHotkeyDetector {
    held: HashSet<u16>,
}

impl EscapeHotkeyDetector {
    /// 把内部按住集合导出为 [`EscapeHeldKeys`]，便于设备任务在触发后补发抬起。
    pub fn held_keys(&self) -> EscapeHeldKeys {
        EscapeHeldKeys { held: self.held.clone() }
    }
}

impl EscapeHotkeyDetector {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一条按键按下/抬起事件；恰好在三键组合首次凑齐时返回 `true`。
    pub fn on_key(&mut self, code: u16, pressed: bool) -> bool {
        if !EMERGENCY_KEYS.contains(&code) {
            return false;
        }
        if pressed {
            let was_armed = self.is_armed();
            self.held.insert(code);
            !was_armed && self.is_armed()
        } else {
            self.held.remove(&code);
            false
        }
    }

    pub fn is_armed(&self) -> bool {
        EMERGENCY_KEYS.iter().all(|key| self.held.contains(key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_event::keycode::{BTN_LEFT, KEY_A, KEY_BACKSPACE, KEY_LEFTALT, KEY_LEFTCTRL, KEY_RIGHTALT, KEY_RIGHTCTRL};
    use kvm_event::{InputEvent, ScrollAxis};

    #[test]
    fn composite_device_pointer_only_mask_captures_pointer_and_reinjects_keyboard() {
        let plan = DeviceRoutePlan::for_device(true, true, GrabMask::POINTER);
        assert!(plan.grab_device);
        assert!(plan.emit_pointer);
        assert!(!plan.emit_keyboard);
        assert!(plan.reinject_keyboard);
        assert!(!plan.reinject_pointer);
        assert_eq!(plan.decide(&InputEvent::MouseMotion { dx: 3, dy: -2 }), RouteDecision::Emit);
        assert_eq!(plan.decide(&InputEvent::MouseButton { button: BTN_LEFT, pressed: true }), RouteDecision::Emit);
        assert_eq!(plan.decide(&InputEvent::MouseScroll { axis: ScrollAxis::Vertical, value: 1 }), RouteDecision::Emit);
        assert_eq!(plan.decide(&InputEvent::Key { code: KEY_A, pressed: true }), RouteDecision::ReinjectLocal);
    }

    #[test]
    fn composite_device_keyboard_only_mask_captures_keyboard_and_reinjects_pointer() {
        let plan = DeviceRoutePlan::for_device(true, true, GrabMask::KEYBOARD);
        assert!(plan.grab_device);
        assert!(plan.emit_keyboard);
        assert!(!plan.emit_pointer);
        assert!(plan.reinject_pointer);
        assert!(!plan.reinject_keyboard);
        assert_eq!(plan.decide(&InputEvent::Key { code: KEY_A, pressed: false }), RouteDecision::Emit);
        assert_eq!(plan.decide(&InputEvent::MouseMotion { dx: 1, dy: 1 }), RouteDecision::ReinjectLocal);
    }

    #[test]
    fn composite_device_both_and_none_masks_route_cleanly() {
        let both = DeviceRoutePlan::for_device(true, true, GrabMask::BOTH);
        assert!(both.grab_device);
        assert!(both.emit_keyboard && both.emit_pointer);
        assert!(!both.reinject_keyboard && !both.reinject_pointer);
        assert_eq!(both.decide(&InputEvent::Key { code: KEY_A, pressed: true }), RouteDecision::Emit);
        assert_eq!(both.decide(&InputEvent::MouseMotion { dx: 1, dy: 2 }), RouteDecision::Emit);

        let none = DeviceRoutePlan::for_device(true, true, GrabMask::NONE);
        assert!(!none.grab_device);
        assert!(none.emit_keyboard && none.emit_pointer);
        assert!(!none.reinject_keyboard && !none.reinject_pointer);
        assert_eq!(none.decide(&InputEvent::Key { code: KEY_A, pressed: true }), RouteDecision::Emit);
        assert_eq!(none.decide(&InputEvent::MouseButton { button: BTN_LEFT, pressed: false }), RouteDecision::Emit);
    }

    #[test]
    fn single_modality_devices_never_grab_or_reinject_unrelated_modality() {
        let keyboard = DeviceRoutePlan::for_device(true, false, GrabMask::POINTER);
        assert!(!keyboard.grab_device);
        assert!(keyboard.emit_keyboard);
        assert!(!keyboard.emit_pointer);
        assert!(!keyboard.reinject_keyboard && !keyboard.reinject_pointer);
        assert_eq!(keyboard.decide(&InputEvent::Key { code: KEY_A, pressed: true }), RouteDecision::Emit);

        let mouse = DeviceRoutePlan::for_device(false, true, GrabMask::KEYBOARD);
        assert!(!mouse.grab_device);
        assert!(mouse.emit_pointer);
        assert!(!mouse.emit_keyboard);
        assert!(!mouse.reinject_keyboard && !mouse.reinject_pointer);
        assert_eq!(mouse.decide(&InputEvent::MouseMotion { dx: 1, dy: 0 }), RouteDecision::Emit);
        assert_eq!(mouse.decide(&InputEvent::Key { code: KEY_A, pressed: true }), RouteDecision::Drop);

        let grabbed_keyboard = DeviceRoutePlan::for_device(true, false, GrabMask::KEYBOARD);
        assert!(grabbed_keyboard.grab_device);
        assert!(grabbed_keyboard.emit_keyboard);

        let grabbed_mouse = DeviceRoutePlan::for_device(false, true, GrabMask::POINTER);
        assert!(grabbed_mouse.grab_device);
        assert!(grabbed_mouse.emit_pointer);
    }

    #[test]
    fn escape_hotkey_fires_when_ctrl_alt_backspace_all_held() {
        let mut detector = EscapeHotkeyDetector::new();
        assert!(!detector.on_key(KEY_LEFTCTRL, true));
        assert!(!detector.on_key(KEY_LEFTALT, true));
        assert!(detector.on_key(KEY_BACKSPACE, true));
        assert!(!detector.on_key(KEY_BACKSPACE, true), "held combo does not re-fire");
    }

    #[test]
    fn escape_hotkey_works_in_any_press_order_and_rearms_after_release() {
        let mut detector = EscapeHotkeyDetector::new();
        assert!(!detector.on_key(KEY_BACKSPACE, true));
        assert!(!detector.on_key(KEY_LEFTALT, true));
        assert!(detector.on_key(KEY_LEFTCTRL, true));
        assert!(!detector.on_key(KEY_LEFTALT, false));
        assert!(detector.on_key(KEY_LEFTALT, true), "re-pressing a released modifier re-arms combo");
        assert!(!detector.on_key(KEY_RIGHTALT, true));
    }

    #[test]
    fn escape_hotkey_requires_left_side_modifiers() {
        let mut detector = EscapeHotkeyDetector::new();
        assert!(!detector.on_key(KEY_RIGHTCTRL, true));
        assert!(!detector.on_key(KEY_RIGHTALT, true));
        assert!(!detector.on_key(KEY_BACKSPACE, true));
        assert!(!detector.on_key(KEY_LEFTALT, true));
        // 右 Ctrl 仍按住时再按左 Ctrl 才满足 LeftCtrl+LeftAlt+Backspace。
        assert!(detector.on_key(KEY_LEFTCTRL, true));
    }

    #[test]
    fn escape_held_keys_reports_keys_to_release_in_stable_order() {
        let mut detector = EscapeHotkeyDetector::new();
        assert!(detector.held_keys().is_empty());

        detector.on_key(KEY_LEFTCTRL, true);
        detector.on_key(KEY_BACKSPACE, true);
        detector.on_key(KEY_A, true);
        let held = detector.held_keys();
        assert_eq!(held.codes(), vec![KEY_LEFTCTRL, KEY_BACKSPACE], "only escape keys in stable order");
        assert_eq!(held.len(), 2);

        detector.on_key(KEY_LEFTALT, true);
        let held = detector.held_keys();
        assert_eq!(held.codes(), vec![KEY_LEFTCTRL, KEY_LEFTALT, KEY_BACKSPACE]);
        detector.on_key(KEY_LEFTALT, false);
        assert_eq!(detector.held_keys().codes(), vec![KEY_LEFTCTRL, KEY_BACKSPACE]);

        let mut custom = EscapeHeldKeys::new();
        custom.observe(KEY_A, true);
        assert!(custom.is_empty(), "unrelated keys are never tracked as held escape modifiers");
        custom.observe(KEY_LEFTALT, true);
        assert_eq!(custom.codes(), vec![KEY_LEFTALT]);
        custom.clear();
        assert!(custom.is_empty());
    }

    #[test]
    fn escape_hotkey_ignores_unrelated_keys() {
        let mut detector = EscapeHotkeyDetector::new();
        assert!(!detector.on_key(KEY_LEFTCTRL, true));
        assert!(!detector.on_key(KEY_A, true));
        assert!(!detector.on_key(KEY_A, false));
        assert!(!detector.on_key(KEY_LEFTALT, true));
        assert!(detector.on_key(KEY_BACKSPACE, true));
    }
}
