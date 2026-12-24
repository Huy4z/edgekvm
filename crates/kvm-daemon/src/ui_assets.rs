//! 内嵌控制界面静态资源：`ui/` 目录经 `include_str!` 直接打入后台引擎单二进制，
//! 零外部 CDN、零前端构建链，仅由同源回环 HTTP 服务提供。

/// 静态资源统一使用的严格同源 CSP。
pub const STATIC_CONTENT_SECURITY_POLICY: &str = "default-src 'self'";
/// 静态 HTML 响应类型。
pub const HTML_CONTENT_TYPE: &str = "text/html; charset=utf-8";
/// 静态 CSS 响应类型。
pub const CSS_CONTENT_TYPE: &str = "text/css; charset=utf-8";
/// 静态 ES 模块脚本响应类型。
pub const JS_CONTENT_TYPE: &str = "application/javascript; charset=utf-8";

/// 编译期嵌入 `ui/` 静态资源集合的锚点类型。
#[derive(Debug, Clone, Copy)]
pub struct EmbeddedControlUi;

impl EmbeddedControlUi {
    pub const INDEX_HTML: &'static str = include_str!("../../../ui/index.html");
    pub const STYLES_CSS: &'static str = include_str!("../../../ui/styles.css");
    pub const APP_JS: &'static str = include_str!("../../../ui/app.js");
    pub const CANVAS_JS: &'static str = include_str!("../../../ui/canvas.js");
    pub const API_JS: &'static str = include_str!("../../../ui/api.js");

    /// 构造一份完整的嵌入式控制界面资源。
    pub fn assets() -> ControlUiAssets {
        ControlUiAssets {
            index_html: Self::INDEX_HTML.to_string(),
            styles_css: Self::STYLES_CSS.to_string(),
            app_js: Self::APP_JS.to_string(),
            canvas_js: Self::CANVAS_JS.to_string(),
            api_js: Self::API_JS.to_string(),
        }
    }
}

/// 控制界面静态资源集合；默认即内嵌的 `ui/` 真页面。
#[derive(Debug, Clone)]
pub struct ControlUiAssets {
    pub index_html: String,
    pub styles_css: String,
    pub app_js: String,
    pub canvas_js: String,
    pub api_js: String,
}

impl Default for ControlUiAssets {
    fn default() -> Self {
        EmbeddedControlUi::assets()
    }
}

impl ControlUiAssets {
    /// 按请求路径返回 `(Content-Type, 资源正文)`；未知路径返回 `None`。
    pub fn asset_for_path(&self, path: &str) -> Option<(&'static str, &str)> {
        match path {
            "/" | "/index.html" => Some((HTML_CONTENT_TYPE, &self.index_html)),
            "/styles.css" => Some((CSS_CONTENT_TYPE, &self.styles_css)),
            "/app.js" => Some((JS_CONTENT_TYPE, &self.app_js)),
            "/canvas.js" => Some((JS_CONTENT_TYPE, &self.canvas_js)),
            "/api.js" => Some((JS_CONTENT_TYPE, &self.api_js)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_assets_cover_all_control_ui_routes_with_exact_mime_types() {
        let assets = EmbeddedControlUi::assets();
        assert_eq!(assets.asset_for_path("/").map(|(mime, _)| mime), Some(HTML_CONTENT_TYPE));
        assert_eq!(assets.asset_for_path("/index.html").map(|(mime, _)| mime), Some(HTML_CONTENT_TYPE));
        assert_eq!(assets.asset_for_path("/styles.css").map(|(mime, _)| mime), Some(CSS_CONTENT_TYPE));
        for path in ["/app.js", "/canvas.js", "/api.js"] {
            assert_eq!(assets.asset_for_path(path).map(|(mime, _)| mime), Some(JS_CONTENT_TYPE), "{path}");
        }
        assert!(assets.asset_for_path("/missing.js").is_none());
        assert!(
            ControlUiAssets::default().index_html.contains("<!doctype html>")
                || ControlUiAssets::default().index_html.contains("<!DOCTYPE html>")
        );
    }
}
