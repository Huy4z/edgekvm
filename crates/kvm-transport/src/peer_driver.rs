//! Background tasks for [`PeerPool`](crate::PeerPool): accept loop, reconnect
//! maintenance, per-peer dialing, and independent heartbeat/backpressure drivers.
//!
//! Each fast driver is created with the *epoch* assigned at registration time; it never
//! re-reads the current epoch, so a stale driver that is cancelled late can never tear
//! down the link that replaced it. Trust is re-checked while holding the pool state lock
//! at registration, so a revocation that completed before registration cannot be
//! bypassed by an in-flight handshake.

use std::sync::Arc;
use std::time::Duration;

use kvm_event::DeviceId;
use kvm_proto::Frame;
use tracing::{debug, warn};

use crate::channel::{PeerLink, PeerLinkReceiver, PeerLinkSender};
use crate::peer_pool::{ActiveLink, DisconnectReason, PeerEvent, PeerPoolInner, lock_events, lock_inbox, lock_state};
use crate::slow_channel::SlowLink;
use crate::transport_trait::{AcceptedPairing, AcceptedTransport, PairingTransport, PeerTransport, TransportListener};
use crate::{SendError, TransportError};

pub(crate) async fn accept_loop(inner: Arc<PeerPoolInner>, listener: Box<dyn TransportListener>) {
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(AcceptedTransport::Fast { peer_id, peer_addr, stream }) => {
                    handle_incoming_fast(&inner, peer_id, peer_addr, stream).await;
                }
                Ok(AcceptedTransport::Slow { peer_id, peer_addr, stream }) => {
                    handle_incoming_slow(&inner, peer_id, peer_addr, stream);
                }
                Err(err) => {
                    debug!(?err, "rejected incoming connection");
                    tokio::task::yield_now().await;
                }
            },
            pairing = listener.accept_pairing() => match pairing {
                Ok(AcceptedPairing { connection, .. }) => {
                    handle_incoming_pairing(&inner, connection);
                }
                Err(err) => {
                    debug!(?err, "rejected incoming pairing connection");
                    tokio::task::yield_now().await;
                }
            },
        }
    }
}

fn handle_incoming_slow(
    inner: &Arc<PeerPoolInner>,
    peer_id: DeviceId,
    peer_addr: std::net::SocketAddr,
    stream: Box<dyn PeerTransport>,
) {
    if peer_id == inner.local_id || !inner.trusted.is_device_trusted(peer_id) {
        debug!(%peer_addr, "dropping slow stream from untrusted peer");
        return;
    }
    let link = SlowLink::spawn(stream, peer_id, peer_addr, inner.slow_config());
    // 有界慢通道连接队列满时直接丢弃新慢连接并记录告警，避免事件循环被拖慢时无限堆积。
    if let Err(mpsc_error) = inner.slow_tx.try_send(link) {
        match mpsc_error {
            tokio::sync::mpsc::error::TrySendError::Full(_) => {
                warn!(
                    %peer_addr,
                    capacity = inner.config.slow_link_queue_capacity,
                    "slow link queue full; dropping incoming slow channel"
                );
            }
            tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                debug!("slow link consumer is gone");
            }
        }
    }
}

fn handle_incoming_pairing(inner: &Arc<PeerPoolInner>, connection: Box<dyn PairingTransport>) {
    // 配对连接以抽象 `PairingTransport` 对象进入配对队列；上层用 `pair_as_responder` 处理。
    if let Err(mpsc_error) = inner.pairing_tx.try_send(connection) {
        match mpsc_error {
            tokio::sync::mpsc::error::TrySendError::Full(_) => {
                warn!(
                    capacity = inner.config.pairing_queue_capacity,
                    "pairing connection queue full; dropping incoming pairing connection"
                );
            }
            tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                debug!("pairing handler is gone");
            }
        }
    }
}

async fn handle_incoming_fast(
    inner: &Arc<PeerPoolInner>,
    peer_id: DeviceId,
    peer_addr: std::net::SocketAddr,
    stream: Box<dyn PeerTransport>,
) {
    if peer_id == inner.local_id {
        warn!(%peer_addr, "closing connection from self");
        return;
    }
    if !inner.trusted.is_device_trusted(peer_id) {
        debug!(%peer_addr, "closing connection from untrusted peer");
        return;
    }
    // Two peers avoid duplicate TCP links by letting the lexicographically smaller DeviceId dial.
    if peer_id.0 > inner.local_id.0 {
        debug!(%peer_addr, "closing duplicate link initiated by larger device id");
        return;
    }
    register_active(inner, peer_id, peer_addr, stream, false);
}

pub(crate) fn register_active(
    inner: &Arc<PeerPoolInner>,
    peer_id: DeviceId,
    peer_addr: std::net::SocketAddr,
    stream: Box<dyn PeerTransport>,
    initiated_by_local: bool,
) {
    {
        let mut state = lock_state(inner);
        if state.shutdown {
            return;
        }
        // 在连接表注册临界区内重新检查实时信任：撤销可在握手完成之后、注册之前发生，
        // 一旦撤销返回，任何在途快通道都不得再注册（ADR-0001）。
        if !inner.trusted.is_device_trusted(peer_id) {
            debug!(%peer_addr, "dropping in-flight fast link for peer revoked before registration");
            return;
        }
        if state.links.contains_key(&peer_id) {
            debug!(%peer_addr, "duplicate fast link for peer; keeping existing primary link");
            return;
        }
        // Monotonic link generation counter so late cleanup from an older connection never drops a newer reconnect.
        state.next_epoch = state.next_epoch.wrapping_add(1);
        let epoch = state.next_epoch;
        let link = PeerLink::spawn(stream, peer_id, peer_addr, inner.link_config());
        let (sender, receiver) = link.split();
        let driver_sender = sender.clone();
        let driver_inner = inner.clone();
        let driver = tokio::spawn(async move {
            let reason = run_fast_driver(driver_inner.clone(), peer_id, epoch, receiver, driver_sender).await;
            on_link_lost(&driver_inner, peer_id, epoch, reason);
        });
        // 新 epoch 生效前清空该对端可能残留的旧帧，防止旧连接残留占用新连接配额。
        lock_inbox(inner).clear_peer(peer_id);
        state.links.insert(peer_id, ActiveLink { epoch, sender, peer_addr, initiated_by_local, driver });
        // 持 state 锁同步写入事件槽（锁顺序 state -> events），防止与并发断连的 Disconnected 倒置。
        lock_events(inner).push(PeerEvent::Connected { device_id: peer_id, peer_addr, initiated_by_local });
    }
    inner.events_notify.notify_one();
}

fn map_disconnect(error: SendError) -> DisconnectReason {
    match error {
        SendError::Full => DisconnectReason::Backpressure,
        SendError::Closed => DisconnectReason::PeerClosed,
    }
}

async fn run_fast_driver(
    inner: Arc<PeerPoolInner>,
    peer_id: DeviceId,
    epoch: u64,
    mut receiver: PeerLinkReceiver,
    sender: PeerLinkSender,
) -> DisconnectReason {
    let ping_interval = inner.config.ping_interval.max(Duration::from_millis(1));
    let timeout = inner.config.heartbeat_timeout.max(Duration::from_millis(1));
    let mut ping_timer = tokio::time::interval_at(tokio::time::Instant::now() + ping_interval, ping_interval);
    ping_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_rx = tokio::time::Instant::now();
    let mut nonce: u64 = 0;

    loop {
        let deadline = last_rx + timeout;
        tokio::select! {
            frame = receiver.recv() => {
                match frame {
                    Some(frame) => {
                        last_rx = tokio::time::Instant::now();
                        match frame {
                            Frame::Ping { nonce } => {
                                if let Err(err) = sender.try_send(Frame::Pong { nonce }) {
                                    return map_disconnect(err);
                                }
                            }
                            Frame::Pong { .. } => {}
                            other => {
                                // 携带注册时分配的 epoch：旧连接晚到的帧不会挤占新连接的配额。
                                if !inner.try_route_inbox(peer_id, epoch, other) {
                                    return DisconnectReason::Backpressure;
                                }
                            }
                        }
                    }
                    None => return DisconnectReason::PeerClosed,
                }
            }
            _ = ping_timer.tick() => {
                if last_rx.elapsed() >= timeout {
                    return DisconnectReason::HeartbeatTimeout;
                }
                nonce = nonce.wrapping_add(1);
                if let Err(err) = sender.try_send(Frame::Ping { nonce }) {
                    return map_disconnect(err);
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                return DisconnectReason::HeartbeatTimeout;
            }
        }
    }
}

fn remove_link_sync(
    inner: &Arc<PeerPoolInner>,
    peer_id: DeviceId,
    epoch: u64,
    reason: DisconnectReason,
    abort_driver: bool,
) {
    let removed = {
        let mut state = lock_state(inner);
        if state.links.get(&peer_id).map(|link| link.epoch) == Some(epoch) {
            let removed = state.links.remove(&peer_id);
            lock_inbox(inner).clear_peer(peer_id);
            if removed.is_some() {
                lock_events(inner).push(PeerEvent::Disconnected { device_id: peer_id, reason });
            }
            removed
        } else {
            None
        }
    };
    if let Some(link) = removed {
        if abort_driver {
            link.driver.abort();
        }
        drop(link.sender);
        inner.events_notify.notify_one();
    }
}

fn on_link_lost(inner: &Arc<PeerPoolInner>, peer_id: DeviceId, epoch: u64, reason: DisconnectReason) {
    remove_link_sync(inner, peer_id, epoch, reason, false);
}

pub(crate) fn disconnect_if_epoch(inner: &Arc<PeerPoolInner>, peer_id: DeviceId, epoch: u64, reason: DisconnectReason) {
    remove_link_sync(inner, peer_id, epoch, reason, true);
}

pub(crate) async fn maintenance_loop(inner: Arc<PeerPoolInner>) {
    let interval = inner.config.reconnect_interval.max(Duration::from_millis(1));
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        let peers: Vec<DeviceId> = {
            let state = lock_state(&inner);
            if state.shutdown {
                return;
            }
            state.peer_addrs.keys().copied().collect()
        };
        for peer_id in peers {
            if inner.local_id.0 < peer_id.0 {
                start_dial(&inner, peer_id, false);
            }
        }
    }
}

pub(crate) fn start_dial(inner: &Arc<PeerPoolInner>, peer_id: DeviceId, force: bool) {
    let addrs = {
        let mut state = lock_state(inner);
        if state.shutdown || state.links.contains_key(&peer_id) || state.dialing.contains(&peer_id) {
            return;
        }
        if !inner.trusted.is_device_trusted(peer_id) {
            return;
        }
        if !force && inner.local_id.0 >= peer_id.0 {
            return;
        }
        let Some(addrs) = state.peer_addrs.get(&peer_id).cloned().filter(|addrs| !addrs.is_empty()) else {
            return;
        };
        state.dialing.insert(peer_id);
        addrs
    };

    let inner = inner.clone();
    tokio::spawn(async move {
        let context = inner.transport_context();
        let mut connected = None;
        let mut last_err: Option<TransportError> = None;
        for addr in addrs {
            match inner.backend.dial_fast(addr, peer_id, context.clone()).await {
                Ok(stream) => {
                    connected = Some((addr, stream));
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
        {
            let mut state = lock_state(&inner);
            state.dialing.remove(&peer_id);
            if state.shutdown || !inner.trusted.is_device_trusted(peer_id) {
                return;
            }
        }
        match connected {
            Some((peer_addr, stream)) => {
                if inner.local_id.0 < peer_id.0 {
                    register_active(&inner, peer_id, peer_addr, stream, true);
                } else {
                    debug!(%peer_addr, "gracefully closing duplicate manual connection (larger device id waits for peer)");
                    drop(stream);
                }
            }
            None => {
                debug!(?last_err, ?peer_id, "fast dial attempt failed");
            }
        }
    });
}

pub(crate) fn shutdown(inner: &Arc<PeerPoolInner>) {
    let links = {
        let mut state = lock_state(inner);
        if state.shutdown {
            return;
        }
        state.shutdown = true;
        state.peer_addrs.clear();
        state.dialing.clear();
        lock_inbox(inner).clear_all();
        state.links.drain().map(|(_, link)| link).collect::<Vec<_>>()
    };
    inner.trusted.clear();
    for link in links {
        link.driver.abort();
    }
    inner.events_notify.notify_waiters();
    inner.inbox_notify.notify_waiters();
}
