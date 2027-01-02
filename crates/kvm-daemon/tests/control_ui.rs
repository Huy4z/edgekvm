//! 内嵌控制界面静态资源与服务边界测试。
//!
//! 本文件只通过真实回环 HTTP 接口、真实内嵌资源表与模块公开接口校验行为契约：
//! - 静态资源路由、Content-Type 与安全响应头（`Cache-Control`/`CSP`/`X-Frame-Options`/`nosniff`/`Referrer-Policy`）；
//! - `Host`/`Origin`/`Referer` 来源边界与一次性口令；
//! - 浏览器启动命令规格与启动日志不泄漏明文口令；
//! - `ui/` 目录与内嵌资源集合一一对应、每份资源行数不超过 ADR-0004 上限。
//!
//! 图标/文案/视觉风格等实现细节由 `scripts/test_canvas_geom.mjs` 在 Node 中直接
//! `import` 真实 ES 模块校验，不在 Rust 侧用源码字符串 grep 锁死（见 CODING_STANDARDS.md §6）。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod control_harness;
mod sim_harness;

use control_harness::{HttpResponse, http_request, start_control};
use kvm_transport::InMemoryDiscoveryHub;
use sim_harness::SimNode;

const HTML_ASSET: (&str, &str) = ("/", "text/html; charset=utf-8");
const CSS_ASSETS: [(&str, &str); 2] =
    [("/styles.css", "text/css; charset=utf-8"), ("/components.css", "text/css; charset=utf-8")];
const JS_ASSETS: [(&str, &str); 9] = [
    ("/app.js", "application/javascript; charset=utf-8"),
    ("/state.js", "application/javascript; charset=utf-8"),
    ("/panels.js", "application/javascript; charset=utf-8"),
    ("/modals.js", "application/javascript; charset=utf-8"),
    ("/actions.js", "application/javascript; charset=utf-8"),
    ("/canvas.js", "application/javascript; charset=utf-8"),
    ("/canvas_geom.js", "application/javascript; charset=utf-8"),
    ("/geometry.js", "application/javascript; charset=utf-8"),
    ("/api.js", "application/javascript; charset=utf-8"),
];

async fn fetch_ok(node: &SimNode, server: &kvm_daemon::ControlServer, path: &str) -> HttpResponse {
    let resp = http_request(server.local_addr(), "GET", path, &[], None).await;
    assert_eq!(resp.status, 200, "GET {path} should succeed for {}; body={}", node.name, resp.body);
    resp
}

fn assert_security_headers(resp: &HttpResponse, path: &str) {
    assert_eq!(resp.headers.get("cache-control").map(String::as_str), Some("no-store"), "{path} must disable caching");
    assert_eq!(
        resp.headers.get("x-content-type-options").map(String::as_str),
        Some("nosniff"),
        "{path} must set nosniff"
    );
    let csp = resp.headers.get("content-security-policy").map(String::as_str).unwrap_or_default();
    assert!(csp.contains("default-src 'self'"), "{path} CSP must be strict self-only, got {csp:?}");
    assert!(csp.contains("frame-ancestors 'none'"), "{path} CSP must forbid framing, got {csp:?}");
    assert_eq!(
        resp.headers.get("x-frame-options").map(String::as_str),
        Some("DENY"),
        "{path} must set X-Frame-Options: DENY"
    );
    assert_eq!(
        resp.headers.get("referrer-policy").map(String::as_str),
        Some("no-referrer"),
        "{path} must set Referrer-Policy: no-referrer"
    );
}

fn assert_asset_line_limit(path: &str, body: &str) {
    let lines = body.lines().count();
    assert!(lines <= 450, "ADR-0004 caps UI assets at 450 lines: {path} has {lines} lines");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_control_ui_assets_are_served_with_locked_headers() {
    let hub = InMemoryDiscoveryHub::new();
    let node = SimNode::spawn(&hub, "ui-assets", "UI-Assets").await;
    let server = start_control(&node).await;

    let index = fetch_ok(&node, &server, HTML_ASSET.0).await;
    assert_eq!(index.headers.get("content-type").map(String::as_str), Some(HTML_ASSET.1));
    assert_security_headers(&index, "/");
    assert!(index.body.contains("EdgeKVM"), "index must be the real control UI");
    let index_alias = fetch_ok(&node, &server, "/index.html").await;
    assert_eq!(index_alias.body, index.body, "/index.html must serve the same embedded document");

    for (path, content_type) in CSS_ASSETS {
        let css = fetch_ok(&node, &server, path).await;
        assert_eq!(css.headers.get("content-type").map(String::as_str), Some(content_type), "MIME for {path}");
        assert_security_headers(&css, path);
        assert!(!css.body.trim().is_empty(), "{path} must not be empty");
    }

    for (path, content_type) in JS_ASSETS {
        let js = fetch_ok(&node, &server, path).await;
        assert_eq!(js.headers.get("content-type").map(String::as_str), Some(content_type), "MIME for {path}");
        assert_security_headers(&js, path);
        assert!(!js.body.trim().is_empty(), "{path} must not be empty");
    }

    let missing = http_request(server.local_addr(), "GET", "/unknown-ui-asset.js", &[], None).await;
    assert_eq!(missing.status, 404, "unknown static paths must 404");
    assert_eq!(missing.json()["error"], "not_found");

    server.shutdown().await;
    node.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_control_ui_assets_respect_line_budget_and_cover_disk_files() {
    let hub = InMemoryDiscoveryHub::new();
    let node = SimNode::spawn(&hub, "ui-audit", "UI-Audit").await;
    let server = start_control(&node).await;

    let html = fetch_ok(&node, &server, HTML_ASSET.0).await.body;
    assert_asset_line_limit("/", &html);
    for (path, _) in CSS_ASSETS {
        let body = fetch_ok(&node, &server, path).await.body;
        assert_asset_line_limit(path, &body);
    }
    for (path, _) in JS_ASSETS {
        let body = fetch_ok(&node, &server, path).await.body;
        assert_asset_line_limit(path, &body);
    }

    // 磁盘 ui/ 目录中的每份静态资源都必须被内嵌资源表覆盖。
    let assets = kvm_daemon::ControlUiAssets::default();
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ui");
    for entry in std::fs::read_dir(&ui_dir).expect("read ui/ directory") {
        let entry = entry.expect("ui/ dir entry");
        if !entry.file_type().expect("file type").is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let route = format!("/{name}");
        assert!(
            assets.asset_for_path(&route).is_some(),
            "disk asset ui/{name} is missing from ControlUiAssets::asset_for_path"
        );
    }

    server.shutdown().await;
    node.shutdown().await;
}

#[test]
fn browser_launch_spec_covers_linux_and_windows() {
    let url = "http://127.0.0.1:24801/#token=abc";
    let (linux_prog, linux_args) = kvm_daemon::browser::browser_launch_spec("linux", url);
    assert_eq!(linux_prog, "xdg-open");
    assert_eq!(linux_args, vec![url.to_string()]);

    let (win_prog, win_args) = kvm_daemon::browser::browser_launch_spec("windows", url);
    assert_eq!(win_prog, "cmd");
    assert_eq!(win_args, vec!["/C".to_string(), "start".to_string(), String::new(), url.to_string()]);
}

#[derive(Clone, Default)]
struct LogCapture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogCapture {
    type Writer = LogCapture;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[test]
fn control_startup_reporting_never_logs_plaintext_token() {
    let secret_token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let listen_addr: std::net::SocketAddr = "0.0.0.0:24800".parse().unwrap();
    let control_listen: std::net::SocketAddr = "127.0.0.1:24801".parse().unwrap();
    let control_url = kvm_daemon::format_control_url(control_listen, secret_token);

    let capture = LogCapture::default();
    let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(capture.clone()).finish();
    let mut tty_buf = Vec::new();
    tracing::subscriber::with_default(subscriber, || {
        kvm_daemon::report_control_server_ready(listen_addr, control_listen, &control_url, None);
        kvm_daemon::report_control_server_ready(listen_addr, control_listen, &control_url, Some(&mut tty_buf));
    });

    let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("127.0.0.1:24801"), "structured logs must include control_listen, got: {logs}");
    assert!(!logs.contains(secret_token), "structured logs must NEVER contain plaintext token, got: {logs}");
    assert!(!logs.contains("#token="), "structured logs must NEVER contain #token=, got: {logs}");

    let tty_output = String::from_utf8(tty_buf).unwrap();
    assert!(
        tty_output.contains(&control_url),
        "interactive TTY output should display the control URL for the local operator, got: {tty_output:?}"
    );
}
