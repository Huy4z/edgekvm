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
    /// 测试可控的写盘闸门：非 `None` 时 `write_text` 阻塞直到该信号量放行。
    slow_write: Option<Arc<tokio::sync::Semaphore>>,
    /// 记录已进入 `write_text` 闸门的次数，供测试用真实屏障确认写入已开始。
    writes_started: usize,
    write_started_notify: Arc<tokio::sync::Notify>,
    /// 记录已完成（成功/失败）与被取消的 `write_text` 次数，供测试用确定性事件替代固定睡眠。
    writes_finished: usize,
    writes_cancelled: usize,
    write_done_notify: Arc<tokio::sync::Notify>,
    /// 注入下一次 `write_text` 失败（测试写入失败后保留未应用状态可重拉）。
    fail_next_write: Option<String>,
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
        let state = ClipboardState {
            current: initial,
            sequence,
            writes: Vec::new(),
            self_write_marker: None,
            max_bytes: None,
            slow_write: None,
            writes_started: 0,
            write_started_notify: Arc::new(tokio::sync::Notify::new()),
            writes_finished: 0,
            writes_cancelled: 0,
            write_done_notify: Arc::new(tokio::sync::Notify::new()),
            fail_next_write: None,
        };
        let shared = Arc::new(Mutex::new(state));
        let (tx, rx) = mpsc::channel(64);
        (Self { shared: shared.clone(), rx }, MockTextClipboardHandle { shared, tx })
    }
}

impl MockTextClipboardHandle {
    /// 让后续 `write_text` 阻塞直到 `release_slow_write` 被调用（模拟慢 Win32 剪贴板写入）。
    pub fn make_writes_slow(&self, permits: usize) {
        self.shared.lock().unwrap().slow_write = Some(Arc::new(tokio::sync::Semaphore::new(permits)));
    }

    /// 关闭慢写入闸门并放行已在闸门内等待的写入（后续写入立即完成）。
    pub fn clear_slow_writes(&self) {
        if let Some(sem) = self.shared.lock().unwrap().slow_write.take() {
            sem.close();
        }
    }

    /// 注入下一次 `write_text` 返回 `PlatformError::Io` 错误。
    pub fn fail_next_write(&self, reason: impl Into<String>) {
        self.shared.lock().unwrap().fail_next_write = Some(reason.into());
    }

    /// 等待至少 `expected_count` 次 `write_text` 真正进入后端（真实写入屏障）。
    pub async fn wait_write_started(&self, expected_count: usize) {
        loop {
            let notify = {
                let st = self.shared.lock().unwrap();
                if st.writes_started >= expected_count {
                    return;
                }
                st.write_started_notify.clone()
            };
            notify.notified().await;
        }
    }

    pub fn writes_started(&self) -> usize {
        self.shared.lock().unwrap().writes_started
    }

    /// 等待至少 `expected_count` 次 `write_text` 执行完毕（成功或失败）。
    pub async fn wait_write_finished(&self, expected_count: usize) {
        loop {
            let notify = {
                let st = self.shared.lock().unwrap();
                if st.writes_finished >= expected_count {
                    return;
                }
                st.write_done_notify.clone()
            };
            notify.notified().await;
        }
    }

    /// 等待至少 `expected_count` 次在途 `write_text` 被取消（future 被 drop）。
    pub async fn wait_write_cancelled(&self, expected_count: usize) {
        loop {
            let notify = {
                let st = self.shared.lock().unwrap();
                if st.writes_cancelled >= expected_count {
                    return;
                }
                st.write_done_notify.clone()
            };
            notify.notified().await;
        }
    }

    /// 放行一个被 `make_writes_slow` 阻塞的写入。
    pub fn release_slow_write(&self) {
        if let Some(sem) = &self.shared.lock().unwrap().slow_write {
            sem.add_permits(1);
        }
    }

    pub fn pending_slow_writes(&self) -> usize {
        self.shared.lock().unwrap().slow_write.as_ref().map_or(0, |sem| sem.available_permits())
    }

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
        struct CancelGuard {
            shared: Arc<Mutex<ClipboardState>>,
            completed: bool,
        }
        impl Drop for CancelGuard {
            fn drop(&mut self) {
                if !self.completed {
                    let notify = {
                        let mut st = self.shared.lock().unwrap();
                        st.writes_cancelled += 1;
                        st.write_done_notify.clone()
                    };
                    notify.notify_waiters();
                }
            }
        }
        let mut guard = CancelGuard { shared: self.shared.clone(), completed: false };
        let (gate, notify) = {
            let mut st = self.shared.lock().unwrap();
            st.writes_started += 1;
            (st.slow_write.clone(), st.write_started_notify.clone())
        };
        notify.notify_waiters();
        if let Some(sem) = gate {
            // 模拟慢 Win32 剪贴板写入：获取许可前一直挂起。
            let _ = sem.acquire().await;
        }
        let text = text.to_owned();
        let (res, done_notify) = {
            let mut shared = self.shared.lock().unwrap();
            let done_notify = shared.write_done_notify.clone();
            shared.writes_finished += 1;
            if let Some(reason) = shared.fail_next_write.take() {
                (Err(PlatformError::Io(std::io::Error::other(reason))), done_notify)
            } else if let Some(max_bytes) = shared.max_bytes
                && text.len() > max_bytes
            {
                (Err(PlatformError::ClipboardTooLarge { byte_len: text.len(), max_bytes }), done_notify)
            } else {
                shared.sequence = shared.sequence.saturating_add(1);
                let sequence = shared.sequence;
                shared.current = Some(text.clone());
                shared.writes.push(WriteRecord { text, sequence, self_write: true });
                shared.self_write_marker = Some(sequence);
                (Ok(()), done_notify)
            }
        };
        guard.completed = true;
        done_notify.notify_waiters();
        res
    }

    async fn next_change(&mut self) -> Result<ClipboardChange, PlatformError> {
        self.rx.recv().await.unwrap_or(Err(PlatformError::Closed))
    }

    fn set_max_bytes(&mut self, max_bytes: usize) {
        self.shared.lock().unwrap().max_bytes = Some(max_bytes);
    }

    fn max_bytes_updater(&self) -> Option<Arc<dyn Fn(usize) + Send + Sync>> {
        let shared = self.shared.clone();
        Some(Arc::new(move |max_bytes| {
            shared.lock().unwrap().max_bytes = Some(max_bytes);
        }))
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
