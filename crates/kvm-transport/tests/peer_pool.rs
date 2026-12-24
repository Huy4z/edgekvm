//! Symmetric multi-device peer pool tests over real loopback TLS 1.3.

mod support;

use std::time::Duration;

use kvm_event::InputEvent;
use kvm_proto::Frame;
use kvm_transport::PeerEvent;
use support::pool::{connect_all, spawn_device, wait_for_connected};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn four_devices_converge_to_one_canonical_link_per_pair() {
    let devices = vec![spawn_device().await, spawn_device().await, spawn_device().await, spawn_device().await];
    connect_all(&devices);

    for device in &devices {
        wait_for_connected(&device.pool, 3, Duration::from_secs(5)).await;
    }

    for device in &devices {
        let peers = device.pool.connected_peers();
        assert_eq!(peers.len(), 3, "exactly one canonical link per pair");
        for peer in peers {
            assert_eq!(
                peer.initiated_by_local,
                device.id.0 < peer.device_id.0,
                "only the lexicographically smaller device initiates"
            );
        }
    }

    // Heartbeats keep every canonical link alive across multiple timeout windows.
    tokio::time::sleep(Duration::from_millis(350)).await;
    for device in &devices {
        assert_eq!(device.pool.connected_peers().len(), 3, "heartbeats must keep links alive");
        let mut connected = 0;
        while let Some(event) = device.pool.try_next_event() {
            match event {
                PeerEvent::Connected { .. } => connected += 1,
                PeerEvent::Disconnected { device_id, reason } => {
                    panic!("unexpected disconnect {device_id:?}: {reason:?}");
                }
            }
        }
        assert_eq!(connected, 3, "one Connected event per peer and no duplicate links");
    }

    // Every ordered pair exchanges fast frames.
    for (src_idx, src) in devices.iter().enumerate() {
        for (dst_idx, dst) in devices.iter().enumerate() {
            if src_idx == dst_idx {
                continue;
            }
            let frame = Frame::Input {
                seq: (src_idx * 10 + dst_idx) as u32,
                ts_us: 1,
                event: InputEvent::Key { code: 30, pressed: true },
            };
            src.pool.try_send(dst.id, frame).unwrap();
        }
    }
    for device in &devices {
        let mut seen = Vec::new();
        for _ in 0..3 {
            let (from, frame) =
                tokio::time::timeout(Duration::from_secs(2), device.pool.recv_frame()).await.unwrap().unwrap();
            seen.push((from, frame));
        }
        // All frames are distinct by source peer and arrived.
        assert_eq!(seen.len(), 3);
        for (_, frame) in seen {
            assert!(matches!(frame, Frame::Input { .. }));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dual_connection_race_keeps_canonical_smaller_initiator() {
    let first = spawn_device().await;
    let second = spawn_device().await;
    let (small, large) = if first.id.0 < second.id.0 { (first, second) } else { (second, first) };

    small.pool.upsert_trusted_peer(large.id, [large.addr]);
    large.pool.upsert_trusted_peer(small.id, [small.addr]);

    // Both devices try to dial each other at once; only the smaller id's link survives.
    large.pool.connect_peer(small.id).unwrap();
    small.pool.connect_peer(large.id).unwrap();
    large.pool.connect_peer(small.id).unwrap();

    wait_for_connected(&small.pool, 1, Duration::from_secs(3)).await;
    wait_for_connected(&large.pool, 1, Duration::from_secs(3)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let small_peers = small.pool.connected_peers();
    let large_peers = large.pool.connected_peers();
    assert_eq!(small_peers.len(), 1);
    assert_eq!(large_peers.len(), 1);
    assert!(small_peers[0].initiated_by_local);
    assert!(!large_peers[0].initiated_by_local);

    // A second manual dial while already paired is closed without duplicating the link.
    small.pool.connect_peer(large.id).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(small.pool.connected_peers().len(), 1);
    assert_eq!(large.pool.connected_peers().len(), 1);

    let frame = Frame::Enter { serial: 9 };
    small.pool.try_send(large.id, frame.clone()).unwrap();
    let got = support::pool::recv_frame_from(&large.pool, small.id, Duration::from_secs(2)).await;
    assert_eq!(got, frame);

    let mut small_connected = 0;
    while let Some(event) = small.pool.try_next_event() {
        match event {
            PeerEvent::Connected { .. } => small_connected += 1,
            PeerEvent::Disconnected { device_id, reason } => {
                panic!("duplicate closed must not disturb canonical link: {device_id:?} {reason:?}");
            }
        }
    }
    assert_eq!(small_connected, 1);

    // Explicitly assert no stray disconnect was emitted on the other side either.
    while let Some(event) = large.pool.try_next_event() {
        match event {
            PeerEvent::Connected { .. } => {}
            PeerEvent::Disconnected { device_id, reason } => {
                panic!("unexpected disconnect: {device_id:?} {reason:?}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_trust_update_enables_previously_rejected_device() {
    let first = spawn_device().await;
    let second = spawn_device().await;
    let (small, large) = if first.id.0 < second.id.0 { (first, second) } else { (second, first) };

    // Only the smaller device trusts the larger one at first; the larger device rejects it.
    small.pool.upsert_trusted_peer(large.id, [large.addr]);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(small.pool.connected_peers().is_empty());
    assert!(large.pool.connected_peers().is_empty());
    assert!(small.pool.try_next_event().is_none());
    assert!(large.pool.try_next_event().is_none());

    // Adding trust on the larger device live lets the reconnect loop establish the link.
    large.pool.upsert_trusted_peer(small.id, [small.addr]);
    wait_for_connected(&small.pool, 1, Duration::from_secs(3)).await;
    wait_for_connected(&large.pool, 1, Duration::from_secs(3)).await;
    assert!(small.pool.connected_peers()[0].initiated_by_local);
    assert!(!large.pool.connected_peers()[0].initiated_by_local);

    let frame = Frame::Input { seq: 2, ts_us: 3, event: InputEvent::MouseMotion { dx: 4, dy: -5 } };
    small.pool.try_send(large.id, frame.clone()).unwrap();
    let got = support::pool::recv_frame_from(&large.pool, small.id, Duration::from_secs(2)).await;
    assert_eq!(got, frame);
}
