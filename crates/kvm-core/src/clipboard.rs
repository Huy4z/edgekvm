//! 文本剪贴板元数据状态与两层防回环（纯逻辑，零 IO）。
//!
//! - 第一层（本机写入标记）：写入远端文本到本机剪贴板时打上标记，忽略紧随其后的自身写入回调；
//! - 第二层（内容 SHA-256 指纹环形缓冲）：即使操作系统或第三方剪贴板历史工具在无标记的情况下
//!   把近期同步来的远端文本写回剪贴板，也会因指纹命中而被静默拦截，杜绝 A → B → A 无限回环。

use std::collections::VecDeque;

use kvm_event::DeviceId;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::message::{ClipboardRejectReason, PeerMessage};

/// 默认文本剪贴板最大字节上限（4 MiB，见 ADR-0003）。
pub const DEFAULT_CLIPBOARD_MAX_BYTES: usize = 4 * 1024 * 1024;

/// 默认记录的近期远端写入内容指纹条数。
pub const DEFAULT_RECENT_FINGERPRINTS: usize = 16;

/// 计算纯文本内容的 SHA-256 指纹。
pub fn sha256_text(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

/// 一条文本剪贴板通知的元数据（对应快通道 `ClipboardOffer`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardOfferMeta {
    pub rev: u64,
    pub owner: DeviceId,
    pub byte_len: u32,
    pub sha256: [u8; 32],
}

impl ClipboardOfferMeta {
    pub fn to_message(self) -> PeerMessage {
        PeerMessage::ClipboardOffer(self)
    }
}

/// 本机剪贴板发生变化时的判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalClipboardOutcome {
    /// 真实的新复制内容，应向信任设备群广播 `ClipboardOffer`。
    EmitOffer(ClipboardOfferMeta),
    /// 命中第一层防回环：由本机刚写入远端内容触发的自身回调。
    SuppressedSelfWrite,
    /// 命中第二层防回环：内容指纹在近期已应用的远端文本环形缓冲内。
    SuppressedFingerprint,
    /// 与当前已知最新本机内容完全一致（重复事件）。
    Unchanged,
    /// 本机已关闭文本剪贴板同步或已暂停本机共享。
    Disabled,
    /// 文本字节数超过可调上限（默认 4 MiB）。
    TooLarge { byte_len: usize, max_bytes: usize },
}

/// 收到远端 `ClipboardOffer` 时的判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteOfferOutcome {
    Accepted(ClipboardOfferMeta),
    IgnoredStaleOrDuplicate,
    Disabled,
    TooLarge { byte_len: u32, max_bytes: usize },
}

/// 应用远端文本剪贴板正文时的错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ClipboardError {
    #[error("clipboard text size {byte_len} exceeds limit {max_bytes}")]
    TooLarge { byte_len: usize, max_bytes: usize },
}

/// 文本剪贴板通知与防回环状态机。
#[derive(Debug, Clone)]
pub struct ClipboardState {
    local_device: DeviceId,
    max_bytes: usize,
    recent_capacity: usize,
    lamport_rev: u64,
    latest_local: Option<ClipboardOfferMeta>,
    latest_remote: Option<ClipboardOfferMeta>,
    remote_fetch_pending: bool,
    remote_applied: bool,
    pending_apply: Option<(u64, DeviceId, [u8; 32])>,
    local_write_marker: Option<[u8; 32]>,
    recent_applied: VecDeque<[u8; 32]>,
    last_observed_local_sha256: Option<[u8; 32]>,
}

impl ClipboardState {
    pub fn new(local_device: DeviceId) -> Self {
        Self::with_limits(local_device, DEFAULT_CLIPBOARD_MAX_BYTES, DEFAULT_RECENT_FINGERPRINTS)
    }

    pub fn with_limits(local_device: DeviceId, max_bytes: usize, recent_capacity: usize) -> Self {
        Self {
            local_device,
            max_bytes,
            recent_capacity: recent_capacity.max(1),
            lamport_rev: 0,
            latest_local: None,
            latest_remote: None,
            remote_fetch_pending: false,
            remote_applied: false,
            pending_apply: None,
            local_write_marker: None,
            recent_applied: VecDeque::new(),
            last_observed_local_sha256: None,
        }
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
    }

    pub fn latest_local(&self) -> Option<&ClipboardOfferMeta> {
        self.latest_local.as_ref()
    }

    pub fn latest_remote(&self) -> Option<&ClipboardOfferMeta> {
        self.latest_remote.as_ref()
    }

    pub fn recent_fingerprint_count(&self) -> usize {
        self.recent_applied.len()
    }

    pub fn has_pending_remote_offer(&self) -> bool {
        self.latest_remote.is_some() && !self.remote_applied
    }

    /// 响应本机操作系统剪贴板变更通知。
    pub fn on_local_text_changed(
        &mut self,
        text: &str,
        self_write_marker: bool,
        allow_sync: bool,
    ) -> LocalClipboardOutcome {
        if !allow_sync {
            return LocalClipboardOutcome::Disabled;
        }
        let sha256 = sha256_text(text);
        if self_write_marker {
            if self.local_write_marker == Some(sha256) {
                self.local_write_marker = None;
            }
            self.last_observed_local_sha256 = Some(sha256);
            return LocalClipboardOutcome::SuppressedSelfWrite;
        }
        if self.recent_applied.contains(&sha256) {
            self.last_observed_local_sha256 = Some(sha256);
            return LocalClipboardOutcome::SuppressedFingerprint;
        }
        if self.last_observed_local_sha256 == Some(sha256) {
            return LocalClipboardOutcome::Unchanged;
        }
        let byte_len = text.len();
        if byte_len > self.max_bytes || u32::try_from(byte_len).is_err() {
            return LocalClipboardOutcome::TooLarge { byte_len, max_bytes: self.max_bytes };
        }
        self.lamport_rev = self.lamport_rev.saturating_add(1);
        let meta =
            ClipboardOfferMeta { rev: self.lamport_rev, owner: self.local_device, byte_len: byte_len as u32, sha256 };
        self.latest_local = Some(meta);
        self.last_observed_local_sha256 = Some(sha256);
        self.remote_applied = true;
        self.remote_fetch_pending = false;
        self.pending_apply = None;
        LocalClipboardOutcome::EmitOffer(meta)
    }

    /// 收到远端广播的 `ClipboardOffer` 元数据。
    pub fn on_remote_offer(
        &mut self,
        rev: u64,
        owner: DeviceId,
        byte_len: u32,
        sha256: [u8; 32],
        allow_sync: bool,
    ) -> RemoteOfferOutcome {
        if !allow_sync {
            return RemoteOfferOutcome::Disabled;
        }
        if owner == self.local_device {
            return RemoteOfferOutcome::IgnoredStaleOrDuplicate;
        }
        if byte_len as usize > self.max_bytes {
            return RemoteOfferOutcome::TooLarge { byte_len, max_bytes: self.max_bytes };
        }
        if let Some(prev) = self.latest_remote {
            let incoming_order = (rev, owner.0);
            let prev_order = (prev.rev, prev.owner.0);
            if incoming_order <= prev_order {
                return RemoteOfferOutcome::IgnoredStaleOrDuplicate;
            }
        }
        self.lamport_rev = self.lamport_rev.max(rev);
        let meta = ClipboardOfferMeta { rev, owner, byte_len, sha256 };
        self.latest_remote = Some(meta);
        let already_same = self.last_observed_local_sha256 == Some(sha256);
        self.remote_applied = already_same;
        self.remote_fetch_pending = false;
        RemoteOfferOutcome::Accepted(meta)
    }

    /// 焦点切入或粘贴前按需决定是否向来源设备发起 `ClipboardFetch`。
    pub fn request_fetch_if_needed(&mut self, allow_sync: bool) -> Option<(DeviceId, PeerMessage)> {
        if !allow_sync || self.remote_fetch_pending || self.remote_applied {
            return None;
        }
        let offer = self.latest_remote?;
        if self.pending_apply.is_some_and(|(rev, owner, _)| rev == offer.rev && owner == offer.owner) {
            return None;
        }
        if offer.byte_len as usize > self.max_bytes {
            return None;
        }
        if self.last_observed_local_sha256 == Some(offer.sha256) {
            self.remote_applied = true;
            return None;
        }
        self.remote_fetch_pending = true;
        Some((offer.owner, PeerMessage::ClipboardFetch { rev: offer.rev, owner: offer.owner }))
    }

    /// 慢通道拉取失败/取消时重置在途拉取标记，允许后续再次按需拉取。
    pub fn clear_pending_fetch(&mut self) {
        self.remote_fetch_pending = false;
    }

    /// 慢通道收到远端剪贴板正文后登记两层防回环并标记在途写入；仅在实际写入确认成功后才标记为已应用。
    pub fn on_remote_text_received(
        &mut self,
        rev: u64,
        owner: DeviceId,
        text: &str,
        allow_sync: bool,
    ) -> Result<Option<[u8; 32]>, ClipboardError> {
        self.remote_fetch_pending = false;
        if !allow_sync {
            return Ok(None);
        }
        if text.len() > self.max_bytes {
            return Err(ClipboardError::TooLarge { byte_len: text.len(), max_bytes: self.max_bytes });
        }
        let sha256 = sha256_text(text);
        self.lamport_rev = self.lamport_rev.max(rev);
        self.local_write_marker = Some(sha256);
        self.record_recent_fingerprint(sha256);
        self.pending_apply = Some((rev, owner, sha256));
        Ok(Some(sha256))
    }

    /// 本机剪贴板实际写入成功后调用：确认 `remote_applied` 与最近观察指纹，阻止重复拉取。
    pub fn on_remote_apply_succeeded(&mut self, rev: u64, owner: DeviceId, sha256: [u8; 32]) {
        if self.pending_apply.is_some_and(|(r, o, _)| r == rev && o == owner) {
            self.pending_apply = None;
        }
        self.last_observed_local_sha256 = Some(sha256);
        self.record_recent_fingerprint(sha256);
        if self.latest_remote.is_some_and(|r| r.rev == rev && r.owner == owner) {
            self.remote_applied = true;
        }
    }

    /// 本机剪贴板写入失败、被覆盖或因关闭同步跳过时调用：不标记为已应用，允许后续按需重拉；
    /// 仅当 `(rev, owner)` 匹配当前 `latest_remote` 时才复位 `remote_fetch_pending`，
    /// 防止旧版本的延迟 `WriteSkipped` 误清更新版本的在途拉取标记。
    pub fn on_remote_apply_failed(&mut self, rev: u64, owner: DeviceId, sha256: [u8; 32]) {
        let matches_pending = self.pending_apply.is_some_and(|(r, o, _)| r == rev && o == owner);
        let matches_latest = self.latest_remote.is_some_and(|r| r.rev == rev && r.owner == owner);
        if matches_pending {
            self.pending_apply = None;
        }
        if matches_latest {
            self.remote_fetch_pending = false;
        }
        let still_inflight_same = self.pending_apply.is_some_and(|(_, _, s)| s == sha256);
        if !still_inflight_same {
            if self.local_write_marker == Some(sha256) {
                self.local_write_marker = None;
            }
            if self.last_observed_local_sha256 != Some(sha256)
                && let Some(pos) = self.recent_applied.iter().position(|existing| existing == &sha256)
            {
                self.recent_applied.remove(pos);
            }
        }
    }

    /// 校验是否可为对端提供指定版本的本机剪贴板正文。
    pub fn can_serve_fetch(&self, rev: u64, owner: DeviceId, allow_sync: bool) -> Result<(), ClipboardRejectReason> {
        if !allow_sync {
            return Err(ClipboardRejectReason::Disabled);
        }
        let Some(local) = self.latest_local else {
            return Err(ClipboardRejectReason::NotFound);
        };
        if owner != self.local_device || local.rev != rev {
            return Err(ClipboardRejectReason::NotFound);
        }
        if local.byte_len as usize > self.max_bytes {
            return Err(ClipboardRejectReason::TooLarge);
        }
        Ok(())
    }

    fn record_recent_fingerprint(&mut self, sha256: [u8; 32]) {
        if let Some(pos) = self.recent_applied.iter().position(|existing| existing == &sha256) {
            self.recent_applied.remove(pos);
        }
        if self.recent_applied.len() >= self.recent_capacity {
            self.recent_applied.pop_front();
        }
        self.recent_applied.push_back(sha256);
    }
}
