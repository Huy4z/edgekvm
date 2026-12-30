//! 内嵌控制界面静态资源与视觉/文案静态审计测试（经真实回环 HTTP 边界读取）。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod control_harness;
mod sim_harness;

use control_harness::{HttpResponse, http_request, start_control};
use kvm_transport::InMemoryDiscoveryHub;
use sim_harness::SimNode;

const HTML_ASSET: (&str, &str) = ("/", "text/html; charset=utf-8");
const CSS_ASSETS: [(&str, &str); 2] =
    [("/styles.css", "text/css; charset=utf-8"), ("/components.css", "text/css; charset=utf-8")];
const JS_ASSETS: [(&str, &str); 8] = [
    ("/app.js", "application/javascript; charset=utf-8"),
    ("/state.js", "application/javascript; charset=utf-8"),
    ("/panels.js", "application/javascript; charset=utf-8"),
    ("/modals.js", "application/javascript; charset=utf-8"),
    ("/actions.js", "application/javascript; charset=utf-8"),
    ("/canvas.js", "application/javascript; charset=utf-8"),
    ("/canvas_geom.js", "application/javascript; charset=utf-8"),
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
    assert!(lines <= 500, "ADR-0004 caps UI assets at 500 lines: {path} has {lines} lines");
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
    for linked in ["href=\"/styles.css\"", "href=\"/components.css\"", "src=\"/app.js\""] {
        assert!(index.body.contains(linked), "index.html must reference split asset {linked}");
    }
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
async fn embedded_control_ui_obeys_visual_glossary_routes_and_modal_focus_audit() {
    let hub = InMemoryDiscoveryHub::new();
    let node = SimNode::spawn(&hub, "ui-audit", "UI-Audit").await;
    let server = start_control(&node).await;

    let html = fetch_ok(&node, &server, HTML_ASSET.0).await.body;
    assert_asset_line_limit("/", &html);
    let mut css_all = String::new();
    for (path, _) in CSS_ASSETS {
        let body = fetch_ok(&node, &server, path).await.body;
        assert_asset_line_limit(path, &body);
        css_all.push_str(&body);
        css_all.push('\n');
    }
    let mut js_all = String::new();
    for (path, _) in JS_ASSETS {
        let body = fetch_ok(&node, &server, path).await.body;
        assert_asset_line_limit(path, &body);
        js_all.push_str(&body);
        js_all.push('\n');
    }
    let combined = format!("{html}\n{css_all}\n{js_all}");
    let combined_lower = combined.to_ascii_lowercase();

    // 1) 视觉规范：零光晕/发光/模糊/渐变/呼吸动画，圆角仅允许 0–3px。
    let forbidden_effects = [
        "box-shadow",
        "drop-shadow",
        "blur(",
        "radial-gradient",
        "linear-gradient",
        "@keyframes",
        "text-shadow",
        "animation:",
        "filter:",
    ];
    for effect in forbidden_effects {
        assert!(!combined_lower.contains(effect), "locked minimal industrial spec forbids visual effect {effect:?}");
    }
    for bad_inline in ["style=", "<style"] {
        assert!(!html.to_ascii_lowercase().contains(bad_inline), "CSP self-only UI must not use inline {bad_inline:?}");
    }
    assert_no_large_border_radius(&css_all);
    for token in ["#111214", "#181a1d", "#202327", "#2b2f36", "#3a3f48", "#d4d7dc", "#8b919a"] {
        assert!(css_all.contains(token), "palette token {token} must be defined in styles.css");
    }
    assert!(css_all.contains("--line: #2b2f36;"), "--line must keep its subtle gray-black token");
    assert!(css_all.contains("--line-strong: #3a3f48;"), "--line-strong must be distinct from --line");
    assert!(
        js_all.contains("line: '#2b2f36'") && js_all.contains("lineStrong: '#3a3f48'"),
        "canvas.js colors must stay in sync with --line / --line-strong"
    );
    assert!(
        !js_all.contains("device.online ? COLORS.panel : COLORS.panel"),
        "offline devices must not reuse the online panel fill"
    );
    assert!(
        js_all.contains("device.online ? COLORS.panel : COLORS.bg"),
        "offline devices must render with a subtly distinct darker fill"
    );
    for semantic in ["#22c55e", "#3b82f6", "#eab308", "#ef4444"] {
        assert!(css_all.contains(semantic), "semantic status color {semantic} must be defined in styles.css");
    }
    let allowed_colors = [
        "#111214", "#181a1d", "#202327", "#2b2f36", "#3a3f48", "#d4d7dc", "#8b919a", "#22c55e", "#3b82f6", "#eab308",
        "#ef4444",
    ];
    for color in extract_hex_colors(&combined) {
        assert!(allowed_colors.contains(&color.as_str()), "UI must use locked palette color, found {color}");
    }

    // 2) 术语红线：严格对齐 GLOSSARY.md，禁用词不得出现在界面资源中。
    let forbidden_terms = [
        "主机",
        "客户端",
        "服务端",
        "节点",
        "拓扑图",
        "边界门",
        "集群",
        "主从组",
        "显示器",
        "mesh",
        "topology",
        "host",
        "client",
        "barrier",
    ];
    for term in forbidden_terms {
        assert!(!contains_term(&combined_lower, term), "forbidden glossary term {term:?} found in embedded UI");
    }
    let canonical_terms = [
        "设备",
        "信任设备群",
        "配对码",
        "本机屏组",
        "全局排布",
        "共享边",
        "鼠标所在屏",
        "焦点屏幕",
        "焦点锁定",
        "文本剪贴板",
        "后台引擎",
        "控制界面",
    ];
    for term in canonical_terms {
        assert!(combined.contains(term), "canonical glossary term {term:?} must be used in UI copy");
    }

    // 3) 必备控件、行为与接口路由。
    let required_routes = [
        "/api/state",
        "/api/events",
        "/api/discovery/scan",
        "/api/pairing/start",
        "/api/pairing/respond",
        "/api/layout/drag",
        "/api/switches",
        "/api/routing",
        "/api/peers/remove",
        "/api/group/leave",
    ];
    for route in required_routes {
        assert!(js_all.contains(route), "control UI JS must call control API route {route}");
    }
    assert!(
        js_all.contains("capture_capabilities") && js_all.contains("limitation_notice"),
        "control UI must surface capture_capabilities.limitation_notice"
    );
    assert!(
        js_all.contains("ClipboardSkipped") && js_all.contains("ClipboardRejected"),
        "control UI must subscribe to both ClipboardSkipped and ClipboardRejected daemon events"
    );
    assert!(js_all.contains("clipboard_max_bytes"), "control UI must bind clipboard size limit to clipboard_max_bytes");
    assert!(js_all.contains("autoScanDone"), "initial auto-scan must be guarded to run once per connection session");
    let required_copy = [
        "扫描附近设备",
        "添加设备",
        "允许新设备发现与配对",
        "暂停本机共享",
        "允许接收键鼠控制",
        "允许同步文本剪贴板",
        "允许群内其他设备引入新设备",
        "点击切换焦点屏幕",
        "跟随鼠标所在屏",
        "焦点锁定",
        "边缘缓冲",
        "快捷键切焦移动鼠标",
        "拒绝",
        "退出信任设备群",
        "输入捕获限制提示",
        "文本剪贴板上限（MB）",
        "本机防火墙可能阻止发现，请放行专用网络上的 EdgeKVM 端口",
        "edgekvm firewall --print",
    ];
    for copy in required_copy {
        assert!(combined.contains(copy), "required control copy {copy:?} missing from UI");
    }

    // 4) 配对码弹窗安全约束：DOM 中「拒绝」先于确认按钮，默认焦点落在拒绝，回车不得直接确认。
    let reject_pos = html.find("id=\"pairingReject\"").expect("pairingReject button must exist");
    let accept_pos = html.find("id=\"pairingAccept\"").expect("pairingAccept button must exist");
    assert!(reject_pos < accept_pos, "「拒绝」 must be placed before 「确认配对」 in modal DOM order");
    assert!(js_all.contains("pairingReject"), "app.js must target the pairingReject button");
    assert!(js_all.contains(".focus()"), "app.js must move keyboard focus when pairing modal opens");
    assert!(js_all.contains("preventDefault"), "app.js must guard Enter key inside pairing modal");
    assert!(js_all.contains("'Enter'") || js_all.contains("\"Enter\""), "app.js must handle Enter key");
    assert!(js_all.contains("history.replaceState"), "token bootstrap must strip #token= from URL");
    assert!(js_all.contains("sessionStorage"), "token bootstrap must keep token in sessionStorage");
    assert!(js_all.contains("Authorization"), "API client must send Authorization header");
    assert!(js_all.contains("/api/events?token="), "SSE subscription must pass query token");
    assert!(js_all.contains("EventSource"), "control UI must subscribe to SSE events");

    server.shutdown().await;
    node.shutdown().await;
}

fn assert_no_large_border_radius(css: &str) {
    let lower = css.to_ascii_lowercase();
    let mut cursor = 0;
    while let Some(rel) = lower[cursor..].find("border-radius") {
        let start = cursor + rel;
        let rest = &lower[start + "border-radius".len()..];
        let Some(colon) = rest.find(':') else { break };
        let value = &rest[colon + 1..];
        let end = value.find(';').unwrap_or(value.len());
        let declaration = value[..end].trim();
        for token in declaration.split_whitespace() {
            let token = token.trim_end_matches("!important");
            if token == "0" {
                continue;
            }
            if let Some(px) = token.strip_suffix("px") {
                let parsed: f64 = px.parse().unwrap_or_else(|_| panic!("bad border-radius value {token:?}"));
                assert!(parsed <= 3.0, "locked spec allows only 0–3px corners, found {declaration:?}");
            } else if token.chars().any(|c| c.is_ascii_digit()) {
                panic!("border-radius must use px within 0–3px, found {declaration:?}");
            }
        }
        cursor = start + "border-radius".len();
    }
}

fn contains_term(text_lower: &str, term: &str) -> bool {
    if !term.is_ascii() {
        return text_lower.contains(term);
    }
    let needle = term.to_ascii_lowercase();
    let bytes = text_lower.as_bytes();
    let mut from = 0;
    while let Some(rel) = text_lower[from..].find(&needle) {
        let start = from + rel;
        let end = start + needle.len();
        let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
        let after_ok = end == bytes.len() || !is_word_byte(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn extract_hex_colors(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut colors = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'#' && i + 7 <= bytes.len() {
            let chunk = &text[i + 1..i + 7];
            let next_is_hex = i + 7 < bytes.len() && bytes[i + 7].is_ascii_hexdigit();
            if !next_is_hex && chunk.bytes().all(|b| b.is_ascii_hexdigit()) {
                colors.push(format!("#{}", chunk.to_ascii_lowercase()));
                i += 7;
                continue;
            }
        }
        i += 1;
    }
    colors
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

#[test]
fn embedded_control_ui_disk_assets_dom_ids_and_xss_sinks_are_enforced() {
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

    // 校验 ui/state.js 中 DOM_IDS 列出的每个元素 ID 均存在于 ui/index.html。
    let state_js = &assets.state_js;
    let start = state_js.find("const DOM_IDS = [").expect("DOM_IDS array in state.js");
    let rest = &state_js[start..];
    let end = rest.find("];").expect("closing ]; for DOM_IDS");
    let block = &rest[..end];
    let mut count = 0usize;
    let mut cursor = 0usize;
    while let Some(open) = block[cursor..].find('\'') {
        let after = cursor + open + 1;
        let Some(close) = block[after..].find('\'') else { break };
        let id = &block[after..after + close];
        assert!(assets.index_html.contains(&format!("id=\"{id}\"")), "DOM_IDS entry {id:?} missing from ui/index.html");
        count += 1;
        cursor = after + close + 1;
    }
    assert!(count >= 40, "expected to verify DOM_IDS entries, found only {count}");

    // 禁止任何危险 DOM/脚本注入点。
    let banned_sinks = ["innerHTML", "outerHTML", "insertAdjacentHTML", "document.write", "eval(", "new Function"];
    for (route, body) in [
        ("/app.js", &assets.app_js),
        ("/state.js", &assets.state_js),
        ("/panels.js", &assets.panels_js),
        ("/modals.js", &assets.modals_js),
        ("/actions.js", &assets.actions_js),
        ("/canvas.js", &assets.canvas_js),
        ("/canvas_geom.js", &assets.canvas_geom_js),
        ("/api.js", &assets.api_js),
    ] {
        for sink in banned_sinks {
            assert!(!body.contains(sink), "forbidden XSS/script sink {sink:?} found in {route}");
        }
    }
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
fn control_startup_reporting_never_logs_plaintext_token_and_ui_copy_matches() {
    let assets = kvm_daemon::ControlUiAssets::default();
    let (_, html) = assets.asset_for_path("/").expect("index asset");
    let (_, app_js) = assets.asset_for_path("/app.js").expect("app.js asset");
    assert!(
        !html.contains("启动日志"),
        "index.html must not instruct users to read plaintext control tokens from startup logs"
    );
    assert!(
        !app_js.contains("启动日志"),
        "app.js must not instruct users to read plaintext control tokens from startup logs"
    );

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
