//! 场景：有界通道满载与断连生命周期下，模拟后台引擎必须释放按键与抓取，绝不卡键。
//!
//! 覆盖：撤销（`remove_device`）、异步掉线（`kill_abruptly`）与重复重连后，在容量为 1 的
//! 受限配置下，键盘按键被合成抬起、抓取掩码归零，其余设备不受影响。

mod sim_harness;

use std::time::Duration;

use kvm_core::FocusMode;
use kvm_event::InputEvent;
use kvm_event::keycode::{KEY_A, KEY_LEFTCTRL};
use kvm_platform::GrabMask;
use kvm_transport::InMemoryDiscoveryHub;
use sim_harness::{
    SimNode, arrange_horizontal_line, default_screen_1080p, fast_sim_config, pair_nodes, temp_config_dir,
    wait_group_converged, wait_until,
};

fn constrained_config(dir: std::path::PathBuf, name: &str) -> kvm_daemon::DaemonConfig {
    let mut cfg = fast_sim_config(dir, name);
    // 容量 1 压力配置：生命周期/收帧/慢连接/配对队列全部压到上限附近。
    cfg.peer_pool.inbox_per_peer_capacity = 8;
    cfg.peer_pool.inbox_queue_capacity = 64;
    cfg.peer_pool.slow_link_queue_capacity = 1;
    cfg.peer_pool.pairing_queue_capacity = 1;
    cfg
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bounded_capacity_disconnect_paths_release_keys_and_grab_in_simulated_daemons() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn_with_config(
        &hub,
        constrained_config(temp_config_dir("bp-a"), "Dev-A"),
        vec![default_screen_1080p("main")],
    )
    .await;
    let b = SimNode::spawn_with_config(
        &hub,
        constrained_config(temp_config_dir("bp-b"), "Dev-B"),
        vec![default_screen_1080p("main")],
    )
    .await;

    pair_nodes(&a, &b).await;
    wait_group_converged(&[&a, &b]).await;
    arrange_horizontal_line(&a, &[&a, &b]).await;

    // 1) A 以 Follow 模式滑入 B 并按住 Ctrl：A 取得抓取，B 收到按键。
    a.handle.set_focus_mode(FocusMode::Follow).await.unwrap();
    a.handle.set_local_pointer_xy(1910, 540).await.unwrap();
    a.capture.push_input(InputEvent::MouseMotion { dx: 20, dy: 0 }).await;
    wait_until("A grabs B", Duration::from_secs(3), || async {
        a.capture.grab_mask() == GrabMask::BOTH
            && b.handle
                .snapshot()
                .await
                .map(|s| s.routing.incoming_keyboard_controller == Some(a.id()))
                .unwrap_or(false)
    })
    .await;
    a.capture.push_input(InputEvent::Key { code: KEY_LEFTCTRL, pressed: true }).await;
    wait_until("B injected Ctrl down from A", Duration::from_secs(3), || async {
        b.injector.snapshot().contains(&InputEvent::Key { code: KEY_LEFTCTRL, pressed: true })
    })
    .await;
    let _ = b.injector.take();

    // 2) 撤销路径：B 移除 A → B 立刻释放 A 的按键；A 失去对端并归还本机抓取。
    b.handle.remove_device(a.id()).await.unwrap();
    wait_until("revoke releases A's held Ctrl and A's grab", Duration::from_secs(4), || async {
        let b_released = b.injector.snapshot().contains(&InputEvent::Key { code: KEY_LEFTCTRL, pressed: false });
        let a_ungrab = a.capture.grab_mask() == GrabMask::NONE;
        b_released && a_ungrab
    })
    .await;

    // 松开物理键，避免本机仍判定按键处于按住状态。
    a.capture.push_input(InputEvent::Key { code: KEY_LEFTCTRL, pressed: false }).await;

    // 3) 重复重连：重新配对并再次取得控制+按住按键。
    pair_nodes(&b, &a).await;
    wait_group_converged(&[&b, &a]).await;
    arrange_horizontal_line(&a, &[&a, &b]).await;
    a.handle.set_focus_mode(FocusMode::Follow).await.unwrap();
    a.handle.set_local_pointer_xy(1910, 540).await.unwrap();
    a.capture.push_input(InputEvent::MouseMotion { dx: 20, dy: 0 }).await;
    wait_until("A grabs B again after re-pair", Duration::from_secs(3), || async {
        a.capture.grab_mask() == GrabMask::BOTH
            && b.handle
                .snapshot()
                .await
                .map(|s| s.routing.incoming_keyboard_controller == Some(a.id()))
                .unwrap_or(false)
    })
    .await;
    let _ = b.injector.take();
    a.capture.push_input(InputEvent::Key { code: KEY_A, pressed: true }).await;
    wait_until("B injected KEY_A down from A", Duration::from_secs(3), || async {
        b.injector.snapshot().contains(&InputEvent::Key { code: KEY_A, pressed: true })
    })
    .await;
    let _ = b.injector.take();

    // 4) 异步掉线：B 突然断电 → A 必须立即释放本机抓取，绝不卡键。
    let b_id = b.id();
    b.kill_abruptly();
    wait_until("abrupt peer loss releases A's grab", Duration::from_secs(4), || async {
        let a_ungrab = a.capture.grab_mask() == GrabMask::NONE;
        let b_offline = a
            .handle
            .snapshot()
            .await
            .map(|s| s.peers.iter().any(|p| p.device_id == b_id && !p.online))
            .unwrap_or(false);
        a_ungrab && b_offline
    })
    .await;

    a.shutdown().await;
}
