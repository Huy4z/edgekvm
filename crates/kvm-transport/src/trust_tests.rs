//! `trust` 与 `AsyncTrustWriter` 的单元测试（每测试独立临时目录，覆盖失败、恢复、排空与确定性交错）。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Barrier, Condvar, Mutex};
use std::time::Duration;

use super::*;
use crate::trust_writer::AsyncTrustWriter;

/// 每条测试分配完全独立的临时目录，避免并发测试互相删除目录。
struct TestDir(PathBuf);

impl TestDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("edgekvm-trust-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn peer(id: u8, addr: &str) -> TrustedPeer {
    TrustedPeer {
        device_id: DeviceId([id; 32]),
        display_name: format!("device-{id}"),
        last_addrs: vec![addr.parse().unwrap()],
        paired_at_unix: 100,
        revoked: false,
    }
}

#[test]
fn persists_atomically_and_keeps_tombstone_until_re_pair() {
    let dir = TestDir::new("tombstone");
    let path = dir.file("trusted_peers.json");
    let writer = Arc::new(AsyncTrustWriter::spawn(&path).unwrap());
    let mut store = TrustStore::open_with_writer(&path, writer.clone()).unwrap();
    store.upsert_trusted(peer(1, "192.168.1.5:24800")).unwrap();
    assert!(store.is_trusted(DeviceId([1; 32])));
    assert_eq!(store.trusted_fingerprints(), vec![Fingerprint([1; 32])]);
    writer.flush().unwrap();
    assert!(path.exists());

    let reopened = TrustStore::open(&path).unwrap();
    assert!(reopened.is_trusted(DeviceId([1; 32])));

    store.revoke(DeviceId([1; 32])).unwrap();
    assert!(!store.is_trusted(DeviceId([1; 32])));
    assert!(store.trusted_fingerprints().is_empty());

    // 普通 upsert 不能静默复活墓碑。
    store.upsert_trusted(peer(1, "192.168.1.9:24800")).unwrap();
    assert!(!store.is_trusted(DeviceId([1; 32])));

    store.clear_revocation_on_re_pair(DeviceId([1; 32])).unwrap();
    assert!(store.is_trusted(DeviceId([1; 32])));

    assert!(store.update_addrs_verified(DeviceId([1; 32]), "192.168.1.77:24800".parse().unwrap()).is_ok());
    let p = store.peer(DeviceId([1; 32])).unwrap();
    assert_eq!(p.last_addrs[0], "192.168.1.77:24800".parse().unwrap());
    assert!(store.update_addrs_verified(DeviceId([9; 32]), "192.168.1.77:24800".parse().unwrap()).is_err());
    writer.flush().unwrap();
    let reloaded = TrustStore::open(&path).unwrap();
    assert_eq!(reloaded.peer(DeviceId([1; 32])).unwrap().last_addrs[0], "192.168.1.77:24800".parse().unwrap());
}

#[test]
fn async_writer_persists_latest_snapshot_without_blocking_and_rejects_mismatched_path() {
    let dir = TestDir::new("async-writer");
    let path = dir.file("trusted_peers.json");
    let other_path = dir.file("other_store.json");
    let writer = Arc::new(AsyncTrustWriter::spawn(&path).unwrap());
    // 单路径写者拒绝不匹配路径，避免不同文件相互覆写单槽。
    assert!(writer.write(&other_path, b"{}").is_err());

    let mut store = TrustStore::open_with_writer(&path, writer.clone()).unwrap();
    for id in 1u8..=16 {
        store.upsert_trusted(peer(id, &format!("192.168.1.{id}:24800"))).unwrap();
    }
    writer.flush().unwrap();
    let reloaded = TrustStore::open(&path).unwrap();
    for id in 1u8..=16 {
        assert!(reloaded.is_trusted(DeviceId([id; 32])));
    }
}

#[test]
fn revoked_peer_address_cache_cannot_be_refreshed() {
    let dir = TestDir::new("revoked-addr");
    let path = dir.file("trusted_peers.json");
    let mut store = TrustStore::open(&path).unwrap();
    store.upsert_trusted(peer(2, "192.168.1.6:24800")).unwrap();
    store.revoke(DeviceId([2; 32])).unwrap();
    assert!(store.update_addrs_verified(DeviceId([2; 32]), "192.168.1.8:24800".parse().unwrap()).is_err());
}

#[test]
fn atomic_replace_keeps_previous_file_on_failure_and_cleans_temp() {
    let dir = TestDir::new("atomic-replace");
    let path = dir.file("trusted_peers.json");
    fs::write(&path, b"old-content").unwrap();

    let bad_tmp = dir.0.join("missing-dir").join("nope.tmp");
    let err = replace_file(&bad_tmp, &path).unwrap_err();
    assert!(err.kind() == std::io::ErrorKind::NotFound || err.kind() == std::io::ErrorKind::Other);
    assert_eq!(fs::read(&path).unwrap(), b"old-content", "failed replace must keep previous file intact");

    let tmp = dir.file(".trusted_peers.json.1.1.tmp");
    fs::write(&tmp, b"new-content").unwrap();
    replace_file(&tmp, &path).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"new-content");
    assert!(!tmp.exists(), "temp file must be renamed away");
}

#[test]
fn atomic_write_serializes_full_snapshot_and_leaves_no_temp_files() {
    let dir = TestDir::new("atomic-write");
    let path = dir.file("trusted_peers.json");
    let mut store = TrustStore::open(&path).unwrap();
    store.upsert_trusted(peer(3, "192.168.1.30:24800")).unwrap();
    store.upsert_trusted(peer(4, "192.168.1.31:24800")).unwrap();
    let leftovers: Vec<String> = fs::read_dir(&dir.0)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp") || name.ends_with(".bak"))
        .collect();
    assert!(leftovers.is_empty(), "unexpected temp files left behind: {leftovers:?}");
    let reloaded = TrustStore::open(&path).unwrap();
    assert!(reloaded.is_trusted(DeviceId([3; 32])) && reloaded.is_trusted(DeviceId([4; 32])));
}

#[test]
fn real_async_writer_propagates_failure_recovers_on_retry_and_drains_on_drop() {
    let dir = TestDir::new("async-fail-drain");
    let path = dir.file("trusted_peers.json");
    let fail = Arc::new(AtomicBool::new(false));
    let fail_in = fail.clone();
    let writer = Arc::new(
        AsyncTrustWriter::spawn_with_writer(
            &path,
            Box::new(move |p, bytes| {
                if fail_in.load(Ordering::SeqCst) {
                    Err(std::io::Error::other("simulated disk full"))
                } else {
                    atomic_write(p, bytes)
                }
            }),
        )
        .unwrap(),
    );
    let mut store = TrustStore::open_with_writer(&path, writer.clone()).unwrap();

    // 正常写入并确认。
    store.upsert_trusted(peer(5, "192.168.1.40:24800")).unwrap();
    store.wait_committed().unwrap();
    assert!(store.is_trusted(DeviceId([5; 32])));

    // 注入真实异步写盘失败：内存撤销立即生效，但 wait_committed 与 flush 必须报错且保留脏状态。
    fail.store(true, Ordering::SeqCst);
    store.revoke(DeviceId([5; 32])).unwrap();
    assert!(!store.is_trusted(DeviceId([5; 32])));
    assert!(store.wait_committed().is_err(), "wait_committed must report async disk failure");
    assert!(store.flush().is_err(), "flush must report async disk failure");
    assert!(store.is_dirty(), "failed async write must keep dirty state for retry");

    // 磁盘恢复：retry_if_dirty 重新提交完整快照并成功落盘（撤销墓碑持久化）。
    fail.store(false, Ordering::SeqCst);
    let retry = store.retry_if_dirty().unwrap().expect("dirty store must resubmit");
    retry.wait().unwrap();
    drop(retry);
    assert!(!store.is_dirty());

    // 再次写入新设备且不显式 flush，直接 drop 最后一个 writer + store 引用：Drop 必须排空末次快照。
    store.upsert_trusted(peer(6, "192.168.1.60:24800")).unwrap();
    drop(store);
    drop(writer);

    let reloaded = TrustStore::open(&path).unwrap();
    assert!(!reloaded.is_trusted(DeviceId([5; 32])), "revocation tombstone must persist after recovery");
    assert!(reloaded.is_trusted(DeviceId([6; 32])), "pending snapshot must drain on AsyncTrustWriter drop");
}

#[test]
fn deterministic_interleaving_keeps_trust_versions_ordered_and_flush_never_hangs() {
    let dir = TestDir::new("interleave");
    let path = dir.file("trusted_peers.json");
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let gate_in = gate.clone();

    let writer = Arc::new(
        AsyncTrustWriter::spawn_with_writer(
            &path,
            Box::new(move |p, bytes| {
                let (lock, cv) = &*gate_in;
                let mut open = lock.lock().unwrap();
                while !*open {
                    open = cv.wait(open).unwrap();
                }
                atomic_write(p, bytes)
            }),
        )
        .unwrap(),
    );

    let barrier = Arc::new(Barrier::new(4));
    let submitted: Arc<Mutex<Vec<(u64, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let mut threads = Vec::new();
    for worker in 0..4u64 {
        let w = writer.clone();
        let b = barrier.clone();
        let p = path.clone();
        let sub = submitted.clone();
        threads.push(std::thread::spawn(move || {
            b.wait();
            for i in 0..16u64 {
                let payload = format!(r#"{{"version":1,"tag":"w{worker}-i{i}"}}"#);
                let ver = w.write(&p, payload.as_bytes()).unwrap();
                sub.lock().unwrap().push((ver, payload));
            }
        }));
    }
    for t in threads {
        t.join().unwrap();
    }

    let (_, max_payload) = submitted.lock().unwrap().iter().max_by_key(|(v, _)| *v).cloned().unwrap();
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let w_flush = writer.clone();
    std::thread::spawn(move || {
        let _ = done_tx.send(w_flush.flush());
    });
    done_rx.recv_timeout(Duration::from_secs(2)).expect("flush must not hang").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), max_payload, "highest version must win on disk without rollback");
}

#[test]
fn poison_recovery_logs_warning_on_read_and_write() {
    #[derive(Clone, Default)]
    struct SharedBuf(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buf = SharedBuf::default();
    let writer_buf = buf.clone();
    let make_writer = move || writer_buf.clone();
    let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(make_writer).finish();

    let dir = TestDir::new("poison-warn");
    let path = dir.file("trust.json");
    let mut store = TrustStore::open(&path).unwrap();
    store.upsert_trusted(peer(4, "192.168.1.11:24800")).unwrap();
    let trust: SharedTrustStore = Arc::new(RwLock::new(store));
    let poison_target = trust.clone();
    let _ = std::thread::spawn(move || {
        let _guard = poison_target.write().unwrap();
        panic!("intentional poison for warn log regression");
    })
    .join();
    tracing::subscriber::with_default(subscriber, || {
        assert!(read_trust_store(&trust).is_trusted(DeviceId([4; 32])));
        write_trust_store(&trust).revoke(DeviceId([4; 32])).unwrap();
    });
    let logs = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("WARN") && logs.contains("poisoned"), "expected poison recovery WARN logs, got: {logs:?}");
}
