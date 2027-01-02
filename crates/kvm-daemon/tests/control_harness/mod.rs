//! 本机控制接口边界测试的轻量回环 HTTP/SSE 客户端脚手架（不依赖浏览器或额外 crate）。
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

use kvm_daemon::{ControlServer, DaemonEvent};
use serde::de::DeserializeOwned;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use crate::sim_harness::SimNode;

/// 启动绑定随机回环端口的控制接口服务。
pub async fn start_control(node: &SimNode) -> ControlServer {
    ControlServer::start(node.handle.clone(), "127.0.0.1:0").await.expect("start loopback control server")
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: String,
}

impl HttpResponse {
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_else(|err| {
            panic!("response body is not JSON ({err}): status={} body={:?}", self.status, self.body)
        })
    }

    pub fn json_ok<T: DeserializeOwned>(&self) -> T {
        assert_eq!(self.status, 200, "expected 200, got {} body={}", self.status, self.body);
        serde_json::from_str(&self.body)
            .unwrap_or_else(|err| panic!("failed to decode JSON ({err}): body={:?}", self.body))
    }
}

fn host_for(addr: SocketAddr) -> String {
    match addr.ip() {
        std::net::IpAddr::V6(_) => format!("[::1]:{}", addr.port()),
        std::net::IpAddr::V4(_) => format!("127.0.0.1:{}", addr.port()),
    }
}

fn build_request(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> Vec<u8> {
    let mut req = format!("{method} {path} HTTP/1.1\r\n");
    let has = |name: &str| headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name));
    if !has("host") {
        req.push_str(&format!("Host: {}\r\n", host_for(addr)));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        if !has("content-length") {
            req.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
        if !has("content-type") {
            req.push_str("Content-Type: application/json\r\n");
        }
    }
    if !has("connection") {
        req.push_str("Connection: close\r\n");
    }
    req.push_str("\r\n");
    if let Some(b) = body {
        req.push_str(b);
    }
    req.into_bytes()
}

fn parse_response(raw: &[u8]) -> HttpResponse {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("HTTP response must contain header terminator");
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line.split_whitespace().nth(1).expect("status code").parse().expect("numeric status");
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let body = String::from_utf8_lossy(&raw[split + 4..]).to_string();
    HttpResponse { status, headers, body }
}

/// 发送任意原始 HTTP/1.1 请求（默认补全合法 Host 与 `Connection: close`）。
pub async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).await.expect("connect control server");
    stream.write_all(&build_request(addr, method, path, headers, body)).await.expect("write request");
    stream.flush().await.expect("flush request");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read response");
    parse_response(&raw)
}

/// 带合法 Bearer 口令的 GET 请求。
pub async fn get_auth(addr: SocketAddr, token: &str, path: &str) -> HttpResponse {
    let auth = format!("Bearer {token}");
    http_request(addr, "GET", path, &[("Authorization", auth.as_str())], None).await
}

/// 带合法 Bearer 口令的 JSON POST 请求。
pub async fn post_auth(addr: SocketAddr, token: &str, path: &str, body: &str) -> HttpResponse {
    let auth = format!("Bearer {token}");
    http_request(addr, "POST", path, &[("Authorization", auth.as_str())], Some(body)).await
}

/// 带口令 POST 并断言 200，返回解析后的 JSON。
pub async fn post_json_ok(addr: SocketAddr, token: &str, path: &str, body: &str) -> serde_json::Value {
    let resp = post_auth(addr, token, path, body).await;
    assert_eq!(resp.status, 200, "POST {path} failed: status={} body={}", resp.status, resp.body);
    resp.json()
}

/// 带口令 GET 并断言 200，返回解析后的 JSON。
pub async fn get_json_ok(addr: SocketAddr, token: &str, path: &str) -> serde_json::Value {
    let resp = get_auth(addr, token, path).await;
    assert_eq!(resp.status, 200, "GET {path} failed: status={} body={}", resp.status, resp.body);
    resp.json()
}

/// 轮询带口令 GET 接口直到 JSON 响应满足断言条件。
pub async fn wait_json<F>(
    addr: SocketAddr,
    token: &str,
    path: &str,
    desc: &str,
    timeout: Duration,
    mut pred: F,
) -> serde_json::Value
where
    F: FnMut(&serde_json::Value) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let resp = get_auth(addr, token, path).await;
        if resp.status == 200 {
            let value = resp.json();
            if pred(&value) {
                return value;
            }
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for: {desc}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[derive(Debug, Clone)]
pub struct SseFrame {
    pub event: String,
    pub data: String,
}

impl SseFrame {
    pub fn json<T: DeserializeOwned>(&self) -> T {
        serde_json::from_str(&self.data).unwrap_or_else(|err| {
            panic!("SSE frame is not valid JSON ({err}): event={} data={:?}", self.event, self.data)
        })
    }
}

/// 真实回环 SSE 长连接客户端，用于逐帧读取 `text/event-stream`。
pub struct SseClient {
    reader: BufReader<TcpStream>,
}

impl SseClient {
    pub async fn connect(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> Self {
        let mut stream = TcpStream::connect(addr).await.expect("connect SSE stream");
        let req = build_request(addr, "GET", path, headers, None);
        stream.write_all(&req).await.expect("write SSE request");
        stream.flush().await.expect("flush SSE request");
        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).await.expect("read SSE status line");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .unwrap_or_else(|| panic!("malformed HTTP status line: {status_line:?}"))
            .parse()
            .expect("numeric status");
        let mut content_type = String::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.expect("read SSE header");
            assert!(n > 0, "connection closed before SSE headers completed");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':')
                && name.eq_ignore_ascii_case("content-type")
            {
                content_type = value.trim().to_ascii_lowercase();
            }
        }
        if status != 200 {
            let mut body = String::new();
            let _ = reader.read_to_string(&mut body).await;
            panic!("SSE handshake failed with status {status}, body={body:?}");
        }
        assert!(content_type.contains("text/event-stream"), "unexpected SSE content-type: {content_type:?}");
        Self { reader }
    }

    async fn read_frame(&mut self) -> Option<SseFrame> {
        let mut event = None;
        let mut data_lines: Vec<String> = Vec::new();
        loop {
            let mut line = String::new();
            let n = self.reader.read_line(&mut line).await.ok()?;
            if n == 0 {
                return None;
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                if event.is_some() || !data_lines.is_empty() {
                    return Some(SseFrame { event: event.take().unwrap_or_default(), data: data_lines.join("\n") });
                }
                continue;
            }
            if trimmed.starts_with(':') {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("event:") {
                event = Some(rest.trim().to_string());
            } else if let Some(rest) = trimmed.strip_prefix("data:") {
                data_lines.push(rest.trim_start().to_string());
            }
        }
    }

    /// 在给定超时内读取下一帧 SSE；超时或流关闭返回 `None`。
    pub async fn next_frame(&mut self, timeout: Duration) -> Option<SseFrame> {
        tokio::time::timeout(timeout, self.read_frame()).await.ok().flatten()
    }
}

/// 在 SSE 流上等待满足条件的一条实时 `DaemonEvent`（忽略快照帧与无关事件）。
pub async fn next_daemon_event<F>(sse: &mut SseClient, timeout: Duration, mut pred: F) -> DaemonEvent
where
    F: FnMut(&DaemonEvent) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for matching SSE daemon event");
        let Some(frame) = sse.next_frame(remaining).await else {
            panic!("SSE stream closed or timed out before matching event");
        };
        if frame.event != "daemon_event" {
            continue;
        }
        let event: DaemonEvent = frame.json();
        if pred(&event) {
            return event;
        }
    }
}
