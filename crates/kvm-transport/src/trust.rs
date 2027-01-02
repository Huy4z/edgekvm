//! 持久化信任名单：以 **设备** 的证书 SHA-256 指纹（`DeviceId`）为主键，局域网地址只作可刷新缓存。
//!
//! - 持久化写入采用「同目录临时文件 → `sync_all` → 原子 `rename`」；
//! - 被移除的 **设备** 保留 `revoked` 墓碑记录，只有重新完成 6 位**配对码**握手才能清除墓碑
//!   （或在收到已鉴权群内可信设备同步的重新配对记录且经本机审批通过后触发）；
//! - 并发与热路径：`TrustStore` 自身默认同步写盘（供 CLI/测试使用）；后台引擎通过
//!   [`TrustStore::open_with_writer`] 注入 [`AsyncTrustWriter`] 后，状态机变更立即在内存中生效并
//!   生成快照，真正的磁盘 IO 交给专用写盘线程串行完成，事件循环只做一次入队；
//! - 信任名单的 `RwLock` 若中毒绝不静默吞错或按“不信任/信任”敷衍返回，一律恢复内部状态并记录 `warn!` 告警。

use std::sync::atomic::{AtomicU64, Ordering};

use crate::trust_writer::{PendingTrustWrite, SyncTrustWriter, TrustWriter};

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use kvm_event::DeviceId;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::{Fingerprint, TransportError};

pub type SharedTrustStore = Arc<RwLock<TrustStore>>;

/// 读取共享信任名单；若锁已中毒（持锁线程 panic），记录告警并恢复内部状态继续读取。
pub fn read_trust_store(trust: &SharedTrustStore) -> std::sync::RwLockReadGuard<'_, TrustStore> {
    match trust.read() {
        Ok(guard) => guard,
        Err(poisoned) => {
            warn!("trust store read lock poisoned; recovering inner state");
            poisoned.into_inner()
        }
    }
}

/// 写入共享信任名单；若锁已中毒，记录告警并恢复内部状态继续写入，绝不静默跳过撤销/安全状态变更。
pub fn write_trust_store(trust: &SharedTrustStore) -> std::sync::RwLockWriteGuard<'_, TrustStore> {
    match trust.write() {
        Ok(guard) => guard,
        Err(poisoned) => {
            warn!("trust store write lock poisoned; recovering inner state");
            poisoned.into_inner()
        }
    }
}

/// 一条可信 **设备** 记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedPeer {
    pub device_id: DeviceId,
    pub display_name: String,
    pub last_addrs: Vec<std::net::SocketAddr>,
    pub paired_at_unix: u64,
    pub revoked: bool,
}

pub fn unix_now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

#[derive(Debug, Serialize, Deserialize)]
struct DiskPeer {
    device_id: String,
    display_name: String,
    last_addrs: Vec<String>,
    paired_at_unix: u64,
    revoked: bool,
}

fn default_store_version() -> u32 {
    1
}

#[derive(Debug, Serialize, Deserialize)]
struct DiskFile {
    #[serde(default = "default_store_version")]
    version: u32,
    peers: Vec<DiskPeer>,
}

/// JSON 文件支撑的信任名单。
pub struct TrustStore {
    path: PathBuf,
    peers: HashMap<DeviceId, TrustedPeer>,
    writer: Arc<dyn TrustWriter>,
    last_commit: u64,
    mutation_seq: u64,
    submitted_mutation_seq: u64,
    last_submit_error: Option<String>,
}

impl TrustStore {
    /// 打开信任名单（同步写盘）：文件不存在时视为空名单，损坏时返回错误而不是覆盖数据。
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, TransportError> {
        Self::open_with_writer(path, Arc::new(SyncTrustWriter))
    }

    /// 打开信任名单并注入写盘后端：后台引擎使用 [`AsyncTrustWriter`] 把落盘移出事件循环。
    pub fn open_with_writer(path: impl Into<PathBuf>, writer: Arc<dyn TrustWriter>) -> Result<Self, TransportError> {
        let path = path.into();
        let mut peers = HashMap::new();
        if path.exists() {
            let bytes =
                fs::read(&path).map_err(|e| TransportError::TrustStore(format!("read {}: {e}", path.display())))?;
            let file: DiskFile = serde_json::from_slice(&bytes)
                .map_err(|e| TransportError::TrustStore(format!("parse {}: {e}", path.display())))?;
            for record in file.peers {
                let fp = Fingerprint::from_str(&record.device_id)
                    .map_err(|e| TransportError::TrustStore(format!("bad device_id: {e}")))?;
                let last_addrs = record.last_addrs.iter().filter_map(|s| s.parse().ok()).collect();
                let peer = TrustedPeer {
                    device_id: fp.device_id(),
                    display_name: record.display_name,
                    last_addrs,
                    paired_at_unix: record.paired_at_unix,
                    revoked: record.revoked,
                };
                peers.insert(peer.device_id, peer);
            }
        }
        Ok(Self {
            path,
            peers,
            writer,
            last_commit: 0,
            mutation_seq: 0,
            submitted_mutation_seq: 0,
            last_submit_error: None,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn peer(&self, device_id: DeviceId) -> Option<&TrustedPeer> {
        self.peers.get(&device_id)
    }

    pub fn peers(&self) -> impl Iterator<Item = &TrustedPeer> {
        self.peers.values()
    }

    /// 插入或更新可信设备。已存在的墓碑不会被普通 upsert 静默复活。
    pub fn upsert_trusted(&mut self, mut peer: TrustedPeer) -> Result<(), TransportError> {
        let was_revoked = self.peers.get(&peer.device_id).map(|p| p.revoked).unwrap_or(false);
        peer.revoked |= was_revoked;
        peer.last_addrs = dedup_addrs(peer.last_addrs);
        self.peers.insert(peer.device_id, peer);
        self.mutation_seq = self.mutation_seq.wrapping_add(1);
        self.save()
    }

    /// 移除设备并保留墓碑，避免旧设备凭缓存悄悄回来。
    pub fn revoke(&mut self, device_id: DeviceId) -> Result<(), TransportError> {
        match self.peers.get_mut(&device_id) {
            Some(peer) => peer.revoked = true,
            None => {
                self.peers.insert(
                    device_id,
                    TrustedPeer {
                        device_id,
                        display_name: String::new(),
                        last_addrs: Vec::new(),
                        paired_at_unix: unix_now_secs(),
                        revoked: true,
                    },
                );
            }
        }
        self.mutation_seq = self.mutation_seq.wrapping_add(1);
        self.save()
    }

    pub fn is_trusted(&self, device_id: DeviceId) -> bool {
        self.peers.get(&device_id).map(|p| !p.revoked).unwrap_or(false)
    }

    /// 清除被移除 **设备** 的墓碑。只允许在以下两种情形之一调用（ADR-0001）：
    /// 完成真实的 6 位**配对码**握手，或收到已鉴权群内可信设备同步的重新配对记录且经本机准入策略/人工审批通过。
    pub fn clear_revocation_on_re_pair(&mut self, device_id: DeviceId) -> Result<(), TransportError> {
        if let Some(peer) = self.peers.get_mut(&device_id)
            && peer.revoked
        {
            peer.revoked = false;
            self.mutation_seq = self.mutation_seq.wrapping_add(1);
            return self.save();
        }
        Ok(())
    }

    /// 仅在严格 mTLS 已验证对端完整 32 字节证书指纹后刷新地址缓存。
    pub fn update_addrs_verified(
        &mut self,
        device_id: DeviceId,
        addr: std::net::SocketAddr,
    ) -> Result<(), TransportError> {
        let Some(peer) = self.peers.get_mut(&device_id) else {
            return Err(crate::TransportError::Untrusted);
        };
        if peer.revoked {
            return Err(crate::TransportError::Untrusted);
        }
        let mut addrs = vec![addr];
        addrs.extend(peer.last_addrs.iter().copied().filter(|existing| *existing != addr));
        peer.last_addrs = dedup_addrs(addrs);
        self.mutation_seq = self.mutation_seq.wrapping_add(1);
        self.save()
    }

    pub fn trusted_fingerprints(&self) -> Vec<Fingerprint> {
        let mut fps: Vec<Fingerprint> =
            self.peers.values().filter(|peer| !peer.revoked).map(|peer| Fingerprint(peer.device_id.0)).collect();
        fps.sort_by_key(|fp| fp.0);
        fps
    }

    pub fn trusted_ids(&self) -> Vec<DeviceId> {
        let mut ids: Vec<DeviceId> = self.peers.values().filter(|p| !p.revoked).map(|p| p.device_id).collect();
        ids.sort_by_key(|id| id.0);
        ids
    }

    pub fn save(&mut self) -> Result<(), TransportError> {
        let mut disk_peers: Vec<DiskPeer> = self
            .peers
            .values()
            .map(|peer| DiskPeer {
                device_id: Fingerprint(peer.device_id.0).to_string(),
                display_name: peer.display_name.clone(),
                last_addrs: peer.last_addrs.iter().map(|addr| addr.to_string()).collect(),
                paired_at_unix: peer.paired_at_unix,
                revoked: peer.revoked,
            })
            .collect();
        disk_peers.sort_by(|a, b| a.device_id.cmp(&b.device_id));
        let disk = DiskFile { version: 1, peers: disk_peers };
        let bytes = serde_json::to_vec_pretty(&disk)
            .map_err(|e| TransportError::TrustStore(format!("serialize trust store: {e}")))?;
        match self.writer.write(&self.path, &bytes) {
            Ok(version) => {
                self.last_commit = version;
                self.submitted_mutation_seq = self.mutation_seq;
                self.last_submit_error = None;
                Ok(())
            }
            Err(err) => {
                self.last_submit_error = Some(err.to_string());
                Err(err)
            }
        }
    }

    /// 存在尚未被写盘器接受的内存变更或写盘线程存在未恢复错误时返回 `true`。
    pub fn is_dirty(&self) -> bool {
        self.submitted_mutation_seq < self.mutation_seq || self.writer.has_unrecovered_error()
    }

    /// 若存在未提交脏变更或上次写盘失败，则重新序列化完整当前快照提交；返回待确认句柄。
    pub fn retry_if_dirty(&mut self) -> Result<Option<PendingTrustWrite>, TransportError> {
        if self.is_dirty() {
            self.save()?;
            return Ok(Some(PendingTrustWrite { writer: self.writer.clone(), version: self.last_commit }));
        }
        if self.last_commit == 0 && self.mutation_seq == 0 {
            return Ok(None);
        }
        Ok(Some(PendingTrustWrite { writer: self.writer.clone(), version: self.last_commit }))
    }

    /// 等待最近一次 `save` 的版本真正落盘；若提交本身失败则返回提交错误，绝不等待旧版本误报成功。
    pub fn wait_committed(&self) -> Result<(), TransportError> {
        let pending = self.pending_commit()?;
        pending.wait()
    }

    /// 构造一个“在锁外等待版本落盘”的句柄；若最新变更尚未成功提交给写盘器，直接返回错误。
    pub fn pending_commit(&self) -> Result<PendingTrustWrite, TransportError> {
        if self.submitted_mutation_seq < self.mutation_seq {
            let reason =
                self.last_submit_error.clone().unwrap_or_else(|| "trust snapshot submission failed".to_string());
            return Err(TransportError::TrustStore(reason));
        }
        Ok(PendingTrustWrite { writer: self.writer.clone(), version: self.last_commit })
    }

    /// 上次提交的版本号（用于测试与诊断）。
    pub fn commit_version(&self) -> u64 {
        self.last_commit
    }

    /// 等待此前提交的写入全部落盘（若仍有未提交脏变更则直接报错）。
    pub fn flush(&self) -> Result<(), TransportError> {
        if self.submitted_mutation_seq < self.mutation_seq {
            let reason =
                self.last_submit_error.clone().unwrap_or_else(|| "trust snapshot submission failed".to_string());
            return Err(TransportError::TrustStore(reason));
        }
        self.writer.flush()
    }

    /// 把当前内存状态重新落盘一份快照（用于事件循环外的显式 flush 时机）。
    pub fn save_snapshot(&mut self) -> Result<(), TransportError> {
        self.save()
    }
}

impl std::fmt::Debug for TrustStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrustStore").field("path", &self.path).field("peers", &self.peers.len()).finish()
    }
}

fn dedup_addrs(addrs: Vec<std::net::SocketAddr>) -> Vec<std::net::SocketAddr> {
    let mut out = Vec::new();
    for addr in addrs {
        if !out.contains(&addr) {
            out.push(addr);
        }
    }
    out.truncate(8);
    out
}

fn replace_file(tmp_path: &Path, path: &Path) -> std::io::Result<()> {
    fs::rename(tmp_path, path)
}

/// 以「同目录临时文件 → `sync_all` → 原子 `rename`」方式落盘文件，避免断电或崩溃留下半截数据；
/// 失败时保留旧文件并清理临时文件。
///
/// 两个平台都直接依赖标准库 `fs::rename` 的原子替换语义：Unix 为 `rename(2)`（原子覆盖已存在目标），
/// Windows 上标准库实现调用 `MoveFileExW(..., MOVEFILE_REPLACE_EXISTING)`（同样原子覆盖已存在目标）。
pub fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    atomic_write_with_replace(path, bytes, replace_file)
}

/// 可注入替换步骤的原子写入实现（供测试模拟替换失败并验证旧文件完好、无 `.tmp` 残留）。
pub fn atomic_write_with_replace<F>(path: &Path, bytes: &[u8], replace: F) -> std::io::Result<()>
where
    F: FnOnce(&Path, &Path) -> std::io::Result<()>,
{
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let file_name = path.file_name().and_then(|name| name.to_str()).unwrap_or("state.json");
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
#[path = "trust_tests.rs"]
mod tests;
