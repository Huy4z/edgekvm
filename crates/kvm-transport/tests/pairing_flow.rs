//! 真实回环 TLS 1.3 配对通道测试：6 位配对码、ALPN 隔离、开关、超时与限流。

mod support;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use kvm_event::InputEvent;
use kvm_proto::Frame;
use kvm_transport::{
    Identity, PairingConfig, PairingGuard, PairingListener, PairingRole, PairingServer, PairingTlsSetup, TcpListener,
    TlsSetup, TransportError, connect, connect_pairing, pair_with_peer,
};
use tokio::sync::Mutex;
use tokio::time::timeout;

#[tokio::test]
async fn normal_pairing_derives_identical_code_and_enables_business_mtls() {
    let id_a = Arc::new(Identity::generate().unwrap());
    let id_b = Arc::new(Identity::generate().unwrap());
    let trust_a = support::trust_store("pair-normal-a");
    let trust_b = support::trust_store("pair-normal-b");
    let config = PairingConfig { session_ttl: Duration::from_secs(5), ..Default::default() };
    let server = PairingServer::bind("127.0.0.1:0", &id_b).await.unwrap();
    let addr = server.local_addr().unwrap();
    let guard = Arc::new(Mutex::new(PairingGuard::new(&config)));
    let allow = Arc::new(AtomicBool::new(true));
    let (client_prompt, mut client_ctrl) = support::manual_prompt();
    let (server_prompt, mut server_ctrl) = support::manual_prompt();
    let info_a = support::pairing_info("laptop-a", 24800);
    let info_b = support::pairing_info("laptop-b", 24800);

    let server_trust = trust_b.clone();
    let client_trust = trust_a.clone();
    let client_id = id_a.clone();
    let server_config = config.clone();
    let server_task = tokio::spawn(async move {
        server.accept_and_pair(&guard, &allow, &info_b, &server_config, &server_trust, server_prompt).await
    });
    let client_task =
        tokio::spawn(
            async move { pair_with_peer(addr, &client_id, &info_a, &config, &client_trust, client_prompt).await },
        );

    let pending_client = timeout(Duration::from_secs(2), client_ctrl.next()).await.unwrap();
    let pending_server = timeout(Duration::from_secs(2), server_ctrl.next()).await.unwrap();
    assert_eq!(pending_client.code, pending_server.code);
    assert_eq!(pending_client.code.raw(), pending_server.code.raw());
    assert!(pending_client.code.raw() < 1_000_000);
    let formatted = pending_client.code_formatted();
    assert_eq!(formatted.len(), 7);
    assert_eq!(formatted.as_bytes()[3], b' ');
    assert!(formatted[..3].bytes().all(|b| b.is_ascii_digit()));
    assert!(formatted[4..].bytes().all(|b| b.is_ascii_digit()));
    assert_eq!(pending_client.peer_device_id, support::device_id(&id_b));
    assert_eq!(pending_server.peer_device_id, support::device_id(&id_a));
    assert_eq!(pending_client.peer_name, "laptop-b");
    assert_eq!(pending_server.peer_name, "laptop-a");
    assert_eq!(pending_client.role, PairingRole::Initiator);
    assert_eq!(pending_server.role, PairingRole::Responder);
    assert!(!trust_a.read().unwrap().is_trusted(support::device_id(&id_b)));
    assert!(!trust_b.read().unwrap().is_trusted(support::device_id(&id_a)));

    client_ctrl.decide(true);
    server_ctrl.decide(true);
    let client_out = timeout(Duration::from_secs(2), client_task).await.unwrap().unwrap().unwrap();
    let server_out = timeout(Duration::from_secs(2), server_task).await.unwrap().unwrap().unwrap();
    assert_eq!(client_out.code, pending_client.code);
    assert_eq!(server_out.code, pending_server.code);
    assert_eq!(client_out.peer_device_id, support::device_id(&id_b));
    assert_eq!(server_out.peer_device_id, support::device_id(&id_a));

    assert!(trust_a.read().unwrap().is_trusted(support::device_id(&id_b)));
    assert!(trust_b.read().unwrap().is_trusted(support::device_id(&id_a)));
    let fps_a = trust_a.read().unwrap().trusted_fingerprints();
    let fps_b = trust_b.read().unwrap().trusted_fingerprints();
    assert!(fps_a.contains(&id_b.fingerprint));
    assert!(fps_b.contains(&id_a.fingerprint));

    // 配对完成后，双方信任名单驱动的严格 edgekvm/1 mTLS 业务通道立即可用。
    let tls_b = TlsSetup::new(&id_b, &fps_b).unwrap();
    let tls_a = TlsSetup::new(&id_a, &fps_a).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0", &tls_b).await.unwrap();
    let business_addr = listener.local_addr().unwrap();
    let accept = tokio::spawn(async move { listener.accept().await });
    let client_conn = connect(business_addr, &tls_a).await.unwrap();
    let server_conn = accept.await.unwrap().unwrap();
    let (mut s, c) = (server_conn, client_conn);
    let key = Frame::Input { seq: 1, ts_us: 2, event: InputEvent::Key { code: 30, pressed: true } };
    c.try_send(key.clone()).unwrap();
    assert_eq!(timeout(Duration::from_secs(2), s.recv()).await.unwrap(), Some(key));
}

#[tokio::test]
async fn protocol_isolation_and_untrusted_business_rejection() {
    let id_a = Identity::generate().unwrap();
    let id_b = Identity::generate().unwrap();
    let id_c = Identity::generate().unwrap();

    let business_tls = TlsSetup::new(&id_b, &[id_a.fingerprint]).unwrap();
    let business_listener = TcpListener::bind("127.0.0.1:0", &business_tls).await.unwrap();
    let business_addr = business_listener.local_addr().unwrap();

    // 配对 ALPN 连不上业务监听器，业务 ALPN 也连不上配对监听器。
    let setup_c = PairingTlsSetup::new(&id_c).unwrap();
    let (server_res, client_res) =
        tokio::join!(business_listener.accept(), connect_pairing(business_addr, &setup_c, Duration::from_millis(500)));
    assert!(server_res.is_err());
    assert!(client_res.is_err());

    let pairing_setup_b = PairingTlsSetup::new(&id_b).unwrap();
    let pairing_listener = PairingListener::bind("127.0.0.1:0", &pairing_setup_b).await.unwrap();
    let pairing_addr = pairing_listener.local_addr().unwrap();
    let accept_pairing = tokio::spawn(async move { pairing_listener.accept(Duration::from_secs(2)).await });
    let business_tls_c = TlsSetup::new(&id_c, &[id_b.fingerprint]).unwrap();
    assert!(connect(pairing_addr, &business_tls_c).await.is_err());
    assert!(accept_pairing.await.unwrap().is_err());

    // 陌生设备走 edgekvm/1 业务通道被严格拒绝，无法收发任何帧。
    let (server_res, client_res) = tokio::join!(business_listener.accept(), connect(business_addr, &business_tls_c));
    let server_res = server_res;
    assert!(server_res.is_err(), "business listener rejects unknown client certificate");
    if let Ok(mut conn) = client_res {
        let _ = conn.try_send(Frame::Ping { nonce: 1 });
        assert_eq!(timeout(Duration::from_secs(2), conn.recv()).await.unwrap(), None);
    }
}

#[tokio::test]
async fn pairing_switch_off_rejects_incoming_before_pending_session() {
    let id_a = Identity::generate().unwrap();
    let id_b = Identity::generate().unwrap();
    let trust_a = support::trust_store("switch-pair-a");
    let trust_b = support::trust_store("switch-pair-b");
    let config = PairingConfig { session_ttl: Duration::from_secs(2), ..Default::default() };
    let server = PairingServer::bind("127.0.0.1:0", &id_b).await.unwrap();
    let addr = server.local_addr().unwrap();
    let guard = Arc::new(Mutex::new(PairingGuard::new(&config)));
    let allow = Arc::new(AtomicBool::new(false));
    let guard_check = guard.clone();
    let info_a = support::pairing_info("laptop-a", 24800);
    let info_b = support::pairing_info("laptop-b", 24800);
    let server_config = config.clone();
    let server_trust = trust_b.clone();
    let server_info = info_b.clone();

    let server_task = tokio::spawn(async move {
        server
            .accept_and_pair(&guard, &allow, &server_info, &server_config, &server_trust, support::fixed_prompt(true))
            .await
    });
    let client_res = timeout(
        Duration::from_secs(2),
        pair_with_peer(addr, &id_a, &info_a, &config, &trust_a, support::fixed_prompt(true)),
    )
    .await
    .unwrap();
    assert!(client_res.is_err());
    let server_res = timeout(Duration::from_secs(2), server_task).await.unwrap().unwrap();
    assert!(matches!(server_res, Err(TransportError::PairingDisabled)), "got {server_res:?}");

    let g = guard_check.lock().await;
    assert_eq!(g.pending_count(), 0, "disabled pairing must not create a pending session");
    assert_eq!(g.failures_for_ip("127.0.0.1".parse().unwrap()), 0);
    drop(g);
    assert!(!trust_a.read().unwrap().is_trusted(support::device_id(&id_b)));
    assert!(!trust_b.read().unwrap().is_trusted(support::device_id(&id_a)));
}

#[tokio::test]
async fn pairing_timeout_invalidates_session_and_persists_no_trust() {
    let id_a = Identity::generate().unwrap();
    let id_b = Identity::generate().unwrap();
    let trust_a = support::trust_store("timeout-a");
    let trust_b = support::trust_store("timeout-b");
    let config = PairingConfig { session_ttl: Duration::from_millis(120), ..Default::default() };
    let server = PairingServer::bind("127.0.0.1:0", &id_b).await.unwrap();
    let addr = server.local_addr().unwrap();
    let guard = Arc::new(Mutex::new(PairingGuard::new(&config)));
    let allow = Arc::new(AtomicBool::new(true));
    let info_a = support::pairing_info("laptop-a", 24800);
    let info_b = support::pairing_info("laptop-b", 24800);
    let id_a_id = support::device_id(&id_a);
    let id_b_id = support::device_id(&id_b);
    let (client_prompt, _rx) = support::recording_prompt(true);
    let guard_check = guard.clone();
    let trust_a_client = trust_a.clone();
    let server_config = config.clone();
    let server_trust = trust_b.clone();
    let server_info = info_b.clone();

    let server_task = tokio::spawn(async move {
        server
            .accept_and_pair(&guard, &allow, &server_info, &server_config, &server_trust, support::hanging_prompt())
            .await
    });
    let client_task =
        tokio::spawn(
            async move { pair_with_peer(addr, &id_a, &info_a, &config, &trust_a_client, client_prompt).await },
        );
    let client_res = timeout(Duration::from_secs(2), client_task).await.unwrap().unwrap();
    let server_res = timeout(Duration::from_secs(2), server_task).await.unwrap().unwrap();
    assert!(client_res.is_err(), "client must not trust on timeout");
    assert!(matches!(server_res, Err(TransportError::Timeout)), "got {server_res:?}");
    assert!(!trust_a.read().unwrap().is_trusted(id_b_id));
    assert!(!trust_b.read().unwrap().is_trusted(id_a_id));

    let g = guard_check.lock().await;
    assert_eq!(g.pending_count(), 0);
    assert_eq!(g.failures_for_ip("127.0.0.1".parse().unwrap()), 1);
}

#[tokio::test]
async fn three_rejected_pairings_trigger_source_cooldown() {
    let id_a = Identity::generate().unwrap();
    let id_b = Identity::generate().unwrap();
    let trust_a = support::trust_store("cooldown-a");
    let trust_b = support::trust_store("cooldown-b");
    let config = PairingConfig { session_ttl: Duration::from_secs(2), ..Default::default() };
    let server = PairingServer::bind("127.0.0.1:0", &id_b).await.unwrap();
    let addr = server.local_addr().unwrap();
    let guard = Arc::new(Mutex::new(PairingGuard::new(&config)));
    let allow = Arc::new(AtomicBool::new(true));
    let info_a = support::pairing_info("laptop-a", 24800);
    let info_b = support::pairing_info("laptop-b", 24800);

    for attempt in 0..3 {
        let server_fut =
            server.accept_and_pair(&guard, &allow, &info_b, &config, &trust_b, support::fixed_prompt(false));
        let client_fut = pair_with_peer(addr, &id_a, &info_a, &config, &trust_a, support::fixed_prompt(false));
        let (server_res, client_res) = tokio::join!(server_fut, client_fut);
        assert!(matches!(server_res, Err(TransportError::PairingRejected)), "attempt {attempt}: {server_res:?}");
        assert!(client_res.is_err());
    }
    {
        let g = guard.lock().await;
        let source = "127.0.0.1".parse().unwrap();
        assert!(g.is_in_cooldown_at(source, Instant::now()));
        assert_eq!(g.failures_for_ip(source), 0);
        assert_eq!(g.pending_count(), 0);
    }

    let server_fut = server.accept_and_pair(&guard, &allow, &info_b, &config, &trust_b, support::fixed_prompt(false));
    let client_fut = pair_with_peer(addr, &id_a, &info_a, &config, &trust_a, support::fixed_prompt(false));
    let (server_res, client_res) =
        tokio::join!(timeout(Duration::from_secs(2), server_fut), timeout(Duration::from_secs(2), client_fut));
    assert!(matches!(server_res.unwrap(), Err(TransportError::PairingCooldown)));
    assert!(client_res.unwrap().is_err());
    assert!(!trust_a.read().unwrap().is_trusted(support::device_id(&id_b)));
    assert!(!trust_b.read().unwrap().is_trusted(support::device_id(&id_a)));
}

#[tokio::test]
async fn global_pending_pairing_limit_is_enforced() {
    let id_a = Arc::new(Identity::generate().unwrap());
    let id_b = Arc::new(Identity::generate().unwrap());
    let trust_a = support::trust_store("pending-a");
    let trust_b = support::trust_store("pending-b");
    let config = PairingConfig {
        session_ttl: Duration::from_secs(5),
        max_pending_sessions: 1,
        max_pending_per_ip: 4,
        ..Default::default()
    };
    let server = Arc::new(PairingServer::bind("127.0.0.1:0", &id_b).await.unwrap());
    let addr = server.local_addr().unwrap();
    let guard = Arc::new(Mutex::new(PairingGuard::new(&config)));
    let allow = Arc::new(AtomicBool::new(true));
    let info_a = support::pairing_info("laptop-a", 24800);
    let info_b = support::pairing_info("laptop-b", 24800);

    let first_server = {
        let server = server.clone();
        let guard = guard.clone();
        let allow = allow.clone();
        let info_b = info_b.clone();
        let config = config.clone();
        let trust_b = trust_b.clone();
        tokio::spawn(async move {
            server.accept_and_pair(&guard, &allow, &info_b, &config, &trust_b, support::hanging_prompt()).await
        })
    };
    let first_client = {
        let id_a = id_a.clone();
        let info_a = info_a.clone();
        let config = config.clone();
        let trust_a = trust_a.clone();
        tokio::spawn(async move {
            pair_with_peer(addr, &id_a, &info_a, &config, &trust_a, support::fixed_prompt(true)).await
        })
    };
    let mut reached = false;
    for _ in 0..200 {
        if guard.lock().await.pending_count() == 1 {
            reached = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(reached, "first pairing session should become pending");

    let second_server = {
        let server = server.clone();
        let guard = guard.clone();
        let allow = allow.clone();
        let info_b = info_b.clone();
        let config = config.clone();
        let trust_b = trust_b.clone();
        tokio::spawn(async move {
            server.accept_and_pair(&guard, &allow, &info_b, &config, &trust_b, support::fixed_prompt(true)).await
        })
    };
    let second_client = {
        let id_a = id_a.clone();
        let info_a = info_a.clone();
        let config = config.clone();
        let trust_a = trust_a.clone();
        tokio::spawn(async move {
            pair_with_peer(addr, &id_a, &info_a, &config, &trust_a, support::fixed_prompt(true)).await
        })
    };
    let second_server_res = timeout(Duration::from_secs(2), second_server).await.unwrap().unwrap();
    let second_client_res = timeout(Duration::from_secs(2), second_client).await.unwrap().unwrap();
    assert!(matches!(second_server_res, Err(TransportError::TooManyPendingPairings)), "got {second_server_res:?}");
    assert!(second_client_res.is_err());
    assert_eq!(guard.lock().await.pending_count(), 1);
    drop(allow);
    first_server.abort();
    first_client.abort();
}
