//! `edgekvm` 命令行子命令实现：身份、环境自检、后台引擎、自启、防火墙、卸载与基准测试。

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use kvm_daemon::autostart::{
    AutostartOs, AutostartPaths, InstallOptions, UninstallOptions, autostart_status, install_autostart,
    uipi_boundary_explanation, uninstall_autostart,
};
use kvm_daemon::{ControlServer, DaemonConfig, EdgeKvmDaemon, PlatformBundle};
use kvm_proto::Frame;
use kvm_transport::{
    AcceptedTransport, Identity, PeerLink, PeerLinkConfig, TcpTlsBackend, TransportBackend, TransportContext,
    TrustedSet,
};
use std::sync::Arc;
use tokio::sync::watch;
use tracing::info;

pub const DEFAULT_BIND: &str = "0.0.0.0:24800";
pub const DEFAULT_CONTROL_BIND: &str = "127.0.0.1:24801";

pub fn default_config_dir() -> Result<PathBuf> {
    kvm_daemon::config::default_config_dir_from_env()
}

pub fn cmd_id(config_dir: &Path) -> Result<()> {
    let id = Identity::load_or_generate(config_dir)?;
    println!("Config dir : {}", config_dir.display());
    println!("Fingerprint: {}", id.fingerprint);
    println!();
    println!("本机在信任设备群中以该证书指纹作为唯一身份，无需手动填写对端指纹。");
    println!("请通过 `edgekvm run` 打开控制界面，并用 6 位配对码添加新设备。");
    Ok(())
}

pub fn cmd_check() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let chk = kvm_platform::linux_fallback::check_environment();
        println!(
            "/dev/uinput : {}",
            if chk.uinput_ok {
                "OK (read/write)".to_string()
            } else {
                format!("DENIED ({})", chk.uinput_error.as_deref().unwrap_or("unknown"))
            }
        );
        println!(
            "/dev/input  : {} event nodes found, {} permission denied, {} usable keyboard/mouse",
            chk.event_nodes_total,
            chk.event_nodes_denied,
            chk.devices.len()
        );
        for d in &chk.devices {
            let kind = match (d.is_keyboard, d.is_mouse) {
                (true, true) => "kbd+mouse",
                (true, false) => "keyboard ",
                (false, true) => "mouse    ",
                (false, false) => "other    ",
            };
            println!("  [{kind}] {:<18} {}", d.path.display(), d.name);
        }
        if chk.event_nodes_denied > 0 {
            println!();
            println!("To capture physical keyboard/mouse without sudo:");
            println!("  sudo usermod -aG input $USER");
            println!("  # then re-login (or run `newgrp input` in this shell)");
        }
        if !chk.uinput_ok {
            println!();
            println!("To allow virtual device injection without sudo, add a udev rule:");
            println!(
                r#"  echo 'KERNEL=="uinput", GROUP="input", MODE="0660"' | sudo tee /etc/udev/rules.d/99-edgekvm-uinput.rules"#
            );
            println!("  sudo udevadm control --reload-rules && sudo udevadm trigger /dev/uinput");
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        bail!("环境自检目前仅在 Linux 上实现；Windows 常规使用无需额外设备权限。")
    }
}

fn autostart_paths(config_dir: &Path) -> Result<AutostartPaths> {
    let executable = std::env::current_exe().context("resolve current edgekvm executable path")?;
    AutostartPaths::from_env(config_dir, executable)
}

pub fn cmd_autostart_install(config_dir: &Path, elevated: bool, systemd: bool) -> Result<()> {
    let paths = autostart_paths(config_dir)?;
    let outcome = install_autostart(&paths, &InstallOptions { elevated, systemd })?;
    println!("{}", outcome.message);
    for target in &outcome.targets {
        println!("Target: {}", target.display());
    }
    Ok(())
}

pub fn cmd_autostart_status(config_dir: &Path) -> Result<()> {
    let paths = autostart_paths(config_dir)?;
    let status = autostart_status(&paths)?;
    println!("Autostart: {}", if status.installed { "installed" } else { "not installed" });
    if status.os == AutostartOs::Windows {
        println!("Elevated : {}", if status.elevated { "yes" } else { "no" });
        println!("Note     : {}", uipi_boundary_explanation());
    }
    for entry in &status.entries {
        println!(
            "  {:<22} {} ({})",
            entry.label,
            entry.path.display(),
            if entry.exists { "present" } else { "absent" }
        );
    }
    Ok(())
}

pub fn cmd_autostart_uninstall(config_dir: &Path, purge_identity: bool) -> Result<()> {
    let paths = autostart_paths(config_dir)?;
    let report = uninstall_autostart(&paths, &UninstallOptions { purge_identity })?;
    if report.removed_autostart.is_empty() {
        println!("Autostart: not installed (nothing to remove)");
    }
    for path in &report.removed_autostart {
        println!("Removed autostart: {}", path.display());
    }
    if purge_identity {
        for path in &report.removed_state_files {
            println!("Removed local file: {}", path.display());
        }
        if report.removed_config_dir {
            println!("Removed empty config dir: {}", paths.config_dir.display());
        }
        if report.remaining_files.is_empty() {
            println!("Local identity/config/state cleanup complete.");
        } else {
            println!("Kept unmanaged files in config dir:");
            for path in &report.remaining_files {
                println!("  {}", path.display());
            }
        }
    }
    Ok(())
}

pub fn cmd_uninstall(config_dir: &Path) -> Result<()> {
    cmd_autostart_uninstall(config_dir, true)
}

pub fn cmd_firewall(print: bool) -> Result<()> {
    if print {
        print!("{}", kvm_daemon::firewall::firewall_print_text());
    } else {
        let target = if cfg!(target_os = "windows") { "windows" } else { "linux" };
        print!("{}", kvm_daemon::firewall::firewall_summary_for(target));
    }
    Ok(())
}

fn spawn_shutdown_signal() -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        let ctrl_c = tokio::signal::ctrl_c();
        #[cfg(unix)]
        {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut term) => {
                    tokio::select! {
                        _ = ctrl_c => {}
                        _ = term.recv() => {}
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "failed to register SIGTERM handler; falling back to Ctrl+C");
                    let _ = ctrl_c.await;
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = ctrl_c.await;
        }
        info!("received termination signal");
        let _ = tx.send(true);
    });
    rx
}

pub async fn cmd_run(
    config_dir: &Path,
    bind: &str,
    control_bind: &str,
    name: Option<String>,
    open_ui: bool,
) -> Result<()> {
    let display_name = name
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.trim().is_empty()))
        .or_else(|| std::env::var("COMPUTERNAME").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| "EdgeKVM-Device".to_string());
    let mut cfg = DaemonConfig::new(config_dir, display_name);
    cfg.bind_addr = bind.to_string();

    #[cfg(target_os = "windows")]
    let initial_clipboard_max = kvm_daemon::DaemonStateFile::load_or_default(&cfg.state_path(), &cfg.display_name)
        .map(|state| state.clipboard_max_bytes)
        .unwrap_or(cfg.clipboard_max_bytes);

    #[cfg(target_os = "linux")]
    let platform = {
        let id = Identity::load_or_generate(config_dir)?;
        let initial_clipboard_max = kvm_daemon::DaemonStateFile::load_or_default(&cfg.state_path(), &cfg.display_name)
            .map(|state| state.clipboard_max_bytes)
            .unwrap_or(cfg.clipboard_max_bytes);
        let config = kvm_platform::wayland::auto::LinuxPlatformConfig::new(id.fingerprint.device_id(), config_dir)
            .with_max_clipboard_bytes(initial_clipboard_max);
        let platform = kvm_platform::wayland::auto::open_linux_platform(config).await.map_err(|err| {
            anyhow::anyhow!("failed to open Linux platform backend (Wayland portal or evdev fallback): {err}")
        })?;
        info!(
            backend = ?platform.decision.choice,
            reasons = ?platform.decision.reasons,
            "Linux platform backend ready"
        );
        PlatformBundle {
            display: platform.display,
            capture: platform.capture,
            injector: platform.injector,
            clipboard: platform.clipboard,
        }
    };
    #[cfg(target_os = "windows")]
    let platform = {
        use kvm_platform::TextClipboard;
        use kvm_platform::windows::{
            WindowsDisplayGroupProvider, WindowsEdgeCapture, WindowsInputInjector, WindowsTextClipboard,
        };
        let display = WindowsDisplayGroupProvider::open()?;
        let capture = WindowsEdgeCapture::open()?;
        let injector = WindowsInputInjector::open()?;
        let mut clipboard = WindowsTextClipboard::open()?;
        // 启动时先把持久化配置中的剪贴板上限同步到平台剪贴板（运行时变更由内核 `UpdateRouting` 同步）。
        clipboard.set_max_bytes(initial_clipboard_max);
        info!("Windows platform backend ready");
        PlatformBundle { display, capture, injector, clipboard }
    };
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    let platform = {
        use kvm_platform::{NullCapture, NullClipboard, NullDisplayGroup, NullInjector};
        PlatformBundle {
            display: NullDisplayGroup,
            capture: NullCapture,
            injector: NullInjector,
            clipboard: NullClipboard,
        }
    };

    let (handle, task) = EdgeKvmDaemon::start_udp(cfg, platform).await?;
    let control = match ControlServer::start(handle.clone(), control_bind).await {
        Ok(control) => control,
        Err(err) => {
            let _ = handle.shutdown().await;
            let _ = task.await;
            return Err(err.into());
        }
    };
    let mut shutdown = spawn_shutdown_signal();
    let control_url = control.control_url();
    let mut stderr = std::io::stderr();
    let is_tty = stderr.is_terminal();
    let tty_out = is_tty.then_some(&mut stderr as &mut dyn std::io::Write);
    kvm_daemon::report_control_server_ready(handle.listen_addr(), control.local_addr(), &control_url, tty_out);
    if open_ui {
        kvm_daemon::browser::open_control_url(&control_url);
    }
    let _ = shutdown.changed().await;
    let _ = handle.shutdown().await;
    control.shutdown().await;
    task.await??;
    Ok(())
}

pub async fn cmd_bench(count: usize) -> Result<()> {
    if count == 0 {
        bail!("--count must be >= 1");
    }
    let server_id = Identity::generate()?;
    let client_id = Identity::generate()?;
    let server_dev = server_id.fingerprint.device_id();
    let client_dev = client_id.fingerprint.device_id();
    let server_trusted = TrustedSet::from_device_ids([client_dev]);
    let client_trusted = TrustedSet::from_device_ids([server_dev]);

    // 复用生产单端口 mTLS 后端：角色分流、ROLE_ACK 与握手并发上限与实际运行时一致。
    let backend = TcpTlsBackend::new();
    let listener = backend
        .bind(
            "127.0.0.1:0".parse()?,
            TransportContext {
                identity: Arc::new(server_id),
                trusted: server_trusted,
                handshake_timeout: Duration::from_secs(5),
            },
        )
        .await?;
    let addr = listener.local_addr()?;
    let server_task = tokio::spawn(async move {
        let accepted = listener.accept().await?;
        let AcceptedTransport::Fast { peer_id, stream, .. } = accepted else {
            bail!("bench listener unexpectedly accepted a non-fast role");
        };
        let mut link = PeerLink::spawn(
            stream,
            peer_id,
            addr,
            PeerLinkConfig { send_queue: 4096, recv_queue: 4096, ..Default::default() },
        );
        while let Some(frame) = link.recv().await {
            if let Frame::Ping { nonce } = frame {
                let _ = link.try_send(Frame::Pong { nonce });
            }
        }
        Ok::<_, anyhow::Error>(())
    });

    let client_stream = backend
        .dial_fast(
            addr,
            server_dev,
            TransportContext {
                identity: Arc::new(client_id),
                trusted: client_trusted,
                handshake_timeout: Duration::from_secs(5),
            },
        )
        .await?;
    let client_link = PeerLink::spawn(
        client_stream,
        server_dev,
        addr,
        PeerLinkConfig { send_queue: 4096, recv_queue: 4096, ..Default::default() },
    );
    let (tx, mut rx) = client_link.split();
    for n in 0..10u64 {
        tx.try_send(Frame::Ping { nonce: n }).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let _ = rx.recv().await;
    }
    let mut rtts_us = Vec::with_capacity(count);
    for n in 0..count as u64 {
        let t0 = Instant::now();
        tx.try_send(Frame::Ping { nonce: n }).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        match rx.recv().await {
            Some(Frame::Pong { nonce }) if nonce == n => rtts_us.push(t0.elapsed().as_micros() as u64),
            other => bail!("unexpected bench response: {other:?}"),
        }
    }
    drop(tx);
    let _ = server_task.await;

    rtts_us.sort_unstable();
    let pct = |p: usize| rtts_us[((rtts_us.len() - 1) * p) / 100];
    let avg: f64 = rtts_us.iter().sum::<u64>() as f64 / rtts_us.len() as f64;
    println!("Loopback mTLS TCP (TCP_NODELAY) Ping-Pong RTT ({count} samples):");
    println!("  min : {:>6} us", rtts_us[0]);
    println!("  P50 : {:>6} us ({:.3} ms)", pct(50), pct(50) as f64 / 1000.0);
    println!("  P95 : {:>6} us ({:.3} ms)", pct(95), pct(95) as f64 / 1000.0);
    println!("  P99 : {:>6} us ({:.3} ms)", pct(99), pct(99) as f64 / 1000.0);
    println!("  max : {:>6} us", rtts_us.last().copied().unwrap_or(0));
    println!("  avg : {:>6.1} us", avg);
    Ok(())
}
