//! Single-port TCP + TLS 1.3 listener with ALPN and role-prefix isolation.
//!
//! One listener accepts both `edgekvm-pair/1` pairing connections and strict
//! `edgekvm/1` business connections. Pairing connections are handed off as a
//! separate variant and never become fast/slow data streams. Business streams
//! carry a one-byte [`ChannelRole`] prefix immediately after the TLS handshake.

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
use tokio_rustls::client::TlsStream;
use tokio_rustls::{LazyConfigAcceptor, TlsConnector};
use tracing::debug;

use crate::pairing_tls::{PairingConnection, PairingTlsSetup};
use crate::tls::{business_dialer_config, business_listener_config, classify_handshake_error};
use crate::transport_trait::{
    AcceptedTransport, BoxFuture, PeerTransport, TransportBackend, TransportContext, TransportListener, TrustedSet,
};
use crate::{Fingerprint, Identity, TransportError};

/// One-byte acknowledgement sent after strict mTLS and role dispatch succeed.
/// It lets the dialing side observe certificate acceptance by the listening side
/// instead of racing TLS 1.3's post-handshake alert delivery.
const ROLE_ACK: u8 = 0xA5;
const MAX_CONCURRENT_HANDSHAKES: usize = 64;

/// Single-port listener dispatching pairing and business channels.
pub struct PeerListener {
    inner: tokio::net::TcpListener,
    business: Arc<rustls::ServerConfig>,
    pairing: Arc<rustls::ServerConfig>,
    trusted: TrustedSet,
    handshake_timeout: Duration,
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

    /// Accept and classify one incoming connection.
    pub async fn accept(&self) -> Result<AcceptedTransport, TransportError> {
        let (tcp, peer_addr) = self.accept_tcp().await?;
        self.handshake(tcp, peer_addr).await
    }

    /// Complete the TLS handshake for an accepted TCP stream and classify it.
    pub async fn handshake(&self, tcp: TcpStream, peer_addr: SocketAddr) -> Result<AcceptedTransport, TransportError> {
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
            return Ok(AcceptedTransport::Pairing {
                peer_addr,
                connection: Box::new(PairingConnection::Server(stream)),
            });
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
        match role {
            ChannelRole::FastControl => {
                Ok(AcceptedTransport::Fast { peer_id, peer_addr, stream: Box::new(stream) as Box<dyn PeerTransport> })
            }
            ChannelRole::SlowData => {
                Ok(AcceptedTransport::Slow { peer_id, peer_addr, stream: Box::new(stream) as Box<dyn PeerTransport> })
            }
        }
    }
}

impl TransportListener for PeerListener {
    fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        PeerListener::local_addr(self).map_err(TransportError::Io)
    }

    fn accept(&self) -> BoxFuture<'_, Result<AcceptedTransport, TransportError>> {
        Box::pin(async move { PeerListener::accept(self).await })
    }
}

/// Concurrent accept adapter used by [`TcpTlsBackend`] so one slow handshake
/// cannot stall other incoming connections.
struct ConcurrentListener {
    addr: SocketAddr,
    rx: Mutex<mpsc::UnboundedReceiver<Result<AcceptedTransport, TransportError>>>,
    accept_task: JoinHandle<()>,
}

impl ConcurrentListener {
    fn spawn(listener: PeerListener) -> Self {
        let addr = listener.local_addr().unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
        let listener = Arc::new(listener);
        let (tx, rx) = mpsc::unbounded_channel();
        let handshake_limit = Arc::new(Semaphore::new(MAX_CONCURRENT_HANDSHAKES));
        let accept_task = tokio::spawn(async move {
            loop {
                match listener.accept_tcp().await {
                    Ok((tcp, peer_addr)) => {
                        let Ok(permit) = handshake_limit.clone().try_acquire_owned() else {
                            debug!(%peer_addr, "dropping inbound connection: concurrent TLS handshake limit reached");
                            drop(tcp);
                            continue;
                        };
                        let listener = listener.clone();
                        let tx = tx.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let result = listener.handshake(tcp, peer_addr).await;
                            let _ = tx.send(result);
                        });
                    }
                    Err(err) => {
                        debug!(?err, "TCP accept failed");
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            }
        });
        Self { addr, rx: Mutex::new(rx), accept_task }
    }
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
            self.rx.lock().await.recv().await.unwrap_or_else(|| {
                Err(TransportError::Io(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "listener closed")))
            })
        })
    }
}

/// Primary concrete backend: TCP + TLS 1.3 mTLS on a single listening port.
#[derive(Debug, Default, Clone, Copy)]
pub struct TcpTlsBackend;

impl TcpTlsBackend {
    pub fn new() -> Self {
        Self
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
            let listener: Box<dyn TransportListener> = Box::new(ConcurrentListener::spawn(listener));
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
) -> Result<TlsStream<TcpStream>, TransportError> {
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
