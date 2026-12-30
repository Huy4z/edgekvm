//! 本机控制接口日常操作端到端测试：整体拖拽排布、5 项开关、路由设置、聚焦切换、
//! 移除/退群与待审批设备同意（全部经真实回环 HTTP 驱动）。

mod control_harness;
mod sim_harness;

use std::time::Duration;

use control_harness::{post_auth, post_json_ok, start_control, wait_json};
use kvm_daemon::config::device_id_to_hex;
use kvm_transport::InMemoryDiscoveryHub;
use sim_harness::{SimNode, pair_nodes, wait_group_converged};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn layout_switches_routing_focus_remove_and_leave_via_http_control_api() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "ctrl-ops-a", "Ops-A").await;
    let b = SimNode::spawn(&hub, "ctrl-ops-b", "Ops-B").await;
    pair_nodes(&a, &b).await;
    wait_group_converged(&[&a, &b]).await;
    let a_server = start_control(&a).await;
    let b_server = start_control(&b).await;
    let (a_addr, b_addr) = (a_server.local_addr(), b_server.local_addr());
    let (a_token, b_token) = (a_server.token().to_string(), b_server.token().to_string());
    let (a_hex, b_hex) = (device_id_to_hex(&a.id()), device_id_to_hex(&b.id()));
    let (a_json, b_json) = (serde_json::to_value(a.id()).unwrap(), serde_json::to_value(b.id()).unwrap());

    // 1) 整体拖拽本机屏组更新全局排布，并返回最新共享边（先拉开再贴边对齐）
    let drag = |device: &str, x: i32, y: i32| format!(r#"{{"device_id":"{device}","x":{x},"y":{y}}}"#);
    for (device, x, y) in [(&a_hex, 0, 2000), (&b_hex, 3000, 2000)] {
        post_json_ok(a_addr, &a_token, "/api/layout/drag", &drag(device, x, y)).await;
    }
    let ws = post_json_ok(a_addr, &a_token, "/api/layout/drag", &drag(&a_hex, 0, 0)).await;
    assert!(ws["placements"].as_array().unwrap().iter().any(|p| p["device_id"] == a_json));
    let ws = post_json_ok(a_addr, &a_token, "/api/layout/drag", &drag(&b_hex, 1920, 0)).await;
    assert!(
        ws["placements"].as_array().unwrap().iter().any(|p| p["device_id"] == b_json && p["x"] == 1920 && p["y"] == 0),
        "B placement must be (1920, 0): {ws}"
    );
    assert!(
        ws["shared_edges"].as_array().is_some_and(|edges| edges.iter().any(|e| {
            (e["a_device"] == a_json && e["b_device"] == b_json) || (e["a_device"] == b_json && e["b_device"] == a_json)
        })),
        "dragging devices adjacent must create shared edge: {ws}"
    );

    // 2) 更新路由与剪贴板设置，仅提供的字段被修改
    let body = r#"{"focus_mode":"Follow","focus_locked":true,"edge_buffer":true,"edge_buffer_threshold":20,"shortcut_move_cursor":true,"clipboard_max_bytes":2097152}"#;
    let snap = post_json_ok(a_addr, &a_token, "/api/routing", body).await;
    assert_eq!(snap["routing"]["focus_mode"], "Follow");
    assert_eq!(snap["routing"]["focus_locked"], true);
    assert_eq!(snap["routing"]["edge_buffer"], true);
    assert_eq!(snap["routing"]["edge_buffer_threshold"], 20);
    assert_eq!(snap["routing"]["shortcut_move_cursor"], true);
    assert_eq!(snap["clipboard_max_bytes"], 2097152);
    let snap = post_json_ok(a_addr, &a_token, "/api/routing", r#"{"focus_mode":"Click","focus_locked":false}"#).await;
    assert_eq!(snap["routing"]["focus_mode"], "Click");
    assert_eq!(snap["routing"]["focus_locked"], false);
    assert_eq!(snap["routing"]["edge_buffer"], true, "unspecified routing fields must stay unchanged");

    // 3) 快捷键直切焦点屏幕到对端设备
    let snap = post_json_ok(a_addr, &a_token, "/api/focus/switch", &format!(r#"{{"device_id":"{b_hex}"}}"#)).await;
    assert_eq!(snap["routing"]["focused_device"], b_json);

    // 4) 切换全部 5 项本机开关，并验证局部更新不会重置未提及字段
    let switches_all = r#"{"allow_discovery_and_pairing":false,"pause_local_sharing":true,"allow_incoming_control":false,"allow_clipboard_sync":false,"allow_peer_introduced_join":false}"#;
    let snap = post_json_ok(a_addr, &a_token, "/api/switches", switches_all).await;
    assert_eq!(snap["switches"]["allow_discovery_and_pairing"], false);
    assert_eq!(snap["switches"]["pause_local_sharing"], true);
    assert_eq!(snap["switches"]["allow_incoming_control"], false);
    assert_eq!(snap["switches"]["allow_clipboard_sync"], false);
    assert_eq!(snap["switches"]["allow_peer_introduced_join"], false);
    let snap = post_json_ok(a_addr, &a_token, "/api/switches", r#"{"pause_local_sharing":false}"#).await;
    assert_eq!(snap["switches"]["pause_local_sharing"], false);
    assert_eq!(snap["switches"]["allow_clipboard_sync"], false, "unspecified switches must stay unchanged");

    // 5) 移除群内设备 -> 本机视其为已撤销并离线
    let snap = post_json_ok(a_addr, &a_token, "/api/peers/remove", &format!(r#"{{"device_id":"{b_hex}"}}"#)).await;
    let peer_b = snap["peers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["device_id_hex"] == b_hex)
        .expect("removed peer remains recorded as revoked");
    assert_eq!(peer_b["revoked"], true);
    assert_eq!(peer_b["online"], false);

    // 6) 本机主动退出信任设备群
    let snap = post_json_ok(b_addr, &b_token, "/api/group/leave", "{}").await;
    assert!(
        snap["peers"].as_array().is_some_and(|ps| ps.iter().all(|p| p["online"] != true)),
        "B must have no online peers after leaving group: {snap}"
    );

    // 7) 非法设备 ID -> 400 invalid_request
    let resp = post_auth(a_addr, &a_token, "/api/layout/drag", r#"{"device_id":"zz-not-hex","x":0,"y":0}"#).await;
    assert_eq!(resp.status, 400);
    assert_eq!(resp.json()["error"], "invalid_request");

    a_server.shutdown().await;
    b_server.shutdown().await;
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_peer_approval_can_be_confirmed_via_http_control_api() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "ctrl-approve-a", "Approve-A").await;
    let b = SimNode::spawn(&hub, "ctrl-approve-b", "Approve-B").await;
    let c = SimNode::spawn(&hub, "ctrl-approve-c", "Approve-C").await;
    let a_server = start_control(&a).await;
    let a_addr = a_server.local_addr();
    let a_token = a_server.token().to_string();
    let c_hex = device_id_to_hex(&c.id());

    // 关闭「允许群内其他设备引入新设备」后，B 与 C 配对会把 C 放进 A 的待审批列表
    post_json_ok(a_addr, &a_token, "/api/switches", r#"{"allow_peer_introduced_join":false}"#).await;
    pair_nodes(&a, &b).await;
    pair_nodes(&b, &c).await;
    wait_json(a_addr, &a_token, "/api/state", "pending approval for C", Duration::from_secs(5), |v| {
        v["pending_approvals"].as_array().is_some_and(|arr| arr.iter().any(|p| p["device_id_hex"] == c_hex))
    })
    .await;

    // 通过 HTTP 同意待审批设备后，A 与 C 自动建立直连
    let snap =
        post_json_ok(a_addr, &a_token, "/api/peers/approve", &format!(r#"{{"device_id":"{c_hex}","accept":true}}"#))
            .await;
    assert!(snap["pending_approvals"].as_array().is_some_and(|arr| arr.is_empty()));
    wait_json(a_addr, &a_token, "/api/state", "C online after approval", Duration::from_secs(5), |v| {
        v["peers"].as_array().is_some_and(|ps| ps.iter().any(|p| p["device_id_hex"] == c_hex && p["online"] == true))
    })
    .await;

    a_server.shutdown().await;
    a.shutdown().await;
    b.shutdown().await;
    c.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_switches_and_routing_patches_are_atomic_and_validate_bounds() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "ctrl-atomic-a", "Atomic-A").await;
    let server = start_control(&a).await;
    let addr = server.local_addr();
    let token = server.token().to_string();

    // 并发切换两个互不相交的开关：原子补丁不得发生读改写丢失更新。
    let (r1, r2) = tokio::join!(
        post_json_ok(addr, &token, "/api/switches", r#"{"pause_local_sharing":true}"#),
        post_json_ok(addr, &token, "/api/switches", r#"{"allow_clipboard_sync":false}"#),
    );
    assert!(r1["switches"].is_object() && r2["switches"].is_object());
    let snap = post_json_ok(addr, &token, "/api/switches", "{}").await;
    assert_eq!(snap["switches"]["pause_local_sharing"], true);
    assert_eq!(snap["switches"]["allow_clipboard_sync"], false);

    // 并发更新互不相交的路由字段：单次原子命令收敛全部字段。
    let (u1, u2) = tokio::join!(
        post_json_ok(addr, &token, "/api/routing", r#"{"focus_locked":true,"edge_buffer":true}"#),
        post_json_ok(addr, &token, "/api/routing", r#"{"shortcut_move_cursor":true,"clipboard_max_bytes":8388608}"#),
    );
    assert!(u1["routing"].is_object() && u2["routing"].is_object());
    let state = post_json_ok(addr, &token, "/api/routing", "{}").await;
    assert_eq!(state["routing"]["focus_locked"], true);
    assert_eq!(state["routing"]["edge_buffer"], true);
    assert_eq!(state["routing"]["shortcut_move_cursor"], true);
    assert_eq!(state["clipboard_max_bytes"], 8_388_608);

    // 越界 clipboard_max_bytes（0 与 128 MiB）必须被服务端拒绝。
    let too_small = post_auth(addr, &token, "/api/routing", r#"{"clipboard_max_bytes":0}"#).await;
    assert_eq!(too_small.status, 400);
    assert_eq!(too_small.json()["error"], "invalid_request");

    let too_large = post_auth(addr, &token, "/api/routing", r#"{"clipboard_max_bytes":134217728}"#).await;
    assert_eq!(too_large.status, 400);
    assert_eq!(too_large.json()["error"], "invalid_request");

    server.shutdown().await;
    a.shutdown().await;
}
