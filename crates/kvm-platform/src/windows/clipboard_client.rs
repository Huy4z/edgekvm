//! Windows 剪贴板客户端句柄与共享状态（**零 `unsafe`**）：有界请求通道、原子最新值通知与有界超时关停。

use std::io;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::{Sender, channel};
use tokio::sync::oneshot;
use tracing::warn;

use super::clipboard_logic::{DEFAULT_MAX_CLIPBOARD_BYTES, LatestEventReceiver, latest_event_channel};
use super::clipboard_win32::{self, ClipboardRequest};
use crate::{ClipboardChange, PlatformError, TextClipboard};

/// 等待专用剪贴板 OS 线程退出的明确超时边界（绝不无限卡死关停，也绝不阻塞 Tokio 工作线程）。
const CLIPBOARD_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Windows 纯文本剪贴板实现，内部完成自写标记与序列号去重。
pub struct WindowsTextClipboard {
    rx: LatestEventReceiver<Result<ClipboardChange, PlatformError>>,
    shared: Arc<ClipboardShared>,
    requests_tx: Sender<ClipboardRequest>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// 跨线程共享的最小句柄状态（仅句柄、原子配置与退出条件变量，不持任何可变状态引用）。
pub(super) struct ClipboardShared {
    pub(super) hwnd: AtomicIsize,
    pub(super) self_format: AtomicU32,
    pub(super) woken: AtomicBool,
    pub(super) stop_requested: AtomicBool,
    pub(super) max_bytes: AtomicUsize,
    exited: (Mutex<bool>, Condvar),
}

impl ClipboardShared {
    pub(super) fn mark_exited(&self) {
        let (lock, cvar) = &self.exited;
        let mut exited = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *exited = true;
        cvar.notify_all();
    }

    pub(super) fn wait_exited_timeout(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &self.exited;
        let deadline = Instant::now() + timeout;
        let mut exited = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while !*exited {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, result) = cvar.wait_timeout(exited, remaining).unwrap_or_else(|poisoned| poisoned.into_inner());
            exited = guard;
            if result.timed_out() && !*exited {
                return false;
            }
        }
        true
    }
}

impl WindowsTextClipboard {
    pub fn open() -> Result<Self, PlatformError> {
        let (events_tx, rx) = latest_event_channel();
        let (requests_tx, requests_rx) = channel(clipboard_win32::REQUEST_QUEUE);
        let shared = Arc::new(ClipboardShared {
            hwnd: AtomicIsize::new(0),
            self_format: AtomicU32::new(0),
            woken: AtomicBool::new(false),
            stop_requested: AtomicBool::new(false),
            max_bytes: AtomicUsize::new(DEFAULT_MAX_CLIPBOARD_BYTES),
            exited: (Mutex::new(false), Condvar::new()),
        });
        let thread = clipboard_win32::spawn_clipboard_thread(shared.clone(), events_tx, requests_rx)
            .map_err(PlatformError::Io)?;
        Ok(Self { rx, shared, requests_tx, thread: Some(thread) })
    }

    fn signal_stop(&self) {
        self.shared.stop_requested.store(true, Ordering::SeqCst);
        let hwnd = self.shared.hwnd.swap(0, Ordering::SeqCst);
        if hwnd != 0 {
            let _ = clipboard_win32::post_stop(hwnd);
        }
    }

    async fn dispatch(&self, request: ClipboardRequest) -> Result<(), PlatformError> {
        if self.shared.stop_requested.load(Ordering::SeqCst) {
            return Err(PlatformError::Closed);
        }
        self.requests_tx.try_send(request).map_err(|err| match err {
            tokio::sync::mpsc::error::TrySendError::Full(_) => PlatformError::Backpressure,
            tokio::sync::mpsc::error::TrySendError::Closed(_) => PlatformError::Closed,
        })?;
        let hwnd = self.shared.hwnd.load(Ordering::SeqCst);
        if hwnd == 0 || self.shared.stop_requested.load(Ordering::SeqCst) {
            return Err(PlatformError::Closed);
        }
        if !clipboard_win32::post_wake(hwnd) && self.shared.hwnd.load(Ordering::SeqCst) == 0 {
            return Err(PlatformError::Closed);
        }
        Ok(())
    }
}

impl TextClipboard for WindowsTextClipboard {
    async fn read_text(&self) -> Result<Option<String>, PlatformError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.dispatch(ClipboardRequest::Read { reply: reply_tx }).await?;
        reply_rx.await.map_err(|_| PlatformError::Closed)?
    }

    async fn write_text(&mut self, text: &str) -> Result<(), PlatformError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.dispatch(ClipboardRequest::Write { text: text.to_owned(), reply: reply_tx }).await?;
        reply_rx.await.map_err(|_| PlatformError::Closed)?
    }

    async fn next_change(&mut self) -> Result<ClipboardChange, PlatformError> {
        self.rx.recv().await.ok_or(PlatformError::Closed)?
    }

    fn set_max_bytes(&mut self, max_bytes: usize) {
        let effective = if max_bytes == 0 { DEFAULT_MAX_CLIPBOARD_BYTES } else { max_bytes };
        self.shared.max_bytes.store(effective, Ordering::SeqCst);
    }

    fn max_bytes_updater(&self) -> Option<Arc<dyn Fn(usize) + Send + Sync>> {
        let shared = self.shared.clone();
        Some(Arc::new(move |max_bytes| {
            let effective = if max_bytes == 0 { DEFAULT_MAX_CLIPBOARD_BYTES } else { max_bytes };
            shared.max_bytes.store(effective, Ordering::SeqCst);
        }))
    }

    async fn shutdown(&mut self) -> Result<(), PlatformError> {
        self.signal_stop();
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        let shared = self.shared.clone();
        // 把线程退出等待移出 Tokio 工作线程，并施加明确超时与错误反馈边界。
        let exited = tokio::task::spawn_blocking(move || {
            if shared.wait_exited_timeout(CLIPBOARD_SHUTDOWN_TIMEOUT) {
                let _ = thread.join();
                true
            } else {
                false
            }
        })
        .await
        .map_err(|err| PlatformError::Io(io::Error::other(format!("clipboard shutdown waiter failed: {err}"))))?;
        if !exited {
            warn!(
                timeout_ms = CLIPBOARD_SHUTDOWN_TIMEOUT.as_millis() as u64,
                "Windows clipboard thread did not exit in time"
            );
            return Err(PlatformError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "Windows clipboard thread did not exit within shutdown timeout",
            )));
        }
        Ok(())
    }
}

impl Drop for WindowsTextClipboard {
    fn drop(&mut self) {
        self.signal_stop();
        let Some(thread) = self.thread.take() else {
            return;
        };
        let shared = self.shared.clone();
        if tokio::runtime::Handle::try_current().is_ok() {
            // 禁止在 Tokio 工作线程内阻塞 `join`：改用独立轻线程带超时收尾并打印告警。
            let _ = std::thread::Builder::new().name("edgekvm-win-clip-reaper".into()).spawn(move || {
                if shared.wait_exited_timeout(CLIPBOARD_SHUTDOWN_TIMEOUT) {
                    let _ = thread.join();
                } else {
                    warn!("Windows clipboard thread timed out during Drop cleanup");
                }
            });
        } else if shared.wait_exited_timeout(CLIPBOARD_SHUTDOWN_TIMEOUT) {
            let _ = thread.join();
        } else {
            warn!("Windows clipboard thread timed out during Drop cleanup");
        }
    }
}
