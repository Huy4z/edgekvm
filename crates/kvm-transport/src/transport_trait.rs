//! Pluggable transport abstraction.
//!
//! Upper layers (and [`PeerPool`](crate::PeerPool)) only depend on the traits here:
//! a [`TransportBackend`] binds one listening endpoint and dials role-isolated peer
//! channels, returning authenticated encrypted byte streams ([`PeerTransport`]).
//! The primary implementation is TCP + TLS 1.3 mTLS (`edgekvm/1`), while QUIC or
//! in-memory test transports can implement the same boundary later.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use kvm_proto::DeviceId;
use tokio::io::{AsyncRead, AsyncWrite};

pub use crate::discovery::BoxFuture;
use crate::pairing_tls::PairingConnection;
use crate::{Fingerprint, Identity, TransportError};

/// Authenticated, encrypted bidirectional byte stream for one logical channel.
pub trait PeerTransport: AsyncRead + AsyncWrite + Send + Unpin + 'static {}

impl<T> PeerTransport for T where T: AsyncRead + AsyncWrite + Send + Unpin + 'static {}

/// Shared, live-updatable set of trusted device fingerprints.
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
        self.inner.write().unwrap_or_else(|e| e.into_inner()).insert(fingerprint);
    }

    pub fn trust_device(&self, device_id: DeviceId) {
        self.trust(Fingerprint::from_device_id(device_id));
    }

    pub fn revoke(&self, fingerprint: Fingerprint) {
        self.inner.write().unwrap_or_else(|e| e.into_inner()).remove(&fingerprint);
    }

    pub fn revoke_device(&self, device_id: DeviceId) {
        self.revoke(Fingerprint::from_device_id(device_id));
    }

    pub fn is_trusted(&self, fingerprint: Fingerprint) -> bool {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).contains(&fingerprint)
    }

    pub fn is_device_trusted(&self, device_id: DeviceId) -> bool {
        self.is_trusted(Fingerprint::from_device_id(device_id))
    }

    pub fn fingerprints(&self) -> Vec<Fingerprint> {
        let set = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<Fingerprint> = set.iter().copied().collect();
        out.sort_by_key(|fp| fp.0);
        out
    }

    pub fn device_ids(&self) -> Vec<DeviceId> {
        self.fingerprints().into_iter().map(Fingerprint::device_id).collect()
    }

    pub fn clear(&self) {
        self.inner.write().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// Result of accepting one incoming connection on a single listening endpoint.
pub enum AcceptedTransport {
    Pairing { peer_addr: SocketAddr, connection: Box<PairingConnection> },
    Fast { peer_id: DeviceId, peer_addr: SocketAddr, stream: Box<dyn PeerTransport> },
    Slow { peer_id: DeviceId, peer_addr: SocketAddr, stream: Box<dyn PeerTransport> },
}

/// A bound listening endpoint for one transport implementation.
pub trait TransportListener: Send + Sync + 'static {
    fn local_addr(&self) -> Result<SocketAddr, TransportError>;
    fn accept(&self) -> BoxFuture<'_, Result<AcceptedTransport, TransportError>>;
}

/// Everything a transport backend needs to authenticate and dial a peer.
#[derive(Clone)]
pub struct TransportContext {
    pub identity: Arc<Identity>,
    pub trusted: TrustedSet,
    pub handshake_timeout: Duration,
}

/// Factory for single-port listeners and role-isolated outbound streams.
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
