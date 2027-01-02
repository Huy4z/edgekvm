//! 信任名单墓碑与换地址寻回测试：移除后必须重新配对，旧地址失效后经发现重连并刷新缓存。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use kvm_event::OsKind;
use kvm_proto::Frame;
use kvm_transport::{
    AcceptedTransport, DiscoveryConfig, DiscoveryInterface, Identity, InMemoryDiscoveryHub, LanDiscovery, PeerLink,
    PeerLinkConfig, SharedTrustStore, TcpTlsBackend, TransportBackend, TransportContext, TransportError, TrustedSet,
    reconnect_with_discovery,
};
use tokio::time::timeout;

async fn business_roundtrip_works(
    server_id: &Identity,
    client_id: &Identity,
    server_trust: &SharedTrustStore,
    client_trust: &SharedTrustStore,
) -> bool {
    let server_fps = server_trust.read().unwrap().trusted_fingerprints();
    let client_fps = client_trust.read().unwrap().trusted_fingerprints();
    let server_dev = server_id.fingerprint.device_id();
    let client_dev = client_id.fingerprint.device_id();
    let backend = TcpTlsBackend::new();
    let server_ctx = TransportContext {
        identity: Arc::new(server_id.clone()),
        trusted: TrustedSet::from_fingerprints(server_fps),
        handshake_timeout: Duration::from_secs(2),
    };
    let client_ctx = TransportContext {
        identity: Arc::new(client_id.clone()),
        trusted: TrustedSet::from_fingerprints(client_fps),
        handshake_timeout: Duration::from_secs(2),
    };
    let Ok(listener) = backend.bind("127.0.0.1:0".parse().unwrap(), server_ctx).await else {
        return false;
    };
    let addr = listener.local_addr().unwrap();
    let accept = tokio::spawn(async move { timeout(Duration::from_secs(2), listener.accept()).await });
    let Ok(client_stream) = backend.dial_fast(addr, server_dev, client_ctx).await else {
        accept.abort();
        return false;
    };
    let Ok(Ok(Ok(AcceptedTransport::Fast { peer_id, stream: server_stream, .. }))) = accept.await else {
        return false;
    };
    if peer_id != client_dev {
        return false;
    }
    let mut s_link = PeerLink::spawn(server_stream, client_dev, addr, PeerLinkConfig::default());
    let c_link = PeerLink::spawn(client_stream, server_dev, addr, PeerLinkConfig::default());
    let msg = Frame::Ping { nonce: 7 };
    if c_link.try_send(msg.clone()).is_err() {
        return false;
    }
    timeout(Duration::from_millis(500), s_link.recv()).await.ok().flatten() == Some(msg)
}

#[tokio::test]
async fn revoked_peer_cannot_reconnect_on_business_channel_until_new_pairing() {
    let id_a = Identity::generate().unwrap();
    let id_b = Identity::generate().unwrap();
    let trust_a = support::trust_store("revoke-a");
    let trust_b = support::trust_store("revoke-b");
    let id_a_id = support::device_id(&id_a);
    let id_b_id = support::device_id(&id_b);
    assert_ne!(id_a_id, id_b_id);

    let (server_outcome, client_outcome) =
        support::complete_pairing(&id_b, &id_a, &trust_b, &trust_a, "laptop-b", "laptop-a").await;
    assert_eq!(server_outcome.peer_device_id, id_a_id);
    assert_eq!(client_outcome.peer_device_id, id_b_id);
    assert!(trust_b.read().unwrap().is_trusted(id_a_id));
    assert!(trust_a.read().unwrap().is_trusted(id_b_id));
    assert!(business_roundtrip_works(&id_b, &id_a, &trust_b, &trust_a).await);

    // 移除设备后保留墓碑，正式业务通道立刻拒绝它的证书。
    trust_b.write().unwrap().revoke(id_a_id).unwrap();
    assert!(!trust_b.read().unwrap().is_trusted(id_a_id));
    assert!(!business_roundtrip_works(&id_b, &id_a, &trust_b, &trust_a).await);
    assert!(trust_a.read().unwrap().is_trusted(id_b_id), "other side still remembers until sync");

    // 被移除设备必须重新完成一次 6 位配对码握手才能回来。
    let _ = support::complete_pairing(&id_b, &id_a, &trust_b, &trust_a, "laptop-b", "laptop-a").await;
    assert!(trust_b.read().unwrap().is_trusted(id_a_id), "completed re-pair clears tombstone");
    assert!(business_roundtrip_works(&id_b, &id_a, &trust_b, &trust_a).await);
}

#[tokio::test]
async fn peer_ip_change_falls_back_to_discovery_and_refreshes_cached_addr() {
    let id_a = Identity::generate().unwrap();
    let id_b = Identity::generate().unwrap();
    let id_a_id = support::device_id(&id_a);
    let id_b_id = support::device_id(&id_b);
    let trust_a = support::trust_store("reconnect-a");
    let trust_b = support::trust_store("reconnect-b");

    let old_addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
    support::seed_trusted(&trust_a, id_b_id, "laptop-b", vec![old_addr]);
    support::seed_trusted(&trust_b, id_a_id, "laptop-a", vec![]);

    // 关闭“允许新设备发现与配对”后，已信任设备仍必须能寻回与重连。
    let allow_a = Arc::new(AtomicBool::new(false));
    let allow_b = Arc::new(AtomicBool::new(false));
    let cfg_a =
        DiscoveryConfig::new(id_a_id, "laptop-a", OsKind::Linux, 24800, trust_a.clone()).with_allow_flag(allow_a);
    let cfg_b =
        DiscoveryConfig::new(id_b_id, "laptop-b", OsKind::Linux, 24800, trust_b.clone()).with_allow_flag(allow_b);
    let hub = InMemoryDiscoveryHub::new();
    let nics_a =
        vec![DiscoveryInterface::ipv4("eth0", "192.168.1.10".parse().unwrap(), "255.255.255.0".parse().unwrap())];
    let nics_b =
        vec![DiscoveryInterface::ipv4("eth0", "192.168.1.20".parse().unwrap(), "255.255.255.0".parse().unwrap())];
    let discovery_a = hub.register(cfg_a, nics_a);
    let discovery_b = hub.register(cfg_b, nics_b);

    let server_trusted = TrustedSet::from_fingerprints(trust_b.read().unwrap().trusted_fingerprints());
    let backend = TcpTlsBackend::new();
    let listener = backend
        .bind(
            "0.0.0.0:0".parse().unwrap(),
            TransportContext {
                identity: Arc::new(id_b.clone()),
                trusted: server_trusted,
                handshake_timeout: Duration::from_secs(2),
            },
        )
        .await
        .unwrap();
    let new_port = listener.local_addr().unwrap().port();
    let new_addr = SocketAddr::from(([127, 0, 0, 2], new_port));
    discovery_b.simulate_ip_change(new_addr);
    let accept = tokio::spawn(async move { listener.accept().await });

    let outcome = timeout(
        Duration::from_secs(2),
        reconnect_with_discovery(&id_a, &trust_a, id_b_id, &discovery_a, Duration::from_millis(30)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(outcome.peer_addr, new_addr);
    assert!(outcome.refreshed_addr);
    let cached = trust_a.read().unwrap().peer(id_b_id).unwrap().last_addrs.clone();
    assert_eq!(cached[0], new_addr, "verified address refreshes cached last_addrs");

    let server_stream = match timeout(Duration::from_secs(2), accept).await.unwrap().unwrap().unwrap() {
        AcceptedTransport::Fast { peer_id, stream, .. } => {
            assert_eq!(peer_id, id_a_id);
            stream
        }
        AcceptedTransport::Slow { .. } => panic!("expected fast business stream"),
    };
    let mut server_link = PeerLink::spawn(server_stream, id_a_id, new_addr, PeerLinkConfig::default());
    let client_link = PeerLink::spawn(outcome.connection, id_b_id, new_addr, PeerLinkConfig::default());
    client_link.try_send(Frame::Ping { nonce: 42 }).unwrap();
    assert_eq!(timeout(Duration::from_secs(2), server_link.recv()).await.unwrap(), Some(Frame::Ping { nonce: 42 }));

    // 开关关闭且只信任老设备：扫描只展示可信老设备，不暴露陌生设备。
    let report = discovery_a.scan(Duration::from_millis(30)).await.unwrap();
    assert_eq!(report.peers.len(), 1);
    assert_eq!(report.peers[0].device_id, id_b_id);
    assert!(report.peers[0].is_trusted);
    assert!(!report.firewall_warning);
}

#[tokio::test]
async fn reconnect_refuses_peer_that_is_not_trusted() {
    let id_a = Identity::generate().unwrap();
    let id_b = Identity::generate().unwrap();
    let id_b_id = support::device_id(&id_b);
    let trust_a = support::trust_store("untrusted-a");
    let cfg_a = DiscoveryConfig::new(support::device_id(&id_a), "laptop-a", OsKind::Linux, 24800, trust_a.clone());
    let hub = InMemoryDiscoveryHub::new();
    let discovery_a = hub.register(
        cfg_a,
        vec![DiscoveryInterface::ipv4("eth0", "192.168.1.10".parse().unwrap(), "255.255.255.0".parse().unwrap())],
    );
    match reconnect_with_discovery(&id_a, &trust_a, id_b_id, &discovery_a, Duration::from_millis(10)).await {
        Ok(_) => panic!("untrusted peer must not be reconnected"),
        Err(err) => assert!(matches!(err, TransportError::Untrusted)),
    }
}
