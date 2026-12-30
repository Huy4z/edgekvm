//! 场景 4：大段纯文本剪贴板按需慢通道拉取不阻塞鼠标快通道、超 4 MB 跳过、
//! 第三方剪贴板历史工具回写下的双层防回环，以及 4 台设备群组的热拔插与持久化重启恢复。

mod sim_harness;

use std::time::{Duration, Instant};

use kvm_core::{FocusMode, LocalSwitches};
use kvm_daemon::{DaemonEvent, DaemonStateFile, RoutingPatch};
use kvm_event::InputEvent;
use kvm_event::keycode::KEY_A;
use kvm_layout::Screen;
use kvm_proto::{DEFAULT_CLIPBOARD_MAX_BYTES, ScreenId, ScreenKind};
use kvm_transport::InMemoryDiscoveryHub;
use sim_harness::{
    SimNode, arrange_horizontal_line, default_screen_1080p, fast_sim_config, pair_nodes, temp_config_dir,
    wait_group_converged, wait_until,
};

fn build_text_payload(bytes: usize, tag: &str) -> String {
    let chunk = format!("EdgeKVM-{tag}-0123456789abcdef\n");
    let mut out = String::with_capacity(bytes + chunk.len());
    while out.len() < bytes {
        out.push_str(&chunk);
    }
    out.truncate(bytes);
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_channel_clipboard_does_not_block_fast_mouse_skips_oversized_and_stops_writeback_loop() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc4-a", "Dev-A").await;
    let b = SimNode::spawn(&hub, "sc4-b", "Dev-B").await;
    let c = SimNode::spawn(&hub, "sc4-c", "Dev-C").await;

    // C 关闭文本剪贴板同步，验证剪贴板隔离且键鼠不受影响。
    c.handle.set_switches(LocalSwitches { allow_clipboard_sync: false, ..LocalSwitches::default() }).await.unwrap();

    pair_nodes(&a, &b).await;
    pair_nodes(&b, &c).await;
    wait_group_converged(&[&a, &b, &c]).await;
    arrange_horizontal_line(&a, &[&a, &b, &c]).await;

    // 1) 在 A 上复制 1.5 MiB 大段纯文本 -> 快通道只广播极轻 ClipboardOffer，B 尚未写入正文。
    let payload_1500k = build_text_payload(1536 * 1024, "large");
    a.clipboard.simulate_external_change(payload_1500k.clone()).await;

    wait_until("B receives lightweight ClipboardOffer", Duration::from_secs(3), || async {
        b.handle.snapshot().await.map(|s| s.clipboard_pending_offer).unwrap_or(false)
    })
    .await;
    assert_eq!(b.clipboard.current_text(), None, "offer must not eagerly push payload before fetch");
    assert!(!c.handle.snapshot().await.unwrap().clipboard_pending_offer, "C disabled clipboard sync");

    // 2) A 切到 Follow 模式并滑入 B（触发 B 收到 FocusAcquire 后通过独立慢通道向 A 拉取 1.5 MiB），
    //    同时在快通道上连续发鼠标位移，验证快通道低延迟不被慢通道阻塞！
    let mut b_events = b.handle.subscribe();
    a.handle.set_focus_mode(FocusMode::Follow).await.unwrap();
    a.handle.set_local_pointer_xy(1910, 540).await.unwrap();
    a.capture.push_input(InputEvent::MouseMotion { dx: 20, dy: 0 }).await;

    wait_until("A controls B", Duration::from_secs(3), || async {
        a.handle.snapshot().await.map(|s| s.routing.focused_device == b.id()).unwrap_or(false)
    })
    .await;

    let _ = b.injector.take();
    let fast_start = Instant::now();
    for i in 1..=25i16 {
        a.capture.push_input(InputEvent::MouseMotion { dx: i, dy: -1 }).await;
    }
    wait_until("B receives all 25 fast mouse frames while clipboard streams", Duration::from_secs(3), || async {
        b.injector.snapshot().iter().filter(|e| matches!(e, InputEvent::MouseMotion { dy: -1, .. })).count() >= 25
    })
    .await;
    let fast_elapsed = fast_start.elapsed();
    assert!(
        fast_elapsed < Duration::from_millis(800),
        "fast mouse frames must not be blocked by 1.5 MiB clipboard fetch (took {fast_elapsed:?})"
    );

    // 等待 B 通过慢通道完整拉取并写入 1.5 MiB 纯文本。
    wait_until("B receives full 1.5 MiB clipboard text", Duration::from_secs(6), || async {
        b.clipboard.current_text().as_deref() == Some(payload_1500k.as_str())
    })
    .await;
    let synced_event = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match b_events.recv().await {
                Ok(DaemonEvent::ClipboardSynced { owner, byte_len, .. }) => return (owner, byte_len),
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(err) => panic!("b event bus closed: {err}"),
            }
        }
    })
    .await
    .expect("B should emit ClipboardSynced");
    assert_eq!(synced_event, (a.id(), payload_1500k.len()));
    assert_eq!(b.clipboard.write_history().len(), 1);
    assert!(a.clipboard.write_history().is_empty());

    // 3) 模拟第三方剪贴板历史工具在 B 上原样写回相同文本（清除第一层自写标记）：
    //    验证第二层 SHA-256 指纹环形缓冲完全拦截，产生 0 次回环写回 A！
    let writeback = b.clipboard.simulate_history_tool_writeback().await;
    assert!(writeback.is_some());
    assert_eq!(b.clipboard.self_write_marker(), None);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(a.clipboard.write_history().is_empty(), "two-layer anti-loop must produce zero ping-pong to A");
    assert!(!a.handle.snapshot().await.unwrap().clipboard_pending_offer, "A must not see a bounced offer from B");

    // 4) 在 A 上复制超过 4 MiB 的超大文本 -> 干净跳过并发出 ClipboardSkipped，绝不崩溃或阻塞快通道！
    let mut a_events = a.handle.subscribe();
    let oversized = build_text_payload(DEFAULT_CLIPBOARD_MAX_BYTES + 1024, "too-big");
    a.clipboard.simulate_external_change(oversized).await;

    let skipped = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match a_events.recv().await {
                Ok(DaemonEvent::ClipboardSkipped { byte_len, max_bytes }) => return (byte_len, max_bytes),
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(err) => panic!("a event bus closed: {err}"),
            }
        }
    })
    .await
    .expect("A should emit ClipboardSkipped for >4 MiB text");
    assert_eq!(skipped, (DEFAULT_CLIPBOARD_MAX_BYTES + 1024, DEFAULT_CLIPBOARD_MAX_BYTES));

    // 超限跳过后，B 的剪贴板保持原样，且快通道键鼠仍然畅通无阻。
    let _ = b.injector.take();
    a.capture.push_input(InputEvent::Key { code: KEY_A, pressed: true }).await;
    a.capture.push_input(InputEvent::Key { code: KEY_A, pressed: false }).await;
    wait_until("fast key input still works after >4 MiB clipboard skip", Duration::from_secs(3), || async {
        b.injector.snapshot().contains(&InputEvent::Key { code: KEY_A, pressed: true })
    })
    .await;
    assert_eq!(b.clipboard.current_text().as_deref(), Some(payload_1500k.as_str()));

    a.shutdown().await;
    b.shutdown().await;
    c.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_device_group_display_hotplug_and_atomic_state_persistence_across_restart() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc4-4d-a", "Dev-A").await;
    let b_cfg = fast_sim_config(temp_config_dir("sc4-4d-b"), "Dev-B");
    let b_screens = vec![
        default_screen_1080p("internal"),
        Screen {
            id: ScreenId::from("ext-top"),
            x: 400,
            y: -1080,
            w: 1920,
            h: 1080,
            scale_milli: 1000,
            kind: ScreenKind::External,
        },
    ];
    let b = SimNode::spawn_with_config(&hub, b_cfg, b_screens).await;
    let c = SimNode::spawn(&hub, "sc4-4d-c", "Dev-C").await;
    let d = SimNode::spawn(&hub, "sc4-4d-d", "Dev-D").await;

    // 链式配对 A-B, B-C, C-D -> 全部 4 台设备自动互相直连成群！
    pair_nodes(&a, &b).await;
    pair_nodes(&b, &c).await;
    pair_nodes(&c, &d).await;
    wait_group_converged(&[&a, &b, &c, &d]).await;

    // 调整 A 的开关与聚焦设置，验证原子落盘并在重启后完整恢复。
    a.handle.set_focus_mode(FocusMode::Follow).await.unwrap();
    a.handle.set_edge_buffer(true).await.unwrap();
    a.handle.set_shortcut_move_cursor(true).await.unwrap();

    // 在 B 上模拟拔掉外接屏 `ext-top` -> 全群所有成员自动收到新的 DisplayGroupUpdate！
    let b_id = b.id();
    b.display.unplug_screen(&ScreenId::from("ext-top")).await.unwrap();
    wait_until("A, C, D observe B hotplug screen removal", Duration::from_secs(4), || async {
        for node in [&a, &c, &d] {
            let Ok(snap) = node.handle.snapshot().await else {
                return false;
            };
            let ok = snap
                .workspace
                .groups
                .iter()
                .find(|g| g.device_id == b_id)
                .is_some_and(|g| g.screens.len() == 1 && g.screens[0].id == ScreenId::from("internal"));
            if !ok {
                return false;
            }
        }
        true
    })
    .await;

    // 重启 A（复用 config_dir 中的 cert.pem、trusted_peers.json 与 daemon_state.json）：
    // A 应保留全部设置并自动重新连回 B、C、D！
    let a_restarted = a.restart_on_new_port(&hub).await;
    let snap_a = a_restarted.handle.snapshot().await.unwrap();
    assert_eq!(snap_a.routing.focus_mode, FocusMode::Follow);
    assert!(snap_a.routing.edge_buffer);
    assert!(snap_a.routing.shortcut_move_cursor);
    wait_group_converged(&[&a_restarted, &b, &c, &d]).await;

    a_restarted.shutdown().await;
    b.shutdown().await;
    c.shutdown().await;
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clipboard_limit_syncs_from_state_and_routing_and_platform_too_large_keeps_watch_alive() {
    let hub = InMemoryDiscoveryHub::new();
    let cfg_dir = temp_config_dir("sc4-limit-a");
    let mut cfg_a = fast_sim_config(cfg_dir.clone(), "Dev-A");
    let persisted_limit = 8 * 1024 * 1024;
    let mut saved = DaemonStateFile::default_for("Dev-A");
    saved.clipboard_max_bytes = persisted_limit;
    saved.save_atomic(&cfg_a.state_path()).unwrap();
    // 即使 DaemonConfig 默认 4 MiB，启动时也必须以持久化的 daemon_state.json 为准同步给平台层。
    cfg_a.clipboard_max_bytes = DEFAULT_CLIPBOARD_MAX_BYTES;

    let a = SimNode::spawn_with_config(&hub, cfg_a, vec![default_screen_1080p("main")]).await;
    let b = SimNode::spawn(&hub, "sc4-limit-b", "Dev-B").await;

    assert_eq!(
        a.clipboard.max_bytes(),
        Some(persisted_limit),
        "startup must sync persisted clipboard_max_bytes to platform TextClipboard"
    );

    pair_nodes(&a, &b).await;
    wait_group_converged(&[&a, &b]).await;

    // 1) 通过运行时路由更新（POST /api/routing 同款路径）动态修改上限 -> 平台剪贴板立刻同步。
    let updated_limit = 2 * 1024 * 1024;
    a.handle
        .update_routing(RoutingPatch { clipboard_max_bytes: Some(updated_limit), ..RoutingPatch::default() })
        .await
        .unwrap();
    assert_eq!(
        a.clipboard.max_bytes(),
        Some(updated_limit),
        "runtime update_routing must sync clipboard_max_bytes to platform TextClipboard"
    );

    // 2) 平台层流式读取提前截断并上报 ClipboardTooLarge -> 后台引擎必须发出 ClipboardSkipped。
    let mut a_events = a.handle.subscribe();
    a.clipboard.simulate_too_large(3 * 1024 * 1024, updated_limit).await;
    let skipped = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match a_events.recv().await {
                Ok(DaemonEvent::ClipboardSkipped { byte_len, max_bytes }) => return (byte_len, max_bytes),
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(err) => panic!("a event bus closed: {err}"),
            }
        }
    })
    .await
    .expect("daemon must emit ClipboardSkipped on platform ClipboardTooLarge");
    assert_eq!(skipped, (3 * 1024 * 1024, updated_limit));

    // 3) 平台超限事件不得关闭剪贴板监听分支：随后的正常小文本复制仍可成功广播给 B。
    a.clipboard.simulate_external_change("still-alive-after-too-large").await;
    wait_until("B receives normal clipboard offer after platform TooLarge", Duration::from_secs(3), || async {
        b.handle.snapshot().await.map(|s| s.clipboard_pending_offer).unwrap_or(false)
    })
    .await;

    a.shutdown().await;
    b.shutdown().await;
}
