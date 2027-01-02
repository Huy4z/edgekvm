//! 后台引擎持久化落盘执行器：单路径、单写者、版本号与快照发布同临界区，绝不乱序或回滚。
//!
//! 设计要点：
//! - **单写入者、最新快照单槽**：版本号分配与单槽发布位于同一互斥锁临界区内，杜绝锁外旧版本
//!   覆盖新快照导致 `flush` 永久等待或磁盘回滚；
//! - **不阻塞 Tokio 工作线程**：提供 `flush_async()` 在阻塞线程池中等待落盘，事件循环只入队；
//! - **原子写语义**：复用 [`DaemonStateFile::save_atomic`]（同目录临时文件 + `fsync` + `fs::rename`）；
//! - **错误可见**：线程启动失败在 `spawn` 返回错误，写盘失败记录在状态中并由 `flush`/`flush_async` 透传。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use tracing::warn;

use crate::config::DaemonStateFile;

/// 可注入的状态写盘函数类型（默认 [`DaemonStateFile::save_atomic`]）。
pub type StateWriterFn = Box<dyn Fn(&DaemonStateFile, &Path) -> Result<(), String> + Send + 'static>;

/// 持久化执行器错误。
#[derive(Debug)]
pub struct PersistError(pub String);

impl std::fmt::Display for PersistError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for PersistError {}

struct PendingState {
    version: u64,
    state: Box<DaemonStateFile>,
}

#[derive(Default)]
struct WriterShared {
    latest_version: u64,
    pending: Option<PendingState>,
    written_version: u64,
    last_ok_version: u64,
    last_error: Option<String>,
    closed: bool,
}

struct PersistInner {
    shared: Arc<(Mutex<WriterShared>, Condvar)>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

/// 单路径、单写者持久化执行器：所有状态快照按提交顺序串行写盘（仅保留最新一份待写快照）。
#[derive(Clone)]
pub struct StatePersister {
    inner: Arc<PersistInner>,
    state_path: PathBuf,
}

impl StatePersister {
    /// 启动专用写盘线程；线程创建失败返回错误。
    pub fn spawn(state_path: PathBuf) -> Result<Self, PersistError> {
        Self::spawn_with_writer(state_path, Box::new(|state, path| state.save_atomic(path).map_err(|e| e.to_string())))
    }

    /// 以可注入的写盘函数启动执行器（测试用可控慢写盘/失败写盘/关停屏障）。
    pub fn spawn_with_writer(state_path: PathBuf, writer: StateWriterFn) -> Result<Self, PersistError> {
        let shared = Arc::new((Mutex::new(WriterShared::default()), Condvar::new()));
        let worker_path = state_path.clone();
        let worker_shared = shared.clone();
        let handle = thread::Builder::new()
            .name("edgekvm-state-writer".into())
            .spawn(move || run_writer(worker_path, worker_shared, writer))
            .map_err(|e| PersistError(format!("spawn state writer thread: {e}")))?;
        Ok(Self { inner: Arc::new(PersistInner { shared, worker: Mutex::new(Some(handle)) }), state_path })
    }

    /// 在同一临界区内分配递增版本号并发布最新快照（不阻塞调用方）。
    pub fn save(&self, state: DaemonStateFile) -> u64 {
        let (lock, cvar) = &*self.inner.shared;
        let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if shared.closed {
            warn!("state persister already closed; dropping snapshot");
            return 0;
        }
        shared.latest_version = shared.latest_version.wrapping_add(1);
        let version = shared.latest_version;
        shared.pending = Some(PendingState { version, state: Box::new(state) });
        cvar.notify_all();
        version
    }

    /// 等待当前已提交的最新版本落盘完成；返回写盘错误（若发生）。
    pub fn flush(&self) -> Result<(), PersistError> {
        let (lock, cvar) = &*self.inner.shared;
        let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let target = shared.latest_version;
        loop {
            if shared.written_version >= target && shared.pending.is_none() {
                if target == 0 || shared.last_ok_version >= target {
                    return Ok(());
                }
                let msg = shared.last_error.clone().unwrap_or_else(|| "state write failed".to_string());
                return Err(PersistError(msg));
            }
            if shared.closed {
                return Err(PersistError("state writer thread exited before flush".into()));
            }
            shared = cvar.wait(shared).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// 在 Tokio 阻塞线程池上等待落盘，绝不阻塞异步工作线程。
    pub async fn flush_async(&self) -> Result<(), PersistError> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.flush())
            .await
            .unwrap_or_else(|err| Err(PersistError(format!("state flush task failed: {err}"))))
    }
}

impl Drop for PersistInner {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut shared = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            shared.closed = true;
            cvar.notify_all();
        }
        if let Ok(mut guard) = self.worker.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

impl std::fmt::Debug for StatePersister {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatePersister").field("state_path", &self.state_path).finish()
    }
}

fn run_writer(state_path: PathBuf, shared: Arc<(Mutex<WriterShared>, Condvar)>, writer: StateWriterFn) {
    let (lock, cvar) = &*shared;
    loop {
        let (state, version) = {
            let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if let Some(pending) = guard.pending.take() {
                    break (pending.state, pending.version);
                }
                if guard.closed {
                    return;
                }
                guard = cvar.wait(guard).unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };
        let result = writer(&state, &state_path);
        let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match result {
            Ok(()) => {
                guard.written_version = guard.written_version.max(version);
                guard.last_ok_version = guard.last_ok_version.max(version);
                guard.last_error = None;
            }
            Err(err) => {
                guard.written_version = guard.written_version.max(version);
                guard.last_error = Some(format!("write {}: {err}", state_path.display()));
            }
        }
        cvar.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Barrier, Mutex as StdMutex};
    use std::time::Duration;

    use super::*;
    use crate::config::DaemonStateFile;
    use kvm_core::FocusMode;

    fn temp_state_path(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("edgekvm-persist-{tag}-{}-{n}", std::process::id())).join("daemon_state.json")
    }

    fn state_with(mode: FocusMode, display_name: &str) -> DaemonStateFile {
        let mut state = DaemonStateFile::default_for(display_name);
        state.focus_mode = mode;
        state
    }

    #[test]
    fn sequential_saves_preserve_order_and_last_snapshot_wins() {
        let path = temp_state_path("sequential");
        let persister = StatePersister::spawn(path.clone()).unwrap();
        let mut last_name = String::new();
        for i in 0..32u32 {
            let mode = if i % 2 == 0 { FocusMode::Follow } else { FocusMode::Click };
            let state = state_with(mode, &format!("dev-{i}"));
            last_name = state.display_name.clone();
            persister.save(state);
        }
        persister.flush().unwrap();
        let loaded = DaemonStateFile::load_or_default(&path, "ignored").unwrap();
        assert_eq!(loaded.display_name, last_name);
        assert_eq!(loaded.focus_mode, FocusMode::Click);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn deterministic_interleaving_keeps_versions_monotonic_and_flush_never_hangs() {
        let path = temp_state_path("interleave");
        let observed: Arc<StdMutex<Vec<(u64, String)>>> = Arc::new(StdMutex::new(Vec::new()));
        let gate = Arc::new((StdMutex::new(false), Condvar::new()));
        let obs_in = observed.clone();
        let gate_in = gate.clone();
        let target = path.clone();

        let persister = StatePersister::spawn_with_writer(
            path.clone(),
            Box::new(move |state, _p| {
                let (lock, cv) = &*gate_in;
                let mut open = lock.lock().unwrap();
                while !*open {
                    open = cv.wait(open).unwrap();
                }
                let seq = state.clipboard_max_bytes as u64;
                obs_in.lock().unwrap().push((seq, state.display_name.clone()));
                state.save_atomic(&target).map_err(|e| e.to_string())
            }),
        )
        .unwrap();

        // 4 个并发线程在同一起跑屏障后交错提交，各自记录版本号与名字映射。
        let barrier = Arc::new(Barrier::new(4));
        let submitted: Arc<StdMutex<Vec<(u64, String)>>> = Arc::new(StdMutex::new(Vec::new()));
        let mut handles = Vec::new();
        for w in 0..4u64 {
            let p = persister.clone();
            let b = barrier.clone();
            let sub = submitted.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                for i in 0..16u64 {
                    let name = format!("w{w}-i{i}");
                    let mut st = state_with(FocusMode::Follow, &name);
                    st.clipboard_max_bytes = (w * 100 + i) as usize;
                    let ver = p.save(st);
                    sub.lock().unwrap().push((ver, name));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        // 最大版本号对应的快照必须是最终落盘胜出的那一份，且 flush 在放行后立刻返回不死锁。
        let (_, max_name) = submitted.lock().unwrap().iter().max_by_key(|(v, _)| *v).cloned().unwrap();
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let p_flush = persister.clone();
        std::thread::spawn(move || {
            let _ = done_tx.send(p_flush.flush());
        });
        done_rx.recv_timeout(Duration::from_secs(2)).expect("flush must not hang").unwrap();
        let loaded = DaemonStateFile::load_or_default(&path, "ignored").unwrap();
        assert_eq!(loaded.display_name, max_name, "highest allocated version must win on disk without rollback");
        drop(persister);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn failed_writer_surfaces_error_and_recovers_on_subsequent_success() {
        let path = temp_state_path("fail-recover");
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let fail_in = fail.clone();
        let target = path.clone();
        let persister = StatePersister::spawn_with_writer(
            path.clone(),
            Box::new(move |state, _p| {
                if fail_in.load(Ordering::SeqCst) {
                    Err("simulated disk full".into())
                } else {
                    state.save_atomic(&target).map_err(|e| e.to_string())
                }
            }),
        )
        .unwrap();
        persister.save(state_with(FocusMode::Click, "v1"));
        let err = persister.flush().unwrap_err();
        assert!(err.0.contains("simulated disk full"));

        // 恢复后提交完整快照，flush 必须返回 Ok 且落盘为最新值。
        fail.store(false, Ordering::SeqCst);
        persister.save(state_with(FocusMode::Follow, "v2"));
        persister.flush().unwrap();
        let loaded = DaemonStateFile::load_or_default(&path, "ignored").unwrap();
        assert_eq!(loaded.display_name, "v2");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn dropped_persister_drains_pending_saves_before_exit() {
        let path = temp_state_path("drain");
        {
            let persister = StatePersister::spawn(path.clone()).unwrap();
            for i in 0..16u32 {
                persister.save(state_with(FocusMode::Click, &format!("drain-{i}")));
            }
        }
        let loaded = DaemonStateFile::load_or_default(&path, "ignored").unwrap();
        assert_eq!(loaded.display_name, "drain-15");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
