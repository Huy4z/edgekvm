//! 信任设备群状态机与正交输入路由（纯逻辑，零 IO）。
//!
//! 当前阶段先固定核心路由状态的数据契约；多设备抢占、按来源防卡键与
//! 文本剪贴板通知状态会在后续迭代中补齐，并通过纯逻辑单测验证。

pub mod actions;
pub mod clipboard;
pub mod engine;
mod engine_control;
mod engine_frame;
mod engine_sync;
pub mod key_guard;
pub mod layout_sync;
pub mod membership;
pub mod peer_group;
pub mod routing;
pub mod switches;

pub use actions::{CoreAction, GrabMask, PeerDisconnectReason};
pub use clipboard::{
    ClipboardError, ClipboardOfferMeta, ClipboardState, DEFAULT_RECENT_FINGERPRINTS, LocalClipboardOutcome,
    RemoteOfferOutcome, sha256_text,
};
pub use engine::PeerGroupEngine;
pub use key_guard::{ESCAPE_HOTKEY_KEYS, KeyGuard, LocalHeldState, channel_for_event, channel_for_press_kind};
pub use layout_sync::{
    DigestOutcome, DisplayGroupOutcome, LayoutConflictNotice, LayoutSync, LayoutSyncOutcome, compute_layout_digest,
};
pub use membership::{MembershipState, MembershipSyncOutcome};
pub use peer_group::{HEARTBEAT_TIMEOUT, PING_INTERVAL, PeerConnectionState, TrustedPeerGroup};
pub use routing::{DEFAULT_EDGE_BUFFER_THRESHOLD, EntryLanding, FocusMode, MotionStep, RoutingState};
pub use switches::LocalSwitches;

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_proto::ScreenId;

    #[test]
    fn routing_state_separates_pointer_and_focused_screen() {
        let mut state = RoutingState::new(ScreenId::from("main"));
        assert_eq!(state.pointer_screen, ScreenId::from("main"));
        assert_eq!(state.focused_screen, ScreenId::from("main"));
        assert_eq!(state.focus_mode, FocusMode::Click);
        assert!(!state.focus_locked);

        state.focused_screen = ScreenId::from("side");
        assert_ne!(state.pointer_screen, state.focused_screen);
    }

    #[test]
    fn trusted_peer_group_starts_with_empty_layout() {
        let group = TrustedPeerGroup::new(1, kvm_proto::DeviceId([9; 32]));
        assert_eq!(group.layout.rev, 1);
        assert!(group.members.is_empty());
    }
}
