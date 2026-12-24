//! 本机回环 HTTP/1.1 + SSE 控制接口服务器（基于 `tokio::net::TcpListener`，零额外重依赖）。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;

use crate::control_api::ErrorBody;
use crate::control_auth::{AuthError, AuthRequest, ControlAuth, ControlError, generate_token, resolve_loopback_bind};
use crate::control_routes::{ControlRouter, DispatchResult};
use crate::daemon_handle::DaemonHandle;
use crate::daemon_state::{DaemonEvent, DaemonSnapshot};

const MAX_HEAD_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// 内嵌控制界面静态资源钩子（#19 将替换为完整静态网页）。
#[derive(Debug, Clone)]
pub struct ControlUiAssets {
    pub index_html: String,
    pub app_js: Option<String>,
    pub style_css: Option<String>,
}

impl Default for ControlUiAssets {
    fn default() -> Self {
        Self {
            index_html: "<!doctype html><html><head><meta charset=\"utf-8\"><title>EdgeKVM</title></head>\
<body><main><h1>EdgeKVM 控制界面占位页</h1>\
<p>本机控制接口已就绪。请使用启动日志中的带口令地址打开页面。</p></main></body></html>"
                .to_string(),
            app_js: None,
            style_css: None,
        }
    }
}

/// 运行在真实回环 TCP 上的本机控制接口服务器。
pub struct ControlServer {
    local_addr: SocketAddr,
    auth: ControlAuth,
    shutdown_tx: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl ControlServer {
    /// 在指定回环地址启动控制接口（拒绝任何非回环地址）。
    pub async fn start(handle: DaemonHandle, bind: &str) -> Result<Self, ControlError> {
        Self::start_with_assets(handle, bind, ControlUiAssets::default()).await
    }

    pub async fn start_with_assets(
        handle: DaemonHandle,
        bind: &str,
        assets: ControlUiAssets,
    ) -> Result<Self, ControlError> {
        let requested = resolve_loopback_bind(bind)?;
        let listener = TcpListener::bind(requested).await?;
        let local_addr = listener.local_addr()?;
        let auth = ControlAuth::new(generate_token(), local_addr.port());
        let router = Arc::new(ControlRouter::new(handle));
        let assets = Arc::new(assets);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let accept_shutdown = shutdown_rx.clone();
        let task = tokio::spawn(accept_loop(listener, auth.clone(), router, assets, accept_shutdown));
        Ok(Self { local_addr, auth, shutdown_tx, task: Some(task) })
    }

    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn token(&self) -> &str {
        self.auth.token()
    }

    /// 带一次性口令的本机页面地址；口令放在 URL fragment 中，避免经 Referer 或日志查询串泄漏。
    pub fn control_url(&self) -> String {
        format!("http://127.0.0.1:{}/#token={}", self.local_addr.port(), self.token())
    }

    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl std::fmt::Debug for ControlServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlServer").field("local_addr", &self.local_addr).field("token", &"<redacted>").finish()
    }
}

async fn accept_loop(
    listener: TcpListener,
    auth: ControlAuth,
    router: Arc<ControlRouter>,
    assets: Arc<ControlUiAssets>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let Ok((stream, _peer)) = accepted else { continue; };
                let auth = auth.clone();
                let router = router.clone();
                let assets = assets.clone();
                let conn_shutdown = shutdown_rx.clone();
                tokio::spawn(async move {
                    handle_connection(stream, auth, router, assets, conn_shutdown).await;
                });
            }
        }
    }
}

struct HttpRequest {
    method: String,
    path: String,
    query_token: Option<String>,
    host: Option<String>,
    origin: Option<String>,
    authorization: Option<String>,
    x_edgekvm_token: Option<String>,
    body: Vec<u8>,
}

struct ParsedHead {
    method: String,
    path: String,
    query_token: Option<String>,
    headers: Vec<(String, String)>,
}

fn parse_head(head: &str) -> Option<ParsedHead> {
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?;
    let _version = parts.next()?;
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), Some(q)),
        None => (target.to_string(), None),
    };
    let query_token = query.and_then(|q| {
        q.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == "token").then(|| value.to_string())
        })
    });
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
    Some(ParsedHead { method, path, query_token, headers })
}

async fn read_request(stream: &mut TcpStream) -> Result<HttpRequest, String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err("request headers too large".to_string());
        }
        let n = stream.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("connection closed before request headers".to_string());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let parsed = parse_head(&head).ok_or_else(|| "malformed request head".to_string())?;
    let mut content_length = 0usize;
    let mut host = None;
    let mut origin = None;
    let mut authorization = None;
    let mut x_edgekvm_token = None;
    for (name, value) in parsed.headers {
        match name.as_str() {
            "content-length" => {
                content_length = value.parse().map_err(|_| "invalid Content-Length".to_string())?;
            }
            "host" => host = Some(value),
            "origin" => origin = Some(value),
            "authorization" => authorization = Some(value),
            "x-edgekvm-token" => x_edgekvm_token = Some(value),
            _ => {}
        }
    }
    if content_length > MAX_BODY_BYTES {
        return Err("request body too large".to_string());
    }
    let body_start = head_end + 4;
    while buf.len() < body_start + content_length {
        let n = stream.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("connection closed before request body".to_string());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = buf[body_start..body_start + content_length].to_vec();
    Ok(HttpRequest {
        method: parsed.method,
        path: parsed.path,
        query_token: parsed.query_token,
        host,
        origin,
        authorization,
        x_edgekvm_token,
        body,
    })
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        _ => "OK",
    }
}

async fn write_json_response(stream: &mut TcpStream, status: u16, body: &str) {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        reason_phrase(status),
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
    let _ = stream.flush().await;
}

fn auth_error_json(err: AuthError) -> String {
    let body = ErrorBody::new(err.error_code(), err.message());
    serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string())
}

async fn handle_connection(
    mut stream: TcpStream,
    auth: ControlAuth,
    router: Arc<ControlRouter>,
    assets: Arc<ControlUiAssets>,
    shutdown_rx: watch::Receiver<bool>,
) {
    let _ = stream.set_nodelay(true);
    let request = match tokio::time::timeout(READ_TIMEOUT, read_request(&mut stream)).await {
        Ok(Ok(req)) => req,
        Ok(Err(msg)) => {
            let body = ErrorBody::new("bad_request", msg);
            write_json_response(&mut stream, 400, &serde_json::to_string(&body).unwrap_or_default()).await;
            return;
        }
        Err(_) => return,
    };

    // 所有请求（含静态资源）都必须来自合法回环 Host/Origin，防止 DNS 重绑定与跨域调用。
    if let Err(err) = auth.validate_host_origin(request.host.as_deref(), request.origin.as_deref()) {
        write_json_response(&mut stream, err.status_code(), &auth_error_json(err)).await;
        return;
    }

    if request.path == "/" || request.path == "/index.html" {
        write_static_html(&mut stream, &assets.index_html).await;
        return;
    }
    if request.path == "/app.js" {
        match &assets.app_js {
            Some(js) => write_static_asset(&mut stream, "text/javascript; charset=utf-8", js).await,
            None => write_json_error(&mut stream, 404, "not_found", "no control UI script embedded").await,
        }
        return;
    }
    if request.path == "/style.css" {
        match &assets.style_css {
            Some(css) => write_static_asset(&mut stream, "text/css; charset=utf-8", css).await,
            None => write_json_error(&mut stream, 404, "not_found", "no control UI stylesheet embedded").await,
        }
        return;
    }

    if request.path.starts_with("/api/") {
        let auth_req = AuthRequest {
            method: &request.method,
            path: &request.path,
            host: request.host.as_deref(),
            origin: request.origin.as_deref(),
            authorization: request.authorization.as_deref(),
            x_edgekvm_token: request.x_edgekvm_token.as_deref(),
            query_token: request.query_token.as_deref(),
        };
        if let Err(err) = auth.authorize_token(&auth_req) {
            write_json_response(&mut stream, err.status_code(), &auth_error_json(err)).await;
            return;
        }
    }

    let result = router.dispatch(&request.method, &request.path, &request.body).await;
    match result {
        DispatchResult::Json { status, body } => write_json_response(&mut stream, status, &body).await,
        DispatchResult::Sse => {
            handle_sse(stream, router.handle().clone(), shutdown_rx).await;
        }
    }
}

async fn write_static_html(stream: &mut TcpStream, html: &str) {
    write_static_asset(stream, "text/html; charset=utf-8", html).await;
}

async fn write_static_asset(stream: &mut TcpStream, content_type: &str, content: &str) {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        content.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(content.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn write_json_error(stream: &mut TcpStream, status: u16, code: &str, message: &str) {
    let body = ErrorBody::new(code, message);
    write_json_response(stream, status, &serde_json::to_string(&body).unwrap_or_default()).await;
}

fn format_sse(event: &str, data: &str) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

async fn write_sse_snapshot(stream: &mut TcpStream, snapshot: &DaemonSnapshot) -> std::io::Result<()> {
    let data = serde_json::to_string(snapshot).map_err(std::io::Error::other)?;
    stream.write_all(format_sse("snapshot", &data).as_bytes()).await?;
    stream.flush().await
}

async fn write_sse_event(stream: &mut TcpStream, event: &DaemonEvent) -> std::io::Result<()> {
    let data = serde_json::to_string(event).map_err(std::io::Error::other)?;
    stream.write_all(format_sse("daemon_event", &data).as_bytes()).await?;
    stream.flush().await
}

async fn handle_sse(mut stream: TcpStream, handle: DaemonHandle, mut shutdown_rx: watch::Receiver<bool>) {
    // 先订阅事件再取快照，避免快照与实时流之间漏事件；重复快照事件对客户端是幂等的。
    let mut events = handle.subscribe();
    let snapshot = match handle.snapshot().await {
        Ok(snapshot) => snapshot,
        Err(err) => {
            let body = ErrorBody::new("daemon_error", err.to_string());
            write_json_response(&mut stream, 500, &serde_json::to_string(&body).unwrap_or_default()).await;
            return;
        }
    };
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\
                Connection: close\r\n\r\n";
    if stream.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    if write_sse_snapshot(&mut stream, &snapshot).await.is_err() {
        return;
    }
    let mut keepalive = tokio::time::interval(Duration::from_secs(15));
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    keepalive.tick().await;
    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            received = events.recv() => match received {
                Ok(event) => {
                    if write_sse_event(&mut stream, &event).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // 事件积压被覆盖时补发一份最新快照，让控制界面重新对齐状态。
                    match handle.snapshot().await {
                        Ok(fresh) => {
                            if write_sse_snapshot(&mut stream, &fresh).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            _ = keepalive.tick() => {
                if stream.write_all(b": keep-alive\n\n").await.is_err() || stream.flush().await.is_err() {
                    break;
                }
            }
        }
    }
}
