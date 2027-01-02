//! Linux 底层兜底实现：`evdev` 捕获 + `uinput` 注入（快捷键切屏 + 复合键鼠分流）。
//!
//! 这里是无桌面 portal 环境下的底层路径（TTY、旧 X11、精简 Wayland）：
//! - [`LinuxFallbackCapture`] 实现 [`EdgeInputCapture`]，支持复合键鼠设备在只抓鼠标或
//!   只抓键盘时把未抓取通道回注本机，并保留不可关闭的 `左Ctrl + 左Alt + 退格键` 逃生热键；
//! - [`LinuxFallbackInjector`] 实现 [`InputInjector`]，通过 `uinput` 注入并支持全量松键；
//! - [`LinuxFallbackDisplayGroup`] 提供基础单屏占位实现（无桌面环境时使用；GNOME Wayland 走独立的 `wayland::display::WaylandDisplayGroup`）；
//! - [`LinuxFallbackClipboard`] 明确上报纯文本剪贴板暂不支持。
//!
//! `evdev` 只能看到相对位移，无法得知桌面光标位置与真实多屏排布，因此兜底路径不支持
//! 操作系统共享边触发区（`capabilities().edge_portal_capture == false`）。

use std::future::pending;

use kvm_event::DeviceId;
use kvm_layout::{DisplayGroup, Screen};
use kvm_layout::{ScreenId, ScreenKind};

use crate::{ClipboardChange, DisplayGroupProvider, PlatformError, TextClipboard};

#[path = "linux_capture.rs"]
mod capture;
#[path = "linux_capture_task.rs"]
mod capture_task;
#[path = "linux_discovery.rs"]
mod discovery;
#[path = "linux_injector.rs"]
mod injector;
#[path = "linux_router.rs"]
mod router;
#[path = "linux_translator.rs"]
mod translator;

pub use capture::LinuxFallbackCapture;
pub use discovery::{DeviceInfo, EnvironmentCheck, check_environment};
pub use injector::LinuxFallbackInjector;
pub use router::{DeviceRoutePlan, EscapeHotkeyDetector, InputModality, RouteDecision};
pub use translator::EvdevTranslator;

pub const VIRTUAL_PREFIX: &str = "EdgeKVM ";
pub const VIRTUAL_KBD_NAME: &str = "EdgeKVM Virtual Keyboard";
pub const VIRTUAL_MOUSE_NAME: &str = "EdgeKVM Virtual Mouse";

const UINPUT_HINT: &str = "ensure `/dev/uinput` is readable/writable (e.g. udev rule `KERNEL==\"uinput\", GROUP=\"input\", MODE=\"0660\"` or `sudo`)";

/// 基础本机屏组占位实现：`evdev` 路径读不到桌面真实多屏排布。
///
/// 在无桌面门户的纯 `evdev` 兜底路径下返回一块 1920×1080 逻辑单屏，永不上报变更；
/// GNOME Wayland 会话直接走独立的 `wayland::display::WaylandDisplayGroup`。
#[derive(Debug, Clone)]
pub struct LinuxFallbackDisplayGroup {
    group: DisplayGroup,
}

impl LinuxFallbackDisplayGroup {
    /// 用默认 1920×1080 逻辑单屏构造基础屏组。
    pub fn new(device_id: DeviceId) -> Self {
        let screen = Screen {
            id: ScreenId::from("default"),
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
            scale_milli: 1000,
            kind: ScreenKind::Single,
        };
        Self { group: DisplayGroup::new(device_id, screen.id.clone(), vec![screen]) }
    }

    /// 使用外部提供的本机屏组构造（便于 Wayland 后端或测试注入）。
    pub fn with_group(group: DisplayGroup) -> Self {
        Self { group }
    }

    pub fn open() -> Self {
        Self::new(DeviceId::default())
    }

    pub fn group(&self) -> &DisplayGroup {
        &self.group
    }
}

impl DisplayGroupProvider for LinuxFallbackDisplayGroup {
    async fn current_display_group(&self) -> Result<DisplayGroup, PlatformError> {
        Ok(self.group.clone())
    }

    async fn next_change(&mut self) -> Result<DisplayGroup, PlatformError> {
        pending::<Result<DisplayGroup, PlatformError>>().await
    }
}

const CLIPBOARD_UNSUPPORTED: &str =
    "Linux evdev fallback has no text clipboard backend; a Wayland/X11 backend is required";

/// 基础剪贴板占位实现：`evdev` 路径没有可用的系统剪贴板接口。
#[derive(Debug, Default)]
pub struct LinuxFallbackClipboard;

impl LinuxFallbackClipboard {
    pub fn open() -> Self {
        Self
    }
}

impl TextClipboard for LinuxFallbackClipboard {
    async fn read_text(&self) -> Result<Option<String>, PlatformError> {
        Err(PlatformError::Unsupported(CLIPBOARD_UNSUPPORTED))
    }

    async fn write_text(&mut self, _text: &str) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(CLIPBOARD_UNSUPPORTED))
    }

    async fn next_change(&mut self) -> Result<ClipboardChange, PlatformError> {
        pending::<Result<ClipboardChange, PlatformError>>().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CaptureCapabilities;

    #[tokio::test]
    async fn fallback_display_group_serves_basic_single_screen() {
        let provider = LinuxFallbackDisplayGroup::new(DeviceId([3; 32]));
        let group = provider.current_display_group().await.unwrap();
        assert_eq!(group.device_id, DeviceId([3; 32]));
        assert_eq!(group.primary, ScreenId::from("default"));
        assert_eq!(group.screens.len(), 1);
        assert_eq!((group.screens[0].w, group.screens[0].h), (1920, 1080));
    }

    #[tokio::test]
    async fn fallback_clipboard_reports_unsupported_cleanly_without_spinning() {
        let mut clipboard = LinuxFallbackClipboard::open();
        assert!(matches!(clipboard.read_text().await, Err(PlatformError::Unsupported(_))));
        assert!(matches!(clipboard.write_text("x").await, Err(PlatformError::Unsupported(_))));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), clipboard.next_change()).await.is_err(),
            "next_change must pend instead of returning Err immediately and busy-spinning select! loops"
        );
    }

    #[test]
    fn fallback_capture_reports_independent_masks_without_edge_portal_capture() {
        assert_eq!(
            LinuxFallbackCapture::CAPABILITIES,
            CaptureCapabilities { independent_pointer_keyboard_grab: true, edge_portal_capture: false }
        );
        assert_ne!(LinuxFallbackCapture::CAPABILITIES, CaptureCapabilities::FULL);
    }
}
