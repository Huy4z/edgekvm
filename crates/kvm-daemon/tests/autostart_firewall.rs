//! 一键自启、卸载清理与防火墙模板的自动化验证（纯逻辑 + 临时目录往返 + CLI 接缝）。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use kvm_daemon::autostart::{
    AUTOSTART_ARGS, AutostartOs, AutostartPaths, InstallOptions, UninstallOptions, WINDOWS_RUN_KEY, WINDOWS_RUN_VALUE,
    autostart_status, build_linux_desktop_entry, build_linux_systemd_unit, build_windows_elevated_task_xml,
    build_windows_run_value, install_autostart, uipi_boundary_explanation, uninstall_autostart,
};
use kvm_daemon::firewall::{
    FIREWALL_GUIDANCE, LINUX_FIREWALLD_TEMPLATE, LINUX_UFW_TEMPLATE, UDP_DISCOVERY_PORT, WINDOWS_FIREWALL_PS1,
    firewall_print_text, tcp_port, udp_discovery_port,
};

fn temp_root(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("edgekvm-autostart-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_state(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    for name in ["cert.pem", "key.pem", "trusted_peers.json", "daemon_state.json"] {
        fs::write(dir.join(name), b"stub").unwrap();
    }
}

#[test]
fn linux_desktop_entry_is_user_level_and_quotes_executable_path_with_spaces() {
    let exe = Path::new("/home/alice/My Apps/EdgeKVM/edgekvm");
    let desktop = build_linux_desktop_entry(exe);
    assert!(AUTOSTART_ARGS.contains(&"--no-open-ui"), "autostart must suppress browser auto-open");
    assert!(desktop.starts_with("[Desktop Entry]\n"));
    assert!(desktop.contains("Type=Application"));
    assert!(desktop.contains("Name=EdgeKVM"));
    assert!(
        desktop.contains("Exec=\"/home/alice/My Apps/EdgeKVM/edgekvm\" run --no-open-ui"),
        "Exec line must quote binary path with spaces, got:\n{desktop}"
    );
    assert!(desktop.contains("Terminal=false"));
    assert!(desktop.contains("NoDisplay=true"));
    assert!(desktop.contains("X-GNOME-Autostart-enabled=true"));
    let lower = desktop.to_ascii_lowercase();
    assert!(!lower.contains("sudo"), "user-level desktop entry must not use sudo");
    assert!(!lower.contains("root"), "user-level desktop entry must not run as root");
    assert_eq!(desktop, build_linux_desktop_entry(exe), "desktop content must be deterministic");
}

#[test]
fn linux_systemd_user_unit_is_user_level_with_valid_execstart_and_quoting() {
    let exe = Path::new("/home/alice/My Apps/EdgeKVM/edgekvm");
    let unit = build_linux_systemd_unit(exe);
    assert!(unit.contains("[Unit]\n"));
    assert!(unit.contains("[Service]\n"));
    assert!(unit.contains("[Install]\n"));
    assert!(unit.contains("WantedBy=default.target"));
    assert!(unit.contains("ExecStart=\"/home/alice/My Apps/EdgeKVM/edgekvm\" run --no-open-ui"));
    let lower = unit.to_ascii_lowercase();
    assert!(!lower.contains("user=root"));
    assert!(!lower.contains("sudo"));
    assert_eq!(unit, build_linux_systemd_unit(exe), "systemd unit content must be deterministic");
}

#[test]
fn windows_current_user_autostart_targets_hkcu_run_and_quotes_executable() {
    let exe = Path::new(r"C:\Program Files\EdgeKVM\edgekvm.exe");
    let value = build_windows_run_value(exe);
    assert_eq!(value, "\"C:\\Program Files\\EdgeKVM\\edgekvm.exe\" run --no-open-ui");
    assert_eq!(WINDOWS_RUN_KEY, r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run");
    assert_eq!(WINDOWS_RUN_VALUE, "EdgeKVM");
}

#[test]
fn windows_elevated_task_xml_requests_highest_available_and_documents_uipi_boundary() {
    let exe = Path::new(r"C:\Program Files\EdgeKVM\edgekvm.exe");
    let xml = build_windows_elevated_task_xml(exe);
    assert!(xml.contains("<Task version=\"1.2\""));
    assert!(xml.contains("<LogonTrigger>"));
    assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
    assert!(xml.contains("<Command>C:\\Program Files\\EdgeKVM\\edgekvm.exe</Command>"));
    assert!(xml.contains("<Arguments>run --no-open-ui</Arguments>"));
    assert_eq!(xml, build_windows_elevated_task_xml(exe), "task XML must be deterministic");

    let note = uipi_boundary_explanation();
    assert!(note.contains("UIPI"));
    assert!(note.contains("管理员") || note.to_ascii_lowercase().contains("administrator"));
    assert!(note.contains("--elevated"));
    assert!(note.contains("当前用户"));
}

#[test]
fn autostart_install_status_uninstall_purge_identity_removes_everything() {
    let root = temp_root("roundtrip");
    let home = root.join("home");
    let config_dir = root.join("cfg");
    write_state(&config_dir);
    let paths =
        AutostartPaths::for_os(AutostartOs::Linux, root.join("bin/My EdgeKVM/edgekvm"), &home, None, &config_dir);

    assert!(!autostart_status(&paths).unwrap().installed);
    let outcome = install_autostart(&paths, &InstallOptions::default()).unwrap();
    assert!(!outcome.elevated);
    let desktop = home.join(".config/autostart/edgekvm.desktop");
    assert_eq!(outcome.targets, vec![desktop.clone()]);
    assert!(desktop.is_file());
    assert_eq!(fs::read_to_string(&desktop).unwrap(), build_linux_desktop_entry(&root.join("bin/My EdgeKVM/edgekvm")));

    let status = autostart_status(&paths).unwrap();
    assert!(status.installed);
    assert!(!status.elevated);
    assert!(status.entries.iter().any(|entry| entry.exists && entry.path == desktop));

    let report = uninstall_autostart(&paths, &UninstallOptions { purge_identity: true }).unwrap();
    assert!(!desktop.exists(), "autostart desktop entry must be removed");
    assert!(!config_dir.exists(), "purged config dir must leave zero leftovers: {report:?}");
    for name in ["cert.pem", "key.pem", "trusted_peers.json", "daemon_state.json"] {
        assert!(!root.join("cfg").join(name).exists(), "{name} must be removed");
    }
    assert!(report.removed_autostart.iter().any(|p| p == &desktop));
    assert!(report.remaining_files.is_empty(), "no leftovers expected: {report:?}");
    assert!(!autostart_status(&paths).unwrap().installed);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn autostart_systemd_install_and_plain_uninstall_keep_identity() {
    let root = temp_root("systemd");
    let home = root.join("home");
    let config_dir = root.join("cfg");
    write_state(&config_dir);
    let paths = AutostartPaths::for_os(
        AutostartOs::Linux,
        root.join("bin/edgekvm"),
        &home,
        Some(home.join(".config")),
        &config_dir,
    );

    let outcome = install_autostart(&paths, &InstallOptions { elevated: false, systemd: true }).unwrap();
    let unit = home.join(".config/systemd/user/edgekvm.service");
    let wants_link = home.join(".config/systemd/user/default.target.wants/edgekvm.service");
    assert_eq!(outcome.targets, vec![unit.clone(), wants_link.clone()]);
    assert!(unit.is_file());
    assert!(wants_link.exists(), "systemd install must create default.target.wants enable symlink");
    let meta = fs::symlink_metadata(&wants_link).unwrap();
    #[cfg(unix)]
    {
        assert!(meta.file_type().is_symlink(), "default.target.wants entry must be a symlink");
        assert_eq!(fs::read_link(&wants_link).unwrap(), Path::new("../edgekvm.service"));
    }
    let _ = meta;

    let report = uninstall_autostart(&paths, &UninstallOptions::default()).unwrap();
    assert!(!unit.exists());
    assert!(!wants_link.exists(), "uninstall must remove systemd enable symlink");
    assert!(report.removed_autostart.contains(&unit));
    assert!(report.removed_autostart.contains(&wants_link));
    assert!(report.removed_state_files.is_empty());
    assert!(config_dir.join("cert.pem").is_file(), "plain uninstall must keep identity files");
    assert!(config_dir.join("daemon_state.json").is_file());

    let elevated_err = install_autostart(&paths, &InstallOptions { elevated: true, systemd: false })
        .expect_err("Linux --elevated must be rejected with clear guidance");
    let msg = elevated_err.to_string();
    assert!(msg.contains("Linux"), "unexpected message: {msg}");
    assert!(msg.contains("root") || msg.contains("管理员"), "unexpected message: {msg}");
    assert!(!home.join(".config/autostart/edgekvm.desktop").exists());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn firewall_templates_open_only_lan_private_network_on_tcp_and_udp_ports() {
    assert_eq!(tcp_port(), 24800);
    assert_eq!(udp_discovery_port(), 42421);
    assert_eq!(UDP_DISCOVERY_PORT, 42421);
    assert!(FIREWALL_GUIDANCE.contains("专用网络"));
    assert!(FIREWALL_GUIDANCE.contains("edgekvm firewall"));

    assert!(LINUX_UFW_TEMPLATE.contains("24800/tcp"));
    assert!(LINUX_UFW_TEMPLATE.contains("42421/udp"));
    assert!(LINUX_UFW_TEMPLATE.contains("10.0.0.0/8"));
    assert!(LINUX_UFW_TEMPLATE.contains("192.168.0.0/16"));
    assert!(LINUX_UFW_TEMPLATE.contains("172.16.0.0/12"));

    assert!(LINUX_FIREWALLD_TEMPLATE.contains("--zone=home"));
    assert!(LINUX_FIREWALLD_TEMPLATE.contains("24800/tcp"));
    assert!(LINUX_FIREWALLD_TEMPLATE.contains("42421/udp"));

    assert!(WINDOWS_FIREWALL_PS1.contains("New-NetFirewallRule"));
    assert!(WINDOWS_FIREWALL_PS1.contains("-Profile Private"));
    assert!(WINDOWS_FIREWALL_PS1.contains("-Direction Inbound"));
    assert!(WINDOWS_FIREWALL_PS1.contains("-LocalPort 24800"));
    assert!(WINDOWS_FIREWALL_PS1.contains("-LocalPort 42421"));
    for line in WINDOWS_FIREWALL_PS1.lines() {
        if line.contains("New-NetFirewallRule") {
            assert!(line.contains("-Profile Private"), "rule must stay Private-only: {line}");
            assert!(!line.contains("Public"), "rule must never open Public profile: {line}");
        }
    }

    let printed = firewall_print_text();
    assert!(printed.contains("ufw"));
    assert!(printed.contains("firewall-cmd"));
    assert!(printed.contains("New-NetFirewallRule"));
    assert!(printed.contains("-Profile Private"));
    assert!(printed.contains("24800"));
    assert!(printed.contains("42421"));
}

fn run_cli(args: &[&str], home: &Path) -> std::process::Output {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_edgekvm"));
    cmd.args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("USERPROFILE", home)
        .env_remove("RUST_LOG");
    cmd.output().expect("spawn edgekvm binary")
}

fn combined(output: &std::process::Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr))
}

#[test]
fn cli_autostart_firewall_and_uninstall_roundtrip_use_temp_home_only() {
    let root = temp_root("cli");
    let home = root.join("home");
    let config_dir = root.join("cfg");
    write_state(&config_dir);
    let cfg = config_dir.to_string_lossy().into_owned();
    let desktop = home.join(".config/autostart/edgekvm.desktop");

    let out = run_cli(&["--config-dir", &cfg, "autostart", "install"], &home);
    assert!(out.status.success(), "install failed: {}", combined(&out));
    assert!(desktop.is_file(), "CLI must create XDG autostart entry");
    let content = fs::read_to_string(&desktop).unwrap();
    assert!(content.contains(" run"));
    assert!(content.contains("Exec="));

    let out = run_cli(&["--config-dir", &cfg, "autostart", "status"], &home);
    assert!(out.status.success(), "status failed: {}", combined(&out));
    let text = combined(&out);
    assert!(text.contains("installed"), "status must report installed: {text}");
    assert!(text.contains(&desktop.display().to_string()), "status must print target path: {text}");

    let out = run_cli(&["--config-dir", &cfg, "firewall", "--print"], &home);
    assert!(out.status.success(), "firewall --print failed: {}", combined(&out));
    let text = combined(&out);
    for needle in ["ufw", "firewall-cmd", "New-NetFirewallRule", "-Profile Private", "24800", "42421"] {
        assert!(text.contains(needle), "firewall --print missing {needle:?}: {text}");
    }
    let out = run_cli(&["--config-dir", &cfg, "firewall"], &home);
    assert!(out.status.success(), "firewall failed: {}", combined(&out));
    assert!(combined(&out).contains("专用网络"));

    let out = run_cli(&["--config-dir", &cfg, "autostart", "install", "--elevated"], &home);
    assert!(!out.status.success(), "Linux --elevated must be rejected");
    let text = combined(&out);
    assert!(text.contains("Linux") && text.contains("root"), "unexpected elevated guidance: {text}");

    let out = run_cli(&["--config-dir", &cfg, "autostart", "uninstall", "--purge-identity"], &home);
    assert!(out.status.success(), "uninstall failed: {}", combined(&out));
    assert!(!desktop.exists());
    assert!(!config_dir.exists(), "purge must remove identity/config/state files with no leftovers");
    let out = run_cli(&["--config-dir", &cfg, "autostart", "status"], &home);
    assert!(combined(&out).contains("not installed"));

    // 顶层 edgekvm uninstall 同样清理自启项与本地身份文件。
    write_state(&config_dir);
    let out = run_cli(&["--config-dir", &cfg, "autostart", "install"], &home);
    assert!(out.status.success(), "reinstall failed: {}", combined(&out));
    let out = run_cli(&["--config-dir", &cfg, "uninstall"], &home);
    assert!(out.status.success(), "top-level uninstall failed: {}", combined(&out));
    assert!(!desktop.exists() && !config_dir.exists());

    let help = run_cli(&["--help"], &home);
    let help_text = combined(&help);
    assert!(!help_text.contains("\n  listen"), "legacy listen command must be removed: {help_text}");
    assert!(!help_text.contains("\n  connect"), "legacy connect command must be removed: {help_text}");
    for expected in ["run", "id", "check", "autostart", "firewall", "uninstall"] {
        assert!(help_text.contains(expected), "CLI help missing {expected}: {help_text}");
    }

    let _ = fs::remove_dir_all(&root);
}
