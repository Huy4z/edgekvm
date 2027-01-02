//! Windows 当前用户 `HKCU\...\Run` 与可选管理员级计划任务（`RunLevel=HighestAvailable`）实现。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use super::{
    AUTOSTART_ARGS, AutostartEntryStatus, AutostartOs, AutostartPaths, AutostartStatus, InstallOptions, InstallOutcome,
    UninstallReport,
};

pub const WINDOWS_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
pub const WINDOWS_RUN_VALUE: &str = "EdgeKVM";
pub const WINDOWS_TASK_NAME: &str = "EdgeKVM";

const UIPI_BOUNDARY_EXPLANATION: &str = "Windows 常规使用只需当前用户权限；受 UIPI 限制，普通完整性进程无法向管理员提权窗口（如任务管理器、管理员 PowerShell）注入键鼠，也无法控制 UAC 安全桌面与 Win+L 锁屏。仅当确需控制提权窗口时，才用 `edgekvm autostart install --elevated` 注册管理员级计划任务；UAC 安全桌面与锁屏仍不可触达。";

pub fn uipi_boundary_explanation() -> &'static str {
    UIPI_BOUNDARY_EXPLANATION
}

fn quote_windows_executable(executable: &Path) -> String {
    let text = executable.to_string_lossy().into_owned();
    if text.is_empty() || text.chars().any(|c| c.is_whitespace() || c == '"') {
        format!("\"{}\"", text.replace('"', "\\\""))
    } else {
        text
    }
}

/// 生成 Windows 当前用户 `HKCU\...\Run` 的启动命令行值。
pub fn build_windows_run_value(executable: &Path) -> String {
    format!("{} {}", quote_windows_executable(executable), AUTOSTART_ARGS.join(" "))
}

/// 生成可直接复制运行的 `reg add` 命令文本（供文档/日志展示）。
pub fn build_windows_run_install_command(executable: &Path) -> String {
    let value = build_windows_run_value(executable).replace('"', "\\\"");
    format!(r#"reg add "{WINDOWS_RUN_KEY}" /v {WINDOWS_RUN_VALUE} /t REG_SZ /d "{value}" /f"#)
}

pub fn build_windows_run_uninstall_command() -> String {
    format!(r#"reg delete "{WINDOWS_RUN_KEY}" /v {WINDOWS_RUN_VALUE} /f"#)
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

/// 生成 Windows 可选管理员级计划任务 XML：`RunLevel=HighestAvailable`，仅用于控制提权窗口。
pub fn build_windows_elevated_task_xml(executable: &Path) -> String {
    let command = xml_escape(&executable.to_string_lossy());
    let arguments = xml_escape(&AUTOSTART_ARGS.join(" "));
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n\
           <RegistrationInfo>\n\
             <Description>EdgeKVM elevated autostart for elevated windows (UIPI boundary)</Description>\n\
           </RegistrationInfo>\n\
           <Triggers>\n\
             <LogonTrigger>\n\
               <Enabled>true</Enabled>\n\
             </LogonTrigger>\n\
           </Triggers>\n\
           <Principals>\n\
             <Principal id=\"Author\">\n\
               <LogonType>InteractiveToken</LogonType>\n\
               <RunLevel>HighestAvailable</RunLevel>\n\
             </Principal>\n\
           </Principals>\n\
           <Settings>\n\
             <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n\
             <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\n\
             <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\n\
             <AllowHardTerminate>true</AllowHardTerminate>\n\
             <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\n\
             <Enabled>true</Enabled>\n\
           </Settings>\n\
           <Actions Context=\"Author\">\n\
             <Exec>\n\
               <Command>{command}</Command>\n\
               <Arguments>{arguments}</Arguments>\n\
             </Exec>\n\
           </Actions>\n\
         </Task>\n"
    )
}

fn command_success(program: &str, args: &[String]) -> bool {
    Command::new(program).args(args).status().map(|status| status.success()).unwrap_or(false)
}

pub(super) fn install(paths: &AutostartPaths, options: &InstallOptions) -> Result<InstallOutcome> {
    if !cfg!(target_os = "windows") {
        bail!("Windows 自启动注册只能在 Windows 上执行；可使用纯逻辑生成器检查配置内容。");
    }
    if options.elevated {
        let xml = build_windows_elevated_task_xml(&paths.executable);
        let tmp = std::env::temp_dir().join(format!("edgekvm-task-{}.xml", std::process::id()));
        fs::write(&tmp, xml).with_context(|| format!("write task XML {}", tmp.display()))?;
        let args = vec![
            "/Create".to_string(),
            "/TN".to_string(),
            WINDOWS_TASK_NAME.to_string(),
            "/XML".to_string(),
            tmp.to_string_lossy().into_owned(),
            "/F".to_string(),
        ];
        let ok = command_success("schtasks", &args);
        let _ = fs::remove_file(&tmp);
        if !ok {
            bail!("schtasks 注册管理员级计划任务失败；请以管理员终端重试 `edgekvm autostart install --elevated`。");
        }
        Ok(InstallOutcome {
            os: AutostartOs::Windows,
            elevated: true,
            targets: vec![PathBuf::from(format!("Task Scheduler\\{WINDOWS_TASK_NAME}"))],
            message: format!(
                "已注册管理员级计划任务 {WINDOWS_TASK_NAME}（RunLevel=HighestAvailable）。\n{}",
                uipi_boundary_explanation()
            ),
        })
    } else {
        let args = vec![
            "add".to_string(),
            WINDOWS_RUN_KEY.to_string(),
            "/v".to_string(),
            WINDOWS_RUN_VALUE.to_string(),
            "/t".to_string(),
            "REG_SZ".to_string(),
            "/d".to_string(),
            build_windows_run_value(&paths.executable),
            "/f".to_string(),
        ];
        if !command_success("reg", &args) {
            bail!("reg add 写入 {WINDOWS_RUN_KEY} 失败。");
        }
        Ok(InstallOutcome {
            os: AutostartOs::Windows,
            elevated: false,
            targets: vec![PathBuf::from(WINDOWS_RUN_KEY)],
            message: format!(
                "已写入当前用户自启键 {WINDOWS_RUN_KEY}\\{WINDOWS_RUN_VALUE}。\n{}",
                uipi_boundary_explanation()
            ),
        })
    }
}

pub(super) fn status() -> AutostartStatus {
    let run_args =
        vec!["query".to_string(), WINDOWS_RUN_KEY.to_string(), "/v".to_string(), WINDOWS_RUN_VALUE.to_string()];
    let task_args = vec!["/Query".to_string(), "/TN".to_string(), WINDOWS_TASK_NAME.to_string()];
    let run_exists = cfg!(target_os = "windows") && command_success("reg", &run_args);
    let task_exists = cfg!(target_os = "windows") && command_success("schtasks", &task_args);
    let entries = vec![
        AutostartEntryStatus { label: "hkcu-run", path: PathBuf::from(WINDOWS_RUN_KEY), exists: run_exists },
        AutostartEntryStatus {
            label: "task-scheduler-elevated",
            path: PathBuf::from(format!("Task Scheduler\\{WINDOWS_TASK_NAME}")),
            exists: task_exists,
        },
    ];
    let installed = entries.iter().any(|entry| entry.exists);
    AutostartStatus { os: AutostartOs::Windows, installed, elevated: task_exists, entries }
}

pub(super) fn uninstall(report: &mut UninstallReport) -> Result<()> {
    if !cfg!(target_os = "windows") {
        bail!("Windows 自启动卸载只能在 Windows 上执行。");
    }
    let del_args = vec![
        "delete".to_string(),
        WINDOWS_RUN_KEY.to_string(),
        "/v".to_string(),
        WINDOWS_RUN_VALUE.to_string(),
        "/f".to_string(),
    ];
    if command_success("reg", &del_args) {
        report.removed_autostart.push(PathBuf::from(WINDOWS_RUN_KEY));
    }
    let task_args = vec!["/Delete".to_string(), "/TN".to_string(), WINDOWS_TASK_NAME.to_string(), "/F".to_string()];
    if command_success("schtasks", &task_args) {
        report.removed_autostart.push(PathBuf::from(format!("Task Scheduler\\{WINDOWS_TASK_NAME}")));
    }
    Ok(())
}
