//! Per-peer failure isolation over loopback TLS 1.3: heartbeat timeout,
//! backpressure disconnect, and live trust revocation.

mod support;

use std::sync::Arc;
use std::time::Duration;

use kvm_event::InputEvent;
use kvm_proto::{ChannelRole, Frame};
use kvm_transport::{DisconnectReason, Identity, PeerPoolConfig, SendError};
use support::pool::{
    SimDevice, expect_disconnect, identity_less_than, raw_dial, recv_frame_from, spawn_device_with, test_config,
    wait_for_connected,
};

async fn connect_pair(a: &SimDevice, b: &SimDevice) {
    a.pool.upsert_trusted_peer(b.id, [b.addr]);
    b.pool.upsert_trusted_peer(a.id, [a.addr]);
    wait_for_connected(&a.pool, 1, Duration::from_secs(3)).await;
    wait_for_connected(&b.pool, 1, Duration::from_secs(3)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heartbeat_timeout_drops_silent_peer_without_affecting_healthy_peer() {
    let mut config = test_config();
    config.ping_interval = Duration::from_millis(40);
    config.heartbeat_timeout = Duration::from_millis(150);
    let first = spawn_device_with(config.clone()).await;
    let second = spawn_device_with(config).await;
    let (a, c) = if first.id.0 < second.id.0 { (first, second) } else { (second, first) };
    connect_pair(&a, &c).await;

    // A raw peer that completes the fast handshake but never sends any frame.
    let stalled_identity = Arc::new(identity_less_than(a.id));
    let stalled_id = stalled_identity.fingerprint.device_id();
    a.pool.upsert_trusted_peer(stalled_id, ["127.0.0.1:1".parse().unwrap()]);
    let _silent_stream = raw_dial(stalled_identity, a.id, [a.id], a.addr, ChannelRole::FastControl).await;
    wait_for_connected(&a.pool, 2, Duration::from_secs(2)).await;

    for seq in 0..5u32 {
        let frame = Frame::Input { seq, ts_us: seq as u64, event: InputEvent::Key { code: 30, pressed: seq % 2 == 0 } };
        a.pool.try_send(c.id, frame.clone()).unwrap();
        assert_eq!(recv_frame_from(&c.pool, a.id, Duration::from_secs(2)).await, frame);
        c.pool.try_send(a.id, Frame::Ack { serial: seq }).unwrap();
        assert_eq!(recv_frame_from(&a.pool, c.id, Duration::from_secs(2)).await, Frame::Ack { serial: seq });
    }

    expect_disconnect(&a.pool, stalled_id, DisconnectReason::HeartbeatTimeout, Duration::from_secs(2)).await;
    let peers = a.pool.connected_peers();
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].device_id, c.id);

    // Healthy peer keeps exchanging frames after the silent peer is dropped.
    let frame = Frame::Input { seq: 99, ts_us: 100, event: InputEvent::MouseMotion { dx: 1, dy: -1 } };
    a.pool.try_send(c.id, frame.clone()).unwrap();
    assert_eq!(recv_frame_from(&c.pool, a.id, Duration::from_secs(2)).await, frame);
    c.pool.try_send(a.id, Frame::Leave { serial: 7 }).unwrap();
    assert_eq!(recv_frame_from(&a.pool, c.id, Duration::from_secs(2)).await, Frame::Leave { serial: 7 });
    assert!(a.pool.try_next_event().is_none(), "healthy peer must not disconnect");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backpressure_disconnects_only_stalled_peer() {
    let mut config = test_config();
    config.send_queue_capacity = 8;
    config.recv_queue_capacity = 64;
    config.ping_interval = Duration::from_secs(2);
    config.heartbeat_timeout = Duration::from_secs(5);
    let first = spawn_device_with(config.clone()).await;
    let second = spawn_device_with(config).await;
    let (a, c) = if first.id.0 < second.id.0 { (first, second) } else { (second, first) };
    connect_pair(&a, &c).await;

    let stalled_identity = Arc::new(identity_less_than(a.id));
    let stalled_id = stalled_identity.fingerprint.device_id();
    a.pool.upsert_trusted_peer(stalled_id, ["127.0.0.1:1".parse().unwrap()]);
    let _stalled_stream = raw_dial(stalled_identity, a.id, [a.id], a.addr, ChannelRole::FastControl).await;
    wait_for_connected(&a.pool, 2, Duration::from_secs(2)).await;

    let large_frame =
        Frame::PeerHello { version: 1, capabilities: 0, device_id: a.id, display_name: "x".repeat(60_000) };
    let mut hit_full = false;
    for attempt in 0..5000u32 {
        match a.pool.try_send(stalled_id, large_frame.clone()) {
            Ok(()) => {
                if attempt % 8 == 0 {
                    tokio::task::yield_now().await;
                }
            }
            Err(SendError::Full) => {
                hit_full = true;
                break;
            }
            Err(SendError::Closed) => panic!("stalled peer closed before send queue filled at attempt {attempt}"),
        }
    }
    assert!(hit_full, "bounded send queue must fill against a stalled reader");
    expect_disconnect(&a.pool, stalled_id, DisconnectReason::Backpressure, Duration::from_secs(2)).await;
    assert_eq!(a.pool.connected_peers().len(), 1);
    assert_eq!(a.pool.connected_peers()[0].device_id, c.id);

    let frame = Frame::Input { seq: 7, ts_us: 8, event: InputEvent::MouseButton { button: 1, pressed: true } };
    a.pool.try_send(c.id, frame.clone()).unwrap();
    assert_eq!(recv_frame_from(&c.pool, a.id, Duration::from_secs(2)).await, frame);
    c.pool.try_send(a.id, Frame::Enter { serial: 4 }).unwrap();
    assert_eq!(recv_frame_from(&a.pool, c.id, Duration::from_secs(2)).await, Frame::Enter { serial: 4 });
    assert!(a.pool.try_send(stalled_id, Frame::Ping { nonce: 1 }).is_err());
    assert!(a.pool.try_next_event().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoking_trusted_peer_drops_active_link_and_blocks_reconnect() {
    let mut config = test_config();
    config.reconnect_interval = Duration::from_millis(15);
    config.heartbeat_timeout = Duration::from_millis(400);
    let first = spawn_device_with(config.clone()).await;
    let second = spawn_device_with(config).await;
    // The lexicographically smaller device initiates and keeps retrying.
    let (small, large) = if first.id.0 < second.id.0 { (first, second) } else { (second, first) };
    connect_pair(&small, &large).await;
    assert!(small.pool.connected_peers()[0].initiated_by_local);

    large.pool.revoke_peer(small.id);
    expect_disconnect(&large.pool, small.id, DisconnectReason::Revoked, Duration::from_secs(2)).await;
    assert!(large.pool.connected_peers().is_empty());

    expect_disconnect(&small.pool, large.id, DisconnectReason::PeerClosed, Duration::from_secs(2)).await;
    assert!(small.pool.connected_peers().is_empty());

    // The smaller device keeps retrying, but the revoked device rejects its cert.
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(large.pool.connected_peers().is_empty());
    assert!(small.pool.connected_peers().is_empty());
    assert!(large.pool.try_next_event().is_none(), "revoked device must reject reconnects");
    assert!(small.pool.try_next_event().is_none(), "failed dial attempts must not emit Connected");
    assert!(large.pool.try_send(small.id, Frame::Ack { serial: 1 }).is_err());

    // Re-adding trust lets the existing retry loop converge again.
    large.pool.upsert_trusted_peer(small.id, [small.addr]);
    wait_for_connected(&small.pool, 1, Duration::from_secs(3)).await;
    wait_for_connected(&large.pool, 1, Duration::from_secs(3)).await;
    let frame = Frame::Enter { serial: 12 };
    large.pool.try_send(small.id, frame.clone()).unwrap();
    assert_eq!(recv_frame_from(&small.pool, large.id, Duration::from_secs(2)).await, frame);

    // Silence unused config import warning path if defaults change in future.
    assert_eq!(PeerPoolConfig::default().ping_interval, Duration::from_secs(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_peer_drops_active_link_without_revoking_trust_and_reconnects() {
    let mut config = test_config();
    config.reconnect_interval = Duration::from_millis(20);
    let first = spawn_device_with(config.clone()).await;
    let second = spawn_device_with(config).await;
    let (small, large) = if first.id.0 < second.id.0 { (first, second) } else { (second, first) };
    connect_pair(&small, &large).await;

    large.pool.disconnect_peer(small.id, DisconnectReason::Backpressure);
    expect_disconnect(&large.pool, small.id, DisconnectReason::Backpressure, Duration::from_secs(2)).await;
    assert!(large.pool.is_trusted(small.id), "transient disconnect must NOT revoke trust");

    // Because trust & addresses are preserved, smaller id automatically reconnects!
    wait_for_connected(&small.pool, 1, Duration::from_secs(3)).await;
    wait_for_connected(&large.pool, 1, Duration::from_secs(3)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outbound_mtls_dial_rejects_different_trusted_device_at_cached_address() {
    let mut config = test_config();
    config.reconnect_interval = Duration::from_millis(20);
    // Ensure A < B and A < C so A is the initiator for both B and C.
    let c = spawn_device_with(config.clone()).await;
    let b_id = {
        let mut id = Identity::generate().unwrap();
        while id.fingerprint.device_id() == c.id {
            id = Identity::generate().unwrap();
        }
        id.fingerprint.device_id()
    };
    let min_target = if b_id.0 < c.id.0 { b_id } else { c.id };
    let a_identity = identity_less_than(min_target);
    let a_id = a_identity.fingerprint.device_id();
    let a_pool = Arc::new(kvm_transport::PeerPool::bind(a_identity, "127.0.0.1:0", config).await.unwrap());

    // C trusts A so TLS handshake completes, and A trusts BOTH B and C.
    // A has B's cached address pointing to C's listening socket (simulating DHCP IP reuse)!
    c.pool.upsert_trusted_peer(a_id, [a_pool.local_addr()]);
    a_pool.upsert_trusted_peer(c.id, []);
    a_pool.upsert_trusted_peer(b_id, [c.addr]);

    // Slow-channel dial expecting B at C's address MUST fail with Untrusted (identity mismatch).
    let slow_err = a_pool.open_slow_channel(b_id).await;
    assert!(matches!(slow_err, Err(kvm_transport::TransportError::Untrusted)));

    // Fast-channel auto-dial expecting B at C's address MUST NOT mislabel C as B!
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(a_pool.connected_peers().is_empty(), "mismatched peer identity must never register under expected_peer_id");
    assert!(c.pool.connected_peers().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_pool_updates_max_clipboard_bytes_dynamically() {
    let a = spawn_device_with(test_config()).await;
    assert_eq!(a.pool.max_clipboard_bytes(), kvm_transport::DEFAULT_CLIPBOARD_MAX_BYTES);
    a.pool.set_max_clipboard_bytes(512 * 1024);
    assert_eq!(a.pool.max_clipboard_bytes(), 512 * 1024);
}
