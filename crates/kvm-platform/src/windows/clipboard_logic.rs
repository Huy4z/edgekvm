//! 文本剪贴板纯逻辑：序列号去重、自写标记/内容指纹防回环、剪贴板锁重试与 UTF-16/CRLF 转换。

use std::time::Duration;

use sha2::{Digest, Sha256};

/// 本机写入标记使用的 Windows 自定义剪贴板格式名。
pub const CF_EDGEKVM_SELF_NAME: &str = "EdgeKVM Ownership";

/// 一次剪贴板通知经过去重与自写抑制后的判定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardObservation {
    IgnoredDuplicate,
    IgnoredSelfWrite,
    External { text: String, sequence: u64 },
}

/// 剪贴板序列号去重 + 本机自写标记抑制状态机。
#[derive(Debug, Clone, Default)]
pub struct ClipboardFilter {
    last_sequence: u64,
    last_self_write_hash: Option<String>,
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

pub fn windows_clipboard_to_wire(units: &[u16]) -> Option<String> {
    decode_utf16_units(units).map(|text| wire_text_from_windows(&text))
}

impl ClipboardFilter {
    pub fn new() -> Self {
        Self::default()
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
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn converts_utf16_clipboard_text_with_crlf_and_trailing_nul() {
        let units = wire_to_windows_clipboard_utf16("line1\nline2\n");
        let expected_prefix: Vec<u16> = "line1\r\nline2\r\n".encode_utf16().collect();
        assert_eq!(&units[..units.len() - 1], expected_prefix.as_slice());
        assert_eq!(*units.last().unwrap(), 0);
        assert_eq!(windows_clipboard_to_wire(&units).unwrap(), "line1\nline2\n");

        // 已含 CRLF 的输入不会重复插 \r，孤立 \r 也会归一。
        assert_eq!(windows_text_for_clipboard("a\r\nb\rc\n"), "a\r\nb\r\nc\r\n");
        assert_eq!(normalize_line_endings_lf("a\r\nb\rc\n"), "a\nb\nc\n");
        assert_eq!(wire_text_from_windows("a\r\nb\r\n"), "a\nb\n");

        // 代理对（emoji）与非法代理项处理。
        let emoji = wire_to_windows_clipboard_utf16("hi 👋\n");
        assert_eq!(emoji.len(), "hi 👋\r\n".encode_utf16().count() + 1);
        assert_eq!(windows_clipboard_to_wire(&emoji).unwrap(), "hi 👋\n");
        assert_eq!(decode_utf16_units(&[0xD800]), None);
        assert_eq!(decode_utf16_units(&[0x0041, 0x0000, 0x0000]).unwrap(), "A");
        assert_eq!(encode_utf16_units("AB"), vec![0x0041, 0x0042]);
    }

    #[test]
    fn hashes_lf_normalized_text_independently_of_crlf() {
        assert_eq!(text_sha256_hex("a\r\nb"), text_sha256_hex("a\nb"));
        assert_eq!(text_sha256_hex("a\nb").len(), 64);
        assert_ne!(text_sha256_hex("a"), text_sha256_hex("b"));
    }

    #[test]
    fn clipboard_filter_dedupes_sequence_and_suppresses_self_writes() {
        let mut filter = ClipboardFilter::new();
        filter.note_self_write("hello\n");
        assert_eq!(filter.observe(10, true, "hello\r\n"), ClipboardObservation::IgnoredSelfWrite);
        assert_eq!(filter.last_sequence(), 10);

        // 同一个系统序列号重复通知一律忽略，即使文本不同。
        assert_eq!(filter.observe(10, false, "other"), ClipboardObservation::IgnoredDuplicate);

        // 第三方剪贴板工具抹掉自定义格式但内容哈希一致：仍判为本机写入回环。
        assert_eq!(filter.observe(11, false, "hello\r\n"), ClipboardObservation::IgnoredSelfWrite);

        // 外部新内容放行，换行统一为 LF，并清除旧自写指纹。
        assert_eq!(
            filter.observe(12, false, "world\r\n"),
            ClipboardObservation::External { text: "world\n".into(), sequence: 12 }
        );
        assert_eq!(
            filter.observe(13, false, "hello\n"),
            ClipboardObservation::External { text: "hello\n".into(), sequence: 13 }
        );
        assert_eq!(filter.observe(13, false, "hello\n"), ClipboardObservation::IgnoredDuplicate);
    }

    #[test]
    fn open_clipboard_retry_policy_uses_bounded_exponential_backoff() {
        let policy = RetryPolicy::default();
        assert_eq!(
            policy.delays(),
            vec![
                Duration::from_millis(2),
                Duration::from_millis(4),
                Duration::from_millis(8),
                Duration::from_millis(16),
            ]
        );

        let capped = RetryPolicy {
            max_attempts: 6,
            initial_delay: Duration::from_millis(10),
            multiplier: 3,
            max_delay: Duration::from_millis(25),
        };
        assert_eq!(
            capped.delays(),
            vec![
                Duration::from_millis(10),
                Duration::from_millis(25),
                Duration::from_millis(25),
                Duration::from_millis(25),
                Duration::from_millis(25),
            ]
        );

        let attempts = Cell::new(0u32);
        let mut sleeps = Vec::new();
        let result = retry_with_backoff(
            &policy,
            || {
                attempts.set(attempts.get() + 1);
                if attempts.get() >= 3 { Some("opened") } else { None }
            },
            |d| sleeps.push(d),
        );
        assert_eq!(result, Some("opened"));
        assert_eq!(attempts.get(), 3);
        assert_eq!(sleeps, vec![Duration::from_millis(2), Duration::from_millis(4)]);

        let mut failed_attempts = 0u32;
        let mut failed_sleeps = Vec::new();
        let result = retry_with_backoff::<()>(
            &policy,
            || {
                failed_attempts += 1;
                None
            },
            |d| failed_sleeps.push(d),
        );
        assert_eq!(result, None);
        assert_eq!(failed_attempts, 5);
        assert_eq!(failed_sleeps.len(), 4);
    }
}
