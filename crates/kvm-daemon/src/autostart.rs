//! 当前用户最小权限的一键开机自启、状态查询与卸载清理。
//!
//! - Linux：默认写入 XDG autostart 桌面项（`~/.config/autostart/edgekvm.desktop`），可选
//!   `systemd --user` 单元（`~/.config/systemd/user/edgekvm.service`）；两者都不需要 root。
//! - Windows：默认写入当前用户 `HKCU\...\Run`；仅当用户明确需要控制管理员/提权窗口时，
//!   才通过 `--elevated` 生成并注册 `RunLevel=HighestAvailable` 的计划任务 XML。
//! - 卸载与 `--purge-identity`：清理自启项，并可精确删除本地身份、信任名单、状态与门户令牌文件。

use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};

#[path = "autostart_windows.rs"]
mod windows_impl;

pub use windows_impl::{
    WINDOWS_RUN_KEY, WINDOWS_RUN_VALUE, WINDOWS_TASK_NAME, build_windows_elevated_task_xml,
    build_windows_run_install_command, build_windows_run_uninstall_command, build_windows_run_value,
    uipi_boundary_explanation,
};

pub const DESKTOP_ENTRY_NAME: &str = "edgekvm.desktop";
pub const SYSTEMD_UNIT_NAME: &str = "edgekvm.service";
pub const AUTOSTART_ARGS: &[&str] = &["run", "--no-open-ui"];

/// 卸载 `--purge-identity` 时清理的本机状态文件（均位于 `config_dir` 下）。
pub const LOCAL_STATE_FILES: &[&str] =
    &["cert.pem", "key.pem", "trusted_peers.json", "daemon_state.json", "remote-desktop.token", "input-capture.token"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutostartOs {
    Linux,
    Windows,
}

pub const fn current_os() -> AutostartOs {
    #[cfg(target_os = "windows")]
    {
        AutostartOs::Windows
    }
    #[cfg(not(target_os = "windows"))]
    {
        AutostartOs::Linux
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartPaths {
    pub os: AutostartOs,
    pub executable: PathBuf,
    pub home_dir: PathBuf,
    pub xdg_config_home: Option<PathBuf>,
    pub config_dir: PathBuf,
}

impl AutostartPaths {
    pub fn from_env(config_dir: impl Into<PathBuf>, executable: impl Into<PathBuf>) -> Result<Self> {
        let xdg = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()).map(PathBuf::from);
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                crate::config::default_config_dir_from_env().ok().and_then(|p| p.parent().map(Path::to_path_buf))
            })
            .context("HOME/USERPROFILE/APPDATA environment variable is not set")?;
        Ok(Self::for_os(current_os(), executable, home, xdg, config_dir))
    }

    pub fn for_os(
        os: AutostartOs,
        executable: impl Into<PathBuf>,
        home_dir: impl AsRef<Path>,
        xdg_config_home: Option<PathBuf>,
        config_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            os,
            executable: executable.into(),
            home_dir: home_dir.as_ref().to_path_buf(),
            xdg_config_home,
            config_dir: config_dir.into(),
        }
    }

    fn xdg_base(&self) -> PathBuf {
        match &self.xdg_config_home {
            Some(path) if !path.as_os_str().is_empty() => path.clone(),
            _ => self.home_dir.join(".config"),
        }
    }

    pub fn linux_desktop_entry_path(&self) -> PathBuf {
        self.xdg_base().join("autostart").join(DESKTOP_ENTRY_NAME)
    }

    pub fn linux_systemd_unit_path(&self) -> PathBuf {
        self.xdg_base().join("systemd").join("user").join(SYSTEMD_UNIT_NAME)
    }

    pub fn linux_systemd_wants_link_path(&self) -> PathBuf {
        self.xdg_base().join("systemd").join("user").join("default.target.wants").join(SYSTEMD_UNIT_NAME)
    }
}

fn quote_desktop_exec_arg(raw: &str) -> String {
    let text = raw.replace('%', "%%");
    let needs_quote = text.is_empty()
        || text.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\''
                        | '\\'
                        | '`'
                        | '$'
                        | ';'
                        | '&'
                        | '|'
                        | '<'
                        | '>'
                        | '('
                        | ')'
                        | '*'
                        | '?'
                        | '['
                        | ']'
                        | '~'
                        | '#'
                )
        });
    if !needs_quote {
        return text;
    }
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        if matches!(c, '\\' | '"' | '`' | '$') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

fn quote_systemd_exec_arg(raw: &str) -> String {
    let text = raw.replace('%', "%%");
    let needs_quote =
        text.is_empty() || text.chars().any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | ';'));
    if !needs_quote {
        return text;
    }
    let escaped = text.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn desktop_exec_line(executable: &Path) -> String {
    let mut args = vec![executable.to_string_lossy().into_owned()];
    args.extend(AUTOSTART_ARGS.iter().map(|arg| (*arg).to_string()));
    args.iter().map(|arg| quote_desktop_exec_arg(arg)).collect::<Vec<_>>().join(" ")
}

fn systemd_exec_line(executable: &Path) -> String {
    let mut args = vec![executable.to_string_lossy().into_owned()];
    args.extend(AUTOSTART_ARGS.iter().map(|arg| (*arg).to_string()));
    args.iter().map(|arg| quote_systemd_exec_arg(arg)).collect::<Vec<_>>().join(" ")
}

/// 生成 Linux XDG autostart 桌面项内容（当前用户级，无 root）。
pub fn build_linux_desktop_entry(executable: &Path) -> String {
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=EdgeKVM\n\
         Comment=EdgeKVM peer-group daemon (current user)\n\
         Exec={}\n\
         Terminal=false\n\
         NoDisplay=true\n\
         X-GNOME-Autostart-enabled=true\n",
        desktop_exec_line(executable)
    )
}

/// 生成 `systemd --user` 服务单元内容（当前用户级，无 root）。
pub fn build_linux_systemd_unit(executable: &Path) -> String {
    format!(
        "[Unit]\n\
         Description=EdgeKVM peer-group daemon (current user)\n\
         After=graphical-session.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={}\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        systemd_exec_line(executable)
    )
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallOptions {
    pub elevated: bool,
    pub systemd: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOutcome {
    pub os: AutostartOs,
    pub elevated: bool,
    pub targets: Vec<PathBuf>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartEntryStatus {
    pub label: &'static str,
    pub path: PathBuf,
    pub exists: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartStatus {
    pub os: AutostartOs,
    pub installed: bool,
    pub elevated: bool,
    pub entries: Vec<AutostartEntryStatus>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UninstallOptions {
    pub purge_identity: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallReport {
    pub removed_autostart: Vec<PathBuf>,
    pub removed_state_files: Vec<PathBuf>,
    pub removed_config_dir: bool,
    pub remaining_files: Vec<PathBuf>,
}

fn write_autostart_file(path: &Path, contents: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create autostart dir {}", parent.display()))?;
    }
    fs::write(path, contents).with_context(|| format!("write autostart entry {}", path.display()))
}

fn remove_if_exists(path: &Path) -> Result<bool> {
    if fs::symlink_metadata(path).is_err() {
        return Ok(false);
    }
    fs::remove_file(path).with_context(|| format!("remove {}", path.display()))?;
    Ok(true)
}

fn enable_systemd_wants_link(link_path: &Path) -> Result<()> {
    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create systemd wants dir {}", parent.display()))?;
    }
    let _ = remove_if_exists(link_path)?;
    #[cfg(unix)]
    {
        let target = format!("../{SYSTEMD_UNIT_NAME}");
        std::os::unix::fs::symlink(&target, link_path)
            .with_context(|| format!("create systemd enable symlink {}", link_path.display()))?;
    }
    Ok(())
}

fn linux_install(paths: &AutostartPaths, options: &InstallOptions) -> Result<InstallOutcome> {
    if options.elevated {
        bail!(
            "Linux 现代桌面（含 Ubuntu GNOME Wayland 门户免特权路径）默认以当前用户权限运行即可，不应使用 root/管理员级自启动；未做任何修改。请运行 `edgekvm autostart install`。"
        );
    }
    let desktop_path = paths.linux_desktop_entry_path();
    let unit_path = paths.linux_systemd_unit_path();
    let wants_link = paths.linux_systemd_wants_link_path();
    if options.systemd {
        write_autostart_file(&unit_path, &build_linux_systemd_unit(&paths.executable))?;
        enable_systemd_wants_link(&wants_link)?;
        let _ = remove_if_exists(&desktop_path)?;
        Ok(InstallOutcome {
            os: AutostartOs::Linux,
            elevated: false,
            targets: vec![unit_path.clone(), wants_link],
            message: format!("已安装当前用户 systemd --user 自启: {}", unit_path.display()),
        })
    } else {
        write_autostart_file(&desktop_path, &build_linux_desktop_entry(&paths.executable))?;
        let _ = remove_if_exists(&wants_link)?;
        let _ = remove_if_exists(&unit_path)?;
        Ok(InstallOutcome {
            os: AutostartOs::Linux,
            elevated: false,
            targets: vec![desktop_path.clone()],
            message: format!("已安装当前用户 XDG autostart 自启: {}", desktop_path.display()),
        })
    }
}

pub fn install_autostart(paths: &AutostartPaths, options: &InstallOptions) -> Result<InstallOutcome> {
    match paths.os {
        AutostartOs::Linux => linux_install(paths, options),
        AutostartOs::Windows => windows_impl::install(paths, options),
    }
}

pub fn autostart_status(paths: &AutostartPaths) -> Result<AutostartStatus> {
    match paths.os {
        AutostartOs::Linux => {
            let desktop = paths.linux_desktop_entry_path();
            let unit = paths.linux_systemd_unit_path();
            let entries = vec![
                AutostartEntryStatus { label: "xdg-autostart", path: desktop.clone(), exists: desktop.is_file() },
                AutostartEntryStatus { label: "systemd-user", path: unit.clone(), exists: unit.is_file() },
            ];
            let installed = entries.iter().any(|entry| entry.exists);
            Ok(AutostartStatus { os: AutostartOs::Linux, installed, elevated: false, entries })
        }
        AutostartOs::Windows => Ok(windows_impl::status()),
    }
}

fn purge_local_state(paths: &AutostartPaths, report: &mut UninstallReport) -> Result<()> {
    let dir = &paths.config_dir;
    if !dir.exists() {
        return Ok(());
    }
    for name in LOCAL_STATE_FILES {
        let path = dir.join(name);
        if remove_if_exists(&path)? {
            report.removed_state_files.push(path);
        }
    }
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".daemon_state.json.") && name.ends_with(".tmp") {
                let path = entry.path();
                if remove_if_exists(&path)? {
                    report.removed_state_files.push(path);
                }
            }
        }
    }
    let is_empty = fs::read_dir(dir).map(|mut iter| iter.next().is_none()).unwrap_or(false);
    if is_empty {
        fs::remove_dir(dir).with_context(|| format!("remove emptied config dir {}", dir.display()))?;
        report.removed_config_dir = true;
    } else if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            report.remaining_files.push(entry.path());
        }
        report.remaining_files.sort();
    }
    Ok(())
}

pub fn uninstall_autostart(paths: &AutostartPaths, options: &UninstallOptions) -> Result<UninstallReport> {
    let mut report = UninstallReport {
        removed_autostart: Vec::new(),
        removed_state_files: Vec::new(),
        removed_config_dir: false,
        remaining_files: Vec::new(),
    };
    match paths.os {
        AutostartOs::Linux => {
            for path in [
                paths.linux_desktop_entry_path(),
                paths.linux_systemd_wants_link_path(),
                paths.linux_systemd_unit_path(),
            ] {
                if remove_if_exists(&path)? {
                    report.removed_autostart.push(path);
                }
            }
        }
        AutostartOs::Windows => windows_impl::uninstall(&mut report)?,
    }
    if options.purge_identity {
        purge_local_state(paths, &mut report)?;
    }
    Ok(report)
}
