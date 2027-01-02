//! 场景：本机剪贴板慢写入、闸门内原子改上限/禁用同步、写入失败可重拉与后续写入保序验证（H2）。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod sim_harness;

use std::time::Duration;

use kvm_core::FocusMode;
use kvm_daemon::{DaemonEvent, SwitchesPatch};
use kvm_event::InputEvent;
use kvm_transport::InMemoryDiscoveryHub;
use sim_harness::{SimNode, arrange_horizontal_line, pair_nodes, wait_group_converged, wait_until};

async fn next_state_changed(events: &mut tokio::sync::broadcast::Receiver<DaemonEvent>) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match events.recv().await {
                Ok(DaemonEvent::StateChanged) => return,
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(err) => panic!("event bus closed: {err}"),
            }
        }
    })
    .await
    .expect("should emit StateChanged");
}

async fn next_clipboard_synced(
    events: &mut tokio::sync::broadcast::Receiver<DaemonEvent>,
) -> (kvm_proto::DeviceId, usize) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match events.recv().await {
                Ok(DaemonEvent::ClipboardSynced { owner, byte_len, .. }) => return (owner, byte_len),
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(err) => panic!("event bus closed: {err}"),
            }
        }
    })
    .await
    .expect("should emit ClipboardSynced")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_write_gate_allows_mouse_and_nonblocking_max_bytes_update() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc-slow-a", "Dev-A").await;
    let b = SimNode::spawn(&hub, "sc-slow-b", "Dev-B").await;
    pair_nodes(&a, &b).await;
    wait_group_converged(&[&a, &b]).await;
    arrange_horizontal_line(&a, &[&a, &b]).await;

    b.clipboard.make_writes_slow(0);
    a.clipboard.simulate_external_change("slow-write-payload").await;
    wait_until("B sees pending offer", Duration::from_secs(3), || async {
        b.handle.snapshot().await.map(|s| s.clipboard_pending_offer).unwrap_or(false)
    })
    .await;

    // 切焦到 B 触发拉取，并用真实写入屏障确认写入已卡在后端闸门内。
    a.handle.set_focus_mode(FocusMode::Follow).await.unwrap();
    a.handle.set_local_pointer_xy(1910, 540).await.unwrap();
    a.capture.push_input(InputEvent::MouseMotion { dx: 20, dy: 0 }).await;
    tokio::time::timeout(Duration::from_secs(3), b.clipboard.wait_write_started(1))
        .await
        .expect("B clipboard write must reach the slow barrier");

    // 闸门内：更新 clipboard_max_bytes 必须立即返回（绝不被慢写入锁住事件循环）。
    tokio::time::timeout(Duration::from_millis(500), b.handle.set_clipboard_max_bytes(2 * 1024 * 1024))
        .await
        .expect("set_clipboard_max_bytes must not block while slow write is in flight")
        .unwrap();

    // 闸门内：鼠标输入继续注入 B。
    let _ = b.injector.take();
    for i in 1..=8i16 {
        a.capture.push_input(InputEvent::MouseMotion { dx: i, dy: -1 }).await;
    }
    wait_until("B injects mouse input during slow write", Duration::from_secs(3), || async {
        b.injector.snapshot().iter().filter(|e| matches!(e, InputEvent::MouseMotion { dy: -1, .. })).count() >= 8
    })
    .await;
    assert_eq!(b.clipboard.current_text(), None, "slow clipboard write must still be blocked at gate");

    let mut b_events = b.handle.subscribe();
    b.clipboard.release_slow_write();
    wait_until("B writes text after gate opens", Duration::from_secs(3), || async {
        b.clipboard.current_text().as_deref() == Some("slow-write-payload")
    })
    .await;
    assert_eq!(next_clipboard_synced(&mut b_events).await, (a.id(), "slow-write-payload".len()));

    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disabling_sync_inside_slow_write_gate_cancels_write_and_reenabling_allows_subsequent_sync() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc-dis-a", "Dev-A").await;
    let b = SimNode::spawn(&hub, "sc-dis-b", "Dev-B").await;
    pair_nodes(&a, &b).await;
    wait_group_converged(&[&a, &b]).await;

    b.clipboard.make_writes_slow(0);
    a.clipboard.simulate_external_change("cancelled-payload").await;
    wait_until("B sees pending offer", Duration::from_secs(3), || async {
        b.handle.snapshot().await.map(|s| s.clipboard_pending_offer).unwrap_or(false)
    })
    .await;
    b.handle.request_clipboard_fetch().await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), b.clipboard.wait_write_started(1))
        .await
        .expect("B slow write must enter gate");

    // 闸门内关闭剪贴板同步：在途慢写入被取消（通过取消屏障确认，无固定睡眠），绝不写入被取消文本。
    b.handle
        .patch_switches(SwitchesPatch { allow_clipboard_sync: Some(false), ..SwitchesPatch::default() })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), b.clipboard.wait_write_cancelled(1))
        .await
        .expect("in-flight slow write must be cancelled when sync is disabled");
    b.clipboard.clear_slow_writes();
    // 快照往返确认事件循环已处理完关闭与取消回调。
    assert!(!b.handle.snapshot().await.unwrap().switches.allow_clipboard_sync);
    assert_eq!(b.clipboard.current_text(), None, "cancelled write must not modify clipboard after sync disabled");

    // 重新开启同步后：先可重新拉取被取消的旧版本，也可继续同步后续新复制内容并触发 ClipboardSynced。
    let mut b_events = b.handle.subscribe();
    b.handle
        .patch_switches(SwitchesPatch { allow_clipboard_sync: Some(true), ..SwitchesPatch::default() })
        .await
        .unwrap();
    b.handle.request_clipboard_fetch().await.unwrap();
    wait_until("B applies previously cancelled offer after re-enable", Duration::from_secs(3), || async {
        b.clipboard.current_text().as_deref() == Some("cancelled-payload")
    })
    .await;
    assert_eq!(next_clipboard_synced(&mut b_events).await, (a.id(), "cancelled-payload".len()));

    a.clipboard.simulate_external_change("after-reenable").await;
    wait_until("B sees new offer after re-enable", Duration::from_secs(3), || async {
        b.handle.snapshot().await.map(|s| s.clipboard_pending_offer).unwrap_or(false)
    })
    .await;
    b.handle.request_clipboard_fetch().await.unwrap();
    wait_until("B applies new text", Duration::from_secs(3), || async {
        b.clipboard.current_text().as_deref() == Some("after-reenable")
    })
    .await;
    assert_eq!(next_clipboard_synced(&mut b_events).await, (a.id(), "after-reenable".len()));

    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_write_stays_refetchable_and_newer_write_supersedes_pending_slot() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc-fail-a", "Dev-A").await;
    let b = SimNode::spawn(&hub, "sc-fail-b", "Dev-B").await;
    pair_nodes(&a, &b).await;
    wait_group_converged(&[&a, &b]).await;

    // 1. 注入一次写入失败：B 不得误标记已应用，后续再次拉取同一版本必须成功落入剪贴板。
    let mut b_events = b.handle.subscribe();
    b.clipboard.fail_next_write("simulated OpenClipboard timeout");
    a.clipboard.simulate_external_change("retry-after-fail").await;
    next_state_changed(&mut b_events).await;
    assert!(b.handle.snapshot().await.unwrap().clipboard_pending_offer);
    b.handle.request_clipboard_fetch().await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), b.clipboard.wait_write_finished(1))
        .await
        .expect("first failing write must complete with error");
    // 等待后台引擎消费 WriteDone(Err) 并发出 StateChanged，确认 pending_apply 已复位。
    next_state_changed(&mut b_events).await;
    assert_eq!(b.clipboard.current_text(), None);
    assert!(
        b.handle.snapshot().await.unwrap().clipboard_pending_offer,
        "failed write must leave remote offer pending so it can be re-fetched"
    );

    b.handle.request_clipboard_fetch().await.unwrap();
    wait_until("B re-fetches and applies after write failure", Duration::from_secs(3), || async {
        b.clipboard.current_text().as_deref() == Some("retry-after-fail")
    })
    .await;
    assert_eq!(next_clipboard_synced(&mut b_events).await, (a.id(), "retry-after-fail".len()));

    // 2. 在途慢写被新版本覆盖：第 1 份卡在闸门，期间提交第 2、3 份，放行后最终内容为第 3 份。
    let started_base = b.clipboard.writes_started();
    b.clipboard.make_writes_slow(0);
    a.clipboard.simulate_external_change("v1-in-flight").await;
    wait_until("B sees v1 offer", Duration::from_secs(3), || async {
        b.handle.snapshot().await.map(|s| s.clipboard_pending_offer).unwrap_or(false)
    })
    .await;
    b.handle.request_clipboard_fetch().await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), b.clipboard.wait_write_started(started_base + 1))
        .await
        .expect("v1 enters slow gate");

    // 重新订阅以隔离前面 v1 offer 残留的 StateChanged，确保后续事件严格对应 v2 / v3 offer。
    let mut b_events = b.handle.subscribe();

    // 通过显式 StateChanged 事件确认 B 收到 v2 / v3 offer 后发起拉取，取代固定睡眠。
    a.clipboard.simulate_external_change("v2-overwritten").await;
    next_state_changed(&mut b_events).await;
    b.handle.request_clipboard_fetch().await.unwrap();

    a.clipboard.simulate_external_change("v3-newest-wins").await;
    next_state_changed(&mut b_events).await;
    b.handle.request_clipboard_fetch().await.unwrap();

    // 等 B 收到 v3 慢通道正文后再放行闸门：使用确定性等待直到 v3 写入完成并触发 ClipboardSynced。
    b.clipboard.clear_slow_writes();
    wait_until("newest v3 wins on clipboard", Duration::from_secs(3), || async {
        b.clipboard.current_text().as_deref() == Some("v3-newest-wins")
    })
    .await;

    a.shutdown().await;
    b.shutdown().await;
}
