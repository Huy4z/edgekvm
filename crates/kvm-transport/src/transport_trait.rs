//! Pluggable transport abstraction seam.
//!
//! Upper layers (`PeerPool` and its per-peer drivers) depend only on the traits here:
//! - [`TransportBackend`] binds one listening endpoint and dials role-isolated **business**
//!   peer channels (`dial_fast`/`dial_slow`), returning authenticated encrypted byte streams
//!   ([`PeerTransport`]);
//! - [`TransportListener`] accepts incoming business connections and dispatches them into
//!   fast-control or slow-data channels via [`AcceptedTransport`];
//! - [`PairingBackend`] is the separate, pluggable **pairing** seam: it dials and accepts
//!   pairing connections ([`PairingTransport`]). The default implementation is TCP + TLS 1.3
//!   (`edgekvm-pair/1`); a QUIC backend can implement both seams without touching `PeerPool`.
//! - [`PeerTransport`] is a plain authenticated byte-stream duplex, so a candidate QUIC
//!   transport can implement the exact same boundary (e.g. one bidirectional QUIC stream
//!   per role) without rewriting [`PeerPool`](crate::PeerPool) connection management.
//!
//! Pairing and business channels are isolated by trait and by wire-level ALPN; a pairing
//! connection is never accepted as a business stream and vice versa.
//!
//! This module intentionally introduces no third-party QUIC dependency; the seam exists so
//! TCP+mTLS and a later QUIC backend can be benchmarked side by side behind the same
//! [`PeerPool::bind_with_backend`](crate::PeerPool::bind_with_backend).

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use kvm_event::DeviceId;
use kvm_proto::PairingFrame;
use tokio::io::{AsyncRead, AsyncWrite};
use tracing::warn;

pub use crate::discovery::BoxFuture;
use crate::pairing::PairingCode;
use crate::{Fingerprint, Identity, TransportError};

/// Authenticated, encrypted bidirectional byte stream for one logical business channel.
///
/// A candidate QUIC backend can wrap a single bidirectional QUIC stream (one stream per
/// [`ChannelRole`](kvm_proto::ChannelRole), or a single multiplexed stream) behind this
/// trait; `PeerPool` never inspects the concrete transport type.
pub trait PeerTransport: AsyncRead + AsyncWrite + Send + Unpin + 'static {}

impl<T> PeerTransport for T where T: AsyncRead + AsyncWrite + Send + Unpin + 'static {}

/// One authenticated **pairing** channel (ALPN `edgekvm-pair/1`).
///
/// Pairing uses its own transport seam rather than reusing [`PeerTransport`] because it
/// exposes pairing-specific capabilities: peer identity, TLS exporter-derived 6-digit
/// **pairing code**, and typed [`PairingFrame`] exchange. Implementations can be TCP+mTLS
/// (the default) or any other authenticated channel that binds both identities together.
pub trait PairingTransport: Send + Unpin + 'static {
    fn peer_addr(&self) -> Result<SocketAddr, TransportError>;
    fn peer_fingerprint(&self) -> Option<Fingerprint>;
    fn peer_device_id(&self) -> Result<DeviceId, TransportError> {
        self.peer_fingerprint()
            .map(Fingerprint::device_id)
            .ok_or_else(|| TransportError::Protocol("pairing peer presented no certificate".to_string()))
    }
    /// Derive the 6-digit **pairing code** from this handshake's exported keying material.
    fn derive_pairing_code(&self, local: DeviceId, peer: DeviceId) -> Result<PairingCode, TransportError>;
    fn send_frame<'a>(&'a mut self, frame: &'a PairingFrame) -> BoxFuture<'a, Result<(), TransportError>>;
    fn recv_frame(&mut self) -> BoxFuture<'_, Result<PairingFrame, TransportError>>;
}

/// Pluggable pairing transport: dials and accepts pairing channels.
///
/// Default implementation: [`TcpTlsPairingBackend`](crate::TcpTlsPairingBackend).
pub trait PairingBackend: Send + Sync + 'static {
    /// Dial a pairing connection to `addr` and complete the pairing handshake.
    fn dial_pairing(
        &self,
        addr: SocketAddr,
        context: TransportContext,
    ) -> BoxFuture<'_, Result<Box<dyn PairingTransport>, TransportError>>;

    /// Bind a pairing listener on `addr` (used by the standalone pairing server).
    fn bind_pairing(
        &self,
        addr: SocketAddr,
        context: TransportContext,
    ) -> BoxFuture<'_, Result<Box<dyn PairingListener>, TransportError>>;
}

/// A bound pairing listener (standalone pairing server path).
pub trait PairingListener: Send + Sync + 'static {
    fn local_addr(&self) -> Result<SocketAddr, TransportError>;
    fn accept_pairing(&self) -> BoxFuture<'_, Result<Box<dyn PairingTransport>, TransportError>>;
}

/// Shared, live-updatable set of trusted device fingerprints (the 32-byte SHA-256 of
/// each **device**'s certificate, i.e. its `DeviceId`).
#[derive(Clone, Debug, Default)]
pub struct TrustedSet {
    inner: Arc<RwLock<HashSet<Fingerprint>>>,
}

impl TrustedSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_fingerprints(fingerprints: impl IntoIterator<Item = Fingerprint>) -> Self {
        let set = Self::new();
        for fingerprint in fingerprints {
            set.trust(fingerprint);
        }
        set
    }

    pub fn from_device_ids(device_ids: impl IntoIterator<Item = DeviceId>) -> Self {
        let set = Self::new();
        for device_id in device_ids {
            set.trust_device(device_id);
        }
        set
    }

    pub fn trust(&self, fingerprint: Fingerprint) {
        let mut set = self.write_set("trust");
        set.insert(fingerprint);
    }

    pub fn trust_device(&self, device_id: DeviceId) {
        self.trust(Fingerprint::from_device_id(device_id));
    }

    pub fn revoke(&self, fingerprint: Fingerprint) {
        let mut set = self.write_set("revoke");
        set.remove(&fingerprint);
    }

    pub fn revoke_device(&self, device_id: DeviceId) {
        self.revoke(Fingerprint::from_device_id(device_id));
    }

    pub fn is_trusted(&self, fingerprint: Fingerprint) -> bool {
        self.read_set("trust check").contains(&fingerprint)
    }

    pub fn is_device_trusted(&self, device_id: DeviceId) -> bool {
        self.is_trusted(Fingerprint::from_device_id(device_id))
    }

    pub fn fingerprints(&self) -> Vec<Fingerprint> {
        let set = self.read_set("fingerprint listing");
        let mut out: Vec<Fingerprint> = set.iter().copied().collect();
        out.sort_by_key(|fp| fp.0);
        out
    }

    pub fn device_ids(&self) -> Vec<DeviceId> {
        self.fingerprints().into_iter().map(Fingerprint::device_id).collect()
    }

    pub fn clear(&self) {
        self.write_set("clear").clear();
    }

    fn read_set(&self, op: &str) -> std::sync::RwLockReadGuard<'_, HashSet<Fingerprint>> {
        match self.inner.read() {
            Ok(guard) => guard,
            Err(poisoned) => {
                warn!(op, "transport trusted set lock poisoned; recovering inner state");
                poisoned.into_inner()
            }
        }
    }

    fn write_set(&self, op: &str) -> std::sync::RwLockWriteGuard<'_, HashSet<Fingerprint>> {
        match self.inner.write() {
            Ok(guard) => guard,
            Err(poisoned) => {
                warn!(op, "transport trusted set lock poisoned; recovering inner state");
                poisoned.into_inner()
            }
        }
    }
}

/// Result of accepting one incoming **business** connection on a single listening endpoint.
///
/// Pairing connections never appear here: they are delivered through
/// [`TransportListener::accept_pairing`] as an abstract [`PairingTransport`].
pub enum AcceptedTransport {
    Fast { peer_id: DeviceId, peer_addr: SocketAddr, stream: Box<dyn PeerTransport> },
    Slow { peer_id: DeviceId, peer_addr: SocketAddr, stream: Box<dyn PeerTransport> },
}

/// Result of accepting one incoming **pairing** connection on a single listening endpoint.
pub struct AcceptedPairing {
    pub peer_addr: SocketAddr,
    pub connection: Box<dyn PairingTransport>,
}

/// A bound listening endpoint for one transport implementation.
///
/// A single-port implementation (the default [`TcpTlsBackend`](crate::TcpTlsBackend)) may
/// accept both business and pairing connections on the same socket; the two are strictly
/// separated by ALPN and by type ([`PeerTransport`] vs [`PairingTransport`]).
pub trait TransportListener: Send + Sync + 'static {
    fn local_addr(&self) -> Result<SocketAddr, TransportError>;
    /// Accept one incoming **business** connection (fast or slow role).
    fn accept(&self) -> BoxFuture<'_, Result<AcceptedTransport, TransportError>>;
    /// Accept one incoming **pairing** connection (ALPN `edgekvm-pair/1`).
    fn accept_pairing(&self) -> BoxFuture<'_, Result<AcceptedPairing, TransportError>>;
}

/// Everything a transport backend needs to authenticate and dial a **device**.
#[derive(Clone)]
pub struct TransportContext {
    pub identity: Arc<Identity>,
    pub trusted: TrustedSet,
    pub handshake_timeout: Duration,
}

/// Factory for single-port business listeners and role-isolated outbound streams.
///
/// Implementations must:
/// - authenticate the remote **device** and reject untrusted certificates before
///   returning any stream;
/// - verify that an outbound stream's presented identity matches `expected_peer_id`
///   (preventing DHCP address reuse from mislabelling one trusted **device** as another);
/// - bound the handshake by `context.handshake_timeout`;
/// - enforce the same concurrent-handshake cap on both accepted and dialed connections
///   (a slow peer must not be able to starve legitimate handshakes on either direction).
pub trait TransportBackend: Send + Sync + 'static {
    fn bind(
        &self,
        addr: SocketAddr,
        context: TransportContext,
    ) -> BoxFuture<'_, Result<Box<dyn TransportListener>, TransportError>>;

    fn dial_fast(
        &self,
        addr: SocketAddr,
        expected_peer_id: DeviceId,
        context: TransportContext,
    ) -> BoxFuture<'_, Result<Box<dyn PeerTransport>, TransportError>>;

    fn dial_slow(
        &self,
        addr: SocketAddr,
        expected_peer_id: DeviceId,
        context: TransportContext,
    ) -> BoxFuture<'_, Result<Box<dyn PeerTransport>, TransportError>>;
}
