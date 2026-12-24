use kvm_core::{KeyGuard, LocalHeldState, LocalSwitches};
use kvm_event::InputEvent;
use kvm_event::keycode::{BTN_LEFT, BTN_RIGHT, KEY_A, KEY_BACKSPACE, KEY_LEFTALT, KEY_LEFTCTRL};
use kvm_proto::{ControlChannel, DeviceId};

fn dev(id: u8) -> DeviceId {
    DeviceId([id; 32])
}

#[test]
fn local_switches_have_spec_defaults_and_gates() {
    let mut sw = LocalSwitches::default();
    assert!(sw.allow_discovery_and_pairing);
    assert!(!sw.pause_local_sharing);
    assert!(sw.allow_incoming_control);
    assert!(sw.allow_clipboard_sync);
    assert!(sw.allow_peer_introduced_join);

    assert!(sw.can_discover_or_pair());
    assert!(sw.can_share_outbound());
    assert!(sw.can_accept_incoming_control());
    assert!(sw.can_sync_clipboard());
    assert!(sw.auto_trust_peer_introduced());

    // Pausing local sharing cuts outbound, inbound, and clipboard, without changing stored flags.
    sw.pause_local_sharing = true;
    assert!(!sw.can_share_outbound());
    assert!(!sw.can_accept_incoming_control());
    assert!(!sw.can_sync_clipboard());
    // Discovery/pairing switch is independent of pause_local_sharing.
    assert!(sw.can_discover_or_pair());

    sw.pause_local_sharing = false;
    sw.allow_incoming_control = false;
    assert!(sw.can_share_outbound());
    assert!(!sw.can_accept_incoming_control());

    sw.allow_discovery_and_pairing = false;
    assert!(!sw.can_discover_or_pair());
    assert!(sw.can_share_outbound());

    sw.allow_peer_introduced_join = false;
    assert!(!sw.auto_trust_peer_introduced());
}

#[test]
fn key_guard_isolates_by_source_device_and_channel() {
    let mut guard = KeyGuard::new();
    let peer_b = dev(2);
    let peer_c = dev(3);

    assert!(guard.track(peer_b, ControlChannel::Keyboard, &InputEvent::Key { code: KEY_A, pressed: true }));
    assert!(guard.track(peer_b, ControlChannel::Pointer, &InputEvent::MouseButton { button: BTN_LEFT, pressed: true }));
    assert!(guard.track(peer_c, ControlChannel::Keyboard, &InputEvent::Key { code: KEY_LEFTCTRL, pressed: true }));
    assert!(guard.track(
        peer_c,
        ControlChannel::Pointer,
        &InputEvent::MouseButton { button: BTN_RIGHT, pressed: true }
    ));

    // Stray release for an untracked key returns false.
    assert!(!guard.track(peer_b, ControlChannel::Keyboard, &InputEvent::Key { code: KEY_LEFTALT, pressed: false }));

    // Releasing only peer B's keyboard leaves peer B's pointer and all of peer C untouched.
    let rel_b_kbd = guard.release_channel(peer_b, ControlChannel::Keyboard);
    assert_eq!(rel_b_kbd, vec![InputEvent::Key { code: KEY_A, pressed: false }]);
    assert!(!guard.has_pressed(peer_b, ControlChannel::Keyboard));
    assert!(guard.has_pressed(peer_b, ControlChannel::Pointer));
    assert!(guard.has_pressed(peer_c, ControlChannel::Keyboard));
    assert!(guard.has_pressed(peer_c, ControlChannel::Pointer));

    // Releasing all of peer B releases only peer B's remaining pointer button.
    let rel_b = guard.release_source(peer_b);
    assert_eq!(rel_b, vec![(ControlChannel::Pointer, InputEvent::MouseButton { button: BTN_LEFT, pressed: false })]);
    assert!(!guard.has_any_for_source(peer_b));
    assert_eq!(guard.len(), 2);

    // Peer C's keys and buttons are still intact.
    let rel_all = guard.release_all();
    assert_eq!(rel_all.len(), 2);
    assert!(guard.is_empty());
}

#[test]
fn local_held_state_separates_keys_from_buttons_and_detects_escape_hotkey() {
    let mut held = LocalHeldState::new();
    assert!(!held.has_held_keys());
    assert!(!held.has_held_buttons());

    assert!(!held.observe(&InputEvent::Key { code: KEY_LEFTCTRL, pressed: true }));
    assert!(held.has_held_keys());
    assert!(!held.has_held_buttons());

    assert!(!held.observe(&InputEvent::MouseButton { button: BTN_LEFT, pressed: true }));
    assert!(held.has_held_buttons());

    assert!(!held.observe(&InputEvent::Key { code: KEY_LEFTALT, pressed: true }));
    // Pressing Backspace while LeftCtrl + LeftAlt are held triggers escape hotkey once!
    assert!(held.observe(&InputEvent::Key { code: KEY_BACKSPACE, pressed: true }));
    // Repeat press of Backspace while already held does not double-trigger.
    assert!(!held.observe(&InputEvent::Key { code: KEY_BACKSPACE, pressed: true }));

    // Releasing mouse button leaves keyboard keys still held.
    assert!(!held.observe(&InputEvent::MouseButton { button: BTN_LEFT, pressed: false }));
    assert!(!held.has_held_buttons());
    assert!(held.has_held_keys());
}
