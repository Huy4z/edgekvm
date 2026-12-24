//! 快通道帧解析：帧头校验与负载分派。

use kvm_event::{InputEvent, ScrollAxis};

use crate::fast::{Frame, ty};
use crate::types::{
    ControlChannel, DeviceId, EdgeSide, FieldError, RevokeReason, ScreenId, WireDisplayGroup, WireGroupPlacement,
    WireMember, parse,
};
use crate::{HEADER_LEN, MAX_FAST_FRAME_PAYLOAD, ProtoError};

fn max_payload_for_type(t: u8) -> Option<usize> {
    Some(match t {
        ty::HELLO => 2,
        ty::ENTER | ty::LEAVE | ty::ACK => 4,
        ty::PING | ty::PONG => 8,
        ty::MOUSE_MOTION => 16,
        ty::MOUSE_BUTTON | ty::MOUSE_SCROLL | ty::KEY => 15,
        ty::POINTER_LEAVE | ty::FOCUS_RELEASE => 4,
        ty::CONTROL_REVOKED => 6,
        ty::LAYOUT_DIGEST => 8 + 32 + 32,
        ty::LAYOUT_REQUEST => 0,
        ty::CLIPBOARD_OFFER => 8 + 32 + 4 + 32,
        ty::CLIPBOARD_FETCH => 8 + 32,
        ty::PEER_HELLO
        | ty::POINTER_ENTER
        | ty::FOCUS_ACQUIRE
        | ty::HANDOFF
        | ty::DISPLAY_GROUP_UPDATE
        | ty::LAYOUT_SNAPSHOT
        | ty::MEMBERSHIP_SYNC => MAX_FAST_FRAME_PAYLOAD,
        _ => return None,
    })
}

/// 解析快通道帧头，返回 `(类型, 负载长度)`。
pub fn decode_header(h: [u8; HEADER_LEN]) -> Result<(u8, usize), ProtoError> {
    let t = h[0];
    let len = u16::from_be_bytes([h[2], h[3]]) as usize;
    if len > MAX_FAST_FRAME_PAYLOAD {
        return Err(ProtoError::BadLength { ty: t, len });
    }
    if let Some(max) = max_payload_for_type(t)
        && len > max
    {
        return Err(ProtoError::BadLength { ty: t, len });
    }
    Ok((t, len))
}

/// 从缓冲区头部解码一帧，返回帧和消耗的字节数。
pub fn decode(buf: &[u8]) -> Result<(Frame, usize), ProtoError> {
    if buf.len() < HEADER_LEN {
        return Err(ProtoError::Incomplete { needed: HEADER_LEN - buf.len() });
    }
    let (t, len) = decode_header([buf[0], buf[1], buf[2], buf[3]])?;
    let total = HEADER_LEN + len;
    if buf.len() < total {
        return Err(ProtoError::Incomplete { needed: total - buf.len() });
    }
    let frame = decode_payload(t, &buf[HEADER_LEN..total])?;
    Ok((frame, total))
}

/// 按类型解码快通道负载。负载长度必须与类型严格匹配。
pub fn decode_payload(t: u8, p: &[u8]) -> Result<Frame, ProtoError> {
    match t {
        ty::HELLO => parse(t, p, |r| Ok(Frame::Hello { version: r.u16()? })),
        ty::ENTER => parse(t, p, |r| Ok(Frame::Enter { serial: r.u32()? })),
        ty::LEAVE => parse(t, p, |r| Ok(Frame::Leave { serial: r.u32()? })),
        ty::ACK => parse(t, p, |r| Ok(Frame::Ack { serial: r.u32()? })),
        ty::PING => parse(t, p, |r| Ok(Frame::Ping { nonce: r.u64()? })),
        ty::PONG => parse(t, p, |r| Ok(Frame::Pong { nonce: r.u64()? })),
        ty::MOUSE_MOTION | ty::MOUSE_BUTTON | ty::MOUSE_SCROLL | ty::KEY => parse(t, p, |r| {
            let seq = r.u32()?;
            let ts_us = r.u64()?;
            let event = match t {
                ty::MOUSE_MOTION => InputEvent::MouseMotion { dx: r.i16()?, dy: r.i16()? },
                ty::MOUSE_BUTTON => InputEvent::MouseButton { button: r.u16()?, pressed: r.bool()? },
                ty::MOUSE_SCROLL => {
                    let axis = match r.u8()? {
                        0 => ScrollAxis::Vertical,
                        1 => ScrollAxis::Horizontal,
                        _ => return Err(FieldError::InvalidValue),
                    };
                    InputEvent::MouseScroll { axis, value: r.i16()? }
                }
                _ => InputEvent::Key { code: r.u16()?, pressed: r.bool()? },
            };
            Ok(Frame::Input { seq, ts_us, event })
        }),
        ty::PEER_HELLO => parse(t, p, |r| {
            Ok(Frame::PeerHello {
                version: r.u16()?,
                capabilities: r.u64()?,
                device_id: DeviceId(r.bytes32()?),
                display_name: r.string()?,
            })
        }),
        ty::POINTER_ENTER => parse(t, p, |r| {
            Ok(Frame::PointerEnter {
                serial: r.u32()?,
                target_screen: ScreenId(r.string()?),
                entry_edge: EdgeSide::from_wire(r.u8()?)?,
                norm_pos_milli: r.u16()?,
            })
        }),
        ty::POINTER_LEAVE => parse(t, p, |r| Ok(Frame::PointerLeave { serial: r.u32()? })),
        ty::FOCUS_ACQUIRE => {
            parse(t, p, |r| Ok(Frame::FocusAcquire { serial: r.u32()?, target_screen: ScreenId(r.string()?) }))
        }
        ty::FOCUS_RELEASE => parse(t, p, |r| Ok(Frame::FocusRelease { serial: r.u32()? })),
        ty::CONTROL_REVOKED => parse(t, p, |r| {
            Ok(Frame::ControlRevoked {
                channel: ControlChannel::from_wire(r.u8()?)?,
                serial: r.u32()?,
                reason: RevokeReason::from_wire(r.u8()?)?,
            })
        }),
        ty::HANDOFF => parse(t, p, |r| {
            Ok(Frame::Handoff {
                target_device: DeviceId(r.bytes32()?),
                target_screen: ScreenId(r.string()?),
                entry_edge: EdgeSide::from_wire(r.u8()?)?,
                norm_pos_milli: r.u16()?,
            })
        }),
        ty::DISPLAY_GROUP_UPDATE => parse(t, p, |r| Ok(Frame::DisplayGroupUpdate(WireDisplayGroup::decode(r)?))),
        ty::LAYOUT_SNAPSHOT => parse(t, p, |r| {
            let rev = r.u64()?;
            let author_id = DeviceId(r.bytes32()?);
            let count = r.count()?;
            let mut groups = Vec::with_capacity(count.min(256));
            for _ in 0..count {
                groups.push(WireGroupPlacement::decode(r)?);
            }
            Ok(Frame::LayoutSnapshot { rev, author_id, groups })
        }),
        ty::LAYOUT_DIGEST => parse(t, p, |r| {
            Ok(Frame::LayoutDigest { rev: r.u64()?, author_id: DeviceId(r.bytes32()?), sha256: r.bytes32()? })
        }),
        ty::LAYOUT_REQUEST => parse(t, p, |_| Ok(Frame::LayoutRequest)),
        ty::MEMBERSHIP_SYNC => parse(t, p, |r| {
            let rev = r.u64()?;
            let author_id = DeviceId(r.bytes32()?);
            let count = r.count()?;
            let mut members = Vec::with_capacity(count.min(64));
            for _ in 0..count {
                members.push(WireMember::decode(r)?);
            }
            Ok(Frame::MembershipSync { rev, author_id, members })
        }),
        ty::CLIPBOARD_OFFER => parse(t, p, |r| {
            Ok(Frame::ClipboardOffer {
                rev: r.u64()?,
                owner: DeviceId(r.bytes32()?),
                byte_len: r.u32()?,
                sha256: r.bytes32()?,
            })
        }),
        ty::CLIPBOARD_FETCH => {
            parse(t, p, |r| Ok(Frame::ClipboardFetch { rev: r.u64()?, owner: DeviceId(r.bytes32()?) }))
        }
        other => Err(ProtoError::UnknownType(other)),
    }
}
