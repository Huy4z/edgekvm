//! 缓存地址优先重连；失败时回退到局域网发现寻回，并只在严格 mTLS 验证后刷新地址缓存。
//!
//! 面向单连接测试/诊断调用方，复用统一 [`TransportBackend`] / [`TcpTlsBackend`] 拨号路径；
//! 返回的 `connection` 是已完成 `edgekvm/1` 严格 mTLS 与指纹核验的 [`PeerTransport`] 字节流。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kvm_event::DeviceId;

use crate::discovery::LanDiscovery;
use crate::peer_listener::TcpTlsBackend;
use crate::transport_trait::{PeerTransport, TransportBackend, TransportContext, TrustedSet};
use crate::trust::{SharedTrustStore, read_trust_store, write_trust_store};
use crate::{DEFAULT_HANDSHAKE_TIMEOUT, Fingerprint, Identity, TransportError};

pub struct ReconnectOutcome {
    pub connection: Box<dyn PeerTransport>,
    pub peer_addr: SocketAddr,
    pub refreshed_addr: bool,
}

/// 已信任设备重连：
/// 1. 依次尝试信任名单里缓存的 `last_addrs`（通过 [`TcpTlsBackend`] 走严格 `edgekvm/1` mTLS）；
/// 2. 全部失败则发起局域网发现探测（关闭配对开关时只发可信寻回探测）；
/// 3. 对发现到的候选地址再次走严格 mTLS，完整 32 字节指纹与 `peer_id` 匹配后才刷新 `TrustStore`。
pub async fn reconnect_with_discovery(
    identity: &Identity,
    trust: &SharedTrustStore,
    peer_id: DeviceId,
    discovery: &dyn LanDiscovery,
    scan_timeout: Duration,
) -> Result<ReconnectOutcome, TransportError> {
    let backend = TcpTlsBackend::new();
    reconnect_with_backend(&backend, identity, trust, peer_id, discovery, scan_timeout).await
}

/// 通过指定 [`TransportBackend`] 执行缓存地址优先 + 发现寻回重连。
pub async fn reconnect_with_backend(
    backend: &dyn TransportBackend,
    identity: &Identity,
    trust: &SharedTrustStore,
    peer_id: DeviceId,
    discovery: &dyn LanDiscovery,
    scan_timeout: Duration,
) -> Result<ReconnectOutcome, TransportError> {
    let (cached, peer_fp) = {
        let store = read_trust_store(trust);
        if !store.is_trusted(peer_id) {
            return Err(TransportError::Untrusted);
        }
        let peer = store.peer(peer_id).ok_or(TransportError::Untrusted)?;
        (peer.last_addrs.clone(), Fingerprint::from_device_id(peer_id))
    };
    let context = TransportContext {
        identity: Arc::new(identity.clone()),
        trusted: TrustedSet::from_fingerprints([peer_fp]),
        handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
    };
    let mut last_err = None;

    for addr in &cached {
        match backend.dial_fast(*addr, peer_id, context.clone()).await {
            Ok(connection) => {
                let moved_to_front = cached.first().copied() != Some(*addr);
                if moved_to_front {
                    write_trust_store(trust).update_addrs_verified(peer_id, *addr)?;
                }
                return Ok(ReconnectOutcome { connection, peer_addr: *addr, refreshed_addr: moved_to_front });
            }
            Err(e) => last_err = Some(e),
        }
    }

    let report = discovery.scan(scan_timeout).await?;
    for peer in report.peers.into_iter().filter(|peer| peer.device_id == peer_id) {
        let candidate = peer.socket_addr();
        match backend.dial_fast(candidate, peer_id, context.clone()).await {
            Ok(connection) => {
                write_trust_store(trust).update_addrs_verified(peer_id, candidate)?;
                return Ok(ReconnectOutcome { connection, peer_addr: candidate, refreshed_addr: true });
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or(TransportError::Untrusted))
}
