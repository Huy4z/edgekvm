//! 本机回环 HTTP/1.1 + SSE 控制接口服务器（基于 `tokio::net::TcpListener`，零额外重依赖）。
//!
//! 子模块职责划分：
//! - `http`: 硬化后的 HTTP/1.1 请求解析与有界超时 JSON / 静态资源响应；
//! - `sse`: `/api/events` 实时状态推送流与 Lagged 快照恢复；
//! - 本模块：回环绑定生命周期、并发与 503 限流、来源与口令边界校验及路由分发。

mod http;
mod sse;

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinHandle;

use crate::control_api::ErrorBody;
use crate::control_auth::{AuthRequest, ControlAuth, ControlError, generate_token, resolve_loopback_bind};
use crate::control_routes::{ControlRouter, DispatchResult};
use crate::daemon_handle::DaemonHandle;
use crate::ui_assets::ControlUiAssets;

use self::http::{
    BUSY_WRITE_TIMEOUT, READ_TIMEOUT, auth_error_json, read_request, write_json_error, write_json_error_with_timeout,
    write_json_response, write_static_asset,
};
use self::sse::handle_sse;

const MAX_CONCURRENT_CONNECTIONS: usize = 64;
const MAX_CONCURRENT_BUSY_RESPONSES: usize = 16;
const MAX_SSE_SUBSCRIBERS: usize = 16;

/// 格式化带一次性口令的本机回环控制页面地址（兼容 IPv4 与 IPv6 `[::1]`）。
pub fn format_control_url(addr: SocketAddr, token: &str) -> String {
    match addr.ip() {
        std::net::IpAddr::V6(v6) => format!("http://[{v6}]:{}/#token={token}", addr.port()),
        std::net::IpAddr::V4(v4) => format!("http://{v4}:{}/#token={token}", addr.port()),
    }
}

/// 记录后台引擎与本机控制接口就绪信息：结构化日志绝不输出明文口令，
/// 仅在交互式终端输出句柄可用时向本机操作者直接展示含 `#token=` 的地址。
pub fn report_control_server_ready(
    listen_addr: SocketAddr,
    control_listen: SocketAddr,
    control_url: &str,
    tty_out: Option<&mut dyn std::io::Write>,
) {
    tracing::info!(
        listen_addr = %listen_addr,
        control_listen = %control_listen,
        "EdgeKVM daemon running; local control UI ready; press Ctrl+C to stop"
    );
    if let Some(writer) = tty_out {
        let _ = writeln!(writer, "EdgeKVM 控制界面（仅本机回环）：{control_url}");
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
        let auth = ControlAuth::new(generate_token()?, local_addr.port());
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
        format_control_url(self.local_addr, self.token())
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
    let conn_limit = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let busy_limit = Arc::new(Semaphore::new(MAX_CONCURRENT_BUSY_RESPONSES));
    let sse_limit = Arc::new(Semaphore::new(MAX_SSE_SUBSCRIBERS));
    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let Ok((mut stream, _peer)) = accepted else { continue; };
                let Ok(conn_permit) = conn_limit.clone().try_acquire_owned() else {
                    if let Ok(busy_permit) = busy_limit.clone().try_acquire_owned() {
                        tokio::spawn(async move {
                            let _busy_permit = busy_permit;
                            write_json_error_with_timeout(
                                &mut stream,
                                503,
                                "server_busy",
                                "too many concurrent control connections",
                                BUSY_WRITE_TIMEOUT,
                            )
                            .await;
                        });
                    }
                    continue;
                };
                let auth = auth.clone();
                let router = router.clone();
                let assets = assets.clone();
                let sse_limit = sse_limit.clone();
                let conn_shutdown = shutdown_rx.clone();
                tokio::spawn(async move {
                    let _permit = conn_permit;
                    handle_connection(stream, auth, router, assets, sse_limit, conn_shutdown).await;
                });
            }
        }
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    auth: ControlAuth,
    router: Arc<ControlRouter>,
    assets: Arc<ControlUiAssets>,
    sse_limit: Arc<Semaphore>,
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

    // 所有请求（含静态资源）都必须来自合法回环 Host/Origin/Referer，防止 DNS 重绑定与跨域调用。
    if let Err(err) =
        auth.validate_host_origin(request.host.as_deref(), request.origin.as_deref(), request.referer.as_deref())
    {
        write_json_response(&mut stream, err.status_code(), &auth_error_json(err)).await;
        return;
    }

    if request.method == "GET"
        && let Some((content_type, content)) = assets.asset_for_path(&request.path)
    {
        write_static_asset(&mut stream, content_type, content).await;
        return;
    }

    if request.path.starts_with("/api/") {
        let auth_req = AuthRequest {
            method: &request.method,
            path: &request.path,
            authorization: request.authorization.as_deref(),
            x_edgekvm_token: request.x_edgekvm_token.as_deref(),
            query_token: request.query_token.as_deref(),
        };
        if let Err(err) = auth.authorize_token(&auth_req) {
            write_json_response(&mut stream, err.status_code(), &auth_error_json(err)).await;
            return;
        }
    } else {
        let message = format!("no control route for {} {}", request.method, request.path);
        write_json_error(&mut stream, 404, "not_found", &message).await;
        return;
    }

    let result = router.dispatch(&request.method, &request.path, &request.body).await;
    match result {
        DispatchResult::Json { status, body } => write_json_response(&mut stream, status, &body).await,
        DispatchResult::Sse => {
            let Ok(sse_permit) = sse_limit.try_acquire_owned() else {
                write_json_error(&mut stream, 503, "too_many_sse_clients", "SSE subscriber limit reached").await;
                return;
            };
            let _sse_permit = sse_permit;
            handle_sse(stream, router.handle().clone(), shutdown_rx).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_control_url_handles_ipv4_and_ipv6_loopback() {
        let v4: SocketAddr = "127.0.0.1:24801".parse().unwrap();
        assert_eq!(format_control_url(v4, "tok123"), "http://127.0.0.1:24801/#token=tok123");

        let v6: SocketAddr = "[::1]:24801".parse().unwrap();
        assert_eq!(format_control_url(v6, "tok123"), "http://[::1]:24801/#token=tok123");
    }
}
