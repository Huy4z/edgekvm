//! 后台引擎控制句柄（`DaemonHandle`）与内部指令通道。
//!
//! 这是本机控制接口（#18）与单机多后台引擎模拟测试共享的唯一高层接缝。

use std::net::SocketAddr;

use anyhow::{Result, anyhow};
use kvm_core::{FocusMode, LocalSwitches};
use kvm_event::DeviceId;
use kvm_transport::DiscoveryReport;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::daemon_state::{DaemonEvent, DaemonSnapshot, PairingSessionSummary, WorkspaceSnapshot};

/// 控制接口允许配置的文本剪贴板最小上限（1 MiB）。
pub const MIN_CLIPBOARD_MAX_BYTES: usize = 1024 * 1024;
/// 控制接口允许配置的文本剪贴板最大上限（64 MiB）。
pub const MAX_CLIPBOARD_MAX_BYTES: usize = 64 * 1024 * 1024;

/// 原子更新本机 5 项独立功能开关的补丁（`None` 字段保持当前值）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchesPatch {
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

impl SwitchesPatch {
    pub fn from_full(switches: LocalSwitches) -> Self {
        Self {
            allow_discovery_and_pairing: Some(switches.allow_discovery_and_pairing),
            pause_local_sharing: Some(switches.pause_local_sharing),
            allow_incoming_control: Some(switches.allow_incoming_control),
            allow_clipboard_sync: Some(switches.allow_clipboard_sync),
            allow_peer_introduced_join: Some(switches.allow_peer_introduced_join),
        }
    }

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

/// 原子更新焦点路由与文本剪贴板上限的补丁（`None` 字段保持当前值）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingPatch {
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

pub(crate) enum DaemonCommand {
    Snapshot { reply: oneshot::Sender<DaemonSnapshot> },
    ScanNearby { reply: oneshot::Sender<Result<DiscoveryReport>> },
    StartPairing { target: String, reply: oneshot::Sender<Result<PairingSessionSummary>> },
    RespondPairing { session_id: u64, accept: bool, reply: oneshot::Sender<Result<()>> },
    ApprovePendingPeer { device_id: DeviceId, accept: bool, reply: oneshot::Sender<Result<()>> },
    DragDevice { device_id: DeviceId, x: i32, y: i32, reply: oneshot::Sender<Result<WorkspaceSnapshot>> },
    RemoveDevice { device_id: DeviceId, reply: oneshot::Sender<Result<()>> },
    SelfLeave { reply: oneshot::Sender<Result<()>> },
    PatchSwitches { patch: SwitchesPatch, reply: oneshot::Sender<Result<()>> },
    UpdateRouting { patch: RoutingPatch, reply: oneshot::Sender<Result<()>> },
    SwitchFocusToDevice { device_id: DeviceId, reply: oneshot::Sender<Result<()>> },
    RequestClipboardFetch { reply: oneshot::Sender<Result<()>> },
    SetLocalPointerXy { x: i32, y: i32, reply: oneshot::Sender<Result<()>> },
    Shutdown { reply: oneshot::Sender<Result<()>> },
}

/// 可克隆的后台引擎控制句柄：所有对后台引擎的读写操作与事件订阅均经由此处。
#[derive(Clone)]
pub struct DaemonHandle {
    device_id: DeviceId,
    listen_addr: SocketAddr,
    cmd_tx: mpsc::Sender<DaemonCommand>,
    events_tx: broadcast::Sender<DaemonEvent>,
}

impl DaemonHandle {
    pub(crate) fn new(
        device_id: DeviceId,
        listen_addr: SocketAddr,
        cmd_tx: mpsc::Sender<DaemonCommand>,
        events_tx: broadcast::Sender<DaemonEvent>,
    ) -> Self {
        Self { device_id, listen_addr, cmd_tx, events_tx }
    }

    pub const fn device_id(&self) -> DeviceId {
        self.device_id
    }

    pub const fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// 订阅后台引擎的实时状态推送事件。
    pub fn subscribe(&self) -> broadcast::Receiver<DaemonEvent> {
        self.events_tx.subscribe()
    }

    /// 读取当前完整状态快照。
    pub async fn snapshot(&self) -> Result<DaemonSnapshot> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(DaemonCommand::Snapshot { reply: tx }).await?;
        rx.await.map_err(|_| anyhow!("daemon closed before returning snapshot"))
    }

    /// 扫描局域网附近设备与防火墙自检状态。
    pub async fn scan_nearby(&self) -> Result<DiscoveryReport> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(DaemonCommand::ScanNearby { reply: tx }).await?;
        rx.await.map_err(|_| anyhow!("daemon closed during scan"))?
    }

    /// 向指定地址或主机名（`IP`、`IP:port`、`.local`）发起 6 位配对码握手，返回待确认会话摘要。
    pub async fn start_pairing(&self, target_addr_or_host: impl Into<String>) -> Result<PairingSessionSummary> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(DaemonCommand::StartPairing { target: target_addr_or_host.into(), reply: tx }).await?;
        rx.await.map_err(|_| anyhow!("daemon closed during pairing start"))?
    }

    /// 确认或拒绝一个挂起的 6 位配对码会话。
    pub async fn respond_pairing(&self, session_id: u64, accept: bool) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(DaemonCommand::RespondPairing { session_id, accept, reply: tx }).await?;
        rx.await.map_err(|_| anyhow!("daemon closed during pairing response"))?
    }

    /// 同意或拒绝群内其他设备引入的待审批设备。
    pub async fn approve_pending_peer(&self, device_id: DeviceId, accept: bool) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(DaemonCommand::ApprovePendingPeer { device_id, accept, reply: tx }).await?;
        rx.await.map_err(|_| anyhow!("daemon closed during pending peer approval"))?
    }

    /// 在全局排布中整体拖拽某台设备的本机屏组，返回磁吸防重叠后的最新排布快照。
    pub async fn drag_device(&self, device_id: DeviceId, x: i32, y: i32) -> Result<WorkspaceSnapshot> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(DaemonCommand::DragDevice { device_id, x, y, reply: tx }).await?;
        rx.await.map_err(|_| anyhow!("daemon closed during drag_device"))?
    }

    /// 从信任设备群移除指定设备（全群广播撤销墓碑并立即断连）。
    pub async fn remove_device(&self, device_id: DeviceId) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(DaemonCommand::RemoveDevice { device_id, reply: tx }).await?;
        rx.await.map_err(|_| anyhow!("daemon closed during remove_device"))?
    }

    /// 本机主动退出信任设备群（向在线成员广播退群墓碑并释放全部连接与抓取）。
    pub async fn self_leave(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(DaemonCommand::SelfLeave { reply: tx }).await?;
        rx.await.map_err(|_| anyhow!("daemon closed during self_leave"))?
    }

    /// 按补丁原子更新本机 5 项独立功能开关（单次落盘、单次事件推送，消除并发读改写竞态）。
    pub async fn patch_switches(&self, patch: SwitchesPatch) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(DaemonCommand::PatchSwitches { patch, reply: tx }).await?;
        rx.await.map_err(|_| anyhow!("daemon closed during patch_switches"))?
    }

    /// 更新本机 5 项独立功能开关。
    pub async fn set_switches(&self, switches: LocalSwitches) -> Result<()> {
        self.patch_switches(SwitchesPatch::from_full(switches)).await
    }

    /// 按补丁原子更新焦点路由与文本剪贴板上限（单次落盘、单次事件推送）。
    pub async fn update_routing(&self, patch: RoutingPatch) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(DaemonCommand::UpdateRouting { patch, reply: tx }).await?;
        rx.await.map_err(|_| anyhow!("daemon closed during update_routing"))?
    }

    /// 切换焦点屏幕模式（默认 `Click` 或 `Follow`）。
    pub async fn set_focus_mode(&self, mode: FocusMode) -> Result<()> {
        self.update_routing(RoutingPatch { focus_mode: Some(mode), ..RoutingPatch::default() }).await
    }

    /// 开启或关闭焦点锁定。
    pub async fn set_focus_locked(&self, locked: bool) -> Result<()> {
        self.update_routing(RoutingPatch { focus_locked: Some(locked), ..RoutingPatch::default() }).await
    }

    /// 开启或关闭边缘缓冲。
    pub async fn set_edge_buffer(&self, enabled: bool) -> Result<()> {
        self.update_routing(RoutingPatch { edge_buffer: Some(enabled), ..RoutingPatch::default() }).await
    }

    /// 设置边缘缓冲推入阈值（逻辑像素）。
    pub async fn set_edge_buffer_threshold(&self, threshold: i32) -> Result<()> {
        self.update_routing(RoutingPatch { edge_buffer_threshold: Some(threshold), ..RoutingPatch::default() }).await
    }

    /// 设置快捷键直切时是否同步移动鼠标到目标屏中心。
    pub async fn set_shortcut_move_cursor(&self, enabled: bool) -> Result<()> {
        self.update_routing(RoutingPatch { shortcut_move_cursor: Some(enabled), ..RoutingPatch::default() }).await
    }

    /// 调整文本剪贴板最大字节上限（默认 4 MiB）。
    pub async fn set_clipboard_max_bytes(&self, max_bytes: usize) -> Result<()> {
        self.update_routing(RoutingPatch { clipboard_max_bytes: Some(max_bytes), ..RoutingPatch::default() }).await
    }

    /// 快捷键直切焦点屏幕到指定设备。
    pub async fn switch_focus_to_device(&self, device_id: DeviceId) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(DaemonCommand::SwitchFocusToDevice { device_id, reply: tx }).await?;
        rx.await.map_err(|_| anyhow!("daemon closed during switch_focus_to_device"))?
    }

    /// 按需主动拉取最新待拉取的远端文本剪贴板正文。
    pub async fn request_clipboard_fetch(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(DaemonCommand::RequestClipboardFetch { reply: tx }).await?;
        rx.await.map_err(|_| anyhow!("daemon closed during request_clipboard_fetch"))?
    }

    /// 设置本机指针在世界逻辑坐标中的当前位置（用于测试或平台初始同步）。
    pub async fn set_local_pointer_xy(&self, x: i32, y: i32) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(DaemonCommand::SetLocalPointerXy { x, y, reply: tx }).await?;
        rx.await.map_err(|_| anyhow!("daemon closed during set_local_pointer_xy"))?
    }

    /// 优雅停止后台引擎（释放所有抓取与已按下键位并落盘配置）。
    pub async fn shutdown(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send_cmd(DaemonCommand::Shutdown { reply: tx }).await?;
        rx.await.map_err(|_| anyhow!("daemon already stopped"))?
    }

    async fn send_cmd(&self, cmd: DaemonCommand) -> Result<()> {
        self.cmd_tx.send(cmd).await.map_err(|_| anyhow!("daemon runtime is not running"))
    }
}
