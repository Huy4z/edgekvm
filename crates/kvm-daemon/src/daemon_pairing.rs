//! 后台引擎的 6 位配对码会话管理（发起方与应答方均通过单端口 ALPN 隔离通道）。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::{Result, anyhow};
use kvm_proto::DeviceId;
use kvm_transport::{
    Identity, LanDiscovery, LocalPairingInfo, PairingConfig, PairingGuard, PairingOutcome, PairingPrompt,
    PairingTransport, PendingPairing, SharedTrustStore, pair_as_responder, pair_with_peer,
};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};

use crate::config::device_id_to_hex;
use crate::daemon_state::{PairingDirection, PairingSessionSummary};

pub(crate) enum PairingTaskEvent {
    PromptReady {
        summary: PairingSessionSummary,
        decision_tx: oneshot::Sender<bool>,
        ready_tx: Option<oneshot::Sender<()>>,
    },
    Completed {
        session_id: u64,
        outcome: PairingOutcome,
    },
    Failed {
        session_id: u64,
        reason: String,
    },
}

struct ActivePairing {
    summary: PairingSessionSummary,
    decision_tx: Option<oneshot::Sender<bool>>,
}

/// 管理挂起的 6 位配对码会话，协调后台异步握手任务与上层控制确认。
pub(crate) struct PairingManager {
    identity: Arc<Identity>,
    local_info: LocalPairingInfo,
    config: PairingConfig,
    guard: Arc<AsyncMutex<PairingGuard>>,
    allow_discovery_and_pairing: Arc<AtomicBool>,
    trust: SharedTrustStore,
    event_tx: mpsc::UnboundedSender<PairingTaskEvent>,
    next_session_id: Arc<AtomicU64>,
    pending: HashMap<u64, ActivePairing>,
}

impl PairingManager {
    pub(crate) fn new(
        identity: Arc<Identity>,
        local_info: LocalPairingInfo,
        config: PairingConfig,
        allow_discovery_and_pairing: Arc<AtomicBool>,
        trust: SharedTrustStore,
        event_tx: mpsc::UnboundedSender<PairingTaskEvent>,
    ) -> Self {
        let guard = Arc::new(AsyncMutex::new(PairingGuard::new(&config)));
        Self {
            identity,
            local_info,
            config,
            guard,
            allow_discovery_and_pairing,
            trust,
            event_tx,
            next_session_id: Arc::new(AtomicU64::new(1)),
            pending: HashMap::new(),
        }
    }

    pub(crate) fn set_allow_discovery_and_pairing(&self, allow: bool) {
        self.allow_discovery_and_pairing.store(allow, Ordering::SeqCst);
    }

    pub(crate) fn pending_summaries(&self) -> Vec<PairingSessionSummary> {
        let mut out: Vec<PairingSessionSummary> = self.pending.values().map(|p| p.summary.clone()).collect();
        out.sort_by_key(|s| s.session_id);
        out
    }

    pub(crate) fn on_prompt_ready(&mut self, summary: PairingSessionSummary, decision_tx: oneshot::Sender<bool>) {
        self.pending.insert(summary.session_id, ActivePairing { summary, decision_tx: Some(decision_tx) });
    }

    pub(crate) fn respond(&mut self, session_id: u64, accept: bool) -> Result<()> {
        let Some(entry) = self.pending.get_mut(&session_id) else {
            return Err(anyhow!("pairing session {session_id} not found"));
        };
        let Some(tx) = entry.decision_tx.take() else {
            return Err(anyhow!("pairing session {session_id} already answered"));
        };
        tx.send(accept).map_err(|_| anyhow!("pairing session {session_id} already closed"))
    }

    pub(crate) fn finish_session(&mut self, session_id: u64) {
        self.pending.remove(&session_id);
    }

    /// 作为发起方连接目标地址并派生 6 位配对码；握手完成且生成配对码后立即通过 `reply` 返回。
    pub(crate) fn spawn_initiator(
        &self,
        target: String,
        discovery: Arc<dyn LanDiscovery>,
        default_port: u16,
        reply: oneshot::Sender<Result<PairingSessionSummary>>,
    ) {
        let identity = self.identity.clone();
        let info = self.local_info.clone();
        let config = self.config.clone();
        let trust = self.trust.clone();
        let event_tx = self.event_tx.clone();
        let next_session_id = self.next_session_id.clone();

        tokio::spawn(async move {
            let addrs = match discovery.resolve_manual(&target, default_port).await {
                Ok(addrs) => addrs,
                Err(err) => {
                    let _ = reply.send(Err(anyhow!("failed to resolve pairing target {target:?}: {err}")));
                    return;
                }
            };
            let reply_slot = Arc::new(std::sync::Mutex::new(Some(reply)));
            let session_slot = Arc::new(AtomicU64::new(0));
            let mut last_err = None;

            for addr in addrs {
                let prompt = make_prompt(
                    event_tx.clone(),
                    Some(reply_slot.clone()),
                    session_slot.clone(),
                    next_session_id.clone(),
                );
                match pair_with_peer(addr, &identity, &info, &config, &trust, prompt).await {
                    Ok(outcome) => {
                        let session_id = session_slot.load(Ordering::SeqCst);
                        let _ = event_tx.send(PairingTaskEvent::Completed { session_id, outcome });
                        return;
                    }
                    Err(err) => {
                        let session_id = session_slot.load(Ordering::SeqCst);
                        if session_id != 0 {
                            let _ = event_tx.send(PairingTaskEvent::Failed { session_id, reason: err.to_string() });
                            return;
                        }
                        last_err = Some(err);
                    }
                }
            }

            let err_msg = last_err.map(|e| e.to_string()).unwrap_or_else(|| "no reachable address".to_string());
            if let Some(reply) = take_reply(&reply_slot) {
                let _ = reply.send(Err(anyhow!("pairing handshake failed: {err_msg}")));
            }
        });
    }

    /// 作为应答方处理单端口 ALPN 分发过来的入站配对连接。
    pub(crate) fn spawn_responder(&self, conn: Box<dyn PairingTransport>) {
        let local_id: DeviceId = self.identity.fingerprint.device_id();
        let guard = self.guard.clone();
        let allow = self.allow_discovery_and_pairing.clone();
        let info = self.local_info.clone();
        let config = self.config.clone();
        let trust = self.trust.clone();
        let event_tx = self.event_tx.clone();
        let next_session_id = self.next_session_id.clone();

        tokio::spawn(async move {
            let session_slot = Arc::new(AtomicU64::new(0));
            let prompt = make_prompt(event_tx.clone(), None, session_slot.clone(), next_session_id);
            let result = pair_as_responder(conn, local_id, &guard, &allow, &info, &config, &trust, prompt).await;
            let session_id = session_slot.load(Ordering::SeqCst);
            match result {
                Ok(outcome) => {
                    let _ = event_tx.send(PairingTaskEvent::Completed { session_id, outcome });
                }
                Err(err) => {
                    if session_id != 0 {
                        let _ = event_tx.send(PairingTaskEvent::Failed { session_id, reason: err.to_string() });
                    }
                }
            }
        });
    }
}

fn alloc_session_id(counter: &AtomicU64) -> u64 {
    loop {
        let id = counter.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

fn summarize_pending(session_id: u64, p: &PendingPairing) -> PairingSessionSummary {
    PairingSessionSummary {
        session_id,
        peer_device_id: p.peer_device_id,
        peer_device_id_hex: device_id_to_hex(&p.peer_device_id),
        peer_name: p.peer_name.clone(),
        peer_addr: p.peer_addr,
        code: p.code_formatted(),
        code_formatted: p.code_formatted(),
        role: PairingDirection::from(p.role),
    }
}

type PairingReplySlot = Arc<std::sync::Mutex<Option<oneshot::Sender<Result<PairingSessionSummary>>>>>;

fn take_reply(slot: &PairingReplySlot) -> Option<oneshot::Sender<Result<PairingSessionSummary>>> {
    slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
}

fn make_prompt(
    event_tx: mpsc::UnboundedSender<PairingTaskEvent>,
    reply_slot: Option<PairingReplySlot>,
    session_slot: Arc<AtomicU64>,
    next_session_id: Arc<AtomicU64>,
) -> PairingPrompt {
    Arc::new(move |pending: PendingPairing| {
        let event_tx = event_tx.clone();
        let reply_slot = reply_slot.clone();
        let session_slot = session_slot.clone();
        let next_session_id = next_session_id.clone();
        Box::pin(async move {
            let session_id = alloc_session_id(&next_session_id);
            session_slot.store(session_id, Ordering::SeqCst);
            let summary = summarize_pending(session_id, &pending);
            let (decision_tx, decision_rx) = oneshot::channel();
            let (ready_tx, ready_rx) = oneshot::channel();
            let prompt_event =
                PairingTaskEvent::PromptReady { summary: summary.clone(), decision_tx, ready_tx: Some(ready_tx) };
            if event_tx.send(prompt_event).is_err() {
                if let Some(slot) = reply_slot
                    && let Some(reply) = take_reply(&slot)
                {
                    let _ = reply.send(Err(anyhow!("daemon closed during pairing")));
                }
                return false;
            }
            // 等待事件循环把会话登记进挂起列表后再返回摘要，避免调用方立刻确认时撞上竞态。
            if ready_rx.await.is_err() {
                if let Some(slot) = reply_slot
                    && let Some(reply) = take_reply(&slot)
                {
                    let _ = reply.send(Err(anyhow!("daemon closed during pairing")));
                }
                return false;
            }
            if let Some(slot) = reply_slot
                && let Some(reply) = take_reply(&slot)
            {
                let _ = reply.send(Ok(summary));
            }
            decision_rx.await.unwrap_or(false)
        })
    })
}

pub(crate) fn parse_peer_addrs(raw: &[String]) -> Vec<SocketAddr> {
    raw.iter().filter_map(|s| s.parse::<SocketAddr>().ok()).collect()
}
