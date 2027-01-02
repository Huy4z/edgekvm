//! 本机控制接口的 HTTP/1.1 硬化请求解析与有界超时响应写入。

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::control_api::ErrorBody;
use crate::control_auth::AuthError;
use crate::ui_assets::STATIC_CONTENT_SECURITY_POLICY;

const MAX_HEAD_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;
pub(super) const READ_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const BUSY_WRITE_TIMEOUT: Duration = Duration::from_millis(200);

pub(super) struct HttpRequest {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) query_token: Option<String>,
    pub(super) host: Option<String>,
    pub(super) origin: Option<String>,
    pub(super) referer: Option<String>,
    pub(super) authorization: Option<String>,
    pub(super) x_edgekvm_token: Option<String>,
    pub(super) body: Vec<u8>,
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

pub(super) async fn read_request(stream: &mut TcpStream) -> Result<HttpRequest, String> {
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
    let mut content_length: Option<usize> = None;
    let mut host = None;
    let mut origin = None;
    let mut referer = None;
    let mut authorization = None;
    let mut x_edgekvm_token = None;
    for (name, value) in parsed.headers {
        match name.as_str() {
            "transfer-encoding" => return Err("Transfer-Encoding is not supported".to_string()),
            "content-length" => {
                if content_length.is_some() {
                    return Err("duplicate Content-Length header".to_string());
                }
                content_length = Some(value.parse().map_err(|_| "invalid Content-Length".to_string())?);
            }
            "host" => {
                if host.is_some() {
                    return Err("duplicate Host header".to_string());
                }
                host = Some(value);
            }
            "origin" => {
                if origin.is_some() {
                    return Err("duplicate Origin header".to_string());
                }
                origin = Some(value);
            }
            "referer" => {
                if referer.is_some() {
                    return Err("duplicate Referer header".to_string());
                }
                referer = Some(value);
            }
            "authorization" => {
                if authorization.is_some() {
                    return Err("duplicate Authorization header".to_string());
                }
                authorization = Some(value);
            }
            "x-edgekvm-token" => {
                if x_edgekvm_token.is_some() {
                    return Err("duplicate X-EdgeKVM-Token header".to_string());
                }
                x_edgekvm_token = Some(value);
            }
            _ => {}
        }
    }
    let content_length = content_length.unwrap_or(0);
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
        referer,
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
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Unknown",
    }
}

pub(super) async fn write_all_timed(stream: &mut TcpStream, data: &[u8]) -> std::io::Result<()> {
    tokio::time::timeout(WRITE_TIMEOUT, async {
        stream.write_all(data).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "control response write timed out"))?
}

pub(super) async fn write_json_response(stream: &mut TcpStream, status: u16, body: &str) {
    write_json_response_with_timeout(stream, status, body, WRITE_TIMEOUT).await;
}

async fn write_json_response_with_timeout(stream: &mut TcpStream, status: u16, body: &str, timeout: Duration) {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        reason_phrase(status),
        body.len()
    );
    let _ = tokio::time::timeout(timeout, async {
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body.as_bytes()).await?;
        stream.flush().await
    })
    .await;
}

pub(super) async fn write_static_asset(stream: &mut TcpStream, content_type: &str, content: &str) {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\
         Content-Security-Policy: {STATIC_CONTENT_SECURITY_POLICY}\r\nConnection: close\r\n\r\n",
        content.len()
    );
    let _ = tokio::time::timeout(WRITE_TIMEOUT, async {
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(content.as_bytes()).await?;
        stream.flush().await
    })
    .await;
}

pub(super) async fn write_json_error(stream: &mut TcpStream, status: u16, code: &str, message: &str) {
    write_json_error_with_timeout(stream, status, code, message, WRITE_TIMEOUT).await;
}

pub(super) async fn write_json_error_with_timeout(
    stream: &mut TcpStream,
    status: u16,
    code: &str,
    message: &str,
    timeout: Duration,
) {
    let body = ErrorBody::new(code, message);
    write_json_response_with_timeout(stream, status, &serde_json::to_string(&body).unwrap_or_default(), timeout).await;
}

pub(super) fn auth_error_json(err: AuthError) -> String {
    let body = ErrorBody::new(err.error_code(), err.message());
    serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string())
}
