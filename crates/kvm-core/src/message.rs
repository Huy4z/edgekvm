//! 信任设备群纯领域消息与共享状态枚举（零 IO、零线缆二进制细节）。
//!
//! 这些类型表达对等状态机之间的领域语义；与二进制线缆帧（`kvm-proto::Frame`）
//! 的编解码和映射由 `kvm-proto` 在协议边界完成。

use kvm_event::{DeviceId, InputEvent};
use kvm_layout::{DisplayGroup, EdgeSide, ScreenId, WorkspaceLayout};
use serde::{Deserialize, Serialize};

use crate::clipboard::ClipboardOfferMeta;

/// 信任设备群领域握手协议版本号（与线缆层 `PROTOCOL_VERSION` 保持一致）。
pub const PEER_PROTOCOL_VERSION: u16 = 1;

/// 被独立租约控制的输入通道。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ControlChannel {
    Pointer,
    Keyboard,
}

/// 控制权被收回的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RevokeReason {
    Preempted,
    LocalActivity,
    EscapeHotkey,
    Disconnected,
    Disabled,
}

/// 文本剪贴板流被拒绝的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClipboardRejectReason {
    TooLarge,
    Disabled,
    NotFound,
    Busy,
}

/// 信任设备群的成员记录（领域实体，不含线缆编码细节）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupMember {
    pub device_id: DeviceId,
    pub display_name: String,
    pub revoked: bool,
    pub last_addrs: Vec<String>,
}

/// 信任设备群成员之间交互的纯领域消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerMessage {
    /// 信任设备群内的身份与能力握手。
    PeerHello { version: u16, capabilities: u64, device_id: DeviceId, display_name: String },
    /// 心跳探测。
    Ping { nonce: u64 },
    /// 心跳回包。
    Pong { nonce: u64 },
    /// 规范化输入事件（`seq` 单调递增，`ts_us` 为发送端单调时钟微秒）。
    Input { seq: u32, ts_us: u64, event: InputEvent },
    /// 控制租约确认。
    Ack { serial: u32 },
    /// 请求把鼠标所在屏切到目标屏幕。
    PointerEnter { serial: u32, target_screen: ScreenId, entry_edge: EdgeSide, norm_pos_milli: u16 },
    /// 归还鼠标所在屏租约。
    PointerLeave { serial: u32 },
    /// 请求取得焦点屏幕的键盘输入。
    FocusAcquire { serial: u32, target_screen: ScreenId },
    /// 释放焦点屏幕的键盘输入。
    FocusRelease { serial: u32 },
    /// 通知对端某条控制租约已被收回。
    ControlRevoked { channel: ControlChannel, serial: u32, reason: RevokeReason },
    /// 经过中间设备时返回的一跳移交指示。
    Handoff { target_device: DeviceId, target_screen: ScreenId, entry_edge: EdgeSide, norm_pos_milli: u16 },
    /// 设备权威发布自己的本机屏组。
    DisplayGroupUpdate(DisplayGroup),
    /// 带递增版本号和作者的全局排布整份快照。
    LayoutSnapshot(WorkspaceLayout),
    /// 全局排布摘要，用于建连后的版本摘要比对。
    LayoutDigest { rev: u64, author_id: DeviceId, sha256: [u8; 32] },
    /// 请求对端发送完整全局排布快照。
    LayoutRequest,
    /// 信任设备群成员同步（含撤销墓碑）。
    MembershipSync { rev: u64, author_id: DeviceId, members: Vec<GroupMember> },
    /// 文本剪贴板元数据广播（不含正文）。
    ClipboardOffer(ClipboardOfferMeta),
    /// 按需拉取文本剪贴板正文的请求。
    ClipboardFetch { rev: u64, owner: DeviceId },
}
