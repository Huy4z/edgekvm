//! 把原始 `evdev` 事件流翻译为规范化 [`InputEvent`]（纯逻辑，可直接单测）。

use evdev::{EventType, InputEvent as RawEvent, RelativeAxisCode, SynchronizationCode};
use kvm_event::{InputEvent, ScrollAxis};

/// 相对位移合并、滚轮与按键翻译器。
#[derive(Debug, Default)]
pub struct EvdevTranslator {
    pending_dx: i32,
    pending_dy: i32,
}

impl EvdevTranslator {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一条内核事件，把产出的 0..N 个规范化事件追加到 `out`。
    pub fn push(&mut self, ev: RawEvent, out: &mut Vec<InputEvent>) {
        match ev.event_type() {
            EventType::RELATIVE => {
                let code = RelativeAxisCode(ev.code());
                let val = ev.value();
                match code {
                    RelativeAxisCode::REL_X => self.pending_dx = self.pending_dx.saturating_add(val),
                    RelativeAxisCode::REL_Y => self.pending_dy = self.pending_dy.saturating_add(val),
                    RelativeAxisCode::REL_WHEEL if val != 0 => {
                        out.push(InputEvent::MouseScroll { axis: ScrollAxis::Vertical, value: clamp_i16(val) });
                    }
                    RelativeAxisCode::REL_HWHEEL if val != 0 => {
                        out.push(InputEvent::MouseScroll { axis: ScrollAxis::Horizontal, value: clamp_i16(val) });
                    }
                    _ => {}
                }
            }
            EventType::SYNCHRONIZATION if ev.code() == SynchronizationCode::SYN_REPORT.0 => {
                if self.pending_dx != 0 || self.pending_dy != 0 {
                    out.push(InputEvent::MouseMotion {
                        dx: clamp_i16(self.pending_dx),
                        dy: clamp_i16(self.pending_dy),
                    });
                    self.pending_dx = 0;
                    self.pending_dy = 0;
                }
            }
            EventType::KEY => {
                // value: 0 = 抬起, 1 = 按下, 2 = 长按自动连发（丢弃，由接收端系统生成）
                let pressed = match ev.value() {
                    0 => false,
                    1 => true,
                    _ => return,
                };
                let code = ev.code();
                if (0x110..=0x117).contains(&code) {
                    out.push(InputEvent::MouseButton { button: code, pressed });
                } else if (1..=248).contains(&code) {
                    out.push(InputEvent::Key { code, pressed });
                }
            }
            _ => {}
        }
    }
}

fn clamp_i16(v: i32) -> i16 {
    v.clamp(i16::MIN as i32, i16::MAX as i32) as i16
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_event::keycode::{BTN_LEFT, KEY_A};

    #[test]
    fn coalesces_rel_xy_on_syn_report() {
        let mut t = EvdevTranslator::new();
        let mut out = Vec::new();
        t.push(RawEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_X.0, 4), &mut out);
        t.push(RawEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_Y.0, -7), &mut out);
        assert!(out.is_empty(), "must wait for SYN_REPORT");
        t.push(RawEvent::new(EventType::SYNCHRONIZATION.0, SynchronizationCode::SYN_REPORT.0, 0), &mut out);
        assert_eq!(out, vec![InputEvent::MouseMotion { dx: 4, dy: -7 }]);

        // 连续 SYN_REPORT 不应重复发出 0 位移
        out.clear();
        t.push(RawEvent::new(EventType::SYNCHRONIZATION.0, SynchronizationCode::SYN_REPORT.0, 0), &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn clamps_extreme_relative_delta() {
        let mut t = EvdevTranslator::new();
        let mut out = Vec::new();
        t.push(RawEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_X.0, 100_000), &mut out);
        t.push(RawEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_Y.0, -100_000), &mut out);
        t.push(RawEvent::new(EventType::SYNCHRONIZATION.0, SynchronizationCode::SYN_REPORT.0, 0), &mut out);
        assert_eq!(out, vec![InputEvent::MouseMotion { dx: i16::MAX, dy: i16::MIN }]);
    }

    #[test]
    fn ignores_key_repeat_and_separates_buttons() {
        let mut t = EvdevTranslator::new();
        let mut out = Vec::new();
        t.push(RawEvent::new(EventType::KEY.0, KEY_A, 1), &mut out);
        t.push(RawEvent::new(EventType::KEY.0, KEY_A, 2), &mut out); // repeat -> ignored
        t.push(RawEvent::new(EventType::KEY.0, KEY_A, 0), &mut out);
        t.push(RawEvent::new(EventType::KEY.0, BTN_LEFT, 1), &mut out);
        t.push(RawEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_WHEEL.0, -1), &mut out);
        assert_eq!(
            out,
            vec![
                InputEvent::Key { code: KEY_A, pressed: true },
                InputEvent::Key { code: KEY_A, pressed: false },
                InputEvent::MouseButton { button: BTN_LEFT, pressed: true },
                InputEvent::MouseScroll { axis: ScrollAxis::Vertical, value: -1 },
            ]
        );
    }
}
