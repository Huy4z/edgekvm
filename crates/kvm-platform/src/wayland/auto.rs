//! Linux 平台后端自动选择：Ubuntu GNOME Wayland 门户主路径，无门户时无缝回退 `evdev` 兜底。

use std::path::PathBuf;
use std::time::Duration;

use kvm_event::DeviceId;
use kvm_event::InputEvent;
use kvm_layout::DisplayGroup;
use kvm_layout::ScreenId;
use tracing::{info, warn};

use super::capture::WaylandEdgeCapture;
use super::capture_logic::WAYLAND_CAPTURE_CAPABILITIES;
use super::clipboard::WaylandClipboard;
use super::display::WaylandDisplayGroup;
use super::injector::{DEFAULT_INJECT_QUEUE_CAPACITY, WaylandInjector};
use super::portal::{
    IFACE_CLIPBOARD, IFACE_INPUT_CAPTURE, IFACE_REMOTE_DESKTOP, PORTAL_DEST, PORTAL_PATH, PortalClient,
};
use super::session::{RemoteDesktopSession, SessionConfig};
use crate::linux_fallback::{
    LinuxFallbackCapture, LinuxFallbackClipboard, LinuxFallbackDisplayGroup, LinuxFallbackInjector,
};
use crate::{
    CaptureCapabilities, CaptureEvent, ClipboardChange, DisplayGroupProvider, EdgeInputCapture, EdgePortalSegment,
    GrabMask, InputInjector, PlatformError, TextClipboard,
};

/// 会话类型探测结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxSessionType {
    Wayland,
    X11,
    Tty,
    Unknown,
}

impl LinuxSessionType {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("wayland") => Self::Wayland,
            Some("x11") => Self::X11,
            Some("tty") => Self::Tty,
            _ => Self::Unknown,
        }
    }
}

/// 自动选择所需的纯环境探测数据（可从环境变量与 D-Bus 填充）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxEnvProbe {
    pub session_type: LinuxSessionType,
    pub current_desktop: Option<String>,
    pub has_session_bus: bool,
    pub has_remote_desktop_portal: bool,
    pub has_input_capture_portal: bool,
    pub has_clipboard_portal: bool,
}

impl LinuxEnvProbe {
    pub fn from_env() -> Self {
        Self {
            session_type: LinuxSessionType::parse(std::env::var("XDG_SESSION_TYPE").ok().as_deref()),
            current_desktop: std::env::var("XDG_CURRENT_DESKTOP").ok(),
            has_session_bus: false,
            has_remote_desktop_portal: false,
            has_input_capture_portal: false,
            has_clipboard_portal: false,
        }
    }

    pub fn is_gnome_desktop(&self) -> bool {
        self.current_desktop
            .as_deref()
            .is_some_and(|desktop| desktop.split(':').any(|part| part.trim().eq_ignore_ascii_case("gnome")))
    }
}

/// 选定的 Linux 平台后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxBackendChoice {
    WaylandPortal,
    EvdevFallback,
}

/// 自动选择结果：选择、能力标志与可记录的结构化原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendDecision {
    pub choice: LinuxBackendChoice,
    pub reasons: Vec<String>,
    pub capabilities: CaptureCapabilities,
}

impl BackendDecision {
    pub fn is_wayland(&self) -> bool {
        self.choice == LinuxBackendChoice::WaylandPortal
    }

    pub fn is_fallback(&self) -> bool {
        self.choice == LinuxBackendChoice::EvdevFallback
    }
}

/// 纯逻辑后端选择：仅在 GNOME Wayland 且会话总线与三个门户接口均可用时走主路径。
pub fn select_linux_backend(probe: &LinuxEnvProbe) -> BackendDecision {
    let mut reasons = Vec::new();
    if probe.session_type != LinuxSessionType::Wayland {
        reasons.push(format!("XDG_SESSION_TYPE is not wayland (got {:?})", probe.session_type));
    }
    if !probe.is_gnome_desktop() {
        reasons.push(format!("XDG_CURRENT_DESKTOP does not identify GNOME (got {:?})", probe.current_desktop));
    }
    if !probe.has_session_bus {
        reasons.push("session D-Bus is unavailable".into());
    }
    if !probe.has_remote_desktop_portal {
        reasons.push(format!("portal interface {IFACE_REMOTE_DESKTOP} is unavailable"));
    }
    if !probe.has_input_capture_portal {
        reasons.push(format!("portal interface {IFACE_INPUT_CAPTURE} is unavailable"));
    }
    if !probe.has_clipboard_portal {
        reasons.push(format!("portal interface {IFACE_CLIPBOARD} is unavailable"));
    }
    if reasons.is_empty() {
        BackendDecision {
            choice: LinuxBackendChoice::WaylandPortal,
            reasons,
            capabilities: WAYLAND_CAPTURE_CAPABILITIES,
        }
    } else {
        BackendDecision {
            choice: LinuxBackendChoice::EvdevFallback,
            reasons,
            capabilities: LinuxFallbackCapture::CAPABILITIES,
        }
    }
}

/// 平台装配配置。
#[derive(Debug, Clone)]
pub struct LinuxPlatformConfig {
    pub device_id: DeviceId,
    pub config_dir: PathBuf,
    pub max_clipboard_bytes: usize,
}

impl LinuxPlatformConfig {
    pub fn new(device_id: DeviceId, config_dir: impl Into<PathBuf>) -> Self {
        Self {
            device_id,
            config_dir: config_dir.into(),
            max_clipboard_bytes: super::clipboard_logic::DEFAULT_MAX_CLIPBOARD_BYTES,
        }
    }

    pub fn with_max_clipboard_bytes(mut self, max_bytes: usize) -> Self {
        if max_bytes > 0 {
            self.max_clipboard_bytes = max_bytes;
        }
        self
    }

    pub fn from_env(device_id: DeviceId) -> Self {
        let dir = SessionConfig::from_env().config_dir;
        Self::new(device_id, dir)
    }

    pub fn session_config(&self) -> SessionConfig {
        let mut session = SessionConfig::new(&self.config_dir);
        session.max_clipboard_bytes = self.max_clipboard_bytes;
        session
    }
}

/// 本机屏组后端。
pub enum LinuxDisplayGroup {
    Wayland(Box<WaylandDisplayGroup>),
    Fallback(LinuxFallbackDisplayGroup),
}

impl DisplayGroupProvider for LinuxDisplayGroup {
    async fn current_display_group(&self) -> Result<DisplayGroup, PlatformError> {
        match self {
            Self::Wayland(provider) => provider.current_display_group().await,
            Self::Fallback(provider) => provider.current_display_group().await,
        }
    }

    async fn next_change(&mut self) -> Result<DisplayGroup, PlatformError> {
        match self {
            Self::Wayland(provider) => provider.next_change().await,
            Self::Fallback(provider) => provider.next_change().await,
        }
    }
}

/// 共享边捕获后端。
pub enum LinuxEdgeCapture {
    Wayland(Box<WaylandEdgeCapture>),
    Fallback(LinuxFallbackCapture),
}

impl EdgeInputCapture for LinuxEdgeCapture {
    async fn next_event(&mut self) -> Result<CaptureEvent, PlatformError> {
        match self {
            Self::Wayland(capture) => capture.next_event().await,
            Self::Fallback(capture) => capture.next_event().await,
        }
    }

    fn set_grab_mask(&mut self, mask: GrabMask) -> Result<(), PlatformError> {
        match self {
            Self::Wayland(capture) => capture.set_grab_mask(mask),
            Self::Fallback(capture) => capture.set_grab_mask(mask),
        }
    }

    fn update_edge_portals(&mut self, segments: &[EdgePortalSegment]) -> Result<(), PlatformError> {
        match self {
            Self::Wayland(capture) => capture.update_edge_portals(segments),
            Self::Fallback(capture) => capture.update_edge_portals(segments),
        }
    }

    fn release_to_local(&mut self, screen_id: &ScreenId, x: i32, y: i32) -> Result<(), PlatformError> {
        match self {
            Self::Wayland(capture) => capture.release_to_local(screen_id, x, y),
            Self::Fallback(capture) => capture.release_to_local(screen_id, x, y),
        }
    }

    fn capabilities(&self) -> CaptureCapabilities {
        match self {
            Self::Wayland(capture) => capture.capabilities(),
            Self::Fallback(capture) => capture.capabilities(),
        }
    }

    fn reset_after_escape(&mut self) {
        match self {
            Self::Wayland(capture) => capture.reset_after_escape(),
            Self::Fallback(capture) => capture.reset_after_escape(),
        }
    }
}

/// 键鼠注入后端。
pub enum LinuxInputInjector {
    Wayland(Box<WaylandInjector>),
    Fallback(LinuxFallbackInjector),
}

impl InputInjector for LinuxInputInjector {
    fn inject(&mut self, event: InputEvent) -> Result<(), PlatformError> {
        match self {
            Self::Wayland(injector) => injector.inject(event),
            Self::Fallback(injector) => injector.inject(event),
        }
    }

    fn warp_pointer(&mut self, screen_id: &ScreenId, logical_x: i32, logical_y: i32) -> Result<(), PlatformError> {
        match self {
            Self::Wayland(injector) => injector.warp_pointer(screen_id, logical_x, logical_y),
            Self::Fallback(injector) => injector.warp_pointer(screen_id, logical_x, logical_y),
        }
    }

    fn release_all(&mut self) -> Result<(), PlatformError> {
        match self {
            Self::Wayland(injector) => injector.release_all(),
            Self::Fallback(injector) => injector.release_all(),
        }
    }
}

/// 纯文本剪贴板后端。
pub enum LinuxTextClipboard {
    Wayland(Box<WaylandClipboard>),
    Fallback(LinuxFallbackClipboard),
}

impl TextClipboard for LinuxTextClipboard {
    async fn read_text(&self) -> Result<Option<String>, PlatformError> {
        match self {
            Self::Wayland(clipboard) => clipboard.read_text().await,
            Self::Fallback(clipboard) => clipboard.read_text().await,
        }
    }

    async fn write_text(&mut self, text: &str) -> Result<(), PlatformError> {
        match self {
            Self::Wayland(clipboard) => clipboard.write_text(text).await,
            Self::Fallback(clipboard) => clipboard.write_text(text).await,
        }
    }

    async fn next_change(&mut self) -> Result<ClipboardChange, PlatformError> {
        match self {
            Self::Wayland(clipboard) => clipboard.next_change().await,
            Self::Fallback(clipboard) => clipboard.next_change().await,
        }
    }

    fn set_max_bytes(&mut self, max_bytes: usize) {
        match self {
            Self::Wayland(clipboard) => clipboard.set_max_bytes(max_bytes),
            Self::Fallback(clipboard) => clipboard.set_max_bytes(max_bytes),
        }
    }

    fn max_bytes_updater(&self) -> Option<std::sync::Arc<dyn Fn(usize) + Send + Sync>> {
        match self {
            Self::Wayland(clipboard) => clipboard.max_bytes_updater(),
            Self::Fallback(clipboard) => clipboard.max_bytes_updater(),
        }
    }

    async fn shutdown(&mut self) -> Result<(), PlatformError> {
        match self {
            Self::Wayland(clipboard) => clipboard.shutdown().await,
            Self::Fallback(clipboard) => clipboard.shutdown().await,
        }
    }
}

/// 装配完成的 Linux 平台四接口集合。
pub struct LinuxPlatform {
    pub decision: BackendDecision,
    pub display: LinuxDisplayGroup,
    pub capture: LinuxEdgeCapture,
    pub injector: LinuxInputInjector,
    pub clipboard: LinuxTextClipboard,
}

/// 探测环境、优先打开 GNOME Wayland 门户主路径，失败则回退 Linux 底层兜底。
pub async fn open_linux_platform(config: LinuxPlatformConfig) -> Result<LinuxPlatform, PlatformError> {
    let probe = detect_probe().await;
    let decision = select_linux_backend(&probe);
    if decision.is_wayland() {
        match open_wayland(&config).await {
            Ok((display, capture, injector, clipboard)) => {
                info!("using Ubuntu GNOME Wayland portal backend");
                return Ok(LinuxPlatform { decision, display, capture, injector, clipboard });
            }
            Err(err) => {
                warn!(error = %err, reasons = ?decision.reasons, "Wayland portal backend failed; falling back to evdev");
                let mut fallback_decision = decision;
                fallback_decision.choice = LinuxBackendChoice::EvdevFallback;
                fallback_decision.capabilities = LinuxFallbackCapture::CAPABILITIES;
                fallback_decision.reasons.push(format!("Wayland backend initialization failed: {err}"));
                return open_fallback(&config, fallback_decision).await;
            }
        }
    }
    warn!(reasons = ?decision.reasons, "GNOME Wayland portals unavailable; using Linux evdev fallback");
    open_fallback(&config, decision).await
}

async fn open_wayland(
    config: &LinuxPlatformConfig,
) -> Result<(LinuxDisplayGroup, LinuxEdgeCapture, LinuxInputInjector, LinuxTextClipboard), PlatformError> {
    let session_config = config.session_config();
    let client = PortalClient::connect().await?;
    let display = WaylandDisplayGroup::open_with_connection(client.connection().clone(), config.device_id, 1).await?;
    let session = RemoteDesktopSession::open(&session_config).await?;
    let injector = WaylandInjector::open_with_session_and_group(
        session.clone(),
        Some(display.shared_group()),
        DEFAULT_INJECT_QUEUE_CAPACITY,
    )
    .await?;
    let clipboard = match WaylandClipboard::open(session.clone(), session_config.max_clipboard_bytes).await {
        Ok(clipboard) => LinuxTextClipboard::Wayland(Box::new(clipboard)),
        Err(err) => {
            warn!(error = %err, "portal clipboard unavailable; using stub clipboard backend");
            LinuxTextClipboard::Fallback(LinuxFallbackClipboard::open())
        }
    };
    let capture = WaylandEdgeCapture::open(client, config.device_id, session.token_store().clone()).await?;
    Ok((
        LinuxDisplayGroup::Wayland(Box::new(display)),
        LinuxEdgeCapture::Wayland(Box::new(capture)),
        LinuxInputInjector::Wayland(Box::new(injector)),
        clipboard,
    ))
}

async fn open_fallback(
    config: &LinuxPlatformConfig,
    decision: BackendDecision,
) -> Result<LinuxPlatform, PlatformError> {
    let capture = LinuxFallbackCapture::open(&[])?;
    let injector = LinuxFallbackInjector::open()?;
    Ok(LinuxPlatform {
        decision,
        display: LinuxDisplayGroup::Fallback(LinuxFallbackDisplayGroup::new(config.device_id)),
        capture: LinuxEdgeCapture::Fallback(capture),
        injector: LinuxInputInjector::Fallback(injector),
        clipboard: LinuxTextClipboard::Fallback(LinuxFallbackClipboard::open()),
    })
}

async fn detect_probe() -> LinuxEnvProbe {
    let mut probe = LinuxEnvProbe::from_env();
    let Ok(conn) = zbus::Connection::session().await else {
        return probe;
    };
    probe.has_session_bus = true;
    probe.has_remote_desktop_portal = probe_interface(&conn, IFACE_REMOTE_DESKTOP).await;
    probe.has_input_capture_portal = probe_interface(&conn, IFACE_INPUT_CAPTURE).await;
    probe.has_clipboard_portal = probe_interface(&conn, IFACE_CLIPBOARD).await;
    probe
}

async fn probe_interface(conn: &zbus::Connection, interface: &str) -> bool {
    let body = (interface, "version");
    let call = conn.call_method(Some(PORTAL_DEST), PORTAL_PATH, Some("org.freedesktop.DBus.Properties"), "Get", &body);
    matches!(tokio::time::timeout(Duration::from_secs(2), call).await, Ok(Ok(_)))
}

#[cfg(test)]
#[path = "auto_tests.rs"]
mod tests;
