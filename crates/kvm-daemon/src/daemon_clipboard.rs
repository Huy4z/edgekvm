//! 文本剪贴板慢通道异步传输辅助与独占后端 actor：
//! - 独立 actor 独占 `TextClipboard` 后端（不再跨 `.await` 持锁）；
//! - 字节上限与同步开关经独立原子配置更新，事件循环热路径更新永不阻塞；
//! - 禁用同步时立即取消/跳过在途与排队写入；提交写入前复核开关、版本与上限；
//! - 监听遇到终止错误时只上报一次并停止轮询 `next_change`，保持写入完成通道始终可用；
//! - `Drop` 自动取消 actor 任务，正常关停先调用后端 `shutdown().await` 再退出。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use kvm_core::ClipboardRejectReason;
use kvm_event::DeviceId;
use kvm_proto::{ClipboardText, SlowFrame};
use kvm_transport::{PeerPool, SlowEvent, SlowLink};
use tokio::sync::{Notify, mpsc};
use tracing::{debug, warn};

const ACTOR_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// 后台慢通道任务回传给主事件循环的结果。
pub(crate) enum ClipboardTaskEvent {
    Completed { text: ClipboardText },
    Rejected { from: DeviceId, rev: u64, reason: ClipboardRejectReason },
    Failed { from: DeviceId, reason: String },
    SlowDialFailed { to: DeviceId, reason: String },
}

/// 缓存本机最新一次可同步的剪贴板正文，确保按需拉取时返回与 `rev` 严格匹配的内容。
#[derive(Debug, Default)]
pub(crate) struct LocalClipboardCache {
    latest: Option<(u64, String)>,
}

impl LocalClipboardCache {
    pub(crate) fn store(&mut self, rev: u64, text: String) {
        self.latest = Some((rev, text));
    }

    pub(crate) fn get(&self, rev: u64) -> Option<String> {
        self.latest.as_ref().and_then(|(r, text)| if *r == rev { Some(text.clone()) } else { None })
    }
}

pub(crate) fn spawn_serve_clipboard(
    pool: Arc<PeerPool>,
    local_id: DeviceId,
    to: DeviceId,
    rev: u64,
    text: String,
    tx: mpsc::UnboundedSender<ClipboardTaskEvent>,
) {
    tokio::spawn(async move {
        let link = match pool.open_slow_channel(to).await {
            Ok(link) => link,
            Err(err) => {
                debug!(?to, rev, error = %err, "failed to open slow channel to serve clipboard");
                let _ = tx.send(ClipboardTaskEvent::SlowDialFailed { to, reason: err.to_string() });
                return;
            }
        };
        if let Err(err) = link.send_clipboard(rev, local_id, text.as_bytes()).await {
            debug!(?to, rev, error = %err, "failed to stream clipboard over slow channel");
        }
    });
}

pub(crate) fn spawn_reject_clipboard(
    pool: Arc<PeerPool>,
    to: DeviceId,
    rev: u64,
    reason: ClipboardRejectReason,
    tx: mpsc::UnboundedSender<ClipboardTaskEvent>,
) {
    tokio::spawn(async move {
        let link = match pool.open_slow_channel(to).await {
            Ok(link) => link,
            Err(err) => {
                debug!(?to, rev, error = %err, "failed to open slow channel to reject clipboard");
                let _ = tx.send(ClipboardTaskEvent::SlowDialFailed { to, reason: err.to_string() });
                return;
            }
        };
        if let Err(err) = link.send_frame(SlowFrame::DataReject { rev, reason }).await {
            debug!(?to, rev, error = %err, "failed to send clipboard reject frame");
            return;
        }
        let _ = link.flush().await;
    });
}

pub(crate) fn spawn_receive_slow_link(mut link: SlowLink, tx: mpsc::UnboundedSender<ClipboardTaskEvent>) {
    let from = link.peer_id();
    tokio::spawn(async move {
        let Some(event) = link.next_event().await else {
            return;
        };
        match event {
            SlowEvent::Completed(text) => {
                if text.owner != from {
                    warn!(?from, owner = ?text.owner, "dropping clipboard payload with mismatched owner");
                    let _ =
                        tx.send(ClipboardTaskEvent::Failed { from, reason: "clipboard owner mismatch".to_string() });
                    return;
                }
                let _ = tx.send(ClipboardTaskEvent::Completed { text });
            }
            SlowEvent::Rejected { rev, reason } => {
                let _ = tx.send(ClipboardTaskEvent::Rejected { from, rev, reason });
            }
            SlowEvent::Error(err) => {
                let _ = tx.send(ClipboardTaskEvent::Failed { from, reason: err.to_string() });
            }
        }
    });
}

/// 文本剪贴板后端事件（由独立 clipboard actor 回传主事件循环）。
pub(crate) enum ClipboardActorEvent {
    /// 外部剪贴板变化结果（含 `ClipboardTooLarge` 等错误）。
    Change(Result<kvm_platform::ClipboardChange, kvm_platform::PlatformError>),
    /// 一次异步、保序写入的实际执行结果。
    WriteDone {
        rev: u64,
        owner: DeviceId,
        sha256: [u8; 32],
        byte_len: usize,
        result: Result<(), kvm_platform::PlatformError>,
    },
    /// 排队/在途写入因禁用同步、被新版本覆盖或关停而跳过/取消。
    WriteSkipped { rev: u64, owner: DeviceId, sha256: [u8; 32] },
}

/// 一条待写入本机剪贴板的正文（`ApplyLocalClipboard` 的结果）。
pub(crate) struct ClipboardWriteJob {
    pub(crate) rev: u64,
    pub(crate) owner: DeviceId,
    pub(crate) sha256: [u8; 32],
    pub(crate) byte_len: usize,
    pub(crate) text: String,
}

#[derive(Clone, Copy)]
struct SkippedJobMeta {
    rev: u64,
    owner: DeviceId,
    sha256: [u8; 32],
}

/// 剪贴板后端控制句柄：不持有后端锁，所有配置更新与写入提交均同步无阻塞完成；
/// `Drop` 自动取消 actor 任务，杜绝异常路径任务泄漏。
pub(crate) struct ClipboardBackend {
    control: Arc<ClipboardControl>,
    platform_max_bytes: Option<Arc<dyn Fn(usize) + Send + Sync>>,
    actor: Option<tokio::task::JoinHandle<()>>,
}

impl ClipboardBackend {
    pub(crate) fn spawn<B>(
        backend: B,
        initial_max_bytes: usize,
        initial_sync_enabled: bool,
        events_tx: mpsc::Sender<ClipboardActorEvent>,
    ) -> Self
    where
        B: kvm_platform::TextClipboard + 'static,
    {
        let platform_max_bytes = backend.max_bytes_updater();
        let control = ClipboardControl::new(initial_max_bytes, initial_sync_enabled);
        let actor = tokio::spawn(run_clipboard_actor(backend, control.clone(), events_tx));
        Self { control, platform_max_bytes, actor: Some(actor) }
    }

    /// 提交一次异步、保序、有界的剪贴板写入（同步返回，不阻塞事件循环）。
    pub(crate) fn submit_write(&self, job: ClipboardWriteJob) {
        self.control.submit(job);
    }

    /// 原子更新剪贴板字节上限（永不阻塞事件循环，即使当前存在慢写入）。
    pub(crate) fn set_max_bytes(&self, max_bytes: usize) {
        if let Some(updater) = &self.platform_max_bytes {
            updater(max_bytes);
        }
        self.control.set_max_bytes(max_bytes);
    }

    /// 原子更新剪贴板同步开关：关闭时立即丢弃排队写入并取消在途慢写入。
    pub(crate) fn set_sync_enabled(&self, enabled: bool) {
        self.control.set_sync_enabled(enabled);
    }

    /// 优雅停止 actor 并等待其完成后端关闭（带明确超时边界，超时后强制 abort）。
    pub(crate) async fn shutdown(&mut self) {
        self.control.close();
        if let Some(actor) = self.actor.take() {
            let abort_handle = actor.abort_handle();
            if tokio::time::timeout(ACTOR_SHUTDOWN_TIMEOUT, actor).await.is_err() {
                warn!("clipboard actor shutdown timed out; aborting task");
                abort_handle.abort();
            }
        }
    }
}

impl Drop for ClipboardBackend {
    fn drop(&mut self) {
        self.control.close();
        if let Some(actor) = self.actor.take() {
            actor.abort();
        }
    }
}

struct WriteQueueState {
    pending: Option<ClipboardWriteJob>,
    skipped: Vec<SkippedJobMeta>,
    latest_order: Option<(u64, [u8; 32])>,
    closed: bool,
}

struct ClipboardControl {
    max_bytes: AtomicUsize,
    config_seq: AtomicU64,
    sync_enabled: AtomicBool,
    state: std::sync::Mutex<WriteQueueState>,
    wake: Notify,
    cancel_write: Notify,
}

impl ClipboardControl {
    fn new(initial_max_bytes: usize, initial_sync_enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            max_bytes: AtomicUsize::new(initial_max_bytes),
            config_seq: AtomicU64::new(1),
            sync_enabled: AtomicBool::new(initial_sync_enabled),
            state: std::sync::Mutex::new(WriteQueueState {
                pending: None,
                skipped: Vec::new(),
                latest_order: None,
                closed: false,
            }),
            wake: Notify::new(),
            cancel_write: Notify::new(),
        })
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, WriteQueueState> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn submit(&self, job: ClipboardWriteJob) {
        {
            let mut state = self.lock_state();
            if state.closed || !self.sync_enabled.load(Ordering::SeqCst) {
                state.skipped.push(SkippedJobMeta { rev: job.rev, owner: job.owner, sha256: job.sha256 });
                self.wake.notify_one();
                return;
            }
            let incoming = (job.rev, job.owner.0);
            if state.latest_order.is_some_and(|latest| incoming < latest) {
                state.skipped.push(SkippedJobMeta { rev: job.rev, owner: job.owner, sha256: job.sha256 });
                self.wake.notify_one();
                return;
            }
            state.latest_order = Some(incoming);
            if let Some(prev) = state.pending.replace(job) {
                state.skipped.push(SkippedJobMeta { rev: prev.rev, owner: prev.owner, sha256: prev.sha256 });
            }
        }
        self.wake.notify_one();
    }

    fn set_max_bytes(&self, max_bytes: usize) {
        self.max_bytes.store(max_bytes, Ordering::SeqCst);
        self.config_seq.fetch_add(1, Ordering::SeqCst);
        self.wake.notify_one();
    }

    fn set_sync_enabled(&self, enabled: bool) {
        self.sync_enabled.store(enabled, Ordering::SeqCst);
        if !enabled {
            {
                let mut state = self.lock_state();
                if let Some(prev) = state.pending.take() {
                    state.skipped.push(SkippedJobMeta { rev: prev.rev, owner: prev.owner, sha256: prev.sha256 });
                }
            }
            self.cancel_write.notify_waiters();
            self.wake.notify_one();
        }
    }

    fn close(&self) {
        {
            let mut state = self.lock_state();
            state.closed = true;
            state.pending = None;
        }
        self.cancel_write.notify_waiters();
        self.wake.notify_waiters();
    }

    fn is_closed(&self) -> bool {
        self.lock_state().closed
    }

    fn is_sync_enabled(&self) -> bool {
        self.sync_enabled.load(Ordering::SeqCst)
    }

    fn is_job_superseded(&self, job: &ClipboardWriteJob) -> bool {
        let state = self.lock_state();
        state.latest_order.is_some_and(|latest| (job.rev, job.owner.0) < latest)
    }

    fn has_pending_work(&self) -> bool {
        let state = self.lock_state();
        state.pending.is_some() || !state.skipped.is_empty()
    }

    fn drain_skipped(&self) -> Vec<SkippedJobMeta> {
        let mut state = self.lock_state();
        std::mem::take(&mut state.skipped)
    }

    fn take_pending(&self) -> Option<ClipboardWriteJob> {
        self.lock_state().pending.take()
    }
}

async fn emit_skipped(control: &ClipboardControl, events_tx: &mpsc::Sender<ClipboardActorEvent>) -> bool {
    for meta in control.drain_skipped() {
        let ev = ClipboardActorEvent::WriteSkipped { rev: meta.rev, owner: meta.owner, sha256: meta.sha256 };
        if events_tx.send(ev).await.is_err() {
            return false;
        }
    }
    true
}

async fn run_clipboard_actor<B>(
    mut backend: B,
    control: Arc<ClipboardControl>,
    events_tx: mpsc::Sender<ClipboardActorEvent>,
) where
    B: kvm_platform::TextClipboard + 'static,
{
    let mut applied_config_seq: u64 = 0;
    let mut watch_stopped = false;

    loop {
        if control.is_closed() {
            break;
        }
        let desired_seq = control.config_seq.load(Ordering::SeqCst);
        if desired_seq != applied_config_seq {
            backend.set_max_bytes(control.max_bytes.load(Ordering::SeqCst));
            applied_config_seq = desired_seq;
        }
        if !emit_skipped(&control, &events_tx).await {
            break;
        }
        if let Some(job) = control.take_pending() {
            // 提交写入前复核开关、版本与字节上限。
            let max_bytes = control.max_bytes.load(Ordering::SeqCst);
            if !control.is_sync_enabled() || control.is_job_superseded(&job) {
                let ev = ClipboardActorEvent::WriteSkipped { rev: job.rev, owner: job.owner, sha256: job.sha256 };
                if events_tx.send(ev).await.is_err() {
                    break;
                }
                continue;
            }
            if job.byte_len > max_bytes {
                let ev = ClipboardActorEvent::WriteDone {
                    rev: job.rev,
                    owner: job.owner,
                    sha256: job.sha256,
                    byte_len: job.byte_len,
                    result: Err(kvm_platform::PlatformError::ClipboardTooLarge { byte_len: job.byte_len, max_bytes }),
                };
                if events_tx.send(ev).await.is_err() {
                    break;
                }
                continue;
            }
            let cancelled = control.cancel_write.notified();
            tokio::pin!(cancelled);
            cancelled.as_mut().enable();
            if !control.is_sync_enabled() || control.is_closed() {
                let ev = ClipboardActorEvent::WriteSkipped { rev: job.rev, owner: job.owner, sha256: job.sha256 };
                if events_tx.send(ev).await.is_err() {
                    break;
                }
                continue;
            }
            let outcome = tokio::select! {
                biased;
                _ = &mut cancelled => None,
                res = backend.write_text(&job.text) => Some(res),
            };
            let event = match outcome {
                None => ClipboardActorEvent::WriteSkipped { rev: job.rev, owner: job.owner, sha256: job.sha256 },
                Some(result) => ClipboardActorEvent::WriteDone {
                    rev: job.rev,
                    owner: job.owner,
                    sha256: job.sha256,
                    byte_len: job.byte_len,
                    result,
                },
            };
            if events_tx.send(event).await.is_err() {
                break;
            }
            continue;
        }
        let woke = control.wake.notified();
        tokio::pin!(woke);
        woke.as_mut().enable();
        if control.is_closed()
            || control.config_seq.load(Ordering::SeqCst) != applied_config_seq
            || control.has_pending_work()
        {
            continue;
        }
        tokio::select! {
            biased;
            _ = &mut woke => {}
            change = backend.next_change(), if !watch_stopped => {
                let is_terminal = matches!(
                    &change,
                    Err(err) if !matches!(err, kvm_platform::PlatformError::ClipboardTooLarge { .. })
                );
                if is_terminal {
                    watch_stopped = true;
                }
                if events_tx.send(ClipboardActorEvent::Change(change)).await.is_err() {
                    break;
                }
            }
        }
    }
    if let Err(err) = backend.shutdown().await {
        warn!(error = %err, "clipboard backend shutdown reported error");
    }
}
