use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use kvm_core::{CoreAction, FocusMode, GrabMask, HEARTBEAT_TIMEOUT, PeerGroupEngine, PeerMessage};
use kvm_event::keycode::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, KEY_A, KEY_BACKSPACE, KEY_LEFTALT, KEY_LEFTCTRL, KEY_Q};
use kvm_event::{DeviceId, InputEvent, PressKind, ScrollAxis};
use kvm_layout::{DisplayGroup, Screen, ScreenId, ScreenKind};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn range(&mut self, n: usize) -> usize {
        (self.next() as usize) % n
    }
}

fn dev(id: u8) -> DeviceId {
    DeviceId([id; 32])
}

fn single_group(id: u8, w: i32, h: i32) -> DisplayGroup {
    let mut g = DisplayGroup::new(
        dev(id),
        ScreenId::from(format!("s-{id}")),
        vec![Screen {
            id: ScreenId::from(format!("s-{id}")),
            x: 0,
            y: 0,
            w,
            h,
            scale_milli: 1000,
            kind: ScreenKind::Single,
        }],
    );
    g.display_rev = 1;
    g
}

struct SimNode {
    engine: PeerGroupEngine,
    /// Virtual OS injected pressed state: every `CoreAction::Inject` updates this ground truth!
    os_injected_pressed: BTreeSet<(PressKind, u16)>,
}

impl SimNode {
    fn apply_local_actions(
        &mut self,
        actions: Vec<CoreAction>,
        out_messages: &mut Vec<(u8, u8, PeerMessage)>,
        disconnects: &mut Vec<(u8, u8)>,
        self_id: u8,
    ) {
        for act in actions {
            match act {
                CoreAction::Inject(ev) => {
                    if let Some((kind, code, pressed)) = ev.press_state() {
                        if pressed {
                            self.os_injected_pressed.insert((kind, code));
                        } else {
                            self.os_injected_pressed.remove(&(kind, code));
                        }
                    }
                }
                CoreAction::Send { to, message } => {
                    out_messages.push((self_id, to.0[0], message));
                }
                CoreAction::DisconnectPeer { peer, .. } => {
                    disconnects.push((self_id, peer.0[0]));
                }
                _ => {}
            }
        }
    }
}

/// 400-round deterministic randomized multi-peer stress test verifying the core anti-stuck-key
/// invariant across 4 devices, random inputs, clicks, focus modes, shortcuts, preemptions,
/// 1-hop handoffs, escape hotkeys, disconnects, heartbeat timeouts, backpressure, and switches.
#[test]
fn random_400_rounds_never_leave_stuck_keys_or_buttons() {
    let mut rng = Rng(0xC0DE_5AFE_1337_9901);
    let keys = [KEY_A, KEY_Q, KEY_LEFTCTRL, KEY_LEFTALT, KEY_BACKSPACE];
    let buttons = [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE];
    let base = Instant::now();

    for round in 0..400u64 {
        let mut now = base + Duration::from_secs(round * 60);
        let mut nodes: BTreeMap<u8, SimNode> = BTreeMap::new();
        for id in 1u8..=4 {
            let mut eng = PeerGroupEngine::new(dev(id), format!("dev-{id}"), single_group(id, 400, 300), now);
            for other in 1u8..=4 {
                if other != id {
                    eng.pair_device(dev(other), format!("dev-{other}"), vec![]);
                    let rel_x = (i32::from(other) - i32::from(id)) * 400;
                    eng.add_device_to_workspace(single_group(other, 400, 300), rel_x, 0).unwrap();
                }
            }
            nodes.insert(id, SimNode { engine: eng, os_injected_pressed: BTreeSet::new() });
        }

        // Connect all 4 devices in a full peer group.
        for a in 1u8..=4 {
            for b in 1u8..=4 {
                if a != b {
                    let _ = nodes.get_mut(&a).unwrap().engine.on_peer_connected(dev(b), now);
                }
            }
        }

        let mut in_flight: Vec<(u8, u8, PeerMessage)> = Vec::new();
        let mut pending_disconnects: Vec<(u8, u8)> = Vec::new();

        for _step in 0..160 {
            now += Duration::from_millis(rng.range(400) as u64);
            let actor = (rng.range(4) + 1) as u8;
            let op = rng.range(16);

            let actions = match op {
                0..=3 => {
                    let code = keys[rng.range(keys.len())];
                    let pressed = rng.next() & 1 == 1;
                    nodes.get_mut(&actor).unwrap().engine.on_local_input(InputEvent::Key { code, pressed }, now)
                }
                4..=5 => {
                    let button = buttons[rng.range(buttons.len())];
                    let pressed = rng.next() & 1 == 1;
                    nodes
                        .get_mut(&actor)
                        .unwrap()
                        .engine
                        .on_local_input(InputEvent::MouseButton { button, pressed }, now)
                }
                6..=8 => {
                    let dx = (rng.range(900) as i32 - 450) as i16;
                    let dy = (rng.range(100) as i32 - 50) as i16;
                    nodes.get_mut(&actor).unwrap().engine.on_local_input(InputEvent::MouseMotion { dx, dy }, now)
                }
                9 => nodes.get_mut(&actor).unwrap().engine.on_local_input(
                    InputEvent::MouseScroll { axis: ScrollAxis::Vertical, value: (rng.range(7) as i16) - 3 },
                    now,
                ),
                10 => {
                    let target = (rng.range(4) + 1) as u8;
                    nodes.get_mut(&actor).unwrap().engine.switch_focus_to_device(dev(target), now)
                }
                11 => {
                    let mode = if rng.next() & 1 == 0 { FocusMode::Click } else { FocusMode::Follow };
                    nodes.get_mut(&actor).unwrap().engine.set_focus_mode(mode, now)
                }
                12 => {
                    let node = nodes.get_mut(&actor).unwrap();
                    let mut sw = node.engine.switches();
                    match rng.range(3) {
                        0 => sw.allow_incoming_control = !sw.allow_incoming_control,
                        1 => sw.pause_local_sharing = !sw.pause_local_sharing,
                        _ => node.engine.set_focus_locked(!node.engine.routing().focus_locked),
                    }
                    node.engine.set_switches(sw, now)
                }
                13 => {
                    // Escape hotkey!
                    nodes.get_mut(&actor).unwrap().engine.emergency_escape(now)
                }
                14 => {
                    // Random disconnect / backpressure / reconnect of one peer edge.
                    let peer = (rng.range(4) + 1) as u8;
                    if peer != actor {
                        let node = nodes.get_mut(&actor).unwrap();
                        if node.engine.is_peer_connected(&dev(peer)) {
                            if rng.next() & 1 == 0 {
                                node.engine.on_peer_disconnected(dev(peer), now)
                            } else {
                                node.engine.on_peer_backpressure(dev(peer), now)
                            }
                        } else {
                            let acts_a = node.engine.on_peer_connected(dev(peer), now);
                            let mut dummy_d = Vec::new();
                            let peer_node = nodes.get_mut(&peer).unwrap();
                            let acts_b = peer_node.engine.on_peer_connected(dev(actor), now);
                            peer_node.apply_local_actions(acts_b, &mut in_flight, &mut dummy_d, peer);
                            acts_a
                        }
                    } else {
                        Vec::new()
                    }
                }
                _ => {
                    // Advance time by > HEARTBEAT_TIMEOUT occasionally or normal tick.
                    if rng.range(5) == 0 {
                        now += HEARTBEAT_TIMEOUT + Duration::from_millis(5);
                    }
                    nodes.get_mut(&actor).unwrap().engine.on_tick(now)
                }
            };

            nodes.get_mut(&actor).unwrap().apply_local_actions(
                actions,
                &mut in_flight,
                &mut pending_disconnects,
                actor,
            );

            // Process disconnects symmetrically (drop frames in flight on closed links).
            while let Some((a, b)) = pending_disconnects.pop() {
                in_flight.retain(|(s, d, _)| !((*s == a && *d == b) || (*s == b && *d == a)));
                if let Some(nb) = nodes.get_mut(&b) {
                    let acts = nb.engine.on_peer_disconnected(dev(a), now);
                    nb.apply_local_actions(acts, &mut in_flight, &mut pending_disconnects, b);
                }
            }

            // Deliver up to 16 messages in flight (sometimes dropping a message on disconnected links).
            let mut delivered = 0;
            while !in_flight.is_empty() && delivered < 16 {
                let idx = rng.range(in_flight.len());
                let (from, to, message) = in_flight.swap_remove(idx);
                delivered += 1;
                if let Some(target) = nodes.get_mut(&to) {
                    let next = target.engine.on_message(dev(from), message, now);
                    target.apply_local_actions(next, &mut in_flight, &mut pending_disconnects, to);
                }
            }
        }

        // End of round: disconnect all remaining peer links on every device and verify ZERO stuck keys/buttons!
        for id in 1u8..=4 {
            let peers = nodes[&id].engine.connected_peers();
            for p in peers {
                let acts = nodes.get_mut(&id).unwrap().engine.on_peer_disconnected(p, now);
                nodes.get_mut(&id).unwrap().apply_local_actions(acts, &mut in_flight, &mut pending_disconnects, id);
            }
        }

        for (&id, node) in &nodes {
            assert!(node.engine.inbound_key_guard().is_empty(), "round {round} dev {id}: inbound_key_guard not empty");
            assert!(
                node.engine.outbound_key_guard().is_empty(),
                "round {round} dev {id}: outbound_key_guard not empty"
            );
            assert!(
                node.os_injected_pressed.is_empty(),
                "round {round} dev {id}: virtual OS still has stuck injected keys/buttons: {:?}",
                node.os_injected_pressed
            );
            assert_eq!(node.engine.grab_mask(), GrabMask::NONE, "round {round} dev {id}: grab_mask not released");
            assert!(node.engine.incoming_pointer_lease().is_none());
            assert!(node.engine.incoming_keyboard_lease().is_none());
        }
    }
}
