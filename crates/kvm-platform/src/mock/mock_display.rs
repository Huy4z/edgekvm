//! 假本机屏组：可编排倒 T/L 形多屏几何，并模拟外接屏幕拔插变化。

use std::future::Future;
use std::sync::{Arc, Mutex};

use kvm_event::DeviceId;
use kvm_layout::ScreenId;
use kvm_layout::{DisplayGroup, Screen};
use tokio::sync::mpsc;

use crate::{DisplayGroupProvider, PlatformError};

pub struct MockDisplayGroupProvider {
    current: Arc<Mutex<DisplayGroup>>,
    rx: mpsc::Receiver<DisplayGroup>,
}

#[derive(Clone)]
pub struct MockDisplayGroupHandle {
    current: Arc<Mutex<DisplayGroup>>,
    tx: mpsc::Sender<DisplayGroup>,
}

impl MockDisplayGroupProvider {
    pub fn new(group: DisplayGroup) -> (Self, MockDisplayGroupHandle) {
        let current = Arc::new(Mutex::new(group));
        let (tx, rx) = mpsc::channel(64);
        (Self { current: current.clone(), rx }, MockDisplayGroupHandle { current, tx })
    }

    pub fn with_screens(
        device_id: DeviceId,
        primary: ScreenId,
        screens: Vec<Screen>,
    ) -> (Self, MockDisplayGroupHandle) {
        Self::new(DisplayGroup::new(device_id, primary, screens))
    }
}

impl MockDisplayGroupHandle {
    /// 当前本机屏组快照（同步查询，便于断言）。
    pub fn current(&self) -> DisplayGroup {
        self.current.lock().unwrap().clone()
    }

    /// 推送一次新的本机屏组（自动递增 `display_rev`）并通知订阅方。
    pub async fn push_change(&self, mut group: DisplayGroup) -> DisplayGroup {
        {
            let mut current = self.current.lock().unwrap();
            group.display_rev = current.display_rev.saturating_add(1);
            *current = group.clone();
        }
        let _ = self.tx.send(group.clone()).await;
        group
    }

    /// 模拟拔掉一块外接屏幕；若拔掉的是主屏则把主屏切到剩余第一块屏幕。
    pub async fn unplug_screen(&self, screen_id: &ScreenId) -> Option<DisplayGroup> {
        let mut group = self.current.lock().unwrap().clone();
        let before = group.screens.len();
        group.screens.retain(|screen| &screen.id != screen_id);
        if group.screens.len() == before {
            return None;
        }
        if &group.primary == screen_id {
            group.primary = group.screens.first().map(|screen| screen.id.clone()).unwrap_or_default();
        }
        Some(self.push_change(group).await)
    }

    /// 模拟插回（或更新）一块屏幕。
    pub async fn replug_screen(&self, screen: Screen) -> DisplayGroup {
        let mut group = self.current.lock().unwrap().clone();
        if let Some(existing) = group.screens.iter_mut().find(|s| s.id == screen.id) {
            *existing = screen;
        } else {
            group.screens.push(screen);
        }
        self.push_change(group).await
    }
}

impl DisplayGroupProvider for MockDisplayGroupProvider {
    fn current_display_group(&self) -> impl Future<Output = Result<DisplayGroup, PlatformError>> + Send {
        let snapshot = self.current.lock().unwrap().clone();
        async move { Ok(snapshot) }
    }

    async fn next_change(&mut self) -> Result<DisplayGroup, PlatformError> {
        self.rx.recv().await.ok_or(PlatformError::Closed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_event::DeviceId;
    use kvm_layout::Screen;
    use kvm_layout::{ScreenId, ScreenKind};

    fn screen(id: &str, x: i32, y: i32, w: i32, h: i32, kind: ScreenKind) -> Screen {
        Screen { id: ScreenId::from(id), x, y, w, h, scale_milli: 1000, kind }
    }

    fn inverted_t_group() -> DisplayGroup {
        let top = screen("top", 74, 0, 108, 120, ScreenKind::External);
        let bottom = screen("bottom", 0, 120, 256, 144, ScreenKind::Internal);
        DisplayGroup::new(DeviceId([7; 32]), ScreenId::from("bottom"), vec![top, bottom])
    }

    #[tokio::test]
    async fn reports_configured_inverted_t_and_l_shaped_geometry() {
        let (provider, _handle) = MockDisplayGroupProvider::new(inverted_t_group());
        let group = provider.current_display_group().await.unwrap();
        assert_eq!(group.screens.len(), 2);
        assert_eq!(group.primary, ScreenId::from("bottom"));
        assert_eq!(group.screen(&ScreenId::from("top")).map(|s| (s.x, s.y, s.w, s.h)), Some((74, 0, 108, 120)));
        assert_eq!(group.screen(&ScreenId::from("bottom")).map(|s| (s.x, s.y, s.w, s.h)), Some((0, 120, 256, 144)));

        // L 形：左侧竖屏 + 右下横屏，保留真实多矩形外轮廓。
        let tall = screen("left", 0, 0, 60, 240, ScreenKind::External);
        let wide = screen("bottom", 60, 160, 200, 80, ScreenKind::Internal);
        let (l_provider, _l_handle) =
            MockDisplayGroupProvider::with_screens(DeviceId([8; 32]), ScreenId::from("left"), vec![tall, wide]);
        let l_group = l_provider.current_display_group().await.unwrap();
        assert_eq!(l_group.screens.len(), 2);
        assert_eq!(l_group.screen(&ScreenId::from("left")).map(|s| (s.x, s.y, s.w, s.h)), Some((0, 0, 60, 240)));
        assert_eq!(l_group.screen(&ScreenId::from("bottom")).map(|s| (s.x, s.y, s.w, s.h)), Some((60, 160, 200, 80)));
    }

    #[tokio::test]
    async fn unplug_and_replug_external_screen_streams_monotonic_changes() {
        let (mut provider, handle) = MockDisplayGroupProvider::new(inverted_t_group());
        let before = provider.current_display_group().await.unwrap();
        assert_eq!(before.screens.len(), 2);

        let after_unplug = handle.unplug_screen(&ScreenId::from("top")).await.unwrap();
        assert_eq!(after_unplug.screens.len(), 1);
        assert_eq!(after_unplug.primary, ScreenId::from("bottom"));
        assert_eq!(handle.current(), after_unplug);

        let change = provider.next_change().await.unwrap();
        assert_eq!(change, after_unplug);
        assert!(change.display_rev > before.display_rev);
        assert_eq!(change.screens.len(), 1);
        assert_eq!(change.screens[0].id, ScreenId::from("bottom"));

        let top = screen("top", 74, 0, 108, 120, ScreenKind::External);
        let after_replug = handle.replug_screen(top.clone()).await;
        assert_eq!(handle.current(), after_replug);
        assert_eq!(after_replug.screens.len(), 2);
        assert!(after_replug.screens.contains(&top));
        assert!(after_replug.screens.contains(&screen("bottom", 0, 120, 256, 144, ScreenKind::Internal)));

        let change = provider.next_change().await.unwrap();
        assert_eq!(change, after_replug);
        assert!(change.display_rev > after_unplug.display_rev);
    }

    #[tokio::test]
    async fn unplugging_primary_screen_reassigns_primary() {
        let primary_top = DisplayGroup::new(
            DeviceId([9; 32]),
            ScreenId::from("top"),
            vec![
                screen("top", 74, 0, 108, 120, ScreenKind::External),
                screen("bottom", 0, 120, 256, 144, ScreenKind::Internal),
            ],
        );
        let (_provider, handle) = MockDisplayGroupProvider::new(primary_top);
        let updated = handle.unplug_screen(&ScreenId::from("top")).await.unwrap();
        assert_eq!(updated.primary, ScreenId::from("bottom"));
        assert!(handle.unplug_screen(&ScreenId::from("missing")).await.is_none());
    }
}
