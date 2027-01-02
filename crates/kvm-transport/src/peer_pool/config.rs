//! `PeerPoolConfig` 及其容量常量与边界校验。

use std::time::Duration;

use kvm_proto::DEFAULT_CLIPBOARD_MAX_BYTES;

use crate::slow_channel::{DEFAULT_CLIPBOARD_CHUNK_BYTES, DEFAULT_SLOW_SEND_QUEUE};

use crate::TransportError;

pub const PING_INTERVAL: Duration = Duration::from_secs(1);
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(3);
pub const DEFAULT_RECONNECT_INTERVAL: Duration = Duration::from_millis(500);
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_CHANNEL_SEND_QUEUE: usize = 4096;
/// 单设备待交付的生命周期事件槽上限（`Disconnected` + 最新 `Connected`）。
pub const MAX_PENDING_EVENTS_PER_DEVICE: usize = 2;
/// 单设备聚合入站收帧队列上限；满时只断开该来源设备（ADR-0003）。
pub const DEFAULT_INBOX_PER_PEER_QUEUE: usize = 1024;
/// 全部设备入站收帧队列上限（总配额），用于限制总值内存。
pub const DEFAULT_INBOX_QUEUE: usize = 4096;
pub const DEFAULT_SLOW_LINK_QUEUE: usize = 32;
pub const DEFAULT_PAIRING_QUEUE: usize = 32;
/// `PeerPoolConfig` 中任何队列/通道容量（以及 SlowLink 事件队列）的合法上限，
/// 等于 Tokio `Semaphore::MAX_PERMITS`（超过它 `mpsc::channel` 会 panic）。
pub const MAX_QUEUE_CAPACITY: usize = tokio::sync::Semaphore::MAX_PERMITS;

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
    /// 每个对等设备的入站收帧配额（总收帧队列按 `inbox_queue_capacity` 封顶）。
    pub inbox_per_peer_capacity: usize,
    pub inbox_queue_capacity: usize,
    pub slow_link_queue_capacity: usize,
    pub pairing_queue_capacity: usize,
}

impl PeerPoolConfig {
    /// 校验配置中的容量字段，越界（超过 [`MAX_QUEUE_CAPACITY`]）时返回错误而不是在 Tokio
    /// 构造队列时 panic。
    pub fn validate(&self) -> Result<(), TransportError> {
        let capacities = [
            ("send_queue_capacity", self.send_queue_capacity),
            ("recv_queue_capacity", self.recv_queue_capacity),
            ("slow_send_queue_capacity", self.slow_send_queue_capacity),
            ("inbox_per_peer_capacity", self.inbox_per_peer_capacity),
            ("inbox_queue_capacity", self.inbox_queue_capacity),
            ("slow_link_queue_capacity", self.slow_link_queue_capacity),
            ("pairing_queue_capacity", self.pairing_queue_capacity),
            ("write_batch_bytes", self.write_batch_bytes),
        ];
        for (name, value) in capacities {
            if value == 0 || value > MAX_QUEUE_CAPACITY {
                return Err(TransportError::InvalidConfig(format!(
                    "invalid {name}={value}: must be within 1..={MAX_QUEUE_CAPACITY}"
                )));
            }
        }
        if self.inbox_per_peer_capacity > self.inbox_queue_capacity {
            return Err(TransportError::InvalidConfig(format!(
                "invalid inbox_per_peer_capacity={} > inbox_queue_capacity={}",
                self.inbox_per_peer_capacity, self.inbox_queue_capacity
            )));
        }
        Ok(())
    }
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
            inbox_per_peer_capacity: DEFAULT_INBOX_PER_PEER_QUEUE,
            inbox_queue_capacity: DEFAULT_INBOX_QUEUE,
            slow_link_queue_capacity: DEFAULT_SLOW_LINK_QUEUE,
            pairing_queue_capacity: DEFAULT_PAIRING_QUEUE,
        }
    }
}
