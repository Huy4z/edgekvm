use std::time::{Duration, Instant};

use kvm_core::{
    CoreAction, HEARTBEAT_TIMEOUT, LocalClipboardOutcome, LocalSwitches, PeerDisconnectReason, PeerGroupEngine,
    PeerMessage,
};
use kvm_event::DeviceId;
use kvm_layout::{DisplayGroup, Screen, ScreenId, ScreenKind};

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

#[test]
fn engine_membership_pending_approval_and_tombstone_enforcement() {
    let t0 = Instant::now();
    let dev_a = dev(1);
    let dev_b = dev(2);
    let dev_c = dev(3);

    let mut eng_a = PeerGroupEngine::new(dev_a, "A", single_group(1, "a", 1000, 800), t0);
    let mut eng_b = PeerGroupEngine::new(dev_b, "B", single_group(2, "b", 1000, 800), t0);

    // Pair A <-> B and connect.
    eng_a.pair_device(dev_b, "B", vec![]);
    eng_b.pair_device(dev_a, "A", vec![]);
    let _ = eng_a.on_peer_connected(dev_b, t0);
    let _ = eng_b.on_peer_connected(dev_a, t0);

    // B disables allow_peer_introduced_join.
    let sw_b = LocalSwitches { allow_peer_introduced_join: false, ..Default::default() };
    let _ = eng_b.set_switches(sw_b, t0);

    // A pairs with C and sends MembershipSync to B.
    let sync_acts = eng_a.pair_device(dev_c, "C", vec![]);
    let sync_msg = sync_acts
        .into_iter()
        .find_map(|a| match a {
            CoreAction::Send { to, message } if to == dev_b => Some(message),
            _ => None,
        })
        .expect("A must send MembershipSync to B");

    let b_acts = eng_b.on_message(dev_a, sync_msg, t0 + Duration::from_millis(5));
    assert!(b_acts.iter().any(|a| matches!(a, CoreAction::PendingPeerApproval(m) if m.device_id == dev_c)));

    // C connecting to B before approval is rejected with PendingApproval!
    let reject = eng_b.on_peer_connected(dev_c, t0 + Duration::from_millis(10));
    assert_eq!(reject, vec![CoreAction::DisconnectPeer { peer: dev_c, reason: PeerDisconnectReason::PendingApproval }]);

    // After B approves C, C can connect cleanly.
    let _ = eng_b.approve_pending_peer(dev_c);
    let ok = eng_b.on_peer_connected(dev_c, t0 + Duration::from_millis(15));
    assert!(eng_b.is_peer_connected(&dev_c));
    assert!(!ok.iter().any(|a| matches!(a, CoreAction::DisconnectPeer { .. })));

    // Removing C disconnects C and permanently rejects reconnect until re-paired!
    let rem_acts = eng_b.remove_device(dev_c, t0 + Duration::from_millis(20));
    assert!(rem_acts.iter().any(|a| matches!(
        a,
        CoreAction::DisconnectPeer { peer, reason: PeerDisconnectReason::Revoked } if *peer == dev_c
    )));
    assert!(!eng_b.is_peer_connected(&dev_c));

    let reconn = eng_b.on_peer_connected(dev_c, t0 + Duration::from_millis(25));
    assert_eq!(reconn, vec![CoreAction::DisconnectPeer { peer: dev_c, reason: PeerDisconnectReason::Revoked }]);

    // Re-pairing C clears tombstone and allows reconnect.
    let _ = eng_b.pair_device(dev_c, "C", vec![]);
    let _ = eng_b.on_peer_connected(dev_c, t0 + Duration::from_millis(30));
    assert!(eng_b.is_peer_connected(&dev_c));
}

#[test]
fn engine_clipboard_end_to_end_fetch_and_zero_loop() {
    let t0 = Instant::now();
    let dev_a = dev(1);
    let dev_b = dev(2);
    let mut eng_a = PeerGroupEngine::new(dev_a, "A", single_group(1, "a", 1000, 800), t0);
    let mut eng_b = PeerGroupEngine::new(dev_b, "B", single_group(2, "b", 1000, 800), t0);
    eng_a.pair_device(dev_b, "B", vec![]);
    eng_b.pair_device(dev_a, "A", vec![]);
    let _ = eng_a.on_peer_connected(dev_b, t0);
    let _ = eng_b.on_peer_connected(dev_a, t0);

    // 1. A copies text -> emits ClipboardOffer to B.
    let (outcome, acts) = eng_a.on_local_clipboard_changed("sync me", false);
    let LocalClipboardOutcome::EmitOffer(meta) = outcome else { panic!("expected EmitOffer") };
    let offer = acts
        .into_iter()
        .find_map(|a| match a {
            CoreAction::Send { to, message } if to == dev_b => Some(message),
            _ => None,
        })
        .expect("offer to B");

    // 2. B receives offer and fetches on demand.
    let _ = eng_b.on_message(dev_a, offer, t0);
    let fetch_acts = eng_b.request_clipboard_fetch();
    let fetch_msg = fetch_acts
        .into_iter()
        .find_map(|a| match a {
            CoreAction::Send { to, message } if to == dev_a => Some(message),
            _ => None,
        })
        .expect("fetch to A");

    // 3. A serves clipboard fetch.
    let serve = eng_a.on_message(dev_b, fetch_msg, t0);
    assert_eq!(serve, vec![CoreAction::ServeClipboard { to: dev_b, rev: meta.rev }]);

    // 4. B receives slow-channel text body and applies locally.
    let apply = eng_b.on_remote_clipboard_text_received(meta.rev, dev_a, "sync me".into()).unwrap();
    assert!(matches!(apply.as_slice(), [CoreAction::ApplyLocalClipboard { text, .. }] if text == "sync me"));

    // 5. Neither Layer 1 (self-write marker) nor Layer 2 (3rd-party history replay) emits an offer back to A!
    let (o1, a1) = eng_b.on_local_clipboard_changed("sync me", true);
    assert_eq!(o1, LocalClipboardOutcome::SuppressedSelfWrite);
    assert!(a1.is_empty());

    let (o2, a2) = eng_b.on_local_clipboard_changed("sync me", false);
    assert_eq!(o2, LocalClipboardOutcome::SuppressedFingerprint);
    assert!(a2.is_empty());
}

#[test]
fn engine_layout_snapshot_forwards_once_and_notifies_concurrent_conflict() {
    let t0 = Instant::now();
    let dev_a = dev(1);
    let dev_b = dev(2);
    let dev_c = dev(3);

    let mut eng_a = PeerGroupEngine::new(dev_a, "A", single_group(1, "a", 1000, 800), t0);
    let mut eng_b = PeerGroupEngine::new(dev_b, "B", single_group(2, "b", 1000, 800), t0);

    eng_a.pair_device(dev_b, "B", vec![]);
    eng_a.pair_device(dev_c, "C", vec![]);
    eng_a.add_device_to_workspace(single_group(2, "b", 1000, 800), 1000, 0).unwrap();
    eng_a.add_device_to_workspace(single_group(3, "c", 1000, 800), 2000, 0).unwrap();
    let _ = eng_a.on_peer_connected(dev_b, t0);
    let _ = eng_a.on_peer_connected(dev_c, t0);

    eng_b.pair_device(dev_a, "A", vec![]);
    eng_b.pair_device(dev_c, "C", vec![]);
    eng_b.add_device_to_workspace(single_group(1, "a", 1000, 800), -1000, 0).unwrap();
    eng_b.add_device_to_workspace(single_group(3, "c", 1000, 800), 1000, 0).unwrap();
    let _ = eng_b.on_peer_connected(dev_a, t0);

    // Concurrent drags at rev 1 -> both produce rev 2, author B > author A.
    let (_, _) = eng_a.drag_device(&dev_b, 1000, 20).unwrap();
    let (_, b_acts) = eng_b.drag_device(&dev_c, 1000, 50).unwrap();
    let snap_b = b_acts
        .into_iter()
        .find_map(|a| match a {
            CoreAction::Send { to, message: m @ PeerMessage::LayoutSnapshot(_) } if to == dev_a => Some(m),
            _ => None,
        })
        .expect("B snapshot");

    // A receives B's winning snapshot -> emits LayoutConflict AND forwards once to C (NOT back to B)!
    let a_acts = eng_a.on_message(dev_b, snap_b.clone(), t0);
    assert!(a_acts.iter().any(|a| matches!(a, CoreAction::LayoutConflict(n) if n.remote_author == dev_b)));
    assert!(a_acts.iter().any(|a| matches!(a, CoreAction::Send { to, message } if *to == dev_c && *message == snap_b)));
    assert!(!a_acts.iter().any(|a| matches!(a, CoreAction::Send { to, .. } if *to == dev_b)));
}

#[test]
fn unsupported_message_enforces_revoked_pending_gates_and_refreshes_heartbeat() {
    let t0 = Instant::now();
    let dev_a = dev(1);
    let dev_b = dev(2);
    let dev_c = dev(3);

    let mut eng_a = PeerGroupEngine::new(dev_a, "A", single_group(1, "a", 1000, 800), t0);
    let mut eng_b = PeerGroupEngine::new(dev_b, "B", single_group(2, "b", 1000, 800), t0);

    eng_a.pair_device(dev_b, "B", vec![]);
    eng_b.pair_device(dev_a, "A", vec![]);
    let _ = eng_a.on_peer_connected(dev_b, t0);
    let _ = eng_b.on_peer_connected(dev_a, t0);

    // 1. Connected peer sending an unsupported/legacy message refreshes last_rx so heartbeat stays alive.
    let refresh_at = t0 + HEARTBEAT_TIMEOUT - Duration::from_millis(500);
    assert!(eng_a.on_unsupported_message(dev_b, refresh_at).is_empty());

    let after_initial_window = t0 + HEARTBEAT_TIMEOUT + Duration::from_millis(100);
    let tick_alive = eng_a.on_tick(after_initial_window);
    assert!(
        !tick_alive.iter().any(|a| matches!(a, CoreAction::DisconnectPeer { peer, .. } if *peer == dev_b)),
        "unsupported message must refresh peer liveness"
    );
    assert!(eng_a.is_peer_connected(&dev_b));

    // Past HEARTBEAT_TIMEOUT since the unsupported message, peer times out as expected.
    let tick_expired = eng_a.on_tick(refresh_at + HEARTBEAT_TIMEOUT + Duration::from_millis(1));
    assert!(tick_expired.iter().any(|a| matches!(
        a,
        CoreAction::DisconnectPeer { peer, reason: PeerDisconnectReason::HeartbeatTimeout } if *peer == dev_b
    )));

    // 2. Pending-approval peer sending an unsupported message is disconnected with PendingApproval.
    let _ = eng_a.set_switches(LocalSwitches { allow_peer_introduced_join: false, ..Default::default() }, t0);
    let _ = eng_a.on_peer_connected(dev_b, t0);
    let sync_acts = eng_b.pair_device(dev_c, "C", vec![]);
    let sync_msg = sync_acts
        .into_iter()
        .find_map(|a| match a {
            CoreAction::Send { to, message } if to == dev_a => Some(message),
            _ => None,
        })
        .expect("B must send MembershipSync for C");
    let _ = eng_a.on_message(dev_b, sync_msg, t0);
    assert_eq!(
        eng_a.on_unsupported_message(dev_c, t0),
        vec![CoreAction::DisconnectPeer { peer: dev_c, reason: PeerDisconnectReason::PendingApproval }]
    );

    // 3. Revoked peer sending an unsupported message is disconnected with Revoked.
    let _ = eng_a.remove_device(dev_b, t0);
    assert_eq!(
        eng_a.on_unsupported_message(dev_b, t0),
        vec![CoreAction::DisconnectPeer { peer: dev_b, reason: PeerDisconnectReason::Revoked }]
    );
}
