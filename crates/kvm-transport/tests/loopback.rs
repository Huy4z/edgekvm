//! 本机回环上的端到端单连接测试：双向认证成功、任一方不信任对方时数据进不来。
//!
//! 走生产单端口 mTLS 路径（[`TcpTlsBackend`] 的角色分流与确认握手），而不是绕过它的私有入口。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use kvm_event::InputEvent;
use kvm_proto::Frame;
use kvm_transport::{
    AcceptedTransport, Identity, PeerLink, PeerLinkConfig, PeerTransport, TcpTlsBackend, TransportBackend,
    TransportContext, TrustedSet,
};
use tokio::time::timeout;

struct Connected {
    server: Box<dyn PeerTransport>,
    client: Box<dyn PeerTransport>,
}

async fn setup(server_trusts_client: bool, client_trusts_server: bool) -> Option<Connected> {
    let server_id = Identity::generate().unwrap();
    let client_id = Identity::generate().unwrap();
    let server_dev = server_id.fingerprint.device_id();
    let client_dev = client_id.fingerprint.device_id();
    let s_trusted = if server_trusts_client { TrustedSet::from_device_ids([client_dev]) } else { TrustedSet::new() };
    let c_trusted = if client_trusts_server { TrustedSet::from_device_ids([server_dev]) } else { TrustedSet::new() };

    let backend = TcpTlsBackend::new();
    let listener = backend
        .bind(
            "127.0.0.1:0".parse().unwrap(),
            TransportContext {
                identity: Arc::new(server_id.clone()),
                trusted: s_trusted,
                handshake_timeout: Duration::from_secs(2),
            },
        )
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move { listener.accept().await });
    let client = backend
        .dial_fast(
            addr,
            server_dev,
            TransportContext {
                identity: Arc::new(client_id),
                trusted: c_trusted,
                handshake_timeout: Duration::from_millis(800),
            },
        )
        .await;
    // 被拒绝的握手不会进入 accept 队列：服务端 accept 应超时。
    let server = timeout(Duration::from_millis(500), server_task).await.ok().and_then(|joined| joined.ok());
    match (server, client) {
        (Some(Ok(AcceptedTransport::Fast { peer_id, stream, .. })), Ok(client_stream)) if peer_id == client_dev => {
            Some(Connected { server: stream, client: client_stream })
        }
        _ => None,
    }
}

#[tokio::test]
async fn mutual_trust_exchanges_frames_both_ways() {
    let Connected { server, client } = setup(true, true).await.expect("mutual trust must connect");
    let mut s_link = PeerLink::spawn(
        server,
        kvm_proto::DeviceId([1; 32]),
        "127.0.0.1:0".parse().unwrap(),
        PeerLinkConfig::default(),
    );
    let mut c_link = PeerLink::spawn(
        client,
        kvm_proto::DeviceId([2; 32]),
        "127.0.0.1:0".parse().unwrap(),
        PeerLinkConfig::default(),
    );

    let key = Frame::Input { seq: 1, ts_us: 5, event: InputEvent::Key { code: 30, pressed: true } };
    c_link.try_send(key.clone()).unwrap();
    c_link.try_send(Frame::Ping { nonce: 9 }).unwrap();
    assert_eq!(timeout(Duration::from_secs(2), s_link.recv()).await.unwrap(), Some(key));
    assert_eq!(timeout(Duration::from_secs(2), s_link.recv()).await.unwrap(), Some(Frame::Ping { nonce: 9 }));

    s_link.try_send(Frame::Pong { nonce: 9 }).unwrap();
    assert_eq!(timeout(Duration::from_secs(2), c_link.recv()).await.unwrap(), Some(Frame::Pong { nonce: 9 }));
}

/// 任一方不信任对方时连接必须无法建立或建立后立刻断开，绝不能收到对端数据。
async fn assert_no_data_flows(conn: Option<Connected>) {
    if let Some(Connected { server, client }) = conn {
        // 若 TLS 握手侥幸完成（例如 TLS 1.3 延迟告警），随后立刻断开且收不到任何帧。
        let mut s_link = PeerLink::spawn(
            server,
            kvm_proto::DeviceId([0; 32]),
            "127.0.0.1:0".parse().unwrap(),
            PeerLinkConfig::default(),
        );
        let mut c_link = PeerLink::spawn(
            client,
            kvm_proto::DeviceId([0; 32]),
            "127.0.0.1:0".parse().unwrap(),
            PeerLinkConfig::default(),
        );
        let _ = c_link.try_send(Frame::Ping { nonce: 1 });
        assert_eq!(timeout(Duration::from_secs(2), s_link.recv()).await.unwrap(), None);
        assert_eq!(timeout(Duration::from_secs(2), c_link.recv()).await.unwrap(), None);
    }
}

#[tokio::test]
async fn server_rejects_unknown_client() {
    let conn = setup(false, true).await;
    assert!(conn.is_none(), "server must reject an unknown client certificate");
    assert_no_data_flows(conn).await;
}

#[tokio::test]
async fn client_rejects_unknown_server() {
    let conn = setup(true, false).await;
    assert!(conn.is_none(), "client must reject an unknown server certificate");
    assert_no_data_flows(conn).await;
}
