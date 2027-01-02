//! Single-port TCP + TLS 1.3 listener with ALPN and role-prefix isolation.
//!
//! One listener accepts both `edgekvm-pair/1` pairing connections and strict
//! `edgekvm/1` business connections on the same port. Pairing connections are handed
//! off as [`PairingTransport`] through [`TransportListener::accept_pairing`] and never
//! become fast/slow data streams; business streams carry a one-byte [`ChannelRole`]
//! prefix immediately after the TLS handshake and are delivered through
//! [`TransportListener::accept`].
//!
//! Both accepted handshakes and outbound dials share one global concurrent-handshake
//! cap ([`MAX_CONCURRENT_HANDSHAKES`]); a peer opening many slow connections cannot
//! starve legitimate handshakes in either direction. Completed connections are queued
//! in bounded channels; when the consumer is slow the overflow is dropped with a
//! warning instead of unbounded buffering.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kvm_event::DeviceId;
use kvm_proto::{ALPN_BUSINESS, ALPN_PAIRING, ChannelRole};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, ToSocketAddrs};
use tokio::sync::{Mutex, Semaphore, mpsc};
use tokio::task::JoinHandle;
use tokio::time::timeout_at;
use tokio_rustls::client::TlsStream as ClientTlsStream;
use tokio_rustls::server::TlsStream as ServerTlsStream;
use tokio_rustls::{LazyConfigAcceptor, TlsConnector};
use tracing::{debug, warn};

use crate::pairing_tls::{PairingConnection, PairingTlsSetup};
use crate::tls::{business_dialer_config, business_listener_config, classify_handshake_error};
use crate::transport_trait::{
    AcceptedPairing, AcceptedTransport, BoxFuture, PeerTransport, TransportBackend, TransportContext,
    TransportListener, TrustedSet,
};
use crate::{Fingerprint, Identity, TransportError};

/// One-byte acknowledgement sent after strict mTLS and role dispatch succeed.
/// It lets the dialing side observe certificate acceptance by the listening side
/// instead of racing TLS 1.3's post-handshake alert delivery.
const ROLE_ACK: u8 = 0xA5;
/// Global cap on concurrent in-flight TLS handshakes per backend (accept + dial).
pub const MAX_CONCURRENT_HANDSHAKES: usize = 64;
/// 并发握手完成后待上层取走的已分类连接队列上限。
/// 队列满时立即丢弃刚到达的连接并记录告警，避免监听端在消费端变慢时无限堆积 TLS 流与内存。
pub const MAX_PENDING_ACCEPTED: usize = 256;
/// 并发握手完成后待上层取走的已接受配对连接队列上限。
pub const MAX_PENDING_PAIRING: usize = 64;

/// 每个后端实例共享的握手并发闸门：监听接受与主动拨号共用同一上限，
/// 慢速对端无法单方向饿死合法握手。
#[derive(Debug, Clone)]
struct BackendLimits {
    handshakes: Arc<Semaphore>,
    max_pending_accepted: usize,
    max_pending_pairing: usize,
}

impl Default for BackendLimits {
    fn default() -> Self {
        Self {
            handshakes: Arc::new(Semaphore::new(MAX_CONCURRENT_HANDSHAKES)),
            max_pending_accepted: MAX_PENDING_ACCEPTED,
            max_pending_pairing: MAX_PENDING_PAIRING,
        }
    }
}

/// Single-port listener dispatching pairing and business channels.
pub struct PeerListener {
    inner: tokio::net::TcpListener,
    business: Arc<rustls::ServerConfig>,
    pairing: Arc<rustls::ServerConfig>,
    trusted: TrustedSet,
    handshake_timeout: Duration,
}

/// Result of classifying an ALPN-negotiated incoming stream.
enum HandshakeOutcome {
    Business { peer_id: DeviceId, peer_addr: SocketAddr, role: ChannelRole, stream: ServerTlsStream<TcpStream> },
    Pairing { peer_addr: SocketAddr, stream: PairingConnection },
}

impl PeerListener {
    pub async fn bind(
        addr: impl ToSocketAddrs,
        identity: &Identity,
        trusted: TrustedSet,
        handshake_timeout: Duration,
    ) -> Result<Self, TransportError> {
        let inner = tokio::net::TcpListener::bind(addr).await?;
        let business = business_listener_config(identity, trusted.clone())?;
        let pairing = PairingTlsSetup::new(identity)?.server;
        Ok(Self { inner, business, pairing, trusted, handshake_timeout })
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    pub async fn accept_tcp(&self) -> Result<(TcpStream, SocketAddr), TransportError> {
        let (tcp, peer_addr) = self.inner.accept().await?;
        tcp.set_nodelay(true)?;
        Ok((tcp, peer_addr))
    }

    /// Complete the TLS handshake and classify an accepted TCP stream by ALPN.
    async fn handshake(&self, tcp: TcpStream, peer_addr: SocketAddr) -> Result<HandshakeOutcome, TransportError> {
        let deadline = tokio::time::Instant::now() + self.handshake_timeout;
        let acceptor = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), tcp);
        let start = timeout_at(deadline, acceptor)
            .await
            .map_err(|_| TransportError::Timeout)?
            .map_err(classify_handshake_error)?;

        let offered: Vec<Vec<u8>> =
            start.client_hello().alpn().map(|iter| iter.map(|proto| proto.to_vec()).collect()).unwrap_or_default();
        let wants_pairing = offered.iter().any(|proto| proto.as_slice() == ALPN_PAIRING);
        let wants_business = offered.iter().any(|proto| proto.as_slice() == ALPN_BUSINESS);
        let (config, expected_alpn) = if wants_pairing {
            (self.pairing.clone(), ALPN_PAIRING)
        } else if wants_business {
            (self.business.clone(), ALPN_BUSINESS)
        } else {
            return Err(TransportError::Handshake("no supported ALPN offered".to_string()));
        };

        let stream = timeout_at(deadline, start.into_stream(config))
            .await
            .map_err(|_| TransportError::Timeout)?
            .map_err(classify_handshake_error)?;
        if stream.get_ref().1.alpn_protocol() != Some(expected_alpn) {
            return Err(TransportError::Handshake("negotiated ALPN mismatch".to_string()));
        }
        let fingerprint = stream
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|chain| chain.first())
            .map(Fingerprint::of)
            .ok_or_else(|| TransportError::Handshake("peer presented no certificate".to_string()))?;
        let peer_id = fingerprint.device_id();

        if expected_alpn == ALPN_PAIRING {
            return Ok(HandshakeOutcome::Pairing { peer_addr, stream: PairingConnection::Server(stream) });
        }

        if !self.trusted.is_trusted(fingerprint) {
            return Err(TransportError::Untrusted);
        }
        let mut stream = stream;
        let mut role_byte = [0u8; 1];
        timeout_at(deadline, stream.read_exact(&mut role_byte)).await.map_err(|_| TransportError::Timeout)??;
        let role = ChannelRole::from_byte(role_byte[0])
            .ok_or_else(|| TransportError::Protocol(format!("unknown channel role byte {}", role_byte[0])))?;
        timeout_at(deadline, async {
            stream.write_all(&[ROLE_ACK]).await?;
            stream.flush().await?;
            Ok::<(), std::io::Error>(())
        })
        .await
        .map_err(|_| TransportError::Timeout)??;
        debug!(%peer_addr, ?peer_id, ?role, "accepted business stream");
        Ok(HandshakeOutcome::Business { peer_id, peer_addr, role, stream })
    }
}

/// Concurrent accept adapter used by [`TcpTlsBackend`] so one slow handshake
/// cannot stall other incoming connections.
struct ConcurrentListener {
    addr: SocketAddr,
    business_rx: Mutex<mpsc::Receiver<AcceptedTransport>>,
    pairing_rx: Mutex<mpsc::Receiver<AcceptedPairing>>,
    accept_task: JoinHandle<()>,
}

impl ConcurrentListener {
    fn spawn(listener: PeerListener, limits: BackendLimits) -> Self {
        let addr = listener.local_addr().unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
        let listener = Arc::new(listener);
        let (business_tx, business_rx) = mpsc::channel::<AcceptedTransport>(limits.max_pending_accepted.max(1));
        let (pairing_tx, pairing_rx) = mpsc::channel::<AcceptedPairing>(limits.max_pending_pairing.max(1));
        let max_pending_accepted = limits.max_pending_accepted;
        let max_pending_pairing = limits.max_pending_pairing;
        let accept_task = tokio::spawn(async move {
            loop {
                match listener.accept_tcp().await {
                    Ok((tcp, peer_addr)) => {
                        let limit = limits.handshakes.clone();
                        let Ok(permit) = limit.clone().try_acquire_owned() else {
                            debug!(%peer_addr, "dropping inbound connection: concurrent TLS handshake limit reached");
                            drop(tcp);
                            continue;
                        };
                        let listener = listener.clone();
                        let business_tx = business_tx.clone();
                        let pairing_tx = pairing_tx.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let result = listener.handshake(tcp, peer_addr).await;
                            match result {
                                Ok(HandshakeOutcome::Business { peer_id, peer_addr, role, stream }) => {
                                    let business = match role {
                                        ChannelRole::FastControl => accepted_fast(peer_id, peer_addr, stream),
                                        ChannelRole::SlowData => accepted_slow(peer_id, peer_addr, stream),
                                    };
                                    // 有界队列已满时按 §3 丢弃刚分类完的连接并记录告警。
                                    if let Err(mpsc::error::TrySendError::Full(_)) = business_tx.try_send(business) {
                                        warn!(
                                            capacity = max_pending_accepted,
                                            "accepted transport queue full; dropping connection"
                                        );
                                    }
                                }
                                Ok(HandshakeOutcome::Pairing { peer_addr, stream }) => {
                                    let accepted = AcceptedPairing { peer_addr, connection: Box::new(stream) };
                                    if let Err(mpsc::error::TrySendError::Full(_)) = pairing_tx.try_send(accepted) {
                                        warn!(
                                            capacity = max_pending_pairing,
                                            "accepted pairing queue full; dropping pairing connection"
                                        );
                                    }
                                }
                                Err(err) => {
                                    debug!(?err, "inbound handshake rejected");
                                }
                            }
                        });
                    }
                    Err(err) => {
                        debug!(?err, "TCP accept failed");
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            }
        });
        Self { addr, business_rx: Mutex::new(business_rx), pairing_rx: Mutex::new(pairing_rx), accept_task }
    }
}

fn accepted_fast(peer_id: DeviceId, peer_addr: SocketAddr, stream: ServerTlsStream<TcpStream>) -> AcceptedTransport {
    AcceptedTransport::Fast { peer_id, peer_addr, stream: Box::new(stream) as Box<dyn PeerTransport> }
}

fn accepted_slow(peer_id: DeviceId, peer_addr: SocketAddr, stream: ServerTlsStream<TcpStream>) -> AcceptedTransport {
    AcceptedTransport::Slow { peer_id, peer_addr, stream: Box::new(stream) as Box<dyn PeerTransport> }
}

impl Drop for ConcurrentListener {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

impl TransportListener for ConcurrentListener {
    fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.addr)
    }

    fn accept(&self) -> BoxFuture<'_, Result<AcceptedTransport, TransportError>> {
        Box::pin(async move {
            self.business_rx.lock().await.recv().await.ok_or_else(|| {
                TransportError::Io(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "listener closed"))
            })
        })
    }

    fn accept_pairing(&self) -> BoxFuture<'_, Result<AcceptedPairing, TransportError>> {
        Box::pin(async move {
            self.pairing_rx.lock().await.recv().await.ok_or_else(|| {
                TransportError::Io(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "listener closed"))
            })
        })
    }
}

/// Primary concrete backend: TCP + TLS 1.3 mTLS on a single listening port.
#[derive(Debug, Clone, Default)]
pub struct TcpTlsBackend {
    limits: BackendLimits,
}

impl TcpTlsBackend {
    pub fn new() -> Self {
        Self::default()
    }

    /// 构造带自定义并发/队列上限的后端实例（供测试验证背压与饱和行为）。
    pub fn with_limits(
        max_concurrent_handshakes: usize,
        max_pending_accepted: usize,
        max_pending_pairing: usize,
    ) -> Self {
        Self {
            limits: BackendLimits {
                handshakes: Arc::new(Semaphore::new(max_concurrent_handshakes.max(1))),
                max_pending_accepted: max_pending_accepted.max(1),
                max_pending_pairing: max_pending_pairing.max(1),
            },
        }
    }

    fn acquire_dial_permit(&self) -> Result<tokio::sync::OwnedSemaphorePermit, TransportError> {
        self.limits
            .handshakes
            .clone()
            .try_acquire_owned()
            .map_err(|_| TransportError::Handshake("concurrent TLS handshake limit reached".to_string()))
    }
}

impl TransportBackend for TcpTlsBackend {
    fn bind(
        &self,
        addr: SocketAddr,
        context: TransportContext,
    ) -> BoxFuture<'_, Result<Box<dyn TransportListener>, TransportError>> {
        Box::pin(async move {
            let listener =
                PeerListener::bind(addr, &context.identity, context.trusted, context.handshake_timeout).await?;
            let listener: Box<dyn TransportListener> =
                Box::new(ConcurrentListener::spawn(listener, self.limits.clone()));
            Ok(listener)
        })
    }

    fn dial_fast(
        &self,
        addr: SocketAddr,
        expected_peer_id: DeviceId,
        context: TransportContext,
    ) -> BoxFuture<'_, Result<Box<dyn PeerTransport>, TransportError>> {
        Box::pin(async move {
            let _permit = self.acquire_dial_permit()?;
            let stream = dial_business(addr, expected_peer_id, ChannelRole::FastControl, &context).await?;
            Ok(Box::new(stream) as Box<dyn PeerTransport>)
        })
    }

    fn dial_slow(
        &self,
        addr: SocketAddr,
        expected_peer_id: DeviceId,
        context: TransportContext,
    ) -> BoxFuture<'_, Result<Box<dyn PeerTransport>, TransportError>> {
        Box::pin(async move {
            let _permit = self.acquire_dial_permit()?;
            let stream = dial_business(addr, expected_peer_id, ChannelRole::SlowData, &context).await?;
            Ok(Box::new(stream) as Box<dyn PeerTransport>)
        })
    }
}

async fn dial_business(
    addr: SocketAddr,
    expected_peer_id: DeviceId,
    role: ChannelRole,
    context: &TransportContext,
) -> Result<ClientTlsStream<TcpStream>, TransportError> {
    let deadline = tokio::time::Instant::now() + context.handshake_timeout;
    let tcp = timeout_at(deadline, TcpStream::connect(addr)).await.map_err(|_| TransportError::Timeout)??;
    tcp.set_nodelay(true)?;
    let config = business_dialer_config(&context.identity, context.trusted.clone())?;
    let connector = TlsConnector::from(config);
    let name = crate::tls::placeholder_server_name()?;
    let mut stream = timeout_at(deadline, connector.connect(name, tcp))
        .await
        .map_err(|_| TransportError::Timeout)?
        .map_err(classify_handshake_error)?;
    if stream.get_ref().1.alpn_protocol() != Some(ALPN_BUSINESS) {
        return Err(TransportError::Handshake("business channel ALPN mismatch".to_string()));
    }
    let fingerprint = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|chain| chain.first())
        .map(Fingerprint::of)
        .ok_or_else(|| TransportError::Handshake("peer presented no certificate".to_string()))?;
    if !context.trusted.is_trusted(fingerprint) || fingerprint.device_id() != expected_peer_id {
        debug!(%addr, ?expected_peer_id, actual_peer_id = ?fingerprint.device_id(), "outbound mTLS peer identity mismatch");
        return Err(TransportError::Untrusted);
    }
    timeout_at(deadline, async {
        stream.write_all(&[role.as_u8()]).await?;
        stream.flush().await?;
        Ok::<(), std::io::Error>(())
    })
    .await
    .map_err(|_| TransportError::Timeout)??;
    let mut ack = [0u8; 1];
    timeout_at(deadline, stream.read_exact(&mut ack)).await.map_err(|_| TransportError::Timeout)??;
    if ack[0] != ROLE_ACK {
        return Err(TransportError::Protocol(format!("bad channel role acknowledgement {}", ack[0])));
    }
    Ok(stream)
}
