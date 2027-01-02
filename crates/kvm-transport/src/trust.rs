//! 持久化信任名单：以 **设备** 的证书 SHA-256 指纹（`DeviceId`）为主键，局域网地址只作可刷新缓存。
//!
//! - 持久化写入采用「同目录临时文件 → `sync_all` → 原子 `rename`」；
//! - 被移除的 **设备** 保留 `revoked` 墓碑记录，只有重新完成 6 位**配对码**握手才能清除墓碑
//!   （或在收到已鉴权群内可信设备同步的重新配对记录且经本机审批通过后触发）；
//! - 信任名单的 `RwLock` 若中毒绝不静默吞错或按“不信任/信任”敷衍返回，一律恢复内部状态并记录 `warn!` 告警。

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
}

impl TrustStore {
    /// 打开信任名单；文件不存在时视为空名单，损坏时返回错误而不是覆盖数据。
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, TransportError> {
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
        Ok(Self { path, peers })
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

    pub fn save(&self) -> Result<(), TransportError> {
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
        atomic_write(&self.path, &bytes)
            .map_err(|e| TransportError::TrustStore(format!("write {}: {e}", self.path.display())))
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

/// 以「同目录临时文件 → `sync_all` → 原子 `rename`」方式落盘文件，避免断电或崩溃留下半截数据。
pub fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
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

    #[cfg(windows)]
    {
        // Windows 的 rename 不能覆盖已存在文件；先移走旧文件再替换。
        if path.exists() {
            let _ = fs::remove_file(path);
        }
    }
    fs::rename(&tmp_path, path)?;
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
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_store_path(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("edgekvm-trust-{tag}-{}-{n}.json", std::process::id()))
    }

    fn peer(id: u8, addr: &str) -> TrustedPeer {
        TrustedPeer {
            device_id: DeviceId([id; 32]),
            display_name: format!("device-{id}"),
            last_addrs: vec![addr.parse().unwrap()],
            paired_at_unix: 100,
            revoked: false,
        }
    }

    #[test]
    fn persists_atomically_and_keeps_tombstone_until_re_pair() {
        let path = temp_store_path("tombstone");
        let mut store = TrustStore::open(&path).unwrap();
        store.upsert_trusted(peer(1, "192.168.1.5:24800")).unwrap();
        assert!(store.is_trusted(DeviceId([1; 32])));
        assert_eq!(store.trusted_fingerprints(), vec![Fingerprint([1; 32])]);
        assert!(path.exists());

        let reopened = TrustStore::open(&path).unwrap();
        assert!(reopened.is_trusted(DeviceId([1; 32])));

        store.revoke(DeviceId([1; 32])).unwrap();
        assert!(!store.is_trusted(DeviceId([1; 32])));
        assert!(store.trusted_fingerprints().is_empty());

        // 普通 upsert 不能静默复活墓碑。
        store.upsert_trusted(peer(1, "192.168.1.9:24800")).unwrap();
        assert!(!store.is_trusted(DeviceId([1; 32])));

        store.clear_revocation_on_re_pair(DeviceId([1; 32])).unwrap();
        assert!(store.is_trusted(DeviceId([1; 32])));

        assert!(store.update_addrs_verified(DeviceId([1; 32]), "192.168.1.77:24800".parse().unwrap()).is_ok());
        let p = store.peer(DeviceId([1; 32])).unwrap();
        assert_eq!(p.last_addrs[0], "192.168.1.77:24800".parse().unwrap());
        assert!(store.update_addrs_verified(DeviceId([9; 32]), "192.168.1.77:24800".parse().unwrap()).is_err());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn revoked_peer_address_cache_cannot_be_refreshed() {
        let path = temp_store_path("revoked-addr");
        let mut store = TrustStore::open(&path).unwrap();
        store.upsert_trusted(peer(2, "192.168.1.6:24800")).unwrap();
        store.revoke(DeviceId([2; 32])).unwrap();
        assert!(store.update_addrs_verified(DeviceId([2; 32]), "192.168.1.8:24800".parse().unwrap()).is_err());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn poison_recovery_logs_warning_on_read_and_write() {
        // 验证恢复分支确实记录 warn!，隔离使用捕获型 subscriber。
        #[derive(Clone, Default)]
        struct SharedBuf(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = SharedBuf::default();
        let writer_buf = buf.clone();
        let make_writer = move || writer_buf.clone();
        let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(make_writer).finish();

        let path = temp_store_path("poison-warn");
        let mut store = TrustStore::open(&path).unwrap();
        store.upsert_trusted(peer(4, "192.168.1.11:24800")).unwrap();
        let trust: SharedTrustStore = Arc::new(RwLock::new(store));
        let poison_target = trust.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poison_target.write().unwrap();
            panic!("intentional poison for warn log regression");
        })
        .join();
        tracing::subscriber::with_default(subscriber, || {
            assert!(read_trust_store(&trust).is_trusted(DeviceId([4; 32])));
            write_trust_store(&trust).revoke(DeviceId([4; 32])).unwrap();
        });
        let logs = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(
            logs.contains("WARN") && logs.contains("poisoned"),
            "expected poison recovery WARN logs, got: {logs:?}"
        );
        let _ = fs::remove_file(&path);
    }
}
