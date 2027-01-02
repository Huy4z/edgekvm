//! Single listening port: ALPN pairing isolation and business role-prefix dispatch.

mod support;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use kvm_event::InputEvent;
use kvm_proto::{ChannelRole, Frame};
use kvm_transport::{
    Identity, PairingConfig, PairingGuard, PeerEvent, PeerLink, PeerLinkConfig, PeerPool, TcpTlsBackend,
    TransportBackend, TransportContext, TrustedSet, pair_as_responder, pair_with_peer,
};
use support::pool::{identity_less_than, raw_dial, test_config};
use tokio::sync::Mutex;
use tokio::time::timeout;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_port_dispatches_pairing_and_business_roles_without_mixing() {
    let identity_b = Identity::generate().unwrap();
    let b_id = support::device_id(&identity_b);
    let pool = Arc::new(PeerPool::bind(identity_b, "127.0.0.1:0", test_config()).await.unwrap());
    let addr = pool.local_addr();

    // Smaller device id: its raw inbound stream is the canonical initiator at B.
    let identity_a = Arc::new(identity_less_than(b_id));
    let a_id = identity_a.fingerprint.device_id();

    // Strict business ALPN rejects an unknown certificate on the same port used for pairing.
    let identity_c = Identity::generate().unwrap();
    let untrusted_ctx = TransportContext {
        identity: Arc::new(identity_c),
        trusted: TrustedSet::from_device_ids([b_id]),
        handshake_timeout: Duration::from_millis(800),
    };
    assert!(TcpTlsBackend::new().dial_fast(addr, b_id, untrusted_ctx).await.is_err());
    assert!(pool.connected_peers().is_empty());

    // Pairing ALPN routes to the pairing handler queue, never to fast/slow channels.
    let trust_a = support::trust_store("single-port-a");
    let trust_b = support::trust_store("single-port-b");
    let config = PairingConfig { session_ttl: Duration::from_secs(3), ..Default::default() };
    let guard = Arc::new(Mutex::new(PairingGuard::new(&config)));
    let allow = Arc::new(AtomicBool::new(true));
    let info_a = support::pairing_info("device-a", 24800);
    let info_b = support::pairing_info("device-b", addr.port());

    let responder = {
        let pool = pool.clone();
        let guard = guard.clone();
        let allow = allow.clone();
        let info_b = info_b.clone();
        let config = config.clone();
        let trust_b = trust_b.clone();
        tokio::spawn(async move {
            let conn = timeout(Duration::from_secs(2), pool.next_pairing())
                .await
                .expect("pairing connection should be routed")
                .expect("pairing queue closed");
            pair_as_responder(
                conn,
                pool.local_id(),
                &guard,
                &allow,
                &info_b,
                &config,
                &trust_b,
                support::fixed_prompt(true),
            )
            .await
        })
    };
    let client = {
        let identity_a = identity_a.clone();
        let trust_a = trust_a.clone();
        let config = config.clone();
        tokio::spawn(async move {
            pair_with_peer(addr, &identity_a, &info_a, &config, &trust_a, support::fixed_prompt(true)).await
        })
    };
    let responder_out = timeout(Duration::from_secs(3), responder).await.unwrap().unwrap().unwrap();
    let client_out = timeout(Duration::from_secs(3), client).await.unwrap().unwrap().unwrap();
    assert_eq!(responder_out.peer_device_id, a_id);
    assert_eq!(client_out.peer_device_id, b_id);
    assert_eq!(responder_out.code, client_out.code);
    assert!(trust_b.read().unwrap().is_trusted(a_id));
    assert!(trust_a.read().unwrap().is_trusted(b_id));
    assert!(pool.connected_peers().is_empty(), "pairing must not create a business link");
    assert!(pool.try_next_event().is_none(), "pairing must not emit business events");

    // After trust sync, a strict business fast stream works on the same port.
    pool.sync_trust_store(&trust_b).unwrap();
    let fast_stream = raw_dial(identity_a.clone(), b_id, [b_id], addr, ChannelRole::FastControl).await;
    let fast_link = PeerLink::spawn(fast_stream, a_id, addr, PeerLinkConfig::default());
    let frame = Frame::Input { seq: 1, ts_us: 2, event: InputEvent::Key { code: 30, pressed: true } };
    fast_link.try_send(frame.clone()).unwrap();

    let event = timeout(Duration::from_secs(2), pool.next_event()).await.unwrap().unwrap();
    match event {
        PeerEvent::Connected { device_id, initiated_by_local, .. } => {
            assert_eq!(device_id, a_id);
            assert!(!initiated_by_local);
        }
        other => panic!("unexpected event: {other:?}"),
    }
    let (from, got) = timeout(Duration::from_secs(2), pool.recv_frame()).await.unwrap().unwrap();
    assert_eq!(from, a_id);
    assert_eq!(got, frame);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_listener_caps_inflight_handshakes_and_recovers() {
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpStream;

    let server_id = Arc::new(Identity::generate().unwrap());
    let client_id = Arc::new(Identity::generate().unwrap());
    let server_dev = server_id.fingerprint.device_id();
    let client_dev = client_id.fingerprint.device_id();

    let server_ctx = TransportContext {
        identity: server_id,
        trusted: TrustedSet::from_device_ids([client_dev]),
        handshake_timeout: Duration::from_secs(5),
    };
    let listener = TcpTlsBackend::new().bind("127.0.0.1:0".parse().unwrap(), server_ctx).await.unwrap();
    let addr = listener.local_addr().unwrap();

    // 占满全部 64 个并发 TLS 握手槽位（只建 TCP 不发 ClientHello）。
    let mut stalled = Vec::with_capacity(64);
    for _ in 0..64 {
        stalled.push(TcpStream::connect(addr).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 第 65 条连接必须被立即拒绝关闭（短超时内收到 EOF），而不是无限派生第 65 个握手任务。
    let mut overflow = TcpStream::connect(addr).await.unwrap();
    let mut probe = [0u8; 16];
    let read_res = timeout(Duration::from_millis(400), overflow.read(&mut probe)).await;
    assert!(
        matches!(read_res, Ok(Ok(0) | Err(_))),
        "65th concurrent handshake connection must be closed promptly when cap is full, got: {read_res:?}"
    );

    // 释放一条挂起连接后，空出的握手槽位必须允许合法 mTLS 拨号立即完成。
    drop(stalled.pop());
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client_ctx = TransportContext {
        identity: client_id,
        trusted: TrustedSet::from_device_ids([server_dev]),
        handshake_timeout: Duration::from_secs(2),
    };
    let accept_task = tokio::spawn(async move {
        loop {
            if let Ok(accepted) = listener.accept().await {
                return accepted;
            }
        }
    });
    let _stream = timeout(Duration::from_secs(2), TcpTlsBackend::new().dial_fast(addr, server_dev, client_ctx))
        .await
        .expect("dial after slot release should not time out")
        .expect("legitimate mTLS dial must succeed once a handshake slot frees");
    let accepted = timeout(Duration::from_secs(2), accept_task).await.unwrap().unwrap();
    assert!(matches!(accepted, kvm_transport::AcceptedTransport::Fast { peer_id, .. } if peer_id == client_dev));

    drop(stalled);
}
