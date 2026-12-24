//! 缓存地址优先重连；失败时回退到局域网发现寻回，并只在严格 mTLS 验证后刷新地址缓存。

use std::net::SocketAddr;
use std::time::Duration;

use kvm_proto::DeviceId;

use crate::discovery::LanDiscovery;
use crate::trust::SharedTrustStore;
use crate::{Connection, Fingerprint, Identity, TlsSetup, TransportError, connect};

pub struct ReconnectOutcome {
    pub connection: Connection,
    pub peer_addr: SocketAddr,
    pub refreshed_addr: bool,
}

/// 已信任设备重连：
/// 1. 依次尝试信任名单里缓存的 `last_addrs`（严格 `edgekvm/1` mTLS）；
/// 2. 全部失败则发起局域网发现探测（关闭配对开关时只发可信寻回探测）；
/// 3. 对发现到的候选地址再次走严格 mTLS，完整 32 字节指纹匹配后才刷新 `TrustStore`。
pub async fn reconnect_with_discovery(
    identity: &Identity,
    trust: &SharedTrustStore,
    peer_id: DeviceId,
    discovery: &dyn LanDiscovery,
    scan_timeout: Duration,
) -> Result<ReconnectOutcome, TransportError> {
    let (cached, peer_fp) = {
        let store = trust.read().map_err(|_| TransportError::TrustStore("trust store lock poisoned".to_string()))?;
        if !store.is_trusted(peer_id) {
            return Err(TransportError::Untrusted);
        }
        let peer = store.peer(peer_id).ok_or(TransportError::Untrusted)?;
        (peer.last_addrs.clone(), Fingerprint::from_device_id(peer_id))
    };
    let tls = TlsSetup::new(identity, &[peer_fp])?;
    let mut last_err = None;

    for addr in &cached {
        match connect(*addr, &tls).await {
            Ok(conn) if conn.peer_fingerprint == Some(peer_fp) => {
                let moved_to_front = cached.first().copied() != Some(*addr);
                if moved_to_front {
                    let mut store = trust
                        .write()
                        .map_err(|_| TransportError::TrustStore("trust store lock poisoned".to_string()))?;
                    store.update_addrs_verified(peer_id, *addr)?;
                }
                return Ok(ReconnectOutcome { connection: conn, peer_addr: *addr, refreshed_addr: moved_to_front });
            }
            Ok(_) => last_err = Some(TransportError::Untrusted),
            Err(e) => last_err = Some(e),
        }
    }

    let report = discovery.scan(scan_timeout).await?;
    for peer in report.peers.into_iter().filter(|peer| peer.device_id == peer_id) {
        let candidate = peer.socket_addr();
        match connect(candidate, &tls).await {
            Ok(conn) if conn.peer_fingerprint == Some(peer_fp) => {
                let mut store =
                    trust.write().map_err(|_| TransportError::TrustStore("trust store lock poisoned".to_string()))?;
                store.update_addrs_verified(peer_id, candidate)?;
                return Ok(ReconnectOutcome { connection: conn, peer_addr: candidate, refreshed_addr: true });
            }
            Ok(_) => last_err = Some(TransportError::Untrusted),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or(TransportError::Untrusted))
}
