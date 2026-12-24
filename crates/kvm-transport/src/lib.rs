//! 网络传输层：自签名证书 + SHA-256 指纹白名单的双向 TLS（mTLS）、TCP 实现，
//! 以及局域网发现、6 位配对码通道与持久化信任名单。
//!
//! 上层业务只看到 [`Connection`]：一个发帧通道 + 一个收帧通道。配对通道走独立的
//! TLS 1.3 ALPN 与独立的 [`PairingFrame`](kvm_proto::PairingFrame) 编解码，绝不进入键鼠注入路径。

mod connection;
mod discovery;
mod discovery_mock;
mod discovery_packet;
mod discovery_udp;
mod identity;
mod pairing;
mod pairing_guard;
mod pairing_tls;
mod reconnect;
mod tcp;
mod tls;
mod trust;

pub use connection::{Connection, SendError};
pub use discovery::{
    BoxFuture, DEFAULT_DISCOVERY_PORT, DISCOVERY_MAGIC, DISCOVERY_PROTOCOL_VERSION, DiscoveredPeer, DiscoveryConfig,
    DiscoveryInterface, DiscoveryPacket, DiscoveryPacketKind, DiscoveryReport, LanDiscovery, MAX_DISCOVERY_PACKET_LEN,
    MAX_HOSTNAME_LEN, MAX_PEERS, MAX_PER_SOURCE, broadcast_for, is_valid_lan_source, is_virtual_nic_name,
    resolve_manual_addresses, select_physical_interfaces,
};
pub use discovery_mock::{InMemoryDiscoveryHub, MockDiscovery};
pub use discovery_udp::{UdpDiscovery, discover_local_interfaces};
pub use identity::{Fingerprint, Identity};
pub use pairing::{
    DEFAULT_MAX_FAILURES, DEFAULT_MAX_PENDING_PER_IP, DEFAULT_MAX_PENDING_SESSIONS, DEFAULT_PAIRING_COOLDOWN,
    DEFAULT_PAIRING_SESSION_TTL, LocalPairingInfo, PAIRING_EXPORTER_LABEL, PAIRING_HANDSHAKE_TIMEOUT, PairingCode,
    PairingConfig, PairingGuard, PairingOutcome, PairingPrompt, PairingRole, PairingServer, PendingPairing,
    derive_code_raw, pair_with_peer, pairing_context,
};
pub use pairing_tls::{PairingConnection, PairingListener, PairingTlsSetup, connect_pairing};
pub use reconnect::{ReconnectOutcome, reconnect_with_discovery};
pub use tcp::{TcpListener, connect};
pub use tls::TlsSetup;
pub use trust::{SharedTrustStore, TrustStore, TrustedPeer, unix_now_secs};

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
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("invalid address or host: {0}")]
    InvalidAddress(String),
    #[error("trust store error: {0}")]
    TrustStore(String),
    #[error("pairing disabled by local switch")]
    PairingDisabled,
    #[error("pairing rejected")]
    PairingRejected,
    #[error("pairing cooldown active for source address")]
    PairingCooldown,
    #[error("too many pending pairing sessions")]
    TooManyPendingPairings,
}
