//! 假键鼠注入器：记录注入事件、绝对落点调用与全量松键次数。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use kvm_event::InputEvent;
use kvm_layout::ScreenId;

use crate::{InputInjector, PlatformError};

/// 一次 `warp_pointer` 调用记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarpCall {
    pub screen_id: ScreenId,
    pub x: i32,
    pub y: i32,
}

#[derive(Clone, Default)]
pub struct MockInputInjector {
    events: Arc<Mutex<Vec<InputEvent>>>,
    warps: Arc<Mutex<Vec<WarpCall>>>,
    release_all_count: Arc<AtomicUsize>,
}

impl MockInputInjector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> Vec<InputEvent> {
        self.events.lock().unwrap().clone()
    }

    pub fn take(&self) -> Vec<InputEvent> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }

    pub fn warps(&self) -> Vec<WarpCall> {
        self.warps.lock().unwrap().clone()
    }

    pub fn take_warps(&self) -> Vec<WarpCall> {
        std::mem::take(&mut *self.warps.lock().unwrap())
    }

    pub fn release_all_count(&self) -> usize {
        self.release_all_count.load(Ordering::SeqCst)
    }
}

impl InputInjector for MockInputInjector {
    fn inject(&mut self, event: InputEvent) -> Result<(), PlatformError> {
        self.events.lock().unwrap().push(event);
        Ok(())
    }

    fn warp_pointer(&mut self, screen_id: &ScreenId, logical_x: i32, logical_y: i32) -> Result<(), PlatformError> {
        self.warps.lock().unwrap().push(WarpCall { screen_id: screen_id.clone(), x: logical_x, y: logical_y });
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), PlatformError> {
        self.release_all_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_event::InputEvent;
    use kvm_event::keycode::{BTN_LEFT, KEY_A};
    use kvm_layout::ScreenId;

    #[test]
    fn inject_records_events_and_take_clears_history() {
        let mut injector = MockInputInjector::new();
        let observer = injector.clone();
        injector.inject(InputEvent::Key { code: KEY_A, pressed: true }).unwrap();
        injector.inject(InputEvent::MouseButton { button: BTN_LEFT, pressed: true }).unwrap();
        let expected = vec![
            InputEvent::Key { code: KEY_A, pressed: true },
            InputEvent::MouseButton { button: BTN_LEFT, pressed: true },
        ];
        assert_eq!(observer.snapshot(), expected);
        assert_eq!(injector.take(), expected);
        assert!(observer.snapshot().is_empty());
    }

    #[test]
    fn warp_pointer_records_screen_and_logical_coordinates() {
        let mut injector = MockInputInjector::new();
        let observer = injector.clone();
        injector.warp_pointer(&ScreenId::from("main"), 100, 200).unwrap();
        injector.warp_pointer(&ScreenId::from("side"), 10, 20).unwrap();
        let expected = vec![
            WarpCall { screen_id: ScreenId::from("main"), x: 100, y: 200 },
            WarpCall { screen_id: ScreenId::from("side"), x: 10, y: 20 },
        ];
        assert_eq!(observer.warps(), expected);
        assert_eq!(injector.take_warps(), expected);
        assert!(observer.warps().is_empty());
    }

    #[test]
    fn release_all_tracks_each_call_without_touching_event_history() {
        let mut injector = MockInputInjector::new();
        let observer = injector.clone();
        injector.inject(InputEvent::Key { code: KEY_A, pressed: true }).unwrap();
        assert_eq!(observer.release_all_count(), 0);
        injector.release_all().unwrap();
        injector.release_all().unwrap();
        assert_eq!(observer.release_all_count(), 2);
        assert_eq!(observer.snapshot().len(), 1);
    }
}
