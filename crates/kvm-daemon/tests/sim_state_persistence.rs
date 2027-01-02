//! 场景 5：持久化异步化、关停屏障、撤销热路径不阻塞、失败重试与落盘确认验证（H3）。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod sim_harness;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use kvm_core::FocusMode;
use kvm_daemon::{DAEMON_STATE_FILE, DaemonEvent, DaemonStateFile, RoutingPatch, StatePersister, TRUST_STORE_FILE};
use kvm_event::InputEvent;
use kvm_transport::{AsyncTrustWriter, InMemoryDiscoveryHub, TrustStore};
use sim_harness::{
    SimNode, arrange_horizontal_line, default_screen_1080p, fast_sim_config, pair_nodes, temp_config_dir,
    wait_group_converged, wait_until,
};

struct Gate {
    open: Mutex<bool>,
    started: Mutex<usize>,
    cv: Condvar,
}

impl Gate {
    fn new(initially_open: bool) -> Arc<Self> {
        Arc::new(Self { open: Mutex::new(initially_open), started: Mutex::new(0), cv: Condvar::new() })
    }

    fn enter_and_wait(&self) {
        {
            let mut n = self.started.lock().unwrap();
            *n += 1;
            self.cv.notify_all();
        }
        let mut open = self.open.lock().unwrap();
        while !*open {
            open = self.cv.wait(open).unwrap();
        }
    }

    fn wait_started(&self, min_count: usize, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut n = self.started.lock().unwrap();
        while *n < min_count {
            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return false;
            };
            let (guard, res) = self.cv.wait_timeout(n, rem).unwrap();
            n = guard;
            if res.timed_out() && *n < min_count {
                return false;
            }
        }
        true
    }

    fn set_open(&self, val: bool) {
        *self.open.lock().unwrap() = val;
        self.cv.notify_all();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_barrier_flushes_pending_final_snapshot_when_earlier_write_already_started() {
    let hub = InMemoryDiscoveryHub::new();
    let cfg_dir = temp_config_dir("sc5-shutdown-barrier");
    let state_path = cfg_dir.join(DAEMON_STATE_FILE);
    let gate = Gate::new(false);
    let gate_in = gate.clone();

    let persister = StatePersister::spawn_with_writer(
        state_path.clone(),
        Box::new(move |state, path| {
            gate_in.enter_and_wait();
            state.save_atomic(path).map_err(|e| e.to_string())
        }),
    )
    .unwrap();

    let cfg_a = fast_sim_config(cfg_dir.clone(), "Dev-Barrier");
    let a =
        SimNode::spawn_with_test_writers(&hub, cfg_a, vec![default_screen_1080p("main")], None, Some(persister)).await;

    // 第 1 次变更触发写盘，并用屏障确认写盘线程已开始执行第 1 份写入且被闸门卡住。
    a.handle.set_focus_mode(FocusMode::Follow).await.unwrap();
    assert!(gate.wait_started(1, Duration::from_secs(2)), "first write must have started and blocked at gate");

    // 写入已开始期间，继续提交最终快照（仍待写在单槽中）。
    a.handle
        .update_routing(RoutingPatch {
            focus_mode: Some(FocusMode::Click),
            edge_buffer: Some(true),
            clipboard_max_bytes: Some(2 * 1024 * 1024),
            ..RoutingPatch::default()
        })
        .await
        .unwrap();

    // 立刻关停：关停调用在写盘完成前绝不能提前回复成功。
    let handle = a.handle.clone();
    let mut shutdown_fut = tokio::spawn(async move { handle.shutdown().await });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut shutdown_fut).await.is_err(),
        "shutdown must not reply Ok before state flush finishes"
    );

    // 放行写盘闸门：关停完成后，磁盘与重启读回都必须是最后一份快照。
    gate.set_open(true);
    tokio::time::timeout(Duration::from_secs(3), shutdown_fut).await.unwrap().unwrap().unwrap();

    let persisted = DaemonStateFile::load_or_default(&state_path, "ignored").unwrap();
    assert_eq!(persisted.focus_mode, FocusMode::Click);
    assert!(persisted.edge_buffer);
    assert_eq!(persisted.clipboard_max_bytes, 2 * 1024 * 1024);

    let cfg_re = fast_sim_config(cfg_dir.clone(), "Dev-Barrier");
    let a_re = SimNode::spawn_with_config(&hub, cfg_re, vec![default_screen_1080p("main")]).await;
    let snap = a_re.handle.snapshot().await.unwrap();
    assert_eq!(snap.routing.focus_mode, FocusMode::Click);
    assert!(snap.routing.edge_buffer);
    assert_eq!(snap.clipboard_max_bytes, 2 * 1024 * 1024);
    a_re.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_trust_writer_disconnects_revoked_peer_immediately_and_keeps_other_peer_input_flowing() {
    let hub = InMemoryDiscoveryHub::new();
    let dir_a = temp_config_dir("sc5-slow-trust-a");
    let trust_path_a = dir_a.join(TRUST_STORE_FILE);
    let gate = Gate::new(true);
    let gate_in = gate.clone();

    let trust_writer = Arc::new(
        AsyncTrustWriter::spawn_with_writer(
            &trust_path_a,
            Box::new(move |path, bytes| {
                gate_in.enter_and_wait();
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(path, bytes)
            }),
        )
        .unwrap(),
    );

    let cfg_a = fast_sim_config(dir_a.clone(), "Dev-A");
    let a = SimNode::spawn_with_test_writers(&hub, cfg_a, vec![default_screen_1080p("main")], Some(trust_writer), None)
        .await;
    let b = SimNode::spawn(&hub, "sc5-slow-trust-b", "Dev-B").await;
    let c = SimNode::spawn(&hub, "sc5-slow-trust-c", "Dev-C").await;

    pair_nodes(&a, &b).await;
    pair_nodes(&a, &c).await;
    wait_group_converged(&[&a, &b, &c]).await;
    arrange_horizontal_line(&a, &[&a, &c, &b]).await;

    // 切焦点到 C，确认 A -> C 输入畅通。
    a.handle.switch_focus_to_device(c.id()).await.unwrap();
    wait_until("A focuses C", Duration::from_secs(3), || async {
        a.handle.snapshot().await.map(|s| s.routing.focused_device == c.id()).unwrap_or(false)
    })
    .await;

    // 关掉 A 的信任写盘闸门，再撤销 B。
    gate.set_open(false);
    let a_handle = a.handle.clone();
    let b_id = b.id();
    let mut remove_task = tokio::spawn(async move { a_handle.remove_device(b_id).await });

    // 1. 磁盘尚未落盘时，B 必须已经立即断连（不得等写盘后再断 PeerPool）。
    wait_until("B disconnected before trust disk write finishes", Duration::from_secs(3), || async {
        a.handle.snapshot().await.map(|s| !s.peers.iter().any(|p| p.device_id == b_id && p.online)).unwrap_or(false)
    })
    .await;
    // 2. remove_device 确认在落盘完成前绝不能提前返回。
    assert!(
        tokio::time::timeout(Duration::from_millis(120), &mut remove_task).await.is_err(),
        "remove_device must wait for durable trust commit before returning Ok"
    );
    // 3. 慢磁盘期间，A -> C 键盘输入继续流畅到达（事件循环未被阻塞）。
    let _ = c.injector.take();
    for code in 30u16..36 {
        a.capture.push_input(InputEvent::Key { code, pressed: true }).await;
        a.capture.push_input(InputEvent::Key { code, pressed: false }).await;
    }
    wait_until("C keeps receiving input during slow trust write", Duration::from_secs(3), || async {
        c.injector.snapshot().iter().filter(|e| matches!(e, InputEvent::Key { pressed: true, .. })).count() >= 6
    })
    .await;

    // 4. 放行磁盘闸门后，remove_device 返回 Ok 且磁盘已含撤销墓碑。
    gate.set_open(true);
    tokio::time::timeout(Duration::from_secs(3), remove_task).await.unwrap().unwrap().unwrap();
    let disk_trust = TrustStore::open(&trust_path_a).unwrap();
    assert!(!disk_trust.is_trusted(b_id), "revocation tombstone must be durable after remove_device returns");

    a.shutdown().await;
    b.shutdown().await;
    c.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn persistence_failures_block_pairing_completed_surface_errors_retry_and_propagate_on_shutdown() {
    let hub = InMemoryDiscoveryHub::new();
    let dir_a = temp_config_dir("sc5-fail-a");
    let trust_path_a = dir_a.join(TRUST_STORE_FILE);
    let state_path_a = dir_a.join(DAEMON_STATE_FILE);
    let fail_trust = Arc::new(AtomicBool::new(true));
    let fail_state = Arc::new(AtomicBool::new(false));
    let ft = fail_trust.clone();
    let fs_flag = fail_state.clone();

    let trust_writer = Arc::new(
        AsyncTrustWriter::spawn_with_writer(
            &trust_path_a,
            Box::new(move |path, bytes| {
                if ft.load(Ordering::SeqCst) {
                    return Err(std::io::Error::other("simulated trust disk full"));
                }
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(path, bytes)
            }),
        )
        .unwrap(),
    );
    let persister = StatePersister::spawn_with_writer(
        state_path_a.clone(),
        Box::new(move |state, path| {
            if fs_flag.load(Ordering::SeqCst) {
                return Err("simulated state disk full".into());
            }
            state.save_atomic(path).map_err(|e| e.to_string())
        }),
    )
    .unwrap();

    let cfg_a = fast_sim_config(dir_a.clone(), "Dev-A");
    let a = SimNode::spawn_with_test_writers(
        &hub,
        cfg_a,
        vec![default_screen_1080p("main")],
        Some(trust_writer),
        Some(persister),
    )
    .await;
    let b = SimNode::spawn(&hub, "sc5-fail-b", "Dev-B").await;

    // 1. 信任落盘失败时发起配对：A 绝不能发出 PairingCompleted，而是发出 PairingFailed。
    let mut a_events = a.handle.subscribe();
    let mut b_events = b.handle.subscribe();
    let init = a.handle.start_pairing(b.addr().to_string()).await.unwrap();
    let resp = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(DaemonEvent::PairingRequested(s)) = b_events.recv().await
                && s.peer_device_id == a.id()
            {
                return s;
            }
        }
    })
    .await
    .unwrap();
    a.handle.respond_pairing(init.session_id, true).await.unwrap();
    b.handle.respond_pairing(resp.session_id, true).await.unwrap();

    let outcome = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match a_events.recv().await {
                Ok(DaemonEvent::PairingCompleted { .. }) => return "completed",
                Ok(DaemonEvent::PairingFailed { .. }) => return "failed",
                Ok(_) => continue,
                Err(_) => continue,
            }
        }
    })
    .await
    .expect("A must report pairing persistence failure");
    assert_eq!(outcome, "failed", "PairingCompleted must never be emitted when trust persistence fails");

    // 2. 磁盘恢复后，脏标记驱动周期重试把完整当前快照落盘（B 进入磁盘信任名单）。
    fail_trust.store(false, Ordering::SeqCst);
    wait_until("dirty trust snapshot retried and persisted to disk", Duration::from_secs(3), || async {
        TrustStore::open(&trust_path_a).map(|s| s.is_trusted(b.id())).unwrap_or(false)
    })
    .await;

    // 3. 再次注入信任落盘失败后撤销 B：remove_device 必须向调用方报错。
    fail_trust.store(true, Ordering::SeqCst);
    assert!(a.handle.remove_device(b.id()).await.is_err(), "remove_device must surface trust write error");

    // 4. 注入状态落盘失败后关停：shutdown 必须等待 flush 并向调用方传播失败。
    fail_trust.store(false, Ordering::SeqCst);
    fail_state.store(true, Ordering::SeqCst);
    assert!(a.handle.shutdown().await.is_err(), "shutdown must propagate flush failure instead of replying Ok");

    // 信任库已在关停 flush 重试中恢复落盘，重启后验证 B 仍为已撤销状态。
    let disk_trust = TrustStore::open(&trust_path_a).unwrap();
    assert!(!disk_trust.is_trusted(b.id()), "revocation tombstone must persist after recovery and shutdown flush");
    assert!(disk_trust.peer(b.id()).is_some_and(|p| p.revoked));

    b.shutdown().await;
}
