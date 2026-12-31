//! 信任设备群状态机输出动作（不直接执行网络或系统 IO，由上层统一落地）。

use kvm_event::{DeviceId, InputEvent};
use kvm_layout::ScreenId;

use crate::layout_sync::LayoutConflictNotice;
use crate::message::{ClipboardRejectReason, ControlChannel, GroupMember, PeerMessage, RevokeReason};

/// 本机物理键鼠的独立抓取掩码。
///
/// - `pointer`: `pointer_device != local_device` 时为 `true`；
/// - `keyboard`: `focused_device != local_device` 时为 `true`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GrabMask {
    pub pointer: bool,
    pub keyboard: bool,
}

impl GrabMask {
    pub const NONE: Self = Self { pointer: false, keyboard: false };
}

/// 断开某台远端设备连接的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerDisconnectReason {
    HeartbeatTimeout,
    Backpressure,
    VersionMismatch(u16),
    Revoked,
    Untrusted,
    PendingApproval,
    SelfLeft,
}

/// `PeerGroupEngine` 吐出的纯逻辑动作，由上层网络与平台模块执行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreAction {
    /// 向指定远端设备发送一条领域对等消息（由协议层编码为快通道帧）。
    Send { to: DeviceId, message: PeerMessage },
    /// 向本机操作系统注入一条输入事件。
    Inject(InputEvent),
    /// 把本机系统光标绝对定位到指定屏幕内坐标（用于跨边入口落点与防回弹偏移）。
    MovePointerAbsolute { screen_id: ScreenId, x: i32, y: i32 },
    /// 更新本机物理鼠标和物理键盘的独立抓取状态。
    SetGrab(GrabMask),
    /// 断开与某台远端设备的连接（绝不影响其余在线设备）。
    DisconnectPeer { peer: DeviceId, reason: PeerDisconnectReason },
    /// 全局排布并发编辑被更高版本快照覆盖时的温和冲突提示。
    LayoutConflict(LayoutConflictNotice),
    /// 群内其他设备引入的新成员正在等待本机人工审批。
    PendingPeerApproval(GroupMember),
    /// 本机正在进行的远端控制被对端收回（被抢占、对端本地动手或对端关闭入站控制）。
    ControlRevokedNotice { peer: DeviceId, channel: ControlChannel, reason: RevokeReason },
    /// 通知慢通道向对端发送本机指定版本的文本剪贴板正文。
    ServeClipboard { to: DeviceId, rev: u64 },
    /// 通知慢通道拒绝远端的剪贴板拉取请求。
    RejectClipboard { to: DeviceId, rev: u64, reason: ClipboardRejectReason },
    /// 通知本机剪贴板后端写入远端同步过来的文本（写入时须携带本机自写标记）。
    ApplyLocalClipboard { rev: u64, owner: DeviceId, text: String, sha256: [u8; 32] },
}
