//! 假文本剪贴板：可读写纯文本、模拟外部更新与第三方剪贴板历史工具回写。

use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use crate::{ClipboardChange, PlatformError, TextClipboard};

/// 一次本机 `write_text` 写入记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteRecord {
    pub text: String,
    pub sequence: u64,
    /// 通过 `TextClipboard::write_text` 写入时恒为 `true`（本机写入标记）。
    pub self_write: bool,
}

struct ClipboardState {
    current: Option<String>,
    sequence: u64,
    writes: Vec<WriteRecord>,
    self_write_marker: Option<u64>,
    max_bytes: Option<usize>,
}

pub struct MockTextClipboard {
    shared: Arc<Mutex<ClipboardState>>,
    rx: mpsc::Receiver<Result<ClipboardChange, PlatformError>>,
}

#[derive(Clone)]
pub struct MockTextClipboardHandle {
    shared: Arc<Mutex<ClipboardState>>,
    tx: mpsc::Sender<Result<ClipboardChange, PlatformError>>,
}

impl MockTextClipboard {
    pub fn new() -> (Self, MockTextClipboardHandle) {
        Self::build(None)
    }

    /// 以已有剪贴板文本启动（不计为本机写入）。
    pub fn with_initial_text(text: impl Into<String>) -> (Self, MockTextClipboardHandle) {
        Self::build(Some(text.into()))
    }

    fn build(initial: Option<String>) -> (Self, MockTextClipboardHandle) {
        let sequence = u64::from(initial.is_some());
        let state =
            ClipboardState { current: initial, sequence, writes: Vec::new(), self_write_marker: None, max_bytes: None };
        let shared = Arc::new(Mutex::new(state));
        let (tx, rx) = mpsc::channel(64);
        (Self { shared: shared.clone(), rx }, MockTextClipboardHandle { shared, tx })
    }
}

impl MockTextClipboardHandle {
    pub fn max_bytes(&self) -> Option<usize> {
        self.shared.lock().unwrap().max_bytes
    }

    pub fn current_text(&self) -> Option<String> {
        self.shared.lock().unwrap().current.clone()
    }

    pub fn sequence(&self) -> u64 {
        self.shared.lock().unwrap().sequence
    }

    pub fn write_history(&self) -> Vec<WriteRecord> {
        self.shared.lock().unwrap().writes.clone()
    }

    /// 最近一次本机写入设置的防回环标记；外部写入后清空。
    pub fn self_write_marker(&self) -> Option<u64> {
        self.shared.lock().unwrap().self_write_marker
    }

    /// 模拟外部程序修改系统剪贴板，并推送一次变化通知。
    pub async fn simulate_external_change(&self, text: impl Into<String>) -> ClipboardChange {
        let text = text.into();
        let change = {
            let mut shared = self.shared.lock().unwrap();
            shared.sequence = shared.sequence.saturating_add(1);
            shared.current = Some(text.clone());
            shared.self_write_marker = None;
            ClipboardChange { text, sequence: shared.sequence }
        };
        let _ = self.tx.send(Ok(change.clone())).await;
        change
    }

    /// 模拟平台层（如 Wayland 流式读取）在读满上限前提前截断并返回超限错误。
    pub async fn simulate_too_large(&self, byte_len: usize, max_bytes: usize) {
        let _ = self.tx.send(Err(PlatformError::ClipboardTooLarge { byte_len, max_bytes })).await;
    }

    /// 模拟第三方剪贴板历史工具把当前文本原样重新写回系统剪贴板。
    ///
    /// 这会产生一个新的外部序号并清除本机写入标记；内容虽相同，但仍应作为外部变化
    /// 交给上层按内容指纹做二次防回环。
    pub async fn simulate_history_tool_writeback(&self) -> Option<ClipboardChange> {
        let text = self.current_text()?;
        Some(self.simulate_external_change(text).await)
    }
}

impl TextClipboard for MockTextClipboard {
    async fn read_text(&self) -> Result<Option<String>, PlatformError> {
        Ok(self.shared.lock().unwrap().current.clone())
    }

    async fn write_text(&mut self, text: &str) -> Result<(), PlatformError> {
        let text = text.to_owned();
        let mut shared = self.shared.lock().unwrap();
        shared.sequence = shared.sequence.saturating_add(1);
        let sequence = shared.sequence;
        shared.current = Some(text.clone());
        shared.writes.push(WriteRecord { text, sequence, self_write: true });
        shared.self_write_marker = Some(sequence);
        // 本机写入会触发系统剪贴板通知，但已被写入标记内部抑制，不进入外部变化流。
        Ok(())
    }

    async fn next_change(&mut self) -> Result<ClipboardChange, PlatformError> {
        self.rx.recv().await.unwrap_or(Err(PlatformError::Closed))
    }

    fn set_max_bytes(&mut self, max_bytes: usize) {
        self.shared.lock().unwrap().max_bytes = Some(max_bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TextClipboard;

    #[tokio::test]
    async fn read_and_write_text_roundtrip_marks_self_write() {
        let (mut clipboard, handle) = MockTextClipboard::new();
        assert_eq!(clipboard.read_text().await.unwrap(), None);

        clipboard.write_text("hello 世界").await.unwrap();
        assert_eq!(clipboard.read_text().await.unwrap(), Some("hello 世界".into()));
        assert_eq!(handle.current_text(), Some("hello 世界".into()));
        assert_eq!(handle.sequence(), 1);

        let history = handle.write_history();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].text, "hello 世界");
        assert_eq!(history[0].sequence, 1);
        assert!(history[0].self_write);
        assert_eq!(handle.self_write_marker(), Some(1));
    }

    #[tokio::test]
    async fn external_change_streams_and_clears_self_write_marker() {
        let (mut clipboard, handle) = MockTextClipboard::new();
        clipboard.write_text("local").await.unwrap();

        let change = handle.simulate_external_change("remote").await;
        assert_eq!(change, ClipboardChange { text: "remote".into(), sequence: 2 });
        assert_eq!(handle.self_write_marker(), None);
        assert_eq!(clipboard.read_text().await.unwrap(), Some("remote".into()));
        assert_eq!(handle.write_history().len(), 1, "external changes are not local writes");

        // 本机写入自身的变化不会排队；下一次变化必须是外部写入。
        assert_eq!(clipboard.next_change().await.unwrap(), change);
    }

    #[tokio::test]
    async fn history_tool_writeback_of_same_text_is_new_external_change() {
        let (mut clipboard, handle) = MockTextClipboard::new();
        clipboard.write_text("repeated").await.unwrap();
        assert_eq!(handle.self_write_marker(), Some(1));

        let change = handle.simulate_history_tool_writeback().await.unwrap();
        assert_eq!(change.text, "repeated");
        assert_eq!(change.sequence, 2);
        assert_eq!(handle.self_write_marker(), None, "third-party rewrite clears self-write marker");
        assert_eq!(clipboard.next_change().await.unwrap(), change);
        assert_eq!(handle.current_text(), Some("repeated".into()));
        assert_eq!(handle.write_history().len(), 1);
    }

    #[tokio::test]
    async fn history_tool_writeback_without_content_is_noop() {
        let (_clipboard, handle) = MockTextClipboard::new();
        assert!(handle.simulate_history_tool_writeback().await.is_none());
        let (clipboard, handle) = MockTextClipboard::with_initial_text("seed");
        assert_eq!(clipboard.read_text().await.unwrap(), Some("seed".into()));
        assert_eq!(handle.self_write_marker(), None);
    }
}
