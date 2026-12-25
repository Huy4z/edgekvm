//! 本机控制接口路由分发（将 HTTP 请求映射为 `DaemonHandle` 操作）。

use serde::de::DeserializeOwned;

use crate::config::device_id_from_hex;
use crate::control_api::{
    ApprovePeerRequest, DeviceIdRequest, DiscoveryScanResponse, DragDeviceRequest, ErrorBody, PairingRespondRequest,
    PairingStartRequest, RoutingUpdateRequest, SwitchesUpdateRequest,
};
use crate::daemon_handle::DaemonHandle;

/// 防火墙自检提示（仅专用网络，并指向 `edgekvm firewall --print` 放行模板）。
pub use crate::firewall::FIREWALL_GUIDANCE as FIREWALL_SELF_CHECK_HINT;

/// 路由分发结果：普通 JSON 响应或切换到 SSE 长连接。
pub enum DispatchResult {
    Json { status: u16, body: String },
    Sse,
}

impl DispatchResult {
    pub fn ok_json<T: serde::Serialize>(value: &T) -> Self {
        let body = serde_json::to_string(value).unwrap_or_else(|err| {
            let err_body = ErrorBody::new("serialization_failed", err.to_string());
            serde_json::to_string(&err_body).unwrap_or_else(|_| "{}".to_string())
        });
        Self::Json { status: 200, body }
    }

    pub fn error(status: u16, code: &str, message: impl Into<String>) -> Self {
        let body = ErrorBody::new(code, message);
        Self::Json { status, body: serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string()) }
    }
}

pub struct ControlRouter {
    handle: DaemonHandle,
}

impl ControlRouter {
    pub fn new(handle: DaemonHandle) -> Self {
        Self { handle }
    }

    pub fn handle(&self) -> &DaemonHandle {
        &self.handle
    }

    pub async fn dispatch(&self, method: &str, path: &str, body: &[u8]) -> DispatchResult {
        match (method, path) {
            ("GET", "/api/state") => match self.handle.snapshot().await {
                Ok(snapshot) => DispatchResult::ok_json(&snapshot),
                Err(err) => DispatchResult::error(500, "daemon_error", err.to_string()),
            },
            ("GET", "/api/events") => DispatchResult::Sse,
            ("POST", "/api/discovery/scan") => match self.handle.scan_nearby().await {
                Ok(report) => DispatchResult::ok_json(&DiscoveryScanResponse::from_report(report)),
                Err(err) => DispatchResult::error(500, "daemon_error", err.to_string()),
            },
            ("POST", "/api/pairing/start") => {
                let req: PairingStartRequest = match parse_json_body(body) {
                    Ok(req) => req,
                    Err(resp) => return resp,
                };
                let target = req.target.trim().to_string();
                if target.is_empty() {
                    return DispatchResult::error(400, "invalid_request", "target must not be empty");
                }
                match self.handle.start_pairing(target).await {
                    Ok(summary) => DispatchResult::ok_json(&summary),
                    Err(err) => DispatchResult::error(400, "operation_failed", err.to_string()),
                }
            }
            ("POST", "/api/pairing/respond") => {
                let req: PairingRespondRequest = match parse_json_body(body) {
                    Ok(req) => req,
                    Err(resp) => return resp,
                };
                let result = self.handle.respond_pairing(req.session_id, req.accept).await;
                self.finish_mutation(result).await
            }
            ("POST", "/api/peers/approve") => {
                let req: ApprovePeerRequest = match parse_json_body(body) {
                    Ok(req) => req,
                    Err(resp) => return resp,
                };
                let device_id = match parse_device_id(&req.device_id) {
                    Ok(id) => id,
                    Err(resp) => return resp,
                };
                let result = self.handle.approve_pending_peer(device_id, req.accept).await;
                self.finish_mutation(result).await
            }
            ("POST", "/api/peers/remove") => {
                let req: DeviceIdRequest = match parse_json_body(body) {
                    Ok(req) => req,
                    Err(resp) => return resp,
                };
                let device_id = match parse_device_id(&req.device_id) {
                    Ok(id) => id,
                    Err(resp) => return resp,
                };
                let result = self.handle.remove_device(device_id).await;
                self.finish_mutation(result).await
            }
            ("POST", "/api/group/leave") => {
                let result = self.handle.self_leave().await;
                self.finish_mutation(result).await
            }
            ("POST", "/api/layout/drag") => {
                let req: DragDeviceRequest = match parse_json_body(body) {
                    Ok(req) => req,
                    Err(resp) => return resp,
                };
                let device_id = match parse_device_id(&req.device_id) {
                    Ok(id) => id,
                    Err(resp) => return resp,
                };
                match self.handle.drag_device(device_id, req.x, req.y).await {
                    Ok(workspace) => DispatchResult::ok_json(&workspace),
                    Err(err) => DispatchResult::error(400, "operation_failed", err.to_string()),
                }
            }
            ("POST", "/api/switches") => {
                let req: SwitchesUpdateRequest = match parse_json_body(body) {
                    Ok(req) => req,
                    Err(resp) => return resp,
                };
                let snapshot = match self.handle.snapshot().await {
                    Ok(snapshot) => snapshot,
                    Err(err) => return DispatchResult::error(500, "daemon_error", err.to_string()),
                };
                let next = req.apply_to(snapshot.switches);
                let result = self.handle.set_switches(next).await;
                self.finish_mutation(result).await
            }
            ("POST", "/api/routing") => {
                let req: RoutingUpdateRequest = match parse_json_body(body) {
                    Ok(req) => req,
                    Err(resp) => return resp,
                };
                let mut result = Ok(());
                if let Some(mode) = req.focus_mode {
                    result = self.handle.set_focus_mode(mode).await;
                }
                if result.is_ok()
                    && let Some(locked) = req.focus_locked
                {
                    result = self.handle.set_focus_locked(locked).await;
                }
                if result.is_ok()
                    && let Some(enabled) = req.edge_buffer
                {
                    result = self.handle.set_edge_buffer(enabled).await;
                }
                if result.is_ok()
                    && let Some(threshold) = req.edge_buffer_threshold
                {
                    result = self.handle.set_edge_buffer_threshold(threshold).await;
                }
                if result.is_ok()
                    && let Some(enabled) = req.shortcut_move_cursor
                {
                    result = self.handle.set_shortcut_move_cursor(enabled).await;
                }
                if result.is_ok()
                    && let Some(max_bytes) = req.clipboard_max_bytes
                {
                    result = self.handle.set_clipboard_max_bytes(max_bytes).await;
                }
                self.finish_mutation(result).await
            }
            ("POST", "/api/focus/switch") => {
                let req: DeviceIdRequest = match parse_json_body(body) {
                    Ok(req) => req,
                    Err(resp) => return resp,
                };
                let device_id = match parse_device_id(&req.device_id) {
                    Ok(id) => id,
                    Err(resp) => return resp,
                };
                let result = self.handle.switch_focus_to_device(device_id).await;
                self.finish_mutation(result).await
            }
            _ => DispatchResult::error(404, "not_found", format!("no control route for {method} {path}")),
        }
    }

    async fn finish_mutation(&self, result: anyhow::Result<()>) -> DispatchResult {
        match result {
            Ok(()) => match self.handle.snapshot().await {
                Ok(snapshot) => DispatchResult::ok_json(&snapshot),
                Err(err) => DispatchResult::error(500, "daemon_error", err.to_string()),
            },
            Err(err) => DispatchResult::error(400, "operation_failed", err.to_string()),
        }
    }
}

fn parse_json_body<T: DeserializeOwned>(body: &[u8]) -> Result<T, DispatchResult> {
    serde_json::from_slice(body)
        .map_err(|err| DispatchResult::error(400, "invalid_json", format!("invalid JSON body: {err}")))
}

fn parse_device_id(text: &str) -> Result<kvm_proto::DeviceId, DispatchResult> {
    device_id_from_hex(text.trim())
        .map_err(|err| DispatchResult::error(400, "invalid_request", format!("invalid device_id: {err}")))
}
