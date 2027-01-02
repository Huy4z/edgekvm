//! EdgeKVM 守护进程的核心逻辑。

#![forbid(unsafe_code)]

pub mod autostart;
pub mod browser;
pub mod config;
mod control_api;
mod control_auth;
mod control_routes;
mod control_server;
mod daemon_actions;
mod daemon_clipboard;
mod daemon_engine;
mod daemon_events;
mod daemon_handle;
mod daemon_pairing;
mod daemon_runtime_ops;
mod daemon_state;
mod daemon_trust;
pub mod firewall;
mod persist;
pub mod ui_assets;

pub use config::{
    DAEMON_STATE_FILE, DaemonConfig, DaemonStateFile, SavedWorkspaceLayout, TRUST_STORE_FILE,
    default_config_dir_from_env, resolve_config_dir_from_env,
};
pub use control_auth::ControlError;
pub use control_server::{ControlServer, format_control_url, report_control_server_ready};
pub use daemon_actions::PlatformBundle;
pub use daemon_engine::EdgeKvmDaemon;
pub use daemon_handle::{DaemonHandle, MAX_CLIPBOARD_MAX_BYTES, MIN_CLIPBOARD_MAX_BYTES, RoutingPatch, SwitchesPatch};
pub use daemon_state::{
    CaptureCapabilitiesSnapshot, DaemonEvent, DaemonSnapshot, LayoutConflictSummary, PairingDirection,
    PairingSessionSummary, PeerStatusSnapshot, PendingApprovalSummary, RoutingSnapshot, SharedEdgeSnapshot,
    WorkspaceSnapshot,
};
#[cfg(any(test, feature = "test-utils"))]
pub use persist::{PersistError, StatePersister, StateWriterFn};
pub use ui_assets::{ControlUiAssets, EmbeddedControlUi};
