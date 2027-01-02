//! 快通道帧：实时输入与控制、本机屏组、全局排布、成员同步和剪贴板元数据。
//!
//! 线缆格式沿用 4 字节大端帧头 `[类型 u8][标志 u8][负载长度 u16]`；
//! 旧帧的编码保持不变，因此 `MouseMotion` 仍然恰好是 20 字节。

use kvm_core::{ControlChannel, RevokeReason};
use kvm_event::{DeviceId, InputEvent, ScrollAxis};
use kvm_layout::{EdgeSide, ScreenId};

use crate::types::{
    self, FieldError, WireControlChannel, WireDisplayGroup, WireEdgeSide, WireGroupPlacement, WireMember,
    WireRevokeReason,
};
use crate::{HEADER_LEN, MAX_FAST_FRAME_PAYLOAD, ProtoError};

pub use crate::fast_decode::{decode, decode_header, decode_payload};

pub(crate) mod ty {
    pub const HELLO: u8 = 0x01;
    pub const ENTER: u8 = 0x02;
    pub const LEAVE: u8 = 0x03;
    pub const ACK: u8 = 0x04;
    pub const PING: u8 = 0x05;
    pub const PONG: u8 = 0x06;
    pub const MOUSE_MOTION: u8 = 0x10;
    pub const MOUSE_BUTTON: u8 = 0x11;
    pub const MOUSE_SCROLL: u8 = 0x12;
    pub const KEY: u8 = 0x13;
    pub const PEER_HELLO: u8 = 0x20;
    pub const POINTER_ENTER: u8 = 0x21;
    pub const POINTER_LEAVE: u8 = 0x22;
    pub const FOCUS_ACQUIRE: u8 = 0x23;
    pub const FOCUS_RELEASE: u8 = 0x24;
    pub const CONTROL_REVOKED: u8 = 0x25;
    pub const HANDOFF: u8 = 0x26;
    pub const DISPLAY_GROUP_UPDATE: u8 = 0x27;
    pub const LAYOUT_SNAPSHOT: u8 = 0x28;
    pub const LAYOUT_DIGEST: u8 = 0x29;
    pub const LAYOUT_REQUEST: u8 = 0x2A;
    pub const MEMBERSHIP_SYNC: u8 = 0x2B;
    pub const CLIPBOARD_OFFER: u8 = 0x2C;
    pub const CLIPBOARD_FETCH: u8 = 0x2D;
}

/// 快通道上的一帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// 建连后双方各发一次，用于版本协商。
    Hello {
        version: u16,
    },
    /// “我要开始控制你了”。`serial` 用于把 Enter/Ack/Leave 配对，避免旧消息误伤新会话。
    Enter {
        serial: u32,
    },
    /// “控制结束”。任何一方都可以发：控制方表示归还，被控方表示踢出。
    Leave {
        serial: u32,
    },
    Ack {
        serial: u32,
    },
    /// 心跳。`nonce` 原样回传，用于计算往返时延（RTT）。
    Ping {
        nonce: u64,
    },
    Pong {
        nonce: u64,
    },
    /// 输入事件。`seq` 单调递增，`ts_us` 为发送端单调时钟微秒。
    Input {
        seq: u32,
        ts_us: u64,
        event: InputEvent,
    },
    /// 信任设备群内的身份与能力握手。
    PeerHello {
        version: u16,
        capabilities: u64,
        device_id: DeviceId,
        display_name: String,
    },
    /// 请求把鼠标所在屏切到目标屏幕。
    PointerEnter {
        serial: u32,
        target_screen: ScreenId,
        entry_edge: EdgeSide,
        norm_pos_milli: u16,
    },
    /// 归还鼠标所在屏租约。
    PointerLeave {
        serial: u32,
    },
    /// 请求取得焦点屏幕的键盘输入。
    FocusAcquire {
        serial: u32,
        target_screen: ScreenId,
    },
    /// 释放焦点屏幕的键盘输入。
    FocusRelease {
        serial: u32,
    },
    /// 通知对端某条控制租约已被收回。
    ControlRevoked {
        channel: ControlChannel,
        serial: u32,
        reason: RevokeReason,
    },
    /// 经过中间设备时返回的一跳移交指示。
    Handoff {
        target_device: DeviceId,
        target_screen: ScreenId,
        entry_edge: EdgeSide,
        norm_pos_milli: u16,
    },
    /// 设备权威发布自己的本机屏组。
    DisplayGroupUpdate(WireDisplayGroup),
    /// 带递增版本号和作者的全局排布整份快照。
    LayoutSnapshot {
        rev: u64,
        author_id: DeviceId,
        groups: Vec<WireGroupPlacement>,
    },
    /// 全局排布摘要，用于建连后的版本摘要比对。
    LayoutDigest {
        rev: u64,
        author_id: DeviceId,
        sha256: [u8; 32],
    },
    /// 请求对端发送完整全局排布快照。
    LayoutRequest,
    /// 信任设备群成员同步（含撤销墓碑）。
    MembershipSync {
        rev: u64,
        author_id: DeviceId,
        members: Vec<WireMember>,
    },
    /// 文本剪贴板元数据广播（不含正文）。
    ClipboardOffer {
        rev: u64,
        owner: DeviceId,
        byte_len: u32,
        sha256: [u8; 32],
    },
    /// 按需拉取文本剪贴板正文的请求。
    ClipboardFetch {
        rev: u64,
        owner: DeviceId,
    },
}

fn rollback_err(out: &mut Vec<u8>, start: usize, t: u8, err: FieldError) -> ProtoError {
    let len = out.len().saturating_sub(start + HEADER_LEN);
    out.truncate(start);
    match err {
        FieldError::BadLength => ProtoError::BadLength { ty: t, len },
        FieldError::InvalidValue => ProtoError::InvalidValue(t),
    }
}

fn append_string(out: &mut Vec<u8>, value: &str, t: u8, start: usize) -> Result<(), ProtoError> {
    match types::put_string(out, value) {
        Ok(()) => Ok(()),
        Err(e) => Err(rollback_err(out, start, t, e)),
    }
}

fn append_count(out: &mut Vec<u8>, count: usize, t: u8, start: usize) -> Result<(), ProtoError> {
    match types::put_count(out, count) {
        Ok(()) => Ok(()),
        Err(e) => Err(rollback_err(out, start, t, e)),
    }
}

impl Frame {
    /// 尝试编码追加到 `out`；无法放入快通道载荷上限时回滚并返回错误。
    pub fn try_encode(&self, out: &mut Vec<u8>) -> Result<(), ProtoError> {
        let start = out.len();
        out.extend_from_slice(&[0u8; HEADER_LEN]);
        let t = match self {
            Frame::Hello { version } => {
                types::put_u16(out, *version);
                ty::HELLO
            }
            Frame::Enter { serial } => {
                types::put_u32(out, *serial);
                ty::ENTER
            }
            Frame::Leave { serial } => {
                types::put_u32(out, *serial);
                ty::LEAVE
            }
            Frame::Ack { serial } => {
                types::put_u32(out, *serial);
                ty::ACK
            }
            Frame::Ping { nonce } => {
                types::put_u64(out, *nonce);
                ty::PING
            }
            Frame::Pong { nonce } => {
                types::put_u64(out, *nonce);
                ty::PONG
            }
            Frame::Input { seq, ts_us, event } => {
                types::put_u32(out, *seq);
                types::put_u64(out, *ts_us);
                match event {
                    InputEvent::MouseMotion { dx, dy } => {
                        out.extend_from_slice(&dx.to_be_bytes());
                        out.extend_from_slice(&dy.to_be_bytes());
                        ty::MOUSE_MOTION
                    }
                    InputEvent::MouseButton { button, pressed } => {
                        types::put_u16(out, *button);
                        types::put_bool(out, *pressed);
                        ty::MOUSE_BUTTON
                    }
                    InputEvent::MouseScroll { axis, value } => {
                        out.push(match axis {
                            ScrollAxis::Vertical => 0,
                            ScrollAxis::Horizontal => 1,
                        });
                        out.extend_from_slice(&value.to_be_bytes());
                        ty::MOUSE_SCROLL
                    }
                    InputEvent::Key { code, pressed } => {
                        types::put_u16(out, *code);
                        types::put_bool(out, *pressed);
                        ty::KEY
                    }
                }
            }
            Frame::PeerHello { version, capabilities, device_id, display_name } => {
                let t = ty::PEER_HELLO;
                types::put_u16(out, *version);
                types::put_u64(out, *capabilities);
                types::put_bytes32(out, &device_id.0);
                append_string(out, display_name, t, start)?;
                t
            }
            Frame::PointerEnter { serial, target_screen, entry_edge, norm_pos_milli } => {
                let t = ty::POINTER_ENTER;
                types::put_u32(out, *serial);
                append_string(out, target_screen.as_str(), t, start)?;
                out.push(WireEdgeSide::from(*entry_edge).to_wire());
                types::put_u16(out, *norm_pos_milli);
                t
            }
            Frame::PointerLeave { serial } => {
                types::put_u32(out, *serial);
                ty::POINTER_LEAVE
            }
            Frame::FocusAcquire { serial, target_screen } => {
                let t = ty::FOCUS_ACQUIRE;
                types::put_u32(out, *serial);
                append_string(out, target_screen.as_str(), t, start)?;
                t
            }
            Frame::FocusRelease { serial } => {
                types::put_u32(out, *serial);
                ty::FOCUS_RELEASE
            }
            Frame::ControlRevoked { channel, serial, reason } => {
                out.push(WireControlChannel::from(*channel).to_wire());
                types::put_u32(out, *serial);
                out.push(WireRevokeReason::from(*reason).to_wire());
                ty::CONTROL_REVOKED
            }
            Frame::Handoff { target_device, target_screen, entry_edge, norm_pos_milli } => {
                let t = ty::HANDOFF;
                types::put_bytes32(out, &target_device.0);
                append_string(out, target_screen.as_str(), t, start)?;
                out.push(WireEdgeSide::from(*entry_edge).to_wire());
                types::put_u16(out, *norm_pos_milli);
                t
            }
            Frame::DisplayGroupUpdate(group) => {
                let t = ty::DISPLAY_GROUP_UPDATE;
                if let Err(e) = group.encode(out) {
                    return Err(rollback_err(out, start, t, e));
                }
                t
            }
            Frame::LayoutSnapshot { rev, author_id, groups } => {
                let t = ty::LAYOUT_SNAPSHOT;
                types::put_u64(out, *rev);
                types::put_bytes32(out, &author_id.0);
                append_count(out, groups.len(), t, start)?;
                for group in groups {
                    group.encode(out);
                }
                t
            }
            Frame::LayoutDigest { rev, author_id, sha256 } => {
                types::put_u64(out, *rev);
                types::put_bytes32(out, &author_id.0);
                types::put_bytes32(out, sha256);
                ty::LAYOUT_DIGEST
            }
            Frame::LayoutRequest => ty::LAYOUT_REQUEST,
            Frame::MembershipSync { rev, author_id, members } => {
                let t = ty::MEMBERSHIP_SYNC;
                types::put_u64(out, *rev);
                types::put_bytes32(out, &author_id.0);
                append_count(out, members.len(), t, start)?;
                for member in members {
                    if let Err(e) = member.encode(out) {
                        return Err(rollback_err(out, start, t, e));
                    }
                }
                t
            }
            Frame::ClipboardOffer { rev, owner, byte_len, sha256 } => {
                types::put_u64(out, *rev);
                types::put_bytes32(out, &owner.0);
                types::put_u32(out, *byte_len);
                types::put_bytes32(out, sha256);
                ty::CLIPBOARD_OFFER
            }
            Frame::ClipboardFetch { rev, owner } => {
                types::put_u64(out, *rev);
                types::put_bytes32(out, &owner.0);
                ty::CLIPBOARD_FETCH
            }
        };
        let len = out.len() - start - HEADER_LEN;
        if len > MAX_FAST_FRAME_PAYLOAD {
            out.truncate(start);
            return Err(ProtoError::BadLength { ty: t, len });
        }
        out[start] = t;
        out[start + 1] = 0;
        out[start + 2..start + 4].copy_from_slice(&(len as u16).to_be_bytes());
        Ok(())
    }

    /// 编码追加到 `out`；超出上限的帧不会写入任何字节。
    pub fn encode(&self, out: &mut Vec<u8>) {
        let _ = self.try_encode(out);
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + 32);
        if self.try_encode(&mut out).is_err() {
            out.clear();
        }
        out
    }
}
