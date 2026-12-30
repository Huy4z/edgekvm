//! 本机回环上的端到端传输测试：双向认证成功、任一方不信任对方时数据进不来。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::Duration;

use kvm_event::InputEvent;
use kvm_proto::Frame;
use kvm_transport::{Connection, Identity, TcpListener, TlsSetup, connect};
use tokio::time::timeout;

async fn setup(server_trusts_client: bool, client_trusts_server: bool) -> (Option<Connection>, Option<Connection>) {
    let server_id = Identity::generate().unwrap();
    let client_id = Identity::generate().unwrap();
    let s_trust = if server_trusts_client { vec![client_id.fingerprint] } else { vec![] };
    let c_trust = if client_trusts_server { vec![server_id.fingerprint] } else { vec![] };
    let s_tls = TlsSetup::new(&server_id, &s_trust).unwrap();
    let c_tls = TlsSetup::new(&client_id, &c_trust).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0", &s_tls).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { listener.accept().await });
    let client = connect(addr, &c_tls).await;
    let server = server.await.unwrap();

    if let (Ok(s), Ok(c)) = (&server, &client) {
        assert_eq!(s.peer_fingerprint, Some(client_id.fingerprint));
        assert_eq!(c.peer_fingerprint, Some(server_id.fingerprint));
    }
    (server.ok(), client.ok())
}

#[tokio::test]
async fn mutual_trust_exchanges_frames_both_ways() {
    let (s, c) = setup(true, true).await;
    let (mut s, mut c) = (s.unwrap(), c.unwrap());

    let key = Frame::Input { seq: 1, ts_us: 5, event: InputEvent::Key { code: 30, pressed: true } };
    c.try_send(key.clone()).unwrap();
    c.try_send(Frame::Ping { nonce: 9 }).unwrap();
    assert_eq!(timeout(Duration::from_secs(2), s.recv()).await.unwrap(), Some(key));
    assert_eq!(timeout(Duration::from_secs(2), s.recv()).await.unwrap(), Some(Frame::Ping { nonce: 9 }));

    s.try_send(Frame::Pong { nonce: 9 }).unwrap();
    assert_eq!(timeout(Duration::from_secs(2), c.recv()).await.unwrap(), Some(Frame::Pong { nonce: 9 }));

    drop(s);
    assert_eq!(timeout(Duration::from_secs(2), c.recv()).await.unwrap(), None, "peer drop is observed");
}

/// 对任一端来说：连接要么建不起来，要么建起来后立刻断开，绝不能收到对端的数据。
async fn assert_no_data_flows(s: Option<Connection>, c: Option<Connection>) {
    assert!(s.is_none() || c.is_none(), "at least one side must fail the handshake");
    for mut conn in [s, c].into_iter().flatten() {
        let _ = conn.try_send(Frame::Ping { nonce: 1 });
        let got = timeout(Duration::from_secs(2), conn.recv()).await.unwrap();
        assert_eq!(got, None);
    }
}

#[tokio::test]
async fn server_rejects_unknown_client() {
    let (s, c) = setup(false, true).await;
    assert_no_data_flows(s, c).await;
}

#[tokio::test]
async fn client_rejects_unknown_server() {
    let (s, c) = setup(true, false).await;
    assert_no_data_flows(s, c).await;
}

#[tokio::test]
async fn in_memory_pair_works() {
    let (a, mut b) = Connection::pair();
    a.try_send(Frame::Enter { serial: 3 }).unwrap();
    assert_eq!(timeout(Duration::from_secs(1), b.recv()).await.unwrap(), Some(Frame::Enter { serial: 3 }));
}
