//! 紧凑二进制帧编解码（纯计算，零 IO）。
//!
//! 帧格式：4 字节大端帧头 `[类型 u8][标志 u8][负载长度 u16]` + 定长负载。
//! 所有整数一律大端。解码器对任何输入都不允许 panic，只会返回错误。

use kvm_event::{InputEvent, ScrollAxis};
use thiserror::Error;

pub const PROTOCOL_VERSION: u16 = 1;
pub const HEADER_LEN: usize = 4;
/// 当前最长的负载（MouseButton/Key：4+8+2+1=15）。留余量给未来扩展，超出即判定非法。
pub const MAX_PAYLOAD: usize = 64;

mod ty {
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
}

/// 线缆上的一帧。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frame {
    /// 建连后双方各发一次，用于版本协商。
    Hello { version: u16 },
    /// “我要开始控制你了”。`serial` 用于把 Enter/Ack/Leave 配对，避免旧消息误伤新会话。
    Enter { serial: u32 },
    /// “控制结束”。任何一方都可以发：控制方表示归还，被控方表示踢出。
    Leave { serial: u32 },
    Ack { serial: u32 },
    /// 心跳。`nonce` 原样回传，用于计算往返时延（RTT）。
    Ping { nonce: u64 },
    Pong { nonce: u64 },
    /// 输入事件。`seq` 单调递增（QUIC 数据报乱序时用来丢旧包），`ts_us` 为发送端单调时钟微秒。
    Input { seq: u32, ts_us: u64, event: InputEvent },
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

impl Frame {
    /// 编码追加到 `out`。
    pub fn encode(&self, out: &mut Vec<u8>) {
        let start = out.len();
        out.extend_from_slice(&[0, 0, 0, 0]);
        let t = match *self {
            Frame::Hello { version } => {
                out.extend_from_slice(&version.to_be_bytes());
                ty::HELLO
            }
            Frame::Enter { serial } => put_u32(out, serial, ty::ENTER),
            Frame::Leave { serial } => put_u32(out, serial, ty::LEAVE),
            Frame::Ack { serial } => put_u32(out, serial, ty::ACK),
            Frame::Ping { nonce } => {
                out.extend_from_slice(&nonce.to_be_bytes());
                ty::PING
            }
            Frame::Pong { nonce } => {
                out.extend_from_slice(&nonce.to_be_bytes());
                ty::PONG
            }
            Frame::Input { seq, ts_us, event } => {
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&ts_us.to_be_bytes());
                match event {
                    InputEvent::MouseMotion { dx, dy } => {
                        out.extend_from_slice(&dx.to_be_bytes());
                        out.extend_from_slice(&dy.to_be_bytes());
                        ty::MOUSE_MOTION
                    }
                    InputEvent::MouseButton { button, pressed } => {
                        out.extend_from_slice(&button.to_be_bytes());
                        out.push(pressed as u8);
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
                        out.extend_from_slice(&code.to_be_bytes());
                        out.push(pressed as u8);
                        ty::KEY
                    }
                }
            }
        };
        let len = (out.len() - start - HEADER_LEN) as u16;
        out[start] = t;
        out[start + 1] = 0; // 标志位：保留
        out[start + 2..start + 4].copy_from_slice(&len.to_be_bytes());
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(HEADER_LEN + 16);
        self.encode(&mut v);
        v
    }
}

fn put_u32(out: &mut Vec<u8>, v: u32, t: u8) -> u8 {
    out.extend_from_slice(&v.to_be_bytes());
    t
}

/// 解析帧头，返回 `(类型, 负载长度)`。流式读取时先读 4 字节调用它，再按长度读负载。
pub fn decode_header(h: [u8; HEADER_LEN]) -> Result<(u8, usize), ProtoError> {
    let t = h[0];
    let len = u16::from_be_bytes([h[2], h[3]]) as usize;
    if len > MAX_PAYLOAD {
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

/// 按类型解码负载。负载长度必须与类型严格匹配。
pub fn decode_payload(t: u8, p: &[u8]) -> Result<Frame, ProtoError> {
    let expect = |n: usize| {
        if p.len() == n { Ok(()) } else { Err(ProtoError::BadLength { ty: t, len: p.len() }) }
    };
    let u16_at = |i: usize| u16::from_be_bytes([p[i], p[i + 1]]);
    let u32_at = |i: usize| u32::from_be_bytes(p[i..i + 4].try_into().unwrap());
    let u64_at = |i: usize| u64::from_be_bytes(p[i..i + 8].try_into().unwrap());
    let bool_at = |i: usize| match p[i] {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(ProtoError::InvalidValue(t)),
    };

    Ok(match t {
        ty::HELLO => {
            expect(2)?;
            Frame::Hello { version: u16_at(0) }
        }
        ty::ENTER | ty::LEAVE | ty::ACK => {
            expect(4)?;
            let serial = u32_at(0);
            match t {
                ty::ENTER => Frame::Enter { serial },
                ty::LEAVE => Frame::Leave { serial },
                _ => Frame::Ack { serial },
            }
        }
        ty::PING | ty::PONG => {
            expect(8)?;
            let nonce = u64_at(0);
            if t == ty::PING { Frame::Ping { nonce } } else { Frame::Pong { nonce } }
        }
        ty::MOUSE_MOTION | ty::MOUSE_BUTTON | ty::MOUSE_SCROLL | ty::KEY => {
            let body = match t {
                ty::MOUSE_MOTION => 4,
                ty::MOUSE_SCROLL => 3,
                _ => 3,
            };
            expect(12 + body)?;
            let seq = u32_at(0);
            let ts_us = u64_at(4);
            let event = match t {
                ty::MOUSE_MOTION => InputEvent::MouseMotion { dx: u16_at(12) as i16, dy: u16_at(14) as i16 },
                ty::MOUSE_BUTTON => InputEvent::MouseButton { button: u16_at(12), pressed: bool_at(14)? },
                ty::MOUSE_SCROLL => InputEvent::MouseScroll {
                    axis: match p[12] {
                        0 => ScrollAxis::Vertical,
                        1 => ScrollAxis::Horizontal,
                        _ => return Err(ProtoError::InvalidValue(t)),
                    },
                    value: u16_at(13) as i16,
                },
                _ => InputEvent::Key { code: u16_at(12), pressed: bool_at(14)? },
            };
            Frame::Input { seq, ts_us, event }
        }
        other => return Err(ProtoError::UnknownType(other)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
        for _ in 0..200_000 {
            let len = (next() % 40) as usize;
            let mut buf: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            // 一半样本使用合法类型字节，让测试覆盖到负载解析分支
            if !buf.is_empty() && next() % 2 == 0 {
                let types = [1u8, 2, 3, 4, 5, 6, 0x10, 0x11, 0x12, 0x13];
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
