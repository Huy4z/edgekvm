//! 配对专用 TLS 1.3 通道：ALPN 固定为 `edgekvm-pair/1`，允许未知自签名证书
//! 完成握手，但仍强制校验 TLS 1.3 握手中的私钥签名（证明对端持有该证书私钥）。
//!
//! 配对连接通过 [`PairingTransport`] 抽象暴露给上层配对状态机；具体 TCP+mTLS
//! 实现同时通过 [`TcpTlsPairingBackend`] 接入可插拔的 [`PairingBackend`] 接缝。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kvm_event::DeviceId;
use kvm_proto::pairing::{PAIRING_HEADER_LEN, decode_header, decode_payload};
use kvm_proto::{ALPN_PAIRING, PairingFrame};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{ClientConfig, DigitallySignedStruct, DistinguishedName, ServerConfig, SignatureScheme};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, ToSocketAddrs};
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::pairing::{PAIRING_EXPORTER_LABEL, PairingCode, derive_code_raw, pairing_context};
use crate::tls::classify_handshake_error;
use crate::transport_trait::{
    BoxFuture, PairingBackend, PairingListener as PairingListenerTrait, PairingTransport, TransportContext,
};
use crate::{Fingerprint, Identity, TransportError};

/// 建立配对通道的 TLS 配置。
#[derive(Clone)]
pub struct PairingTlsSetup {
    pub(crate) server: Arc<ServerConfig>,
    pub(crate) client: Arc<ClientConfig>,
}

impl PairingTlsSetup {
    pub fn new(identity: &Identity) -> Result<Self, TransportError> {
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let verifier = Arc::new(PairingVerifier { algs: provider.signature_verification_algorithms });

        let mut server = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(verifier.clone())
            .with_single_cert(vec![identity.cert.clone()], identity.key())?;
        server.alpn_protocols = vec![ALPN_PAIRING.to_vec()];

        let mut client = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_auth_cert(vec![identity.cert.clone()], identity.key())?;
        client.alpn_protocols = vec![ALPN_PAIRING.to_vec()];

        Ok(Self { server: Arc::new(server), client: Arc::new(client) })
    }
}

/// 只接受 TLS 1.3 私钥签名证明，不拒绝未知自签名证书（配对通道专用）。
#[derive(Debug)]
struct PairingVerifier {
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PairingVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

impl ClientCertVerifier for PairingVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// 已通过 `edgekvm-pair/1` ALPN 握手的配对连接。
pub enum PairingConnection {
    Server(tokio_rustls::server::TlsStream<TcpStream>),
    Client(tokio_rustls::client::TlsStream<TcpStream>),
}

impl PairingConnection {
    pub fn peer_addr(&self) -> Result<SocketAddr, TransportError> {
        match self {
            Self::Server(stream) => Ok(stream.get_ref().0.peer_addr()?),
            Self::Client(stream) => Ok(stream.get_ref().0.peer_addr()?),
        }
    }

    pub fn peer_fingerprint(&self) -> Option<Fingerprint> {
        let certs = match self {
            Self::Server(stream) => stream.get_ref().1.peer_certificates(),
            Self::Client(stream) => stream.get_ref().1.peer_certificates(),
        };
        certs.and_then(|chain| chain.first()).map(Fingerprint::of)
    }

    pub fn peer_device_id(&self) -> Result<DeviceId, TransportError> {
        self.peer_fingerprint()
            .map(Fingerprint::device_id)
            .ok_or_else(|| TransportError::Protocol("pairing peer presented no certificate".to_string()))
    }

    /// 从本次 TLS 1.3 握手导出材料动态派生 6 位配对码。
    pub fn derive_pairing_code(&self, local: DeviceId, peer: DeviceId) -> Result<PairingCode, TransportError> {
        let context = pairing_context(local, peer);
        let raw_bytes = match self {
            Self::Server(stream) => stream
                .get_ref()
                .1
                .export_keying_material([0u8; 8], PAIRING_EXPORTER_LABEL, Some(&context))
                .map_err(TransportError::Tls)?,
            Self::Client(stream) => stream
                .get_ref()
                .1
                .export_keying_material([0u8; 8], PAIRING_EXPORTER_LABEL, Some(&context))
                .map_err(TransportError::Tls)?,
        };
        Ok(PairingCode::from_raw(derive_code_raw(raw_bytes)))
    }

    pub(crate) async fn send_frame(&mut self, frame: &PairingFrame) -> Result<(), TransportError> {
        let mut buf = Vec::with_capacity(PAIRING_HEADER_LEN + 64);
        frame.try_encode(&mut buf).map_err(|e| TransportError::Protocol(format!("encode pairing frame: {e}")))?;
        self.write_all(&buf).await?;
        self.flush().await?;
        Ok(())
    }

    pub(crate) async fn recv_frame(&mut self) -> Result<PairingFrame, TransportError> {
        let mut header = [0u8; PAIRING_HEADER_LEN];
        self.read_exact(&mut header).await?;
        let (ty, len) =
            decode_header(header).map_err(|e| TransportError::Protocol(format!("decode pairing header: {e}")))?;
        let mut payload = vec![0u8; len];
        if len > 0 {
            self.read_exact(&mut payload).await?;
        }
        decode_payload(ty, &payload).map_err(|e| TransportError::Protocol(format!("decode pairing frame: {e}")))
    }

    async fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
        match self {
            Self::Server(stream) => stream.write_all(data).await,
            Self::Client(stream) => stream.write_all(data).await,
        }
    }

    async fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Server(stream) => stream.flush().await,
            Self::Client(stream) => stream.flush().await,
        }
    }

    async fn read_exact(&mut self, buf: &mut [u8]) -> std::io::Result<()> {
        match self {
            Self::Server(stream) => stream.read_exact(buf).await.map(|_| ()),
            Self::Client(stream) => stream.read_exact(buf).await.map(|_| ()),
        }
    }
}

impl PairingTransport for PairingConnection {
    fn peer_addr(&self) -> Result<SocketAddr, TransportError> {
        PairingConnection::peer_addr(self)
    }

    fn peer_fingerprint(&self) -> Option<Fingerprint> {
        PairingConnection::peer_fingerprint(self)
    }

    fn derive_pairing_code(&self, local: DeviceId, peer: DeviceId) -> Result<PairingCode, TransportError> {
        PairingConnection::derive_pairing_code(self, local, peer)
    }

    fn send_frame<'a>(&'a mut self, frame: &'a PairingFrame) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(PairingConnection::send_frame(self, frame))
    }

    fn recv_frame(&mut self) -> BoxFuture<'_, Result<PairingFrame, TransportError>> {
        Box::pin(PairingConnection::recv_frame(self))
    }
}

/// 监听配对通道的 TCP 监听器；业务通道监听器使用独立的严格 `PinnedVerifier`。
pub struct PairingListener {
    inner: tokio::net::TcpListener,
    acceptor: TlsAcceptor,
    handshake_timeout: Duration,
}

impl PairingListener {
    pub async fn bind(
        addr: impl ToSocketAddrs,
        setup: &PairingTlsSetup,
        handshake_timeout: Duration,
    ) -> Result<Self, TransportError> {
        let inner = tokio::net::TcpListener::bind(addr).await?;
        Ok(Self { inner, acceptor: TlsAcceptor::from(setup.server.clone()), handshake_timeout })
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    pub async fn accept_tcp(&self) -> Result<(TcpStream, SocketAddr), TransportError> {
        let (tcp, peer_addr) = self.inner.accept().await?;
        tcp.set_nodelay(true)?;
        Ok((tcp, peer_addr))
    }

    pub async fn handshake(&self, tcp: TcpStream) -> Result<PairingConnection, TransportError> {
        let stream = timeout(self.handshake_timeout, self.acceptor.accept(tcp))
            .await
            .map_err(|_| TransportError::Timeout)?
            .map_err(classify_handshake_error)?;
        if stream.get_ref().1.alpn_protocol() != Some(ALPN_PAIRING) {
            return Err(TransportError::Handshake("pairing connection ALPN mismatch".to_string()));
        }
        Ok(PairingConnection::Server(stream))
    }

    pub async fn accept(&self) -> Result<PairingConnection, TransportError> {
        let (tcp, _) = self.accept_tcp().await?;
        self.handshake(tcp).await
    }
}

impl PairingListenerTrait for PairingListener {
    fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        PairingListener::local_addr(self).map_err(TransportError::Io)
    }

    fn accept_pairing(&self) -> BoxFuture<'_, Result<Box<dyn PairingTransport>, TransportError>> {
        Box::pin(async move {
            let conn = PairingListener::accept(self).await?;
            Ok(Box::new(conn) as Box<dyn PairingTransport>)
        })
    }
}

pub async fn connect_pairing(
    addr: impl ToSocketAddrs,
    setup: &PairingTlsSetup,
    handshake_timeout: Duration,
) -> Result<PairingConnection, TransportError> {
    let tcp = timeout(handshake_timeout, TcpStream::connect(addr)).await.map_err(|_| TransportError::Timeout)??;
    tcp.set_nodelay(true)?;
    let connector = TlsConnector::from(setup.client.clone());
    let name = crate::tls::placeholder_server_name()?;
    let stream = timeout(handshake_timeout, connector.connect(name, tcp))
        .await
        .map_err(|_| TransportError::Timeout)?
        .map_err(classify_handshake_error)?;
    if stream.get_ref().1.alpn_protocol() != Some(ALPN_PAIRING) {
        return Err(TransportError::Handshake("pairing connection ALPN mismatch".to_string()));
    }
    Ok(PairingConnection::Client(stream))
}

/// Default concrete pairing backend: TCP + TLS 1.3 (`edgekvm-pair/1`).
#[derive(Debug, Default, Clone, Copy)]
pub struct TcpTlsPairingBackend;

impl TcpTlsPairingBackend {
    pub fn new() -> Self {
        Self
    }
}

impl PairingBackend for TcpTlsPairingBackend {
    fn dial_pairing(
        &self,
        addr: SocketAddr,
        context: TransportContext,
    ) -> BoxFuture<'_, Result<Box<dyn PairingTransport>, TransportError>> {
        Box::pin(async move {
            let setup = PairingTlsSetup::new(&context.identity)?;
            let conn = connect_pairing(addr, &setup, context.handshake_timeout).await?;
            Ok(Box::new(conn) as Box<dyn PairingTransport>)
        })
    }

    fn bind_pairing(
        &self,
        addr: SocketAddr,
        context: TransportContext,
    ) -> BoxFuture<'_, Result<Box<dyn PairingListenerTrait>, TransportError>> {
        Box::pin(async move {
            let setup = PairingTlsSetup::new(&context.identity)?;
            let listener = PairingListener::bind(addr, &setup, context.handshake_timeout).await?;
            Ok(Box::new(listener) as Box<dyn PairingListenerTrait>)
        })
    }
}
