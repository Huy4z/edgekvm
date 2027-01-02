//! 信任名单锁助手与持久化确认等待（零 `unsafe`）。
//!
//! - `lock_trust_read` / `lock_trust_write`：锁中毒时恢复并告警，不静默吞掉安全状态变更；
//! - `retry_and_flush_trust_async` / `await_trust_persist`：在阻塞线程池等待信任快照真正落盘，
//!   不持有信任库读锁、不占用事件循环工作线程，提交或落盘失败均如实返回给调用方。

use kvm_transport::{PendingTrustWrite, SharedTrustStore, TransportError};
use tracing::warn;

pub(crate) fn lock_trust_read(trust: &SharedTrustStore) -> std::sync::RwLockReadGuard<'_, kvm_transport::TrustStore> {
    match trust.read() {
        Ok(guard) => guard,
        Err(poisoned) => {
            warn!("trust store read lock poisoned; recovering inner state");
            poisoned.into_inner()
        }
    }
}

pub(crate) fn lock_trust_write(trust: &SharedTrustStore) -> std::sync::RwLockWriteGuard<'_, kvm_transport::TrustStore> {
    match trust.write() {
        Ok(guard) => guard,
        Err(poisoned) => {
            warn!("trust store write lock poisoned; recovering inner state");
            poisoned.into_inner()
        }
    }
}

/// 关闭路径或恢复重试：若有未提交脏变更或上次写盘失败则先重提交完整快照，再在锁外等待落盘。
pub(crate) async fn retry_and_flush_trust_async(trust: SharedTrustStore) -> Result<(), TransportError> {
    let pending = {
        let mut guard = lock_trust_write(&trust);
        guard.retry_if_dirty()?
    };
    if let Some(pending) = pending {
        tokio::task::spawn_blocking(move || pending.wait())
            .await
            .unwrap_or_else(|err| Err(TransportError::TrustStore(format!("trust flush task failed: {err}"))))?;
    }
    Ok(())
}

/// 若存在未落盘脏状态或上次写盘失败，则在短暂写锁内重新提交完整当前快照（不阻塞等待磁盘）。
pub(crate) fn maybe_retry_dirty_trust(trust: &SharedTrustStore) {
    let dirty = lock_trust_read(trust).is_dirty();
    if !dirty {
        return;
    }
    let mut store = lock_trust_write(trust);
    if let Err(err) = store.retry_if_dirty() {
        warn!(error = %err, "retry submitting dirty trust store snapshot failed");
    }
}

/// 等待信任名单某次变更真正落盘：在阻塞线程池中等待，不占用事件循环工作线程，也不持信任库锁。
pub(crate) async fn await_trust_persist(pending: Option<PendingTrustWrite>) -> Result<(), anyhow::Error> {
    let Some(pending) = pending else { return Ok(()) };
    tokio::task::spawn_blocking(move || pending.wait())
        .await
        .unwrap_or_else(|err| Err(TransportError::TrustStore(format!("trust flush task failed: {err}"))))
        .map_err(anyhow::Error::from)
}
