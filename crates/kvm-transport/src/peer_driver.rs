//! Background tasks for [`PeerPool`](crate::PeerPool): accept loop, reconnect
//! maintenance, per-peer dialing, and independent heartbeat/backpressure drivers.

use std::sync::Arc;
use std::time::Duration;

use kvm_event::DeviceId;
use kvm_proto::Frame;
use tracing::{debug, warn};

use crate::channel::{PeerLink, PeerLinkReceiver, PeerLinkSender};
use crate::peer_pool::{ActiveLink, DisconnectReason, PeerEvent, PeerPoolInner};
use crate::slow_channel::SlowLink;
use crate::transport_trait::{AcceptedTransport, PeerTransport, TransportListener};
use crate::{SendError, TransportError};

pub(crate) async fn accept_loop(inner: Arc<PeerPoolInner>, listener: Box<dyn TransportListener>) {
    loop {
        match listener.accept().await {
            Ok(AcceptedTransport::Fast { peer_id, peer_addr, stream }) => {
                handle_incoming_fast(&inner, peer_id, peer_addr, stream);
            }
            Ok(AcceptedTransport::Slow { peer_id, peer_addr, stream }) => {
                if peer_id == inner.local_id || !inner.trusted.is_device_trusted(peer_id) {
                    debug!(%peer_addr, "dropping slow stream from untrusted peer");
                    continue;
                }
                let link = SlowLink::spawn(stream, peer_id, peer_addr, inner.slow_config());
                if inner.slow_tx.send(link).is_err() {
                    debug!("slow link consumer is gone");
                }
            }
            Ok(AcceptedTransport::Pairing { connection, .. }) => {
                if inner.pairing_tx.send(*connection).is_err() {
                    debug!("pairing handler is gone");
                }
            }
            Err(err) => {
                debug!(?err, "rejected incoming connection");
                tokio::task::yield_now().await;
            }
        }
    }
}

fn handle_incoming_fast(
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

fn register_active(
    inner: &Arc<PeerPoolInner>,
    peer_id: DeviceId,
    peer_addr: std::net::SocketAddr,
    stream: Box<dyn PeerTransport>,
    initiated_by_local: bool,
) {
    let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    if state.shutdown {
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
        let reason = run_fast_driver(driver_inner.clone(), peer_id, receiver, driver_sender).await;
        on_link_lost(&driver_inner, peer_id, epoch, reason);
    });
    state.links.insert(peer_id, ActiveLink { epoch, sender, peer_addr, initiated_by_local, driver });
    drop(state);
    let _ = inner.events_tx.send(PeerEvent::Connected { device_id: peer_id, peer_addr, initiated_by_local });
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
                                let _ = inner.inbox_tx.send((peer_id, other));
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

fn remove_link(
    inner: &Arc<PeerPoolInner>,
    peer_id: DeviceId,
    epoch: u64,
    reason: DisconnectReason,
    abort_driver: bool,
) {
    let removed = {
        let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.links.get(&peer_id).map(|link| link.epoch) == Some(epoch) {
            state.links.remove(&peer_id)
        } else {
            None
        }
    };
    if let Some(link) = removed {
        if abort_driver {
            link.driver.abort();
        }
        drop(link.sender);
        let _ = inner.events_tx.send(PeerEvent::Disconnected { device_id: peer_id, reason });
    }
}

fn on_link_lost(inner: &Arc<PeerPoolInner>, peer_id: DeviceId, epoch: u64, reason: DisconnectReason) {
    remove_link(inner, peer_id, epoch, reason, false);
}

pub(crate) fn disconnect_if_epoch(inner: &Arc<PeerPoolInner>, peer_id: DeviceId, epoch: u64, reason: DisconnectReason) {
    remove_link(inner, peer_id, epoch, reason, true);
}

pub(crate) async fn maintenance_loop(inner: Arc<PeerPoolInner>) {
    let interval = inner.config.reconnect_interval.max(Duration::from_millis(1));
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        let peers: Vec<DeviceId> = {
            let state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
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
        let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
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
            let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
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
        let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.shutdown {
            return;
        }
        state.shutdown = true;
        state.peer_addrs.clear();
        state.dialing.clear();
        state.links.drain().map(|(_, link)| link).collect::<Vec<_>>()
    };
    inner.trusted.clear();
    for link in links {
        link.driver.abort();
    }
}
