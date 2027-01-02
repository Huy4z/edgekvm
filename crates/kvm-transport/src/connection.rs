//! 快通道有界发送队列的满/关闭错误类型（由 [`PeerLink`](crate::PeerLink) 与
//! [`PeerPool::try_send`](crate::PeerPool::try_send) 共用）。
//!
//! 旧 1:1 架构的单连接帧泵（`Connection`）已随对等 `PeerPool` 架构退役；此模块只保留
//! 该跨模块共享错误枚举。

/// 快控制帧发送失败的两种确定性结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// 有界发送队列已满（对端长时间不收，按 ADR-0003 视作背压断连）。
    Full,
    /// 连接已关闭。
    Closed,
}
