//! Symmetric multi-device peer pool: one listener port per device, deterministic
//! initiator selection, per-peer heartbeats, and isolated backpressure handling.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvm_event::DeviceId;
use kvm_proto::{DEFAULT_CLIPBOARD_MAX_BYTES, Frame};
use tokio::net::ToSocketAddrs;
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio::task::JoinHandle;
use tracing::warn;

use crate::channel::{PeerLinkConfig, PeerLinkSender};
use crate::pairing_tls::PairingConnection;
use crate::peer_listener::TcpTlsBackend;
use crate::slow_channel::{DEFAULT_CLIPBOARD_CHUNK_BYTES, DEFAULT_SLOW_SEND_QUEUE, SlowLink, SlowLinkConfig};
use crate::transport_trait::{TransportBackend, TransportContext, TrustedSet};
use crate::{Identity, SendError, SharedTrustStore, TransportError};

pub const PING_INTERVAL: Duration = Duration::from_secs(1);
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(3);
pub const DEFAULT_RECONNECT_INTERVAL: Duration = Duration::from_millis(500);
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_CHANNEL_SEND_QUEUE: usize = 4096;

#[derive(Debug, Clone)]
pub struct PeerPoolConfig {
    pub ping_interval: Duration,
    pub heartbeat_timeout: Duration,
    pub handshake_timeout: Duration,
    pub reconnect_interval: Duration,
    pub max_clipboard_bytes: usize,
    pub clipboard_chunk_bytes: usize,
    pub send_queue_capacity: usize,
    pub recv_queue_capacity: usize,
    pub write_batch_bytes: usize,
    pub slow_send_queue_capacity: usize,
}

impl Default for PeerPoolConfig {
    fn default() -> Self {
        Self {
            ping_interval: PING_INTERVAL,
            heartbeat_timeout: HEARTBEAT_TIMEOUT,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            reconnect_interval: DEFAULT_RECONNECT_INTERVAL,
            max_clipboard_bytes: DEFAULT_CLIPBOARD_MAX_BYTES,
            clipboard_chunk_bytes: DEFAULT_CLIPBOARD_CHUNK_BYTES,
            send_queue_capacity: DEFAULT_CHANNEL_SEND_QUEUE,
            recv_queue_capacity: DEFAULT_CHANNEL_SEND_QUEUE,
            write_batch_bytes: crate::channel::DEFAULT_WRITE_BATCH_BYTES,
            slow_send_queue_capacity: DEFAULT_SLOW_SEND_QUEUE,
        }
    }
}

/// Public snapshot of one active fast-control link (initiated by the smaller DeviceId to prevent duplicates).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerInfo {
    pub device_id: DeviceId,
    pub peer_addr: SocketAddr,
    pub initiated_by_local: bool,
}

/// Lifecycle events emitted by the pool for each peer link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerEvent {
    Connected { device_id: DeviceId, peer_addr: SocketAddr, initiated_by_local: bool },
    Disconnected { device_id: DeviceId, reason: DisconnectReason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectReason {
    PeerClosed,
    HeartbeatTimeout,
    Backpressure,
    Revoked,
}

pub(crate) struct ActiveLink {
    /// Monotonic generation ID distinguishing this link from older/newer reconnects.
    pub(crate) epoch: u64,
    pub(crate) sender: PeerLinkSender,
    pub(crate) peer_addr: SocketAddr,
    pub(crate) initiated_by_local: bool,
    pub(crate) driver: JoinHandle<()>,
}

#[derive(Default)]
pub(crate) struct PoolState {
    pub(crate) links: HashMap<DeviceId, ActiveLink>,
    pub(crate) dialing: HashSet<DeviceId>,
    pub(crate) peer_addrs: HashMap<DeviceId, Vec<SocketAddr>>,
    pub(crate) next_epoch: u64,
    pub(crate) shutdown: bool,
}

pub(crate) struct PeerPoolInner {
    pub(crate) local_id: DeviceId,
    pub(crate) config: PeerPoolConfig,
    pub(crate) max_clipboard_bytes: Arc<AtomicUsize>,
    pub(crate) identity: Arc<Identity>,
    pub(crate) backend: Arc<dyn TransportBackend>,
    pub(crate) trusted: TrustedSet,
    pub(crate) state: Mutex<PoolState>,
    pub(crate) events_tx: mpsc::UnboundedSender<PeerEvent>,
    pub(crate) events_rx: AsyncMutex<mpsc::UnboundedReceiver<PeerEvent>>,
    pub(crate) inbox_tx: mpsc::UnboundedSender<(DeviceId, Frame)>,
    pub(crate) inbox_rx: AsyncMutex<mpsc::UnboundedReceiver<(DeviceId, Frame)>>,
    pub(crate) slow_tx: mpsc::UnboundedSender<SlowLink>,
    pub(crate) slow_rx: AsyncMutex<mpsc::UnboundedReceiver<SlowLink>>,
    pub(crate) pairing_tx: mpsc::UnboundedSender<PairingConnection>,
    pub(crate) pairing_rx: AsyncMutex<mpsc::UnboundedReceiver<PairingConnection>>,
}

impl PeerPoolInner {
    pub(crate) fn link_config(&self) -> PeerLinkConfig {
        PeerLinkConfig {
            send_queue: self.config.send_queue_capacity.max(1),
            recv_queue: self.config.recv_queue_capacity.max(1),
            write_batch_bytes: self.config.write_batch_bytes.max(1),
        }
    }

    pub(crate) fn slow_config(&self) -> SlowLinkConfig {
        SlowLinkConfig {
            max_clipboard_bytes: self.max_clipboard_bytes.load(Ordering::Relaxed),
            send_queue: self.config.slow_send_queue_capacity.max(1),
            chunk_bytes: self.config.clipboard_chunk_bytes.max(1),
        }
    }

    pub(crate) fn transport_context(&self) -> TransportContext {
        TransportContext {
            identity: self.identity.clone(),
            trusted: self.trusted.clone(),
            handshake_timeout: self.config.handshake_timeout,
        }
    }
}

/// One device's symmetric peer-group transport endpoint.
pub struct PeerPool {
    inner: Arc<PeerPoolInner>,
    local_addr: SocketAddr,
    accept_task: JoinHandle<()>,
    maintenance_task: JoinHandle<()>,
}

impl PeerPool {
    pub async fn bind(
        identity: Identity,
        bind_addr: impl ToSocketAddrs,
        config: PeerPoolConfig,
    ) -> Result<Self, TransportError> {
        let backend: Arc<dyn TransportBackend> = Arc::new(TcpTlsBackend::new());
        Self::bind_with_backend(backend, identity, bind_addr, config).await
    }

    pub async fn bind_with_backend(
        backend: Arc<dyn TransportBackend>,
        identity: Identity,
        bind_addr: impl ToSocketAddrs,
        config: PeerPoolConfig,
    ) -> Result<Self, TransportError> {
        let addr = tokio::net::lookup_host(bind_addr)
            .await?
            .next()
            .ok_or_else(|| TransportError::InvalidAddress("bind address did not resolve".to_string()))?;
        let local_id = identity.fingerprint.device_id();
        let trusted = TrustedSet::new();
        let identity = Arc::new(identity);
        let context = TransportContext {
            identity: identity.clone(),
            trusted: trusted.clone(),
            handshake_timeout: config.handshake_timeout,
        };
        let listener = backend.bind(addr, context).await?;
        let local_addr = listener.local_addr()?;

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (inbox_tx, inbox_rx) = mpsc::unbounded_channel();
        let (slow_tx, slow_rx) = mpsc::unbounded_channel();
        let (pairing_tx, pairing_rx) = mpsc::unbounded_channel();
        let max_clipboard_bytes = Arc::new(AtomicUsize::new(config.max_clipboard_bytes));
        let inner = Arc::new(PeerPoolInner {
            local_id,
            config,
            max_clipboard_bytes,
            identity,
            backend,
            trusted,
            state: Mutex::new(PoolState::default()),
            events_tx,
            events_rx: AsyncMutex::new(events_rx),
            inbox_tx,
            inbox_rx: AsyncMutex::new(inbox_rx),
            slow_tx,
            slow_rx: AsyncMutex::new(slow_rx),
            pairing_tx,
            pairing_rx: AsyncMutex::new(pairing_rx),
        });
        let accept_task = tokio::spawn(crate::peer_driver::accept_loop(inner.clone(), listener));
        let maintenance_task = tokio::spawn(crate::peer_driver::maintenance_loop(inner.clone()));
        Ok(Self { inner, local_addr, accept_task, maintenance_task })
    }

    pub fn local_id(&self) -> DeviceId {
        self.inner.local_id
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn connected_peers(&self) -> Vec<PeerInfo> {
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut peers: Vec<PeerInfo> = state
            .links
            .iter()
            .map(|(device_id, link)| PeerInfo {
                device_id: *device_id,
                peer_addr: link.peer_addr,
                initiated_by_local: link.initiated_by_local,
            })
            .collect();
        peers.sort_by_key(|peer| peer.device_id.0);
        peers
    }

    pub fn is_connected(&self, device_id: DeviceId) -> bool {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner()).links.contains_key(&device_id)
    }

    pub fn is_trusted(&self, device_id: DeviceId) -> bool {
        self.inner.trusted.is_device_trusted(device_id)
    }

    /// Dynamically update the text clipboard size cap applied to subsequent slow channels.
    pub fn set_max_clipboard_bytes(&self, max_bytes: usize) {
        self.inner.max_clipboard_bytes.store(max_bytes, Ordering::Relaxed);
    }

    pub fn max_clipboard_bytes(&self) -> usize {
        self.inner.max_clipboard_bytes.load(Ordering::Relaxed)
    }

    /// Add or update a trusted peer device and its candidate listening addresses.
    pub fn upsert_trusted_peer(&self, device_id: DeviceId, addrs: impl IntoIterator<Item = SocketAddr>) {
        if device_id == self.inner.local_id {
            warn!("ignoring attempt to trust local device id");
            return;
        }
        let new_addrs: Vec<SocketAddr> = {
            let mut out = Vec::new();
            for addr in addrs {
                if !out.contains(&addr) {
                    out.push(addr);
                }
            }
            out.truncate(8);
            out
        };
        self.inner.trusted.trust_device(device_id);
        {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutdown {
                return;
            }
            if !new_addrs.is_empty() {
                state.peer_addrs.insert(device_id, new_addrs);
            } else {
                state.peer_addrs.entry(device_id).or_default();
            }
        }
        if self.inner.local_id.0 < device_id.0 {
            crate::peer_driver::start_dial(&self.inner, device_id, false);
        }
    }

    /// Drop only the active fast-control link for a transient fault (keeping trust & cached addresses for reconnect).
    pub fn disconnect_peer(&self, device_id: DeviceId, reason: DisconnectReason) {
        let removed = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.links.remove(&device_id)
        };
        if let Some(link) = removed {
            link.driver.abort();
            drop(link.sender);
            let _ = self.inner.events_tx.send(PeerEvent::Disconnected { device_id, reason });
        }
    }

    /// Revoke trust and immediately drop any active link to that device.
    pub fn revoke_peer(&self, device_id: DeviceId) {
        self.inner.trusted.revoke_device(device_id);
        let removed = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.peer_addrs.remove(&device_id);
            state.dialing.remove(&device_id);
            state.links.remove(&device_id)
        };
        if let Some(link) = removed {
            link.driver.abort();
            drop(link.sender);
            let _ = self.inner.events_tx.send(PeerEvent::Disconnected { device_id, reason: DisconnectReason::Revoked });
        }
    }

    /// Synchronize live trust state from the persistent trust store.
    pub fn sync_trust_store(&self, store: &SharedTrustStore) -> Result<(), TransportError> {
        let (wanted, wanted_ids) = {
            let guard =
                store.read().map_err(|_| TransportError::TrustStore("trust store lock poisoned".to_string()))?;
            let mut wanted = Vec::new();
            let mut wanted_ids = HashSet::new();
            for peer in guard.peers().filter(|peer| !peer.revoked) {
                wanted_ids.insert(peer.device_id);
                wanted.push((peer.device_id, peer.last_addrs.clone()));
            }
            (wanted, wanted_ids)
        };
        for (device_id, addrs) in wanted {
            self.upsert_trusted_peer(device_id, addrs);
        }
        for device_id in self.inner.trusted.device_ids() {
            if device_id != self.inner.local_id && !wanted_ids.contains(&device_id) {
                self.revoke_peer(device_id);
            }
        }
        Ok(())
    }

    /// Manually dial a trusted peer. Duplicate links from the larger DeviceId are closed gracefully.
    pub fn connect_peer(&self, device_id: DeviceId) -> Result<(), TransportError> {
        if device_id == self.inner.local_id {
            return Err(TransportError::Protocol("cannot connect to local device".to_string()));
        }
        if !self.inner.trusted.is_device_trusted(device_id) {
            return Err(TransportError::Untrusted);
        }
        crate::peer_driver::start_dial(&self.inner, device_id, true);
        Ok(())
    }

    /// Non-blocking fast-control send. A full queue drops only that peer.
    pub fn try_send(&self, device_id: DeviceId, frame: Frame) -> Result<(), SendError> {
        let link = {
            let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.links.get(&device_id).map(|link| (link.epoch, link.sender.clone()))
        };
        let Some((epoch, sender)) = link else {
            return Err(SendError::Closed);
        };
        let result = sender.try_send(frame);
        if let Err(error) = result {
            let reason = match error {
                SendError::Full => DisconnectReason::Backpressure,
                SendError::Closed => DisconnectReason::PeerClosed,
            };
            crate::peer_driver::disconnect_if_epoch(&self.inner, device_id, epoch, reason);
        }
        result
    }

    pub async fn recv_frame(&self) -> Option<(DeviceId, Frame)> {
        self.inner.inbox_rx.lock().await.recv().await
    }

    pub fn try_recv_frame(&self) -> Option<(DeviceId, Frame)> {
        self.inner.inbox_rx.try_lock().ok()?.try_recv().ok()
    }

    pub async fn next_event(&self) -> Option<PeerEvent> {
        self.inner.events_rx.lock().await.recv().await
    }

    pub fn try_next_event(&self) -> Option<PeerEvent> {
        self.inner.events_rx.try_lock().ok()?.try_recv().ok()
    }

    pub async fn next_slow(&self) -> Option<SlowLink> {
        self.inner.slow_rx.lock().await.recv().await
    }

    pub async fn next_pairing(&self) -> Option<PairingConnection> {
        self.inner.pairing_rx.lock().await.recv().await
    }

    /// Dial a fresh slow-data channel to a trusted peer for one clipboard transfer.
    pub async fn open_slow_channel(&self, device_id: DeviceId) -> Result<SlowLink, TransportError> {
        if device_id == self.inner.local_id || !self.inner.trusted.is_device_trusted(device_id) {
            return Err(TransportError::Untrusted);
        }
        let addrs = {
            let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.peer_addrs.get(&device_id).cloned().unwrap_or_default()
        };
        if addrs.is_empty() {
            return Err(TransportError::InvalidAddress("peer has no known address".to_string()));
        }
        let context = self.inner.transport_context();
        let mut last_err = None;
        for addr in addrs {
            match self.inner.backend.dial_slow(addr, device_id, context.clone()).await {
                Ok(stream) => {
                    if !self.inner.trusted.is_device_trusted(device_id) {
                        return Err(TransportError::Untrusted);
                    }
                    return Ok(SlowLink::spawn(stream, device_id, addr, self.inner.slow_config()));
                }
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| TransportError::Protocol("slow channel dial failed".to_string())))
    }
}

impl Drop for PeerPool {
    fn drop(&mut self) {
        self.accept_task.abort();
        self.maintenance_task.abort();
        crate::peer_driver::shutdown(&self.inner);
    }
}
