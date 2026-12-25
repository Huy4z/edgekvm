use super::*;

fn gnome_wayland_probe() -> LinuxEnvProbe {
    LinuxEnvProbe {
        session_type: LinuxSessionType::Wayland,
        current_desktop: Some("ubuntu:GNOME".into()),
        has_session_bus: true,
        has_remote_desktop_portal: true,
        has_input_capture_portal: true,
        has_clipboard_portal: true,
    }
}

#[test]
fn gnome_wayland_with_all_portals_selects_wayland_primary() {
    let decision = select_linux_backend(&gnome_wayland_probe());
    assert_eq!(decision.choice, LinuxBackendChoice::WaylandPortal);
    assert!(decision.is_wayland());
    assert!(!decision.is_fallback());
    assert!(decision.reasons.is_empty());
    assert_eq!(
        decision.capabilities,
        CaptureCapabilities { independent_pointer_keyboard_grab: false, edge_portal_capture: true }
    );
}

#[test]
fn x11_and_tty_fall_back_with_structured_reasons() {
    for session_type in [LinuxSessionType::X11, LinuxSessionType::Tty, LinuxSessionType::Unknown] {
        let mut probe = gnome_wayland_probe();
        probe.session_type = session_type;
        let decision = select_linux_backend(&probe);
        assert_eq!(decision.choice, LinuxBackendChoice::EvdevFallback);
        assert!(decision.is_fallback());
        assert!(decision.reasons.iter().any(|reason| reason.contains("wayland")));
        assert_eq!(decision.capabilities, LinuxFallbackCapture::CAPABILITIES);
    }
    assert_eq!(LinuxSessionType::parse(Some("wayland")), LinuxSessionType::Wayland);
    assert_eq!(LinuxSessionType::parse(Some("X11")), LinuxSessionType::X11);
    assert_eq!(LinuxSessionType::parse(Some("tty")), LinuxSessionType::Tty);
    assert_eq!(LinuxSessionType::parse(None), LinuxSessionType::Unknown);
}

#[test]
fn non_gnome_wayland_falls_back() {
    let mut probe = gnome_wayland_probe();
    probe.current_desktop = Some("sway".into());
    let decision = select_linux_backend(&probe);
    assert!(decision.is_fallback());
    assert!(decision.reasons.iter().any(|r| r.contains("GNOME")));
}

#[test]
fn missing_bus_or_any_portal_interface_falls_back() {
    let mut no_bus = gnome_wayland_probe();
    no_bus.has_session_bus = false;
    assert!(select_linux_backend(&no_bus).is_fallback());

    for field in ["rd", "ic", "clip"] {
        let mut probe = gnome_wayland_probe();
        match field {
            "rd" => probe.has_remote_desktop_portal = false,
            "ic" => probe.has_input_capture_portal = false,
            _ => probe.has_clipboard_portal = false,
        }
        let decision = select_linux_backend(&probe);
        assert!(decision.is_fallback());
        assert!(!decision.reasons.is_empty());
    }
}

#[test]
fn gnome_desktop_matching_handles_colon_separated_desktops() {
    let mut probe = LinuxEnvProbe::from_env();
    probe.current_desktop = Some("ubuntu:GNOME".into());
    assert!(probe.is_gnome_desktop());
    probe.current_desktop = Some("gnome".into());
    assert!(probe.is_gnome_desktop());
    probe.current_desktop = Some("KDE".into());
    assert!(!probe.is_gnome_desktop());
    probe.current_desktop = None;
    assert!(!probe.is_gnome_desktop());
}
