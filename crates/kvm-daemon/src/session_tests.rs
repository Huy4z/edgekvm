use super::*;
use kvm_event::keycode::*;
use kvm_event::{PressKind, ScrollAxis};

fn hk() -> Hotkey {
    Hotkey::parse("LEFTCTRL+LEFTALT+SPACE").unwrap()
}
fn key(code: u16, pressed: bool) -> InputEvent {
    InputEvent::Key { code, pressed }
}
fn sends(actions: &[Action]) -> Vec<Frame> {
    actions.iter().filter_map(|a| if let Action::Send(f) = a { Some(f.clone()) } else { None }).collect()
}
fn ready_session(priority: bool, now: Instant) -> Session {
    let mut s = Session::new(hk(), priority, now);
    s.on_frame(Frame::Hello { version: PROTOCOL_VERSION }, now);
    s
}
fn press_hotkey(s: &mut Session, now: Instant) -> Vec<Action> {
    let mut out = Vec::new();
    for k in [KEY_LEFTCTRL, KEY_LEFTALT, KEY_SPACE] {
        out.extend(s.on_local_input(key(k, true), now));
    }
    for k in [KEY_SPACE, KEY_LEFTALT, KEY_LEFTCTRL] {
        out.extend(s.on_local_input(key(k, false), now));
    }
    out
}

#[test]
fn hotkey_waits_for_release_before_grabbing() {
    let now = Instant::now();
    let mut s = ready_session(true, now);
    s.on_local_input(key(KEY_LEFTCTRL, true), now);
    s.on_local_input(key(KEY_LEFTALT, true), now);
    let a = s.on_local_input(key(KEY_SPACE, true), now);
    assert!(a.is_empty(), "must not grab while keys are held: {a:?}");
    assert_eq!(s.state(), State::Idle);
    s.on_local_input(key(KEY_SPACE, false), now);
    s.on_local_input(key(KEY_LEFTALT, false), now);
    let a = s.on_local_input(key(KEY_LEFTCTRL, false), now);
    assert_eq!(a, vec![Action::SetGrab(true), Action::Send(Frame::Enter { serial: 1 })]);
    assert_eq!(s.state(), State::Capturing);

    let a = s.on_local_input(InputEvent::MouseMotion { dx: 3, dy: -2 }, now);
    assert!(matches!(sends(&a)[..], [Frame::Input { event: InputEvent::MouseMotion { dx: 3, dy: -2 }, .. }]));
}

#[test]
fn hotkey_ignored_before_handshake() {
    let now = Instant::now();
    let mut s = Session::new(hk(), true, now);
    let a = press_hotkey(&mut s, now);
    assert!(a.is_empty());
    assert_eq!(s.state(), State::Idle);
}

#[test]
fn leaving_releases_remote_keys_then_ungrabs_after_local_release() {
    let now = Instant::now();
    let mut s = ready_session(true, now);
    press_hotkey(&mut s, now);
    assert_eq!(s.state(), State::Capturing);

    // 远端按住 Shift 不放，然后本地按热键切回
    s.on_local_input(key(KEY_LEFTSHIFT, true), now);
    let mut a = Vec::new();
    for k in [KEY_LEFTCTRL, KEY_LEFTALT, KEY_SPACE] {
        a.extend(s.on_local_input(key(k, true), now));
    }
    let frames = sends(&a);
    // Shift/Ctrl/Alt 的按下被转发，热键的最后一键 Space 不转发；随后合成 3 个抬起，再发 Leave
    let ups: Vec<u16> = frames
        .iter()
        .filter_map(|f| match f {
            Frame::Input { event: InputEvent::Key { code, pressed: false }, .. } => Some(*code),
            _ => None,
        })
        .collect();
    let mut sorted = ups.clone();
    sorted.sort();
    assert_eq!(sorted, vec![KEY_LEFTCTRL, KEY_LEFTSHIFT, KEY_LEFTALT]);
    assert_eq!(frames.last(), Some(&Frame::Leave { serial: 1 }));
    assert!(!frames.iter().any(|f| matches!(f, Frame::Input { event: InputEvent::Key { code: KEY_SPACE, .. }, .. })));
    assert_eq!(s.state(), State::Idle);
    assert!(s.is_grabbed(), "still grabbed until keys are released");

    let mut a = Vec::new();
    for k in [KEY_SPACE, KEY_LEFTALT, KEY_LEFTCTRL, KEY_LEFTSHIFT] {
        a.extend(s.on_local_input(key(k, false), now));
    }
    assert_eq!(a, vec![Action::SetGrab(false)], "no frames leak to peer after Leave");
}

#[test]
fn emulating_injects_and_disconnect_releases_stuck_keys() {
    let now = Instant::now();
    let mut s = ready_session(false, now);
    let a = s.on_frame(Frame::Enter { serial: 9 }, now);
    assert_eq!(a, vec![Action::Send(Frame::Ack { serial: 9 })]);
    let input = |event| Frame::Input { seq: 1, ts_us: 0, event };
    s.on_frame(input(key(KEY_LEFTCTRL, true)), now);
    s.on_frame(input(InputEvent::MouseButton { button: BTN_LEFT, pressed: true }), now);
    let a = s.on_frame(input(InputEvent::MouseScroll { axis: ScrollAxis::Vertical, value: 1 }), now);
    assert_eq!(a.len(), 1);

    let a = s.on_disconnect();
    assert_eq!(
        a,
        vec![
            Action::Inject(key(KEY_LEFTCTRL, false)),
            Action::Inject(InputEvent::MouseButton { button: BTN_LEFT, pressed: false }),
        ]
    );
    assert_eq!(s.state(), State::Idle);
    assert!(s.on_disconnect().is_empty(), "idempotent");
}

#[test]
fn remote_input_dropped_unless_emulating() {
    let now = Instant::now();
    let mut s = ready_session(true, now);
    let f = Frame::Input { seq: 1, ts_us: 0, event: key(KEY_A, true) };
    assert!(s.on_frame(f.clone(), now).is_empty(), "Idle drops");
    press_hotkey(&mut s, now);
    assert_eq!(s.state(), State::Capturing);
    assert!(s.on_frame(f, now).is_empty(), "Capturing drops (feedback loop guard)");
}

#[test]
fn heartbeat_timeout_ungrabs() {
    let t0 = Instant::now();
    let mut s = ready_session(true, t0);
    press_hotkey(&mut s, t0);
    assert!(s.is_grabbed());
    let a = s.on_tick(t0 + Duration::from_millis(1500));
    assert!(matches!(sends(&a)[..], [Frame::Ping { .. }]));
    let a = s.on_tick(t0 + HEARTBEAT_TIMEOUT + Duration::from_millis(1));
    assert_eq!(a, vec![Action::SetGrab(false), Action::Disconnect(DisconnectReason::HeartbeatTimeout)]);
    assert_eq!(s.state(), State::Idle);
}

#[test]
fn ping_pong_measures_rtt() {
    let t0 = Instant::now();
    let mut s = ready_session(true, t0);
    let a = s.on_tick(t0 + PING_INTERVAL);
    let nonce = match sends(&a)[..] {
        [Frame::Ping { nonce }] => nonce,
        _ => panic!("{a:?}"),
    };
    s.on_frame(Frame::Pong { nonce }, t0 + PING_INTERVAL + Duration::from_millis(4));
    assert_eq!(s.rtt(), Some(Duration::from_millis(4)));
}

#[test]
fn controlled_side_can_kick_controller() {
    let now = Instant::now();
    let mut a = ready_session(true, now);
    let mut b = ready_session(false, now);
    let out = press_hotkey(&mut a, now);
    for f in sends(&out) {
        b.on_frame(f, now);
    }
    assert_eq!(b.state(), State::Emulating);
    b.on_frame(Frame::Input { seq: 1, ts_us: 0, event: key(KEY_A, true) }, now);

    let out = press_hotkey(&mut b, now);
    assert!(out.contains(&Action::Inject(key(KEY_A, false))));
    assert_eq!(b.state(), State::Idle);
    let mut back = Vec::new();
    for f in sends(&out) {
        back.extend(a.on_frame(f, now));
    }
    assert_eq!(a.state(), State::Idle);
    assert_eq!(back, vec![Action::SetGrab(false)]);
}

#[test]
fn concurrent_enter_resolves_to_single_controller() {
    let now = Instant::now();
    let mut a = ready_session(true, now);
    let mut b = ready_session(false, now);
    let fa = sends(&press_hotkey(&mut a, now));
    let fb = sends(&press_hotkey(&mut b, now));
    assert_eq!(a.state(), State::Capturing);
    assert_eq!(b.state(), State::Capturing);
    let mut back_to_a = Vec::new();
    for f in fa {
        back_to_a.extend(sends(&b.on_frame(f, now)));
    }
    for f in fb {
        a.on_frame(f, now);
    }
    for f in back_to_a {
        a.on_frame(f, now);
    }
    assert_eq!(a.state(), State::Capturing);
    assert_eq!(b.state(), State::Emulating);
}

/// 不变量：任意随机操作序列后断线，被控端注入的键必须全部抬起，控制端必须释放抓取。
#[test]
fn random_sequences_never_leave_stuck_keys() {
    struct Peer {
        s: Session,
        grabbed: bool,
        injected: HashSet<(PressKind, u16)>,
    }
    fn apply(p: &mut Peer, actions: Vec<Action>, outbox: &mut Vec<Frame>) {
        for a in actions {
            match a {
                Action::Send(f) => outbox.push(f),
                Action::SetGrab(g) => p.grabbed = g,
                Action::Inject(ev) => {
                    if let Some((k, c, pressed)) = ev.press_state() {
                        if pressed {
                            p.injected.insert((k, c));
                        } else {
                            p.injected.remove(&(k, c));
                        }
                    }
                }
                Action::Disconnect(_) => {}
            }
        }
    }

    let mut rng: u64 = 0xC0FFEE;
    let mut rand = move |n: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % n
    };
    let keys = [KEY_A, KEY_Z, KEY_LEFTSHIFT, KEY_LEFTCTRL, KEY_LEFTALT, KEY_SPACE];
    let now = Instant::now();

    for _round in 0..300 {
        let mk = |prio| Peer { s: ready_session(prio, now), grabbed: false, injected: HashSet::new() };
        let mut peers = [mk(true), mk(false)];
        let mut held: [HashSet<u16>; 2] = [HashSet::new(), HashSet::new()];
        let mut wires: [Vec<Frame>; 2] = [Vec::new(), Vec::new()]; // wires[i] = 发往 i 的帧

        for _ in 0..200 {
            let who = rand(2) as usize;
            let op = rand(10);
            let mut out = Vec::new();
            if op < 6 {
                let k = keys[rand(keys.len() as u64) as usize];
                let pressed = !held[who].contains(&k);
                if pressed {
                    held[who].insert(k);
                } else {
                    held[who].remove(&k);
                }
                let acts = peers[who].s.on_local_input(key(k, pressed), now);
                apply(&mut peers[who], acts, &mut out);
            } else if op < 7 {
                let acts = peers[who]
                    .s
                    .on_local_input(InputEvent::MouseButton { button: BTN_LEFT, pressed: rand(2) == 0 }, now);
                apply(&mut peers[who], acts, &mut out);
            } else {
                // 投递若干在途帧（TCP 语义：保序）
                let n = rand(4) as usize + 1;
                let take: Vec<Frame> = wires[who].drain(..n.min(wires[who].len())).collect();
                for f in take {
                    let acts = peers[who].s.on_frame(f, now);
                    apply(&mut peers[who], acts, &mut out);
                }
            }
            wires[1 - who].extend(out);

            // 不变量：任一时刻至多一端处于 Capturing 且对端已确认 Emulating 后不会双控
            for p in &peers {
                if p.s.state() != State::Emulating {
                    assert!(p.injected.is_empty(), "keys injected while not emulating");
                }
            }
        }

        for p in &mut peers {
            let acts = p.s.on_disconnect();
            apply(p, acts, &mut Vec::new());
            assert!(p.injected.is_empty(), "stuck keys after disconnect");
            assert!(!p.grabbed, "devices still grabbed after disconnect");
            assert_eq!(p.s.state(), State::Idle);
        }
    }
}
