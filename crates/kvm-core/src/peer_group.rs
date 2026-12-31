//! 信任设备群视图与单条对等连接的生命周期元数据。

use std::time::{Duration, Instant};

use kvm_event::DeviceId;
use kvm_layout::{ScreenId, WorkspaceLayout};

use crate::message::GroupMember;

/// 信任设备群快通道心跳间隔（1 秒）。
pub const PING_INTERVAL: Duration = Duration::from_secs(1);

/// 信任设备群快通道心跳超时阈值（3 秒）。
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(3);

/// 信任设备群的本地只读快照视图（用于控制界面与持久化）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedPeerGroup {
    /// 当前采用的全局排布。
    pub layout: WorkspaceLayout,
    /// 群成员（含撤销墓碑）。
    pub members: Vec<GroupMember>,
}

impl TrustedPeerGroup {
    pub fn new(rev: u64, author_id: DeviceId) -> Self {
        Self { layout: WorkspaceLayout::new(rev, author_id), members: Vec::new() }
    }
}

/// 一条已连接远端设备的轻量状态（心跳、RTT 与能力握手）。
#[derive(Debug, Clone)]
pub struct PeerConnectionState {
    pub device_id: DeviceId,
    pub handshake_ready: bool,
    pub capabilities: u64,
    pub last_rx: Instant,
    pub last_ping: Instant,
    pub ping_nonce: u64,
    pub ping_inflight: Option<(u64, Instant)>,
    pub rtt: Option<Duration>,
}

impl PeerConnectionState {
    pub fn new(device_id: DeviceId, now: Instant) -> Self {
        Self {
            device_id,
            handshake_ready: false,
            capabilities: 0,
            last_rx: now,
            last_ping: now,
            ping_nonce: 0,
            ping_inflight: None,
            rtt: None,
        }
    }
}

/// 被控端追踪的入站鼠标虚拟位置（用于无中继的一跳移交检测）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IncomingPointerCursor {
    pub screen_id: ScreenId,
    pub world_xy: (i32, i32),
}
