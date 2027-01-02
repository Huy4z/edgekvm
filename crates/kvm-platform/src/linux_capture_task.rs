//! Linux `evdev` 设备任务与抓取状态机（拆分自 `linux_capture.rs`，零 `unsafe`）。
//!
//! 每台物理输入设备运行一个独立的 [`run_device_task`]：
//! - 通过 `control_tx` 串行递增全局 `escape_gen` 与 `mask_seq`，互不覆盖；
//! - 逃生后必须实际完成 `ungrab` 与本地虚拟设备松键（失败重试，超限后关闭设备 fd 强制释放），
//!   再通过 [`DeviceReleaseState`] 确认允许重新抓取；
//! - 仅在本地回注成功时记录虚拟设备按下状态，松键失败时关闭虚拟设备并按需重建。

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use evdev::EventType;
use kvm_event::InputEvent;
use tokio::sync::{Notify, mpsc, watch};
use tracing::{debug, warn};

use super::capture::{
    CaptureDeviceStream, ControlSnapshot, DeviceReleaseState, LocalReinjector, ReinjectorFactory, TaggedEvent,
    all_devices_released,
};
use super::router::{DeviceRoutePlan, EscapeHotkeyDetector, RouteDecision};
use super::translator::EvdevTranslator;
use crate::{CaptureEvent, GrabMask};

const UNGRAB_RETRY_INTERVAL: Duration = Duration::from_millis(50);
const MAX_UNGRAB_RETRIES: u8 = 5;

struct DeviceExitGuard {
    state: Arc<DeviceReleaseState>,
    notify: Arc<Notify>,
}

impl Drop for DeviceExitGuard {
    fn drop(&mut self) {
        self.state.mark_exited();
        self.notify.notify_waiters();
    }
}

/// 一次快照应用结果，供设备任务决定是否松开虚拟键及更新释放确认代次。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SnapshotOutcome {
    pub escape_completed: Option<u64>,
    pub release_local_keys: bool,
    pub release_local_buttons: bool,
}

/// 设备任务的抓取/路由状态机（纯逻辑）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeviceTaskCore {
    plan: DeviceRoutePlan,
    pub(crate) is_grabbed: bool,
    last_mask_seq: u64,
    pub(crate) last_escape_gen: u64,
    pub(crate) pending_ungrab_gen: Option<u64>,
    pub(crate) ungrab_retries: u8,
}

impl DeviceTaskCore {
    pub(crate) fn new(is_keyboard: bool, is_mouse: bool) -> Self {
        Self {
            plan: DeviceRoutePlan::for_device(is_keyboard, is_mouse, GrabMask::NONE),
            is_grabbed: false,
            last_mask_seq: 0,
            last_escape_gen: 0,
            pending_ungrab_gen: None,
            ungrab_retries: 0,
        }
    }

    pub(crate) fn has_deferred_mask(&self, snap: ControlSnapshot) -> bool {
        self.pending_ungrab_gen.is_none() && snap.mask_seq > self.last_mask_seq && snap.mask.is_any()
    }

    pub(crate) fn apply_snapshot<D: CaptureDeviceStream>(
        &mut self,
        is_keyboard: bool,
        is_mouse: bool,
        snap: ControlSnapshot,
        allow_grab: bool,
        dev: &mut D,
        label: &str,
    ) -> SnapshotOutcome {
        let mut out = SnapshotOutcome::default();
        if snap.escape_gen > self.last_escape_gen {
            self.last_escape_gen = snap.escape_gen;
            if self.is_grabbed {
                match dev.ungrab() {
                    Ok(()) => {
                        self.commit_ungrab(is_keyboard, is_mouse);
                        out.escape_completed = Some(snap.escape_gen);
                        out.release_local_keys = true;
                        out.release_local_buttons = true;
                    }
                    Err(e) => {
                        warn!(device = %label, error = ?e, "EVIOCGRAB ungrab failed after escape; will retry");
                        self.pending_ungrab_gen = Some(snap.escape_gen);
                        self.ungrab_retries = 0;
                    }
                }
            } else {
                self.commit_ungrab(is_keyboard, is_mouse);
                out.escape_completed = Some(snap.escape_gen);
                out.release_local_keys = true;
                out.release_local_buttons = true;
            }
        }
        if self.pending_ungrab_gen.is_some() {
            return out;
        }
        if snap.mask_seq > self.last_mask_seq {
            if snap.mask.is_any() && !allow_grab {
                // 其他设备尚未完成本次逃生释放：暂缓应用非空掩码，保留 `last_mask_seq` 待释放完成后自动补抓。
                return out;
            }
            self.last_mask_seq = snap.mask_seq;
            let prev = self.plan;
            let new_plan = DeviceRoutePlan::for_device(is_keyboard, is_mouse, snap.mask);
            let want = new_plan.grab_device;
            if want != self.is_grabbed {
                let res = if want { dev.grab() } else { dev.ungrab() };
                match res {
                    Ok(()) => {
                        self.is_grabbed = want;
                        self.plan = new_plan;
                        debug!(device = %label, grabbed = want, "updated EVIOCGRAB");
                    }
                    Err(e) => {
                        warn!(device = %label, want, error = ?e, "EVIOCGRAB ioctl failed");
                        if !want && self.is_grabbed {
                            self.pending_ungrab_gen = Some(self.last_escape_gen);
                            self.ungrab_retries = 0;
                        }
                        self.apply_grab_failure(is_keyboard, is_mouse);
                    }
                }
            } else {
                self.plan = new_plan;
            }
            if prev.reinject_keyboard && !self.plan.reinject_keyboard {
                out.release_local_keys = true;
            }
            if prev.reinject_pointer && !self.plan.reinject_pointer {
                out.release_local_buttons = true;
            }
        }
        out
    }

    fn commit_ungrab(&mut self, is_keyboard: bool, is_mouse: bool) {
        self.is_grabbed = false;
        self.pending_ungrab_gen = None;
        self.ungrab_retries = 0;
        self.plan = DeviceRoutePlan::for_device(is_keyboard, is_mouse, GrabMask::NONE);
    }

    /// 重试未完成的 `ungrab`；返回 `(completed_gen, exhausted)`，`exhausted == true` 表示需关闭设备兜底。
    pub(crate) fn retry_pending_ungrab<D: CaptureDeviceStream>(
        &mut self,
        is_keyboard: bool,
        is_mouse: bool,
        dev: &mut D,
        label: &str,
    ) -> (Option<u64>, bool) {
        let Some(esc_gen) = self.pending_ungrab_gen else {
            return (None, false);
        };
        if !self.is_grabbed {
            self.pending_ungrab_gen = None;
            self.ungrab_retries = 0;
            return (Some(esc_gen), false);
        }
        match dev.ungrab() {
            Ok(()) => {
                self.commit_ungrab(is_keyboard, is_mouse);
                (Some(esc_gen), false)
            }
            Err(e) => {
                self.ungrab_retries = self.ungrab_retries.saturating_add(1);
                let exhausted = self.ungrab_retries >= MAX_UNGRAB_RETRIES;
                warn!(
                    device = %label,
                    retries = self.ungrab_retries,
                    exhausted,
                    error = ?e,
                    "EVIOCGRAB ungrab retry failed"
                );
                (None, exhausted)
            }
        }
    }

    fn apply_grab_failure(&mut self, is_keyboard: bool, is_mouse: bool) {
        let fallback = if self.is_grabbed { GrabMask::BOTH } else { GrabMask::NONE };
        self.plan = DeviceRoutePlan::for_device(is_keyboard, is_mouse, fallback);
    }

    pub(crate) fn decide(&self, event: &InputEvent) -> RouteDecision {
        self.plan.decide(event)
    }
}

/// 串行化递增全局 `escape_gen` 并归零掩码，同时通过无阻塞 `watch` 通知捕获主循环。
pub(crate) fn publish_escape(control_tx: &watch::Sender<ControlSnapshot>, escape_tx: &watch::Sender<u64>) -> u64 {
    let mut new_gen = 0u64;
    control_tx.send_modify(|snap| {
        snap.escape_gen = snap.escape_gen.wrapping_add(1);
        snap.mask = GrabMask::NONE;
        new_gen = snap.escape_gen;
    });
    escape_tx.send_if_modified(|g| {
        if new_gen > *g {
            *g = new_gen;
            true
        } else {
            false
        }
    });
    new_gen
}

fn send_escape_releases(released: &[u16], tx: &mpsc::Sender<TaggedEvent>, generation: u64, label: &str) -> usize {
    let mut sent = 0usize;
    for &code in released {
        let event = CaptureEvent::Input(InputEvent::Key { code, pressed: false });
        match tx.try_send(TaggedEvent { generation, event }) {
            Ok(()) => sent += 1,
            Err(mpsc::error::TrySendError::Full(_)) => {
                debug!(device = %label, "escape release queue full; relying on upper-layer KeyGuard");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => break,
        }
    }
    sent
}

struct VirtualReinjectState<R> {
    device: Option<R>,
    open_failed: bool,
    held_keys: BTreeSet<u16>,
    held_buttons: BTreeSet<u16>,
}

impl<R: LocalReinjector> VirtualReinjectState<R> {
    fn new() -> Self {
        Self { device: None, open_failed: false, held_keys: BTreeSet::new(), held_buttons: BTreeSet::new() }
    }

    fn reset_device(&mut self) {
        self.device = None;
        self.open_failed = false;
        self.held_keys.clear();
        self.held_buttons.clear();
    }

    fn emit<F: ReinjectorFactory<Device = R>>(&mut self, factory: &mut F, event: InputEvent, label: &str) {
        if self.device.is_none() && !self.open_failed {
            match factory.open() {
                Ok(dev) => self.device = Some(dev),
                Err(e) => {
                    self.open_failed = true;
                    warn!(device = %label, error = %e, "failed to open uinput for local re-injection");
                }
            }
        }
        let Some(dev) = self.device.as_mut() else { return };
        match dev.emit(event) {
            Ok(()) => match event {
                InputEvent::Key { code, pressed } => {
                    if pressed {
                        self.held_keys.insert(code);
                    } else {
                        self.held_keys.remove(&code);
                    }
                }
                InputEvent::MouseButton { button, pressed } => {
                    if pressed {
                        self.held_buttons.insert(button);
                    } else {
                        self.held_buttons.remove(&button);
                    }
                }
                _ => {}
            },
            Err(e) => {
                warn!(device = %label, error = %e, "failed to re-inject ungrabbed modality locally");
                if matches!(
                    event,
                    InputEvent::Key { pressed: false, .. } | InputEvent::MouseButton { pressed: false, .. }
                ) {
                    // 松键回注失败时直接销毁虚拟设备以防卡键，后续按需重建。
                    self.reset_device();
                }
            }
        }
    }

    fn release_held(&mut self, release_keys: bool, release_buttons: bool, label: &str) {
        let keys: Vec<u16> = if release_keys { self.held_keys.iter().copied().collect() } else { Vec::new() };
        let buttons: Vec<u16> = if release_buttons { self.held_buttons.iter().copied().collect() } else { Vec::new() };
        if keys.is_empty() && buttons.is_empty() {
            return;
        }
        if let Some(dev) = self.device.as_mut()
            && let Err(e) = dev.release_held(&keys, &buttons)
        {
            warn!(device = %label, error = %e, "virtual key release failed; closing virtual device to force release");
            self.reset_device();
            return;
        }
        if release_keys {
            self.held_keys.clear();
        }
        if release_buttons {
            self.held_buttons.clear();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_and_ack<D: CaptureDeviceStream, R: LocalReinjector>(
    core: &mut DeviceTaskCore,
    reinject: &mut VirtualReinjectState<R>,
    is_keyboard: bool,
    is_mouse: bool,
    snap: ControlSnapshot,
    allow_grab: bool,
    stream: &mut D,
    label: &str,
    release_state: &DeviceReleaseState,
    release_notify: &Notify,
) {
    let outcome = core.apply_snapshot(is_keyboard, is_mouse, snap, allow_grab, stream, label);
    reinject.release_held(outcome.release_local_keys, outcome.release_local_buttons, label);
    if let Some(esc_gen) = outcome.escape_completed {
        release_state.ack_escape(esc_gen);
        release_notify.notify_waiters();
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_device_task<D: CaptureDeviceStream, F: ReinjectorFactory>(
    label: String,
    is_keyboard: bool,
    is_mouse: bool,
    mut stream: D,
    mut factory: F,
    tx: mpsc::Sender<TaggedEvent>,
    control_tx: watch::Sender<ControlSnapshot>,
    mut control_rx: watch::Receiver<ControlSnapshot>,
    escape_tx: watch::Sender<u64>,
    release_state: Arc<DeviceReleaseState>,
    all_states: Arc<[Arc<DeviceReleaseState>]>,
    release_notify: Arc<Notify>,
) {
    let _exit_guard = DeviceExitGuard { state: release_state.clone(), notify: release_notify.clone() };
    let mut translator = EvdevTranslator::new();
    let mut batch = Vec::with_capacity(8);
    let mut escape = EscapeHotkeyDetector::new();
    let mut core = DeviceTaskCore::new(is_keyboard, is_mouse);
    let mut reinject = VirtualReinjectState::new();

    loop {
        let release_wait = release_notify.notified();
        tokio::pin!(release_wait);
        release_wait.as_mut().enable();
        let cur_snap = *control_rx.borrow();
        let has_deferred = core.has_deferred_mask(cur_snap);
        if has_deferred && all_devices_released(&all_states, cur_snap.escape_gen) {
            apply_and_ack(
                &mut core,
                &mut reinject,
                is_keyboard,
                is_mouse,
                cur_snap,
                true,
                &mut stream,
                &label,
                &release_state,
                &release_notify,
            );
            continue;
        }
        tokio::select! {
            biased;
            changed = control_rx.changed() => {
                if changed.is_err() { break; }
                let snap = *control_rx.borrow_and_update();
                let allow_grab = all_devices_released(&all_states, snap.escape_gen);
                apply_and_ack(&mut core, &mut reinject, is_keyboard, is_mouse, snap, allow_grab, &mut stream, &label, &release_state, &release_notify);
            }
            _ = &mut release_wait, if has_deferred => {}
            _ = tokio::time::sleep(UNGRAB_RETRY_INTERVAL), if core.pending_ungrab_gen.is_some() => {
                let (completed, exhausted) = core.retry_pending_ungrab(is_keyboard, is_mouse, &mut stream, &label);
                if let Some(esc_gen) = completed {
                    reinject.release_held(true, true, &label);
                    release_state.ack_escape(esc_gen);
                    release_notify.notify_waiters();
                    let snap = *control_rx.borrow();
                    let allow_grab = all_devices_released(&all_states, snap.escape_gen);
                    apply_and_ack(&mut core, &mut reinject, is_keyboard, is_mouse, snap, allow_grab, &mut stream, &label, &release_state, &release_notify);
                } else if exhausted {
                    warn!(device = %label, "exhausted EVIOCGRAB ungrab retries; closing device fd to release grab");
                    reinject.release_held(true, true, &label);
                    break;
                }
            }
            ev = stream.next_raw_event() => {
                let raw = match ev {
                    Ok(raw) => raw,
                    Err(e) => { warn!(device = %label, error = ?e, "input device read error"); break; }
                };
                if raw.event_type() == EventType::KEY
                    && let Some(pressed) = match raw.value() { 0 => Some(false), 1 => Some(true), _ => None }
                    && escape.on_key(raw.code(), pressed)
                {
                    warn!(device = %label, "EMERGENCY ESCAPE (LeftCtrl+LeftAlt+Backspace): releasing all grabs");
                    let generation = publish_escape(&control_tx, &escape_tx);
                    let released: Vec<u16> =
                        escape.held_keys().codes().into_iter().filter(|c| *c != raw.code()).collect();
                    let _ = send_escape_releases(&released, &tx, generation, &label);
                    let snap = *control_rx.borrow_and_update();
                    apply_and_ack(&mut core, &mut reinject, is_keyboard, is_mouse, snap, false, &mut stream, &label, &release_state, &release_notify);
                    continue;
                }
                batch.clear();
                translator.push(raw, &mut batch);
                let tag_gen = core.last_escape_gen;
                for event in batch.drain(..) {
                    match core.decide(&event) {
                        RouteDecision::Emit => match tx.try_send(TaggedEvent {
                            generation: tag_gen,
                            event: CaptureEvent::Input(event),
                        }) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                debug!(device = %label, "capture event queue full, dropping event");
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => return,
                        },
                        RouteDecision::ReinjectLocal => reinject.emit(&mut factory, event, &label),
                        RouteDecision::Drop => {}
                    }
                }
            }
        }
    }
    if core.is_grabbed {
        let _ = stream.ungrab();
    }
    reinject.release_held(true, true, &label);
}
