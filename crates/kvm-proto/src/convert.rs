//! 协议边界转换：在 `kvm-proto` 线缆 DTO / 帧与纯领域类型之间做无泄漏映射与校验。

use kvm_core::{ClipboardOfferMeta, GroupMember, PeerMessage};
use kvm_layout::{DisplayGroup, GroupPlacement, Screen, WorkspaceLayout};
use thiserror::Error;

use crate::fast::Frame;
use crate::types::{WireDisplayGroup, WireGroupPlacement, WireMember, WireScreen};

/// 将线缆帧转换为领域对等消息时的边界错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WireConversionError {
    /// 旧版单连接帧（`Hello`/`Enter`/`Leave`）不属于多设备信任设备群领域消息。
    #[error("legacy single-link frame cannot be converted into a peer-group message")]
    LegacyFrame,
    /// 传输层保活帧（`Ping`/`Pong`）由 `kvm-transport` 直接处理，不进入领域状态机。
    #[error("transport keepalive frame is handled by kvm-transport, not peer-group domain logic")]
    TransportKeepaliveFrame,
}

impl From<Screen> for WireScreen {
    fn from(s: Screen) -> Self {
        Self { id: s.id, x: s.x, y: s.y, w: s.w, h: s.h, scale_milli: s.scale_milli, kind: s.kind }
    }
}

impl From<WireScreen> for Screen {
    fn from(s: WireScreen) -> Self {
        Self { id: s.id, x: s.x, y: s.y, w: s.w, h: s.h, scale_milli: s.scale_milli, kind: s.kind }
    }
}

impl From<DisplayGroup> for WireDisplayGroup {
    fn from(g: DisplayGroup) -> Self {
        Self {
            device_id: g.device_id,
            display_rev: g.display_rev,
            online: g.online,
            primary: g.primary,
            screens: g.screens.into_iter().map(WireScreen::from).collect(),
        }
    }
}

impl From<WireDisplayGroup> for DisplayGroup {
    fn from(g: WireDisplayGroup) -> Self {
        Self {
            device_id: g.device_id,
            display_rev: g.display_rev,
            online: g.online,
            primary: g.primary,
            screens: g.screens.into_iter().map(Screen::from).collect(),
        }
    }
}

impl From<GroupPlacement> for WireGroupPlacement {
    fn from(p: GroupPlacement) -> Self {
        Self { device_id: p.device_id, x: p.x, y: p.y }
    }
}

impl From<WireGroupPlacement> for GroupPlacement {
    fn from(p: WireGroupPlacement) -> Self {
        Self { device_id: p.device_id, x: p.x, y: p.y }
    }
}

impl From<GroupMember> for WireMember {
    fn from(m: GroupMember) -> Self {
        Self { device_id: m.device_id, display_name: m.display_name, revoked: m.revoked, last_addrs: m.last_addrs }
    }
}

impl From<WireMember> for GroupMember {
    fn from(m: WireMember) -> Self {
        Self { device_id: m.device_id, display_name: m.display_name, revoked: m.revoked, last_addrs: m.last_addrs }
    }
}

impl From<PeerMessage> for Frame {
    fn from(msg: PeerMessage) -> Self {
        match msg {
            PeerMessage::PeerHello { version, capabilities, device_id, display_name } => {
                Self::PeerHello { version, capabilities, device_id, display_name }
            }
            PeerMessage::Input { seq, ts_us, event } => Self::Input { seq, ts_us, event },
            PeerMessage::Ack { serial } => Self::Ack { serial },
            PeerMessage::PointerEnter { serial, target_screen, entry_edge, norm_pos_milli } => {
                Self::PointerEnter { serial, target_screen, entry_edge, norm_pos_milli }
            }
            PeerMessage::PointerLeave { serial } => Self::PointerLeave { serial },
            PeerMessage::FocusAcquire { serial, target_screen } => Self::FocusAcquire { serial, target_screen },
            PeerMessage::FocusRelease { serial } => Self::FocusRelease { serial },
            PeerMessage::ControlRevoked { channel, serial, reason } => Self::ControlRevoked { channel, serial, reason },
            PeerMessage::Handoff { target_device, target_screen, entry_edge, norm_pos_milli } => {
                Self::Handoff { target_device, target_screen, entry_edge, norm_pos_milli }
            }
            PeerMessage::DisplayGroupUpdate(group) => Self::DisplayGroupUpdate(WireDisplayGroup::from(group)),
            PeerMessage::LayoutSnapshot(layout) => Self::LayoutSnapshot {
                rev: layout.rev,
                author_id: layout.author_id,
                groups: layout.placements.into_iter().map(WireGroupPlacement::from).collect(),
            },
            PeerMessage::LayoutDigest { rev, author_id, sha256 } => Self::LayoutDigest { rev, author_id, sha256 },
            PeerMessage::LayoutRequest => Self::LayoutRequest,
            PeerMessage::MembershipSync { rev, author_id, members } => {
                Self::MembershipSync { rev, author_id, members: members.into_iter().map(WireMember::from).collect() }
            }
            PeerMessage::ClipboardOffer(meta) => {
                Self::ClipboardOffer { rev: meta.rev, owner: meta.owner, byte_len: meta.byte_len, sha256: meta.sha256 }
            }
            PeerMessage::ClipboardFetch { rev, owner } => Self::ClipboardFetch { rev, owner },
        }
    }
}

impl TryFrom<Frame> for PeerMessage {
    type Error = WireConversionError;

    fn try_from(frame: Frame) -> Result<Self, Self::Error> {
        Ok(match frame {
            Frame::Hello { .. } | Frame::Enter { .. } | Frame::Leave { .. } => {
                return Err(WireConversionError::LegacyFrame);
            }
            Frame::Ping { .. } | Frame::Pong { .. } => {
                return Err(WireConversionError::TransportKeepaliveFrame);
            }
            Frame::PeerHello { version, capabilities, device_id, display_name } => {
                Self::PeerHello { version, capabilities, device_id, display_name }
            }
            Frame::Input { seq, ts_us, event } => Self::Input { seq, ts_us, event },
            Frame::Ack { serial } => Self::Ack { serial },
            Frame::PointerEnter { serial, target_screen, entry_edge, norm_pos_milli } => {
                Self::PointerEnter { serial, target_screen, entry_edge, norm_pos_milli }
            }
            Frame::PointerLeave { serial } => Self::PointerLeave { serial },
            Frame::FocusAcquire { serial, target_screen } => Self::FocusAcquire { serial, target_screen },
            Frame::FocusRelease { serial } => Self::FocusRelease { serial },
            Frame::ControlRevoked { channel, serial, reason } => Self::ControlRevoked { channel, serial, reason },
            Frame::Handoff { target_device, target_screen, entry_edge, norm_pos_milli } => {
                Self::Handoff { target_device, target_screen, entry_edge, norm_pos_milli }
            }
            Frame::DisplayGroupUpdate(wire) => Self::DisplayGroupUpdate(DisplayGroup::from(wire)),
            Frame::LayoutSnapshot { rev, author_id, groups } => Self::LayoutSnapshot(WorkspaceLayout {
                rev,
                author_id,
                placements: groups.into_iter().map(GroupPlacement::from).collect(),
            }),
            Frame::LayoutDigest { rev, author_id, sha256 } => Self::LayoutDigest { rev, author_id, sha256 },
            Frame::LayoutRequest => Self::LayoutRequest,
            Frame::MembershipSync { rev, author_id, members } => {
                Self::MembershipSync { rev, author_id, members: members.into_iter().map(GroupMember::from).collect() }
            }
            Frame::ClipboardOffer { rev, owner, byte_len, sha256 } => {
                Self::ClipboardOffer(ClipboardOfferMeta { rev, owner, byte_len, sha256 })
            }
            Frame::ClipboardFetch { rev, owner } => Self::ClipboardFetch { rev, owner },
        })
    }
}
