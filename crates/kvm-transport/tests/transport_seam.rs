//! 可插拔传输接缝测试：
//! - 注入内存测试后端，验证快控制通道与慢数据通道都可替换，且对等连接管理与传输实现解耦；
//! - 可暂停的测试后端验证「握手已在传输层完成但 `accept_loop` 尚未分发」时撤销生效，在途快通道被拒绝并关闭；
//! - 配对路径与业务路径通过独立 trait/接口隔离。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvm_event::DeviceId;
use kvm_proto::Frame;
use kvm_transport::{
    AcceptedTransport, Identity, PairingBackend, PairingTransport, PeerPool, PeerTransport, TcpTlsPairingBackend,
    TransportBackend, TransportContext, TransportListener, TrustedSet,
};
use tokio::io::AsyncReadExt;
use tokio::sync::{Notify, mpsc};
use tokio::time::timeout;

/// 极简内存业务传输后端：bind 记录端点，dial 端直接连接对应 listener 的入站队列。
#[derive(Default)]
struct InMemoryBackend {
    endpoints: Mutex<HashMap<SocketAddr, mpsc::Sender<AcceptedTransport>>>,
    next_port: std::sync::atomic::AtomicU16,
}

impl InMemoryBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self { next_port: std::sync::atomic::AtomicU16::new(20000), ..Default::default() })
    }
}

struct InMemoryListener {
    addr: SocketAddr,
    rx: tokio::sync::Mutex<mpsc::Receiver<AcceptedTransport>>,
    _pairing_wait: Arc<Notify>,
}

impl TransportListener for InMemoryListener {
    fn local_addr(&self) -> Result<SocketAddr, kvm_transport::TransportError> {
        Ok(self.addr)
    }

    fn accept(&self) -> kvm_transport::BoxFuture<'_, Result<AcceptedTransport, kvm_transport::TransportError>> {
        Box::pin(async move {
            self.rx
                .lock()
                .await
                .recv()
                .await
                .ok_or_else(|| kvm_transport::TransportError::Protocol("listener closed".to_string()))
        })
    }

    fn accept_pairing(
        &self,
    ) -> kvm_transport::BoxFuture<'_, Result<kvm_transport::AcceptedPairing, kvm_transport::TransportError>> {
        Box::pin(async move {
            // 内存业务后端不承载配对 ALPN：永远等待但可被取消。
            self._pairing_wait.notified().await;
            Err(kvm_transport::TransportError::Protocol("no pairing on in-memory backend".to_string()))
        })
    }
}

impl TransportBackend for InMemoryBackend {
    fn bind(
        &self,
        _addr: SocketAddr,
        _context: TransportContext,
    ) -> kvm_transport::BoxFuture<'_, Result<Box<dyn TransportListener>, kvm_transport::TransportError>> {
        Box::pin(async move {
            let port = self.next_port.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
            let (tx, rx) = mpsc::channel(16);
            self.endpoints.lock().unwrap().insert(addr, tx);
            Ok(Box::new(InMemoryListener {
                addr,
                rx: tokio::sync::Mutex::new(rx),
                _pairing_wait: Arc::new(Notify::new()),
            }) as Box<dyn TransportListener>)
        })
    }

    fn dial_fast(
        &self,
        addr: SocketAddr,
        _expected_peer_id: DeviceId,
        context: TransportContext,
    ) -> kvm_transport::BoxFuture<'_, Result<Box<dyn PeerTransport>, kvm_transport::TransportError>> {
        Box::pin(async move {
            let dialer = context.identity.fingerprint.device_id();
            let tx =
                self.endpoints.lock().unwrap().get(&addr).cloned().ok_or(kvm_transport::TransportError::Untrusted)?;
            let (client, server) = tokio::io::duplex(64 * 1024);
            tx.send(AcceptedTransport::Fast {
                peer_id: dialer,
                peer_addr: addr,
                stream: Box::new(server) as Box<dyn PeerTransport>,
            })
            .await
            .map_err(|_| kvm_transport::TransportError::Protocol("listener gone".to_string()))?;
            Ok(Box::new(client) as Box<dyn PeerTransport>)
        })
    }

    fn dial_slow(
        &self,
        addr: SocketAddr,
        _expected_peer_id: DeviceId,
        context: TransportContext,
    ) -> kvm_transport::BoxFuture<'_, Result<Box<dyn PeerTransport>, kvm_transport::TransportError>> {
        Box::pin(async move {
            let dialer = context.identity.fingerprint.device_id();
            let tx =
                self.endpoints.lock().unwrap().get(&addr).cloned().ok_or(kvm_transport::TransportError::Untrusted)?;
            let (client, server) = tokio::io::duplex(64 * 1024);
            tx.send(AcceptedTransport::Slow {
                peer_id: dialer,
                peer_addr: addr,
                stream: Box::new(server) as Box<dyn PeerTransport>,
            })
            .await
            .map_err(|_| kvm_transport::TransportError::Protocol("listener gone".to_string()))?;
            Ok(Box::new(client) as Box<dyn PeerTransport>)
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn injected_backend_replaces_fast_and_slow_channels_without_tcp() {
    let backend = InMemoryBackend::new();
    let id_a = Identity::generate().unwrap();
    let id_b = Identity::generate().unwrap();
    let dev_a = id_a.fingerprint.device_id();
    let dev_b = id_b.fingerprint.device_id();

    let backend_arc: Arc<dyn TransportBackend> = backend.clone();
    let pool_a = Arc::new(
        PeerPool::bind_with_backend(backend_arc.clone(), id_a, "127.0.0.1:0", support::pool::test_config())
            .await
            .unwrap(),
    );
    let pool_b = Arc::new(
        PeerPool::bind_with_backend(backend_arc, id_b, "127.0.0.1:0", support::pool::test_config()).await.unwrap(),
    );
    let addr_a = pool_a.local_addr();
    let addr_b = pool_b.local_addr();

    // 让较小 id 发起快速连接：两者互相 upsert 信任与地址。
    // 由于内存后端的 addr 由各自 bind 返回，先 upsert 再等待连接。
    pool_a.upsert_trusted_peer(dev_b, [addr_b]);
    pool_b.upsert_trusted_peer(dev_a, [addr_a]);
    support::pool::wait_for_connected(&pool_a, 1, Duration::from_secs(3)).await;
    support::pool::wait_for_connected(&pool_b, 1, Duration::from_secs(3)).await;

    // 快通道走注入的后端（内存 duplex）正常收发帧。
    let fast = Frame::Enter { serial: 42 };
    pool_a.try_send(dev_b, fast.clone()).unwrap();
    let got = support::pool::recv_frame_from(&pool_b, dev_a, Duration::from_secs(2)).await;
    assert_eq!(got, fast, "fast control must flow over the injected in-memory backend");

    // 慢通道也走注入的后端：A 向 B 打开慢通道，B 收到的是被接受为 Slow 的流。
    let slow = pool_a.open_slow_channel(dev_b).await.unwrap();
    let _b_slow = timeout(Duration::from_secs(2), pool_b.next_slow()).await.unwrap().unwrap();
    slow.send_frame(kvm_proto::SlowFrame::DataReject { rev: 1, reason: kvm_core::ClipboardRejectReason::NotFound })
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pairing_seam_is_independent_from_business_backend() {
    // 默认配对后端与业务后端是两个独立 trait 对象；配对拨号走 TcpTlsPairingBackend。
    let pairing_backend = TcpTlsPairingBackend::new();
    let listener_id = Identity::generate().unwrap();
    let dialer_id = Identity::generate().unwrap();
    let ctx = |id: &Identity| TransportContext {
        identity: Arc::new(id.clone()),
        trusted: TrustedSet::new(),
        handshake_timeout: Duration::from_secs(2),
    };
    let listener = pairing_backend.bind_pairing("127.0.0.1:0".parse().unwrap(), ctx(&listener_id)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept = tokio::spawn(async move { listener.accept_pairing().await });
    let dialed: Box<dyn PairingTransport> = pairing_backend.dial_pairing(addr, ctx(&dialer_id)).await.unwrap();
    assert_eq!(dialed.peer_device_id().unwrap(), listener_id.fingerprint.device_id());
    let accepted = accept.await.unwrap().unwrap();
    assert_eq!(accepted.peer_device_id().unwrap(), dialer_id.fingerprint.device_id());
}

/// 可暂停的后端：把已完成的「握手」结果挂在 gate 上，直到测试显式放行才交给 `accept()`。
struct PausableBackend {
    inner: Arc<InMemoryBackend>,
    gate: Arc<Notify>,
    ready: Arc<Notify>,
}

impl TransportBackend for PausableBackend {
    fn bind(
        &self,
        addr: SocketAddr,
        context: TransportContext,
    ) -> kvm_transport::BoxFuture<'_, Result<Box<dyn TransportListener>, kvm_transport::TransportError>> {
        Box::pin(async move {
            let inner = self.inner.bind(addr, context).await?;
            Ok(Box::new(PausableListener { inner, gate: self.gate.clone(), ready: self.ready.clone() })
                as Box<dyn TransportListener>)
        })
    }

    fn dial_fast(
        &self,
        addr: SocketAddr,
        expected_peer_id: DeviceId,
        context: TransportContext,
    ) -> kvm_transport::BoxFuture<'_, Result<Box<dyn PeerTransport>, kvm_transport::TransportError>> {
        self.inner.dial_fast(addr, expected_peer_id, context)
    }

    fn dial_slow(
        &self,
        addr: SocketAddr,
        expected_peer_id: DeviceId,
        context: TransportContext,
    ) -> kvm_transport::BoxFuture<'_, Result<Box<dyn PeerTransport>, kvm_transport::TransportError>> {
        self.inner.dial_slow(addr, expected_peer_id, context)
    }
}

struct PausableListener {
    inner: Box<dyn TransportListener>,
    gate: Arc<Notify>,
    ready: Arc<Notify>,
}

impl TransportListener for PausableListener {
    fn local_addr(&self) -> Result<SocketAddr, kvm_transport::TransportError> {
        self.inner.local_addr()
    }

    fn accept(&self) -> kvm_transport::BoxFuture<'_, Result<AcceptedTransport, kvm_transport::TransportError>> {
        Box::pin(async move {
            let accepted = self.inner.accept().await?;
            // 握手在内层已“完成”：通知测试停在此刻（握手完成、尚未注册）。
            self.ready.notify_one();
            self.gate.notified().await;
            Ok(accepted)
        })
    }

    fn accept_pairing(
        &self,
    ) -> kvm_transport::BoxFuture<'_, Result<kvm_transport::AcceptedPairing, kvm_transport::TransportError>> {
        self.inner.accept_pairing()
    }
}

/// 验证握手已在传输层完成但 `accept_loop` 尚未分发时撤销生效，
/// `handle_incoming_fast` 会拒绝该在途快通道并立刻关闭对端流。
/// （`register_active` 持 `state` 锁复核信任的并发竞态由 `peer_pool::tests::revoke_before_registration_blocks_in_flight_fast_link` 直接单测覆盖。）
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revocation_after_handshake_before_accept_dispatch_rejects_in_flight_stream() {
    let inner = InMemoryBackend::new();
    let gate = Arc::new(Notify::new());
    let ready = Arc::new(Notify::new());
    let pausable = Arc::new(PausableBackend { inner: inner.clone(), gate: gate.clone(), ready: ready.clone() });

    let local_id = Identity::generate().unwrap();
    let local_dev = local_id.fingerprint.device_id();
    // 确定性保证 peer_dev < local_dev，确保必走撤销检查路径而非在较大 DeviceId 去重分支提前退出。
    let peer_id = support::pool::identity_less_than(local_dev);
    let peer_dev = peer_id.fingerprint.device_id();
    assert!(peer_dev.0 < local_dev.0);

    let backend_arc: Arc<dyn TransportBackend> = pausable.clone();
    let pool =
        PeerPool::bind_with_backend(backend_arc, local_id, "127.0.0.1:0", support::pool::test_config()).await.unwrap();
    let addr = pool.local_addr();

    // 先授信，随后发起一个已完成“握手”但被 gate 暂停在 accept_loop 分发之前的入站快连接。
    pool.upsert_trusted_peer(peer_dev, ["127.0.0.1:1".parse().unwrap()]);
    let in_memory_dial = inner.clone();
    let dial_handle = tokio::spawn(async move {
        in_memory_dial
            .dial_fast(
                addr,
                local_dev,
                TransportContext {
                    identity: Arc::new(peer_id),
                    trusted: TrustedSet::new(),
                    handshake_timeout: Duration::from_secs(2),
                },
            )
            .await
    });
    // 等内层 accept 返回（“握手完成”），但此时 pool 的 accept_loop 被 gate 卡在分发之前。
    timeout(Duration::from_secs(2), ready.notified()).await.unwrap();

    // 在分发前完成撤销。
    pool.revoke_peer(peer_dev);
    assert!(!pool.is_trusted(peer_dev));

    // 放行 gate：handle_incoming_fast 拒绝该流并释放服务端句柄，客户端应立即读到 EOF。
    gate.notify_one();
    let mut client_stream = dial_handle.await.unwrap().unwrap();
    let mut buf = [0u8; 1];
    let n = timeout(Duration::from_secs(2), client_stream.read(&mut buf))
        .await
        .expect("timed out waiting for rejected stream EOF")
        .expect("duplex read");
    assert_eq!(n, 0, "rejected in-flight fast stream must be closed immediately");
    assert!(!pool.is_connected(peer_dev), "revoked in-flight fast link must not register");
}
