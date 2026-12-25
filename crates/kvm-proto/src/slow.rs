//! 慢通道帧：文本剪贴板正文的分片流，与快通道完全隔离。
//!
//! 慢通道使用 6 字节大端帧头 `[类型 u8][标志 u8][负载长度 u32]`，因此单个
//! `DataChunk` 可以承载 `MAX_SLOW_CHUNK_LEN` 字节正文，而不会挤占快通道队列。

use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::types::{self, ClipboardRejectReason, DeviceId, parse};
use crate::{DEFAULT_CLIPBOARD_MAX_BYTES, MAX_SLOW_CHUNK_LEN, ProtoError};

pub const SLOW_HEADER_LEN: usize = 6;
const MAX_SLOW_PAYLOAD: usize = 12 + MAX_SLOW_CHUNK_LEN;

mod ty {
    pub const DATA_START: u8 = 0x31;
    pub const DATA_CHUNK: u8 = 0x32;
    pub const DATA_END: u8 = 0x33;
    pub const DATA_REJECT: u8 = 0x34;
}

/// 慢通道上的一帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlowFrame {
    DataStart { rev: u64, owner: DeviceId, total_len: u32, sha256: [u8; 32] },
    DataChunk { rev: u64, seq: u32, data: Vec<u8> },
    DataEnd { rev: u64 },
    DataReject { rev: u64, reason: ClipboardRejectReason },
}

impl SlowFrame {
    pub fn try_encode(&self, out: &mut Vec<u8>) -> Result<(), ProtoError> {
        let start = out.len();
        out.extend_from_slice(&[0u8; SLOW_HEADER_LEN]);
        let t = match self {
            SlowFrame::DataStart { rev, owner, total_len, sha256 } => {
                types::put_u64(out, *rev);
                types::put_bytes32(out, &owner.0);
                types::put_u32(out, *total_len);
                types::put_bytes32(out, sha256);
                ty::DATA_START
            }
            SlowFrame::DataChunk { rev, seq, data } => {
                if data.len() > MAX_SLOW_CHUNK_LEN {
                    out.truncate(start);
                    return Err(ProtoError::BadLength { ty: ty::DATA_CHUNK, len: data.len() });
                }
                types::put_u64(out, *rev);
                types::put_u32(out, *seq);
                out.extend_from_slice(data);
                ty::DATA_CHUNK
            }
            SlowFrame::DataEnd { rev } => {
                types::put_u64(out, *rev);
                ty::DATA_END
            }
            SlowFrame::DataReject { rev, reason } => {
                types::put_u64(out, *rev);
                out.push(reason.to_wire());
                ty::DATA_REJECT
            }
        };
        let len = out.len() - start - SLOW_HEADER_LEN;
        out[start] = t;
        out[start + 1] = 0;
        out[start + 2..start + SLOW_HEADER_LEN].copy_from_slice(&(len as u32).to_be_bytes());
        Ok(())
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        let _ = self.try_encode(out);
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SLOW_HEADER_LEN + 32);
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
        ty::DATA_START => 8 + 32 + 4 + 32,
        ty::DATA_CHUNK => 8 + 4 + MAX_SLOW_CHUNK_LEN,
        ty::DATA_END => 8,
        ty::DATA_REJECT => 8 + 1,
        _ => return None,
    })
}

/// 解析慢通道帧头，返回 `(类型, 负载长度)`。
pub fn decode_header(h: [u8; SLOW_HEADER_LEN]) -> Result<(u8, usize), ProtoError> {
    let t = h[0];
    let len = u32::from_be_bytes([h[2], h[3], h[4], h[5]]) as usize;
    if len > MAX_SLOW_PAYLOAD {
        return Err(ProtoError::BadLength { ty: t, len });
    }
    if let Some(max) = max_payload_for_type(t)
        && len > max
    {
        return Err(ProtoError::BadLength { ty: t, len });
    }
    Ok((t, len))
}

/// 从缓冲区头部解码一帧慢通道消息。
pub fn decode(buf: &[u8]) -> Result<(SlowFrame, usize), ProtoError> {
    if buf.len() < SLOW_HEADER_LEN {
        return Err(ProtoError::Incomplete { needed: SLOW_HEADER_LEN - buf.len() });
    }
    let header = [buf[0], buf[1], buf[2], buf[3], buf[4], buf[5]];
    let (t, len) = decode_header(header)?;
    let total = SLOW_HEADER_LEN + len;
    if buf.len() < total {
        return Err(ProtoError::Incomplete { needed: total - buf.len() });
    }
    let frame = decode_payload(t, &buf[SLOW_HEADER_LEN..total])?;
    Ok((frame, total))
}

/// 按类型解码慢通道负载。
pub fn decode_payload(t: u8, p: &[u8]) -> Result<SlowFrame, ProtoError> {
    match t {
        ty::DATA_START => parse(t, p, |r| {
            Ok(SlowFrame::DataStart {
                rev: r.u64()?,
                owner: DeviceId(r.bytes32()?),
                total_len: r.u32()?,
                sha256: r.bytes32()?,
            })
        }),
        ty::DATA_CHUNK => {
            if p.len() < 12 || p.len() - 12 > MAX_SLOW_CHUNK_LEN {
                return Err(ProtoError::BadLength { ty: t, len: p.len() });
            }
            parse(t, p, |r| {
                let rev = r.u64()?;
                let seq = r.u32()?;
                let data = r.take(r.remaining())?.to_vec();
                Ok(SlowFrame::DataChunk { rev, seq, data })
            })
        }
        ty::DATA_END => parse(t, p, |r| Ok(SlowFrame::DataEnd { rev: r.u64()? })),
        ty::DATA_REJECT => parse(t, p, |r| {
            Ok(SlowFrame::DataReject { rev: r.u64()?, reason: ClipboardRejectReason::from_wire(r.u8()?)? })
        }),
        other => Err(ProtoError::UnknownType(other)),
    }
}

/// 组装完成且有完整校验结果的文本剪贴板正文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardText {
    pub rev: u64,
    pub owner: DeviceId,
    pub sha256: [u8; 32],
    pub text: String,
}

/// 组装文本剪贴板流时的拒绝或校验错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ClipboardStreamError {
    #[error("clipboard stream rejected: {0:?}")]
    Rejected(ClipboardRejectReason),
    #[error("chunk sequence is out of order or duplicate")]
    OutOfOrder,
    #[error("unexpected clipboard stream frame")]
    UnexpectedFrame,
    #[error("stream payload exceeds declared total length")]
    ExceedsDeclaredLength,
    #[error("stream ended before declared total length")]
    Truncated,
    #[error("clipboard text is not valid UTF-8")]
    InvalidUtf8,
    #[error("clipboard sha256 mismatch")]
    ChecksumMismatch,
}

#[derive(Debug)]
struct ActiveStream {
    rev: u64,
    owner: DeviceId,
    total_len: u32,
    sha256: [u8; 32],
    buf: Vec<u8>,
    next_seq: u32,
}

/// 文本剪贴板慢通道流式组装器（纯逻辑）。
#[derive(Debug)]
pub struct ClipboardStreamAssembler {
    max_bytes: usize,
    active: Option<ActiveStream>,
}

impl Default for ClipboardStreamAssembler {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardStreamAssembler {
    pub fn new() -> Self {
        Self::with_max_bytes(DEFAULT_CLIPBOARD_MAX_BYTES)
    }

    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self { max_bytes, active: None }
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn buffered_len(&self) -> usize {
        self.active.as_ref().map_or(0, |active| active.buf.len())
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub fn clear(&mut self) {
        self.active = None;
    }

    /// 送入一帧慢通道消息；`Ok(None)` 表示仍在接收，`Ok(Some(_))` 表示校验完成。
    pub fn push(&mut self, frame: SlowFrame) -> Result<Option<ClipboardText>, ClipboardStreamError> {
        match frame {
            SlowFrame::DataStart { rev, owner, total_len, sha256 } => {
                if total_len as usize > self.max_bytes {
                    self.clear();
                    return Err(ClipboardStreamError::Rejected(ClipboardRejectReason::TooLarge));
                }
                let capacity = (total_len as usize).min(64 * 1024);
                self.active = Some(ActiveStream {
                    rev,
                    owner,
                    total_len,
                    sha256,
                    buf: Vec::with_capacity(capacity),
                    next_seq: 0,
                });
                Ok(None)
            }
            SlowFrame::DataChunk { rev, seq, data } => {
                let mut error = None;
                {
                    let Some(active) = self.active.as_mut() else {
                        return Err(ClipboardStreamError::UnexpectedFrame);
                    };
                    if active.rev != rev || seq != active.next_seq {
                        error = Some(ClipboardStreamError::OutOfOrder);
                    } else if data.len() > MAX_SLOW_CHUNK_LEN {
                        error = Some(ClipboardStreamError::Rejected(ClipboardRejectReason::TooLarge));
                    } else {
                        match active.buf.len().checked_add(data.len()) {
                            None => {
                                error = Some(ClipboardStreamError::Rejected(ClipboardRejectReason::TooLarge));
                            }
                            Some(next_len) if next_len > self.max_bytes => {
                                error = Some(ClipboardStreamError::Rejected(ClipboardRejectReason::TooLarge));
                            }
                            Some(next_len) if next_len > active.total_len as usize => {
                                error = Some(ClipboardStreamError::ExceedsDeclaredLength);
                            }
                            Some(_) => {
                                active.buf.extend_from_slice(&data);
                                active.next_seq = active.next_seq.wrapping_add(1);
                            }
                        }
                    }
                }
                if let Some(err) = error {
                    self.clear();
                    return Err(err);
                }
                Ok(None)
            }
            SlowFrame::DataEnd { rev } => {
                let Some(active) = self.active.take() else {
                    return Err(ClipboardStreamError::UnexpectedFrame);
                };
                if active.rev != rev {
                    return Err(ClipboardStreamError::OutOfOrder);
                }
                if active.buf.len() != active.total_len as usize {
                    return Err(ClipboardStreamError::Truncated);
                }
                let digest: [u8; 32] = Sha256::digest(&active.buf).into();
                if digest != active.sha256 {
                    return Err(ClipboardStreamError::ChecksumMismatch);
                }
                let text = String::from_utf8(active.buf).map_err(|_| ClipboardStreamError::InvalidUtf8)?;
                Ok(Some(ClipboardText { rev: active.rev, owner: active.owner, sha256: active.sha256, text }))
            }
            SlowFrame::DataReject { rev: _, reason } => {
                self.clear();
                Err(ClipboardStreamError::Rejected(reason))
            }
        }
    }

    pub fn on_frame(&mut self, frame: SlowFrame) -> Result<Option<ClipboardText>, ClipboardStreamError> {
        self.push(frame)
    }

    pub fn feed(&mut self, frame: SlowFrame) -> Result<Option<ClipboardText>, ClipboardStreamError> {
        self.push(frame)
    }
}
