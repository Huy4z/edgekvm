//! 有界聚合通道数据结构：按设备合并的生命周期事件槽与按来源隔离配额的入站收帧队列。
//!
//! 锁顺序纪律（防死锁）：凡同时涉及连接表状态与收帧/事件队列的操作，一律遵循
//! `state -> inbox` 或 `state -> events` 单一方向，且 `inbox` 与 `events` 永不同时持有；
//! `Notify` 唤醒一律在释放全部锁之后触发。

use std::collections::{HashMap, VecDeque};

use kvm_event::DeviceId;
use kvm_proto::Frame;
use tracing::warn;

use super::{ActiveLink, DisconnectReason, MAX_PENDING_EVENTS_PER_DEVICE, PeerEvent, PeerPoolInner, lock_state};

/// 锁定连接池生命周期事件槽；若锁中毒，记录告警并恢复内部状态。
pub(crate) fn lock_events(inner: &PeerPoolInner) -> std::sync::MutexGuard<'_, EventSlots> {
    match inner.events.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            warn!("peer event slots lock poisoned; recovering inner state");
            poisoned.into_inner()
        }
    }
}

/// 锁定连接池聚合收帧队列；若锁中毒，记录告警并恢复内部状态。
pub(crate) fn lock_inbox(inner: &PeerPoolInner) -> std::sync::MutexGuard<'_, Inbox> {
    match inner.inbox.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            warn!("peer inbox lock poisoned; recovering inner state");
            poisoned.into_inner()
        }
    }
}

/// Per-device coalesced lifecycle event slots.
///
/// Invariant: at most [`MAX_PENDING_EVENTS_PER_DEVICE`] events per device, keeping the
/// ordering "old link's `Disconnected` before the new link's `Connected`" (or just the
/// newest `Disconnected`). This makes lifecycle transitions lossless (a `Disconnected`
/// is never dropped) and memory bounded regardless of reconnection flapping or consumer
/// speed — no blocking publisher needed.
#[derive(Default)]
pub(crate) struct EventSlots {
    queue: VecDeque<PeerEvent>,
}

impl EventSlots {
    /// Push a lifecycle transition for `event.device_id()`, coalescing safely while
    /// preserving delivery order (`Disconnected` before a following `Connected`).
    ///
    /// Valid per-device sequences in the queue:
    /// - `[]`
    /// - `[Connected]`
    /// - `[Disconnected]`
    /// - `[Disconnected, Connected]`
    pub(crate) fn push(&mut self, event: PeerEvent) {
        let id = event.device_id();
        match event {
            PeerEvent::Disconnected { .. } => {
                // 同一设备任何尚未消费的 Connected 或更早 Disconnected 均已被最新断连终结，
                // 折叠为 [Disconnected(latest)]，避免 [Disconnected(d1), Connected(c2)] + Disconnected(d2)
                // 被错排为 [Connected(c2), Disconnected(d2)]。
                self.queue.retain(|e| e.device_id() != id);
                self.queue.push_back(event);
            }
            PeerEvent::Connected { .. } => {
                // 新的 Connected 取代旧的 Connected；保留已有的 Disconnected 在前。
                self.queue.retain(|e| !(e.device_id() == id && matches!(e, PeerEvent::Connected { .. })));
                self.queue.push_back(event);
            }
        }
        // Safety bound: never exceed two pending transitions per device.
        while self.count_for(id) > MAX_PENDING_EVENTS_PER_DEVICE {
            if let Some(pos) = self.queue.iter().position(|e| e.device_id() == id) {
                self.queue.remove(pos);
            } else {
                break;
            }
        }
    }

    pub(crate) fn count_for(&self, id: DeviceId) -> usize {
        self.queue.iter().filter(|e| e.device_id() == id).count()
    }

    pub(crate) fn pop_any(&mut self) -> Option<PeerEvent> {
        self.queue.pop_front()
    }

    pub(crate) fn len(&self) -> usize {
        self.queue.len()
    }
}

#[derive(Default)]
pub(crate) struct Inbox {
    pub(crate) per_peer: HashMap<DeviceId, VecDeque<(u64, Frame)>>,
    /// 公平轮询队列：仅包含当前有待读帧的设备 ID，且每个设备至多出现一次。
    order: VecDeque<DeviceId>,
    pub(crate) total: usize,
}

impl Inbox {
    pub(crate) fn peer_len(&self, peer_id: DeviceId) -> usize {
        self.per_peer.get(&peer_id).map_or(0, VecDeque::len)
    }

    pub(crate) fn push(&mut self, peer_id: DeviceId, epoch: u64, frame: Frame) {
        let queue = self.per_peer.entry(peer_id).or_default();
        if queue.is_empty() {
            self.order.push_back(peer_id);
        }
        queue.push_back((epoch, frame));
        self.total += 1;
    }

    /// 清除指定设备的全部待读帧并同步更新总计数。
    pub(crate) fn clear_peer(&mut self, peer_id: DeviceId) {
        if let Some(removed) = self.per_peer.remove(&peer_id) {
            self.total = self.total.saturating_sub(removed.len());
        }
        self.order.retain(|id| *id != peer_id);
    }

    /// 清除全部设备的待读帧（关闭连接池时调用）。
    pub(crate) fn clear_all(&mut self) {
        self.per_peer.clear();
        self.order.clear();
        self.total = 0;
    }

    /// 找出除 `exclude` 之外当前在收帧队列中占用最多槽位的设备（按轮询先后确定性打破平局）。
    fn heaviest_other_peer(&self, exclude: DeviceId) -> Option<(DeviceId, usize)> {
        let mut best: Option<(DeviceId, usize)> = None;
        for &id in &self.order {
            if id == exclude {
                continue;
            }
            let len = self.peer_len(id);
            if len == 0 {
                continue;
            }
            if best.is_none_or(|(_, best_len)| len > best_len) {
                best = Some((id, len));
            }
        }
        best
    }

    /// 公平轮询弹出下一条属于当前活跃 `epoch` 的合法帧；自动清理任何已断连或旧 `epoch` 的残留帧。
    fn pop_valid(&mut self, mut active_epoch: impl FnMut(DeviceId) -> Option<u64>) -> Option<(DeviceId, Frame)> {
        while let Some(peer_id) = self.order.pop_front() {
            let expected_epoch = active_epoch(peer_id);
            let Some(queue) = self.per_peer.get_mut(&peer_id) else {
                continue;
            };
            let Some(expected) = expected_epoch else {
                self.total = self.total.saturating_sub(queue.len());
                self.per_peer.remove(&peer_id);
                continue;
            };
            let mut valid = None;
            while let Some((epoch, frame)) = queue.pop_front() {
                self.total = self.total.saturating_sub(1);
                if epoch == expected {
                    valid = Some(frame);
                    break;
                }
            }
            if queue.is_empty() {
                self.per_peer.remove(&peer_id);
            } else {
                self.order.push_back(peer_id);
            }
            if let Some(frame) = valid {
                return Some((peer_id, frame));
            }
        }
        None
    }
}

impl PeerPoolInner {
    /// 尝试将一帧从 `peer_id` 的当前连接（`epoch`）投递进该设备的收帧配额。
    ///
    /// - 严格遵循 `state -> inbox` 与 `state -> events` 单一锁顺序，消除活跃连接变更与入队/事件顺序竞态；
    /// - 若 `epoch` 已不是该设备的当前连接代次（旧驱动晚到 / 已重连），直接丢弃并返回 `true`（无需断连）；
    /// - 若该设备自身配额已满，返回 `false`，由调用方仅断开该设备（ADR-0003）；
    /// - 若总配额已满但当前设备队列未满，优先驱逐并断开队列占比严格更高的源头设备以释放空间，
    ///   绝不牵连无辜设备，且一旦驱逐必执行完整的驱动终止与 `Disconnected(Backpressure)` 通知。
    pub(crate) fn try_route_inbox(&self, peer_id: DeviceId, epoch: u64, frame: Frame) -> bool {
        let mut evicted: Option<ActiveLink> = None;
        let accepted = {
            let mut state = lock_state(self);
            if state.links.get(&peer_id).map(|link| link.epoch) != Some(epoch) {
                return true;
            }
            let per_peer_limit = self.config.inbox_per_peer_capacity.max(1);
            let total_limit = self.config.inbox_queue_capacity.max(1);
            let mut evicted_id: Option<DeviceId> = None;
            let pushed = {
                let mut inbox = lock_inbox(self);
                let peer_len = inbox.peer_len(peer_id);
                if peer_len >= per_peer_limit {
                    false
                } else if inbox.total >= total_limit {
                    if let Some((hog_id, _)) =
                        inbox.heaviest_other_peer(peer_id).filter(|&(_, hog_len)| hog_len > peer_len)
                    {
                        inbox.clear_peer(hog_id);
                        evicted_id = Some(hog_id);
                        if inbox.total < total_limit {
                            inbox.push(peer_id, epoch, frame);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    inbox.push(peer_id, epoch, frame);
                    true
                }
            };
            if let Some(hog_id) = evicted_id
                && let Some(link) = state.links.remove(&hog_id)
            {
                lock_events(self)
                    .push(PeerEvent::Disconnected { device_id: hog_id, reason: DisconnectReason::Backpressure });
                evicted = Some(link);
            }
            pushed
        };
        if let Some(link) = evicted {
            link.driver.abort();
            drop(link.sender);
            self.events_notify.notify_one();
        }
        if accepted {
            self.inbox_notify.notify_one();
        }
        accepted
    }

    pub(crate) fn pop_inbox(&self) -> Option<(DeviceId, Frame)> {
        let state = lock_state(self);
        let mut inbox = lock_inbox(self);
        inbox.pop_valid(|peer_id| state.links.get(&peer_id).map(|link| link.epoch))
    }
}
