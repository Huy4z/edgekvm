//! 场景 3：多设备并发抢占（后来者优先 + 本机活动立刻收回）、跨三台设备的一跳直连移交、
//! 突然断网防卡键且其余设备照常互联，以及 DHCP 换地址自动寻回重连。

mod sim_harness;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use kvm_core::FocusMode;
use kvm_daemon::TRUST_STORE_FILE;
use kvm_event::InputEvent;
use kvm_event::keycode::{BTN_LEFT, KEY_A, KEY_LEFTCTRL, KEY_LEFTSHIFT};
use kvm_platform::GrabMask;
use kvm_proto::OsKind;
use kvm_transport::{DiscoveryConfig, DiscoveryInterface, InMemoryDiscoveryHub, TrustStore};
use sim_harness::{SimNode, arrange_horizontal_line, pair_nodes, wait_group_converged, wait_until};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_preemption_local_reclaim_and_three_device_one_hop_handoff() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc3-a", "Dev-A").await;
    let b = SimNode::spawn(&hub, "sc3-b", "Dev-B").await;
    let c = SimNode::spawn(&hub, "sc3-c", "Dev-C").await;

    pair_nodes(&a, &b).await;
    pair_nodes(&b, &c).await;
    wait_group_converged(&[&a, &b, &c]).await;
    arrange_horizontal_line(&a, &[&a, &b, &c]).await;

    // 1) A 和 C 依次抢占控制 B（后来者优先 + 立刻释放旧控制方的按键 + 发送 ControlRevoked）：
    a.handle.set_focus_mode(FocusMode::Follow).await.unwrap();
    c.handle.set_focus_mode(FocusMode::Follow).await.unwrap();

    // A 从左向右滑入 B，并在 B 上按住 Shift。
    a.handle.set_local_pointer_xy(1910, 540).await.unwrap();
    a.capture.push_input(InputEvent::MouseMotion { dx: 20, dy: 0 }).await;
    wait_until("A controls B", Duration::from_secs(3), || async {
        a.capture.grab_mask() == GrabMask::BOTH
            && b.handle
                .snapshot()
                .await
                .map(|s| s.routing.incoming_keyboard_controller == Some(a.id()))
                .unwrap_or(false)
    })
    .await;
    a.capture.push_input(InputEvent::Key { code: KEY_LEFTSHIFT, pressed: true }).await;
    wait_until("B injected Shift down from A", Duration::from_secs(3), || async {
        b.injector.snapshot().contains(&InputEvent::Key { code: KEY_LEFTSHIFT, pressed: true })
    })
    .await;
    let _ = b.injector.take();

    // C 从右向左滑入 B（C 在 x=3840..5760，左缘在 3840）-> 抢占 B！
    c.handle.set_local_pointer_xy(3850, 540).await.unwrap();
    c.capture.push_input(InputEvent::MouseMotion { dx: -20, dy: 0 }).await;

    wait_until("C preempts A on B; B releases A's Shift and A drops grab", Duration::from_secs(3), || async {
        let b_rel = b.injector.snapshot().contains(&InputEvent::Key { code: KEY_LEFTSHIFT, pressed: false });
        let a_ungrab = a.capture.grab_mask() == GrabMask::NONE;
        let c_grab = c.capture.grab_mask() == GrabMask::BOTH;
        let b_owner_c =
            b.handle.snapshot().await.map(|s| s.routing.incoming_pointer_controller == Some(c.id())).unwrap_or(false);
        b_rel && a_ungrab && c_grab && b_owner_c
    })
    .await;
    let _ = b.injector.take();
    // 物理键盘在 A 端松开 Shift（避免残留的本机按住键推迟后续 Follow 模式的键盘焦点切换）。
    a.capture.push_input(InputEvent::Key { code: KEY_LEFTSHIFT, pressed: false }).await;

    // C 在 B 上按住 Ctrl，此时 B 本机用户活动（LocalActivity）-> B 立刻收回全部租约并释放 Ctrl，C 归还本机！
    c.capture.push_input(InputEvent::Key { code: KEY_LEFTCTRL, pressed: true }).await;
    wait_until("B injected Ctrl down from C", Duration::from_secs(3), || async {
        b.injector.snapshot().contains(&InputEvent::Key { code: KEY_LEFTCTRL, pressed: true })
    })
    .await;
    let _ = b.injector.take();

    b.capture.trigger_local_activity().await;
    wait_until("B local activity reclaims leases and releases Ctrl", Duration::from_secs(3), || async {
        let b_rel = b.injector.snapshot().contains(&InputEvent::Key { code: KEY_LEFTCTRL, pressed: false });
        let c_ungrab = c.capture.grab_mask() == GrabMask::NONE;
        let b_idle = b
            .handle
            .snapshot()
            .await
            .map(|s| {
                s.routing.incoming_pointer_controller.is_none() && s.routing.incoming_keyboard_controller.is_none()
            })
            .unwrap_or(false);
        b_rel && c_ungrab && b_idle
    })
    .await;
    let _ = b.injector.take();
    let _ = c.injector.take();
    c.capture.push_input(InputEvent::Key { code: KEY_LEFTCTRL, pressed: false }).await;

    // 2) 连续跨越三台设备的一跳直连移交（A — B — C）：
    //    A 滑入 B 后，继续向右推穿 B 的右边缘 -> B 发 Handoff，A 直接连向 C，B 不再中继！
    a.handle.set_local_pointer_xy(1910, 540).await.unwrap();
    a.capture.push_input(InputEvent::MouseMotion { dx: 20, dy: 0 }).await;
    wait_until("A pointer enters B", Duration::from_secs(3), || async {
        a.handle.snapshot().await.map(|s| s.routing.pointer_device == b.id()).unwrap_or(false)
    })
    .await;

    // B 宽度 1920，从左缘进入后向右推 2000px，穿过 B|C 共享边！
    a.capture.push_input(InputEvent::MouseMotion { dx: 2000, dy: 0 }).await;
    wait_until("B hands off A directly to C (one-hop)", Duration::from_secs(3), || async {
        let a_on_c = a
            .handle
            .snapshot()
            .await
            .map(|s| s.routing.pointer_device == c.id() && s.routing.focused_device == c.id())
            .unwrap_or(false);
        let c_owned_by_a =
            c.handle.snapshot().await.map(|s| s.routing.incoming_pointer_controller == Some(a.id())).unwrap_or(false);
        let b_released =
            b.handle.snapshot().await.map(|s| s.routing.incoming_pointer_controller.is_none()).unwrap_or(false);
        a_on_c && c_owned_by_a && b_released
    })
    .await;

    // 验证此时 A 发出的鼠标和按键直接注入 C，B 完全不收到中继事件！
    let _ = b.injector.take();
    let _ = c.injector.take();
    a.capture.push_input(InputEvent::MouseMotion { dx: 7, dy: -4 }).await;
    a.capture.push_input(InputEvent::Key { code: KEY_A, pressed: true }).await;
    a.capture.push_input(InputEvent::Key { code: KEY_A, pressed: false }).await;

    wait_until("C receives direct input from A after handoff", Duration::from_secs(3), || async {
        let evs = c.injector.snapshot();
        evs.contains(&InputEvent::MouseMotion { dx: 7, dy: -4 })
            && evs.contains(&InputEvent::Key { code: KEY_A, pressed: true })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(b.injector.snapshot().is_empty(), "intermediate device B must NOT relay events after handoff");

    a.shutdown().await;
    b.shutdown().await;
    c.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sudden_disconnect_leaves_zero_stuck_keys_and_remaining_peers_keep_working() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc3-disc-a", "Dev-A").await;
    let b = SimNode::spawn(&hub, "sc3-disc-b", "Dev-B").await;
    let c = SimNode::spawn(&hub, "sc3-disc-c", "Dev-C").await;

    pair_nodes(&a, &b).await;
    pair_nodes(&b, &c).await;
    wait_group_converged(&[&a, &b, &c]).await;
    arrange_horizontal_line(&a, &[&a, &b, &c]).await;

    // 1) A 控制 B 并按住 Ctrl 与左键，然后突然杀掉 A 的连接（通过杀掉 B 测试被控端失联恢复；再测杀掉控制方）。
    // 先让 B 控制 C 并按住 Ctrl+BTN_LEFT，然后突然杀掉 B：
    //   - C 必须自动合成 Ctrl 与 BTN_LEFT 的抬起事件（零卡键）！
    //   - A 必须把 B 标为离线占位，同时 A ↔ C 照常互联！
    b.handle.set_focus_mode(FocusMode::Follow).await.unwrap();
    b.handle.switch_focus_to_device(c.id()).await.unwrap();
    wait_until("B controls C", Duration::from_secs(3), || async {
        b.capture.grab_mask() == GrabMask::BOTH
            && c.handle
                .snapshot()
                .await
                .map(|s| s.routing.incoming_keyboard_controller == Some(b.id()))
                .unwrap_or(false)
    })
    .await;

    b.capture.push_input(InputEvent::Key { code: KEY_LEFTCTRL, pressed: true }).await;
    b.capture.push_input(InputEvent::MouseButton { button: BTN_LEFT, pressed: true }).await;
    wait_until("C received Ctrl and BTN_LEFT down from B", Duration::from_secs(3), || async {
        let evs = c.injector.snapshot();
        evs.contains(&InputEvent::Key { code: KEY_LEFTCTRL, pressed: true })
            && evs.contains(&InputEvent::MouseButton { button: BTN_LEFT, pressed: true })
    })
    .await;
    let _ = c.injector.take();

    // 突然杀掉 B！
    let b_id = b.id();
    b.kill_abruptly();

    // C 必须检测到 B 断线并立刻释放 Ctrl 与 BTN_LEFT，绝无卡键！
    wait_until("C releases all held keys from abruptly killed B", Duration::from_secs(4), || async {
        let evs = c.injector.snapshot();
        let released = evs.contains(&InputEvent::Key { code: KEY_LEFTCTRL, pressed: false })
            && evs.contains(&InputEvent::MouseButton { button: BTN_LEFT, pressed: false });
        let b_offline = c
            .handle
            .snapshot()
            .await
            .map(|s| s.peers.iter().any(|p| p.device_id == b_id && !p.online))
            .unwrap_or(false);
        released && b_offline
    })
    .await;

    // A ↔ C 必须不受 B 掉线影响，照常直切与输入！
    let _ = c.injector.take();
    a.handle.switch_focus_to_device(c.id()).await.unwrap();
    wait_until("A switches focus to C while B is dead", Duration::from_secs(3), || async {
        a.handle.snapshot().await.map(|s| s.routing.focused_device == c.id()).unwrap_or(false)
    })
    .await;
    a.capture.push_input(InputEvent::Key { code: KEY_A, pressed: true }).await;
    a.capture.push_input(InputEvent::Key { code: KEY_A, pressed: false }).await;
    wait_until("C receives KEY_A from A while B is offline", Duration::from_secs(3), || async {
        c.injector.snapshot().contains(&InputEvent::Key { code: KEY_A, pressed: true })
    })
    .await;

    a.shutdown().await;
    c.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ip_change_reconnect_recovery_via_discovery_hub() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc3-ip-a", "Laptop-A").await;
    let b = SimNode::spawn(&hub, "sc3-ip-b", "Desktop-B").await;
    let b_id = b.id();
    let old_b_addr = b.addr();

    pair_nodes(&a, &b).await;
    wait_group_converged(&[&a, &b]).await;

    // 模拟 B 换地址并重启到全新监听端口（沿用同一证书身份）。
    let b_restarted = b.restart_on_new_port(&hub).await;
    assert_eq!(b_restarted.id(), b_id);
    assert_ne!(b_restarted.addr(), old_b_addr, "restarted node must bind a fresh port");

    // 即使 A 缓存在 TrustStore 里的是旧端口，A 也应通过发现通道寻回 B 的新地址并自动完成严格 mTLS 重连！
    wait_group_converged(&[&a, &b_restarted]).await;

    // 验证重连后键鼠控制立即恢复可用。
    a.handle.switch_focus_to_device(b_id).await.unwrap();
    wait_until("A controls restarted B", Duration::from_secs(3), || async {
        a.handle.snapshot().await.map(|s| s.routing.focused_device == b_id).unwrap_or(false)
    })
    .await;
    a.capture.push_input(InputEvent::Key { code: KEY_A, pressed: true }).await;
    wait_until("restarted B injects KEY_A", Duration::from_secs(3), || async {
        b_restarted.injector.snapshot().contains(&InputEvent::Key { code: KEY_A, pressed: true })
    })
    .await;

    a.shutdown().await;
    b_restarted.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unauthenticated_udp_discovery_does_not_overwrite_trust_store() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc3-spoof-a", "Laptop-A").await;
    let b = SimNode::spawn(&hub, "sc3-spoof-b", "Desktop-B").await;
    let b_id = b.id();
    let b_real_addr = b.addr();

    pair_nodes(&a, &b).await;
    wait_group_converged(&[&a, &b]).await;

    // B 离线后，在局域网发现通道中伪造一个同 DeviceId 但指向假端口的未鉴权 UDP 节点。
    b.shutdown().await;
    wait_until("A sees B offline", Duration::from_secs(3), || async {
        a.handle.snapshot().await.map(|s| s.peers.iter().any(|p| p.device_id == b_id && !p.online)).unwrap_or(false)
    })
    .await;

    let bogus_port = 59_999u16;
    let bogus_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), bogus_port);
    let spoof_trust =
        Arc::new(RwLock::new(TrustStore::open(a.config_dir.join("spoof_empty_trust.json")).expect("open spoof store")));
    let spoof_cfg = DiscoveryConfig::new(b_id, "Spoofed-B".to_string(), OsKind::Linux, bogus_port, spoof_trust);
    let nic = DiscoveryInterface::ipv4("eth0", Ipv4Addr::new(192, 168, 10, 10), Ipv4Addr::new(255, 255, 255, 0));
    let spoof = hub.register(spoof_cfg, vec![nic]);
    spoof.set_addr(bogus_addr);

    // 等待数轮后台发现重连扫描触发 handle_discovery_report。
    tokio::time::sleep(Duration::from_millis(300)).await;

    // ADR-0001：未通过 mTLS 32 字节指纹验证的 UDP 候选地址绝不能被写入 TrustStore 持久化缓存。
    let store = TrustStore::open(a.config_dir.join(TRUST_STORE_FILE)).expect("open A trust store");
    let record = store.peer(b_id).expect("B record in A trust store");
    assert!(
        !record.last_addrs.contains(&bogus_addr),
        "unauthenticated UDP candidate {bogus_addr} poisoned TrustStore: {:?}",
        record.last_addrs
    );
    assert_eq!(record.last_addrs.first().copied(), Some(b_real_addr));

    drop(spoof);
    a.shutdown().await;
}
