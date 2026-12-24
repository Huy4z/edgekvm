//! EdgeKVM 守护进程的核心逻辑。

pub mod backends;
pub mod browser;
pub mod config;
pub mod control_api;
pub mod control_auth;
pub mod control_routes;
pub mod control_server;
mod daemon_actions;
pub mod daemon_clipboard;
pub mod daemon_engine;
mod daemon_events;
pub mod daemon_handle;
pub mod daemon_pairing;
pub mod daemon_state;
pub mod guard;
pub mod runtime;
pub mod session;
pub mod ui_assets;

pub use config::{DAEMON_STATE_FILE, DaemonConfig, DaemonStateFile, SavedWorkspaceLayout, TRUST_STORE_FILE};
pub use control_auth::ControlError;
pub use control_server::ControlServer;
pub use daemon_engine::{EdgeKvmDaemon, PlatformBundle};
pub use daemon_handle::DaemonHandle;
pub use daemon_state::{
    DaemonEvent, DaemonSnapshot, LayoutConflictSummary, PairingDirection, PairingSessionSummary, PeerStatusSnapshot,
    PendingApprovalSummary, RoutingSnapshot, SharedEdgeSnapshot, WorkspaceSnapshot,
};
pub use ui_assets::{ControlUiAssets, EmbeddedControlUi};
