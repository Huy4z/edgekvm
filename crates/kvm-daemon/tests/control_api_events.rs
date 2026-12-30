//! 本机控制接口实时推送通道（SSE `GET /api/events`）边界测试。

mod control_harness;
mod sim_harness;

use std::time::Duration;

use control_harness::{SseClient, get_auth, get_json_ok, next_daemon_event, post_json_ok, start_control};
use kvm_daemon::config::device_id_to_hex;
use kvm_daemon::{DaemonEvent, DaemonSnapshot};
use kvm_transport::InMemoryDiscoveryHub;
use sim_harness::SimNode;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sse_stream_pushes_initial_snapshot_and_live_events() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "ctrl-sse-a", "SSE-A").await;
    let b = SimNode::spawn(&hub, "ctrl-sse-b", "SSE-B").await;
    let a_server = start_control(&a).await;
    let b_server = start_control(&b).await;
    let (a_addr, b_addr) = (a_server.local_addr(), b_server.local_addr());
    let (a_token, b_token) = (a_server.token(), b_server.token());
    let a_hex = device_id_to_hex(&a.id());

    // 浏览器 EventSource 风格：?token= + 合法回环 Origin，首帧为完整 snapshot
    let sse_path = format!("/api/events?token={a_token}");
    let origin = format!("http://127.0.0.1:{}", a_addr.port());
    let mut sse_a = SseClient::connect(a_addr, &sse_path, &[("Origin", origin.as_str())]).await;
    let first = sse_a.next_frame(Duration::from_secs(2)).await.expect("initial snapshot frame");
    assert_eq!(first.event, "snapshot");
    let initial: DaemonSnapshot = first.json();
    assert_eq!(initial.device_id, a.id());
    assert_eq!(initial.display_name, "SSE-A");

    // 开关变化与拖拽排布立即推送 StateChanged
    let snap = post_json_ok(a_addr, a_token, "/api/switches", r#"{"pause_local_sharing":true}"#).await;
    assert_eq!(snap["switches"]["pause_local_sharing"], true);
    let ev = next_daemon_event(&mut sse_a, Duration::from_secs(2), |e| matches!(e, DaemonEvent::StateChanged)).await;
    assert_eq!(ev, DaemonEvent::StateChanged);
    post_json_ok(a_addr, a_token, "/api/layout/drag", &format!(r#"{{"device_id":"{a_hex}","x":10,"y":20}}"#)).await;
    next_daemon_event(&mut sse_a, Duration::from_secs(2), |e| matches!(e, DaemonEvent::StateChanged)).await;
    post_json_ok(a_addr, a_token, "/api/switches", r#"{"pause_local_sharing":false}"#).await;

    // 被请求方用 Authorization 头建立 SSE 流，实时收到配对请求与连接建立事件
    let auth_b = format!("Bearer {b_token}");
    let mut sse_b = SseClient::connect(b_addr, "/api/events", &[("Authorization", auth_b.as_str())]).await;
    let first_b = sse_b.next_frame(Duration::from_secs(2)).await.expect("B initial snapshot frame");
    assert_eq!(first_b.event, "snapshot");
    let _: DaemonSnapshot = first_b.json();

    let init = post_json_ok(a_addr, a_token, "/api/pairing/start", &format!(r#"{{"target":"{}"}}"#, b.addr())).await;
    let requested =
        next_daemon_event(&mut sse_b, Duration::from_secs(3), |e| matches!(e, DaemonEvent::PairingRequested(_))).await;
    let DaemonEvent::PairingRequested(summary_b) = requested else { unreachable!() };
    assert_eq!(summary_b.peer_device_id, a.id());
    assert_eq!(summary_b.code, init["code"].as_str().unwrap());

    let init_session_id = init["session_id"].as_u64().unwrap();
    post_json_ok(
        a_addr,
        a_token,
        "/api/pairing/respond",
        &format!(r#"{{"session_id":{init_session_id},"accept":true}}"#),
    )
    .await;
    post_json_ok(
        b_addr,
        b_token,
        "/api/pairing/respond",
        &format!(r#"{{"session_id":{},"accept":true}}"#, summary_b.session_id),
    )
    .await;

    let completed =
        next_daemon_event(&mut sse_b, Duration::from_secs(4), |e| matches!(e, DaemonEvent::PairingCompleted { .. }))
            .await;
    assert!(matches!(
        completed,
        DaemonEvent::PairingCompleted { peer_device_id, ref peer_name }
            if peer_device_id == a.id() && peer_name == "SSE-A"
    ));
    let connected = next_daemon_event(
        &mut sse_b,
        Duration::from_secs(4),
        |e| matches!(e, DaemonEvent::PeerConnected { device_id, .. } if *device_id == a.id()),
    )
    .await;
    assert!(matches!(connected, DaemonEvent::PeerConnected { .. }));

    // A 侧 SSE 也应实时收到 PeerConnected，且与 GET /api/state 状态一致
    let a_connected = next_daemon_event(
        &mut sse_a,
        Duration::from_secs(4),
        |e| matches!(e, DaemonEvent::PeerConnected { device_id, .. } if *device_id == b.id()),
    )
    .await;
    assert!(matches!(a_connected, DaemonEvent::PeerConnected { .. }));
    let final_state = get_json_ok(b_addr, b_token, "/api/state").await;
    assert_eq!(final_state["peers"][0]["online"], true);

    a_server.shutdown().await;
    b_server.shutdown().await;
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sse_enforces_subscriber_limit_and_nosniff_header() {
    let hub = InMemoryDiscoveryHub::new();
    let node = SimNode::spawn(&hub, "ctrl-sse-cap", "SSE-Cap").await;
    let server = start_control(&node).await;
    let addr = server.local_addr();
    let token = server.token().to_string();
    let auth = format!("Bearer {token}");

    let mut clients = Vec::new();
    for _ in 0..16 {
        let mut client = SseClient::connect(addr, "/api/events", &[("Authorization", auth.as_str())]).await;
        let first = client.next_frame(Duration::from_secs(2)).await.expect("initial snapshot frame");
        assert_eq!(first.event, "snapshot");
        clients.push(client);
    }

    // 第 17 个并发 SSE 订阅者必须收到 503 too_many_sse_clients。
    let overflow = get_auth(addr, &token, "/api/events").await;
    assert_eq!(overflow.status, 503);
    assert_eq!(overflow.json()["error"], "too_many_sse_clients");
    assert_eq!(overflow.headers.get("x-content-type-options").map(String::as_str), Some("nosniff"));

    drop(clients);
    server.shutdown().await;
    node.shutdown().await;
}
