//! 本机控制接口的 JSON 错误与请求/响应数据传输结构。

use std::net::SocketAddr;

use kvm_event::{DeviceId, OsKind};
use kvm_transport::{DiscoveredPeer, DiscoveryReport};
use serde::{Deserialize, Serialize};

use crate::config::device_id_to_hex;
pub use crate::daemon_handle::{
    MAX_CLIPBOARD_MAX_BYTES, MIN_CLIPBOARD_MAX_BYTES, RoutingPatch as RoutingUpdateRequest,
    SwitchesPatch as SwitchesUpdateRequest,
};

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
