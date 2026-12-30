//! 把一条字节流包装成“发帧/收帧”两个通道。
//!
//! 读、写各开一个后台任务：
//! - 读任务里用 `read_exact` 读帧头和负载。`read_exact` 不能安全地放进 `select!` 里取消
//!   （可能读了半帧就被丢弃），所以单独成任务，主循环只从通道里取完整的帧。
//! - 写任务把积压的帧一次性编码、一次 `write_all`，减少 TLS 记录和系统调用次数。
//!
//! 主循环发送用 `try_send`：网络卡死时不会让主循环跟着阻塞（否则心跳超时也跑不了，
//! 键盘会一直处于被独占抓取的状态）。

use std::net::SocketAddr;

use kvm_proto::{Frame, HEADER_LEN, decode_header, decode_payload};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::debug;

use crate::Fingerprint;

/// 待发送队列上限。满了说明网络已经卡住很久，应当当作断线处理。
const SEND_QUEUE: usize = 4096;
const RECV_QUEUE: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// 发送队列已满（对端长时间不收）。
    Full,
    /// 连接已关闭。
    Closed,
}

pub struct Connection {
    pub peer_addr: SocketAddr,
    pub peer_fingerprint: Option<Fingerprint>,
    tx: mpsc::Sender<Frame>,
    rx: mpsc::Receiver<Frame>,
    tasks: Vec<JoinHandle<()>>,
}

impl Connection {
    pub(crate) fn spawn<S>(stream: S, peer_addr: SocketAddr, peer_fingerprint: Option<Fingerprint>) -> Self
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (mut rd, mut wr) = tokio::io::split(stream);
        let (out_tx, mut out_rx) = mpsc::channel::<Frame>(SEND_QUEUE);
        let (in_tx, in_rx) = mpsc::channel::<Frame>(RECV_QUEUE);

        let reader = tokio::spawn(async move {
            let mut payload = Vec::new();
            loop {
                let mut header = [0u8; HEADER_LEN];
                if let Err(e) = rd.read_exact(&mut header).await {
                    debug!("connection read ended: {e}");
                    return;
                }
                let (ty, len) = match decode_header(header) {
                    Ok(parts) => parts,
                    Err(e) => {
                        tracing::warn!("malformed frame from peer, closing: {e}");
                        return;
                    }
                };
                payload.resize(len, 0);
                if let Err(e) = rd.read_exact(&mut payload[..len]).await {
                    debug!("connection read ended: {e}");
                    return;
                }
                match decode_payload(ty, &payload[..len]) {
                    Ok(frame) => {
                        if in_tx.send(frame).await.is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        // 流式协议里一旦出现非法帧就无法重新对齐边界，只能断开。
                        tracing::warn!("malformed frame from peer, closing: {e}");
                        return;
                    }
                }
            }
        });

        let writer = tokio::spawn(async move {
            let mut buf = Vec::with_capacity(4096);
            while let Some(f) = out_rx.recv().await {
                buf.clear();
                f.encode(&mut buf);
                while buf.len() < 16 * 1024 {
                    match out_rx.try_recv() {
                        Ok(f) => f.encode(&mut buf),
                        Err(_) => break,
                    }
                }
                if let Err(e) = async {
                    wr.write_all(&buf).await?;
                    wr.flush().await
                }
                .await
                {
                    debug!("connection write ended: {e}");
                    return;
                }
            }
            let _ = wr.shutdown().await;
        });

        Self { peer_addr, peer_fingerprint, tx: out_tx, rx: in_rx, tasks: vec![reader, writer] }
    }

    /// 非阻塞发送一帧。
    pub fn try_send(&self, frame: Frame) -> Result<(), SendError> {
        self.tx.try_send(frame).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => SendError::Full,
            mpsc::error::TrySendError::Closed(_) => SendError::Closed,
        })
    }

    /// 接收下一帧；返回 `None` 表示连接已断开。可以安全地用在 `select!` 里。
    pub async fn recv(&mut self) -> Option<Frame> {
        self.rx.recv().await
    }

    /// 内存中的一对连接（测试用）：走真实的编解码和读写任务，只是不经过网卡。
    #[cfg(any(test, feature = "test-utils"))]
    pub fn pair() -> (Connection, Connection) {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let addr = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0));
        (Connection::spawn(a, addr, None), Connection::spawn(b, addr, None))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}
