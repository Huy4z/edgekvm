//! EdgeKVM 命令行入口。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use kvm_daemon::runtime::{SessionOutcome, run_session};
use kvm_event::InputEvent;
use kvm_event::keycode::Hotkey;
use kvm_platform::{InputCapture, InputEmulation, NullCapture, NullEmulation, PlatformError};
use kvm_proto::Frame;
use kvm_transport::{Fingerprint, Identity, TcpListener, TlsSetup, connect};
use tokio::sync::watch;
use tracing::{info, warn};

const DEFAULT_HOTKEY: &str = "LEFTCTRL+LEFTALT+SPACE";
const DEFAULT_BIND: &str = "0.0.0.0:24800";

#[derive(Parser)]
#[command(name = "edgekvm", version, about = "Low-latency mTLS software KVM (Linux evdev/uinput)")]
struct Cli {
    /// 存放本机证书和私钥的目录（默认 ~/.config/edgekvm）
    #[arg(long, global = true)]
    config_dir: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 生成或查看本机 mTLS 证书的 SHA-256 指纹
    Id,
    /// 检查 /dev/uinput、/dev/input/event* 权限并列出探测到的物理键鼠
    Check,
    /// 监听端口等待对端连入（建连后双方均可按热键双向控制）
    Listen {
        /// 监听地址
        #[arg(long, default_value = DEFAULT_BIND)]
        bind: String,
        #[command(flatten)]
        common: SessionArgs,
    },
    /// 主动连接对端，断线自动重连（建连后双方均可按热键双向控制）
    Connect {
        /// 对端地址，例如 192.168.1.20:24800
        addr: String,
        #[command(flatten)]
        common: SessionArgs,
    },
    /// 本机回环 mTLS TCP 往返时延基准测试（无需硬件权限）
    Bench {
        /// Ping-Pong 往返次数
        #[arg(long, default_value_t = 500)]
        count: usize,
    },
}

#[derive(Args)]
struct SessionArgs {
    /// 允许连接的对端证书 SHA-256 指纹（可多次指定）
    #[arg(long = "peer-fp", required = true)]
    peer_fps: Vec<String>,

    /// 切换控制权的组合热键（紧急逃生热键始终为 LeftCtrl+LeftAlt+Backspace）
    #[arg(long, default_value = DEFAULT_HOTKEY)]
    hotkey: String,

    /// 手动指定捕获的 /dev/input/event* 路径（留空则自动发现物理键鼠）
    #[arg(long = "device")]
    devices: Vec<PathBuf>,

    /// 不捕获本机物理键鼠（仅接收远端注入，也便于单机回环测试）
    #[arg(long)]
    no_capture: bool,

    /// 不创建 uinput 虚拟设备（仅发送本机输入，也便于单机回环测试）
    #[arg(long)]
    no_emulate: bool,
}

enum CaptureBackend {
    #[cfg(target_os = "linux")]
    Linux(kvm_platform::linux::LinuxCapture),
    Null(NullCapture),
}

impl CaptureBackend {
    fn open(no_capture: bool, devices: &[PathBuf]) -> Result<Self> {
        if no_capture {
            info!("capture disabled (--no-capture)");
            return Ok(Self::Null(NullCapture));
        }
        #[cfg(target_os = "linux")]
        {
            let cap = kvm_platform::linux::LinuxCapture::open(devices)?;
            Ok(Self::Linux(cap))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = devices;
            bail!("only Linux evdev capture is implemented in Phase 1")
        }
    }
}

impl InputCapture for CaptureBackend {
    async fn next_event(&mut self) -> std::result::Result<InputEvent, PlatformError> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Linux(c) => c.next_event().await,
            Self::Null(c) => c.next_event().await,
        }
    }

    fn set_grab(&mut self, grab: bool) -> std::result::Result<(), PlatformError> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Linux(c) => c.set_grab(grab),
            Self::Null(c) => c.set_grab(grab),
        }
    }
}

enum EmulationBackend {
    #[cfg(target_os = "linux")]
    Linux(kvm_platform::linux::LinuxEmulation),
    Null(NullEmulation),
}

impl EmulationBackend {
    fn open(no_emulate: bool) -> Result<Self> {
        if no_emulate {
            info!("emulation disabled (--no-emulate)");
            return Ok(Self::Null(NullEmulation));
        }
        #[cfg(target_os = "linux")]
        {
            let emu = kvm_platform::linux::LinuxEmulation::open()?;
            Ok(Self::Linux(emu))
        }
        #[cfg(not(target_os = "linux"))]
        {
            bail!("only Linux uinput emulation is implemented in Phase 1")
        }
    }
}

impl InputEmulation for EmulationBackend {
    fn inject(&mut self, event: InputEvent) -> std::result::Result<(), PlatformError> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Linux(e) => e.inject(event),
            Self::Null(e) => e.inject(event),
        }
    }
}

fn default_config_dir() -> Result<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Ok(PathBuf::from(xdg).join("edgekvm"));
    }
    let home = std::env::var("HOME").context("HOME environment variable is not set")?;
    Ok(PathBuf::from(home).join(".config").join("edgekvm"))
}

fn parse_fps(raw: &[String]) -> Result<Vec<Fingerprint>> {
    raw.iter()
        .map(|s| s.parse::<Fingerprint>().map_err(anyhow::Error::from))
        .collect()
}

fn spawn_shutdown_signal() -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        let ctrl_c = tokio::signal::ctrl_c();
        #[cfg(unix)]
        {
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("register SIGTERM");
            tokio::select! {
                _ = ctrl_c => {}
                _ = term.recv() => {}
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

fn cmd_id(config_dir: &Path) -> Result<()> {
    let id = Identity::load_or_generate(config_dir)?;
    println!("Config dir : {}", config_dir.display());
    println!("Fingerprint: {}", id.fingerprint);
    println!();
    println!("Share this fingerprint with the peer machine and pass it via:");
    println!("  --peer-fp {}", id.fingerprint);
    Ok(())
}

fn cmd_check() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let chk = kvm_platform::linux::check_environment();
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
            println!("Or run a quick demo with: sudo ./target/debug/edgekvm ...");
        }
        if !chk.uinput_ok {
            println!();
            println!("To allow virtual device injection without sudo, add a udev rule:");
            println!(r#"  echo 'KERNEL=="uinput", GROUP="input", MODE="0660"' | sudo tee /etc/udev/rules.d/99-edgekvm-uinput.rules"#);
            println!("  sudo udevadm control --reload-rules && sudo udevadm trigger /dev/uinput");
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        bail!("environment check is only implemented on Linux")
    }
}

async fn cmd_listen(config_dir: &Path, bind: &str, args: SessionArgs) -> Result<()> {
    let id = Identity::load_or_generate(config_dir)?;
    let trusted = parse_fps(&args.peer_fps)?;
    let hotkey = Hotkey::parse(&args.hotkey).map_err(anyhow::Error::msg)?;
    let tls = TlsSetup::new(&id, &trusted)?;

    let mut capture = CaptureBackend::open(args.no_capture, &args.devices)?;
    let mut emulation = EmulationBackend::open(args.no_emulate)?;
    let listener = TcpListener::bind(bind, &tls).await?;
    let mut shutdown = spawn_shutdown_signal();

    info!(addr = %listener.local_addr()?, fp = %id.fingerprint, hotkey = %args.hotkey, "listening for peer");
    info!("emergency escape hotkey (always active while grabbed): LeftCtrl+LeftAlt+Backspace");

    loop {
        let conn = tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            res = listener.accept() => match res {
                Ok(c) => c,
                Err(e) => {
                    warn!(error = %e, "rejected/failed incoming connection");
                    continue;
                }
            }
        };
        info!(peer = %conn.peer_addr, peer_fp = ?conn.peer_fingerprint, "peer authenticated");
        let outcome = run_session(conn, &mut capture, &mut emulation, hotkey.clone(), true, shutdown.clone()).await;
        info!(?outcome, "session ended");
        if matches!(outcome, SessionOutcome::Shutdown | SessionOutcome::CaptureClosed) {
            break;
        }
    }
    Ok(())
}

async fn cmd_connect(config_dir: &Path, addr: &str, args: SessionArgs) -> Result<()> {
    let id = Identity::load_or_generate(config_dir)?;
    let trusted = parse_fps(&args.peer_fps)?;
    let hotkey = Hotkey::parse(&args.hotkey).map_err(anyhow::Error::msg)?;
    let tls = TlsSetup::new(&id, &trusted)?;

    let mut capture = CaptureBackend::open(args.no_capture, &args.devices)?;
    let mut emulation = EmulationBackend::open(args.no_emulate)?;
    let mut shutdown = spawn_shutdown_signal();

    info!(target = %addr, fp = %id.fingerprint, hotkey = %args.hotkey, "connecting to peer");
    info!("emergency escape hotkey (always active while grabbed): LeftCtrl+LeftAlt+Backspace");

    let mut backoff = Duration::from_secs(1);
    loop {
        if *shutdown.borrow() {
            break;
        }
        let conn = tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            res = connect(addr, &tls) => res,
        };
        match conn {
            Ok(conn) => {
                backoff = Duration::from_secs(1);
                info!(peer = %conn.peer_addr, peer_fp = ?conn.peer_fingerprint, "connected and authenticated");
                let outcome =
                    run_session(conn, &mut capture, &mut emulation, hotkey.clone(), false, shutdown.clone()).await;
                info!(?outcome, "session ended");
                if matches!(outcome, SessionOutcome::Shutdown | SessionOutcome::CaptureClosed) {
                    break;
                }
            }
            Err(e) => {
                warn!(target = %addr, error = %e, retry_in = ?backoff, "connection failed");
            }
        }
        tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
    Ok(())
}

async fn cmd_bench(count: usize) -> Result<()> {
    if count == 0 {
        bail!("--count must be >= 1");
    }
    let server_id = Identity::generate()?;
    let client_id = Identity::generate()?;
    let server_tls = TlsSetup::new(&server_id, &[client_id.fingerprint])?;
    let client_tls = TlsSetup::new(&client_id, &[server_id.fingerprint])?;

    let listener = TcpListener::bind("127.0.0.1:0", &server_tls).await?;
    let addr = listener.local_addr()?;

    let server_task = tokio::spawn(async move {
        let mut conn = listener.accept().await?;
        while let Some(frame) = conn.recv().await {
            if let Frame::Ping { nonce } = frame {
                let _ = conn.try_send(Frame::Pong { nonce });
            }
        }
        Ok::<_, anyhow::Error>(())
    });

    let mut client = connect(addr, &client_tls).await?;

    // 预热 10 轮，避免首包冷启动影响统计
    for n in 0..10u64 {
        client.try_send(Frame::Ping { nonce: n }).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let _ = client.recv().await;
    }

    let mut rtts_us = Vec::with_capacity(count);
    for n in 0..count as u64 {
        let t0 = Instant::now();
        client.try_send(Frame::Ping { nonce: n }).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        match client.recv().await {
            Some(Frame::Pong { nonce }) if nonce == n => {
                rtts_us.push(t0.elapsed().as_micros() as u64);
            }
            other => bail!("unexpected bench response: {other:?}"),
        }
    }
    drop(client);
    let _ = server_task.await;

    rtts_us.sort_unstable();
    let pct = |p: usize| rtts_us[((rtts_us.len() - 1) * p) / 100];
    let avg: f64 = rtts_us.iter().sum::<u64>() as f64 / rtts_us.len() as f64;
    println!("Loopback mTLS TCP (TCP_NODELAY) Ping-Pong RTT ({count} samples):");
    println!("  min : {:>6} us", rtts_us[0]);
    println!("  P50 : {:>6} us ({:.3} ms)", pct(50), pct(50) as f64 / 1000.0);
    println!("  P95 : {:>6} us ({:.3} ms)", pct(95), pct(95) as f64 / 1000.0);
    println!("  P99 : {:>6} us ({:.3} ms)", pct(99), pct(99) as f64 / 1000.0);
    println!("  max : {:>6} us", *rtts_us.last().unwrap());
    println!("  avg : {:>6.1} us", avg);
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cli = Cli::parse();
    let config_dir = match cli.config_dir {
        Some(dir) => dir,
        None => default_config_dir()?,
    };

    match cli.cmd {
        Command::Id => cmd_id(&config_dir),
        Command::Check => cmd_check(),
        Command::Listen { bind, common } => cmd_listen(&config_dir, &bind, common).await,
        Command::Connect { addr, common } => cmd_connect(&config_dir, &addr, common).await,
        Command::Bench { count } => cmd_bench(count).await,
    }
}
