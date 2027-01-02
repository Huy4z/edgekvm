//! 低延迟 `RemoteDesktop` + EIS 键鼠注入器：有界队列背压、写停滞超时与全量松键释放。

use std::sync::{Arc, RwLock};

use kvm_event::{InputEvent, ScrollAxis};
use kvm_layout::DisplayGroup;
use kvm_layout::ScreenId;
use tracing::debug;

use super::edge_portal_planner::screen_local_to_desktop_global;
use super::eis::{EisInjectCommand, EisSender};
use super::injector_logic::PressedTracker;
use super::session::{RemoteDesktopSession, SessionConfig};
use crate::{InputInjector, PlatformError};

/// 默认有界注入队列容量：队列满时立刻返回背压错误，绝不阻塞后台引擎。
pub const DEFAULT_INJECT_QUEUE_CAPACITY: usize = 256;

/// Wayland 主路径键鼠注入器。
pub struct WaylandInjector {
    sender: EisSender,
    pressed: PressedTracker,
    display_group: Option<Arc<RwLock<DisplayGroup>>>,
    _session: Option<Arc<RemoteDesktopSession>>,
}

impl WaylandInjector {
    /// 使用共享的常驻 RemoteDesktop 会话建立注入通道。
    pub async fn open_with_session(
        session: Arc<RemoteDesktopSession>,
        queue_capacity: usize,
    ) -> Result<Self, PlatformError> {
        Self::open_with_session_and_group(session, None, queue_capacity).await
    }

    /// 使用共享会话与实时本机屏组快照建立注入通道（支持多屏 `warp_pointer` 桌面偏移换算）。
    pub async fn open_with_session_and_group(
        session: Arc<RemoteDesktopSession>,
        display_group: Option<Arc<RwLock<DisplayGroup>>>,
        queue_capacity: usize,
    ) -> Result<Self, PlatformError> {
        let stream = session.connect_to_eis().await?;
        let sender = EisSender::connect(stream, queue_capacity).await?;
        Ok(Self { sender, pressed: PressedTracker::new(), display_group, _session: Some(session) })
    }

    /// 独立打开一个 RemoteDesktop 会话并建立注入通道。
    pub async fn open(config: &SessionConfig) -> Result<Self, PlatformError> {
        let session = RemoteDesktopSession::open(config).await?;
        Self::open_with_session(session, DEFAULT_INJECT_QUEUE_CAPACITY).await
    }

    pub fn is_stalled(&self) -> bool {
        self.sender.is_stalled()
    }
}

impl InputInjector for WaylandInjector {
    fn inject(&mut self, event: InputEvent) -> Result<(), PlatformError> {
        let command = input_event_to_eis(event);
        self.sender.try_send(command)?;
        self.pressed.track(&event);
        Ok(())
    }

    fn warp_pointer(&mut self, screen_id: &ScreenId, logical_x: i32, logical_y: i32) -> Result<(), PlatformError> {
        let (gx, gy) = self
            .display_group
            .as_ref()
            .and_then(|lock| lock.read().ok())
            .map(|group| screen_local_to_desktop_global(&group, screen_id, logical_x, logical_y))
            .unwrap_or((logical_x, logical_y));
        self.sender.try_send(EisInjectCommand::PointerAbsolute { x: gx as f32, y: gy as f32 })
    }

    fn release_all(&mut self) -> Result<(), PlatformError> {
        let mut keys = Vec::new();
        let mut buttons = Vec::new();
        for event in self.pressed.release_all_events() {
            match event {
                InputEvent::Key { code, .. } => keys.push(code),
                InputEvent::MouseButton { button, .. } => buttons.push(button),
                _ => {}
            }
        }
        debug!(keys = keys.len(), buttons = buttons.len(), "releasing all held inputs");
        self.sender.send_urgent(EisInjectCommand::ReleaseAll { keys, buttons })
    }
}

impl Drop for WaylandInjector {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

/// 把统一输入事件转换成 EIS 注入命令（滚轮按 120 单位一格）。
pub fn input_event_to_eis(event: InputEvent) -> EisInjectCommand {
    match event {
        InputEvent::MouseMotion { dx, dy } => EisInjectCommand::PointerMotion { dx: dx as f32, dy: dy as f32 },
        InputEvent::MouseButton { button, pressed } => EisInjectCommand::Button { button: button as u32, pressed },
        InputEvent::MouseScroll { axis, value } => {
            let units = value as i32 * 120;
            let (discrete_x, discrete_y) = match axis {
                ScrollAxis::Vertical => (0, units),
                ScrollAxis::Horizontal => (units, 0),
            };
            EisInjectCommand::Scroll { x: 0.0, y: 0.0, discrete_x, discrete_y }
        }
        InputEvent::Key { code, pressed } => EisInjectCommand::Key { code: code as u32, pressed },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_event::keycode::{BTN_LEFT, KEY_ENTER};

    #[test]
    fn input_events_map_to_eis_commands_with_notch_units() {
        assert_eq!(
            input_event_to_eis(InputEvent::MouseMotion { dx: -3, dy: 7 }),
            EisInjectCommand::PointerMotion { dx: -3.0, dy: 7.0 }
        );
        assert_eq!(
            input_event_to_eis(InputEvent::MouseButton { button: BTN_LEFT, pressed: true }),
            EisInjectCommand::Button { button: BTN_LEFT as u32, pressed: true }
        );
        assert_eq!(
            input_event_to_eis(InputEvent::MouseScroll { axis: ScrollAxis::Vertical, value: -1 }),
            EisInjectCommand::Scroll { x: 0.0, y: 0.0, discrete_x: 0, discrete_y: -120 }
        );
        assert_eq!(
            input_event_to_eis(InputEvent::MouseScroll { axis: ScrollAxis::Horizontal, value: 2 }),
            EisInjectCommand::Scroll { x: 0.0, y: 0.0, discrete_x: 240, discrete_y: 0 }
        );
        assert_eq!(
            input_event_to_eis(InputEvent::Key { code: KEY_ENTER, pressed: false }),
            EisInjectCommand::Key { code: KEY_ENTER as u32, pressed: false }
        );
    }
}
