//! xdg-desktop-portal D-Bus 原始客户端辅助（请求句柄、信号订阅、`a{sv}` 编解码）。

use std::collections::HashMap;
use std::os::fd::OwnedFd as StdOwnedFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use serde::Serialize;
use zbus::{
    Connection, DynamicType, MatchRule, Message, MessageStream, OwnedFd, OwnedObjectPath, OwnedVariant, Variant,
};

use crate::PlatformError;

pub const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
pub const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
pub const IFACE_REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
pub const IFACE_INPUT_CAPTURE: &str = "org.freedesktop.portal.InputCapture";
pub const IFACE_CLIPBOARD: &str = "org.freedesktop.portal.Clipboard";
pub const IFACE_SESSION: &str = "org.freedesktop.portal.Session";
pub const IFACE_REQUEST: &str = "org.freedesktop.portal.Request";

pub const METHOD_TIMEOUT: Duration = Duration::from_secs(15);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 门户 D-Bus 连接与通用调用封装。
#[derive(Clone)]
pub struct PortalClient {
    conn: Connection,
}

impl PortalClient {
    pub async fn connect() -> Result<Self, PlatformError> {
        let conn = Connection::session()
            .await
            .map_err(|err| PlatformError::Unavailable(format!("session D-Bus unavailable: {err}")))?;
        Ok(Self { conn })
    }

    pub fn from_connection(conn: Connection) -> Self {
        Self { conn }
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// 生成合法对象路径片段 token（同一进程内单调唯一）。
    pub fn new_token(&self, prefix: &str) -> String {
        let n = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("edgekvm_{prefix}_{}_{}", std::process::id(), n)
    }

    pub fn request_handle_path(&self, token: &str) -> String {
        let sender = self.conn.unique_name().map(|n| n.to_string()).unwrap_or_default();
        portal_object_path("request", &sender, token)
    }

    pub fn session_handle_path(&self, token: &str) -> String {
        let sender = self.conn.unique_name().map(|n| n.to_string()).unwrap_or_default();
        portal_object_path("session", &sender, token)
    }

    /// 调用门户对象 `/org/freedesktop/portal/desktop` 上的方法。
    pub async fn call_method<B>(&self, interface: &str, method: &str, body: &B) -> Result<Message, PlatformError>
    where
        B: Serialize + DynamicType,
    {
        self.call_on(PORTAL_PATH, interface, method, body).await
    }

    /// 调用任意对象路径上的方法（用于 Session.Close 等）。
    pub async fn call_on<B>(
        &self,
        path: &str,
        interface: &str,
        method: &str,
        body: &B,
    ) -> Result<Message, PlatformError>
    where
        B: Serialize + DynamicType,
    {
        let call = self.conn.call_method(Some(PORTAL_DEST), path, Some(interface), method, body);
        match tokio::time::timeout(METHOD_TIMEOUT, call).await {
            Ok(Ok(msg)) => Ok(msg),
            Ok(Err(err)) => Err(map_zbus(err)),
            Err(_) => Err(PlatformError::Timeout("portal method call")),
        }
    }

    pub async fn call_no_reply<B>(&self, interface: &str, method: &str, body: &B) -> Result<(), PlatformError>
    where
        B: Serialize + DynamicType,
    {
        self.call_method(interface, method, body).await.map(|_| ())
    }

    /// 调用返回 Unix FD 的门户方法。
    pub async fn call_fd<B>(&self, interface: &str, method: &str, body: &B) -> Result<StdOwnedFd, PlatformError>
    where
        B: Serialize + DynamicType,
    {
        let msg = self.call_method(interface, method, body).await?;
        let fd: OwnedFd = msg.body().deserialize().map_err(map_zbus)?;
        Ok(fd.into())
    }

    /// 调用返回 Request 对象路径的异步方法，并等待其 `Response` 信号。
    pub async fn call_request<B>(
        &self,
        interface: &str,
        method: &str,
        handle_token: &str,
        body: &B,
    ) -> Result<HashMap<String, OwnedVariant>, PlatformError>
    where
        B: Serialize + DynamicType,
    {
        let handle_path = self.request_handle_path(handle_token);
        let mut signals = self.subscribe_signals(PORTAL_DEST, &handle_path, IFACE_REQUEST, Some("Response")).await?;
        let reply = self.call_method(interface, method, body).await?;
        if let Ok(returned) = reply.body().deserialize::<OwnedObjectPath>() {
            let returned = returned.as_str().to_owned();
            debug_assert_eq!(returned, handle_path, "portal request handle path must follow spec");
        }
        let next = tokio::time::timeout(REQUEST_TIMEOUT, signals.next())
            .await
            .map_err(|_| PlatformError::Timeout("portal request response"))?;
        let msg = match next {
            Some(Ok(msg)) => msg,
            Some(Err(err)) => return Err(map_zbus(err)),
            None => return Err(PlatformError::Closed),
        };
        let (code, results): (u32, HashMap<String, OwnedVariant>) = msg.body().deserialize().map_err(map_zbus)?;
        match code {
            0 => Ok(results),
            1 => Err(PlatformError::Unavailable("portal request cancelled by user".into())),
            other => Err(PlatformError::Unavailable(format!("portal request failed (code {other})"))),
        }
    }

    /// 订阅指定对象上的信号流（统一用 `MessageStream` 避免 proxy 生命周期束缚）。
    pub async fn subscribe_signals(
        &self,
        sender: &str,
        path: &str,
        interface: &str,
        member: Option<&str>,
    ) -> Result<MessageStream, PlatformError> {
        let mut builder =
            MatchRule::builder().msg_type(zbus::message::Type::Signal).sender(sender).path(path).interface(interface);
        if let Some(member) = member {
            builder = builder.member(member);
        }
        let rule = builder.build().map_err(map_zbus)?;
        MessageStream::for_match_rule(rule, &self.conn, None).await.map_err(map_zbus)
    }
}

/// 按 xdg-desktop-portal 规范生成请求/会话对象路径。
pub fn portal_object_path(kind: &str, sender_unique: &str, token: &str) -> String {
    let sender = sender_unique.trim_start_matches(':').replace('.', "_");
    format!("/org/freedesktop/portal/desktop/{kind}/{sender}/{token}")
}

pub fn map_zbus(err: zbus::Error) -> PlatformError {
    match err {
        zbus::Error::MethodError(name, detail, _) => {
            let detail = detail.unwrap_or_default();
            PlatformError::Unavailable(format!("{name}: {detail}"))
        }
        other => PlatformError::Unavailable(format!("D-Bus error: {other}")),
    }
}

pub fn options(items: impl IntoIterator<Item = (&'static str, OwnedVariant)>) -> HashMap<&'static str, OwnedVariant> {
    items.into_iter().collect()
}

pub fn empty_options() -> HashMap<&'static str, OwnedVariant> {
    HashMap::new()
}

#[expect(clippy::expect_used, reason = "in-memory non-FD zvariant values convert to OwnedVariant infallibly")]
fn to_owned_variant(value: Variant<'static>) -> OwnedVariant {
    OwnedVariant::try_from(value).expect("in-memory non-FD variant is infallible")
}

pub fn ov_str(value: &str) -> OwnedVariant {
    to_owned_variant(Variant::from(value.to_owned()))
}

pub fn ov_bool(value: bool) -> OwnedVariant {
    OwnedVariant::from(value)
}

pub fn ov_u32(value: u32) -> OwnedVariant {
    OwnedVariant::from(value)
}

pub fn ov_u32_list(values: &[u32]) -> OwnedVariant {
    to_owned_variant(Variant::from(values.to_vec()))
}

pub fn ov_str_list(values: &[&str]) -> OwnedVariant {
    let owned: Vec<String> = values.iter().map(|v| (*v).to_owned()).collect();
    to_owned_variant(Variant::from(owned))
}

pub fn ov_position(x1: i32, y1: i32, x2: i32, y2: i32) -> OwnedVariant {
    to_owned_variant(Variant::from((x1, y1, x2, y2)))
}

pub fn ov_cursor_position(x: f64, y: f64) -> OwnedVariant {
    to_owned_variant(Variant::from((x, y)))
}

pub fn get_str(map: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    map.get(key).and_then(|value| <&str>::try_from(value).ok().map(str::to_owned))
}

pub fn get_object_or_string(map: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    let value = map.get(key)?;
    if let Ok(path) = <&zbus::ObjectPath<'_>>::try_from(value) {
        return Some(path.as_str().to_owned());
    }
    get_str(map, key)
}

pub fn get_bool(map: &HashMap<String, OwnedVariant>, key: &str) -> Option<bool> {
    map.get(key).and_then(|value| <bool>::try_from(value).ok())
}

pub fn get_u32(map: &HashMap<String, OwnedVariant>, key: &str) -> Option<u32> {
    map.get(key).and_then(|value| <u32>::try_from(value).ok())
}

pub fn get_f64(map: &HashMap<String, OwnedVariant>, key: &str) -> Option<f64> {
    map.get(key).and_then(|value| <f64>::try_from(value).ok())
}

pub fn get_str_list(map: &HashMap<String, OwnedVariant>, key: &str) -> Option<Vec<String>> {
    let value = map.get(key)?;
    let array = zbus::Array::try_from(value.clone()).ok()?;
    let mut out = Vec::with_capacity(array.len());
    for item in array.iter() {
        out.push(<&str>::try_from(item).ok()?.to_owned());
    }
    Some(out)
}

pub fn get_position(map: &HashMap<String, OwnedVariant>, key: &str) -> Option<(f64, f64)> {
    let value = map.get(key)?;
    <(f64, f64)>::try_from(value.clone()).ok()
}

pub fn get_u32_list(map: &HashMap<String, OwnedVariant>, key: &str) -> Option<Vec<u32>> {
    let value = map.get(key)?;
    let array = zbus::Array::try_from(value.clone()).ok()?;
    let mut out = Vec::with_capacity(array.len());
    for item in array.iter() {
        out.push(<u32>::try_from(item).ok()?);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_request_and_session_paths_follow_sender_escaping() {
        assert_eq!(
            portal_object_path("request", ":1.42", "tok_1"),
            "/org/freedesktop/portal/desktop/request/1_42/tok_1"
        );
        assert_eq!(portal_object_path("session", ":1.7", "sess"), "/org/freedesktop/portal/desktop/session/1_7/sess");
    }

    #[test]
    fn variant_helpers_roundtrip_through_dict() {
        let mut dict: HashMap<String, OwnedVariant> = HashMap::new();
        dict.insert("s".into(), ov_str("hello"));
        dict.insert("b".into(), ov_bool(true));
        dict.insert("u".into(), ov_u32(7));
        dict.insert("list".into(), ov_str_list(&["text/plain;charset=utf-8", "text/plain"]));
        assert_eq!(get_str(&dict, "s").as_deref(), Some("hello"));
        assert_eq!(get_bool(&dict, "b"), Some(true));
        assert_eq!(get_u32(&dict, "u"), Some(7));
        assert_eq!(get_str_list(&dict, "list"), Some(vec!["text/plain;charset=utf-8".into(), "text/plain".into()]));
        dict.insert("cursor_position".into(), ov_cursor_position(12.5, -3.25));
        assert_eq!(get_position(&dict, "cursor_position"), Some((12.5, -3.25)));
        dict.insert("barrier_position".into(), ov_position(10, 20, 30, 40));
        assert!(dict.contains_key("barrier_position"));
    }
}
