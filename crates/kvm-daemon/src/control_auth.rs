//! 本机控制接口的安全边界：回环绑定校验、每启动一次性随机口令与常量时间比对。
//!
//! 控制接口只允许绑定 `127.0.0.1:<port>` 或 `[::1]:<port>`；任何非回环地址在启动时直接拒绝。

use std::net::{SocketAddr, ToSocketAddrs};

use ring::rand::{SecureRandom, SystemRandom};

/// 本机控制接口启动阶段的错误。
#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    /// 试图把控制接口绑定到非回环地址（例如 `0.0.0.0` 或局域网网卡地址）。
    #[error("control API must bind to a loopback address, got {0}")]
    NonLoopbackBind(SocketAddr),
    /// 绑定地址字符串无法解析。
    #[error("invalid control bind address {0:?}: {1}")]
    InvalidBind(String, String),
    /// 监听或 I/O 失败。
    #[error("control server I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// 系统密码学随机数源不可用。
    #[error("system CSPRNG unavailable")]
    RngUnavailable,
}

/// 口令校验失败的具体原因（映射为 401 JSON 错误码）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    ForbiddenHost,
    ForbiddenOrigin,
    MissingToken,
    InvalidToken,
}

impl AuthError {
    pub const fn status_code(self) -> u16 {
        match self {
            Self::ForbiddenHost | Self::ForbiddenOrigin => 403,
            Self::MissingToken | Self::InvalidToken => 401,
        }
    }

    pub const fn error_code(self) -> &'static str {
        match self {
            Self::ForbiddenHost => "forbidden_host",
            Self::ForbiddenOrigin => "forbidden_origin",
            Self::MissingToken => "missing_token",
            Self::InvalidToken => "invalid_token",
        }
    }

    pub const fn message(self) -> &'static str {
        match self {
            Self::ForbiddenHost => "Host header must be 127.0.0.1:<port>, localhost:<port>, or [::1]:<port>",
            Self::ForbiddenOrigin => {
                "Origin header must exactly match http://127.0.0.1:<port>, http://localhost:<port>, or http://[::1]:<port>"
            }
            Self::MissingToken => "missing control API token; pass Authorization: Bearer <token> or X-EdgeKVM-Token",
            Self::InvalidToken => "invalid control API token",
        }
    }
}

/// 授权校验所需的请求要素。
pub struct AuthRequest<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub authorization: Option<&'a str>,
    pub x_edgekvm_token: Option<&'a str>,
    pub query_token: Option<&'a str>,
}

/// 本机控制接口口令校验器。
#[derive(Clone)]
pub struct ControlAuth {
    token: String,
    port: u16,
}

impl std::fmt::Debug for ControlAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlAuth").field("port", &self.port).field("token", &"<redacted>").finish()
    }
}

impl ControlAuth {
    pub fn new(token: String, port: u16) -> Self {
        Self { token, port }
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// 仅校验 `Host`/`Origin`/`Referer` 回环来源边界（静态资源同样适用）。
    pub fn validate_host_origin(
        &self,
        host: Option<&str>,
        origin: Option<&str>,
        referer: Option<&str>,
    ) -> Result<(), AuthError> {
        if !is_valid_host(host, self.port) {
            return Err(AuthError::ForbiddenHost);
        }
        if let Some(origin) = origin
            && !is_valid_origin(origin, self.port)
        {
            return Err(AuthError::ForbiddenOrigin);
        }
        if let Some(referer) = referer
            && !is_valid_referer(referer, self.port)
        {
            return Err(AuthError::ForbiddenOrigin);
        }
        Ok(())
    }

    /// 仅校验一次性口令（`Host`/`Origin` 已由调用方校验）。
    pub fn authorize_token(&self, req: &AuthRequest<'_>) -> Result<(), AuthError> {
        let candidate = extract_candidate(req);
        let Some(candidate) = candidate else {
            return Err(AuthError::MissingToken);
        };
        if constant_time_eq(candidate.as_bytes(), self.token.as_bytes()) {
            Ok(())
        } else {
            Err(AuthError::InvalidToken)
        }
    }
}

fn valid_loopback_port_suffix(host_port: &str, port: u16) -> bool {
    let suffix = format!(":{port}");
    let Some(prefix) = host_port.strip_suffix(&suffix) else {
        return false;
    };
    matches!(prefix, "127.0.0.1" | "localhost" | "[::1]")
}

/// 校验 `Host` 请求头只能是带当前端口的三个回环主机名之一（阻止 DNS 重绑定）。
pub fn is_valid_host(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host else {
        return false;
    };
    valid_loopback_port_suffix(host.trim().to_ascii_lowercase().as_str(), port)
}

/// 校验 `Origin` 请求头必须精确匹配当前端口的回环来源（阻止本机恶意网页跨域调用）。
pub fn is_valid_origin(origin: &str, port: u16) -> bool {
    let lower = origin.trim().to_ascii_lowercase();
    let Some(authority) = lower.strip_prefix("http://") else {
        return false;
    };
    valid_loopback_port_suffix(authority, port)
}

/// 校验 `Referer` 请求头的来源部分必须匹配当前端口的回环地址。
pub fn is_valid_referer(referer: &str, port: u16) -> bool {
    let lower = referer.trim().to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    valid_loopback_port_suffix(authority, port)
}

fn extract_candidate<'a>(req: &'a AuthRequest<'a>) -> Option<&'a str> {
    if let Some(auth) = req.authorization {
        if let Some((scheme, rest)) = auth.split_once(' ')
            && scheme.eq_ignore_ascii_case("bearer")
        {
            return Some(rest.trim());
        }
        // 提供了 Authorization 但不是合法 Bearer 形式 -> 视为错误口令而非缺失口令。
        return Some("");
    }
    if let Some(token) = req.x_edgekvm_token {
        return Some(token.trim());
    }
    if req.method == "GET" && req.path == "/api/events" {
        return req.query_token;
    }
    None
}

/// 常量时间比较两个字节串，避免通过响应时延逐字节猜测口令。
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let len = a.len().max(b.len());
    for i in 0..len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= (x ^ y) as usize;
    }
    diff == 0
}

/// 生成 256 位密码学安全的一次性随机口令（64 位小写十六进制）。
pub fn generate_token() -> Result<String, ControlError> {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 32];
    rng.fill(&mut bytes).map_err(|_| ControlError::RngUnavailable)?;
    let mut out = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

/// 解析并校验控制接口绑定地址：只允许回环地址。
pub fn resolve_loopback_bind(bind: &str) -> Result<SocketAddr, ControlError> {
    if let Ok(addr) = bind.parse::<SocketAddr>() {
        validate_loopback_bind(addr)?;
        return Ok(addr);
    }
    let mut addrs =
        bind.to_socket_addrs().map_err(|err| ControlError::InvalidBind(bind.to_string(), err.to_string()))?;
    let Some(addr) = addrs.next() else {
        return Err(ControlError::InvalidBind(bind.to_string(), "hostname resolved to no addresses".to_string()));
    };
    validate_loopback_bind(addr)?;
    Ok(addr)
}

/// 拒绝任何非回环绑定地址（包括 `0.0.0.0`、`::` 与局域网 IP）。
pub fn validate_loopback_bind(addr: SocketAddr) -> Result<(), ControlError> {
    if addr.ip().is_loopback() { Ok(()) } else { Err(ControlError::NonLoopbackBind(addr)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_tokens_are_64_hex_chars_and_unique() {
        let first = generate_token().unwrap();
        let second = generate_token().unwrap();
        assert_eq!(first.len(), 64);
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(first, second);
        let auth = ControlAuth::new(first.clone(), 24801);
        let debug = format!("{auth:?}");
        assert!(!debug.contains(&first), "ControlAuth Debug must redact token");
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn constant_time_eq_compares_full_bytes_and_lengths() {
        assert!(constant_time_eq(b"secret-token", b"secret-token"));
        assert!(!constant_time_eq(b"secret-token", b"secret-tokeN"));
        assert!(!constant_time_eq(b"secret", b"secret-token"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn only_loopback_bind_addresses_are_accepted() {
        assert_eq!(resolve_loopback_bind("127.0.0.1:24801").unwrap(), "127.0.0.1:24801".parse().unwrap());
        assert_eq!(resolve_loopback_bind("[::1]:0").unwrap().port(), 0);
        assert!(matches!(resolve_loopback_bind("0.0.0.0:24801"), Err(ControlError::NonLoopbackBind(_))));
        assert!(matches!(resolve_loopback_bind("192.168.1.20:24801"), Err(ControlError::NonLoopbackBind(_))));
        assert!(matches!(resolve_loopback_bind("not a bind address"), Err(ControlError::InvalidBind(_, _))));
    }

    #[test]
    fn host_and_origin_must_match_loopback_with_exact_port() {
        assert!(is_valid_host(Some("127.0.0.1:24801"), 24801));
        assert!(is_valid_host(Some("LOCALHOST:24801"), 24801));
        assert!(is_valid_host(Some("[::1]:24801"), 24801));
        assert!(!is_valid_host(Some("localhost"), 24801));
        assert!(!is_valid_host(Some("evil.example:24801"), 24801));
        assert!(!is_valid_host(Some("127.0.0.1:9999"), 24801));
        assert!(!is_valid_host(None, 24801));

        assert!(is_valid_origin("http://127.0.0.1:24801", 24801));
        assert!(is_valid_origin("http://localhost:24801", 24801));
        assert!(is_valid_origin("http://[::1]:24801", 24801));
        assert!(!is_valid_origin("https://127.0.0.1:24801", 24801));
        assert!(!is_valid_origin("http://192.168.1.50:24801", 24801));
        assert!(!is_valid_origin("null", 24801));
    }
}
