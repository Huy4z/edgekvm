#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

pub mod pool;

use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use kvm_proto::{DeviceId, OsKind};
use kvm_transport::{
    Identity, LocalPairingInfo, PairingConfig, PairingGuard, PairingOutcome, PairingPrompt, PairingServer,
    PendingPairing, SharedTrustStore, TrustStore, TrustedPeer, pair_with_peer,
};
use tokio::sync::{Mutex, mpsc, oneshot};

pub fn temp_path(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("edgekvm-test-{tag}-{}-{n}.json", std::process::id()))
}

pub fn trust_store(tag: &str) -> SharedTrustStore {
    Arc::new(RwLock::new(TrustStore::open(temp_path(tag)).unwrap()))
}

pub fn device_id(identity: &Identity) -> DeviceId {
    identity.fingerprint.device_id()
}

pub fn pairing_info(name: &str, tcp_port: u16) -> LocalPairingInfo {
    LocalPairingInfo { display_name: name.to_string(), os_kind: OsKind::Linux, tcp_port }
}

pub fn seed_trusted(trust: &SharedTrustStore, peer_id: DeviceId, name: &str, addrs: Vec<SocketAddr>) {
    trust
        .write()
        .unwrap()
        .upsert_trusted(TrustedPeer {
            device_id: peer_id,
            display_name: name.to_string(),
            last_addrs: addrs,
            paired_at_unix: 1,
            revoked: false,
        })
        .unwrap();
}

pub fn fixed_prompt(accept: bool) -> PairingPrompt {
    Arc::new(move |_pending| {
        let fut: Pin<Box<dyn Future<Output = bool> + Send + 'static>> = Box::pin(async move { accept });
        fut
    })
}

pub fn hanging_prompt() -> PairingPrompt {
    Arc::new(|_pending| {
        let fut: Pin<Box<dyn Future<Output = bool> + Send + 'static>> = Box::pin(std::future::pending::<bool>());
        fut
    })
}

pub fn recording_prompt(accept: bool) -> (PairingPrompt, mpsc::UnboundedReceiver<PendingPairing>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let prompt = Arc::new(move |pending: PendingPairing| {
        let tx = tx.clone();
        let fut: Pin<Box<dyn Future<Output = bool> + Send + 'static>> = Box::pin(async move {
            let _ = tx.send(pending);
            accept
        });
        fut
    });
    (prompt, rx)
}

pub struct PromptController {
    rx: mpsc::UnboundedReceiver<(PendingPairing, oneshot::Sender<bool>)>,
    last: Option<oneshot::Sender<bool>>,
}

impl PromptController {
    pub async fn next(&mut self) -> PendingPairing {
        let (pending, responder) = self.rx.recv().await.expect("prompt channel closed");
        self.last = Some(responder);
        pending
    }

    pub fn decide(&mut self, accept: bool) {
        self.last.take().expect("no pending prompt decision").send(accept).expect("prompt dropped");
    }
}

pub fn manual_prompt() -> (PairingPrompt, PromptController) {
    let (tx, rx) = mpsc::unbounded_channel::<(PendingPairing, oneshot::Sender<bool>)>();
    let prompt = Arc::new(move |pending: PendingPairing| {
        let tx = tx.clone();
        let fut: Pin<Box<dyn Future<Output = bool> + Send + 'static>> = Box::pin(async move {
            let (decision_tx, decision_rx) = oneshot::channel();
            if tx.send((pending, decision_tx)).is_err() {
                return false;
            }
            decision_rx.await.unwrap_or(false)
        });
        fut
    });
    (prompt, PromptController { rx, last: None })
}

/// 用真实回环配对通道完成一次自动确认配对，返回 (响应方结果, 发起方结果)。
pub async fn complete_pairing(
    server_id: &Identity,
    client_id: &Identity,
    server_trust: &SharedTrustStore,
    client_trust: &SharedTrustStore,
    server_name: &str,
    client_name: &str,
) -> (PairingOutcome, PairingOutcome) {
    let server = PairingServer::bind("127.0.0.1:0", server_id).await.unwrap();
    let addr = server.local_addr().unwrap();
    let config = PairingConfig { session_ttl: Duration::from_secs(5), ..Default::default() };
    let guard = Arc::new(Mutex::new(PairingGuard::new(&config)));
    let allow = Arc::new(AtomicBool::new(true));
    let server_info = pairing_info(server_name, 24800);
    let client_info = pairing_info(client_name, 24800);
    let server_fut = async {
        server.accept_and_pair(&guard, &allow, &server_info, &config, server_trust, fixed_prompt(true)).await.unwrap()
    };
    let client_fut = pair_with_peer(addr, client_id, &client_info, &config, client_trust, fixed_prompt(true));
    let (server_outcome, client_outcome) = tokio::join!(server_fut, client_fut);
    (server_outcome, client_outcome.unwrap())
}
