//! EdgeKVM 命令行入口。

#![forbid(unsafe_code)]

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

mod cli_commands;

use cli_commands::DEFAULT_BIND;
use cli_commands::DEFAULT_CONTROL_BIND;

#[derive(Parser)]
#[command(name = "edgekvm", version, about = "EdgeKVM: peer-group LAN input and text clipboard sharing")]
struct Cli {
    /// 存放本机身份证书与本地状态文件的目录（默认 ~/.config/edgekvm）
    #[arg(long, global = true)]
    config_dir: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 启动多设备信任设备群后台引擎与内嵌控制界面
    Run {
        /// 监听地址（默认 0.0.0.0:24800）
        #[arg(long, default_value = DEFAULT_BIND)]
        bind: String,
        /// 本机控制接口回环监听地址（仅允许 127.0.0.1 或 [::1]）
        #[arg(long, default_value = DEFAULT_CONTROL_BIND)]
        control_bind: String,
        /// 设备显示名（默认取系统名称）
        #[arg(long)]
        name: Option<String>,
        /// 启动后自动用本机默认浏览器打开控制界面（默认开启）
        #[arg(long, conflicts_with = "no_open_ui")]
        open_ui: bool,
        /// 不自动打开浏览器（无头环境或测试时使用）
        #[arg(long)]
        no_open_ui: bool,
    },
    /// 生成或查看本机证书指纹（设备身份）
    Id,
    /// 检查 /dev/uinput、/dev/input/event* 权限并列出物理键鼠
    Check,
    /// 管理当前用户最小权限开机自启
    Autostart {
        #[command(subcommand)]
        action: AutostartCommand,
    },
    /// 打印 Linux ufw/firewalld 与 Windows Private 配置文件防火墙放行模板
    Firewall {
        /// 打印全部平台完整模板
        #[arg(long)]
        print: bool,
    },
    /// 一键卸载：移除自启项并清理本机身份/配置/状态文件
    Uninstall,
    /// 本机回环 mTLS TCP 往返时延基准测试（无需硬件权限）
    Bench {
        /// Ping-Pong 往返次数
        #[arg(long, default_value_t = 500)]
        count: usize,
    },
}

#[derive(Subcommand)]
enum AutostartCommand {
    /// 安装当前用户级自启（Windows 可用 --elevated 注册管理员级计划任务）
    Install {
        /// 仅 Windows：注册管理员级计划任务以控制提权窗口；Linux 现代桌面不应使用 root
        #[arg(long)]
        elevated: bool,
        /// 仅 Linux：使用 systemd --user 单元而非 XDG autostart 桌面项
        #[arg(long)]
        systemd: bool,
    },
    /// 移除自启项；可同时清理本机身份/配置/状态文件
    Uninstall {
        /// 同时清理本机身份、信任名单、状态与门户令牌文件
        #[arg(long)]
        purge_identity: bool,
    },
    /// 查看自启是否已安装以及目标路径
    Status,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let cli = Cli::parse();
    let config_dir = match cli.config_dir {
        Some(dir) => dir,
        None => cli_commands::default_config_dir()?,
    };

    match cli.cmd {
        Command::Run { bind, control_bind, name, open_ui, no_open_ui } => {
            let should_open_ui = open_ui || !no_open_ui;
            cli_commands::cmd_run(&config_dir, &bind, &control_bind, name, should_open_ui).await
        }
        Command::Id => cli_commands::cmd_id(&config_dir),
        Command::Check => cli_commands::cmd_check(),
        Command::Autostart { action } => match action {
            AutostartCommand::Install { elevated, systemd } => {
                cli_commands::cmd_autostart_install(&config_dir, elevated, systemd)
            }
            AutostartCommand::Uninstall { purge_identity } => {
                cli_commands::cmd_autostart_uninstall(&config_dir, purge_identity)
            }
            AutostartCommand::Status => cli_commands::cmd_autostart_status(&config_dir),
        },
        Command::Firewall { print } => cli_commands::cmd_firewall(print),
        Command::Uninstall => cli_commands::cmd_uninstall(&config_dir),
        Command::Bench { count } => cli_commands::cmd_bench(count).await,
    }
}
