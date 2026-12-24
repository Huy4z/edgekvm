//! 内嵌控制界面静态资源与视觉/文案静态审计测试（经真实回环 HTTP 边界读取）。

mod control_harness;
mod sim_harness;

use control_harness::{HttpResponse, http_request, start_control};
use kvm_transport::InMemoryDiscoveryHub;
use sim_harness::SimNode;

const HTML_ASSET: (&str, &str) = ("/", "text/html; charset=utf-8");
const CSS_ASSET: (&str, &str) = ("/styles.css", "text/css; charset=utf-8");
const JS_ASSETS: [(&str, &str); 3] = [
    ("/app.js", "application/javascript; charset=utf-8"),
    ("/canvas.js", "application/javascript; charset=utf-8"),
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

    let css = fetch_ok(&node, &server, CSS_ASSET.0).await;
    assert_eq!(css.headers.get("content-type").map(String::as_str), Some(CSS_ASSET.1));
    assert_security_headers(&css, CSS_ASSET.0);
    assert!(!css.body.trim().is_empty());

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

    let html = fetch_ok(&node, &server, "/").await.body;
    let css = fetch_ok(&node, &server, "/styles.css").await.body;
    let mut js_all = String::new();
    for (path, _) in JS_ASSETS {
        js_all.push_str(&fetch_ok(&node, &server, path).await.body);
        js_all.push('\n');
    }
    let combined = format!("{html}\n{css}\n{js_all}");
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
    assert_no_large_border_radius(&css);
    for token in ["#111214", "#181a1d", "#202327", "#2b2f36", "#d4d7dc", "#8b919a"] {
        assert!(css.contains(token), "palette token {token} must be defined in styles.css");
    }
    for semantic in ["#22c55e", "#3b82f6", "#eab308", "#ef4444"] {
        assert!(css.contains(semantic), "semantic status color {semantic} must be defined in styles.css");
    }
    let allowed_colors =
        ["#111214", "#181a1d", "#202327", "#2b2f36", "#d4d7dc", "#8b919a", "#22c55e", "#3b82f6", "#eab308", "#ef4444"];
    for color in extract_hex_colors(&combined) {
        assert!(allowed_colors.contains(&color.as_str()), "UI must use locked palette color, found {color}");
    }

    // 2) 术语红线：严格对齐 GLOSSARY.md，禁用词不得出现在界面资源中。
    let forbidden_terms = ["主机", "客户端", "服务端", "节点", "拓扑图", "边界门", "集群", "主从组", "mesh"];
    for term in forbidden_terms {
        assert!(!combined_lower.contains(term), "forbidden glossary term {term:?} found in embedded UI");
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

    // 3) 必备控件与接口路由。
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
fn browser_launch_spec_covers_linux_windows_and_macos() {
    let url = "http://127.0.0.1:24801/#token=abc";
    let (linux_prog, linux_args) = kvm_daemon::browser::browser_launch_spec("linux", url);
    assert_eq!(linux_prog, "xdg-open");
    assert_eq!(linux_args, vec![url.to_string()]);

    let (win_prog, win_args) = kvm_daemon::browser::browser_launch_spec("windows", url);
    assert_eq!(win_prog, "cmd");
    assert_eq!(win_args, vec!["/C".to_string(), "start".to_string(), String::new(), url.to_string()]);

    let (mac_prog, mac_args) = kvm_daemon::browser::browser_launch_spec("macos", url);
    assert_eq!(mac_prog, "open");
    assert_eq!(mac_args, vec![url.to_string()]);
}
