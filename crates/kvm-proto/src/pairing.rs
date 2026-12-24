//! 配对通道帧：只在配对握手中流转，与业务快慢通道完全隔离。
//!
//! 配对通道使用独立的应用层协议标识与独立的类型编号，因此配对消息无法被
//! 快通道解码器解析，也不可能流入键鼠输入注入逻辑。

use crate::types::{self, DeviceId, FieldError, OsKind, WireMember, parse};
use crate::{MAX_FAST_FRAME_PAYLOAD, ProtoError};

pub const PAIRING_HEADER_LEN: usize = 4;

mod ty {
    pub const PAIRING_HELLO: u8 = 0x41;
    pub const PAIRING_CONFIRM: u8 = 0x42;
    pub const PAIRING_COMPLETE: u8 = 0x43;
}

/// 配对通道上的一帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingFrame {
    PairingHello { device_id: DeviceId, display_name: String, os_kind: OsKind, tcp_port: u16 },
    PairingConfirm { accepted: bool },
    PairingComplete { accepted: bool, members: Vec<WireMember> },
}

fn rollback_err(out: &mut Vec<u8>, start: usize, t: u8, err: FieldError) -> ProtoError {
    let len = out.len().saturating_sub(start + PAIRING_HEADER_LEN);
    out.truncate(start);
    match err {
        FieldError::BadLength => ProtoError::BadLength { ty: t, len },
        FieldError::InvalidValue => ProtoError::InvalidValue(t),
    }
}

impl PairingFrame {
    pub fn try_encode(&self, out: &mut Vec<u8>) -> Result<(), ProtoError> {
        let start = out.len();
        out.extend_from_slice(&[0u8; PAIRING_HEADER_LEN]);
        let t = match self {
            PairingFrame::PairingHello { device_id, display_name, os_kind, tcp_port } => {
                let t = ty::PAIRING_HELLO;
                types::put_bytes32(out, &device_id.0);
                if let Err(e) = types::put_string(out, display_name) {
                    return Err(rollback_err(out, start, t, e));
                }
                out.push(os_kind.to_wire());
                types::put_u16(out, *tcp_port);
                t
            }
            PairingFrame::PairingConfirm { accepted } => {
                types::put_bool(out, *accepted);
                ty::PAIRING_CONFIRM
            }
            PairingFrame::PairingComplete { accepted, members } => {
                let t = ty::PAIRING_COMPLETE;
                types::put_bool(out, *accepted);
                if let Err(e) = types::put_count(out, members.len()) {
                    return Err(rollback_err(out, start, t, e));
                }
                for member in members {
                    if let Err(e) = member.encode(out) {
                        return Err(rollback_err(out, start, t, e));
                    }
                }
                t
            }
        };
        let len = out.len() - start - PAIRING_HEADER_LEN;
        if len > MAX_FAST_FRAME_PAYLOAD {
            out.truncate(start);
            return Err(ProtoError::BadLength { ty: t, len });
        }
        out[start] = t;
        out[start + 1] = 0;
        out[start + 2..start + 4].copy_from_slice(&(len as u16).to_be_bytes());
        Ok(())
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        let _ = self.try_encode(out);
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(PAIRING_HEADER_LEN + 32);
        if self.try_encode(&mut out).is_err() {
            out.clear();
        }
        out
    }

    pub fn decode(buf: &[u8]) -> Result<(Self, usize), ProtoError> {
        decode(buf)
    }
}

fn max_payload_for_type(t: u8) -> Option<usize> {
    Some(match t {
        ty::PAIRING_HELLO => MAX_FAST_FRAME_PAYLOAD,
        ty::PAIRING_CONFIRM => 1,
        ty::PAIRING_COMPLETE => MAX_FAST_FRAME_PAYLOAD,
        _ => return None,
    })
}

/// 解析配对通道帧头，返回 `(类型, 负载长度)`。
pub fn decode_header(h: [u8; PAIRING_HEADER_LEN]) -> Result<(u8, usize), ProtoError> {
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

/// 从缓冲区头部解码一帧配对消息。
pub fn decode(buf: &[u8]) -> Result<(PairingFrame, usize), ProtoError> {
    if buf.len() < PAIRING_HEADER_LEN {
        return Err(ProtoError::Incomplete { needed: PAIRING_HEADER_LEN - buf.len() });
    }
    let (t, len) = decode_header([buf[0], buf[1], buf[2], buf[3]])?;
    let total = PAIRING_HEADER_LEN + len;
    if buf.len() < total {
        return Err(ProtoError::Incomplete { needed: total - buf.len() });
    }
    let frame = decode_payload(t, &buf[PAIRING_HEADER_LEN..total])?;
    Ok((frame, total))
}

/// 按类型解码配对通道负载。
pub fn decode_payload(t: u8, p: &[u8]) -> Result<PairingFrame, ProtoError> {
    match t {
        ty::PAIRING_HELLO => parse(t, p, |r| {
            Ok(PairingFrame::PairingHello {
                device_id: DeviceId(r.bytes32()?),
                display_name: r.string()?,
                os_kind: OsKind::from_wire(r.u8()?)?,
                tcp_port: r.u16()?,
            })
        }),
        ty::PAIRING_CONFIRM => parse(t, p, |r| Ok(PairingFrame::PairingConfirm { accepted: r.bool()? })),
        ty::PAIRING_COMPLETE => parse(t, p, |r| {
            let accepted = r.bool()?;
            let count = r.count()?;
            let mut members = Vec::with_capacity(count.min(64));
            for _ in 0..count {
                members.push(WireMember::decode(r)?);
            }
            Ok(PairingFrame::PairingComplete { accepted, members })
        }),
        other => Err(ProtoError::UnknownType(other)),
    }
}
