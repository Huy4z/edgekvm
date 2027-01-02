#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kvm_event::DeviceId;
use kvm_proto::{ChannelRole, Frame};
use kvm_transport::{
    DisconnectReason, Identity, PeerEvent, PeerPool, PeerPoolConfig, PeerTransport, TcpTlsBackend, TransportBackend,
    TransportContext, TrustedSet,
};

pub struct SimDevice {
    pub id: DeviceId,
    pub addr: SocketAddr,
    pub pool: Arc<PeerPool>,
}

pub fn test_config() -> PeerPoolConfig {
    PeerPoolConfig {
        ping_interval: Duration::from_millis(40),
        heartbeat_timeout: Duration::from_millis(200),
        handshake_timeout: Duration::from_millis(800),
        reconnect_interval: Duration::from_millis(20),
        ..Default::default()
    }
}

pub async fn spawn_device_with(config: PeerPoolConfig) -> SimDevice {
    let identity = Identity::generate().unwrap();
    let id = identity.fingerprint.device_id();
    let pool = PeerPool::bind(identity, "127.0.0.1:0", config).await.unwrap();
    let addr = pool.local_addr();
    SimDevice { id, addr, pool: Arc::new(pool) }
}

pub async fn spawn_device() -> SimDevice {
    spawn_device_with(test_config()).await
}

pub fn connect_all(devices: &[SimDevice]) {
    for a in devices {
        for b in devices {
            if a.id != b.id {
                a.pool.upsert_trusted_peer(b.id, [b.addr]);
            }
        }
    }
}

pub async fn wait_for_connected(pool: &PeerPool, expected: usize, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pool.connected_peers().len() == expected {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for {expected} connected peers, have {:?}", pool.connected_peers());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

pub async fn expect_disconnect(pool: &PeerPool, peer_id: DeviceId, expected: DisconnectReason, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let now = tokio::time::Instant::now();
        assert!(now < deadline, "timed out waiting for disconnect {peer_id:?} {expected:?}");
        let remaining = deadline - now;
        let ev = tokio::time::timeout(remaining, pool.next_event())
            .await
            .expect("timed out waiting for event")
            .expect("event channel closed");
        match ev {
            PeerEvent::Disconnected { device_id, reason } if device_id == peer_id => {
                assert_eq!(reason, expected, "unexpected disconnect reason");
                return;
            }
            PeerEvent::Disconnected { device_id, reason } => {
                panic!("unexpected disconnect for {device_id:?}: {reason:?}");
            }
            PeerEvent::Connected { .. } => {}
        }
    }
}

pub async fn recv_frame_from(pool: &PeerPool, from: DeviceId, timeout: Duration) -> Frame {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (peer, frame) = tokio::time::timeout(remaining, pool.recv_frame())
            .await
            .expect("timed out waiting for frame")
            .expect("inbox closed");
        if peer == from {
            return frame;
        }
    }
}

pub fn identity_less_than(limit: DeviceId) -> Identity {
    loop {
        let identity = Identity::generate().unwrap();
        if identity.fingerprint.device_id().0 < limit.0 {
            return identity;
        }
    }
}

pub async fn raw_dial(
    identity: Arc<Identity>,
    expected_peer_id: DeviceId,
    trusted: impl IntoIterator<Item = DeviceId>,
    addr: SocketAddr,
    role: ChannelRole,
) -> Box<dyn PeerTransport> {
    let backend = TcpTlsBackend::new();
    let context = TransportContext {
        identity,
        trusted: TrustedSet::from_device_ids(trusted),
        handshake_timeout: Duration::from_millis(800),
    };
    match role {
        ChannelRole::FastControl => backend.dial_fast(addr, expected_peer_id, context).await.unwrap(),
        ChannelRole::SlowData => backend.dial_slow(addr, expected_peer_id, context).await.unwrap(),
    }
}
