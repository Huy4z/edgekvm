//! `InputCapture` 捕获后台任务：会话重建、门户信号处理、EIS 输入转发与逃生热键。

use std::collections::HashMap;
use std::time::Duration;

use futures_util::StreamExt;
use kvm_event::DeviceId;
use kvm_layout::DisplayGroup;
use kvm_layout::{EdgeSide, ScreenId};
use tokio::sync::mpsc;
use tracing::{debug, warn};
use zbus::{Message, MessageStream, OwnedObjectPath, OwnedVariant};

use super::capture_logic::{
    CaptureRecoveryState, EisCaptureTranslator, HybridGrabState, RecoveryAction, RecoverySignal,
};
use super::display::query_group;
use super::edge_portal_planner::{
    PortalEdgeSegment, activation_norm_pos_milli, anti_bounce_release, plan_edge_portals, resolve_triggered_portal,
    screen_local_to_desktop_global,
};
use super::eis::{EisReceiver, EisReceiverEvent};
use super::input_capture::InputCaptureSession;
use super::portal::{IFACE_INPUT_CAPTURE, PORTAL_DEST, PORTAL_PATH, PortalClient, get_position, get_u32};
use super::session::RestoreTokenStore;
use crate::linux_fallback::EscapeHotkeyDetector;
use crate::{CaptureEvent, EdgePortalSegment, GrabMask, PlatformError};

pub(super) enum CaptureCommand {
    SetGrabMask(GrabMask),
    UpdatePortals(Vec<EdgePortalSegment>),
    ReleaseToLocal { screen_id: ScreenId, x: i32, y: i32 },
}

enum LoopEvent {
    Command(Option<CaptureCommand>),
    Signal(Option<Result<Message, zbus::Error>>),
    Eis(Result<EisReceiverEvent, PlatformError>),
}

pub(super) async fn establish_session(
    client: &PortalClient,
    token_store: &RestoreTokenStore,
) -> Result<(InputCaptureSession, MessageStream, EisReceiver, u32), PlatformError> {
    let session = InputCaptureSession::open(client.clone(), token_store.clone()).await?;
    let signals = client.subscribe_signals(PORTAL_DEST, PORTAL_PATH, IFACE_INPUT_CAPTURE, None).await?;
    let stream = session.connect_to_eis().await?;
    let eis = EisReceiver::connect(stream).await?;
    let (_zones, zone_set) = session.get_zones().await?;
    Ok((session, signals, eis, zone_set))
}

pub(super) struct CaptureActor {
    pub(super) client: PortalClient,
    pub(super) device_id: DeviceId,
    pub(super) token_store: RestoreTokenStore,
    pub(super) group: DisplayGroup,
    pub(super) session: InputCaptureSession,
    pub(super) signals: MessageStream,
    pub(super) eis: Option<EisReceiver>,
    pub(super) zone_set: u32,
    pub(super) desired_segments: Vec<EdgePortalSegment>,
    pub(super) portals: Vec<PortalEdgeSegment>,
    pub(super) recovery: CaptureRecoveryState,
    pub(super) translator: EisCaptureTranslator,
    pub(super) escape: EscapeHotkeyDetector,
    pub(super) grab_mask: GrabMask,
    pub(super) active_activation: Option<u32>,
    pub(super) active_side: Option<EdgeSide>,
    pub(super) active_screen: Option<ScreenId>,
    pub(super) event_tx: mpsc::Sender<CaptureEvent>,
}

impl CaptureActor {
    fn emit(&self, event: CaptureEvent) {
        if let Err(tokio::sync::mpsc::error::TrySendError::Full(_)) = self.event_tx.try_send(event) {
            debug!("capture event queue full; dropping event");
        }
    }

    fn hybrid(&self) -> HybridGrabState {
        HybridGrabState::new(true, true, self.grab_mask)
    }

    async fn refresh_group(&mut self) {
        let rev = self.group.display_rev.saturating_add(1);
        match query_group(self.client.connection(), self.device_id, rev).await {
            Ok(group) => self.group = group,
            Err(err) => warn!(error = %err, "failed to refresh display group during capture rebuild"),
        }
    }

    async fn rebuild_session(&mut self) -> Result<(), PlatformError> {
        self.release_active_to_center().await;
        // GNOME Mutter 在同一会话上重复 SetPointerBarriers / Disable 后重新 Enable 容易失效，
        // 直接关闭旧会话并用 restore_token 重建新会话可稳定生效且不重复弹授权框。
        self.session.close().await;
        self.eis = None;
        self.refresh_group().await;
        let mut established = None;
        let mut last_error = None;
        for attempt in 0..3u64 {
            match establish_session(&self.client, &self.token_store).await {
                Ok(value) => {
                    established = Some(value);
                    break;
                }
                Err(err) => {
                    last_error = Some(err);
                    tokio::time::sleep(Duration::from_millis(150 * (attempt + 1))).await;
                }
            }
        }
        let (new_session, new_signals, new_eis, zone_set) = match established {
            Some(value) => value,
            None => return Err(last_error.unwrap_or(PlatformError::Closed)),
        };
        self.session = new_session;
        self.signals = new_signals;
        self.eis = Some(new_eis);
        self.zone_set = zone_set;
        let planned = plan_edge_portals(&self.group, &self.desired_segments);
        let failed = self.session.set_edge_portals(&planned, zone_set).await?;
        if !failed.is_empty() {
            warn!(?failed, "portal rejected edge portals during rebuild");
        }
        self.session.enable().await?;
        self.portals = planned;
        self.recovery.on_session_ready(zone_set);
        self.translator.reset();
        debug!(zone_set, portals = self.portals.len(), "capture session rebuilt");
        Ok(())
    }

    async fn release_active_to_center(&mut self) {
        let Some(activation_id) = self.active_activation.take() else { return };
        let side = self.active_side.take().unwrap_or(EdgeSide::Right);
        let screen = self
            .active_screen
            .take()
            .and_then(|id| self.group.screen(&id).cloned())
            .or_else(|| self.group.primary_screen().cloned());
        let (rx, ry) = match screen {
            Some(screen) => {
                let cx = (screen.x + screen.w / 2) as f64;
                let cy = (screen.y + screen.h / 2) as f64;
                anti_bounce_release(&screen, side, cx, cy)
            }
            None => (0, 0),
        };
        if let Err(err) = self.session.release(activation_id, rx as f64, ry as f64).await {
            warn!(error = %err, activation_id, "failed to release active portal activation");
        }
    }

    async fn apply_recovery(&mut self, actions: Vec<RecoveryAction>) {
        let mut rebuild = false;
        for action in actions {
            match action {
                RecoveryAction::ReleaseActivation { activation_id: Some(_) } => {
                    self.release_active_to_center().await;
                }
                RecoveryAction::ReleaseActivation { activation_id: None } => {}
                RecoveryAction::EmitSessionReset => self.emit(CaptureEvent::SessionReset),
                RecoveryAction::RebuildPortals | RecoveryAction::RestartSession => rebuild = true,
            }
        }
        if rebuild && let Err(err) = self.rebuild_session().await {
            warn!(error = %err, "capture session rebuild failed");
            self.emit(CaptureEvent::SessionReset);
        }
    }

    async fn handle_command(&mut self, command: CaptureCommand) {
        match command {
            CaptureCommand::SetGrabMask(mask) => {
                self.grab_mask = mask;
                debug!(pointer = mask.pointer, keyboard = mask.keyboard, "updated Wayland grab mask");
            }
            CaptureCommand::UpdatePortals(segments) => {
                self.desired_segments = segments;
                if let Err(err) = self.rebuild_session().await {
                    warn!(error = %err, "failed to apply updated edge portals");
                }
            }
            CaptureCommand::ReleaseToLocal { screen_id, x, y } => {
                let Some(activation_id) = self.active_activation.take() else { return };
                let side = self.active_side.take().unwrap_or(EdgeSide::Right);
                self.active_screen = None;
                let (gx, gy) = screen_local_to_desktop_global(&self.group, &screen_id, x, y);
                let (rx, ry) = match self.group.screen(&screen_id) {
                    Some(screen) => anti_bounce_release(screen, side, gx as f64, gy as f64),
                    None => (gx, gy),
                };
                if let Err(err) = self.session.release(activation_id, rx as f64, ry as f64).await {
                    warn!(error = %err, activation_id, "failed to release cursor to local screen");
                }
            }
        }
    }

    async fn handle_signal(&mut self, message: Message) {
        let member = message.header().member().map(|m| m.as_str().to_owned()).unwrap_or_default();
        match member.as_str() {
            "Activated" => {
                let Ok((session, options)) =
                    message.body().deserialize::<(OwnedObjectPath, HashMap<String, OwnedVariant>)>()
                else {
                    return;
                };
                if session.as_str() != self.session.session_handle() {
                    return;
                }
                let activation_id = get_u32(&options, "activation_id").unwrap_or(0);
                let barrier_id = get_u32(&options, "barrier_id").unwrap_or(0);
                let (cx, cy) = get_position(&options, "cursor_position").unwrap_or((0.0, 0.0));
                let _ = self.recovery.on_signal(RecoverySignal::Activated { activation_id, barrier_id });
                self.active_activation = Some(activation_id);
                let hit = resolve_triggered_portal(&self.portals, barrier_id, cx, cy).cloned();
                if let Some(portal) = hit {
                    let norm = activation_norm_pos_milli(&portal, cx, cy);
                    self.active_side = Some(portal.side);
                    self.active_screen = Some(portal.screen_id.clone());
                    self.emit(CaptureEvent::EdgeCrossed {
                        edge_id: portal.edge_id,
                        screen_id: portal.screen_id,
                        edge: portal.side,
                        norm_pos_milli: norm,
                    });
                }
            }
            "Deactivated" => {
                let Ok((session, options)) =
                    message.body().deserialize::<(OwnedObjectPath, HashMap<String, OwnedVariant>)>()
                else {
                    return;
                };
                if session.as_str() != self.session.session_handle() {
                    return;
                }
                let activation_id = get_u32(&options, "activation_id").unwrap_or(0);
                self.active_activation = None;
                self.active_side = None;
                self.active_screen = None;
                self.translator.reset();
                let actions = self.recovery.on_signal(RecoverySignal::Deactivated { activation_id });
                self.apply_recovery(actions).await;
            }
            "Disabled" => {
                if !signal_for_session(&message, self.session.session_handle()) {
                    return;
                }
                let actions = self.recovery.on_signal(RecoverySignal::Disabled);
                self.apply_recovery(actions).await;
            }
            "ZonesChanged" => {
                let Ok((session, options)) =
                    message.body().deserialize::<(OwnedObjectPath, HashMap<String, OwnedVariant>)>()
                else {
                    return;
                };
                if session.as_str() != self.session.session_handle() {
                    return;
                }
                let zone_set = get_u32(&options, "zone_set").unwrap_or(0);
                let actions = self.recovery.on_signal(RecoverySignal::ZonesChanged { zone_set });
                self.apply_recovery(actions).await;
            }
            _ => {}
        }
    }

    async fn handle_eis_event(&mut self, event: EisReceiverEvent) {
        match event {
            EisReceiverEvent::DeviceAdded | EisReceiverEvent::DeviceResumed => {}
            EisReceiverEvent::DevicePaused | EisReceiverEvent::DeviceRemoved => {
                self.translator.reset();
                let actions = self.recovery.on_signal(RecoverySignal::PeripheralRemoved);
                self.apply_recovery(actions).await;
            }
            EisReceiverEvent::Disconnected => {
                self.translator.reset();
                let actions = self.recovery.on_signal(RecoverySignal::ConnectionLost);
                self.apply_recovery(actions).await;
            }
            EisReceiverEvent::PointerAbsolute { .. } => {}
            EisReceiverEvent::PointerMotion { dx, dy } => {
                if self.hybrid().accepts_pointer()
                    && let Some(event) = self.translator.on_pointer_motion(dx, dy)
                {
                    self.emit(CaptureEvent::Input(event));
                }
            }
            EisReceiverEvent::Button { button, pressed } => {
                if self.hybrid().accepts_pointer()
                    && let Some(event) = self.translator.on_button(button, pressed)
                {
                    self.emit(CaptureEvent::Input(event));
                }
            }
            EisReceiverEvent::Scroll { x, y, discrete_x, discrete_y } => {
                if !self.hybrid().accepts_pointer() {
                    return;
                }
                let events = if discrete_x != 0 || discrete_y != 0 {
                    self.translator.on_scroll_discrete(discrete_x, discrete_y)
                } else {
                    self.translator.on_scroll_delta(x, y)
                };
                for event in events {
                    self.emit(CaptureEvent::Input(event));
                }
            }
            EisReceiverEvent::Key { key, pressed } => {
                let Ok(code) = u16::try_from(key) else { return };
                if self.escape.on_key(code, pressed) {
                    warn!("EMERGENCY ESCAPE hotkey (LeftCtrl+LeftAlt+Backspace) detected in capture loop");
                    self.emit(CaptureEvent::EscapeHotkeyTriggered);
                    self.grab_mask = GrabMask::NONE;
                    self.release_active_to_center().await;
                    return;
                }
                if self.hybrid().accepts_keyboard()
                    && let Some(event) = self.translator.on_key(key, pressed)
                {
                    self.emit(CaptureEvent::Input(event));
                }
            }
        }
    }
}

fn signal_for_session(message: &Message, session_handle: &str) -> bool {
    let Ok((session, _options)) = message.body().deserialize::<(OwnedObjectPath, HashMap<String, OwnedVariant>)>()
    else {
        return false;
    };
    session.as_str() == session_handle
}

pub(super) async fn run_capture_actor(mut actor: CaptureActor, mut cmd_rx: mpsc::UnboundedReceiver<CaptureCommand>) {
    loop {
        let event = {
            let CaptureActor { signals, eis, .. } = &mut actor;
            let eis_fut = async move {
                match eis {
                    Some(receiver) => receiver.next_event().await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(eis_fut);
            tokio::select! {
                biased;
                cmd = cmd_rx.recv() => LoopEvent::Command(cmd),
                signal = signals.next() => LoopEvent::Signal(signal),
                result = &mut eis_fut => LoopEvent::Eis(result),
            }
        };
        match event {
            LoopEvent::Command(None) => break,
            LoopEvent::Command(Some(command)) => actor.handle_command(command).await,
            LoopEvent::Signal(Some(Ok(message))) => actor.handle_signal(message).await,
            LoopEvent::Signal(Some(Err(err))) => {
                warn!(error = %err, "InputCapture signal stream error");
                let actions = actor.recovery.on_signal(RecoverySignal::ConnectionLost);
                actor.apply_recovery(actions).await;
            }
            LoopEvent::Signal(None) => break,
            LoopEvent::Eis(Ok(event)) => actor.handle_eis_event(event).await,
            LoopEvent::Eis(Err(err)) => {
                warn!(error = %err, "EIS receiver stream error");
                let actions = actor.recovery.on_signal(RecoverySignal::ConnectionLost);
                actor.apply_recovery(actions).await;
            }
        }
    }
}
