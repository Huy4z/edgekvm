//! 本机控制接口边界自动化测试套件（真实回环 TCP，无需启动浏览器）。
//!
//! 本文件覆盖安全边界（非回环绑定拒绝、口令校验、Origin/Host 防跨域）、局域网发现扫描与
//! 全 HTTP 6 位配对码流程；日常排布/开关操作见 `control_api_ops.rs`，SSE 实时推送见
//! `control_api_events.rs`。接缝：`ControlServer` + `DaemonHandle`。

mod control_harness;
mod sim_harness;

use std::time::Duration;

use control_harness::{get_auth, http_request, post_auth, post_json_ok, start_control, wait_json};
use kvm_daemon::ControlError;
use kvm_daemon::config::device_id_to_hex;
use kvm_transport::InMemoryDiscoveryHub;
use sim_harness::SimNode;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_non_loopback_control_bind_at_startup() {
    let hub = InMemoryDiscoveryHub::new();
    let node = SimNode::spawn(&hub, "ctrl-bind", "Bind-Node").await;

    let err = kvm_daemon::ControlServer::start(node.handle.clone(), "0.0.0.0:0")
        .await
        .expect_err("control API must refuse non-loopback bind");
    assert!(
        matches!(err, ControlError::NonLoopbackBind(addr) if addr.ip().is_unspecified()),
        "expected NonLoopbackBind, got {err}"
    );

    let err = kvm_daemon::ControlServer::start(node.handle.clone(), "[::]:0")
        .await
        .expect_err("control API must refuse unspecified IPv6 bind");
    assert!(matches!(err, ControlError::NonLoopbackBind(_)), "expected NonLoopbackBind, got {err}");

    node.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_api_requires_valid_token_for_reads_writes_and_sse() {
    let hub = InMemoryDiscoveryHub::new();
    let node = SimNode::spawn(&hub, "ctrl-auth", "Auth-Node").await;
    let server = start_control(&node).await;
    let addr = server.local_addr();
    assert!(addr.ip().is_loopback(), "control server must bind loopback, got {addr}");
    let port = addr.port();

    // GET /api/state 无口令 -> 401 missing_token
    let resp = http_request(addr, "GET", "/api/state", &[], None).await;
    assert_eq!(resp.status, 401);
    assert_eq!(resp.json()["error"], "missing_token");

    // POST /api/switches 无口令 -> 401 missing_token
    let body = r#"{"allow_discovery_and_pairing":false,"pause_local_sharing":false,"allow_incoming_control":true,"allow_clipboard_sync":true,"allow_peer_introduced_join":true}"#;
    let resp = http_request(addr, "POST", "/api/switches", &[], Some(body)).await;
    assert_eq!(resp.status, 401);
    assert_eq!(resp.json()["error"], "missing_token");

    // 错误口令（Authorization 与 X-EdgeKVM-Token 任一种）-> 401 invalid_token
    let resp = http_request(addr, "GET", "/api/state", &[("Authorization", "Bearer deadbeef")], None).await;
    assert_eq!(resp.status, 401);
    assert_eq!(resp.json()["error"], "invalid_token");
    let resp = http_request(addr, "GET", "/api/state", &[("X-EdgeKVM-Token", "deadbeef")], None).await;
    assert_eq!(resp.status, 401);
    assert_eq!(resp.json()["error"], "invalid_token");

    // SSE 无口令 / 错误口令同样拒绝，且返回明确 JSON 错误
    let resp = http_request(addr, "GET", "/api/events", &[], None).await;
    assert_eq!(resp.status, 401);
    assert_eq!(resp.json()["error"], "missing_token");
    let resp = http_request(addr, "GET", "/api/events?token=deadbeef", &[], None).await;
    assert_eq!(resp.status, 401);
    assert_eq!(resp.json()["error"], "invalid_token");

    // ?token= 查询参数仅限 GET /api/events，不能用于普通接口
    let query_path = format!("/api/state?token={}", server.token());
    let resp = http_request(addr, "GET", &query_path, &[], None).await;
    assert_eq!(resp.status, 401);
    assert_eq!(resp.json()["error"], "missing_token");

    // 正确口令（两种头均可）可读取完整状态
    let resp = get_auth(addr, server.token(), "/api/state").await;
    assert_eq!(resp.status, 200);
    let snap: serde_json::Value = resp.json();
    assert_eq!(snap["display_name"], "Auth-Node");
    let resp = http_request(addr, "GET", "/api/state", &[("X-EdgeKVM-Token", server.token())], None).await;
    assert_eq!(resp.status, 200);

    // 口令为每次启动随机 64 位十六进制，control_url 使用 #token 片段避免 Referer 泄漏
    let token = server.token();
    assert_eq!(token.len(), 64, "token must be 256-bit hex");
    assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(server.control_url(), format!("http://127.0.0.1:{port}/#token={token}"));
    let second = start_control(&node).await;
    assert_ne!(second.token(), token, "token must be freshly generated per server start");
    second.shutdown().await;

    // 静态占位页无需口令即可加载
    let resp = http_request(addr, "GET", "/", &[], None).await;
    assert_eq!(resp.status, 200);
    assert!(resp.headers.get("content-type").is_some_and(|v| v.contains("text/html")));

    server.shutdown().await;
    node.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_url_brackets_ipv6_loopback_address() {
    let hub = InMemoryDiscoveryHub::new();
    let node = SimNode::spawn(&hub, "ctrl-ipv6-url", "IPv6-Node").await;
    let server = kvm_daemon::ControlServer::start(node.handle.clone(), "[::1]:0")
        .await
        .expect("control server should bind IPv6 loopback");
    let addr = server.local_addr();
    assert!(addr.is_ipv6() && addr.ip().is_loopback(), "expected IPv6 loopback, got {addr}");
    assert_eq!(server.control_url(), format!("http://[::1]:{}/#token={}", addr.port(), server.token()));

    server.shutdown().await;
    node.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_cross_origin_and_bad_host_even_with_valid_token() {
    let hub = InMemoryDiscoveryHub::new();
    let node = SimNode::spawn(&hub, "ctrl-origin", "Origin-Node").await;
    let server = start_control(&node).await;
    let addr = server.local_addr();
    let port = addr.port();
    let token = server.token().to_string();
    let auth = format!("Bearer {token}");
    let switches_body = r#"{"allow_discovery_and_pairing":false,"pause_local_sharing":false,"allow_incoming_control":true,"allow_clipboard_sync":true,"allow_peer_introduced_join":true}"#;

    // 恶意网页跨域来源与 DNS 重绑定式坏 Host（即使携带正确口令）都必须 403
    let bad_origins = [
        "https://evil.example".to_string(),
        "http://192.168.1.50:24801".to_string(),
        "null".to_string(),
        format!("http://127.0.0.1:{}", port.wrapping_add(1)),
        format!("https://127.0.0.1:{port}"),
    ];
    for origin in &bad_origins {
        let headers = [("Authorization", auth.as_str()), ("Origin", origin.as_str())];
        let resp = http_request(addr, "GET", "/api/state", &headers, None).await;
        assert_eq!(resp.status, 403, "GET with Origin {origin} must be forbidden");
        assert_eq!(resp.json()["error"], "forbidden_origin");
        let resp = http_request(addr, "POST", "/api/switches", &headers, Some(switches_body)).await;
        assert_eq!(resp.status, 403, "POST with Origin {origin} must be forbidden");
        assert_eq!(resp.json()["error"], "forbidden_origin");
    }

    let bad_hosts = [
        "evil.example".to_string(),
        format!("127.0.0.1:{}", port.wrapping_add(1)),
        "localhost".to_string(),
        "127.0.0.2:24801".to_string(),
    ];
    for host in &bad_hosts {
        let headers = [("Authorization", auth.as_str()), ("Host", host.as_str())];
        let resp = http_request(addr, "GET", "/api/state", &headers, None).await;
        assert_eq!(resp.status, 403, "GET with Host {host} must be forbidden");
        assert_eq!(resp.json()["error"], "forbidden_host");
    }

    // SSE 同样校验来源：带合法 query token 但 Origin 非法 -> 403
    let sse_path = format!("/api/events?token={token}");
    let resp = http_request(addr, "GET", &sse_path, &[("Origin", "https://evil.example")], None).await;
    assert_eq!(resp.status, 403);
    assert_eq!(resp.json()["error"], "forbidden_origin");

    // 三种回环 Host + Origin 组合均被放行
    for (host, origin) in [
        (format!("127.0.0.1:{port}"), format!("http://127.0.0.1:{port}")),
        (format!("localhost:{port}"), format!("http://localhost:{port}")),
        (format!("[::1]:{port}"), format!("http://[::1]:{port}")),
    ] {
        let headers = [("Authorization", auth.as_str()), ("Host", host.as_str()), ("Origin", origin.as_str())];
        let resp = http_request(addr, "GET", "/api/state", &headers, None).await;
        assert_eq!(resp.status, 200, "Host {host} + Origin {origin} must be allowed, body={}", resp.body);
    }

    server.shutdown().await;
    node.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_scan_returns_peers_and_firewall_guidance_over_http() {
    let hub = InMemoryDiscoveryHub::new();
    let scanner = SimNode::spawn(&hub, "ctrl-disc-a", "Discover-A").await;
    let target = SimNode::spawn(&hub, "ctrl-disc-b", "Discover-B").await;
    let server = start_control(&scanner).await;
    let addr = server.local_addr();
    let token = server.token().to_string();

    // 正常扫描发现局域网内等待配对的设备
    let body = post_json_ok(addr, &token, "/api/discovery/scan", "{}").await;
    assert_eq!(body["firewall_warning"], false);
    assert!(body["firewall_guidance"].is_null(), "no guidance when firewall check passes");
    let peers = body["peers"].as_array().expect("peers array");
    let found = peers
        .iter()
        .find(|p| p["device_id_hex"] == device_id_to_hex(&target.id()))
        .unwrap_or_else(|| panic!("target peer not discovered: {peers:?}"));
    assert_eq!(found["display_name"], "Discover-B");
    assert_eq!(found["tcp_port"], target.addr().port());
    assert_eq!(found["is_trusted"], false);
    assert_eq!(found["addr"], target.addr().to_string());

    // 模拟本机防火墙阻断发现 -> 返回 firewall_warning 与本地化提示文案
    scanner.discovery.set_firewall_blocked(true);
    let body = post_json_ok(addr, &token, "/api/discovery/scan", "").await;
    assert_eq!(body["firewall_warning"], true);
    let guidance = body["firewall_guidance"].as_str().expect("firewall guidance string");
    assert!(guidance.contains("防火墙") && guidance.contains("EdgeKVM"), "unexpected guidance: {guidance}");

    server.shutdown().await;
    scanner.shutdown().await;
    target.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pairing_flow_can_be_driven_entirely_through_http_control_api() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "ctrl-pair-a", "Pair-A").await;
    let b = SimNode::spawn(&hub, "ctrl-pair-b", "Pair-B").await;
    let a_server = start_control(&a).await;
    let b_server = start_control(&b).await;
    let (a_addr, b_addr) = (a_server.local_addr(), b_server.local_addr());
    let (a_token, b_token) = (a_server.token().to_string(), b_server.token().to_string());
    let (a_hex, b_hex) = (device_id_to_hex(&a.id()), device_id_to_hex(&b.id()));

    // 发起方通过 HTTP 手动输入对端地址发起配对，拿到 6 位配对码
    let init = post_json_ok(a_addr, &a_token, "/api/pairing/start", &format!(r#"{{"target":"{}"}}"#, b.addr())).await;
    let init_session_id = init["session_id"].as_u64().expect("initiator session_id");
    let code = init["code"].as_str().expect("code string").to_string();
    let code_formatted = init["code_formatted"].as_str().expect("code_formatted string").to_string();
    assert_eq!(code_formatted, code);
    let digits = code_formatted.replace(' ', "");
    assert_eq!(digits.len(), 6, "pairing code must be 6 digits: {code_formatted:?}");
    assert!(digits.chars().all(|c| c.is_ascii_digit()));
    assert_eq!(init["role"], "Initiator");
    assert_eq!(init["peer_device_id_hex"], b_hex);

    // 被请求方通过 GET /api/state 看到挂起配对会话，且双端配对码完全一致
    let state_b = wait_json(b_addr, &b_token, "/api/state", "responder pending pairing", Duration::from_secs(3), |v| {
        v["pending_pairings"].as_array().is_some_and(|arr| !arr.is_empty())
    })
    .await;
    let pending = &state_b["pending_pairings"][0];
    let resp_session_id = pending["session_id"].as_u64().expect("responder session_id");
    assert_eq!(pending["code"], code);
    assert_eq!(pending["code_formatted"], code);
    assert_eq!(pending["role"], "Responder");
    assert_eq!(pending["peer_device_id_hex"], a_hex);

    // 双端通过 HTTP 确认配对后，两台后台引擎自动建立 mTLS 直连
    post_json_ok(
        a_addr,
        &a_token,
        "/api/pairing/respond",
        &format!(r#"{{"session_id":{init_session_id},"accept":true}}"#),
    )
    .await;
    post_json_ok(
        b_addr,
        &b_token,
        "/api/pairing/respond",
        &format!(r#"{{"session_id":{resp_session_id},"accept":true}}"#),
    )
    .await;

    wait_json(a_addr, &a_token, "/api/state", "A sees B online", Duration::from_secs(5), |v| {
        v["peers"].as_array().is_some_and(|ps| ps.iter().any(|p| p["device_id_hex"] == b_hex && p["online"] == true))
    })
    .await;
    let final_b = wait_json(b_addr, &b_token, "/api/state", "B sees A online", Duration::from_secs(5), |v| {
        v["peers"].as_array().is_some_and(|ps| ps.iter().any(|p| p["device_id_hex"] == a_hex && p["online"] == true))
    })
    .await;
    assert_eq!(final_b["peers"][0]["display_name"], "Pair-A");

    // 坏请求体与空目标返回明确 400 JSON 错误
    let resp = post_auth(a_addr, &a_token, "/api/pairing/start", "not-json").await;
    assert_eq!(resp.status, 400);
    assert_eq!(resp.json()["error"], "invalid_json");
    let resp = post_auth(a_addr, &a_token, "/api/pairing/start", r#"{"target":"   "}"#).await;
    assert_eq!(resp.status, 400);
    assert_eq!(resp.json()["error"], "invalid_request");

    a_server.shutdown().await;
    b_server.shutdown().await;
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_hardening_rejects_duplicate_headers_transfer_encoding_and_bad_referer() {
    let hub = InMemoryDiscoveryHub::new();
    let node = SimNode::spawn(&hub, "ctrl-harden", "Harden-A").await;
    let server = start_control(&node).await;
    let addr = server.local_addr();
    let token = server.token().to_string();
    let auth = format!("Bearer {token}");
    let host = format!("127.0.0.1:{}", addr.port());
    let valid_referer = format!("http://{host}/");

    // 正常 API 响应必须携带 nosniff 且允许合法回环 Referer。
    let ok = http_request(
        addr,
        "GET",
        "/api/state",
        &[("Authorization", auth.as_str()), ("Referer", valid_referer.as_str())],
        None,
    )
    .await;
    assert_eq!(ok.status, 200);
    assert_eq!(ok.headers.get("x-content-type-options").map(String::as_str), Some("nosniff"));

    // 非回环 Referer -> 403 forbidden_origin。
    let bad_ref = http_request(
        addr,
        "GET",
        "/api/state",
        &[("Authorization", auth.as_str()), ("Referer", "http://evil.example/page")],
        None,
    )
    .await;
    assert_eq!(bad_ref.status, 403);
    assert_eq!(bad_ref.json()["error"], "forbidden_origin");

    // 重复关键请求头（Host / Origin / Content-Length / Authorization）与 Transfer-Encoding -> 400。
    let dup_host = http_request(
        addr,
        "GET",
        "/api/state",
        &[("Host", host.as_str()), ("Host", host.as_str()), ("Authorization", auth.as_str())],
        None,
    )
    .await;
    assert_eq!(dup_host.status, 400);

    let dup_origin = http_request(
        addr,
        "GET",
        "/api/state",
        &[
            ("Origin", format!("http://{host}").as_str()),
            ("Origin", format!("http://{host}").as_str()),
            ("Authorization", auth.as_str()),
        ],
        None,
    )
    .await;
    assert_eq!(dup_origin.status, 400);

    let dup_cl = http_request(
        addr,
        "POST",
        "/api/switches",
        &[("Authorization", auth.as_str()), ("Content-Length", "2"), ("Content-Length", "2")],
        Some("{}"),
    )
    .await;
    assert_eq!(dup_cl.status, 400);

    let dup_auth = http_request(
        addr,
        "GET",
        "/api/state",
        &[("Authorization", auth.as_str()), ("Authorization", auth.as_str())],
        None,
    )
    .await;
    assert_eq!(dup_auth.status, 400);

    let te = http_request(
        addr,
        "POST",
        "/api/switches",
        &[("Authorization", auth.as_str()), ("Transfer-Encoding", "chunked")],
        Some("{}"),
    )
    .await;
    assert_eq!(te.status, 400);

    server.shutdown().await;
    node.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connection_limit_returns_503_and_never_stalls_recovery_or_shutdown() {
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpStream;

    let hub = InMemoryDiscoveryHub::new();
    let node = SimNode::spawn(&hub, "ctrl-busy", "Busy-A").await;
    let server = start_control(&node).await;
    let addr = server.local_addr();
    let token = server.token().to_string();

    // 占满全部 64 条并发控制连接。
    let mut held = Vec::with_capacity(64);
    for _ in 0..64 {
        held.push(TcpStream::connect(addr).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 第 65 条连接应立即收到 503 server_busy JSON，且不阻塞主循环。
    let mut overflow = TcpStream::connect(addr).await.unwrap();
    let mut raw = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), overflow.read_to_end(&mut raw))
        .await
        .expect("503 busy response must arrive promptly")
        .unwrap();
    let text = String::from_utf8_lossy(&raw);
    assert!(text.starts_with("HTTP/1.1 503 Service Unavailable"), "unexpected 503 head: {text:?}");
    assert!(text.contains("server_busy"), "expected server_busy error code: {text:?}");

    // 释放 1 条连接后，正常受鉴权控制接口立刻恢复可用。
    drop(held.pop());
    tokio::time::sleep(Duration::from_millis(50)).await;
    let auth = format!("Bearer {token}");
    let ok = http_request(addr, "GET", "/api/state", &[("Authorization", auth.as_str())], None).await;
    assert_eq!(ok.status, 200);

    // 再次占满并触发 503 后立刻 shutdown，必须远快于常规 5s 写超时完成。
    held.push(TcpStream::connect(addr).await.unwrap());
    tokio::time::sleep(Duration::from_millis(50)).await;
    let _extra = TcpStream::connect(addr).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), server.shutdown())
        .await
        .expect("ControlServer::shutdown must not be stalled by busy 503 responses");

    drop(held);
    node.shutdown().await;
}
