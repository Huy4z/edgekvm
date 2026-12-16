//! 防卡键守卫：记录“已按下、尚未抬起”的按键和鼠标按钮。
//!
//! 只要控制权发生变化（正常切回、对端踢出、断线、心跳超时），调用方就调用
//! [`KeyGuard::release_all`] 拿到一组合成的抬起事件，发给对端或注入本机，
//! 保证对端不会出现“Ctrl 一直被按着”的幽灵卡键。

use std::collections::BTreeSet;

use kvm_event::{InputEvent, PressKind};

#[derive(Debug, Default)]
pub struct KeyGuard {
    pressed: BTreeSet<(PressKind, u16)>,
}

impl KeyGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// 跟踪一个即将发出/注入的事件。
    ///
    /// 返回 `false` 表示这是一个“没见过按下的抬起”，调用方可以选择丢弃
    /// （例如切换后才松开的键，对端从没收到过按下）。
    pub fn track(&mut self, ev: &InputEvent) -> bool {
        match ev.press_state() {
            Some((kind, code, true)) => {
                self.pressed.insert((kind, code));
                true
            }
            Some((kind, code, false)) => self.pressed.remove(&(kind, code)),
            None => true,
        }
    }

    /// 生成所有仍按下键的抬起事件，并清空集合。
    pub fn release_all(&mut self) -> Vec<InputEvent> {
        std::mem::take(&mut self.pressed)
            .into_iter()
            .map(|(kind, code)| match kind {
                PressKind::Key => InputEvent::Key { code, pressed: false },
                PressKind::Button => InputEvent::MouseButton { button: code, pressed: false },
            })
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.pressed.is_empty()
    }

    pub fn len(&self) -> usize {
        self.pressed.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_event::keycode::*;

    #[test]
    fn releases_everything_once() {
        let mut g = KeyGuard::new();
        g.track(&InputEvent::Key { code: KEY_LEFTCTRL, pressed: true });
        g.track(&InputEvent::Key { code: KEY_A, pressed: true });
        g.track(&InputEvent::Key { code: KEY_A, pressed: false });
        g.track(&InputEvent::MouseButton { button: BTN_LEFT, pressed: true });
        g.track(&InputEvent::MouseMotion { dx: 1, dy: 1 });

        let released = g.release_all();
        assert_eq!(
            released,
            vec![
                InputEvent::Key { code: KEY_LEFTCTRL, pressed: false },
                InputEvent::MouseButton { button: BTN_LEFT, pressed: false },
            ]
        );
        assert!(g.is_empty());
        assert!(g.release_all().is_empty());
    }

    #[test]
    fn unknown_release_is_reported() {
        let mut g = KeyGuard::new();
        assert!(!g.track(&InputEvent::Key { code: KEY_A, pressed: false }));
    }
}
