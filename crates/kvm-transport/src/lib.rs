//! 网络传输层：自签名证书 + SHA-256 指纹白名单的双向 TLS（mTLS），以及 TCP 实现。
//!
//! 上层只看到 [`Connection`]：一个发帧通道 + 一个收帧通道。具体走 TCP 还是（将来的）QUIC，
//! 状态机不关心。

mod connection;
mod identity;
mod tcp;
mod tls;

pub use connection::{Connection, SendError};
pub use identity::{Fingerprint, Identity};
pub use tcp::{TcpListener, connect};
pub use tls::TlsSetup;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("TLS configuration error: {0}")]
    Tls(#[from] rustls::Error),
    #[error("certificate generation failed: {0}")]
    CertGen(#[from] rcgen::Error),
    #[error("invalid PEM file {path}: {reason}")]
    Pem { path: String, reason: String },
    #[error("invalid fingerprint {0:?} (expect 64 hex digits, colons optional)")]
    BadFingerprint(String),
    /// 对端证书不在本地白名单里（具体指纹已在日志中打印）。
    #[error("peer certificate is not in the trusted list (its fingerprint is logged above)")]
    Untrusted,
    /// 本机证书被对端拒绝（对端白名单里没有我们）。
    #[error("peer rejected our certificate: {0}")]
    RejectedByPeer(String),
    #[error("TLS handshake failed: {0}")]
    Handshake(String),
    #[error("timed out")]
    Timeout,
}
