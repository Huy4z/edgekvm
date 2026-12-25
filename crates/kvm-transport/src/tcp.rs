//! TCP + TLS 1.3 传输。建连后立即关闭 Nagle（TCP_NODELAY），避免小包被攒着等 ACK。

use std::time::Duration;

use kvm_proto::ALPN_BUSINESS;
use rustls::pki_types::ServerName;
use tokio::net::{TcpStream, ToSocketAddrs};
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tracing::info;

use crate::tls::classify_handshake_error;
use crate::{Connection, Fingerprint, TlsSetup, TransportError};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

pub struct TcpListener {
    inner: tokio::net::TcpListener,
    acceptor: TlsAcceptor,
}

impl TcpListener {
    pub async fn bind(addr: impl ToSocketAddrs, tls: &TlsSetup) -> Result<Self, TransportError> {
        let inner = tokio::net::TcpListener::bind(addr).await?;
        Ok(Self { inner, acceptor: TlsAcceptor::from(tls.server.clone()) })
    }

    pub fn local_addr(&self) -> std::io::Result<std::net::SocketAddr> {
        self.inner.local_addr()
    }

    /// 接受一个连接并完成双向认证握手。握手失败返回 `Err`，调用方记日志后继续 accept 即可。
    pub async fn accept(&self) -> Result<Connection, TransportError> {
        let (tcp, peer_addr) = self.inner.accept().await?;
        tcp.set_nodelay(true)?;
        info!(%peer_addr, "incoming TCP connection");
        let tls = timeout(HANDSHAKE_TIMEOUT, self.acceptor.accept(tcp))
            .await
            .map_err(|_| TransportError::Timeout)?
            .map_err(classify_handshake_error)?;
        if tls.get_ref().1.alpn_protocol() != Some(ALPN_BUSINESS) {
            return Err(TransportError::Handshake("business connection ALPN mismatch".to_string()));
        }
        let fp = tls.get_ref().1.peer_certificates().and_then(|c| c.first()).map(Fingerprint::of);
        Ok(Connection::spawn(tls, peer_addr, fp))
    }
}

pub async fn connect(addr: impl ToSocketAddrs, tls: &TlsSetup) -> Result<Connection, TransportError> {
    let tcp = timeout(HANDSHAKE_TIMEOUT, TcpStream::connect(addr)).await.map_err(|_| TransportError::Timeout)??;
    tcp.set_nodelay(true)?;
    let peer_addr = tcp.peer_addr()?;
    let connector = TlsConnector::from(tls.client.clone());
    // 指纹校验不看主机名，这里只是满足 API 需要的占位名。
    let name = ServerName::try_from("edgekvm").expect("static name");
    let stream = timeout(HANDSHAKE_TIMEOUT, connector.connect(name, tcp))
        .await
        .map_err(|_| TransportError::Timeout)?
        .map_err(classify_handshake_error)?;
    if stream.get_ref().1.alpn_protocol() != Some(ALPN_BUSINESS) {
        return Err(TransportError::Handshake("business connection ALPN mismatch".to_string()));
    }
    let fp = stream.get_ref().1.peer_certificates().and_then(|c| c.first()).map(Fingerprint::of);
    // TLS 1.3 中服务端对客户端证书的拒绝可能在握手“完成”后才到达，
    // 表现为第一次读取时收到告警。上层会把它当作普通断线处理。
    Ok(Connection::spawn(stream, peer_addr, fp))
}
