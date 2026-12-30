//! 场景 1：单机拉起 3 台模拟后台引擎，验证局域网发现、6 位配对码（配一次入全群）、
//! 全群移除撤销墓碑、禁止旧设备无配对重连、本机主动退群，以及关闭自动引入时的待审批机制。

mod sim_harness;

use std::time::Duration;

use kvm_core::LocalSwitches;
use kvm_daemon::PairingDirection;
use kvm_event::InputEvent;
use kvm_event::keycode::KEY_A;
use kvm_transport::InMemoryDiscoveryHub;
use sim_harness::{SimNode, pair_nodes, wait_group_converged, wait_until};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn discovery_pair_once_join_whole_group_and_group_wide_revocation() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc1-a", "Laptop-A").await;
    let b = SimNode::spawn(&hub, "sc1-b", "Desktop-B").await;
    let c = SimNode::spawn(&hub, "sc1-c", "Workstation-C").await;

    // 1) A 扫描局域网发现 B 与 C，且无防火墙告警。
    let report = a.handle.scan_nearby().await.unwrap();
    assert!(!report.firewall_warning, "discovery should pass loopback self-check");
    assert!(report.peers.iter().any(|p| p.device_id == b.id()));
    assert!(report.peers.iter().any(|p| p.device_id == c.id()));

    // 2) A 与 B 通过 6 位配对码配对，随后 B 与 C 配对 -> A 与 C 自动互相发现、信任并直连！
    pair_nodes(&a, &b).await;
    pair_nodes(&b, &c).await;
    wait_group_converged(&[&a, &b, &c]).await;

    // 验证 A 与 C 未单独配对却已经直接建立 mTLS 业务连接。
    let snap_a = a.handle.snapshot().await.unwrap();
    let snap_c = c.handle.snapshot().await.unwrap();
    assert!(snap_a.peers.iter().any(|p| p.device_id == c.id() && p.online && !p.revoked));
    assert!(snap_c.peers.iter().any(|p| p.device_id == a.id() && p.online && !p.revoked));

    // 3) 从 A 移除 C -> 全群同步撤销墓碑，A 和 B 都立即断开并撤销 C；C 无法在无新配对下重连。
    a.handle.remove_device(c.id()).await.unwrap();

    wait_until("A and B both revoke and disconnect C", Duration::from_secs(5), || async {
        let a_revoked = a
            .handle
            .snapshot()
            .await
            .map(|s| s.peers.iter().any(|p| p.device_id == c.id() && p.revoked && !p.online))
            .unwrap_or(false);
        let b_revoked = b
            .handle
            .snapshot()
            .await
            .map(|s| s.peers.iter().any(|p| p.device_id == c.id() && p.revoked && !p.online))
            .unwrap_or(false);
        let c_disconnected = c.handle.snapshot().await.map(|s| s.peers.iter().all(|p| !p.online)).unwrap_or(false);
        a_revoked && b_revoked && c_disconnected
    })
    .await;

    // 确认等待几个重连周期后 C 仍无法凭旧记录悄然重连，而 A ↔ B 仍保持在线。
    tokio::time::sleep(Duration::from_millis(200)).await;
    let snap_a = a.handle.snapshot().await.unwrap();
    let snap_b = b.handle.snapshot().await.unwrap();
    assert!(snap_a.peers.iter().any(|p| p.device_id == b.id() && p.online));
    assert!(snap_a.peers.iter().any(|p| p.device_id == c.id() && !p.online && p.revoked));
    assert!(snap_b.peers.iter().any(|p| p.device_id == c.id() && !p.online && p.revoked));

    // 4) B 主动退群 -> B 清理全部连接并停止共享，A 收到退群墓碑后也把 B 标为已撤销并断开。
    b.handle.self_leave().await.unwrap();

    wait_until("B leaves cleanly and A sees B revoked", Duration::from_secs(5), || async {
        let b_empty = b.handle.snapshot().await.map(|s| s.peers.iter().all(|p| !p.online)).unwrap_or(false);
        let a_sees_b_revoked = a
            .handle
            .snapshot()
            .await
            .map(|s| s.peers.iter().any(|p| p.device_id == b.id() && p.revoked && !p.online))
            .unwrap_or(false);
        b_empty && a_sees_b_revoked
    })
    .await;

    a.shutdown().await;
    b.shutdown().await;
    c.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn self_leave_then_re_pair_in_same_session_restores_connectivity_without_revocation() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc1-repair-a", "Laptop-A").await;
    let b = SimNode::spawn(&hub, "sc1-repair-b", "Desktop-B").await;

    pair_nodes(&a, &b).await;
    wait_group_converged(&[&a, &b]).await;

    // B 主动退群 -> 双端互相撤销并断开连接。
    b.handle.self_leave().await.unwrap();
    wait_until("B leaves and A sees B revoked", Duration::from_secs(5), || async {
        let b_empty = b.handle.snapshot().await.map(|s| s.peers.iter().all(|p| !p.online)).unwrap_or(false);
        let a_sees_b_revoked = a
            .handle
            .snapshot()
            .await
            .map(|s| s.peers.iter().any(|p| p.device_id == b.id() && p.revoked && !p.online))
            .unwrap_or(false);
        b_empty && a_sees_b_revoked
    })
    .await;

    // 同一会话内由刚退群的 B 重新发起 6 位配对码配对 -> 清除双方墓碑并恢复直连。
    pair_nodes(&b, &a).await;
    wait_group_converged(&[&b, &a]).await;

    // 超过多个重连/心跳周期后，重新配对的设备仍保持在线且未被墓碑二次撤销。
    tokio::time::sleep(Duration::from_millis(300)).await;
    for (local, peer, label) in [(&a, b.id(), "A sees B"), (&b, a.id(), "B sees A")] {
        let snap = local.handle.snapshot().await.unwrap();
        assert!(
            snap.peers.iter().any(|p| p.device_id == peer && p.online && !p.revoked),
            "{label} must stay online and unrevoked after re-pairing: {:?}",
            snap.peers
        );
    }

    // 验证恢复的不只是状态记录：A 通过快捷键直切焦点到 B 后，按键可真正到达 B。
    let _ = b.injector.take();
    a.handle.switch_focus_to_device(b.id()).await.unwrap();
    a.capture.push_input(InputEvent::Key { code: KEY_A, pressed: true }).await;
    a.capture.push_input(InputEvent::Key { code: KEY_A, pressed: false }).await;
    wait_until("B receives keyboard input after re-pairing", Duration::from_secs(3), || async {
        let evs = b.injector.snapshot();
        evs.contains(&InputEvent::Key { code: KEY_A, pressed: true })
            && evs.contains(&InputEvent::Key { code: KEY_A, pressed: false })
    })
    .await;

    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_introduced_join_switch_off_requires_manual_approval() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc1-ap-a", "Laptop-A").await;
    let b = SimNode::spawn(&hub, "sc1-ap-b", "Desktop-B").await;
    let c = SimNode::spawn(&hub, "sc1-ap-c", "Guest-C").await;

    // A 关闭「允许群内其他设备引入新设备」。
    a.handle
        .set_switches(LocalSwitches { allow_peer_introduced_join: false, ..LocalSwitches::default() })
        .await
        .unwrap();

    pair_nodes(&a, &b).await;
    pair_nodes(&b, &c).await;

    // A 不会自动连接 C，而是把 C 放进待审批列表。
    wait_until("A puts C in pending_approvals", Duration::from_secs(5), || async {
        a.handle
            .snapshot()
            .await
            .map(|s| {
                s.pending_approvals.iter().any(|p| p.device_id == c.id())
                    && !s.peers.iter().any(|p| p.device_id == c.id() && p.online)
            })
            .unwrap_or(false)
    })
    .await;

    // 人工审批通过后，A 与 C 立即建立 mTLS 连接。
    a.handle.approve_pending_peer(c.id(), true).await.unwrap();
    wait_group_converged(&[&a, &b, &c]).await;

    a.shutdown().await;
    b.shutdown().await;
    c.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_initiator_and_responder_pairings_do_not_collide_session_ids() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc1-conc-a", "Laptop-A").await;
    let b = SimNode::spawn(&hub, "sc1-conc-b", "Desktop-B").await;
    let c = SimNode::spawn(&hub, "sc1-conc-c", "Workstation-C").await;

    // 1) A 先向 B 发起配对并保持挂起（A 作为 Initiator）。
    let a_init = a.handle.start_pairing(b.addr().to_string()).await.unwrap();
    assert_eq!(a_init.role, PairingDirection::Initiator);

    wait_until("B sees pending responder pairing from A", Duration::from_secs(3), || async {
        b.handle
            .snapshot()
            .await
            .map(|s| s.pending_pairings.iter().any(|p| p.peer_device_id == a.id()))
            .unwrap_or(false)
    })
    .await;

    // 2) 在 A↔B 尚未确认时，C 并发向 A 发起配对（A 同时成为 Responder）。
    let c_init = c.handle.start_pairing(a.addr().to_string()).await.unwrap();
    assert_eq!(c_init.role, PairingDirection::Initiator);

    wait_until("A sees pending responder pairing from C", Duration::from_secs(3), || async {
        a.handle
            .snapshot()
            .await
            .map(|s| {
                s.pending_pairings.iter().any(|p| p.peer_device_id == c.id() && p.role == PairingDirection::Responder)
            })
            .unwrap_or(false)
    })
    .await;

    // 3) A 必须同时保留两条挂起会话且 session_id 互不撞号，前序 A↔B 的确认通道不得被覆盖丢弃。
    let snap_a = a.handle.snapshot().await.unwrap();
    assert_eq!(
        snap_a.pending_pairings.len(),
        2,
        "A must keep both concurrent initiator and responder pairings, got: {:?}",
        snap_a.pending_pairings
    );
    let a_for_b = snap_a
        .pending_pairings
        .iter()
        .find(|p| p.peer_device_id == b.id() && p.role == PairingDirection::Initiator)
        .expect("A must retain initiator pairing with B");
    let a_for_c = snap_a
        .pending_pairings
        .iter()
        .find(|p| p.peer_device_id == c.id() && p.role == PairingDirection::Responder)
        .expect("A must retain responder pairing with C");
    assert_ne!(a_for_b.session_id, a_for_c.session_id, "concurrent pairing session_ids must not collide");

    let b_resp = b
        .handle
        .snapshot()
        .await
        .unwrap()
        .pending_pairings
        .into_iter()
        .find(|p| p.peer_device_id == a.id())
        .expect("B pending pairing from A");

    // 4) 先后确认两条并发会话，三台设备最终均成功入群并直连。
    a.handle.respond_pairing(a_for_b.session_id, true).await.unwrap();
    b.handle.respond_pairing(b_resp.session_id, true).await.unwrap();
    a.handle.respond_pairing(a_for_c.session_id, true).await.unwrap();
    c.handle.respond_pairing(c_init.session_id, true).await.unwrap();

    wait_group_converged(&[&a, &b, &c]).await;

    a.shutdown().await;
    b.shutdown().await;
    c.shutdown().await;
}
