//! Fast-control frame channel: one bounded send queue, batched writer, framed reader.
//!
//! Read and write run as independent background tasks over a split transport stream.
//! Sending uses `try_send`: when the bounded queue is full the caller treats the
//! stalled peer as disconnected instead of blocking the pool loop or other peers.

use std::net::SocketAddr;

use kvm_event::DeviceId;
use kvm_proto::{Frame, HEADER_LEN, decode_header, decode_payload};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::SendError;

pub const DEFAULT_SEND_QUEUE: usize = 4096;
pub const DEFAULT_RECV_QUEUE: usize = 4096;
pub const DEFAULT_WRITE_BATCH_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone)]
pub struct PeerLinkConfig {
    pub send_queue: usize,
    pub recv_queue: usize,
    pub write_batch_bytes: usize,
}

impl Default for PeerLinkConfig {
    fn default() -> Self {
        Self {
            send_queue: DEFAULT_SEND_QUEUE,
            recv_queue: DEFAULT_RECV_QUEUE,
            write_batch_bytes: DEFAULT_WRITE_BATCH_BYTES,
        }
    }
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

fn map_send_error(error: mpsc::error::TrySendError<Frame>) -> SendError {
    match error {
        mpsc::error::TrySendError::Full(_) => SendError::Full,
        mpsc::error::TrySendError::Closed(_) => SendError::Closed,
    }
}

/// Fast-control frame link to one peer device.
pub struct PeerLink {
    peer_id: DeviceId,
    peer_addr: SocketAddr,
    sender: PeerLinkSender,
    receiver: PeerLinkReceiver,
}

impl PeerLink {
    pub fn spawn<S>(stream: S, peer_id: DeviceId, peer_addr: SocketAddr, config: PeerLinkConfig) -> Self
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let (out_tx, mut out_rx) = mpsc::channel::<Frame>(config.send_queue.max(1));
        let (in_tx, in_rx) = mpsc::channel::<Frame>(config.recv_queue.max(1));

        let read_task = tokio::spawn(async move {
            let mut payload = Vec::new();
            loop {
                let mut header = [0u8; HEADER_LEN];
                if let Err(e) = reader.read_exact(&mut header).await {
                    debug!(%peer_addr, "fast link read ended: {e}");
                    return;
                }
                let (ty, len) = match decode_header(header) {
                    Ok(parts) => parts,
                    Err(e) => {
                        warn!(%peer_addr, "malformed fast frame, closing link: {e}");
                        return;
                    }
                };
                payload.resize(len, 0);
                if let Err(e) = reader.read_exact(&mut payload[..len]).await {
                    debug!(%peer_addr, "fast link read ended: {e}");
                    return;
                }
                match decode_payload(ty, &payload[..len]) {
                    Ok(frame) => {
                        if in_tx.send(frame).await.is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        warn!(%peer_addr, "malformed fast frame, closing link: {e}");
                        return;
                    }
                }
            }
        });

        let batch_limit = config.write_batch_bytes.max(1);
        let write_task = tokio::spawn(async move {
            let mut buf = Vec::with_capacity(batch_limit.min(4096));
            while let Some(first) = out_rx.recv().await {
                buf.clear();
                if let Err(err) = first.try_encode(&mut buf) {
                    warn!(%peer_addr, error = %err, "dropping unencodable fast frame");
                }
                while buf.len() < batch_limit {
                    match out_rx.try_recv() {
                        Ok(frame) => {
                            if let Err(err) = frame.try_encode(&mut buf) {
                                warn!(%peer_addr, error = %err, "dropping unencodable fast frame");
                            }
                        }
                        Err(_) => break,
                    }
                }
                if buf.is_empty() {
                    continue;
                }
                if let Err(e) = async {
                    writer.write_all(&buf).await?;
                    writer.flush().await
                }
                .await
                {
                    debug!(%peer_addr, "fast link write ended: {e}");
                    return;
                }
            }
            let _ = writer.shutdown().await;
        });

        let guard = std::sync::Arc::new(TaskGuard { tasks: vec![read_task, write_task] });
        let sender = PeerLinkSender { tx: out_tx, peer_id, _guard: guard.clone() };
        let receiver = PeerLinkReceiver { rx: in_rx, peer_id, guard };
        Self { peer_id, peer_addr, sender, receiver }
    }

    pub fn peer_id(&self) -> DeviceId {
        self.peer_id
    }

    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }

    pub fn sender(&self) -> PeerLinkSender {
        self.sender.clone()
    }

    pub fn receiver(&self) -> &PeerLinkReceiver {
        &self.receiver
    }

    pub fn try_send(&self, frame: Frame) -> Result<(), SendError> {
        self.sender.try_send(frame)
    }

    pub async fn recv(&mut self) -> Option<Frame> {
        self.receiver.recv().await
    }

    pub fn split(self) -> (PeerLinkSender, PeerLinkReceiver) {
        (self.sender, self.receiver)
    }
}

/// Cloneable fast-control sender handle.
#[derive(Clone)]
pub struct PeerLinkSender {
    tx: mpsc::Sender<Frame>,
    peer_id: DeviceId,
    _guard: std::sync::Arc<TaskGuard>,
}

impl PeerLinkSender {
    pub fn peer_id(&self) -> DeviceId {
        self.peer_id
    }

    pub fn try_send(&self, frame: Frame) -> Result<(), SendError> {
        self.tx.try_send(frame).map_err(map_send_error)
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// Receiving half of a fast-control link; kept alive by the same guard as its sender.
pub struct PeerLinkReceiver {
    rx: mpsc::Receiver<Frame>,
    peer_id: DeviceId,
    #[allow(dead_code)]
    guard: std::sync::Arc<TaskGuard>,
}

impl PeerLinkReceiver {
    pub fn peer_id(&self) -> DeviceId {
        self.peer_id
    }

    pub async fn recv(&mut self) -> Option<Frame> {
        self.rx.recv().await
    }
}
