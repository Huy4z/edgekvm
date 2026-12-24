//! 单事件循环运行时：用 `tokio::select!` 把传输、平台捕获/注入、状态机和定时器拼在一起。
//!
//! 状态机只在这个协程内被独占修改，不需要任何 `Arc<Mutex<Session>>`。
//! 无论以何种原因退出（断线、心跳超时、发包队列满、捕获关闭、Ctrl+C），
//! 都保证先执行 `session.on_disconnect()` 归还抓取并释放全部已按下按键。

use std::time::{Duration, Instant};

use kvm_event::keycode::Hotkey;
use kvm_platform::{CaptureEvent, EdgeInputCapture, GrabMask, InputInjector};
use kvm_transport::{Connection, SendError};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::session::{Action, DisconnectReason, Session};

const TICK_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOutcome {
    PeerDisconnected,
    HeartbeatTimeout,
    VersionMismatch(u16),
    SendQueueFull,
    CaptureClosed,
    EscapeHotkey,
    Shutdown,
}

/// 在一条已鉴权的连接上运行完整会话，直到连接断开或收到关闭信号。
pub async fn run_session<C, E>(
    mut conn: Connection,
    capture: &mut C,
    emulation: &mut E,
    hotkey: Hotkey,
    priority: bool,
    mut shutdown: watch::Receiver<bool>,
) -> SessionOutcome
where
    C: EdgeInputCapture,
    E: InputInjector,
{
    if *shutdown.borrow() {
        return SessionOutcome::Shutdown;
    }

    let mut session = Session::new(hotkey, priority, Instant::now());
    let start_actions = session.start();
    if let Some(outcome) = apply_actions(&mut session, start_actions, &conn, capture, emulation) {
        return outcome;
    }

    let mut tick = tokio::time::interval(TICK_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;

            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    info!("shutdown requested; releasing grabs and keys");
                    cleanup(&mut session, capture, emulation);
                    return SessionOutcome::Shutdown;
                }
            }

            ev = capture.next_event() => {
                match ev {
                    Ok(CaptureEvent::Input(ev)) => {
                        let actions = session.on_local_input(ev, Instant::now());
                        if let Some(outcome) = apply_actions(&mut session, actions, &conn, capture, emulation) {
                            return outcome;
                        }
                    }
                    Ok(CaptureEvent::EscapeHotkeyTriggered) => {
                        warn!("escape hotkey triggered; releasing grabs and all keys");
                        cleanup(&mut session, capture, emulation);
                        return SessionOutcome::EscapeHotkey;
                    }
                    Ok(CaptureEvent::EdgeCrossed { edge_id, screen_id, edge, norm_pos_milli }) => {
                        debug!(%edge_id, %screen_id, ?edge, norm_pos_milli, "shared edge crossed (multi-device routing not active in 1:1 session)");
                    }
                    Ok(CaptureEvent::LocalActivity) => {
                        debug!("local physical input activity observed");
                    }
                    Ok(CaptureEvent::SessionReset) => {
                        warn!("capture session reset; releasing all injected keys and buttons");
                        if let Err(e) = emulation.release_all() {
                            warn!(error = %e, "failed to release all injected inputs after session reset");
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, "input capture stopped");
                        cleanup(&mut session, capture, emulation);
                        return SessionOutcome::CaptureClosed;
                    }
                }
            }

            frame = conn.recv() => {
                match frame {
                    Some(frame) => {
                        let prev_rtt = session.rtt();
                        let actions = session.on_frame(frame, Instant::now());
                        if let Some(rtt) = session.rtt()
                            && session.rtt() != prev_rtt
                        {
                            debug!(rtt_us = rtt.as_micros(), "peer heartbeat RTT");
                        }
                        if let Some(outcome) = apply_actions(&mut session, actions, &conn, capture, emulation) {
                            return outcome;
                        }
                    }
                    None => {
                        info!(peer = %conn.peer_addr, "peer disconnected");
                        cleanup(&mut session, capture, emulation);
                        return SessionOutcome::PeerDisconnected;
                    }
                }
            }

            _ = tick.tick() => {
                let actions = session.on_tick(Instant::now());
                if let Some(outcome) = apply_actions(&mut session, actions, &conn, capture, emulation) {
                    return outcome;
                }
            }
        }
    }
}

fn apply_actions<C, E>(
    session: &mut Session,
    actions: Vec<Action>,
    conn: &Connection,
    capture: &mut C,
    emulation: &mut E,
) -> Option<SessionOutcome>
where
    C: EdgeInputCapture,
    E: InputInjector,
{
    for action in actions {
        match action {
            Action::Send(frame) => {
                if let Err(err) = conn.try_send(frame) {
                    warn!(?err, "failed to enqueue frame; disconnecting session");
                    cleanup(session, capture, emulation);
                    return Some(match err {
                        SendError::Full => SessionOutcome::SendQueueFull,
                        SendError::Closed => SessionOutcome::PeerDisconnected,
                    });
                }
            }
            Action::Inject(ev) => {
                if let Err(e) = emulation.inject(ev) {
                    warn!(error = %e, ?ev, "failed to inject event");
                }
            }
            Action::SetGrab(grab) => {
                let mask = if grab { GrabMask::BOTH } else { GrabMask::NONE };
                if let Err(e) = capture.set_grab_mask(mask) {
                    warn!(error = %e, ?mask, "failed to update device grab mask");
                }
            }
            Action::Disconnect(reason) => {
                cleanup(session, capture, emulation);
                return Some(match reason {
                    DisconnectReason::HeartbeatTimeout => SessionOutcome::HeartbeatTimeout,
                    DisconnectReason::VersionMismatch(v) => SessionOutcome::VersionMismatch(v),
                });
            }
        }
    }
    None
}

fn cleanup<C, E>(session: &mut Session, capture: &mut C, emulation: &mut E)
where
    C: EdgeInputCapture,
    E: InputInjector,
{
    for action in session.on_disconnect() {
        match action {
            Action::Inject(ev) => {
                if let Err(e) = emulation.inject(ev) {
                    warn!(error = %e, ?ev, "cleanup inject failed");
                }
            }
            Action::SetGrab(grab) => {
                let mask = if grab { GrabMask::BOTH } else { GrabMask::NONE };
                if let Err(e) = capture.set_grab_mask(mask) {
                    warn!(error = %e, ?mask, "cleanup grab mask update failed");
                }
            }
            Action::Send(_) | Action::Disconnect(_) => {}
        }
    }
    if let Err(e) = emulation.release_all() {
        warn!(error = %e, "failed to release all injected keys/buttons during cleanup");
    }
}
