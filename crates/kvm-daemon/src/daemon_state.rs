//! 后台引擎对外暴露的状态快照、实时事件与共享边转换（供控制接口与测试使用）。

use std::collections::HashMap;
use std::net::SocketAddr;

use kvm_core::{
    ClipboardRejectReason, ControlChannel, FocusMode, GroupMember, LayoutConflictNotice, LocalSwitches,
    PeerGroupEngine, RevokeReason,
};
use kvm_event::DeviceId;
use kvm_layout::{Axis, EdgeSide, ScreenId, SharedEdge, Workspace};
use kvm_platform::{CaptureCapabilities, EdgePortalSegment};
use kvm_proto::{WireDisplayGroup, WireGroupPlacement};
use kvm_transport::{PairingRole, PeerPool, SharedTrustStore};
use serde::{Deserialize, Serialize};

use crate::config::device_id_to_hex;

/// 配对角色方向（可序列化给本机控制界面）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PairingDirection {
    Initiator,
    Responder,
}

impl From<PairingRole> for PairingDirection {
    fn from(role: PairingRole) -> Self {
        match role {
            PairingRole::Initiator => Self::Initiator,
            PairingRole::Responder => Self::Responder,
        }
    }
}

/// 挂起中的 6 位配对码会话摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingSessionSummary {
    pub session_id: u64,
    pub peer_device_id: DeviceId,
    pub peer_device_id_hex: String,
    pub peer_name: String,
    pub peer_addr: SocketAddr,
    pub code: String,
    pub code_formatted: String,
    pub role: PairingDirection,
}

/// 等待本机人工审批的群内新引入设备摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApprovalSummary {
    pub device_id: DeviceId,
    pub device_id_hex: String,
    pub display_name: String,
    pub last_addrs: Vec<String>,
}

impl From<&GroupMember> for PendingApprovalSummary {
    fn from(m: &GroupMember) -> Self {
        Self {
            device_id: m.device_id,
            device_id_hex: device_id_to_hex(&m.device_id),
            display_name: m.display_name.clone(),
            last_addrs: m.last_addrs.clone(),
        }
    }
}

/// 全局排布并发编辑被更高版本快照覆盖时的温和提示。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutConflictSummary {
    pub local_rev: u64,
    pub local_author: DeviceId,
    pub remote_rev: u64,
    pub remote_author: DeviceId,
}

impl From<LayoutConflictNotice> for LayoutConflictSummary {
    fn from(n: LayoutConflictNotice) -> Self {
        Self {
            local_rev: n.local_rev,
            local_author: n.local_author,
            remote_rev: n.remote_rev,
            remote_author: n.remote_author,
        }
    }
}

/// 共享边快照（用于控制界面高亮与端到端断言）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedEdgeSnapshot {
    pub id: String,
    pub vertical: bool,
    pub pos: i32,
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
    pub length: i32,
    pub a_device: DeviceId,
    pub a_screen: ScreenId,
    pub a_side: EdgeSide,
    pub b_device: DeviceId,
    pub b_screen: ScreenId,
    pub b_side: EdgeSide,
}

impl From<&SharedEdge> for SharedEdgeSnapshot {
    fn from(e: &SharedEdge) -> Self {
        Self {
            id: e.id.clone(),
            vertical: e.axis == Axis::Vertical,
            pos: e.pos,
            x1: e.x1,
            y1: e.y1,
            x2: e.x2,
            y2: e.y2,
            length: e.length,
            a_device: e.a.device_id,
            a_screen: e.a.screen_id.clone(),
            a_side: e.a.side,
            b_device: e.b.device_id,
            b_screen: e.b.screen_id.clone(),
            b_side: e.b.side,
        }
    }
}

/// 全局排布快照（包含各设备本机屏组、整体摆位与有效共享边）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSnapshot {
    pub rev: u64,
    pub author_id: DeviceId,
    pub placements: Vec<WireGroupPlacement>,
    pub groups: Vec<WireDisplayGroup>,
    pub shared_edges: Vec<SharedEdgeSnapshot>,
}

/// 单台信任设备群成员的在线状态摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerStatusSnapshot {
    pub device_id: DeviceId,
    pub device_id_hex: String,
    pub display_name: String,
    pub online: bool,
    pub revoked: bool,
    pub last_addrs: Vec<String>,
    pub connected_addr: Option<SocketAddr>,
}

/// 当前鼠标所在屏、焦点屏幕与抓取掩码快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingSnapshot {
    pub pointer_device: DeviceId,
    pub pointer_screen: ScreenId,
    pub pointer_xy: (i32, i32),
    pub focused_device: DeviceId,
    pub focused_screen: ScreenId,
    pub focus_mode: FocusMode,
    pub focus_locked: bool,
    pub edge_buffer: bool,
    pub edge_buffer_threshold: i32,
    pub shortcut_move_cursor: bool,
    pub grab_pointer: bool,
    pub grab_keyboard: bool,
    pub incoming_pointer_controller: Option<DeviceId>,
    pub incoming_keyboard_controller: Option<DeviceId>,
}

/// 平台捕获能力与桌面限制提示（如 Ubuntu GNOME Wayland 门户联合抓取说明）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureCapabilitiesSnapshot {
    pub independent_pointer_keyboard_grab: bool,
    pub edge_portal_capture: bool,
    pub limitation_notice: Option<String>,
}

/// Wayland 桌面门户在未捕获态下的全局快捷键限制说明。
///
/// `xdg-desktop-portal` 的 `InputCapture` 只在已激活的抓取会话里转发按键事件：当本机
/// **设备**未被门户捕获（例如某台**设备**的**本机屏组**悬空、没有可跨的**共享边**）时，
/// `LeftAlt + 1..9` 这类全局快捷键无法被后台引擎看到，只能先跨共享边进入抓取态，
/// 或改用本机控制界面切换**焦点屏幕**。这是 Wayland 门户的平台限制。
pub const WAYLAND_UNCAPTURED_SHORTCUT_LIMITATION: &str = "当前以 Ubuntu GNOME Wayland 桌面门户运行：未进入任何抓取状态（例如某台设备的本机屏组悬空、没有可跨越的共享边）时，portal 不会转发全局快捷键（如 LeftAlt + 1..9 悬空设备直切）与键盘事件，这是 Wayland 门户的平台限制；请先跨共享边进入抓取状态，或改用本机控制界面切换焦点屏幕。";

impl CaptureCapabilitiesSnapshot {
    pub fn from_platform(caps: CaptureCapabilities) -> Self {
        let limitation_notice = if !caps.independent_pointer_keyboard_grab && caps.edge_portal_capture {
            // Wayland 门户主路径：同时说明双通道抓取限制与“未捕获态全局快捷键不可用”的平台限制。
            Some(format!(
                "当前 Ubuntu GNOME Wayland 门户在跨屏激活时会同时接管鼠标与键盘，未切换的一侧输入会在本地被过滤；按 左Ctrl + 左Alt + 退格键 可随时立刻归还本机。{}",
                WAYLAND_UNCAPTURED_SHORTCUT_LIMITATION
            ))
        } else if !caps.edge_portal_capture {
            Some(
                "当前平台后端不支持操作系统共享边触发，请使用快捷键（LeftAlt + 1..9）或控制界面切换焦点屏幕。"
                    .to_string(),
            )
        } else {
            None
        };
        Self {
            independent_pointer_keyboard_grab: caps.independent_pointer_keyboard_grab,
            edge_portal_capture: caps.edge_portal_capture,
            limitation_notice,
        }
    }
}

/// 后台引擎完整状态快照（控制界面初始化与实时刷新统一读取此结构）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonSnapshot {
    pub device_id: DeviceId,
    pub device_id_hex: String,
    pub display_name: String,
    pub listen_addr: SocketAddr,
    pub peers: Vec<PeerStatusSnapshot>,
    pub workspace: WorkspaceSnapshot,
    pub routing: RoutingSnapshot,
    pub switches: LocalSwitches,
    pub pending_pairings: Vec<PairingSessionSummary>,
    pub pending_approvals: Vec<PendingApprovalSummary>,
    pub recent_layout_conflict: Option<LayoutConflictSummary>,
    pub clipboard_max_bytes: usize,
    pub clipboard_pending_offer: bool,
    pub capture_capabilities: CaptureCapabilitiesSnapshot,
}

/// 后台引擎向控制界面与测试观察者主动推送的实时事件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaemonEvent {
    StateChanged,
    PeerConnected { device_id: DeviceId, peer_addr: SocketAddr },
    PeerDisconnected { device_id: DeviceId, reason: String },
    PairingRequested(PairingSessionSummary),
    PairingCompleted { peer_device_id: DeviceId, peer_name: String },
    PairingFailed { session_id: u64, reason: String },
    PendingPeerApproval(PendingApprovalSummary),
    LayoutConflict(LayoutConflictSummary),
    ControlRevoked { peer: DeviceId, channel: ControlChannel, reason: RevokeReason },
    ClipboardSynced { rev: u64, owner: DeviceId, byte_len: usize },
    ClipboardSkipped { byte_len: usize, max_bytes: usize },
    ClipboardRejected { from: DeviceId, rev: u64, reason: ClipboardRejectReason },
}

pub(crate) fn build_workspace_snapshot(ws: &Workspace) -> WorkspaceSnapshot {
    let mut groups: Vec<WireDisplayGroup> = ws.groups().cloned().map(WireDisplayGroup::from).collect();
    groups.sort_by_key(|g| g.device_id.0);
    let shared_edges: Vec<SharedEdgeSnapshot> = ws.shared_edges().iter().map(SharedEdgeSnapshot::from).collect();
    WorkspaceSnapshot {
        rev: ws.layout.rev,
        author_id: ws.layout.author_id,
        placements: ws.layout.placements.iter().cloned().map(WireGroupPlacement::from).collect(),
        groups,
        shared_edges,
    }
}

pub(crate) fn build_daemon_snapshot(
    engine: &PeerGroupEngine,
    pool: &PeerPool,
    trust: &SharedTrustStore,
    display_name: &str,
    pending_pairings: Vec<PairingSessionSummary>,
    recent_layout_conflict: Option<LayoutConflictSummary>,
    capture_capabilities: CaptureCapabilities,
) -> DaemonSnapshot {
    let local_id = engine.local_device();
    let connected_map: HashMap<DeviceId, SocketAddr> =
        pool.connected_peers().into_iter().map(|p| (p.device_id, p.peer_addr)).collect();
    let trust_addrs: HashMap<DeviceId, Vec<String>> = {
        let store = crate::daemon_runtime::lock_trust_read(trust);
        store.peers().map(|p| (p.device_id, p.last_addrs.iter().map(ToString::to_string).collect())).collect()
    };

    let mut peers = Vec::new();
    for member in engine.membership().members() {
        if member.device_id == local_id {
            continue;
        }
        let connected_addr = connected_map.get(&member.device_id).copied();
        let mut last_addrs = member.last_addrs.clone();
        if let Some(stored) = trust_addrs.get(&member.device_id) {
            for addr in stored {
                if !last_addrs.contains(addr) {
                    last_addrs.push(addr.clone());
                }
            }
        }
        peers.push(PeerStatusSnapshot {
            device_id: member.device_id,
            device_id_hex: device_id_to_hex(&member.device_id),
            display_name: member.display_name,
            online: connected_addr.is_some() && engine.is_peer_connected(&member.device_id),
            revoked: member.revoked,
            last_addrs,
            connected_addr,
        });
    }
    peers.sort_by_key(|p| p.device_id.0);

    let r = engine.routing();
    let grab = engine.grab_mask();
    let routing = RoutingSnapshot {
        pointer_device: r.pointer_device,
        pointer_screen: r.pointer_screen.clone(),
        pointer_xy: r.pointer_xy,
        focused_device: r.focused_device,
        focused_screen: r.focused_screen.clone(),
        focus_mode: r.focus_mode,
        focus_locked: r.focus_locked,
        edge_buffer: r.edge_buffer,
        edge_buffer_threshold: r.edge_buffer_threshold,
        shortcut_move_cursor: r.shortcut_move_cursor,
        grab_pointer: grab.pointer,
        grab_keyboard: grab.keyboard,
        incoming_pointer_controller: engine.incoming_pointer_lease().map(|(d, _)| d),
        incoming_keyboard_controller: engine.incoming_keyboard_lease().map(|(d, _)| d),
    };

    let pending_approvals = engine.membership().pending_approvals().iter().map(PendingApprovalSummary::from).collect();

    DaemonSnapshot {
        device_id: local_id,
        device_id_hex: device_id_to_hex(&local_id),
        display_name: display_name.to_string(),
        listen_addr: pool.local_addr(),
        peers,
        workspace: build_workspace_snapshot(engine.workspace()),
        routing,
        switches: engine.switches(),
        pending_pairings,
        pending_approvals,
        recent_layout_conflict,
        clipboard_max_bytes: engine.clipboard().max_bytes(),
        clipboard_pending_offer: engine.clipboard().has_pending_remote_offer(),
        capture_capabilities: CaptureCapabilitiesSnapshot::from_platform(capture_capabilities),
    }
}

/// 计算本机外轮廓上需要向平台层注册的共享边线段（转换为本机屏组局部坐标，绝不包含设备内屏缝）。
///
/// 当焦点锁定开启或禁止向外共享时返回空列表，避免门户在不可跨屏时拦截光标。
pub(crate) fn compute_local_edge_portals(
    ws: &Workspace,
    local_device: &DeviceId,
    focus_locked: bool,
    can_share_outbound: bool,
) -> Vec<EdgePortalSegment> {
    if focus_locked || !can_share_outbound {
        return Vec::new();
    }
    let (ox, oy) = ws.placement_xy(local_device).unwrap_or((0, 0));
    ws.shared_edges()
        .into_iter()
        .filter_map(|edge| {
            let ep = edge.endpoint_for(local_device)?;
            Some(EdgePortalSegment {
                edge_id: edge.id.clone(),
                screen_id: ep.screen_id.clone(),
                side: ep.side,
                x1: edge.x1 - ox,
                y1: edge.y1 - oy,
                x2: edge.x2 - ox,
                y2: edge.y2 - oy,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, RwLock};
    use std::time::Instant;

    use kvm_layout::{DisplayGroup, Screen, ScreenKind};
    use kvm_transport::{Identity, PeerPoolConfig, TrustStore, TrustedPeer};

    use super::*;

    #[derive(Clone, Default)]
    struct LogCapture(Arc<Mutex<Vec<u8>>>);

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

    #[tokio::test]
    async fn snapshot_logs_warn_and_recovers_when_trust_lock_is_poisoned() {
        let local_id_obj = Identity::generate().unwrap();
        let local_id = local_id_obj.fingerprint.device_id();
        let peer_id = DeviceId([9; 32]);
        let peer_addr: SocketAddr = "192.168.10.22:24800".parse().unwrap();

        let group = DisplayGroup::new(
            local_id,
            ScreenId::from("main"),
            vec![Screen {
                id: ScreenId::from("main"),
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
                scale_milli: 1000,
                kind: ScreenKind::Single,
            }],
        );
        let mut engine = PeerGroupEngine::new(local_id, "Local", group, Instant::now());
        engine.pair_device(peer_id, "Peer", vec![]);

        let pool = PeerPool::bind(local_id_obj, "127.0.0.1:0", PeerPoolConfig::default()).await.unwrap();
        let dir = std::env::temp_dir().join(format!("edgekvm-poison-snap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = TrustStore::open(dir.join("trusted_peers.json")).unwrap();
        store
            .upsert_trusted(TrustedPeer {
                device_id: peer_id,
                display_name: "Peer".to_string(),
                last_addrs: vec![peer_addr],
                paired_at_unix: 1,
                revoked: false,
            })
            .unwrap();
        let trust: SharedTrustStore = Arc::new(RwLock::new(store));

        // 故意在持写锁线程中触发 panic 使 RwLock 中毒。
        let poison_target = trust.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poison_target.write().unwrap();
            panic!("intentional poison for regression test");
        })
        .join();
        assert!(trust.read().is_err(), "trust lock must be poisoned");

        let capture = LogCapture::default();
        let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(capture.clone()).finish();
        let snap = tracing::subscriber::with_default(subscriber, || {
            build_daemon_snapshot(&engine, &pool, &trust, "Local", Vec::new(), None, CaptureCapabilities::default())
        });

        let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(
            logs.contains("WARN") && logs.contains("poisoned"),
            "recovering a poisoned trust store lock must emit a WARN log, got: {logs:?}"
        );
        let peer = snap.peers.iter().find(|p| p.device_id == peer_id).expect("peer in snapshot");
        assert!(peer.last_addrs.contains(&peer_addr.to_string()), "stored peer addr must still be recovered");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wayland_portal_capabilities_surface_uncaptured_shortcut_portal_limitation() {
        let wayland = CaptureCapabilitiesSnapshot::from_platform(CaptureCapabilities {
            independent_pointer_keyboard_grab: false,
            edge_portal_capture: true,
        });
        let notice = wayland.limitation_notice.expect("Wayland portal path must expose limitation notice");
        assert!(
            notice.contains(WAYLAND_UNCAPTURED_SHORTCUT_LIMITATION),
            "Wayland portal path must expose the portal shortcut limitation notice"
        );

        // 非 Wayland（支持独立抓取且支持门户）不应误报 Wayland 门户限制。
        let full = CaptureCapabilitiesSnapshot::from_platform(CaptureCapabilities::FULL);
        assert!(full.limitation_notice.is_none());

        // 无门户共享边的后端（Linux evdev 兜底）保留原有快捷键提示，不混入 Wayland 提示。
        let fallback = CaptureCapabilitiesSnapshot::from_platform(CaptureCapabilities {
            independent_pointer_keyboard_grab: true,
            edge_portal_capture: false,
        });
        let fallback_notice = fallback.limitation_notice.expect("fallback must explain edge portal absence");
        assert!(!fallback_notice.contains("Wayland"));
    }
}
