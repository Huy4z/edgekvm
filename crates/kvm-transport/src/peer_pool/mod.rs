//! Symmetric multi-device peer pool: one listener port per device, deterministic
//! initiator selection, per-peer heartbeats, and isolated bounded backpressure handling.
//!
//! Aggregation channels are bounded and designed so that losing a critical state
//! transition is impossible while total memory stays bounded regardless of consumer
//! speed:
//! - lifecycle events are stored in a per-device coalesced slot map (`EventSlots`), at
//!   most two transitions per device (a pending `Disconnected` followed by the newest
//!   `Connected`, or just the newest `Disconnected`), so flapping never grows memory;
//! - inbound fast frames are kept per source device with a fixed per-device quota, and
//!   every frame is tagged with the link epoch that produced it so frames from a stale
//!   connection can never be delivered after a reconnect;
//! - a full per-device inbox disconnects only the offending peer, never an innocent peer
//!   sharing the pool.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use kvm_event::DeviceId;
use kvm_proto::Frame;
use tokio::net::ToSocketAddrs;
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc};
use tokio::task::JoinHandle;
use tracing::warn;

use crate::channel::{PeerLinkConfig, PeerLinkSender};
use crate::peer_listener::TcpTlsBackend;
use crate::slow_channel::{DEFAULT_SLOW_EVENTS_QUEUE, SlowLink, SlowLinkConfig};
use crate::transport_trait::PairingTransport;
use crate::transport_trait::{TransportBackend, TransportContext, TrustedSet};
use crate::{Identity, SendError, SharedTrustStore, TransportError};

mod channels;
#[cfg(test)]
mod tests;
pub(crate) use channels::{EventSlots, Inbox, lock_events, lock_inbox};

mod config;
pub use config::{
    DEFAULT_CHANNEL_SEND_QUEUE, DEFAULT_HANDSHAKE_TIMEOUT, DEFAULT_INBOX_PER_PEER_QUEUE, DEFAULT_INBOX_QUEUE,
    DEFAULT_PAIRING_QUEUE, DEFAULT_RECONNECT_INTERVAL, DEFAULT_SLOW_LINK_QUEUE, HEARTBEAT_TIMEOUT,
    MAX_PENDING_EVENTS_PER_DEVICE, MAX_QUEUE_CAPACITY, PING_INTERVAL, PeerPoolConfig,
};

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

impl PeerEvent {
    pub(crate) fn device_id(&self) -> DeviceId {
        match self {
            Self::Connected { device_id, .. } | Self::Disconnected { device_id, .. } => *device_id,
        }
    }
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

/// 锁定连接池内部状态；若锁中毒（例如持有者 panic），记录告警并恢复内部状态。
///
/// 锁顺序纪律：`lock_state` 永远先于 `lock_inbox` 与 `lock_events` 获取，
/// 且 `lock_inbox` 与 `lock_events` 永不同时持有；唤醒 `Notify` 一律在释放全部锁之后执行。
pub(crate) fn lock_state(inner: &PeerPoolInner) -> std::sync::MutexGuard<'_, PoolState> {
    match inner.state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            warn!("peer pool state lock poisoned; recovering inner state");
            poisoned.into_inner()
        }
    }
}

pub(crate) struct PeerPoolInner {
    pub(crate) local_id: DeviceId,
    pub(crate) config: PeerPoolConfig,
    pub(crate) max_clipboard_bytes: Arc<AtomicUsize>,
    pub(crate) identity: Arc<Identity>,
    pub(crate) backend: Arc<dyn TransportBackend>,
    pub(crate) trusted: TrustedSet,
    pub(crate) state: Mutex<PoolState>,
    pub(crate) events: Mutex<EventSlots>,
    pub(crate) events_notify: Notify,
    pub(crate) inbox: Mutex<Inbox>,
    pub(crate) inbox_notify: Notify,
    pub(crate) slow_tx: mpsc::Sender<SlowLink>,
    pub(crate) slow_rx: AsyncMutex<mpsc::Receiver<SlowLink>>,
    pub(crate) pairing_tx: mpsc::Sender<Box<dyn PairingTransport>>,
    pub(crate) pairing_rx: AsyncMutex<mpsc::Receiver<Box<dyn PairingTransport>>>,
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
            events_queue: DEFAULT_SLOW_EVENTS_QUEUE,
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
        config.validate()?;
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

        let (slow_tx, slow_rx) = mpsc::channel(config.slow_link_queue_capacity.max(1));
        let (pairing_tx, pairing_rx) = mpsc::channel(config.pairing_queue_capacity.max(1));
        let max_clipboard_bytes = Arc::new(AtomicUsize::new(config.max_clipboard_bytes));
        let inner = Arc::new(PeerPoolInner {
            local_id,
            config,
            max_clipboard_bytes,
            identity,
            backend,
            trusted,
            state: Mutex::new(PoolState::default()),
            events: Mutex::new(EventSlots::default()),
            events_notify: Notify::new(),
            inbox: Mutex::new(Inbox::default()),
            inbox_notify: Notify::new(),
            slow_tx,
            slow_rx: AsyncMutex::new(slow_rx),
            pairing_tx,
            pairing_rx: AsyncMutex::new(pairing_rx),
        });
        let accept_task = tokio::spawn(crate::peer_driver::accept_loop(inner.clone(), listener));
        let maintenance_task = tokio::spawn(crate::peer_driver::maintenance_loop(inner.clone()));
        Ok(Self { inner, local_addr, accept_task, maintenance_task })
    }

    /// Number of pending lifecycle events currently queued (bounded; tests/diagnostics).
    pub fn pending_event_count(&self) -> usize {
        lock_events(&self.inner).len()
    }

    /// Number of pending inbound frames currently queued across all peers (tests/diagnostics).
    #[cfg(any(test, feature = "test-utils"))]
    pub fn pending_inbox_count(&self) -> usize {
        lock_inbox(&self.inner).total
    }

    pub fn local_id(&self) -> DeviceId {
        self.inner.local_id
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn connected_peers(&self) -> Vec<PeerInfo> {
        let state = lock_state(&self.inner);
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
        lock_state(&self.inner).links.contains_key(&device_id)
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
            let mut state = lock_state(&self.inner);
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
            let mut state = lock_state(&self.inner);
            let removed = state.links.remove(&device_id);
            lock_inbox(&self.inner).clear_peer(device_id);
            if removed.is_some() {
                lock_events(&self.inner).push(PeerEvent::Disconnected { device_id, reason });
            }
            removed
        };
        if let Some(link) = removed {
            link.driver.abort();
            drop(link.sender);
            self.inner.events_notify.notify_one();
        }
    }

    /// Revoke trust and immediately drop any active link to that device.
    ///
    /// Ordering: revoke from the live trusted set **first**, then remove the link, purge
    /// queued inbound frames (`state -> inbox`), and enqueue `Disconnected(Revoked)`
    /// (`state -> events`) while still holding `state` so no concurrent reconnect can
    /// overtake this transition.
    pub fn revoke_peer(&self, device_id: DeviceId) {
        self.inner.trusted.revoke_device(device_id);
        let removed = {
            let mut state = lock_state(&self.inner);
            state.peer_addrs.remove(&device_id);
            state.dialing.remove(&device_id);
            let removed = state.links.remove(&device_id);
            lock_inbox(&self.inner).clear_peer(device_id);
            if removed.is_some() {
                lock_events(&self.inner).push(PeerEvent::Disconnected { device_id, reason: DisconnectReason::Revoked });
            }
            removed
        };
        if let Some(link) = removed {
            link.driver.abort();
            drop(link.sender);
            self.inner.events_notify.notify_one();
        }
    }

    /// Synchronize live trust state from the persistent trust store.
    pub fn sync_trust_store(&self, store: &SharedTrustStore) -> Result<(), TransportError> {
        let (wanted, wanted_ids): (Vec<_>, HashSet<DeviceId>) = {
            let guard = crate::trust::read_trust_store(store);
            guard.peers().filter(|p| !p.revoked).map(|p| ((p.device_id, p.last_addrs.clone()), p.device_id)).unzip()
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
        let link = lock_state(&self.inner).links.get(&device_id).map(|link| (link.epoch, link.sender.clone()));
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
        loop {
            let notified = self.inner.inbox_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(item) = self.inner.pop_inbox() {
                return Some(item);
            }
            if self.inner.is_shutdown() {
                return None;
            }
            notified.await;
        }
    }

    pub fn try_recv_frame(&self) -> Option<(DeviceId, Frame)> {
        self.inner.pop_inbox()
    }

    pub async fn next_event(&self) -> Option<PeerEvent> {
        loop {
            let notified = self.inner.events_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(event) = self.try_pop_event() {
                return Some(event);
            }
            if self.inner.is_shutdown() {
                return None;
            }
            notified.await;
        }
    }

    pub fn try_next_event(&self) -> Option<PeerEvent> {
        self.try_pop_event()
    }

    fn try_pop_event(&self) -> Option<PeerEvent> {
        lock_events(&self.inner).pop_any()
    }

    pub async fn next_slow(&self) -> Option<SlowLink> {
        self.inner.slow_rx.lock().await.recv().await
    }

    pub async fn next_pairing(&self) -> Option<Box<dyn PairingTransport>> {
        self.inner.pairing_rx.lock().await.recv().await
    }

    /// Dial a fresh slow-data channel to a trusted peer for one clipboard transfer.
    pub async fn open_slow_channel(&self, device_id: DeviceId) -> Result<SlowLink, TransportError> {
        if device_id == self.inner.local_id || !self.inner.trusted.is_device_trusted(device_id) {
            return Err(TransportError::Untrusted);
        }
        let addrs = lock_state(&self.inner).peer_addrs.get(&device_id).cloned().unwrap_or_default();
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

impl PeerPoolInner {
    pub(crate) fn is_shutdown(&self) -> bool {
        lock_state(self).shutdown
    }
}

impl Drop for PeerPool {
    fn drop(&mut self) {
        self.accept_task.abort();
        self.maintenance_task.abort();
        crate::peer_driver::shutdown(&self.inner);
    }
}
