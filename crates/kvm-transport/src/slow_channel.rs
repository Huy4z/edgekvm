//! Slow-data channel for **text clipboard** streaming, isolated from fast control.
//!
//! The receiving reader assembles chunks on the fly with `ClipboardStreamAssembler`,
//! enforcing `max_clipboard_bytes` at `DataStart` and on every chunk. Oversized
//! streams are rejected immediately, buffers are cleared, and a `DataReject` is
//! sent back without ever touching the fast-control stream.
//!
//! Both the outbound command queue and the inbound event queue are bounded. When the
//! event queue is full the reader stops consuming this slow link (closing the event
//! stream so `next_event()` ends instead of hanging) and logs a warning; the fast
//! control channel is never affected.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use kvm_core::ClipboardRejectReason;
use kvm_event::DeviceId;
use kvm_proto::slow::{SLOW_HEADER_LEN, decode_header, decode_payload};
use kvm_proto::{
    ClipboardStreamAssembler, ClipboardStreamError, ClipboardText, DEFAULT_CLIPBOARD_MAX_BYTES, MAX_SLOW_CHUNK_LEN,
    SlowFrame,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::{SendError, TransportError};

pub const DEFAULT_SLOW_SEND_QUEUE: usize = 64;
/// 慢通道完成/拒绝/错误通知队列上限（`SlowEvent`）。
/// 满时按有界背压策略丢弃该通知并记录告警，绝不阻塞读取任务或无限堆积大块剪贴板文本。
pub const DEFAULT_SLOW_EVENTS_QUEUE: usize = 8;
pub const DEFAULT_CLIPBOARD_CHUNK_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone)]
pub struct SlowLinkConfig {
    pub max_clipboard_bytes: usize,
    pub send_queue: usize,
    pub chunk_bytes: usize,
    pub events_queue: usize,
}

impl Default for SlowLinkConfig {
    fn default() -> Self {
        Self {
            max_clipboard_bytes: DEFAULT_CLIPBOARD_MAX_BYTES,
            send_queue: DEFAULT_SLOW_SEND_QUEUE,
            chunk_bytes: DEFAULT_CLIPBOARD_CHUNK_BYTES,
            events_queue: DEFAULT_SLOW_EVENTS_QUEUE,
        }
    }
}

/// Completed, rejected, or malformed clipboard stream notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlowEvent {
    Completed(ClipboardText),
    Rejected { rev: u64, reason: ClipboardRejectReason },
    Error(ClipboardStreamError),
}

enum SlowCommand {
    Frame(SlowFrame),
    Flush(oneshot::Sender<()>),
}

struct TaskGuard {
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

fn map_try_send(error: mpsc::error::TrySendError<SlowCommand>) -> SendError {
    match error {
        mpsc::error::TrySendError::Full(_) => SendError::Full,
        mpsc::error::TrySendError::Closed(_) => SendError::Closed,
    }
}

/// Full-duplex slow-data link for one peer device.
pub struct SlowLink {
    peer_id: DeviceId,
    peer_addr: SocketAddr,
    out_tx: mpsc::Sender<SlowCommand>,
    events_rx: mpsc::Receiver<SlowEvent>,
    buffered: Arc<AtomicUsize>,
    chunk_bytes: usize,
    _guard: Arc<TaskGuard>,
}

impl SlowLink {
    pub fn spawn<S>(stream: S, peer_id: DeviceId, peer_addr: SocketAddr, config: SlowLinkConfig) -> Self
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let (out_tx, mut out_rx) = mpsc::channel::<SlowCommand>(config.send_queue.max(1));
        let events_cap = config.events_queue.clamp(1, crate::peer_pool::MAX_QUEUE_CAPACITY);
        let (events_tx, events_rx) = mpsc::channel::<SlowEvent>(events_cap);
        let buffered = Arc::new(AtomicUsize::new(0));
        let reply_tx = out_tx.clone();
        let reader_buffered = buffered.clone();
        let max_bytes = config.max_clipboard_bytes;

        let read_task = tokio::spawn(async move {
            let mut assembler = ClipboardStreamAssembler::with_max_bytes(max_bytes);
            let mut rejecting_rev: Option<u64> = None;
            loop {
                let mut header = [0u8; SLOW_HEADER_LEN];
                if let Err(e) = reader.read_exact(&mut header).await {
                    debug!(%peer_addr, "slow link read ended: {e}");
                    return;
                }
                let (ty, len) = match decode_header(header) {
                    Ok(parts) => parts,
                    Err(e) => {
                        warn!(%peer_addr, "malformed slow frame, closing link: {e}");
                        return;
                    }
                };
                let mut payload = vec![0u8; len];
                if let Err(e) = reader.read_exact(&mut payload).await {
                    debug!(%peer_addr, "slow link read ended: {e}");
                    return;
                }
                let frame = match decode_payload(ty, &payload) {
                    Ok(frame) => frame,
                    Err(e) => {
                        warn!(%peer_addr, "malformed slow frame, closing link: {e}");
                        return;
                    }
                };
                match frame {
                    SlowFrame::DataReject { rev, reason } => {
                        if !push_event(&events_tx, SlowEvent::Rejected { rev, reason }, peer_addr) {
                            return;
                        }
                    }
                    SlowFrame::DataStart { rev, owner, total_len, sha256 } => {
                        rejecting_rev = None;
                        let result = assembler.push(SlowFrame::DataStart { rev, owner, total_len, sha256 });
                        reader_buffered.store(assembler.buffered_len(), Ordering::Relaxed);
                        if !report_result(rev, result, &reply_tx, &events_tx, &mut rejecting_rev, peer_addr) {
                            return;
                        }
                    }
                    SlowFrame::DataChunk { rev, seq, data } => {
                        if rejecting_rev == Some(rev) {
                            continue;
                        }
                        let result = assembler.push(SlowFrame::DataChunk { rev, seq, data });
                        reader_buffered.store(assembler.buffered_len(), Ordering::Relaxed);
                        if !report_result(rev, result, &reply_tx, &events_tx, &mut rejecting_rev, peer_addr) {
                            return;
                        }
                    }
                    SlowFrame::DataEnd { rev } => {
                        if rejecting_rev == Some(rev) {
                            rejecting_rev = None;
                            continue;
                        }
                        let result = assembler.push(SlowFrame::DataEnd { rev });
                        reader_buffered.store(assembler.buffered_len(), Ordering::Relaxed);
                        if !report_result(rev, result, &reply_tx, &events_tx, &mut rejecting_rev, peer_addr) {
                            return;
                        }
                    }
                }
            }
        });

        let write_task = tokio::spawn(async move {
            while let Some(command) = out_rx.recv().await {
                match command {
                    SlowCommand::Frame(frame) => {
                        let mut buf = Vec::with_capacity(SLOW_HEADER_LEN + 64);
                        if let Err(e) = frame.try_encode(&mut buf) {
                            warn!(%peer_addr, "failed to encode slow frame: {e}");
                            return;
                        }
                        if let Err(e) = async {
                            writer.write_all(&buf).await?;
                            writer.flush().await
                        }
                        .await
                        {
                            debug!(%peer_addr, "slow link write ended: {e}");
                            return;
                        }
                    }
                    SlowCommand::Flush(ack) => {
                        let _ = ack.send(());
                    }
                }
            }
            let _ = writer.shutdown().await;
        });

        let guard = Arc::new(TaskGuard { tasks: vec![read_task, write_task] });
        Self {
            peer_id,
            peer_addr,
            out_tx,
            events_rx,
            buffered,
            chunk_bytes: config.chunk_bytes.clamp(1, MAX_SLOW_CHUNK_LEN),
            _guard: guard,
        }
    }

    pub fn peer_id(&self) -> DeviceId {
        self.peer_id
    }

    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }

    /// Bytes currently held by the receiving stream assembler (0 after reject/complete).
    pub fn buffered_bytes(&self) -> usize {
        self.buffered.load(Ordering::Relaxed)
    }

    pub fn try_send_frame(&self, frame: SlowFrame) -> Result<(), SendError> {
        self.out_tx.try_send(SlowCommand::Frame(frame)).map_err(map_try_send)
    }

    pub async fn send_frame(&self, frame: SlowFrame) -> Result<(), TransportError> {
        self.out_tx
            .send(SlowCommand::Frame(frame))
            .await
            .map_err(|_| TransportError::Protocol("slow channel closed".to_string()))
    }

    /// Wait until every previously queued slow frame has been written and flushed.
    pub async fn flush(&self) -> Result<(), TransportError> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.out_tx
            .send(SlowCommand::Flush(ack_tx))
            .await
            .map_err(|_| TransportError::Protocol("slow channel closed".to_string()))?;
        ack_rx.await.map_err(|_| TransportError::Protocol("slow writer closed".to_string()))
    }

    /// Stream a whole text clipboard payload in chunks, ending with a flush marker.
    pub async fn send_clipboard(&self, rev: u64, owner: DeviceId, data: &[u8]) -> Result<(), TransportError> {
        let total_len =
            u32::try_from(data.len()).map_err(|_| TransportError::Protocol("clipboard exceeds u32".to_string()))?;
        let sha256: [u8; 32] = Sha256::digest(data).into();
        self.send_frame(SlowFrame::DataStart { rev, owner, total_len, sha256 }).await?;
        for (seq, part) in data.chunks(self.chunk_bytes).enumerate() {
            self.send_frame(SlowFrame::DataChunk { rev, seq: seq as u32, data: part.to_vec() }).await?;
        }
        self.send_frame(SlowFrame::DataEnd { rev }).await?;
        self.flush().await
    }

    pub async fn next_event(&mut self) -> Option<SlowEvent> {
        self.events_rx.recv().await
    }

    pub fn try_next_event(&mut self) -> Option<SlowEvent> {
        self.events_rx.try_recv().ok()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn is_event_stream_closed(&self) -> bool {
        self.events_rx.is_closed()
    }

    pub fn close(self) {}
}

/// 尝试投递一条慢通道事件；返回 `false` 表示事件队列已满，调用方必须关闭本慢通道。
fn push_event(events_tx: &mpsc::Sender<SlowEvent>, event: SlowEvent, peer_addr: SocketAddr) -> bool {
    match events_tx.try_send(event) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            warn!(%peer_addr, "slow event queue full; closing slow channel due to backpressure");
            false
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            debug!(%peer_addr, "slow event consumer is gone; closing slow channel");
            false
        }
    }
}

/// 返回 `false` 表示事件队列已满导致慢通道必须关闭。
fn report_result(
    rev: u64,
    result: Result<Option<ClipboardText>, ClipboardStreamError>,
    reply_tx: &mpsc::Sender<SlowCommand>,
    events_tx: &mpsc::Sender<SlowEvent>,
    rejecting_rev: &mut Option<u64>,
    peer_addr: SocketAddr,
) -> bool {
    match result {
        Ok(Some(text)) => push_event(events_tx, SlowEvent::Completed(text), peer_addr),
        Ok(None) => true,
        Err(ClipboardStreamError::Rejected(reason)) => {
            let _ = reply_tx.try_send(SlowCommand::Frame(SlowFrame::DataReject { rev, reason }));
            *rejecting_rev = Some(rev);
            push_event(events_tx, SlowEvent::Rejected { rev, reason }, peer_addr)
        }
        Err(other) => push_event(events_tx, SlowEvent::Error(other), peer_addr),
    }
}
