//! 6 位**配对码**通道：动态导出、双端确认、超时与限流护栏。
//!
//! 配对码由本次 TLS 1.3 握手的 `export_keying_material` 结合双方完整证书指纹动态派生，
//! 只用于一次性人工核对；配对成功后立即丢弃，绝不进入业务输入通道。

use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use kvm_event::{DeviceId, OsKind};
use kvm_proto::{PairingFrame, WireMember};
use tokio::net::ToSocketAddrs;
use tokio::sync::Mutex;
use tokio::time::timeout;

pub use crate::pairing_guard::PairingGuard;
use crate::pairing_tls::TcpTlsPairingBackend;
use crate::transport_trait::{PairingBackend, PairingTransport, TransportContext};
use crate::trust::{SharedTrustStore, TrustedPeer, unix_now_secs};
use crate::{Identity, TransportError};

pub const PAIRING_EXPORTER_LABEL: &[u8] = b"EXPORTER-edgekvm-pairing-v1";
pub const DEFAULT_PAIRING_SESSION_TTL: Duration = Duration::from_secs(60);
pub const DEFAULT_PAIRING_COOLDOWN: Duration = Duration::from_secs(60);
pub const DEFAULT_MAX_PENDING_SESSIONS: usize = 4;
pub const DEFAULT_MAX_PENDING_PER_IP: usize = 1;
pub const DEFAULT_MAX_FAILURES: u32 = 3;
pub const PAIRING_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// 展示给用户核对的 6 位**配对码**（0..=999_999）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PairingCode(pub u32);

impl PairingCode {
    pub fn from_raw(raw: u32) -> Self {
        Self(raw % 1_000_000)
    }

    pub fn raw(self) -> u32 {
        self.0
    }

    pub fn formatted(self) -> String {
        format!("{:03} {:03}", self.0 / 1000, self.0 % 1000)
    }
}

impl fmt::Display for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.formatted())
    }
}

/// 将导出材料按大端整数取模得到 6 位配对码数值。
pub fn derive_code_raw(raw: [u8; 8]) -> u32 {
    (u64::from_be_bytes(raw) % 1_000_000) as u32
}

/// 导出上下文：双方完整 32 字节指纹按字典序排序后拼接成 64 字节。
pub fn pairing_context(local: DeviceId, peer: DeviceId) -> [u8; 64] {
    let (lo, hi) = if local.0 <= peer.0 { (local, peer) } else { (peer, local) };
    let mut context = [0u8; 64];
    context[..32].copy_from_slice(&lo.0);
    context[32..].copy_from_slice(&hi.0);
    context
}

#[derive(Debug, Clone)]
pub struct PairingConfig {
    pub session_ttl: Duration,
    pub max_pending_sessions: usize,
    pub max_pending_per_ip: usize,
    pub max_failures: u32,
    pub cooldown: Duration,
}

impl Default for PairingConfig {
    fn default() -> Self {
        Self {
            session_ttl: DEFAULT_PAIRING_SESSION_TTL,
            max_pending_sessions: DEFAULT_MAX_PENDING_SESSIONS,
            max_pending_per_ip: DEFAULT_MAX_PENDING_PER_IP,
            max_failures: DEFAULT_MAX_FAILURES,
            cooldown: DEFAULT_PAIRING_COOLDOWN,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LocalPairingInfo {
    pub display_name: String,
    pub os_kind: OsKind,
    pub tcp_port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingRole {
    Initiator,
    Responder,
}

/// 交给本机用户确认的挂起配对请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPairing {
    pub session_id: u64,
    pub peer_device_id: DeviceId,
    pub peer_name: String,
    pub peer_addr: SocketAddr,
    pub code: PairingCode,
    pub role: PairingRole,
}

impl PendingPairing {
    pub fn code_formatted(&self) -> String {
        self.code.formatted()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingOutcome {
    pub peer_device_id: DeviceId,
    pub peer_name: String,
    pub peer_addr: SocketAddr,
    pub code: PairingCode,
    pub members: Vec<WireMember>,
}

type PromptFuture = Pin<Box<dyn Future<Output = bool> + Send + 'static>>;
/// 异步回调：展示挂起配对请求并等待用户确认（默认应聚焦拒绝）。
pub type PairingPrompt = Arc<dyn Fn(PendingPairing) -> PromptFuture + Send + Sync>;

/// 配对通道监听端：所有入站连接先经过开关与限流检查，再进入隔离的配对握手。
///
/// 该独立监听器仅面向单连接/测试场景；生产多设备路径复用 [`PeerPool`](crate::PeerPool)
/// 的单端口配对分发（通过 [`PairingBackend`] 拨号与 [`pair_as_responder`] 应答）。
#[cfg(any(test, feature = "test-utils"))]
pub struct PairingServer {
    listener: Box<dyn crate::transport_trait::PairingListener>,
    local_id: DeviceId,
}

#[cfg(any(test, feature = "test-utils"))]
impl PairingServer {
    pub async fn bind(addr: impl ToSocketAddrs, identity: &Identity) -> Result<Self, TransportError> {
        let addr = tokio::net::lookup_host(addr)
            .await?
            .next()
            .ok_or_else(|| TransportError::InvalidAddress("bind address did not resolve".to_string()))?;
        let context = TransportContext {
            identity: Arc::new(identity.clone()),
            trusted: crate::TrustedSet::new(),
            handshake_timeout: PAIRING_HANDSHAKE_TIMEOUT,
        };
        let listener = TcpTlsPairingBackend::new().bind_pairing(addr, context).await?;
        Ok(Self { listener, local_id: identity.fingerprint.device_id() })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        self.listener.local_addr()
    }

    pub async fn accept_and_pair(
        &self,
        guard: &Arc<Mutex<PairingGuard>>,
        allow_discovery_and_pairing: &Arc<AtomicBool>,
        info: &LocalPairingInfo,
        config: &PairingConfig,
        trust: &SharedTrustStore,
        prompt: PairingPrompt,
    ) -> Result<PairingOutcome, TransportError> {
        let conn = self.listener.accept_pairing().await?;
        if !allow_discovery_and_pairing.load(Ordering::SeqCst) {
            drop(conn);
            return Err(TransportError::PairingDisabled);
        }
        let peer_addr = conn.peer_addr()?;
        let session_id = match guard.lock().await.try_begin(peer_addr.ip()) {
            Ok(id) => id,
            Err(e) => {
                drop(conn);
                return Err(e);
            }
        };
        let result = timeout(config.session_ttl, async {
            run_pairing(conn, self.local_id, info, trust, prompt, session_id, PairingRole::Responder).await
        })
        .await;
        let outcome = match result {
            Ok(inner) => inner,
            Err(_) => Err(TransportError::Timeout),
        };
        guard.lock().await.finish(session_id, outcome.is_ok());
        outcome
    }
}

/// 主动向指定地址发起 6 位配对码握手（默认使用 TCP+mTLS 配对后端）。
pub async fn pair_with_peer(
    addr: impl ToSocketAddrs,
    identity: &Identity,
    info: &LocalPairingInfo,
    config: &PairingConfig,
    trust: &SharedTrustStore,
    prompt: PairingPrompt,
) -> Result<PairingOutcome, TransportError> {
    let backend = TcpTlsPairingBackend::new();
    pair_with_backend(&backend, addr, identity, info, config, trust, prompt).await
}

/// 通过注入的 [`PairingBackend`] 主动向指定地址发起 6 位配对码握手。
pub async fn pair_with_backend(
    backend: &dyn PairingBackend,
    addr: impl ToSocketAddrs,
    identity: &Identity,
    info: &LocalPairingInfo,
    config: &PairingConfig,
    trust: &SharedTrustStore,
    prompt: PairingPrompt,
) -> Result<PairingOutcome, TransportError> {
    let addr = tokio::net::lookup_host(addr)
        .await?
        .next()
        .ok_or_else(|| TransportError::InvalidAddress("pairing address did not resolve".to_string()))?;
    let context = TransportContext {
        identity: Arc::new(identity.clone()),
        trusted: crate::TrustedSet::new(),
        handshake_timeout: PAIRING_HANDSHAKE_TIMEOUT,
    };
    let local_id = identity.fingerprint.device_id();
    let session_id = next_local_session_id();
    let conn = backend.dial_pairing(addr, context).await?;
    timeout(config.session_ttl, run_pairing(conn, local_id, info, trust, prompt, session_id, PairingRole::Initiator))
        .await
        .map_err(|_| TransportError::Timeout)?
}

/// Complete responder-side pairing on a pairing connection accepted from the
/// shared single listening port (ALPN `edgekvm-pair/1`).
#[allow(clippy::too_many_arguments)]
pub async fn pair_as_responder(
    conn: Box<dyn PairingTransport>,
    local_id: DeviceId,
    guard: &Arc<Mutex<PairingGuard>>,
    allow_discovery_and_pairing: &Arc<AtomicBool>,
    info: &LocalPairingInfo,
    config: &PairingConfig,
    trust: &SharedTrustStore,
    prompt: PairingPrompt,
) -> Result<PairingOutcome, TransportError> {
    let peer_addr = conn.peer_addr()?;
    if !allow_discovery_and_pairing.load(Ordering::SeqCst) {
        drop(conn);
        return Err(TransportError::PairingDisabled);
    }
    let session_id = match guard.lock().await.try_begin(peer_addr.ip()) {
        Ok(id) => id,
        Err(err) => {
            drop(conn);
            return Err(err);
        }
    };
    let result = timeout(
        config.session_ttl,
        run_pairing(conn, local_id, info, trust, prompt, session_id, PairingRole::Responder),
    )
    .await;
    let outcome = match result {
        Ok(inner) => inner,
        Err(_) => Err(TransportError::Timeout),
    };
    guard.lock().await.finish(session_id, outcome.is_ok());
    outcome
}

async fn run_pairing(
    mut conn: Box<dyn PairingTransport>,
    local_id: DeviceId,
    info: &LocalPairingInfo,
    trust: &SharedTrustStore,
    prompt: PairingPrompt,
    session_id: u64,
    role: PairingRole,
) -> Result<PairingOutcome, TransportError> {
    let peer_addr = conn.peer_addr()?;
    let peer_id = conn.peer_device_id()?;
    if peer_id == local_id {
        return Err(protocol("peer certificate fingerprint equals local fingerprint"));
    }

    conn.send_frame(&PairingFrame::PairingHello {
        device_id: local_id,
        display_name: info.display_name.clone(),
        os_kind: info.os_kind,
        tcp_port: info.tcp_port,
    })
    .await?;
    let peer_hello = match conn.recv_frame().await? {
        PairingFrame::PairingHello { device_id, display_name, os_kind, tcp_port } => {
            (device_id, display_name, os_kind, tcp_port)
        }
        _ => return Err(protocol("expected PairingHello")),
    };
    let (hello_id, peer_name, _peer_os, peer_port) = peer_hello;
    if hello_id != peer_id {
        return Err(protocol("PairingHello device_id does not match presented certificate"));
    }
    let peer_listen_addr = if peer_port > 0 { SocketAddr::new(peer_addr.ip(), peer_port) } else { peer_addr };

    let code = conn.derive_pairing_code(local_id, peer_id)?;
    let pending =
        PendingPairing { session_id, peer_device_id: peer_id, peer_name: peer_name.clone(), peer_addr, code, role };
    let local_accept = (prompt)(pending).await;

    conn.send_frame(&PairingFrame::PairingConfirm { accepted: local_accept }).await?;
    let peer_accept = match conn.recv_frame().await? {
        PairingFrame::PairingConfirm { accepted } => accepted,
        _ => return Err(protocol("expected PairingConfirm")),
    };
    if !local_accept || !peer_accept {
        return Err(TransportError::PairingRejected);
    }

    let members = vec![
        WireMember {
            device_id: local_id,
            display_name: info.display_name.clone(),
            revoked: false,
            last_addrs: Vec::new(),
        },
        WireMember {
            device_id: peer_id,
            display_name: peer_name.clone(),
            revoked: false,
            last_addrs: vec![peer_listen_addr.to_string()],
        },
    ];
    conn.send_frame(&PairingFrame::PairingComplete { accepted: true, members: members.clone() }).await?;
    let (peer_complete, peer_members) = match conn.recv_frame().await? {
        PairingFrame::PairingComplete { accepted, members } => (accepted, members),
        _ => return Err(protocol("expected PairingComplete")),
    };
    if !peer_complete {
        return Err(TransportError::PairingRejected);
    }

    // 只有双方确认且交换完成帧之后才原子写入信任名单。
    let record = TrustedPeer {
        device_id: peer_id,
        display_name: peer_name.clone(),
        last_addrs: vec![peer_listen_addr],
        paired_at_unix: unix_now_secs(),
        revoked: false,
    };
    {
        let mut store = crate::trust::write_trust_store(trust);
        store.clear_revocation_on_re_pair(peer_id)?;
        store.upsert_trusted(record)?;
    }
    drop(conn);

    Ok(PairingOutcome { peer_device_id: peer_id, peer_name, peer_addr: peer_listen_addr, code, members: peer_members })
}

fn protocol(detail: &str) -> TransportError {
    TransportError::Protocol(detail.to_string())
}

fn next_local_session_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(seed: u8) -> DeviceId {
        DeviceId([seed; 32])
    }

    #[test]
    fn pairing_code_derivation_matches_exporter_contract() {
        assert_eq!(derive_code_raw([0; 8]), 0);
        assert_eq!(PairingCode::from_raw(0).formatted(), "000 000");
        assert_eq!(derive_code_raw([0, 0, 0, 0, 0, 0x07, 0x5E, 0x65]), 482_917);
        assert_eq!(PairingCode::from_raw(482_917).formatted(), "482 917");
        assert_eq!(derive_code_raw([0xFF; 8]), 551_615);
        assert_eq!(PairingCode::from_raw(551_615).formatted(), "551 615");

        let a = device(1);
        let b = device(2);
        let ab = pairing_context(a, b);
        let ba = pairing_context(b, a);
        assert_eq!(ab, ba);
        assert_eq!(&ab[..32], &a.0);
        assert_eq!(&ab[32..], &b.0);
    }
}
