//! Linux 输入设备探测与环境自检。

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use evdev::{Device, KeyCode, RelativeAxisCode};

use super::VIRTUAL_PREFIX;
use crate::PlatformError;

const INPUT_GROUP_HINT: &str =
    "run `sudo usermod -aG input $USER` (then re-login or `newgrp input`), or run with `sudo` for a quick test";

/// 探测到的单个输入设备摘要（用于 `edgekvm check` 展示与过滤）。
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub path: PathBuf,
    pub name: String,
    pub is_keyboard: bool,
    pub is_mouse: bool,
}

/// 环境自检结果：权限状态 + 可用设备列表。
#[derive(Debug)]
pub struct EnvironmentCheck {
    pub uinput_ok: bool,
    pub uinput_error: Option<String>,
    pub event_nodes_total: usize,
    pub event_nodes_denied: usize,
    pub devices: Vec<DeviceInfo>,
}

/// 判断一个 evdev 设备是否属于真正的键盘（排除仅带 Power/Volume 键的杂项设备）。
fn is_real_keyboard(dev: &Device) -> bool {
    let Some(keys) = dev.supported_keys() else {
        return false;
    };
    keys.contains(KeyCode::KEY_A)
        && keys.contains(KeyCode::KEY_Z)
        && keys.contains(KeyCode::KEY_ENTER)
        && keys.contains(KeyCode::KEY_SPACE)
}

/// 判断一个 evdev 设备是否属于相对坐标鼠标（具备 X/Y 相对轴与左键）。
fn is_real_mouse(dev: &Device) -> bool {
    let has_rel = dev
        .supported_relative_axes()
        .is_some_and(|axes| axes.contains(RelativeAxisCode::REL_X) && axes.contains(RelativeAxisCode::REL_Y));
    let has_btn = dev.supported_keys().is_some_and(|keys| keys.contains(KeyCode::BTN_LEFT));
    has_rel && has_btn
}

fn is_our_virtual_device(dev: &Device) -> bool {
    dev.name().is_some_and(is_virtual_device_name)
}

/// 判断设备名是否属于 EdgeKVM 自己创建的虚拟设备（防自捕获回环）。
pub(crate) fn is_virtual_device_name(name: &str) -> bool {
    name.starts_with(VIRTUAL_PREFIX)
}

/// 检查 `/dev/uinput` 与 `/dev/input/event*` 权限并枚举可用键鼠。
pub fn check_environment() -> EnvironmentCheck {
    let (uinput_ok, uinput_error) = match std::fs::OpenOptions::new().read(true).write(true).open("/dev/uinput") {
        Ok(_) => (true, None),
        Err(e) => (false, Some(e.to_string())),
    };

    let mut event_nodes_total = 0;
    let mut event_nodes_denied = 0;
    let mut devices = Vec::new();

    if let Ok(entries) = std::fs::read_dir("/dev/input") {
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|s| s.starts_with("event")))
            .collect();
        paths.sort();

        for path in paths {
            event_nodes_total += 1;
            match Device::open(&path) {
                Ok(dev) => {
                    if is_our_virtual_device(&dev) {
                        continue;
                    }
                    let is_keyboard = is_real_keyboard(&dev);
                    let is_mouse = is_real_mouse(&dev);
                    if is_keyboard || is_mouse {
                        let name = dev.name().unwrap_or("<unnamed>").to_string();
                        devices.push(DeviceInfo { path, name, is_keyboard, is_mouse });
                    }
                }
                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                    event_nodes_denied += 1;
                }
                Err(_) => {}
            }
        }
    }

    EnvironmentCheck { uinput_ok, uinput_error, event_nodes_total, event_nodes_denied, devices }
}

pub(super) fn open_devices(only_paths: &[PathBuf]) -> Result<Vec<(DeviceInfo, Device)>, PlatformError> {
    if !only_paths.is_empty() {
        let mut out = Vec::with_capacity(only_paths.len());
        for path in only_paths {
            let dev = open_single(path)?;
            let name = dev.name().unwrap_or("<unnamed>").to_string();
            let info = DeviceInfo {
                path: path.clone(),
                name,
                is_keyboard: is_real_keyboard(&dev),
                is_mouse: is_real_mouse(&dev),
            };
            out.push((info, dev));
        }
        return Ok(out);
    }

    let mut paths: Vec<PathBuf> = std::fs::read_dir("/dev/input")?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|s| s.starts_with("event")))
        .collect();
    paths.sort();

    let mut out = Vec::new();
    let mut denied_any = false;
    for path in paths {
        match Device::open(&path) {
            Ok(dev) => {
                if is_our_virtual_device(&dev) {
                    continue;
                }
                let is_keyboard = is_real_keyboard(&dev);
                let is_mouse = is_real_mouse(&dev);
                if is_keyboard || is_mouse {
                    let name = dev.name().unwrap_or("<unnamed>").to_string();
                    out.push((DeviceInfo { path, name, is_keyboard, is_mouse }, dev));
                }
            }
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                denied_any = true;
            }
            Err(_) => {}
        }
    }

    if out.is_empty() {
        if denied_any {
            return Err(PlatformError::PermissionDenied { path: "/dev/input/event*".into(), hint: INPUT_GROUP_HINT });
        }
        return Err(PlatformError::NoDevices);
    }
    Ok(out)
}

fn open_single(path: &Path) -> Result<Device, PlatformError> {
    Device::open(path).map_err(|e| match e.kind() {
        ErrorKind::PermissionDenied => {
            PlatformError::PermissionDenied { path: path.display().to_string(), hint: INPUT_GROUP_HINT }
        }
        _ => PlatformError::Io(e),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_capture_filter_matches_only_edgekvm_virtual_devices() {
        assert!(is_virtual_device_name("EdgeKVM Virtual Keyboard"));
        assert!(is_virtual_device_name("EdgeKVM Virtual Mouse"));
        assert!(is_virtual_device_name("EdgeKVM "));
        assert!(!is_virtual_device_name("Logitech USB Receiver"));
        assert!(!is_virtual_device_name("edgekvm virtual keyboard"));
        assert!(!is_virtual_device_name(""));
    }
}
