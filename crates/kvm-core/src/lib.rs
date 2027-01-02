//! 信任设备群状态机与正交输入路由（纯逻辑，零 IO）。
//!
//! 覆盖多设备抢占、按来源隔离的防卡键守卫、全局排布同步、成员撤销墓碑与
//! 文本剪贴板按需拉取状态，全部逻辑可脱离真实键鼠与网络直接单测。

#![forbid(unsafe_code)]

pub mod actions;
pub mod clipboard;
pub mod engine;
mod engine_control;
mod engine_message;
mod engine_sync;
pub mod key_guard;
pub mod layout_sync;
pub mod membership;
pub mod message;
pub mod peer_group;
pub mod routing;
pub mod switches;

pub use actions::{CoreAction, GrabMask, PeerDisconnectReason};
pub use clipboard::{
    ClipboardError, ClipboardOfferMeta, ClipboardState, DEFAULT_CLIPBOARD_MAX_BYTES, DEFAULT_RECENT_FINGERPRINTS,
    LocalClipboardOutcome, RemoteOfferOutcome, sha256_text,
};
pub use engine::PeerGroupEngine;
pub use key_guard::{ESCAPE_HOTKEY_KEYS, KeyGuard, LocalHeldState, channel_for_event, channel_for_press_kind};
pub use layout_sync::{
    DigestOutcome, DisplayGroupOutcome, LayoutConflictNotice, LayoutSync, LayoutSyncOutcome, compute_layout_digest,
};
pub use membership::{MembershipState, MembershipSyncOutcome};
pub use message::{
    ClipboardRejectReason, ControlChannel, GroupMember, PEER_PROTOCOL_VERSION, PeerMessage, RevokeReason,
};
pub use peer_group::{HEARTBEAT_TIMEOUT, PING_INTERVAL, PeerConnectionState, TrustedPeerGroup};
pub use routing::{DEFAULT_EDGE_BUFFER_THRESHOLD, EntryLanding, FocusMode, MotionStep, RoutingState};
pub use switches::LocalSwitches;

#[cfg(test)]
mod tests {
    use kvm_event::DeviceId;
    use kvm_layout::ScreenId;

    use super::*;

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
        let group = TrustedPeerGroup::new(1, DeviceId([9; 32]));
        assert_eq!(group.layout.rev, 1);
        assert!(group.members.is_empty());
    }
}
