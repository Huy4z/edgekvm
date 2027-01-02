//! 文本剪贴板纯逻辑：序列号去重、自写标记/内容指纹防回环、剪贴板锁重试与 UTF-16/CRLF 转换。
//!
//! 本模块不接触任何 Win32 句柄，也不含 `unsafe`：所有“读前/写前预检”规则都放在这里，
//! 供 `clipboard_win32.rs` 在调用 `GlobalLock` / 分配之前使用。
//!
//! 预检规则（按真实字节，不用最坏上界）：
//! - 写入：先按 `text.len()`（UTF-8 字节数）判定是否超过上限，再转换/分配 UTF-16 缓冲；
//! - 读取：`GlobalSize` 只保证**分配容量**，缓冲区在首个 NUL 之后可能是未初始化填充或非文本内容。
//!   因此先用 `GlobalSize` 拦截必然超限的巨大分配，再在锁定内存中**有界扫描**到首个 NUL，
//!   只解码有效前缀，并核对换行归一化后的真实 UTF-8 字节数。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use crate::PlatformError;

/// 本机写入标记使用的 Windows 自定义剪贴板格式名。
pub const CF_EDGEKVM_SELF_NAME: &str = "EdgeKVM Ownership";

/// `GlobalSize` 返回的是字节数，而 `CF_UNICODETEXT` 每个 UTF-16 码元占 2 字节；
/// 向下取整得到可扫描的 UTF-16 码元容量（末尾不足 2 字节的残余忽略）。
pub fn utf16_units_from_global_bytes(global_bytes: usize) -> usize {
    global_bytes / std::mem::size_of::<u16>()
}

/// 每个 UTF-16 码元在 UTF-8 中的最坏字节数（BMP 3 字节字符）。
/// 只用于根据 `GlobalSize` 拦截“容量必然超限”的巨大分配，不用于判定限内文本是否超限。
pub fn utf8_upper_bound_from_utf16_units(units: usize) -> usize {
    units.saturating_mul(3)
}

/// 写入前预检：按**实际** UTF-8 字节数判定，而不是最坏上界。
///
/// 返回 `Ok(())` 后才允许转换/分配 UTF-16 缓冲；恰好等于上限时放行，超出 1 字节即拒绝。
pub fn check_write_within_limit(text: &str, max_bytes: usize) -> Result<(), PlatformError> {
    if text.len() > max_bytes {
        return Err(PlatformError::ClipboardTooLarge { byte_len: text.len(), max_bytes });
    }
    Ok(())
}

/// 读取前 `GlobalSize` 容量上限：UTF-16 码元数上界。
///
/// 推导：剪贴板文本经换行归一（CRLF → LF）后的 UTF-8 字节数 ≤ `max_bytes`。
/// 最坏情况下每个换行符 `\n`（1 字节）在 Windows 剪贴板里是 `\r\n`（2 个码元），其余码元至多
/// 1 字节对应 1 码元（ASCII）或更少；再加 1 个终止 NUL 码元，以及有界的分配余量（`GlobalSize`
/// 是分配容量，可能略大于实际文本长度，例如分配器取整）。
pub const READ_CAPACITY_SLACK_UNITS: usize = 64;

/// 计算 `max_bytes` 上限下允许锁定扫描的 UTF-16 码元容量上限。
pub fn read_capacity_limit_units(max_bytes: usize) -> usize {
    max_bytes.saturating_mul(2).saturating_add(1).saturating_add(READ_CAPACITY_SLACK_UNITS)
}

/// 读取前容量预检：`GlobalSize` 容量（码元数）超过 [`read_capacity_limit_units`] 时直接拒绝，
/// 无需 `GlobalLock`；拒绝时 `byte_len` 为至少超过上限的保守下界（`max_bytes + 1`）。
pub fn check_read_capacity(global_bytes: usize, max_bytes: usize) -> Result<usize, PlatformError> {
    let capacity_units = utf16_units_from_global_bytes(global_bytes);
    if capacity_units > read_capacity_limit_units(max_bytes) {
        return Err(PlatformError::ClipboardTooLarge { byte_len: max_bytes.saturating_add(1), max_bytes });
    }
    Ok(capacity_units)
}

/// 扫描完成后的文本校验：完整文本经换行归一化后按真实 UTF-8 字节数判定是否超限。
///
/// `units` 必须是已确认初始化（非 NUL 前缀）的完整文本；恰等于上限放行，超出 1 字节拒绝。
pub fn decode_full_utf16_text(units: &[u16], max_bytes: usize) -> Result<Option<String>, PlatformError> {
    if units.is_empty() {
        return Ok(None);
    }
    let decoded = String::from_utf16(units).map_err(|_| {
        PlatformError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "clipboard CF_UNICODETEXT contains invalid UTF-16",
        ))
    })?;
    let wire = wire_text_from_windows(&decoded);
    if wire.len() > max_bytes {
        return Err(PlatformError::ClipboardTooLarge { byte_len: wire.len(), max_bytes });
    }
    Ok(Some(wire))
}

/// 统一的剪贴板读取路径（Win32 生产与单测共用）：
/// 1. 字节数不足 1 个 UTF-16 码元时视为空剪贴板；
/// 2. 先用 `GlobalSize` 做读前容量预检（超大直接返回 `ClipboardTooLarge`，绝不调用 `read_prefix` / `GlobalLock`）；
/// 3. 调用方在 `scan_limit` 内扫描至首个 NUL（无 NUL 必须明确报错，绝不截断当完整文本）；
/// 4. 对确认完整的非零前缀解码 UTF-16 并按换行归一化后的真实 UTF-8 字节数判限。
pub fn scan_and_decode_utf16<F>(
    global_bytes: usize,
    max_bytes: usize,
    read_prefix: F,
) -> Result<Option<String>, PlatformError>
where
    F: FnOnce(usize) -> Result<Option<Vec<u16>>, PlatformError>,
{
    if global_bytes < std::mem::size_of::<u16>() {
        return Ok(None);
    }
    let capacity_units = check_read_capacity(global_bytes, max_bytes)?;
    let Some(prefix) = read_prefix(capacity_units)? else {
        return Ok(None);
    };
    decode_full_utf16_text(&prefix, max_bytes)
}

/// 在给定 UTF-16 切片的有界前缀 `0..scan_limit` 内扫描至首个 NUL；到界仍无 NUL 时明确拒绝。
pub fn scan_nul_terminated_prefix(units: &[u16], scan_limit: usize) -> Result<Option<Vec<u16>>, PlatformError> {
    let limit = scan_limit.min(units.len());
    let end = units[..limit].iter().position(|&u| u == 0);
    match end {
        None => Err(PlatformError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "clipboard CF_UNICODETEXT has no NUL terminator within the allowed capacity",
        ))),
        Some(0) => Ok(None),
        Some(end) => Ok(Some(units[..end].to_vec())),
    }
}

/// 面向内存切片的共用扫描+解码入口：与 Win32 生产代码共享同一套 `GlobalSize` 预检、NUL 扫描与解码逻辑。
pub fn read_utf16_bytes_within_limit(
    global_bytes: usize,
    units: &[u16],
    max_bytes: usize,
) -> Result<Option<String>, PlatformError> {
    scan_and_decode_utf16(global_bytes, max_bytes, |capacity_units| scan_nul_terminated_prefix(units, capacity_units))
}

/// 原子合并最新值的异步通知通道（容量恒为 1，无竞态空通知假 `Closed`，且 `recv` 满足 `tokio::select!` 取消安全）。
struct LatestChannelState<T> {
    latest: Option<T>,
    closed: bool,
}

struct LatestChannelShared<T> {
    state: Mutex<LatestChannelState<T>>,
    notify: Notify,
}

impl<T> LatestChannelShared<T> {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, LatestChannelState<T>> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub struct LatestEventSender<T> {
    shared: Arc<LatestChannelShared<T>>,
}

pub struct LatestEventReceiver<T> {
    shared: Arc<LatestChannelShared<T>>,
}

pub fn latest_event_channel<T>() -> (LatestEventSender<T>, LatestEventReceiver<T>) {
    let shared = Arc::new(LatestChannelShared {
        state: Mutex::new(LatestChannelState { latest: None, closed: false }),
        notify: Notify::new(),
    });
    (LatestEventSender { shared: shared.clone() }, LatestEventReceiver { shared })
}

impl<T> LatestEventSender<T> {
    /// 发布最新值（覆盖未消费旧值），绝不阻塞发送方。
    pub fn publish(&self, value: T) {
        {
            let mut state = self.shared.lock_state();
            if state.closed {
                return;
            }
            state.latest = Some(value);
        }
        self.shared.notify.notify_one();
    }

    pub fn close(&self) {
        {
            let mut state = self.shared.lock_state();
            state.closed = true;
        }
        self.shared.notify.notify_waiters();
    }
}

impl<T> Drop for LatestEventSender<T> {
    fn drop(&mut self) {
        self.close();
    }
}

impl<T> LatestEventReceiver<T> {
    /// 原子取出最新值；仅在发送端明确关闭且槽内已无未消费值时返回 `None`。
    pub async fn recv(&mut self) -> Option<T> {
        loop {
            let notified = self.shared.notify.notified();
            tokio::pin!(notified);
            // 先注册唤醒，再检查状态，避免「空槽检查后、等待前发布」的唤醒丢失。
            notified.as_mut().enable();
            {
                let mut state = self.shared.lock_state();
                if let Some(value) = state.latest.take() {
                    return Some(value);
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }
}

/// 保留最新一份事件的单槽队列：容量恒为 1，重复/连续写入覆盖旧值。
///
/// 用途：Windows 剪贴板事件通道的“保留最新、内存有界”策略，以及慢消费者下绝不积压多份正文。
#[derive(Debug, Default)]
pub struct LatestSlot<T> {
    current: Option<T>,
}

impl<T> LatestSlot<T> {
    pub fn new() -> Self {
        Self { current: None }
    }

    /// 写入新值并覆盖旧值（旧值随之被丢弃/释放）。
    pub fn publish(&mut self, value: T) {
        self.current = Some(value);
    }

    /// 取出并清空当前值。
    pub fn take(&mut self) -> Option<T> {
        self.current.take()
    }

    pub fn is_empty(&self) -> bool {
        self.current.is_none()
    }
}

/// 一次剪贴板通知经过去重与自写抑制后的判定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardObservation {
    IgnoredDuplicate,
    IgnoredSelfWrite,
    External { text: String, sequence: u64 },
}

/// Windows 剪贴板默认文本字节上限（4 MiB），与 `kvm_proto::DEFAULT_CLIPBOARD_MAX_BYTES` 一致。
pub const DEFAULT_MAX_CLIPBOARD_BYTES: usize = 4 * 1024 * 1024;

/// 剪贴板序列号去重 + 本机自写标记抑制状态机。
#[derive(Debug, Clone, Default)]
pub struct ClipboardFilter {
    last_sequence: u64,
    last_self_write_hash: Option<String>,
    max_bytes: usize,
}

/// 剪贴板全局锁获取失败时的指数退避重试策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub initial_delay: Duration,
    pub multiplier: u32,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            initial_delay: Duration::from_millis(2),
            multiplier: 2,
            max_delay: Duration::from_millis(16),
        }
    }
}

pub fn normalize_line_endings_lf(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

pub fn windows_text_for_clipboard(text: &str) -> String {
    let normalized = normalize_line_endings_lf(text);
    let mut out = String::with_capacity(normalized.len() + normalized.matches('\n').count());
    for c in normalized.chars() {
        if c == '\n' {
            out.push('\r');
        }
        out.push(c);
    }
    out
}

pub fn wire_text_from_windows(text: &str) -> String {
    normalize_line_endings_lf(text)
}

pub fn text_sha256_hex(text: &str) -> String {
    let normalized = normalize_line_endings_lf(text);
    let digest = Sha256::digest(normalized.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 统计 `text` 经 CRLF 归一后写入 Windows 剪贴板所需的 UTF-16 码元数（含末尾 NUL）。
pub fn windows_utf16_unit_count(text: &str) -> usize {
    wire_to_windows_clipboard_utf16(text).len()
}

pub fn encode_utf16_units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

pub fn decode_utf16_units(units: &[u16]) -> Option<String> {
    let end = units.iter().rposition(|&unit| unit != 0).map_or(0, |idx| idx + 1);
    String::from_utf16(&units[..end]).ok()
}

pub fn wire_to_windows_clipboard_utf16(text: &str) -> Vec<u16> {
    let windows = windows_text_for_clipboard(text);
    let mut units = encode_utf16_units(&windows);
    units.push(0);
    units
}

/// 完整缓冲区的解码（仅在已知 NUL 位置或调用方已界定有效范围时使用）。
pub fn windows_clipboard_to_wire(units: &[u16]) -> Option<String> {
    decode_utf16_units(units).map(|text| wire_text_from_windows(&text))
}

impl ClipboardFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前文本剪贴板字节上限（未设置时为 4 MiB）。
    pub fn max_bytes(&self) -> usize {
        if self.max_bytes == 0 { DEFAULT_MAX_CLIPBOARD_BYTES } else { self.max_bytes }
    }

    /// 设置文本剪贴板字节上限；传 0 等同于恢复默认 4 MiB。
    pub fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = if max_bytes == 0 { DEFAULT_MAX_CLIPBOARD_BYTES } else { max_bytes };
    }

    pub fn last_sequence(&self) -> u64 {
        self.last_sequence
    }

    pub fn note_self_write(&mut self, text: &str) {
        self.last_self_write_hash = Some(text_sha256_hex(text));
    }

    pub fn observe(&mut self, sequence: u64, has_self_marker: bool, text: &str) -> ClipboardObservation {
        if sequence != 0 && sequence == self.last_sequence {
            return ClipboardObservation::IgnoredDuplicate;
        }
        self.last_sequence = sequence;
        let normalized = normalize_line_endings_lf(text);
        let hash = text_sha256_hex(&normalized);
        if has_self_marker {
            self.last_self_write_hash = Some(hash);
            return ClipboardObservation::IgnoredSelfWrite;
        }
        if self.last_self_write_hash.as_deref() == Some(hash.as_str()) {
            return ClipboardObservation::IgnoredSelfWrite;
        }
        self.last_self_write_hash = None;
        ClipboardObservation::External { text: normalized, sequence }
    }
}

impl RetryPolicy {
    pub fn delays(&self) -> Vec<Duration> {
        let attempts = self.max_attempts.max(1);
        let mut delays = Vec::with_capacity(attempts.saturating_sub(1) as usize);
        let mut delay = self.initial_delay.min(self.max_delay);
        for _ in 0..attempts.saturating_sub(1) {
            delays.push(delay);
            delay = delay.saturating_mul(self.multiplier.max(1)).min(self.max_delay);
        }
        delays
    }
}

pub fn retry_with_backoff<T>(
    policy: &RetryPolicy,
    mut try_op: impl FnMut() -> Option<T>,
    mut sleep: impl FnMut(Duration),
) -> Option<T> {
    let max_attempts = policy.max_attempts.max(1);
    let delays = policy.delays();
    for attempt in 0..max_attempts {
        if let Some(value) = try_op() {
            return Some(value);
        }
        if let Some(delay) = delays.get(attempt as usize) {
            sleep(*delay);
        }
    }
    None
}

#[cfg(test)]
#[path = "clipboard_logic_tests.rs"]
mod tests;
