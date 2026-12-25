//! Wayland 捕获侧的纯逻辑状态机：独立抓取能力建模、门户会话恢复决策与 EIS 事件翻译。

use kvm_event::InputEvent;

use crate::{CaptureCapabilities, GrabMask};

/// Ubuntu GNOME Wayland 门户捕获能力：支持外轮廓共享边触发，但活动抓取期间无法真正按通道解抓取。
pub const WAYLAND_CAPTURE_CAPABILITIES: CaptureCapabilities =
    CaptureCapabilities { independent_pointer_keyboard_grab: false, edge_portal_capture: true };

/// 混合抓取状态：门户能力与上层请求掩码的组合视图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HybridGrabState {
    pub portal_pointer: bool,
    pub portal_keyboard: bool,
    pub mask: GrabMask,
}

impl HybridGrabState {
    pub const fn new(portal_pointer: bool, portal_keyboard: bool, mask: GrabMask) -> Self {
        Self { portal_pointer, portal_keyboard, mask }
    }

    pub const fn accepts_pointer(&self) -> bool {
        self.portal_pointer && self.mask.pointer
    }

    pub const fn accepts_keyboard(&self) -> bool {
        self.portal_keyboard && self.mask.keyboard
    }

    /// 当只抓取单一通道时，提示门户仍会同时占用另一通道。
    pub const fn limitation(&self) -> Option<&'static str> {
        if self.portal_pointer && self.portal_keyboard && self.mask.pointer != self.mask.keyboard {
            Some("InputCapture activates pointer and keyboard together; unselected channel events are filtered locally")
        } else {
            None
        }
    }
}

/// 捕获会话状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CapturePhase {
    #[default]
    Disarmed,
    Enabled,
    Active,
}

/// 门户/EIS 生命周期输入信号。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverySignal {
    Activated { activation_id: u32, barrier_id: u32 },
    Deactivated { activation_id: u32 },
    Disabled,
    ZonesChanged { zone_set: u32 },
    PeripheralRemoved,
    ConnectionLost,
}

/// 捕获层应执行的恢复动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    ReleaseActivation { activation_id: Option<u32> },
    EmitSessionReset,
    RebuildPortals,
    RestartSession,
}

/// 纯逻辑恢复状态机：把门户信号与外设异常映射为可执行的释放/重建动作。
#[derive(Debug, Default)]
pub struct CaptureRecoveryState {
    phase: CapturePhase,
    active_activation: Option<u32>,
    last_zone_set: u32,
}

impl CaptureRecoveryState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn phase(&self) -> CapturePhase {
        self.phase
    }

    pub fn active_activation(&self) -> Option<u32> {
        self.active_activation
    }

    pub fn last_zone_set(&self) -> u32 {
        self.last_zone_set
    }

    pub fn on_session_ready(&mut self, zone_set: u32) {
        self.phase = CapturePhase::Enabled;
        self.active_activation = None;
        self.last_zone_set = zone_set;
    }

    pub fn on_signal(&mut self, signal: RecoverySignal) -> Vec<RecoveryAction> {
        match signal {
            RecoverySignal::Activated { activation_id, .. } => {
                self.phase = CapturePhase::Active;
                self.active_activation = Some(activation_id);
                Vec::new()
            }
            RecoverySignal::Deactivated { activation_id } => {
                let was_active =
                    self.phase == CapturePhase::Active && self.active_activation.is_none_or(|id| id == activation_id);
                self.active_activation = None;
                if self.phase == CapturePhase::Active {
                    self.phase = CapturePhase::Enabled;
                }
                if was_active { vec![RecoveryAction::EmitSessionReset] } else { Vec::new() }
            }
            RecoverySignal::Disabled => {
                let mut actions = Vec::new();
                if let Some(id) = self.active_activation.take() {
                    actions.push(RecoveryAction::ReleaseActivation { activation_id: Some(id) });
                }
                actions.push(RecoveryAction::EmitSessionReset);
                actions.push(RecoveryAction::RestartSession);
                self.phase = CapturePhase::Disarmed;
                actions
            }
            RecoverySignal::ZonesChanged { zone_set } => {
                if zone_set <= self.last_zone_set {
                    return Vec::new();
                }
                self.last_zone_set = zone_set;
                let mut actions = Vec::new();
                if let Some(id) = self.active_activation.take() {
                    actions.push(RecoveryAction::ReleaseActivation { activation_id: Some(id) });
                }
                actions.push(RecoveryAction::EmitSessionReset);
                actions.push(RecoveryAction::RebuildPortals);
                actions
            }
            RecoverySignal::PeripheralRemoved => {
                let mut actions = Vec::new();
                if let Some(id) = self.active_activation.take() {
                    actions.push(RecoveryAction::ReleaseActivation { activation_id: Some(id) });
                }
                actions.push(RecoveryAction::EmitSessionReset);
                actions.push(RecoveryAction::RestartSession);
                self.phase = CapturePhase::Disarmed;
                actions
            }
            RecoverySignal::ConnectionLost => {
                self.active_activation = None;
                self.phase = CapturePhase::Disarmed;
                vec![RecoveryAction::EmitSessionReset, RecoveryAction::RestartSession]
            }
        }
    }
}

/// 把 EIS 事件翻译为规范化 [`InputEvent`] 的累加器。
#[derive(Debug, Default)]
pub struct EisCaptureTranslator {
    motion_x: f32,
    motion_y: f32,
    scroll_x: f32,
    scroll_y: f32,
}

impl EisCaptureTranslator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.motion_x = 0.0;
        self.motion_y = 0.0;
        self.scroll_x = 0.0;
        self.scroll_y = 0.0;
    }

    pub fn on_pointer_motion(&mut self, dx: f32, dy: f32) -> Option<InputEvent> {
        if !dx.is_finite() || !dy.is_finite() {
            return None;
        }
        self.motion_x += dx;
        self.motion_y += dy;
        let ix = self.motion_x.round();
        let iy = self.motion_y.round();
        if ix == 0.0 && iy == 0.0 {
            return None;
        }
        self.motion_x -= ix;
        self.motion_y -= iy;
        Some(InputEvent::MouseMotion { dx: clamp_i16(ix), dy: clamp_i16(iy) })
    }

    pub fn on_button(&mut self, button: u32, pressed: bool) -> Option<InputEvent> {
        let button = u16::try_from(button).ok()?;
        Some(InputEvent::MouseButton { button, pressed })
    }

    pub fn on_scroll_discrete(&mut self, dx: i32, dy: i32) -> Vec<InputEvent> {
        let mut out = Vec::with_capacity(2);
        let h = (dx as f64 / 120.0).round() as i16;
        let v = (dy as f64 / 120.0).round() as i16;
        if h != 0 {
            out.push(InputEvent::MouseScroll { axis: kvm_event::ScrollAxis::Horizontal, value: h });
        }
        if v != 0 {
            out.push(InputEvent::MouseScroll { axis: kvm_event::ScrollAxis::Vertical, value: v });
        }
        out
    }

    pub fn on_scroll_delta(&mut self, dx: f32, dy: f32) -> Vec<InputEvent> {
        if !dx.is_finite() || !dy.is_finite() {
            return Vec::new();
        }
        self.scroll_x += dx;
        self.scroll_y += dy;
        const PIXELS_PER_NOTCH: f32 = 15.0;
        let h = (self.scroll_x / PIXELS_PER_NOTCH).trunc();
        let v = (self.scroll_y / PIXELS_PER_NOTCH).trunc();
        let mut out = Vec::with_capacity(2);
        if h != 0.0 {
            self.scroll_x -= h * PIXELS_PER_NOTCH;
            out.push(InputEvent::MouseScroll { axis: kvm_event::ScrollAxis::Horizontal, value: clamp_i16(h) });
        }
        if v != 0.0 {
            self.scroll_y -= v * PIXELS_PER_NOTCH;
            out.push(InputEvent::MouseScroll { axis: kvm_event::ScrollAxis::Vertical, value: clamp_i16(v) });
        }
        out
    }

    pub fn on_key(&mut self, key: u32, pressed: bool) -> Option<InputEvent> {
        let code = u16::try_from(key).ok()?;
        Some(InputEvent::Key { code, pressed })
    }
}

fn clamp_i16(v: f32) -> i16 {
    v.clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_event::ScrollAxis;
    use kvm_event::keycode::{BTN_LEFT, KEY_A};

    #[test]
    fn hybrid_grab_filters_channels_and_reports_limitation() {
        let both = HybridGrabState::new(true, true, GrabMask::BOTH);
        assert!(both.accepts_pointer());
        assert!(both.accepts_keyboard());
        assert_eq!(both.limitation(), None);

        let pointer_only = HybridGrabState::new(true, true, GrabMask::POINTER);
        assert!(pointer_only.accepts_pointer());
        assert!(!pointer_only.accepts_keyboard());
        assert!(pointer_only.limitation().is_some());

        let missing_portal = HybridGrabState::new(false, true, GrabMask::BOTH);
        assert!(!missing_portal.accepts_pointer());
        assert!(missing_portal.accepts_keyboard());

        assert_eq!(
            WAYLAND_CAPTURE_CAPABILITIES,
            CaptureCapabilities { independent_pointer_keyboard_grab: false, edge_portal_capture: true }
        );
    }

    #[test]
    fn deactivation_emits_session_reset_once_and_returns_to_enabled() {
        let mut state = CaptureRecoveryState::new();
        state.on_session_ready(3);
        assert_eq!(state.phase(), CapturePhase::Enabled);

        assert!(state.on_signal(RecoverySignal::Activated { activation_id: 11, barrier_id: 2 }).is_empty());
        assert_eq!(state.phase(), CapturePhase::Active);
        assert_eq!(state.active_activation(), Some(11));

        assert_eq!(
            state.on_signal(RecoverySignal::Deactivated { activation_id: 11 }),
            vec![RecoveryAction::EmitSessionReset]
        );
        assert_eq!(state.phase(), CapturePhase::Enabled);
        assert_eq!(state.active_activation(), None);
        assert!(state.on_signal(RecoverySignal::Deactivated { activation_id: 11 }).is_empty());
    }

    #[test]
    fn disabled_and_peripheral_removal_restart_session_with_activation_release() {
        let mut state = CaptureRecoveryState::new();
        state.on_session_ready(4);
        state.on_signal(RecoverySignal::Activated { activation_id: 7, barrier_id: 1 });

        assert_eq!(
            state.on_signal(RecoverySignal::Disabled),
            vec![
                RecoveryAction::ReleaseActivation { activation_id: Some(7) },
                RecoveryAction::EmitSessionReset,
                RecoveryAction::RestartSession,
            ]
        );
        assert_eq!(state.phase(), CapturePhase::Disarmed);
        assert_eq!(state.active_activation(), None);

        state.on_session_ready(5);
        assert_eq!(
            state.on_signal(RecoverySignal::PeripheralRemoved),
            vec![RecoveryAction::EmitSessionReset, RecoveryAction::RestartSession,]
        );
        assert_eq!(
            state.on_signal(RecoverySignal::ConnectionLost),
            vec![RecoveryAction::EmitSessionReset, RecoveryAction::RestartSession]
        );
    }

    #[test]
    fn zones_changed_rebuilds_only_for_newer_zone_set() {
        let mut state = CaptureRecoveryState::new();
        state.on_session_ready(10);
        assert!(state.on_signal(RecoverySignal::ZonesChanged { zone_set: 10 }).is_empty());
        assert!(state.on_signal(RecoverySignal::ZonesChanged { zone_set: 7 }).is_empty());
        assert_eq!(
            state.on_signal(RecoverySignal::ZonesChanged { zone_set: 12 }),
            vec![RecoveryAction::EmitSessionReset, RecoveryAction::RebuildPortals]
        );
        assert_eq!(state.last_zone_set(), 12);
    }

    #[test]
    fn eis_translator_converts_pointer_button_scroll_and_keys() {
        let mut tr = EisCaptureTranslator::new();
        assert_eq!(tr.on_pointer_motion(0.4, -0.4), None);
        assert_eq!(tr.on_pointer_motion(0.4, -0.4), Some(InputEvent::MouseMotion { dx: 1, dy: -1 }));
        assert_eq!(tr.on_pointer_motion(0.2, -0.2), None);
        assert_eq!(tr.on_pointer_motion(0.2, 0.2), None);
        assert_eq!(
            tr.on_button(BTN_LEFT as u32, true),
            Some(InputEvent::MouseButton { button: BTN_LEFT, pressed: true })
        );
        assert_eq!(
            tr.on_button(BTN_LEFT as u32, false),
            Some(InputEvent::MouseButton { button: BTN_LEFT, pressed: false })
        );
        assert_eq!(tr.on_key(KEY_A as u32, true), Some(InputEvent::Key { code: KEY_A, pressed: true }));
        assert_eq!(tr.on_key(KEY_A as u32, false), Some(InputEvent::Key { code: KEY_A, pressed: false }));
        assert_eq!(tr.on_button(70_000, true), None);
        assert_eq!(tr.on_key(70_000, true), None);
    }

    #[test]
    fn eis_translator_handles_discrete_and_smooth_scroll() {
        let mut tr = EisCaptureTranslator::new();
        assert_eq!(
            tr.on_scroll_discrete(120, -240),
            vec![
                InputEvent::MouseScroll { axis: ScrollAxis::Horizontal, value: 1 },
                InputEvent::MouseScroll { axis: ScrollAxis::Vertical, value: -2 },
            ]
        );
        assert!(tr.on_scroll_discrete(0, 0).is_empty());
        // 平滑滚动按约 15 像素一格累积，方向正数向上/向右。
        assert!(tr.on_scroll_delta(0.0, 8.0).is_empty());
        assert_eq!(
            tr.on_scroll_delta(0.0, 8.0),
            vec![InputEvent::MouseScroll { axis: ScrollAxis::Vertical, value: 1 }]
        );
        let mut tr2 = EisCaptureTranslator::new();
        assert_eq!(
            tr2.on_scroll_delta(-30.0, 0.0),
            vec![InputEvent::MouseScroll { axis: ScrollAxis::Horizontal, value: -2 }]
        );
    }

    #[test]
    fn translator_reset_clears_subpixel_remainders() {
        let mut tr = EisCaptureTranslator::new();
        assert_eq!(tr.on_pointer_motion(0.4, 0.4), None);
        tr.on_scroll_delta(0.0, 8.0);
        tr.reset();
        assert_eq!(tr.on_pointer_motion(0.4, 0.4), None);
        assert_eq!(tr.on_scroll_delta(0.0, 8.0).len(), 0);
    }
}
