//! 网络传输层：自签名证书 + SHA-256 指纹白名单的双向 TLS（mTLS）、单端口 TCP 实现，
//! 以及局域网发现、6 位配对码通道与持久化信任名单。
//!
//! 多设备对称直连由 [`PeerPool`] 承载：每台 **设备** 监听一个端口，按 ALPN 隔离配对通道
//! 与业务通道，业务连接再按首字节 [`ChannelRole`] 隔离实时快控制流与文本剪贴板慢数据流。
//! 对等连接管理只依赖 [`TransportBackend`] / [`PeerTransport`] / [`TransportListener`] 抽象接缝
//! （默认实现 [`TcpTlsBackend`] 为 TCP + TLS 1.3 mTLS），后续可接入 QUIC 实测对比而无需重写
//! `PeerPool`；旧的 1:1 `Connection` 帧泵已退役。
//!
//! 内部聚合通道（事件、收帧、慢通道、配对握手与并发握手结果）全部有界并采用确定性背压策略，
//! 禁止无限排队导致内存膨胀或键鼠锁死（ADR-0003）。

#![forbid(unsafe_code)]

mod channel;
mod connection;
mod discovery;
#[cfg(any(test, feature = "test-utils"))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod discovery_mock;
mod discovery_packet;
mod discovery_udp;
mod identity;
mod pairing;
mod pairing_guard;
mod pairing_tls;
mod peer_driver;
mod peer_listener;
mod peer_pool;
#[cfg(any(test, feature = "test-utils"))]
mod reconnect;
mod slow_channel;
mod tls;
mod transport_trait;
mod trust;
mod trust_writer;

pub use channel::{
    DEFAULT_RECV_QUEUE, DEFAULT_SEND_QUEUE, DEFAULT_WRITE_BATCH_BYTES, PeerLink, PeerLinkConfig, PeerLinkReceiver,
    PeerLinkSender,
};
pub use connection::SendError;
pub use discovery::{
    BoxFuture, DEFAULT_DISCOVERY_PORT, DISCOVERY_MAGIC, DISCOVERY_PROTOCOL_VERSION, DiscoveredPeer, DiscoveryConfig,
    DiscoveryInterface, DiscoveryPacket, DiscoveryPacketKind, DiscoveryReport, LanDiscovery, MAX_DISCOVERY_PACKET_LEN,
    MAX_HOSTNAME_LEN, MAX_PEERS, MAX_PER_SOURCE, broadcast_for, is_valid_lan_source, is_virtual_nic_name,
    resolve_manual_addresses, select_physical_interfaces,
};
#[cfg(any(test, feature = "test-utils"))]
pub use discovery_mock::{InMemoryDiscoveryHub, MockDiscovery};
pub use discovery_udp::{
    UdpDiscovery, compute_firewall_warning, counts_as_lan_firewall_feedback, discover_local_interfaces,
};
pub use identity::{Fingerprint, Identity};
pub use kvm_proto::{ChannelRole, DEFAULT_CLIPBOARD_MAX_BYTES};
/// 独立配对监听器与发现寻回单连接入口仅面向测试/诊断，生产对等流量走 [`PeerPool`] 单端口路径。
#[cfg(any(test, feature = "test-utils"))]
pub use pairing::PairingServer;
pub use pairing::{
    DEFAULT_MAX_FAILURES, DEFAULT_MAX_PENDING_PER_IP, DEFAULT_MAX_PENDING_SESSIONS, DEFAULT_PAIRING_COOLDOWN,
    DEFAULT_PAIRING_SESSION_TTL, LocalPairingInfo, PAIRING_EXPORTER_LABEL, PAIRING_HANDSHAKE_TIMEOUT, PairingCode,
    PairingConfig, PairingGuard, PairingOutcome, PairingPrompt, PairingRole, PendingPairing, derive_code_raw,
    pair_as_responder, pair_with_backend, pair_with_peer, pairing_context,
};
pub use pairing_tls::{PairingConnection, PairingListener, PairingTlsSetup, TcpTlsPairingBackend, connect_pairing};
pub use peer_listener::{PeerListener, TcpTlsBackend};
pub use peer_pool::{
    DEFAULT_CHANNEL_SEND_QUEUE, DEFAULT_HANDSHAKE_TIMEOUT, DEFAULT_INBOX_PER_PEER_QUEUE, DEFAULT_INBOX_QUEUE,
    DEFAULT_PAIRING_QUEUE, DEFAULT_RECONNECT_INTERVAL, DEFAULT_SLOW_LINK_QUEUE, DisconnectReason, HEARTBEAT_TIMEOUT,
    MAX_PENDING_EVENTS_PER_DEVICE, MAX_QUEUE_CAPACITY, PING_INTERVAL, PeerEvent, PeerInfo, PeerPool, PeerPoolConfig,
};
#[cfg(any(test, feature = "test-utils"))]
pub use reconnect::{ReconnectOutcome, reconnect_with_discovery};
pub use slow_channel::{
    DEFAULT_CLIPBOARD_CHUNK_BYTES, DEFAULT_SLOW_EVENTS_QUEUE, DEFAULT_SLOW_SEND_QUEUE, SlowEvent, SlowLink,
    SlowLinkConfig,
};
pub use transport_trait::{
    AcceptedPairing, AcceptedTransport, PairingBackend, PairingListener as PairingListenerTrait, PairingTransport,
    PeerTransport, TransportBackend, TransportContext, TransportListener, TrustedSet,
};
#[cfg(any(test, feature = "test-utils"))]
pub use trust::atomic_write_with_replace;
pub use trust::{
    SharedTrustStore, TrustStore, TrustedPeer, atomic_write, read_trust_store, unix_now_secs, write_trust_store,
};
pub use trust_writer::{AsyncTrustWriter, PendingTrustWrite, SyncTrustWriter, TrustCommit, TrustWriter};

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
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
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
