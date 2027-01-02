//! Windows 低级键盘钩子纯逻辑状态机（全平台可编译、零 `unsafe`）。
//!
//! 负责逃生热键（`LeftCtrl + LeftAlt + Backspace`）、本机放行态下 `LeftAlt + 1..9`
//! 焦点直切热键识别，以及本机/远端双侧防卡键追踪。

use std::collections::HashSet;

use kvm_event::InputEvent;
use kvm_event::keycode::{KEY_1, KEY_BACKSPACE, KEY_LEFTALT, KEY_LEFTCTRL};

use crate::CaptureEvent;

const KEY_9: u16 = KEY_1 + 8;

/// 低级钩子对当前按键的放行或吞并决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookDisposition {
    Pass,
    Swallow,
}

/// 单次低级键盘钩子回调产出的决策与待上报事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardHookOutcome {
    pub disposition: HookDisposition,
    pub events: Vec<CaptureEvent>,
}

/// Windows 键盘低级钩子纯逻辑状态机。
#[derive(Debug, Default)]
pub struct WindowsKeyboardHookLogic {
    held_keys: HashSet<u16>,
    passed_to_local: HashSet<u16>,
    reported_to_core: HashSet<u16>,
    escape_latched: bool,
}

impl WindowsKeyboardHookLogic {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_key(&mut self, evdev: Option<u16>, pressed: bool, keyboard_grabbed: bool) -> KeyboardHookOutcome {
        if let Some(key) = evdev {
            if pressed {
                self.held_keys.insert(key);
            } else {
                self.held_keys.remove(&key);
            }
        }

        let mut events = Vec::new();
        let chord = self.held_keys.contains(&KEY_LEFTCTRL)
            && self.held_keys.contains(&KEY_LEFTALT)
            && self.held_keys.contains(&KEY_BACKSPACE);
        if chord {
            if !self.escape_latched {
                self.escape_latched = true;
                events.push(CaptureEvent::EscapeHotkeyTriggered);
            }
        } else {
            self.escape_latched = false;
        }

        if pressed {
            return self.handle_press(evdev, keyboard_grabbed, events);
        }
        self.handle_release(evdev, keyboard_grabbed, events)
    }

    fn handle_press(
        &mut self,
        evdev: Option<u16>,
        keyboard_grabbed: bool,
        mut events: Vec<CaptureEvent>,
    ) -> KeyboardHookOutcome {
        if keyboard_grabbed {
            if let Some(key) = evdev {
                self.reported_to_core.insert(key);
                events.push(CaptureEvent::Input(InputEvent::Key { code: key, pressed: true }));
            }
            return KeyboardHookOutcome { disposition: HookDisposition::Swallow, events };
        }

        if let Some(key) = evdev
            && is_shortcut_digit(key)
            && self.held_keys.len() == 2
            && self.held_keys.contains(&KEY_LEFTALT)
        {
            if self.reported_to_core.insert(KEY_LEFTALT) {
                events.push(CaptureEvent::Input(InputEvent::Key { code: KEY_LEFTALT, pressed: true }));
            }
            if self.reported_to_core.insert(key) {
                events.push(CaptureEvent::Input(InputEvent::Key { code: key, pressed: true }));
            }
            return KeyboardHookOutcome { disposition: HookDisposition::Swallow, events };
        }

        if let Some(key) = evdev {
            self.passed_to_local.insert(key);
        }
        events.push(CaptureEvent::LocalActivity);
        KeyboardHookOutcome { disposition: HookDisposition::Pass, events }
    }

    fn handle_release(
        &mut self,
        evdev: Option<u16>,
        keyboard_grabbed: bool,
        mut events: Vec<CaptureEvent>,
    ) -> KeyboardHookOutcome {
        let Some(key) = evdev else {
            let disposition = if keyboard_grabbed { HookDisposition::Swallow } else { HookDisposition::Pass };
            return KeyboardHookOutcome { disposition, events };
        };

        let was_passed_local = self.passed_to_local.remove(&key);
        let was_reported_core = self.reported_to_core.remove(&key);

        if was_reported_core || keyboard_grabbed {
            events.push(CaptureEvent::Input(InputEvent::Key { code: key, pressed: false }));
        }

        let disposition = if was_passed_local {
            HookDisposition::Pass
        } else if was_reported_core || keyboard_grabbed {
            HookDisposition::Swallow
        } else {
            HookDisposition::Pass
        };
        KeyboardHookOutcome { disposition, events }
    }
}

const fn is_shortcut_digit(code: u16) -> bool {
    code >= KEY_1 && code <= KEY_9
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_shortcut_repeat_is_swallowed_and_release_order_cleans_state() {
        let mut logic = WindowsKeyboardHookLogic::new();
        assert_eq!(logic.on_key(Some(KEY_LEFTALT), true, false).disposition, HookDisposition::Pass);

        let first = logic.on_key(Some(KEY_1 + 1), true, false);
        assert_eq!(first.disposition, HookDisposition::Swallow);
        assert_eq!(
            first.events,
            vec![
                CaptureEvent::Input(InputEvent::Key { code: KEY_LEFTALT, pressed: true }),
                CaptureEvent::Input(InputEvent::Key { code: KEY_1 + 1, pressed: true }),
            ]
        );

        let repeat = logic.on_key(Some(KEY_1 + 1), true, false);
        assert_eq!(repeat.disposition, HookDisposition::Swallow);
        assert!(repeat.events.is_empty(), "held shortcut digit repeat must not re-fire shortcut");

        // 先松 LeftAlt 再松数字键（即便期间 keyboard_grabbed 保持 false），两端都不应卡键。
        let alt_up = logic.on_key(Some(KEY_LEFTALT), false, false);
        assert_eq!(alt_up.disposition, HookDisposition::Pass);
        assert_eq!(alt_up.events, vec![CaptureEvent::Input(InputEvent::Key { code: KEY_LEFTALT, pressed: false })]);

        let digit_up = logic.on_key(Some(KEY_1 + 1), false, false);
        assert_eq!(digit_up.disposition, HookDisposition::Swallow);
        assert_eq!(digit_up.events, vec![CaptureEvent::Input(InputEvent::Key { code: KEY_1 + 1, pressed: false })]);
    }

    #[test]
    fn escape_hotkey_latches_once_per_chord() {
        let mut logic = WindowsKeyboardHookLogic::new();
        assert!(!logic.on_key(Some(KEY_LEFTCTRL), true, true).events.contains(&CaptureEvent::EscapeHotkeyTriggered));
        assert!(!logic.on_key(Some(KEY_LEFTALT), true, true).events.contains(&CaptureEvent::EscapeHotkeyTriggered));
        let hit = logic.on_key(Some(KEY_BACKSPACE), true, true);
        assert!(hit.events.contains(&CaptureEvent::EscapeHotkeyTriggered));
        let repeat = logic.on_key(Some(KEY_BACKSPACE), true, true);
        assert!(!repeat.events.contains(&CaptureEvent::EscapeHotkeyTriggered));
    }
}
