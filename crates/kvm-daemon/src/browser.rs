//! 启动后自动用本机默认浏览器打开控制界面地址（跨平台、非阻塞、无头环境失败即忽略）。

use std::process::{Command, Stdio};
use std::thread;

use tracing::{info, warn};

/// 返回在指定目标平台上打开 URL 所需的程序与参数。
pub fn browser_launch_spec(target_os: &str, url: &str) -> (String, Vec<String>) {
    match target_os {
        "windows" => ("cmd".to_string(), vec!["/C".to_string(), "start".to_string(), String::new(), url.to_string()]),
        "macos" => ("open".to_string(), vec![url.to_string()]),
        _ => ("xdg-open".to_string(), vec![url.to_string()]),
    }
}

fn current_target_os() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

/// 尝试用本机默认浏览器打开控制界面地址。
///
/// 启动命令完全非阻塞：子进程标准流全部丢弃并在后台线程回收，找不到浏览器或处于无头环境时
/// 仅记录日志并返回 `false`，绝不阻塞或中止后台引擎。
pub fn open_control_url(url: &str) -> bool {
    let (program, args) = browser_launch_spec(current_target_os(), url);
    let spawned =
        Command::new(&program).args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    match spawned {
        Ok(mut child) => {
            info!(program = %program, "launched local browser for control UI");
            let _ = thread::Builder::new().name("edgekvm-browser-reaper".to_string()).spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(err) => {
            warn!(program = %program, error = %err, "could not open local browser; visit the control URL manually");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_spec_uses_platform_browser_opener_without_shell_strings() {
        let url = "http://127.0.0.1:24801/#token=deadbeef";
        assert_eq!(browser_launch_spec("linux", url), ("xdg-open".to_string(), vec![url.to_string()]));
        assert_eq!(
            browser_launch_spec("windows", url),
            ("cmd".to_string(), vec!["/C".into(), "start".into(), String::new(), url.to_string()])
        );
        assert_eq!(browser_launch_spec("macos", url), ("open".to_string(), vec![url.to_string()]));
    }
}
