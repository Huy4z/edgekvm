//! 紧凑二进制帧编解码（纯计算，零 IO）。
//!
//! 协议按用途拆成三个互相隔离的编解码器：
//! - 快通道 [`Frame`]：实时输入与控制、本机屏组、全局排布、成员同步和剪贴板元数据；
//! - 慢通道 [`SlowFrame`]：**文本剪贴板**正文的分片流；
//! - 配对通道 [`PairingFrame`]：只在配对握手中流转，绝不进入输入注入路径。
//!
//! 解码器对任意输入都只返回错误，不允许 panic。快通道保留旧帧的 4 字节帧头
//! `[类型 u8][标志 u8][负载长度 u16]` 与定长编码，因此 `MouseMotion` 仍是 20 字节。

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use thiserror::Error;

mod codec;
pub mod convert;
pub mod fast;
mod fast_decode;
pub mod pairing;
pub mod slow;
pub mod types;

pub use convert::WireConversionError;
pub use fast::{Frame, decode, decode_header, decode_payload};
pub use kvm_core::DEFAULT_CLIPBOARD_MAX_BYTES;
pub use pairing::PairingFrame;
pub use slow::{ClipboardStreamAssembler, ClipboardStreamError, ClipboardText, SlowFrame};
pub use types::{WireDisplayGroup, WireGroupPlacement, WireMember, WireScreen};

pub const PROTOCOL_VERSION: u16 = kvm_core::PEER_PROTOCOL_VERSION;
pub const HEADER_LEN: usize = 4;
pub const ALPN_BUSINESS: &[u8] = b"edgekvm/1";
pub const ALPN_PAIRING: &[u8] = b"edgekvm-pair/1";
pub const MAX_FAST_FRAME_PAYLOAD: usize = 65_535;
pub const MAX_SLOW_CHUNK_LEN: usize = 65_535;

/// 同一监听端口上多路连接的通道角色前缀字节。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum ChannelRole {
    FastControl = 1,
    SlowData = 2,
}

impl ChannelRole {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::FastControl),
            2 => Some(Self::SlowData),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProtoError {
    #[error("need {needed} more bytes")]
    Incomplete { needed: usize },
    #[error("unknown frame type 0x{0:02x}")]
    UnknownType(u8),
    #[error("bad payload length {len} for frame type 0x{ty:02x}")]
    BadLength { ty: u8, len: usize },
    #[error("invalid field value in frame type 0x{0:02x}")]
    InvalidValue(u8),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fast::ty;
    use kvm_event::{InputEvent, ScrollAxis};

    fn samples() -> Vec<Frame> {
        let input = |event| Frame::Input { seq: 0xDEAD_BEEF, ts_us: 1_234_567_890_123, event };
        vec![
            Frame::Hello { version: PROTOCOL_VERSION },
            Frame::Enter { serial: 7 },
            Frame::Leave { serial: u32::MAX },
            Frame::Ack { serial: 0 },
            Frame::Ping { nonce: 42 },
            Frame::Pong { nonce: u64::MAX },
            input(InputEvent::MouseMotion { dx: -5, dy: i16::MAX }),
            input(InputEvent::MouseButton { button: 0x110, pressed: true }),
            input(InputEvent::MouseScroll { axis: ScrollAxis::Horizontal, value: -3 }),
            input(InputEvent::Key { code: 30, pressed: false }),
        ]
    }

    #[test]
    fn roundtrip_all_frames() {
        for f in samples() {
            let bytes = f.to_bytes();
            let (back, used) = decode(&bytes).unwrap();
            assert_eq!(back, f);
            assert_eq!(used, bytes.len());
        }
    }

    #[test]
    fn mouse_motion_is_20_bytes() {
        let f = Frame::Input { seq: 1, ts_us: 2, event: InputEvent::MouseMotion { dx: 1, dy: 1 } };
        assert_eq!(f.to_bytes().len(), 20);
    }

    #[test]
    fn stream_of_frames_decodes_in_order() {
        let mut buf = Vec::new();
        for f in samples() {
            f.encode(&mut buf);
        }
        let mut off = 0;
        let mut out = Vec::new();
        while off < buf.len() {
            let (f, n) = decode(&buf[off..]).unwrap();
            out.push(f);
            off += n;
        }
        assert_eq!(out, samples());
    }

    #[test]
    fn truncated_input_reports_incomplete() {
        let bytes = Frame::Ping { nonce: 1 }.to_bytes();
        for cut in 0..bytes.len() {
            assert!(matches!(decode(&bytes[..cut]), Err(ProtoError::Incomplete { .. })));
        }
    }

    #[test]
    fn rejects_malformed() {
        assert_eq!(decode(&[0x7F, 0, 0, 0]), Err(ProtoError::UnknownType(0x7F)));
        // 长度和类型不匹配
        assert!(matches!(decode(&[ty::ENTER, 0, 0, 2, 0, 0]), Err(ProtoError::BadLength { .. })));
        // 超长负载在读负载前就被拒绝（防止对端声明巨大长度耗尽内存）
        assert!(matches!(decode_header([ty::KEY, 0, 0xFF, 0xFF]), Err(ProtoError::BadLength { .. })));
        // bool 字段只能是 0/1
        let mut k = Frame::Input { seq: 0, ts_us: 0, event: InputEvent::Key { code: 1, pressed: true } }.to_bytes();
        *k.last_mut().unwrap() = 9;
        assert_eq!(decode(&k), Err(ProtoError::InvalidValue(ty::KEY)));
    }

    /// 不变量：任意随机字节都不能让解码器 panic。
    #[test]
    fn random_bytes_never_panic() {
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let types = [
            1u8, 2, 3, 4, 5, 6, 0x10, 0x11, 0x12, 0x13, 0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x29,
            0x2A, 0x2B, 0x2C, 0x2D,
        ];
        for _ in 0..200_000 {
            let len = (next() % 40) as usize;
            let mut buf: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            // 一半样本使用合法类型字节，让测试覆盖到负载解析分支
            if !buf.is_empty() && next().is_multiple_of(2) {
                buf[0] = types[(next() % types.len() as u64) as usize];
                if buf.len() >= 4 {
                    let l = (buf.len() - 4) as u16;
                    buf[2..4].copy_from_slice(&l.to_be_bytes());
                }
            }
            let _ = decode(&buf);
        }
    }
}
