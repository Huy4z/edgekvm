use std::time::{Duration, Instant};

use kvm_core::{CoreAction, FocusMode, GrabMask, PeerGroupEngine};
use kvm_event::keycode::{BTN_LEFT, KEY_A, KEY_BACKSPACE, KEY_LEFTALT, KEY_LEFTCTRL, KEY_LEFTSHIFT};
use kvm_event::{InputEvent, ScrollAxis};
use kvm_layout::{DisplayGroup, Screen};
use kvm_proto::{DeviceId, Frame, ScreenId, ScreenKind};

fn dev(id: u8) -> DeviceId {
    DeviceId([id; 32])
}

fn single_group(id: u8, screen: &str, w: i32, h: i32) -> DisplayGroup {
    let mut g = DisplayGroup::new(
        dev(id),
        ScreenId::from(screen),
        vec![Screen { id: ScreenId::from(screen), x: 0, y: 0, w, h, scale_milli: 1000, kind: ScreenKind::Single }],
    );
    g.display_rev = 1;
    g
}

fn two_device_engine(now: Instant) -> PeerGroupEngine {
    let dev_a = dev(1);
    let dev_b = dev(2);
    let mut eng = PeerGroupEngine::new(dev_a, "A", single_group(1, "a-main", 1000, 800), now);
    eng.pair_device(dev_b, "B", vec![]);
    eng.add_device_to_workspace(single_group(2, "b-main", 1000, 800), 1000, 0).unwrap();
    let _ = eng.on_peer_connected(dev_b, now);
    eng.set_local_pointer_xy(990, 400);
    eng
}

#[test]
fn click_mode_separates_pointer_and_focus_until_click() {
    let t0 = Instant::now();
    let dev_a = dev(1);
    let dev_b = dev(2);
    let mut eng = two_device_engine(t0);

    assert_eq!(eng.routing().focus_mode, FocusMode::Click);
    assert_eq!(eng.grab_mask(), GrabMask { pointer: false, keyboard: false });

    // Cross shared edge right into B without clicking.
    let acts = eng.on_local_input(InputEvent::MouseMotion { dx: 20, dy: 0 }, t0 + Duration::from_millis(10));
    assert_eq!(eng.routing().pointer_device, dev_b);
    assert_eq!(eng.routing().pointer_screen, ScreenId::from("b-main"));
    // Focus stays on A!
    assert_eq!(eng.routing().focused_device, dev_a);
    assert_eq!(eng.routing().focused_screen, ScreenId::from("a-main"));
    assert_eq!(eng.grab_mask(), GrabMask { pointer: true, keyboard: false });
    assert!(acts.iter().any(|a| matches!(a, CoreAction::SetGrab(GrabMask { pointer: true, keyboard: false }))));
    assert!(
        acts.iter().any(|a| matches!(a, CoreAction::Send { to, frame: Frame::PointerEnter { .. } } if *to == dev_b))
    );
    assert!(!acts.iter().any(|a| matches!(a, CoreAction::Send { frame: Frame::FocusAcquire { .. }, .. })));

    // Scroll routes to B (pointer screen).
    let scroll_acts = eng.on_local_input(
        InputEvent::MouseScroll { axis: ScrollAxis::Vertical, value: -3 },
        t0 + Duration::from_millis(20),
    );
    assert!(scroll_acts.iter().any(|a| matches!(
        a,
        CoreAction::Send { to, frame: Frame::Input { event: InputEvent::MouseScroll { value: -3, .. }, .. } }
        if *to == dev_b
    )));

    // Keyboard stays on local A (does NOT route to B!).
    let key_acts = eng.on_local_input(InputEvent::Key { code: KEY_A, pressed: true }, t0 + Duration::from_millis(25));
    assert!(key_acts.is_empty());
    let _ = eng.on_local_input(InputEvent::Key { code: KEY_A, pressed: false }, t0 + Duration::from_millis(26));

    // Clicking any mouse button on B immediately moves keyboard focus to B!
    let click_acts =
        eng.on_local_input(InputEvent::MouseButton { button: BTN_LEFT, pressed: true }, t0 + Duration::from_millis(30));
    assert_eq!(eng.routing().focused_device, dev_b);
    assert_eq!(eng.routing().focused_screen, ScreenId::from("b-main"));
    assert_eq!(eng.grab_mask(), GrabMask { pointer: true, keyboard: true });
    assert!(
        click_acts
            .iter()
            .any(|a| matches!(a, CoreAction::Send { to, frame: Frame::FocusAcquire { .. } } if *to == dev_b))
    );
    assert!(click_acts.iter().any(|a| matches!(a, CoreAction::SetGrab(GrabMask { pointer: true, keyboard: true }))));

    // Now keyboard events route to B!
    let kbd_b = eng.on_local_input(InputEvent::Key { code: KEY_A, pressed: true }, t0 + Duration::from_millis(40));
    assert!(kbd_b.iter().any(|a| matches!(
        a,
        CoreAction::Send { to, frame: Frame::Input { event: InputEvent::Key { code: KEY_A, pressed: true }, .. } }
        if *to == dev_b
    )));
}

#[test]
fn follow_mode_moves_pointer_and_focus_together_on_crossing() {
    let t0 = Instant::now();
    let dev_b = dev(2);
    let mut eng = two_device_engine(t0);
    let _ = eng.set_focus_mode(FocusMode::Follow, t0);

    let acts = eng.on_local_input(InputEvent::MouseMotion { dx: 20, dy: 0 }, t0 + Duration::from_millis(10));
    assert_eq!(eng.routing().pointer_device, dev_b);
    assert_eq!(eng.routing().focused_device, dev_b);
    assert_eq!(eng.grab_mask(), GrabMask { pointer: true, keyboard: true });
    assert!(
        acts.iter().any(|a| matches!(a, CoreAction::Send { to, frame: Frame::PointerEnter { .. } } if *to == dev_b))
    );
    assert!(
        acts.iter().any(|a| matches!(a, CoreAction::Send { to, frame: Frame::FocusAcquire { .. } } if *to == dev_b))
    );
}

#[test]
fn shortcut_switch_works_on_floating_device_and_respects_shortcut_move_cursor() {
    let t0 = Instant::now();
    let dev_a = dev(1);
    let dev_c = dev(3);
    let mut eng = PeerGroupEngine::new(dev_a, "A", single_group(1, "a-main", 1000, 800), t0);
    eng.pair_device(dev_c, "C", vec![]);
    // Place C floating far away -> 0 shared edges!
    eng.add_device_to_workspace(single_group(3, "c-main", 800, 600), 3000, 2000).unwrap();
    let _ = eng.on_peer_connected(dev_c, t0);
    assert!(eng.workspace().shared_edges().is_empty());

    // shortcut_move_cursor = false: switches keyboard focus ONLY, pointer stays on A!
    eng.set_shortcut_move_cursor(false);
    let acts = eng.switch_focus_to_device(dev_c, t0 + Duration::from_millis(5));
    assert_eq!(eng.routing().focused_device, dev_c);
    assert_eq!(eng.routing().pointer_device, dev_a);
    assert_eq!(eng.grab_mask(), GrabMask { pointer: false, keyboard: true });
    assert!(
        acts.iter().any(|a| matches!(a, CoreAction::Send { to, frame: Frame::FocusAcquire { .. } } if *to == dev_c))
    );
    assert!(!acts.iter().any(|a| matches!(a, CoreAction::Send { frame: Frame::PointerEnter { .. }, .. })));

    // shortcut_move_cursor = true: moves BOTH focus and pointer to target primary screen center!
    eng.set_shortcut_move_cursor(true);
    let acts2 = eng.switch_focus_to_device(dev_c, t0 + Duration::from_millis(10));
    assert_eq!(eng.routing().focused_device, dev_c);
    assert_eq!(eng.routing().pointer_device, dev_c);
    assert_eq!(eng.routing().pointer_xy, (3400, 2300));
    assert_eq!(eng.grab_mask(), GrabMask { pointer: true, keyboard: true });
    assert!(
        acts2.iter().any(|a| matches!(a, CoreAction::Send { to, frame: Frame::PointerEnter { .. } } if *to == dev_c))
    );
}

#[test]
fn focus_lock_and_edge_buffer_control_shared_edge_crossing() {
    let t0 = Instant::now();
    let dev_a = dev(1);
    let dev_b = dev(2);
    let mut eng = two_device_engine(t0);

    // Focus lock blocks crossing completely.
    eng.set_focus_locked(true);
    let acts = eng.on_local_input(InputEvent::MouseMotion { dx: 100, dy: 0 }, t0 + Duration::from_millis(5));
    assert_eq!(eng.routing().pointer_device, dev_a);
    assert!(acts.is_empty());
    eng.set_focus_locked(false);

    // Edge buffer requires accumulating >= threshold (14px) against same edge.
    eng.set_edge_buffer(true);
    eng.set_edge_buffer_threshold(14);
    eng.set_local_pointer_xy(995, 400);

    // Push past edge by 6 (995 + 11 = 1006 -> past = 6 < 14): blocked!
    let _ = eng.on_local_input(InputEvent::MouseMotion { dx: 11, dy: 0 }, t0 + Duration::from_millis(10));
    assert_eq!(eng.routing().pointer_device, dev_a);
    assert_eq!(eng.routing().edge_buffer_progress, 6);

    // Moving away resets accumulated progress!
    let _ = eng.on_local_input(InputEvent::MouseMotion { dx: -5, dy: 0 }, t0 + Duration::from_millis(12));
    assert_eq!(eng.routing().edge_buffer_progress, 0);

    // Push past edge by 8, then by 6 -> total 14 >= 14 -> crosses!
    let _ = eng.on_local_input(InputEvent::MouseMotion { dx: 13, dy: 0 }, t0 + Duration::from_millis(15));
    assert_eq!(eng.routing().pointer_device, dev_a);
    assert_eq!(eng.routing().edge_buffer_progress, 8);
    let cross_acts = eng.on_local_input(InputEvent::MouseMotion { dx: 6, dy: 0 }, t0 + Duration::from_millis(20));
    assert_eq!(eng.routing().pointer_device, dev_b);
    assert!(
        cross_acts
            .iter()
            .any(|a| matches!(a, CoreAction::Send { to, frame: Frame::PointerEnter { .. } } if *to == dev_b))
    );
}

#[test]
fn channel_crossing_gating_isolates_mouse_buttons_from_keyboard_keys() {
    let t0 = Instant::now();
    let dev_a = dev(1);
    let dev_b = dev(2);
    let mut eng = two_device_engine(t0);

    // Hold a mouse button -> pointer crossing is blocked!
    let _ = eng.on_local_input(InputEvent::MouseButton { button: BTN_LEFT, pressed: true }, t0);
    let _ = eng.on_local_input(InputEvent::MouseMotion { dx: 30, dy: 0 }, t0 + Duration::from_millis(5));
    assert_eq!(eng.routing().pointer_device, dev_a);

    // Release mouse button, hold a keyboard key (Shift) -> pointer crossing MUST succeed immediately!
    let _ = eng
        .on_local_input(InputEvent::MouseButton { button: BTN_LEFT, pressed: false }, t0 + Duration::from_millis(10));
    let _ = eng.on_local_input(InputEvent::Key { code: KEY_LEFTSHIFT, pressed: true }, t0 + Duration::from_millis(12));
    let _ = eng.on_local_input(InputEvent::MouseMotion { dx: 30, dy: 0 }, t0 + Duration::from_millis(15));
    assert_eq!(eng.routing().pointer_device, dev_b);

    // While Shift is still held, clicking on B defers keyboard focus switch until Shift is released!
    let _ =
        eng.on_local_input(InputEvent::MouseButton { button: BTN_LEFT, pressed: true }, t0 + Duration::from_millis(20));
    assert_eq!(eng.routing().focused_device, dev_a);
    let rel_acts =
        eng.on_local_input(InputEvent::Key { code: KEY_LEFTSHIFT, pressed: false }, t0 + Duration::from_millis(25));
    assert_eq!(eng.routing().focused_device, dev_b);
    assert!(
        rel_acts
            .iter()
            .any(|a| matches!(a, CoreAction::Send { to, frame: Frame::FocusAcquire { .. } } if *to == dev_b))
    );
}

#[test]
fn escape_hotkey_immediately_returns_control_ungrabs_and_releases_keys() {
    let t0 = Instant::now();
    let dev_a = dev(1);
    let dev_b = dev(2);
    let mut eng = two_device_engine(t0);
    let _ = eng.set_focus_mode(FocusMode::Follow, t0);

    // Cross into B and press KEY_A + BTN_LEFT on B.
    let _ = eng.on_local_input(InputEvent::MouseMotion { dx: 25, dy: 0 }, t0 + Duration::from_millis(10));
    let _ = eng.on_local_input(InputEvent::Key { code: KEY_A, pressed: true }, t0 + Duration::from_millis(15));
    let _ =
        eng.on_local_input(InputEvent::MouseButton { button: BTN_LEFT, pressed: true }, t0 + Duration::from_millis(16));
    assert_eq!(eng.routing().pointer_device, dev_b);
    assert_eq!(eng.routing().focused_device, dev_b);

    // Press non-disableable escape hotkey: LeftCtrl + LeftAlt + Backspace.
    let _ = eng.on_local_input(InputEvent::Key { code: KEY_LEFTCTRL, pressed: true }, t0 + Duration::from_millis(20));
    let _ = eng.on_local_input(InputEvent::Key { code: KEY_LEFTALT, pressed: true }, t0 + Duration::from_millis(21));
    let esc_acts =
        eng.on_local_input(InputEvent::Key { code: KEY_BACKSPACE, pressed: true }, t0 + Duration::from_millis(22));

    assert_eq!(eng.routing().pointer_device, dev_a);
    assert_eq!(eng.routing().focused_device, dev_a);
    assert_eq!(eng.grab_mask(), GrabMask { pointer: false, keyboard: false });
    assert!(eng.outbound_key_guard().is_empty());
    assert!(eng.inbound_key_guard().is_empty());
    assert!(esc_acts.iter().any(|a| matches!(a, CoreAction::SetGrab(GrabMask { pointer: false, keyboard: false }))));
    assert!(
        esc_acts
            .iter()
            .any(|a| matches!(a, CoreAction::Send { to, frame: Frame::PointerLeave { .. } } if *to == dev_b))
    );
    assert!(
        esc_acts
            .iter()
            .any(|a| matches!(a, CoreAction::Send { to, frame: Frame::FocusRelease { .. } } if *to == dev_b))
    );
    assert!(esc_acts.iter().any(|a| matches!(
        a,
        CoreAction::Send { to, frame: Frame::Input { event: InputEvent::Key { code: KEY_A, pressed: false }, .. } }
        if *to == dev_b
    )));
    assert!(esc_acts.iter().any(|a| matches!(
        a,
        CoreAction::Send {
            to,
            frame: Frame::Input { event: InputEvent::MouseButton { button: BTN_LEFT, pressed: false }, .. }
        }
        if *to == dev_b
    )));
}
