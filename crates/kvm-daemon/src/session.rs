//! 会话状态机（sans-IO：不碰网络、不碰设备，只吃事件、吐动作）。
//!
//! 主循环把三类输入喂给它：本地捕获到的输入、对端发来的帧、定时器滴答；
//! 它返回一组 [`Action`]（发帧 / 注入 / 抓取开关 / 断开），由主循环去执行。
//! 这样所有“切换、回环、卡键、心跳”的规则都能在单元测试里毫秒级验证。
//!
//! 三个互斥状态：
//! - `Idle`：本机正常使用；
//! - `Capturing`：本机控制对端，本地输入被抓取并转发，收到的远端输入一律丢弃（防回环）；
//! - `Emulating`：对端控制本机，收到的输入注入系统，本地捕获不上报。

use std::collections::HashSet;
use std::time::{Duration, Instant};

use kvm_event::InputEvent;
use kvm_event::keycode::Hotkey;
use kvm_proto::{Frame, PROTOCOL_VERSION};
use tracing::{debug, info, warn};

use crate::guard::KeyGuard;

pub const PING_INTERVAL: Duration = Duration::from_secs(1);
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    Capturing,
    Emulating,
}

/// 等待“本地所有键松开”后才执行的切换动作。
///
/// 如果按下热键的瞬间就抓取设备，桌面已经收到了 Ctrl/Alt 的按下却永远收不到抬起，
/// 本机会卡键；所以先记下意图，等手指全部离开键盘再真正抓取/释放。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    None,
    GrabAndEnter,
    Ungrab,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisconnectReason {
    HeartbeatTimeout,
    VersionMismatch(u16),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Send(Frame),
    Inject(InputEvent),
    SetGrab(bool),
    Disconnect(DisconnectReason),
}

pub struct Session {
    state: State,
    pending: Pending,
    hotkey: Hotkey,
    /// 同时发起控制时谁赢（一端 true 一端 false，由监听方/连接方决定）。
    priority: bool,
    peer_ready: bool,
    /// 本机物理上正按住的键/按钮（用于热键识别和“等待松开”）。
    held: HashSet<u16>,
    /// 我们转发给对端、对端尚未收到抬起的键。
    sent: KeyGuard,
    /// 我们注入本机、尚未抬起的键。
    injected: KeyGuard,
    grabbed: bool,
    /// 本机作为控制方时的 Enter 序号。
    serial: u32,
    /// 对端作为控制方时的 Enter 序号。
    remote_serial: u32,
    seq: u32,
    epoch: Instant,
    last_rx: Instant,
    last_ping: Instant,
    ping_nonce: u64,
    ping_inflight: Option<(u64, Instant)>,
    rtt: Option<Duration>,
}

impl Session {
    pub fn new(hotkey: Hotkey, priority: bool, now: Instant) -> Self {
        Self {
            state: State::Idle,
            pending: Pending::None,
            hotkey,
            priority,
            peer_ready: false,
            held: HashSet::new(),
            sent: KeyGuard::new(),
            injected: KeyGuard::new(),
            grabbed: false,
            serial: 0,
            remote_serial: 0,
            seq: 0,
            epoch: now,
            last_rx: now,
            last_ping: now,
            ping_nonce: 0,
            ping_inflight: None,
            rtt: None,
        }
    }

    pub fn start(&mut self) -> Vec<Action> {
        vec![Action::Send(Frame::Hello { version: PROTOCOL_VERSION })]
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn is_grabbed(&self) -> bool {
        self.grabbed
    }

    pub fn rtt(&self) -> Option<Duration> {
        self.rtt
    }

    /// 本地捕获到一个输入事件。
    pub fn on_local_input(&mut self, ev: InputEvent, now: Instant) -> Vec<Action> {
        let mut out = Vec::new();
        let mut hotkey_fired = false;
        if let Some((_, code, pressed)) = ev.press_state() {
            if pressed {
                let newly = self.held.insert(code);
                hotkey_fired =
                    newly && self.hotkey.contains(code) && self.hotkey.is_satisfied(|k| self.held.contains(&k));
            } else {
                self.held.remove(&code);
            }
        }

        if hotkey_fired {
            self.on_hotkey(&mut out);
        } else if self.state == State::Capturing && self.pending == Pending::None {
            // 切换前就按住、切换后才松开的键，对端从没见过按下，直接丢弃这个抬起。
            if self.sent.track(&ev) {
                out.push(self.input_frame(ev, now));
            }
        }
        self.try_complete_pending(&mut out);
        out
    }

    /// 收到对端的一帧。
    pub fn on_frame(&mut self, frame: Frame, now: Instant) -> Vec<Action> {
        let mut out = Vec::new();
        self.last_rx = now;
        match frame {
            Frame::Hello { version } => {
                if version != PROTOCOL_VERSION {
                    warn!(version, "peer protocol version mismatch");
                    out.extend(self.on_disconnect());
                    out.push(Action::Disconnect(DisconnectReason::VersionMismatch(version)));
                } else {
                    self.peer_ready = true;
                }
            }
            Frame::Ping { nonce } => out.push(Action::Send(Frame::Pong { nonce })),
            Frame::Pong { nonce } => {
                if let Some((n, sent_at)) = self.ping_inflight
                    && n == nonce
                {
                    self.rtt = Some(now - sent_at);
                    self.ping_inflight = None;
                }
            }
            Frame::Enter { serial } => match self.state {
                State::Idle => {
                    if self.pending == Pending::GrabAndEnter {
                        if self.priority {
                            debug!("both sides requested control; we have priority");
                            return out;
                        }
                        self.pending = Pending::None;
                    }
                    self.become_emulating(serial, &mut out);
                }
                State::Emulating => {
                    self.remote_serial = serial;
                    out.push(Action::Send(Frame::Ack { serial }));
                }
                State::Capturing => {
                    if self.priority {
                        debug!("both sides requested control; we have priority");
                        return out;
                    }
                    info!("peer took control concurrently; yielding");
                    self.leave_capturing(false, &mut out);
                    self.become_emulating(serial, &mut out);
                }
            },
            Frame::Ack { serial } => {
                if self.state == State::Capturing && serial == self.serial {
                    debug!(serial, "peer acknowledged control");
                }
            }
            Frame::Leave { serial } => match self.state {
                State::Emulating if serial == self.remote_serial => {
                    info!("peer released control");
                    self.release_injected(&mut out);
                    self.state = State::Idle;
                }
                State::Capturing if serial == self.serial => {
                    info!("peer kicked us out; returning to local control");
                    self.leave_capturing(false, &mut out);
                }
                _ => debug!(serial, "ignoring stale Leave"),
            },
            Frame::Input { event, .. } => {
                // 只有 Emulating 才注入；Idle/Capturing 下收到的远端输入直接丢弃，切断回环。
                if self.state == State::Emulating && self.injected.track(&event) {
                    out.push(Action::Inject(event));
                }
            }
            // 新版多设备协议帧由后续的群组状态机处理；当前 1:1 会话保持忽略且不改变既有行为。
            Frame::PeerHello { .. }
            | Frame::PointerEnter { .. }
            | Frame::PointerLeave { .. }
            | Frame::FocusAcquire { .. }
            | Frame::FocusRelease { .. }
            | Frame::ControlRevoked { .. }
            | Frame::Handoff { .. }
            | Frame::DisplayGroupUpdate(_)
            | Frame::LayoutSnapshot { .. }
            | Frame::LayoutDigest { .. }
            | Frame::LayoutRequest
            | Frame::MembershipSync { .. }
            | Frame::ClipboardOffer { .. }
            | Frame::ClipboardFetch { .. } => {
                debug!("ignoring multi-device frame in 1:1 session");
            }
        }
        // 被踢出/让出控制时可能留下“待释放抓取”，如果本地此刻没按键就立即执行
        self.try_complete_pending(&mut out);
        out
    }

    /// 定时器滴答：发心跳、检测超时。
    pub fn on_tick(&mut self, now: Instant) -> Vec<Action> {
        let mut out = Vec::new();
        if now.duration_since(self.last_rx) > HEARTBEAT_TIMEOUT {
            warn!("heartbeat timeout");
            out.extend(self.on_disconnect());
            out.push(Action::Disconnect(DisconnectReason::HeartbeatTimeout));
            return out;
        }
        if now.duration_since(self.last_ping) >= PING_INTERVAL {
            self.last_ping = now;
            self.ping_nonce += 1;
            if self.ping_inflight.is_none() {
                self.ping_inflight = Some((self.ping_nonce, now));
            }
            let nonce = self.ping_inflight.map(|(n, _)| n).unwrap_or(self.ping_nonce);
            out.push(Action::Send(Frame::Ping { nonce }));
        }
        out
    }

    /// 连接断开（或即将断开）。幂等：释放注入的键、归还抓取，回到 Idle。
    pub fn on_disconnect(&mut self) -> Vec<Action> {
        let mut out = Vec::new();
        self.release_injected(&mut out);
        self.sent.release_all();
        self.state = State::Idle;
        self.pending = Pending::None;
        if self.grabbed {
            self.grabbed = false;
            out.push(Action::SetGrab(false));
        }
        out
    }

    fn on_hotkey(&mut self, out: &mut Vec<Action>) {
        if self.pending != Pending::None {
            return;
        }
        match self.state {
            State::Idle => {
                if !self.peer_ready {
                    warn!("hotkey pressed but peer handshake not finished");
                    return;
                }
                info!("hotkey: switching to remote after all keys are released");
                self.pending = Pending::GrabAndEnter;
            }
            State::Capturing => {
                info!("hotkey: returning to local control");
                self.leave_capturing(true, out);
            }
            State::Emulating => {
                info!("hotkey on controlled side: taking back local control");
                self.release_injected(out);
                out.push(Action::Send(Frame::Leave { serial: self.remote_serial }));
                self.state = State::Idle;
            }
        }
    }

    fn leave_capturing(&mut self, notify_peer: bool, out: &mut Vec<Action>) {
        let releases = self.sent.release_all();
        if notify_peer {
            let now = Instant::now().max(self.epoch);
            for ev in releases {
                out.push(self.input_frame(ev, now));
            }
            out.push(Action::Send(Frame::Leave { serial: self.serial }));
        }
        self.state = State::Idle;
        if self.grabbed {
            self.pending = Pending::Ungrab;
        }
    }

    fn become_emulating(&mut self, serial: u32, out: &mut Vec<Action>) {
        self.state = State::Emulating;
        self.remote_serial = serial;
        out.push(Action::Send(Frame::Ack { serial }));
        info!(serial, "peer is now controlling this machine");
    }

    fn release_injected(&mut self, out: &mut Vec<Action>) {
        out.extend(self.injected.release_all().into_iter().map(Action::Inject));
    }

    fn try_complete_pending(&mut self, out: &mut Vec<Action>) {
        if !self.held.is_empty() {
            return;
        }
        match std::mem::replace(&mut self.pending, Pending::None) {
            Pending::None => {}
            Pending::GrabAndEnter => {
                if self.state == State::Idle {
                    self.serial = self.serial.wrapping_add(1);
                    if !self.grabbed {
                        self.grabbed = true;
                        out.push(Action::SetGrab(true));
                    }
                    out.push(Action::Send(Frame::Enter { serial: self.serial }));
                    self.state = State::Capturing;
                    info!(serial = self.serial, "now controlling the peer");
                }
            }
            Pending::Ungrab => {
                if self.grabbed && self.state != State::Capturing {
                    self.grabbed = false;
                    out.push(Action::SetGrab(false));
                }
            }
        }
    }

    fn input_frame(&mut self, event: InputEvent, now: Instant) -> Action {
        self.seq = self.seq.wrapping_add(1);
        let ts_us = now.saturating_duration_since(self.epoch).as_micros() as u64;
        Action::Send(Frame::Input { seq: self.seq, ts_us, event })
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
