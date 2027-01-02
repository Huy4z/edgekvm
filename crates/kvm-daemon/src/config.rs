//! 后台引擎配置与本地状态/全局排布的原子持久化（`daemon_state.json`）。
//!
//! 写入严格遵循「同目录临时文件 → `sync_all` → 原子 `rename`」，避免断电或崩溃留下半截 JSON；
//! 文件不存在时返回默认配置，文件损坏时返回明确错误而不静默覆盖。

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use kvm_core::{DEFAULT_EDGE_BUFFER_THRESHOLD, FocusMode, LocalSwitches};
use kvm_layout::{DisplayGroup, LayoutConfig, Workspace, WorkspaceLayout};
use kvm_proto::{DEFAULT_CLIPBOARD_MAX_BYTES, DeviceId, OsKind, WireDisplayGroup, WireGroupPlacement};
use kvm_transport::{Fingerprint, PairingConfig, PeerPoolConfig};
use serde::{Deserialize, Serialize};

pub const DAEMON_STATE_FILE: &str = "daemon_state.json";
pub const TRUST_STORE_FILE: &str = "trusted_peers.json";
pub const DEFAULT_DAEMON_BIND: &str = "0.0.0.0:24800";
pub const DEFAULT_TICK_INTERVAL: Duration = Duration::from_millis(250);
pub const DEFAULT_DISCOVERY_SCAN_TIMEOUT: Duration = Duration::from_millis(600);
pub const DEFAULT_DISCOVERY_RECONNECT_INTERVAL: Duration = Duration::from_millis(1500);

/// 纯逻辑解析默认配置目录，兼容 Linux (`XDG_CONFIG_HOME` / `HOME`) 与 Windows (`APPDATA` / `USERPROFILE`)。
pub fn resolve_config_dir_from_env(
    xdg_config_home: Option<OsString>,
    appdata: Option<OsString>,
    home: Option<OsString>,
    userprofile: Option<OsString>,
) -> Result<PathBuf> {
    if let Some(xdg) = xdg_config_home.filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg).join("edgekvm"));
    }
    if let Some(appdata) = appdata.filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(appdata).join("edgekvm"));
    }
    if let Some(home) = home.filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home).join(".config").join("edgekvm"));
    }
    if let Some(profile) = userprofile.filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(profile).join(".config").join("edgekvm"));
    }
    anyhow::bail!("none of XDG_CONFIG_HOME, APPDATA, HOME, or USERPROFILE is set")
}

/// 从当前进程环境变量解析默认配置目录。
pub fn default_config_dir_from_env() -> Result<PathBuf> {
    resolve_config_dir_from_env(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("APPDATA"),
        std::env::var_os("HOME"),
        std::env::var_os("USERPROFILE"),
    )
}

pub const fn current_os_kind() -> OsKind {
    #[cfg(target_os = "linux")]
    {
        OsKind::Linux
    }
    #[cfg(target_os = "windows")]
    {
        OsKind::Windows
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        OsKind::Other
    }
}

pub fn device_id_to_hex(id: &DeviceId) -> String {
    Fingerprint::from_device_id(*id).to_string()
}

pub fn device_id_from_hex(text: &str) -> Result<DeviceId> {
    Ok(Fingerprint::from_str(text)?.device_id())
}

/// 后台引擎启动配置。
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub config_dir: PathBuf,
    pub display_name: String,
    pub bind_addr: String,
    pub os_kind: OsKind,
    pub peer_pool: PeerPoolConfig,
    pub pairing: PairingConfig,
    pub layout: LayoutConfig,
    pub tick_interval: Duration,
    pub discovery_scan_timeout: Duration,
    pub discovery_reconnect_interval: Duration,
    pub clipboard_max_bytes: usize,
}

impl DaemonConfig {
    pub fn new(config_dir: impl Into<PathBuf>, display_name: impl Into<String>) -> Self {
        Self {
            config_dir: config_dir.into(),
            display_name: display_name.into(),
            bind_addr: DEFAULT_DAEMON_BIND.to_string(),
            os_kind: current_os_kind(),
            peer_pool: PeerPoolConfig::default(),
            pairing: PairingConfig::default(),
            layout: LayoutConfig::default(),
            tick_interval: DEFAULT_TICK_INTERVAL,
            discovery_scan_timeout: DEFAULT_DISCOVERY_SCAN_TIMEOUT,
            discovery_reconnect_interval: DEFAULT_DISCOVERY_RECONNECT_INTERVAL,
            clipboard_max_bytes: DEFAULT_CLIPBOARD_MAX_BYTES,
        }
    }

    pub fn state_path(&self) -> PathBuf {
        self.config_dir.join(DAEMON_STATE_FILE)
    }

    pub fn trust_store_path(&self) -> PathBuf {
        self.config_dir.join(TRUST_STORE_FILE)
    }
}

fn default_state_version() -> u32 {
    1
}

fn default_edge_buffer_threshold() -> i32 {
    DEFAULT_EDGE_BUFFER_THRESHOLD
}

fn default_clipboard_max_bytes() -> usize {
    DEFAULT_CLIPBOARD_MAX_BYTES
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPlacement {
    pub device_id: String,
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedWorkspaceLayout {
    pub rev: u64,
    pub author_id: String,
    pub placements: Vec<SavedPlacement>,
    #[serde(default)]
    pub groups: Vec<WireDisplayGroup>,
    #[serde(default)]
    pub anchors: BTreeMap<String, BTreeMap<String, (i32, i32)>>,
}

impl SavedWorkspaceLayout {
    pub fn from_workspace(ws: &Workspace) -> Self {
        let mut placements: Vec<SavedPlacement> = ws
            .layout
            .placements
            .iter()
            .map(|p| SavedPlacement { device_id: device_id_to_hex(&p.device_id), x: p.x, y: p.y })
            .collect();
        placements.sort_by(|a, b| a.device_id.cmp(&b.device_id));

        let mut groups: Vec<WireDisplayGroup> = ws.groups().cloned().map(WireDisplayGroup::from).collect();
        groups.sort_by_key(|g| g.device_id.0);

        let mut anchors = BTreeMap::new();
        for g in ws.groups() {
            if let Some(map) = ws.anchors_for(&g.device_id)
                && !map.is_empty()
            {
                anchors.insert(device_id_to_hex(&g.device_id), map.clone());
            }
        }

        Self { rev: ws.layout.rev, author_id: device_id_to_hex(&ws.layout.author_id), placements, groups, anchors }
    }

    /// 把持久化快照恢复进刚初始化好的工作区（远端设备默认以离线占位恢复，保持零重叠不变量）。
    pub fn restore_into(&self, ws: &mut Workspace, local_device: DeviceId) {
        let placement_map: BTreeMap<[u8; 32], (i32, i32)> = self
            .placements
            .iter()
            .filter_map(|p| device_id_from_hex(&p.device_id).ok().map(|id| (id.0, (p.x, p.y))))
            .collect();

        // 先恢复本机位置与锚点
        if let Some(&(lx, ly)) = placement_map.get(&local_device.0) {
            let _ = ws.layout.set_placement(local_device, lx, ly);
        }

        // 添加已保存的远端设备（离线占位）
        for wire in &self.groups {
            if wire.device_id == local_device {
                continue;
            }
            let mut group = DisplayGroup::from(wire.clone());
            group.online = false;
            let (x, y) = placement_map.get(&group.device_id.0).copied().unwrap_or((0, 0));
            let _ = ws.add_device(group, x, y);
        }

        // 若保存的快照合法且版本更新，整体套用其版本号与摆位
        if let Ok(author_id) = device_id_from_hex(&self.author_id) {
            let wire_placements: Vec<WireGroupPlacement> = self
                .placements
                .iter()
                .filter_map(|p| {
                    device_id_from_hex(&p.device_id).ok().map(|device_id| WireGroupPlacement {
                        device_id,
                        x: p.x,
                        y: p.y,
                    })
                })
                .collect();
            let candidate = WorkspaceLayout::from_wire(self.rev, author_id, wire_placements);
            let _ = ws.apply_snapshot(&candidate);
        }

        // 恢复各设备的屏幕组合记忆锚点
        for (dev_hex, combo_map) in &self.anchors {
            if let Ok(dev_id) = device_id_from_hex(dev_hex) {
                for (sig, &xy) in combo_map {
                    let _ = ws.set_anchor(&dev_id, sig.clone(), xy);
                }
            }
        }
    }
}

/// 持久化到本地磁盘的后台引擎状态（`daemon_state.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStateFile {
    #[serde(default = "default_state_version")]
    pub version: u32,
    pub display_name: String,
    #[serde(default)]
    pub switches: LocalSwitches,
    pub focus_mode: FocusMode,
    #[serde(default)]
    pub focus_locked: bool,
    #[serde(default)]
    pub edge_buffer: bool,
    #[serde(default = "default_edge_buffer_threshold")]
    pub edge_buffer_threshold: i32,
    #[serde(default)]
    pub shortcut_move_cursor: bool,
    #[serde(default = "default_clipboard_max_bytes")]
    pub clipboard_max_bytes: usize,
    #[serde(default)]
    pub layout: Option<SavedWorkspaceLayout>,
}

impl DaemonStateFile {
    pub fn default_for(display_name: impl Into<String>) -> Self {
        Self {
            version: 1,
            display_name: display_name.into(),
            switches: LocalSwitches::default(),
            focus_mode: FocusMode::Click,
            focus_locked: false,
            edge_buffer: false,
            edge_buffer_threshold: DEFAULT_EDGE_BUFFER_THRESHOLD,
            shortcut_move_cursor: false,
            clipboard_max_bytes: DEFAULT_CLIPBOARD_MAX_BYTES,
            layout: None,
        }
    }

    pub fn load_or_default(path: &Path, default_name: &str) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default_for(default_name));
        }
        let bytes = fs::read(path).with_context(|| format!("read daemon state {}", path.display()))?;
        serde_json::from_slice(&bytes).with_context(|| format!("parse daemon state {}", path.display()))
    }

    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(self).context("serialize daemon state")?;
        atomic_write(path, &bytes).with_context(|| format!("write daemon state {}", path.display()))
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    atomic_write_with_replace(path, bytes, |tmp, dst| fs::rename(tmp, dst))
}

fn atomic_write_with_replace<F>(path: &Path, bytes: &[u8], replace: F) -> std::io::Result<()>
where
    F: FnOnce(&Path, &Path) -> std::io::Result<()>,
{
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or(DAEMON_STATE_FILE);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_file_name(format!(".{file_name}.{}.{}.tmp", std::process::id(), seq));

    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut tmp = options.open(&tmp_path)?;
    if let Err(err) = tmp.write_all(bytes).and_then(|()| tmp.sync_all()) {
        drop(tmp);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(tmp);

    // `fs::rename` 在两个平台都提供原子替换语义（Unix `rename(2)` 覆盖已存在目标；
    // Windows 标准库使用 `MoveFileExW(..., MOVEFILE_REPLACE_EXISTING)` 原子覆盖），
    // 不再先删旧文件，避免崩溃/失败时丢失上一版或让读取方看到空文件；失败时保留旧文件并清理临时文件。
    if let Err(err) = replace(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Ok(dir) = fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_layout::Screen;
    use kvm_proto::{ScreenId, ScreenKind};

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("edgekvm-state-{tag}-{}-{n}", std::process::id()))
    }

    fn make_group(id: u8, w: i32, h: i32) -> DisplayGroup {
        DisplayGroup::new(
            DeviceId([id; 32]),
            ScreenId::from("main"),
            vec![Screen {
                id: ScreenId::from("main"),
                x: 0,
                y: 0,
                w,
                h,
                scale_milli: 1000,
                kind: ScreenKind::Internal,
            }],
        )
    }

    #[test]
    fn missing_file_loads_defaults_and_atomic_save_roundtrips_with_anchors() {
        let dir = temp_dir("roundtrip");
        let path = dir.join(DAEMON_STATE_FILE);

        let initial = DaemonStateFile::load_or_default(&path, "ubuntu-laptop").unwrap();
        assert_eq!(initial.display_name, "ubuntu-laptop");
        assert_eq!(initial.focus_mode, FocusMode::Click);
        assert!(initial.switches.allow_discovery_and_pairing);
        assert_eq!(initial.clipboard_max_bytes, DEFAULT_CLIPBOARD_MAX_BYTES);

        let dev_a = DeviceId([1; 32]);
        let dev_b = DeviceId([2; 32]);
        let mut ws = Workspace::new(1, dev_a);
        ws.add_device(make_group(1, 1920, 1080), 0, 0).unwrap();
        ws.add_device(make_group(2, 1920, 1080), 1920, 0).unwrap();
        ws.layout.rev = 5;
        ws.set_anchor(&dev_a, "main:0,0,1920,1080".to_string(), (0, 0));
        ws.set_anchor(&dev_b, "main:0,0,1920,1080".to_string(), (1920, 0));

        let mut saved = initial;
        saved.focus_mode = FocusMode::Follow;
        saved.focus_locked = true;
        saved.edge_buffer = true;
        saved.shortcut_move_cursor = true;
        saved.switches.allow_peer_introduced_join = false;
        saved.clipboard_max_bytes = 2 * 1024 * 1024;
        saved.layout = Some(SavedWorkspaceLayout::from_workspace(&ws));
        saved.save_atomic(&path).unwrap();

        let reloaded = DaemonStateFile::load_or_default(&path, "ignored").unwrap();
        assert_eq!(reloaded, saved);

        let mut restored_ws = Workspace::new(1, dev_a);
        restored_ws.add_device(make_group(1, 1920, 1080), 0, 0).unwrap();
        reloaded.layout.as_ref().unwrap().restore_into(&mut restored_ws, dev_a);
        assert_eq!(restored_ws.layout.rev, 5);
        assert_eq!(restored_ws.placement_xy(&dev_b), Some((1920, 0)));
        assert!(!restored_ws.group(&dev_b).unwrap().online, "restored peer starts as offline placeholder");
        assert_eq!(restored_ws.anchor_for(&dev_b, "main:0,0,1920,1080"), Some((1920, 0)));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_replace_over_existing_target_keeps_previous_on_failure_and_cleans_temp() {
        let dir = temp_dir("replace");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(DAEMON_STATE_FILE);
        let a = DaemonStateFile::default_for("first");
        let b = DaemonStateFile::default_for("second");
        a.save_atomic(&path).unwrap();
        // 覆盖已存在的目标文件必须成功（不再先删旧文件）。
        b.save_atomic(&path).unwrap();
        let original_bytes = fs::read(&path).unwrap();
        let loaded = DaemonStateFile::load_or_default(&path, "ignored").unwrap();
        assert_eq!(loaded.display_name, "second");

        // 在同一个已存在目标文件上注入替换失败：验证原内容完好且不残留 .tmp 文件。
        let err = atomic_write_with_replace(&path, b"corrupted-replacement", |tmp, dst| {
            assert!(tmp.exists(), "temp file must be created and synced before replace");
            assert_eq!(dst, path.as_path(), "failure must be injected on the exact existing target file");
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "simulated rename failure"))
        })
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            fs::read(&path).unwrap(),
            original_bytes,
            "existing target file must stay intact on replace failure"
        );
        let leftovers: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "failed replace must clean temp files, got {leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_state_file_returns_error_instead_of_silently_overwriting() {
        let dir = temp_dir("corrupt");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(DAEMON_STATE_FILE);
        fs::write(&path, b"{ not valid json").unwrap();
        assert!(DaemonStateFile::load_or_default(&path, "laptop").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_config_dir_resolves_windows_appdata_and_userprofile_fallbacks() {
        let xdg = Some(OsString::from("/tmp/xdg"));
        let appdata = Some(OsString::from(r"C:\Users\alice\AppData\Roaming"));
        let home = Some(OsString::from("/home/alice"));
        let userprofile = Some(OsString::from(r"C:\Users\alice"));

        assert_eq!(
            resolve_config_dir_from_env(xdg.clone(), appdata.clone(), home.clone(), userprofile.clone()).unwrap(),
            PathBuf::from("/tmp/xdg").join("edgekvm"),
            "XDG_CONFIG_HOME keeps precedence when set"
        );
        assert_eq!(
            resolve_config_dir_from_env(None, appdata.clone(), home.clone(), userprofile.clone()).unwrap(),
            PathBuf::from(r"C:\Users\alice\AppData\Roaming").join("edgekvm"),
            "APPDATA is the primary Windows fallback"
        );
        assert_eq!(
            resolve_config_dir_from_env(None, None, home, userprofile.clone()).unwrap(),
            PathBuf::from("/home/alice").join(".config").join("edgekvm"),
            "HOME is the primary Unix fallback"
        );
        assert_eq!(
            resolve_config_dir_from_env(Some(OsString::new()), Some(OsString::new()), None, userprofile,).unwrap(),
            PathBuf::from(r"C:\Users\alice").join(".config").join("edgekvm"),
            "USERPROFILE is the final Windows fallback and empty variables are ignored"
        );
        assert!(resolve_config_dir_from_env(None, None, None, None).is_err());
    }
}
