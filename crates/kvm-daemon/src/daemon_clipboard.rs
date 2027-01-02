//! 文本剪贴板慢通道异步传输辅助：按需拉取、独立流式发送与超限拒绝，绝不阻塞鼠标快通道。

use std::sync::Arc;

use kvm_core::ClipboardRejectReason;
use kvm_event::DeviceId;
use kvm_proto::{ClipboardText, SlowFrame};
use kvm_transport::{PeerPool, SlowEvent, SlowLink};
use tokio::sync::mpsc;
use tracing::{debug, warn};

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

/// 在独立后台任务中打开慢通道并流式发送指定版本的本机纯文本剪贴板正文。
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

/// 在独立后台任务中向请求方发送慢通道拒绝帧（例如已关闭同步、找不到版本或超限）。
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

/// 在独立后台任务中接收一条入站慢通道上的剪贴板流并回传事件给主循环。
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
