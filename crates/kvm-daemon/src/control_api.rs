//! 本机控制接口的 JSON 错误与请求/响应数据传输结构。

use std::net::SocketAddr;

use kvm_core::{FocusMode, LocalSwitches};
use kvm_proto::{DeviceId, OsKind};
use kvm_transport::{DiscoveredPeer, DiscoveryReport};
use serde::{Deserialize, Serialize};

use crate::config::device_id_to_hex;

/// 防火墙自检告警时的本地化提示文案（仅专用网络 + `edgekvm firewall --print` 引导）。
pub const FIREWALL_GUIDANCE: &str = crate::firewall::FIREWALL_GUIDANCE;

/// 统一的控制接口 JSON 错误体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
    pub message: String,
}

impl ErrorBody {
    pub fn new(error: impl Into<String>, message: impl Into<String>) -> Self {
        Self { error: error.into(), message: message.into() }
    }
}

/// 局域网发现到的单台设备摘要（供控制界面展示并一键发起配对）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryPeerDto {
    pub device_id: DeviceId,
    pub device_id_hex: String,
    pub display_name: String,
    pub os_kind: OsKind,
    pub tcp_port: u16,
    pub addr: SocketAddr,
    pub is_trusted: bool,
}

impl From<&DiscoveredPeer> for DiscoveryPeerDto {
    fn from(p: &DiscoveredPeer) -> Self {
        Self {
            device_id: p.device_id,
            device_id_hex: device_id_to_hex(&p.device_id),
            display_name: p.display_name.clone(),
            os_kind: p.os_kind,
            tcp_port: p.tcp_port,
            addr: p.socket_addr(),
            is_trusted: p.is_trusted,
        }
    }
}

/// `POST /api/discovery/scan` 响应：附近设备、防火墙自检标记与提示文案。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryScanResponse {
    pub peers: Vec<DiscoveryPeerDto>,
    pub firewall_warning: bool,
    pub probed_interfaces: usize,
    pub firewall_guidance: Option<String>,
}

impl DiscoveryScanResponse {
    pub fn from_report(report: DiscoveryReport) -> Self {
        let peers = report.peers.iter().map(DiscoveryPeerDto::from).collect();
        let firewall_guidance = report.firewall_warning.then(|| FIREWALL_GUIDANCE.to_string());
        Self {
            peers,
            firewall_warning: report.firewall_warning,
            probed_interfaces: report.probed_interfaces,
            firewall_guidance,
        }
    }
}

/// `POST /api/pairing/start` 请求体：对端局域网地址或主机名（支持 `IP`、`IP:port`、`.local`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingStartRequest {
    pub target: String,
}

/// `POST /api/pairing/respond` 请求体：确认或拒绝一个挂起的 6 位配对码会话。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingRespondRequest {
    pub session_id: u64,
    pub accept: bool,
}

/// `POST /api/peers/approve` 请求体：同意或拒绝群内其他设备引入的待审批设备。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovePeerRequest {
    pub device_id: String,
    pub accept: bool,
}

/// 带单台目标设备 ID（十六进制指纹）的请求体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceIdRequest {
    pub device_id: String,
}

/// `POST /api/layout/drag` 请求体：整体拖拽某台设备的本机屏组到全局排布目标位置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DragDeviceRequest {
    pub device_id: String,
    pub x: i32,
    pub y: i32,
}

/// `POST /api/switches` 请求体：未提供的开关字段保留当前值。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchesUpdateRequest {
    #[serde(default)]
    pub allow_discovery_and_pairing: Option<bool>,
    #[serde(default)]
    pub pause_local_sharing: Option<bool>,
    #[serde(default)]
    pub allow_incoming_control: Option<bool>,
    #[serde(default)]
    pub allow_clipboard_sync: Option<bool>,
    #[serde(default)]
    pub allow_peer_introduced_join: Option<bool>,
}

impl SwitchesUpdateRequest {
    pub fn apply_to(self, mut base: LocalSwitches) -> LocalSwitches {
        if let Some(v) = self.allow_discovery_and_pairing {
            base.allow_discovery_and_pairing = v;
        }
        if let Some(v) = self.pause_local_sharing {
            base.pause_local_sharing = v;
        }
        if let Some(v) = self.allow_incoming_control {
            base.allow_incoming_control = v;
        }
        if let Some(v) = self.allow_clipboard_sync {
            base.allow_clipboard_sync = v;
        }
        if let Some(v) = self.allow_peer_introduced_join {
            base.allow_peer_introduced_join = v;
        }
        base
    }
}

/// `POST /api/routing` 请求体：仅更新请求中显式提供的路由与剪贴板上限字段。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingUpdateRequest {
    #[serde(default)]
    pub focus_mode: Option<FocusMode>,
    #[serde(default)]
    pub focus_locked: Option<bool>,
    #[serde(default)]
    pub edge_buffer: Option<bool>,
    #[serde(default)]
    pub edge_buffer_threshold: Option<i32>,
    #[serde(default)]
    pub shortcut_move_cursor: Option<bool>,
    #[serde(default)]
    pub clipboard_max_bytes: Option<usize>,
}
