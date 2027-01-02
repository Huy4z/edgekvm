#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use kvm_core::{
    ControlChannel, CoreAction, FocusMode, GrabMask, HEARTBEAT_TIMEOUT, LocalSwitches, PING_INTERVAL,
    PeerDisconnectReason, PeerGroupEngine, PeerMessage, RevokeReason,
};
use kvm_event::keycode::{BTN_LEFT, BTN_RIGHT, KEY_A, KEY_LEFTCTRL};
use kvm_event::{DeviceId, InputEvent};
use kvm_layout::{DisplayGroup, GroupPlacement, Screen, ScreenId, ScreenKind, WorkspaceLayout};

fn dev(id: u8) -> DeviceId {
    DeviceId([id; 32])
}

fn single_group(id: u8, screen: &str, w: i32, h: i32) -> DisplayGroup {
    let mut g = DisplayGroup::new(
        dev(id),
        ScreenId::from(screen),
        vec![Screen { id: ScreenId::from(screen), x: 0, y: 0, w, h, scale_milli: 1000, kind: ScreenKind::Single }],
    );
    g.display_rev = 1;
    g
}

struct PeerGroup3 {
    engines: BTreeMap<u8, PeerGroupEngine>,
}

impl PeerGroup3 {
    fn new(now: Instant) -> Self {
        let mut engines = BTreeMap::new();
        let specs = [(1u8, "A", "a-main", 0), (2u8, "B", "b-main", 1000), (3u8, "C", "c-main", 2000)];
        for &(id, name, scr, my_x) in &specs {
            let mut eng = PeerGroupEngine::new(dev(id), name, single_group(id, scr, 1000, 800), now);
            for &(other_id, other_name, other_scr, other_x) in &specs {
                if other_id != id {
                    eng.pair_device(dev(other_id), other_name, vec![]);
                    eng.add_device_to_workspace(single_group(other_id, other_scr, 1000, 800), other_x - my_x, 0)
                        .unwrap();
                }
            }
            engines.insert(id, eng);
        }
        // Connect all pairs and sync canonical world layout (A@0, B@1000, C@2000).
        for &(id, _, _, _) in &specs {
            for &(other_id, _, _, _) in &specs {
                if other_id != id {
                    let _ = engines.get_mut(&id).unwrap().on_peer_connected(dev(other_id), now);
                }
            }
        }
        let canonical = PeerMessage::LayoutSnapshot(WorkspaceLayout {
            rev: 2,
            author_id: dev(3),
            placements: specs.iter().map(|&(id, _, _, x)| GroupPlacement { device_id: dev(id), x, y: 0 }).collect(),
        });
        for &(id, _, _, _) in &specs {
            let from = if id == 1 { dev(2) } else { dev(1) };
            let _ = engines.get_mut(&id).unwrap().on_message(from, canonical.clone(), now);
        }
        Self { engines }
    }

    fn deliver(&mut self, from: u8, actions: Vec<CoreAction>, now: Instant) -> Vec<(u8, CoreAction)> {
        let mut queue: Vec<(u8, CoreAction)> = actions.into_iter().map(|a| (from, a)).collect();
        let mut all = Vec::new();
        while !queue.is_empty() {
            let batch = std::mem::take(&mut queue);
            for (sender, act) in batch {
                all.push((sender, act.clone()));
                if let CoreAction::Send { to, message } = act {
                    let to_id = to.0[0];
                    if let Some(target) = self.engines.get_mut(&to_id) {
                        let next = target.on_message(dev(sender), message, now);
                        queue.extend(next.into_iter().map(|a| (to_id, a)));
                    }
                }
            }
        }
        all
    }
}

#[test]
fn last_active_wins_preemption_releases_only_displaced_peers_channel_keys() {
    let t0 = Instant::now();
    let mut group = PeerGroup3::new(t0);

    // B acquires both pointer and keyboard leases on A, presses KEY_LEFTCTRL + BTN_LEFT.
    let acts = group.engines.get_mut(&2).unwrap().set_focus_mode(FocusMode::Follow, t0);
    group.deliver(2, acts, t0);
    group.engines.get_mut(&2).unwrap().set_shortcut_move_cursor(true);
    let acts = group.engines.get_mut(&2).unwrap().switch_focus_to_device(dev(1), t0);
    group.deliver(2, acts, t0);

    let acts =
        group.engines.get_mut(&2).unwrap().on_local_input(InputEvent::Key { code: KEY_LEFTCTRL, pressed: true }, t0);
    group.deliver(2, acts, t0);
    let acts = group
        .engines
        .get_mut(&2)
        .unwrap()
        .on_local_input(InputEvent::MouseButton { button: BTN_LEFT, pressed: true }, t0);
    group.deliver(2, acts, t0);

    assert_eq!(group.engines[&1].incoming_keyboard_lease().map(|(d, _)| d), Some(dev(2)));
    assert_eq!(group.engines[&1].incoming_pointer_lease().map(|(d, _)| d), Some(dev(2)));

    // C acquires ONLY keyboard focus on A (shortcut_move_cursor = false) -> preempts B's keyboard ONLY!
    group.engines.get_mut(&3).unwrap().set_shortcut_move_cursor(false);
    let acts = group.engines.get_mut(&3).unwrap().switch_focus_to_device(dev(1), t0 + Duration::from_millis(10));
    let trace = group.deliver(3, acts, t0 + Duration::from_millis(10));

    // A must inject KEY_LEFTCTRL release for B, NOT BTN_LEFT release!
    assert!(trace.iter().any(|(who, act)| {
        *who == 1 && matches!(act, CoreAction::Inject(InputEvent::Key { code: KEY_LEFTCTRL, pressed: false }))
    }));
    assert!(!trace.iter().any(|(who, act)| {
        *who == 1 && matches!(act, CoreAction::Inject(InputEvent::MouseButton { button: BTN_LEFT, pressed: false }))
    }));

    // B receives ControlRevoked(Keyboard, Preempted), returns keyboard to local B, keeps pointer on A!
    assert_eq!(group.engines[&1].incoming_keyboard_lease().map(|(d, _)| d), Some(dev(3)));
    assert_eq!(group.engines[&1].incoming_pointer_lease().map(|(d, _)| d), Some(dev(2)));
    assert_eq!(group.engines[&2].routing().focused_device, dev(2));
    assert_eq!(group.engines[&2].routing().pointer_device, dev(1));
    assert_eq!(group.engines[&2].grab_mask(), GrabMask { pointer: true, keyboard: false });

    // Now local physical user on A moves mouse -> A immediately reclaims ALL active leases (B's pointer + C's keyboard)!
    let reclaim = group
        .engines
        .get_mut(&1)
        .unwrap()
        .on_local_input(InputEvent::MouseMotion { dx: 5, dy: 0 }, t0 + Duration::from_millis(20));
    let trace2 = group.deliver(1, reclaim, t0 + Duration::from_millis(20));

    assert!(trace2.iter().any(|(who, act)| {
        *who == 1 && matches!(act, CoreAction::Inject(InputEvent::MouseButton { button: BTN_LEFT, pressed: false }))
    }));
    assert!(trace2.iter().any(|(who, act)| {
        *who == 1
            && matches!(
                act,
                CoreAction::Send {
                    to,
                    message: PeerMessage::ControlRevoked { channel: ControlChannel::Pointer, reason: RevokeReason::LocalActivity, .. }
                } if *to == dev(2)
            )
    }));
    assert!(trace2.iter().any(|(who, act)| {
        *who == 1
            && matches!(
                act,
                CoreAction::Send {
                    to,
                    message: PeerMessage::ControlRevoked { channel: ControlChannel::Keyboard, reason: RevokeReason::LocalActivity, .. }
                } if *to == dev(3)
            )
    }));
    assert!(group.engines[&1].incoming_pointer_lease().is_none());
    assert!(group.engines[&1].incoming_keyboard_lease().is_none());
    assert!(group.engines[&1].inbound_key_guard().is_empty());
    assert_eq!(group.engines[&2].routing().pointer_device, dev(2));
    assert_eq!(group.engines[&3].routing().focused_device, dev(3));
}

#[test]
fn concurrent_enter_tie_break_keeps_larger_device_id_and_yields_smaller() {
    let t0 = Instant::now();
    let mut group = PeerGroup3::new(t0);

    // A (id=1) and B (id=2) simultaneously initiate PointerEnter to each other BEFORE frames arrive!
    group.engines.get_mut(&1).unwrap().set_local_pointer_xy(995, 400);
    group.engines.get_mut(&2).unwrap().set_local_pointer_xy(1005, 400);
    let acts_a = group.engines.get_mut(&1).unwrap().on_local_input(InputEvent::MouseMotion { dx: 15, dy: 0 }, t0);
    let acts_b = group.engines.get_mut(&2).unwrap().on_local_input(InputEvent::MouseMotion { dx: -15, dy: 0 }, t0);

    assert_eq!(group.engines[&1].routing().pointer_device, dev(2));
    assert_eq!(group.engines[&2].routing().pointer_device, dev(1));

    // Deliver A's PointerEnter to B and B's PointerEnter to A.
    let mut trace = group.deliver(1, acts_a, t0);
    trace.extend(group.deliver(2, acts_b, t0));
    let _ = trace;

    // B (id=2) > A (id=1): B MUST keep outgoing pointer control of A; A MUST yield and accept B!
    assert_eq!(group.engines[&2].routing().pointer_device, dev(1));
    assert_eq!(group.engines[&2].grab_mask(), GrabMask { pointer: true, keyboard: false });
    assert_eq!(group.engines[&1].routing().pointer_device, dev(1));
    assert_eq!(group.engines[&1].grab_mask(), GrabMask { pointer: false, keyboard: false });
    assert_eq!(group.engines[&1].incoming_pointer_lease().map(|(d, _)| d), Some(dev(2)));
    assert!(group.engines[&2].incoming_pointer_lease().is_none());
}

#[test]
fn multi_hop_a_to_b_to_c_uses_one_hop_handoff_with_zero_relay() {
    let t0 = Instant::now();
    let mut group = PeerGroup3::new(t0);

    // 1. A crosses into B (x=1000..2000).
    group.engines.get_mut(&1).unwrap().set_local_pointer_xy(990, 400);
    let acts1 = group.engines.get_mut(&1).unwrap().on_local_input(InputEvent::MouseMotion { dx: 20, dy: 0 }, t0);
    group.deliver(1, acts1, t0);
    assert_eq!(group.engines[&1].routing().pointer_device, dev(2));
    assert_eq!(group.engines[&2].incoming_pointer_lease().map(|(d, _)| d), Some(dev(1)));

    // 2. A moves mouse further right across B (dx = 1005) -> B's incoming cursor hits B->C edge at x=2000!
    let acts2 = group
        .engines
        .get_mut(&1)
        .unwrap()
        .on_local_input(InputEvent::MouseMotion { dx: 1005, dy: 0 }, t0 + Duration::from_millis(10));
    let trace = group.deliver(1, acts2, t0 + Duration::from_millis(10));

    // Verify ZERO frames were ever sent from B (2) to C (3) — NO relay!
    assert!(
        !trace
            .iter()
            .any(|(sender, act)| { *sender == 2 && matches!(act, CoreAction::Send { to, .. } if *to == dev(3)) })
    );
    // Verify B emitted Handoff { target_device: C } back to A!
    assert!(trace.iter().any(|(sender, act)| {
        *sender == 2
            && matches!(act, CoreAction::Send { to, message: PeerMessage::Handoff { target_device, .. } }
                if *to == dev(1) && *target_device == dev(3))
    }));
    // Verify A sent PointerLeave to B and PointerEnter directly to C!
    assert!(trace.iter().any(|(sender, act)| {
        *sender == 1
            && matches!(act, CoreAction::Send { to, message: PeerMessage::PointerLeave { .. } } if *to == dev(2))
    }));
    assert!(trace.iter().any(|(sender, act)| {
        *sender == 1
            && matches!(act, CoreAction::Send { to, message: PeerMessage::PointerEnter { .. } } if *to == dev(3))
    }));

    // Final steady state: A directly controls C, B has no incoming lease!
    assert_eq!(group.engines[&1].routing().pointer_device, dev(3));
    assert!(group.engines[&2].incoming_pointer_lease().is_none());
    assert_eq!(group.engines[&3].incoming_pointer_lease().map(|(d, _)| d), Some(dev(1)));
}

#[test]
fn local_switches_disable_incoming_and_pause_sharing_cleanly() {
    let t0 = Instant::now();
    let mut group = PeerGroup3::new(t0);

    // Disable allow_incoming_control on B -> incoming PointerEnter / FocusAcquire rejected with Disabled!
    let mut sw_b = LocalSwitches { allow_incoming_control: false, ..Default::default() };
    let _ = group.engines.get_mut(&2).unwrap().set_switches(sw_b, t0);

    group.engines.get_mut(&1).unwrap().set_local_pointer_xy(990, 400);
    let acts = group.engines.get_mut(&1).unwrap().on_local_input(InputEvent::MouseMotion { dx: 20, dy: 0 }, t0);
    let trace = group.deliver(1, acts, t0);
    assert!(trace.iter().any(|(sender, act)| {
        *sender == 2
            && matches!(
                act,
                CoreAction::Send {
                    to,
                    message: PeerMessage::ControlRevoked { channel: ControlChannel::Pointer, reason: RevokeReason::Disabled, .. }
                } if *to == dev(1)
            )
    }));
    assert_eq!(group.engines[&1].routing().pointer_device, dev(1));
    assert!(group.engines[&2].incoming_pointer_lease().is_none());

    // Re-enable incoming on B, let A control B, then pause_local_sharing on A -> cuts outbound & ungrabs!
    sw_b.allow_incoming_control = true;
    let _ = group.engines.get_mut(&2).unwrap().set_switches(sw_b, t0);
    group.engines.get_mut(&1).unwrap().set_local_pointer_xy(990, 400);
    let acts = group.engines.get_mut(&1).unwrap().on_local_input(InputEvent::MouseMotion { dx: 20, dy: 0 }, t0);
    group.deliver(1, acts, t0);
    assert_eq!(group.engines[&1].routing().pointer_device, dev(2));

    let sw_a = LocalSwitches { pause_local_sharing: true, ..Default::default() };
    let pause_acts = group.engines.get_mut(&1).unwrap().set_switches(sw_a, t0 + Duration::from_millis(5));
    group.deliver(1, pause_acts, t0 + Duration::from_millis(5));
    assert_eq!(group.engines[&1].routing().pointer_device, dev(1));
    assert_eq!(group.engines[&1].grab_mask(), GrabMask::NONE);
    assert!(group.engines[&2].incoming_pointer_lease().is_none());
}

#[test]
fn heartbeat_timeout_and_backpressure_release_only_affected_peer() {
    let t0 = Instant::now();
    let mut group = PeerGroup3::new(t0);

    // B controls A's pointer (with BTN_RIGHT pressed), C controls A's keyboard (with KEY_A pressed).
    group.engines.get_mut(&2).unwrap().set_shortcut_move_cursor(true);
    let acts = group.engines.get_mut(&2).unwrap().switch_focus_to_device(dev(1), t0);
    group.deliver(2, acts, t0);
    let acts = group
        .engines
        .get_mut(&2)
        .unwrap()
        .on_local_input(InputEvent::MouseButton { button: BTN_RIGHT, pressed: true }, t0);
    group.deliver(2, acts, t0);

    group.engines.get_mut(&3).unwrap().set_shortcut_move_cursor(false);
    let acts = group.engines.get_mut(&3).unwrap().switch_focus_to_device(dev(1), t0);
    group.deliver(3, acts, t0);
    let acts = group.engines.get_mut(&3).unwrap().on_local_input(InputEvent::Key { code: KEY_A, pressed: true }, t0);
    group.deliver(3, acts, t0);

    // At t0 + 1s: A sends Ping to both B and C. Only C replies Pong!
    let tick1 = group.engines.get_mut(&1).unwrap().on_tick(t0 + PING_INTERVAL);
    let mut c_only = Vec::new();
    for act in tick1 {
        if matches!(&act, CoreAction::Send { to, .. } if *to == dev(3)) {
            c_only.push(act);
        }
    }
    group.deliver(1, c_only, t0 + PING_INTERVAL);

    // At t0 + 3s + 1ms: B times out, C is still alive!
    let tick_timeout = group.engines.get_mut(&1).unwrap().on_tick(t0 + HEARTBEAT_TIMEOUT + Duration::from_millis(1));
    assert!(tick_timeout.iter().any(|a| matches!(
        a,
        CoreAction::DisconnectPeer { peer, reason: PeerDisconnectReason::HeartbeatTimeout } if *peer == dev(2)
    )));
    // Only B's BTN_RIGHT is released; C's KEY_A remains held and C stays connected!
    assert!(
        tick_timeout
            .iter()
            .any(|a| matches!(a, CoreAction::Inject(InputEvent::MouseButton { button: BTN_RIGHT, pressed: false })))
    );
    assert!(
        !tick_timeout.iter().any(|a| matches!(a, CoreAction::Inject(InputEvent::Key { code: KEY_A, pressed: false })))
    );
    assert!(group.engines[&1].is_peer_connected(&dev(3)));
    assert!(!group.engines[&1].is_peer_connected(&dev(2)));

    // Backpressure on C disconnects C and releases C's KEY_A!
    let bp_acts = group.engines.get_mut(&1).unwrap().on_peer_backpressure(dev(3), t0 + Duration::from_secs(4));
    assert!(bp_acts.iter().any(|a| matches!(
        a,
        CoreAction::DisconnectPeer { peer, reason: PeerDisconnectReason::Backpressure } if *peer == dev(3)
    )));
    assert!(bp_acts.iter().any(|a| matches!(a, CoreAction::Inject(InputEvent::Key { code: KEY_A, pressed: false }))));
    assert!(group.engines[&1].inbound_key_guard().is_empty());
}
