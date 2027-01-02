//! 信任名单的持久化写入后端：同步写盘与单路径、单槽异步写盘器（版本号与发布同临界区，绝不乱序）。
//!
//! 拆分自 `trust.rs` 以控制单文件行数；本模块不含 `unsafe`。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use crate::TransportError;

use super::trust::atomic_write;

/// 可注入的底层原子写文件函数（默认 [`atomic_write`]）。
pub type TrustWriteFn = Box<dyn Fn(&Path, &[u8]) -> std::io::Result<()> + Send + 'static>;

/// 落盘快照生成后的写入后端：同步（CLI/测试）或异步单写者队列（后台引擎）。
pub trait TrustWriter: Send + Sync + std::fmt::Debug {
    /// 接收序列化完成的 JSON 字节，返回本次提交的版本号（供 [`TrustWriter::wait_committed`] 确认）。
    fn write(&self, path: &Path, bytes: &[u8]) -> Result<u64, TransportError>;

    /// 阻塞等待版本 `version` 及之前的提交全部落盘并返回写入结果；同步写盘后端立即返回。
    fn wait_committed(&self, version: u64) -> Result<(), TransportError>;

    /// 非阻塞查询：`Ok(true)` 已落盘，`Ok(false)` 仍未完成。
    fn poll_committed(&self, version: u64) -> Result<bool, TransportError> {
        self.wait_committed(version).map(|()| true)
    }

    /// 最近一次落盘是否仍有未恢复的失败（供上层决定是否重提交完整当前快照）。
    fn has_unrecovered_error(&self) -> bool {
        false
    }

    /// 等待此前提交的写入全部落盘（关闭路径与测试使用）。
    fn flush(&self) -> Result<(), TransportError>;
}

/// 同步写盘：直接调用原子写文件（`TrustStore::open` 默认行为，也是 `tokio` 之外路径的兜底）。
#[derive(Debug)]
pub struct SyncTrustWriter;

impl TrustWriter for SyncTrustWriter {
    fn write(&self, path: &Path, bytes: &[u8]) -> Result<u64, TransportError> {
        atomic_write(path, bytes)
            .map(|()| 0)
            .map_err(|e| TransportError::TrustStore(format!("write {}: {e}", path.display())))
    }

    fn wait_committed(&self, _version: u64) -> Result<(), TransportError> {
        Ok(())
    }

    fn flush(&self) -> Result<(), TransportError> {
        Ok(())
    }
}

/// 异步写盘器内部状态：版本号分配与单槽快照发布位于同一互斥锁临界区内，杜绝乱序覆盖或回滚。
#[derive(Default)]
struct WriterShared {
    latest_version: u64,
    latest: Option<SnapshotSlot>,
    /// 已尝试落盘完成的最大版本号（含成功与失败）。
    written_version: u64,
    /// 已成功落盘的最大版本号。
    last_ok_version: u64,
    /// 最近一次未恢复的写盘错误；后续有更新快照成功写盘时清除。
    last_error: Option<String>,
    closed: bool,
}

struct SnapshotSlot {
    version: u64,
    bytes: Vec<u8>,
}

/// 单次提交的可克隆等待句柄。
#[derive(Clone)]
pub struct TrustCommit {
    writer: AsyncTrustWriter,
    version: u64,
}

impl TrustCommit {
    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn wait(&self) -> Result<(), TransportError> {
        self.writer.wait_committed(self.version)
    }

    pub fn poll_ready(&self) -> Result<bool, TransportError> {
        self.writer.poll_committed(self.version)
    }
}

/// 可在不持有 `TrustStore` 锁的前提下等待的持久化确认句柄。
#[derive(Clone)]
pub struct PendingTrustWrite {
    pub(crate) writer: Arc<dyn TrustWriter>,
    pub(crate) version: u64,
}

impl PendingTrustWrite {
    pub fn wait(&self) -> Result<(), TransportError> {
        self.writer.wait_committed(self.version)
    }

    pub fn poll_ready(&self) -> Result<bool, TransportError> {
        self.writer.poll_committed(self.version)
    }
}

/// 异步单路径、单写者信任名单写盘器：
/// - 绑定单一目标路径（拒绝写入不匹配路径，避免不同存储相互覆盖单槽）；
/// - 版本号分配与单槽发布在同一互斥锁内完成，避免锁外旧版本覆盖新快照导致 `flush` 永久等待或磁盘回滚；
/// - 唯一内部对象析构时通知写盘线程排空 `latest` 后退出并 `join`。
#[derive(Clone)]
pub struct AsyncTrustWriter {
    inner: Arc<AsyncTrustWriterInner>,
}

struct AsyncTrustWriterInner {
    path: PathBuf,
    state: Arc<(Mutex<WriterShared>, Condvar)>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl AsyncTrustWriter {
    /// 启动绑定到单一路径 `path` 的专用写盘线程（`edgekvm-trust-writer`）。
    pub fn spawn(path: impl Into<PathBuf>) -> Result<Self, TransportError> {
        Self::spawn_inner(path.into(), Box::new(atomic_write))
    }

    /// 测试用入口：注入可控写盘函数（慢写盘、失败与恢复、确定性交错测试）。
    #[cfg(any(test, feature = "test-utils"))]
    pub fn spawn_with_writer(path: impl Into<PathBuf>, writer: TrustWriteFn) -> Result<Self, TransportError> {
        Self::spawn_inner(path.into(), writer)
    }

    fn spawn_inner(path: PathBuf, writer: TrustWriteFn) -> Result<Self, TransportError> {
        let state = Arc::new((Mutex::new(WriterShared::default()), Condvar::new()));
        let worker_path = path.clone();
        let worker_state = state.clone();
        let handle = thread::Builder::new()
            .name("edgekvm-trust-writer".into())
            .spawn(move || run_trust_writer(worker_path, worker_state, writer))
            .map_err(|e| TransportError::TrustStore(format!("spawn trust writer thread: {e}")))?;
        Ok(Self { inner: Arc::new(AsyncTrustWriterInner { path, state, worker: Mutex::new(Some(handle)) }) })
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    fn state(&self) -> &Arc<(Mutex<WriterShared>, Condvar)> {
        &self.inner.state
    }

    /// 在同一临界区内分配递增版本号并发布最新快照（不阻塞）。
    pub fn commit(&self, path: &Path, bytes: Vec<u8>) -> Result<TrustCommit, TransportError> {
        if path != self.inner.path {
            return Err(TransportError::TrustStore(format!(
                "trust writer is bound to {}, refusing write to {}",
                self.inner.path.display(),
                path.display()
            )));
        }
        let version = {
            let (lock, cvar) = &**self.state();
            let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.closed {
                return Err(TransportError::TrustStore("trust writer thread exited".to_string()));
            }
            state.latest_version = state.latest_version.wrapping_add(1);
            let version = state.latest_version;
            state.latest = Some(SnapshotSlot { version, bytes });
            cvar.notify_all();
            version
        };
        Ok(TrustCommit { writer: self.clone(), version })
    }

    fn check_version_result(state: &WriterShared, version: u64) -> Option<Result<(), TransportError>> {
        if state.written_version >= version {
            if state.last_ok_version >= version {
                return Some(Ok(()));
            }
            let msg = state.last_error.clone().unwrap_or_else(|| "trust store write failed".to_string());
            return Some(Err(TransportError::TrustStore(msg)));
        }
        if state.closed {
            return Some(Err(TransportError::TrustStore("trust writer thread exited".to_string())));
        }
        None
    }

    fn poll_committed(&self, version: u64) -> Result<bool, TransportError> {
        let (lock, _) = &**self.state();
        let state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match Self::check_version_result(&state, version) {
            Some(Ok(())) => Ok(true),
            Some(Err(err)) => Err(err),
            None => Ok(false),
        }
    }

    fn wait_committed(&self, version: u64) -> Result<(), TransportError> {
        let (lock, cvar) = &**self.state();
        let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(res) = Self::check_version_result(&state, version) {
                return res;
            }
            state = cvar.wait(state).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

impl Drop for AsyncTrustWriterInner {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.state;
            let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            state.closed = true;
            cvar.notify_all();
        }
        if let Ok(mut guard) = self.worker.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

impl std::fmt::Debug for AsyncTrustWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncTrustWriter").field("path", &self.inner.path).finish()
    }
}

impl TrustWriter for AsyncTrustWriter {
    fn write(&self, path: &Path, bytes: &[u8]) -> Result<u64, TransportError> {
        let commit = self.commit(path, bytes.to_vec())?;
        Ok(commit.version())
    }

    fn wait_committed(&self, version: u64) -> Result<(), TransportError> {
        self.wait_committed(version)
    }

    fn poll_committed(&self, version: u64) -> Result<bool, TransportError> {
        self.poll_committed(version)
    }

    fn has_unrecovered_error(&self) -> bool {
        let (lock, _) = &**self.state();
        lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).last_error.is_some()
    }

    fn flush(&self) -> Result<(), TransportError> {
        let (lock, cvar) = &**self.state();
        let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let target = state.latest_version;
        loop {
            if state.latest.is_none() && state.written_version >= target {
                if target == 0 || state.last_ok_version >= target {
                    return Ok(());
                }
                let msg = state.last_error.clone().unwrap_or_else(|| "trust store flush failed".to_string());
                return Err(TransportError::TrustStore(msg));
            }
            if state.closed {
                if state.latest.is_some() || state.written_version < target {
                    return Err(TransportError::TrustStore(
                        "trust writer thread exited with pending snapshot".to_string(),
                    ));
                }
                if let Some(err) = &state.last_error {
                    return Err(TransportError::TrustStore(err.clone()));
                }
                return Ok(());
            }
            state = cvar.wait(state).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

fn run_trust_writer(path: PathBuf, state: Arc<(Mutex<WriterShared>, Condvar)>, writer: TrustWriteFn) {
    loop {
        let slot = {
            let (lock, cvar) = &*state;
            let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if let Some(slot) = shared.latest.take() {
                    break slot;
                }
                if shared.closed {
                    return;
                }
                shared = cvar.wait(shared).unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };
        let result = writer(&path, &slot.bytes);
        let (lock, cvar) = &*state;
        let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match result {
            Ok(()) => {
                shared.written_version = shared.written_version.max(slot.version);
                shared.last_ok_version = shared.last_ok_version.max(slot.version);
                shared.last_error = None;
            }
            Err(err) => {
                shared.written_version = shared.written_version.max(slot.version);
                shared.last_error = Some(format!("write {}: {err}", path.display()));
            }
        }
        cvar.notify_all();
        if shared.closed && shared.latest.is_none() {
            return;
        }
    }
}
