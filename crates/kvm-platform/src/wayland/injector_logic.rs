//! 注入侧的纯逻辑守卫：已按下键位跟踪、有界队列背压与写停滞超时判定。

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use kvm_event::InputEvent;
use tokio::sync::mpsc;

use crate::PlatformError;

/// 记录当前已按下的键盘按键与鼠标按钮，按确定性顺序生成全量释放事件。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PressedTracker {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u16>,
}

impl PressedTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn track(&mut self, event: &InputEvent) {
        match *event {
            InputEvent::Key { code, pressed } => {
                if pressed {
                    self.keys.insert(code);
                } else {
                    self.keys.remove(&code);
                }
            }
            InputEvent::MouseButton { button, pressed } => {
                if pressed {
                    self.buttons.insert(button);
                } else {
                    self.buttons.remove(&button);
                }
            }
            InputEvent::MouseMotion { .. } | InputEvent::MouseScroll { .. } => {}
        }
    }

    pub fn held_keys(&self) -> Vec<u16> {
        self.keys.iter().copied().collect()
    }

    pub fn held_buttons(&self) -> Vec<u16> {
        self.buttons.iter().copied().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    /// 清空跟踪并返回全部松键/松按钮事件（先按键后按钮，各自升序）。
    pub fn release_all_events(&mut self) -> Vec<InputEvent> {
        let mut events = Vec::with_capacity(self.keys.len() + self.buttons.len());
        for code in std::mem::take(&mut self.keys) {
            events.push(InputEvent::Key { code, pressed: false });
        }
        for button in std::mem::take(&mut self.buttons) {
            events.push(InputEvent::MouseButton { button, pressed: false });
        }
        events
    }

    pub fn clear(&mut self) {
        self.keys.clear();
        self.buttons.clear();
    }
}

/// 尝试把命令放入有界队列；队列满时返回 [`PlatformError::Backpressure`] 而绝不阻塞调用方。
pub fn try_enqueue<T>(tx: &mpsc::Sender<T>, item: T) -> Result<(), PlatformError> {
    tx.try_send(item).map_err(|err| match err {
        mpsc::error::TrySendError::Full(_) => PlatformError::Backpressure,
        mpsc::error::TrySendError::Closed(_) => PlatformError::Closed,
    })
}

/// 非阻塞写遇到 `WouldBlock` 时的停滞监控：超过时限即报超时并放弃写入。
#[derive(Debug, Clone)]
pub struct WriteStallGuard {
    timeout: Duration,
    deadline: Option<Instant>,
}

impl WriteStallGuard {
    pub const fn new(timeout: Duration) -> Self {
        Self { timeout, deadline: None }
    }

    pub fn on_would_block(&mut self, now: Instant) -> Result<(), PlatformError> {
        match self.deadline {
            None => {
                self.deadline = Some(now + self.timeout);
                Ok(())
            }
            Some(deadline) if now >= deadline => Err(PlatformError::Timeout("EI socket write stalled")),
            Some(_) => Ok(()),
        }
    }

    pub fn on_success(&mut self) {
        self.deadline = None;
    }

    pub fn is_stalled(&self) -> bool {
        self.deadline.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_event::keycode::{BTN_LEFT, BTN_RIGHT, KEY_A, KEY_Z};

    #[test]
    fn pressed_tracker_releases_every_held_key_and_button_in_order() {
        let mut tracker = PressedTracker::new();
        tracker.track(&InputEvent::Key { code: KEY_Z, pressed: true });
        tracker.track(&InputEvent::Key { code: KEY_A, pressed: true });
        tracker.track(&InputEvent::Key { code: KEY_Z, pressed: false });
        tracker.track(&InputEvent::MouseButton { button: BTN_RIGHT, pressed: true });
        tracker.track(&InputEvent::MouseButton { button: BTN_LEFT, pressed: true });
        tracker.track(&InputEvent::MouseMotion { dx: 4, dy: -2 });
        assert_eq!(tracker.held_keys(), vec![KEY_A]);
        assert_eq!(tracker.held_buttons(), vec![BTN_LEFT, BTN_RIGHT]);

        assert_eq!(
            tracker.release_all_events(),
            vec![
                InputEvent::Key { code: KEY_A, pressed: false },
                InputEvent::MouseButton { button: BTN_LEFT, pressed: false },
                InputEvent::MouseButton { button: BTN_RIGHT, pressed: false },
            ]
        );
        assert!(tracker.is_empty());
        assert!(tracker.release_all_events().is_empty());
    }

    #[test]
    fn tracker_release_is_idempotent_and_can_press_again() {
        let mut tracker = PressedTracker::new();
        tracker.track(&InputEvent::Key { code: KEY_A, pressed: true });
        let first = tracker.release_all_events();
        assert_eq!(first.len(), 1);
        assert!(tracker.release_all_events().is_empty());
        tracker.track(&InputEvent::Key { code: KEY_A, pressed: true });
        tracker.clear();
        assert!(tracker.is_empty());
    }

    #[tokio::test]
    async fn bounded_queue_returns_backpressure_when_full() {
        let (tx, _rx) = mpsc::channel::<u8>(2);
        assert!(try_enqueue(&tx, 1).is_ok());
        assert!(try_enqueue(&tx, 2).is_ok());
        assert!(matches!(try_enqueue(&tx, 3), Err(PlatformError::Backpressure)));
        drop(_rx);
        assert!(matches!(try_enqueue(&tx, 4), Err(PlatformError::Closed)));
    }

    #[test]
    fn write_stall_guard_times_out_after_deadline_and_recovers_on_success() {
        let mut guard = WriteStallGuard::new(Duration::from_secs(5));
        let base = Instant::now();
        assert!(guard.on_would_block(base).is_ok());
        assert!(guard.is_stalled());
        assert!(guard.on_would_block(base + Duration::from_millis(4_999)).is_ok());
        assert!(matches!(guard.on_would_block(base + Duration::from_secs(5)), Err(PlatformError::Timeout(_))));
        guard.on_success();
        assert!(!guard.is_stalled());
        assert!(guard.on_would_block(base + Duration::from_secs(10)).is_ok());
    }
}
