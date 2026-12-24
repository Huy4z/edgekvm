//! `org.freedesktop.portal.InputCapture` 会话封装：恢复令牌、zones、屏障、启用与释放。

use std::collections::HashMap;
use std::os::unix::net::UnixStream;

use tracing::warn;
use zbus::OwnedVariant;

use super::barrier_planner::PortalBarrier;
use super::portal::{
    IFACE_INPUT_CAPTURE, PortalClient, empty_options, get_object_or_string, get_str, get_u32, get_u32_list, options,
    ov_cursor_position, ov_position, ov_str, ov_u32,
};
use super::session::{INPUT_CAPTURE_TOKEN_FILE, RestoreTokenStore, close_portal_session};
use crate::PlatformError;

/// 门户返回的逻辑 zone（已折算分数缩放与旋转）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortalZone {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// 一个 `InputCapture` 门户会话。
pub struct InputCaptureSession {
    client: PortalClient,
    session_handle: String,
    token_store: RestoreTokenStore,
    closed: bool,
}

impl InputCaptureSession {
    /// 创建并启动带持久化恢复令牌的 InputCapture 会话（`persist_mode = 2`）。
    pub async fn open(client: PortalClient, token_store: RestoreTokenStore) -> Result<Self, PlatformError> {
        let session_token = client.new_token("ic_sess");
        let create_opts = options([("session_handle_token", ov_str(&session_token))]);
        let msg = client.call_method(IFACE_INPUT_CAPTURE, "CreateSession2", &create_opts).await?;
        let results: HashMap<String, OwnedVariant> = msg.body().deserialize().map_err(super::portal::map_zbus)?;
        let session_handle = get_object_or_string(&results, "session_handle").ok_or_else(|| {
            PlatformError::Unavailable("InputCapture.CreateSession2 returned no session_handle".into())
        })?;

        let restore_token = token_store.load(INPUT_CAPTURE_TOKEN_FILE);
        let handle_token = client.new_token("ic_start");
        let mut start_opts = options([
            ("handle_token", ov_str(&handle_token)),
            ("capabilities", ov_u32(3)),
            ("persist_mode", ov_u32(2)),
        ]);
        if let Some(token) = &restore_token {
            start_opts.insert("restore_token", ov_str(token));
        }
        let start_body = (session_handle.as_str(), "", start_opts);
        let started = client.call_request(IFACE_INPUT_CAPTURE, "Start", &handle_token, &start_body).await?;
        if let Some(token) = get_str(&started, "restore_token")
            && !token.is_empty()
        {
            let _ = token_store.save(INPUT_CAPTURE_TOKEN_FILE, &token);
        }

        Ok(Self { client, session_handle, token_store, closed: false })
    }

    pub fn client(&self) -> &PortalClient {
        &self.client
    }

    pub fn session_handle(&self) -> &str {
        &self.session_handle
    }

    pub fn token_store(&self) -> &RestoreTokenStore {
        &self.token_store
    }

    pub async fn connect_to_eis(&self) -> Result<UnixStream, PlatformError> {
        let fd = self
            .client
            .call_fd(IFACE_INPUT_CAPTURE, "ConnectToEIS", &(self.session_handle.as_str(), empty_options()))
            .await?;
        let stream = UnixStream::from(fd);
        stream.set_nonblocking(true)?;
        Ok(stream)
    }

    /// 读取当前 zones 与 `zone_set` 版本号。
    pub async fn get_zones(&self) -> Result<(Vec<PortalZone>, u32), PlatformError> {
        let handle_token = self.client.new_token("zones");
        let opts = options([("handle_token", ov_str(&handle_token))]);
        let body = (self.session_handle.as_str(), opts);
        let results = self.client.call_request(IFACE_INPUT_CAPTURE, "GetZones", &handle_token, &body).await?;
        let zone_set = get_u32(&results, "zone_set").unwrap_or(0);
        let zones = results.get("zones").and_then(parse_zone_array).unwrap_or_default();
        Ok((zones, zone_set))
    }

    /// 注册外轮廓屏障；返回门户拒绝的 barrier_id 列表。
    pub async fn set_pointer_barriers(
        &self,
        barriers: &[PortalBarrier],
        zone_set: u32,
    ) -> Result<Vec<u32>, PlatformError> {
        let handle_token = self.client.new_token("barriers");
        let opts = options([("handle_token", ov_str(&handle_token))]);
        let entries: Vec<HashMap<&'static str, OwnedVariant>> = barriers
            .iter()
            .map(|barrier| {
                options([
                    ("barrier_id", ov_u32(barrier.barrier_id)),
                    ("position", ov_position(barrier.x1, barrier.y1, barrier.x2, barrier.y2)),
                ])
            })
            .collect();
        let body = (self.session_handle.as_str(), opts, entries, zone_set);
        let results = self.client.call_request(IFACE_INPUT_CAPTURE, "SetPointerBarriers", &handle_token, &body).await?;
        Ok(get_u32_list(&results, "failed_barriers").unwrap_or_default())
    }

    pub async fn enable(&self) -> Result<(), PlatformError> {
        self.client.call_no_reply(IFACE_INPUT_CAPTURE, "Enable", &(self.session_handle.as_str(), empty_options())).await
    }

    pub async fn disable(&self) -> Result<(), PlatformError> {
        self.client
            .call_no_reply(IFACE_INPUT_CAPTURE, "Disable", &(self.session_handle.as_str(), empty_options()))
            .await
    }

    /// 释放当前激活并把光标吸附回防回弹坐标。
    pub async fn release(&self, activation_id: u32, cursor_x: f64, cursor_y: f64) -> Result<(), PlatformError> {
        let opts = options([
            ("activation_id", ov_u32(activation_id)),
            ("cursor_position", ov_cursor_position(cursor_x, cursor_y)),
        ]);
        self.client.call_no_reply(IFACE_INPUT_CAPTURE, "Release", &(self.session_handle.as_str(), opts)).await
    }

    pub async fn close(&mut self) {
        if !self.closed {
            self.closed = true;
            if let Err(err) = close_portal_session(&self.client, &self.session_handle).await {
                warn!(error = %err, "failed to close InputCapture session");
            }
        }
    }
}

impl Drop for InputCaptureSession {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let client = self.client.clone();
            let session = self.session_handle.clone();
            handle.spawn(async move {
                let _ = close_portal_session(&client, &session).await;
            });
        }
    }
}

/// 解析 GetZones 返回的 `a(uuii)` 数组（width, height, x, y）。
pub fn parse_zone_array(value: &OwnedVariant) -> Option<Vec<PortalZone>> {
    let array = zbus::Array::try_from(value.clone()).ok()?;
    let mut zones = Vec::with_capacity(array.len());
    for item in array.iter() {
        let owned = item.try_to_owned().ok()?;
        let (width, height, x, y): (u32, u32, i32, i32) = owned.try_into().ok()?;
        zones.push(PortalZone { x, y, w: width as i32, h: height as i32 });
    }
    Some(zones)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::Variant;

    #[test]
    fn parses_portal_zone_array_with_fractional_logical_sizes() {
        let zones = vec![(2560u32, 1440u32, 0i32, 0i32), (1080u32, 1920u32, -1080i32, 0i32)];
        let value = OwnedVariant::try_from(Variant::from(zones)).unwrap();
        assert_eq!(
            parse_zone_array(&value),
            Some(vec![PortalZone { x: 0, y: 0, w: 2560, h: 1440 }, PortalZone { x: -1080, y: 0, w: 1080, h: 1920 },])
        );
    }

    #[test]
    fn malformed_zone_value_is_ignored() {
        let value = OwnedVariant::try_from(Variant::from("not-an-array")).unwrap();
        assert_eq!(parse_zone_array(&value), None);
    }
}
