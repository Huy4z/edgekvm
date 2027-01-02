//! 后台引擎运行时封装（`DaemonRuntime`）与 `tokio::select!` 主事件循环。
//!
//! 所有内部状态字段均保持私有，仅通过 `DaemonRuntime::new` 与 `DaemonRuntime::run` 对外暴露窄边界。

mod actions;
mod events;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use kvm_core::PeerGroupEngine;
use kvm_event::DeviceId;
use kvm_platform::{
    DisplayGroupProvider, EdgeInputCapture, EdgePortalSegment, GrabMask as PlatformGrabMask, InputInjector,
    TextClipboard,
};
use kvm_transport::{LanDiscovery, PeerPool, SharedTrustStore};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, warn};

use crate::config::DaemonConfig;
use crate::daemon_clipboard::{ClipboardTaskEvent, LocalClipboardCache, spawn_receive_slow_link};
use crate::daemon_handle::DaemonCommand;
use crate::daemon_pairing::{PairingManager, PairingTaskEvent};
use crate::daemon_state::{DaemonEvent, LayoutConflictSummary, compute_local_edge_portals};

use self::events::DiscoveryScanMessage;

/// 装配到后台引擎的四项正交平台能力。
pub struct PlatformBundle<D, C, I, B> {
    pub display: D,
    pub capture: C,
    pub injector: I,
    pub clipboard: B,
}

pub(crate) fn lock_trust_read(trust: &SharedTrustStore) -> std::sync::RwLockReadGuard<'_, kvm_transport::TrustStore> {
    match trust.read() {
        Ok(guard) => guard,
        Err(poisoned) => {
            warn!("trust store read lock poisoned; recovering inner state");
            poisoned.into_inner()
        }
    }
}

pub(crate) fn lock_trust_write(trust: &SharedTrustStore) -> std::sync::RwLockWriteGuard<'_, kvm_transport::TrustStore> {
    match trust.write() {
        Ok(guard) => guard,
        Err(poisoned) => {
            warn!("trust store write lock poisoned; recovering inner state");
            poisoned.into_inner()
        }
    }
}

/// 构造 [`DaemonRuntime`] 所需的装配参数。
pub(crate) struct DaemonRuntimeInit<D, C, I, B> {
    pub(crate) config: DaemonConfig,
    pub(crate) local_id: DeviceId,
    pub(crate) engine: PeerGroupEngine,
    pub(crate) pool: Arc<PeerPool>,
    pub(crate) trust: SharedTrustStore,
    pub(crate) discovery: Arc<dyn LanDiscovery>,
    pub(crate) platform: PlatformBundle<D, C, I, B>,
    pub(crate) pairing: PairingManager,
    pub(crate) clipboard_tx: mpsc::UnboundedSender<ClipboardTaskEvent>,
    pub(crate) events_tx: broadcast::Sender<DaemonEvent>,
    pub(crate) started_at: Instant,
}

/// 后台引擎运行时状态：严格封装内部组件、状态机与平台句柄，不对外暴露内部字段。
pub(crate) struct DaemonRuntime<D, C, I, B> {
    config: DaemonConfig,
    local_id: DeviceId,
    engine: PeerGroupEngine,
    pool: Arc<PeerPool>,
    trust: SharedTrustStore,
    discovery: Arc<dyn LanDiscovery>,
    platform: PlatformBundle<D, C, I, B>,
    pairing: PairingManager,
    clipboard_cache: LocalClipboardCache,
    clipboard_tx: mpsc::UnboundedSender<ClipboardTaskEvent>,
    events_tx: broadcast::Sender<DaemonEvent>,
    last_grab: PlatformGrabMask,
    last_edge_portals: Vec<EdgePortalSegment>,
    recent_layout_conflict: Option<LayoutConflictSummary>,
    last_discovery_reconnect: Instant,
    discovery_reconnect_inflight: bool,
}

impl<D, C, I, B> DaemonRuntime<D, C, I, B>
where
    D: DisplayGroupProvider,
    C: EdgeInputCapture,
    I: InputInjector,
    B: TextClipboard,
{
    pub(crate) fn new(mut init: DaemonRuntimeInit<D, C, I, B>) -> Self {
        let initial_edge_portals = compute_local_edge_portals(
            init.engine.workspace(),
            &init.local_id,
            init.engine.routing().focus_locked,
            init.engine.switches().can_share_outbound(),
        );
        let _ = init.platform.capture.update_edge_portals(&initial_edge_portals);
        Self {
            config: init.config,
            local_id: init.local_id,
            engine: init.engine,
            pool: init.pool,
            trust: init.trust,
            discovery: init.discovery,
            platform: init.platform,
            pairing: init.pairing,
            clipboard_cache: LocalClipboardCache::default(),
            clipboard_tx: init.clipboard_tx,
            events_tx: init.events_tx,
            last_grab: PlatformGrabMask::NONE,
            last_edge_portals: initial_edge_portals,
            recent_layout_conflict: None,
            last_discovery_reconnect: init.started_at,
            discovery_reconnect_inflight: false,
        }
    }

    pub(crate) async fn run(
        mut self,
        mut cmd_rx: mpsc::Receiver<DaemonCommand>,
        mut pairing_rx: mpsc::UnboundedReceiver<PairingTaskEvent>,
        mut clipboard_rx: mpsc::UnboundedReceiver<ClipboardTaskEvent>,
    ) -> Result<()> {
        let (disc_tx, mut disc_rx) = mpsc::unbounded_channel::<DiscoveryScanMessage>();
        let mut tick = tokio::time::interval(self.config.tick_interval.max(Duration::from_millis(10)));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let pool = self.pool.clone();
        let mut clipboard_watch_enabled = true;

        loop {
            tokio::select! {
                biased;
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(cmd) => {
                            if self.handle_command(cmd).await {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                ev = self.platform.capture.next_event() => {
                    match ev {
                        Ok(ev) => self.handle_capture_event(ev).await,
                        Err(err) => {
                            warn!(error = %err, "capture stream ended; triggering emergency escape");
                            let now = Instant::now();
                            let actions = self.engine.emergency_escape(now);
                            self.apply_actions(actions, now).await;
                            let _ = self.platform.injector.release_all();
                            break;
                        }
                    }
                }
                peer_ev = pool.next_event() => {
                    let Some(peer_ev) = peer_ev else { break; };
                    self.handle_peer_event(peer_ev).await;
                }
                frame = pool.recv_frame() => {
                    let Some((from, frame)) = frame else { break; };
                    self.handle_peer_frame(from, frame).await;
                }
                slow = pool.next_slow() => {
                    if let Some(link) = slow {
                        spawn_receive_slow_link(link, self.clipboard_tx.clone());
                    }
                }
                conn = pool.next_pairing() => {
                    if let Some(conn) = conn {
                        self.pairing.spawn_responder(conn);
                    }
                }
                pe = pairing_rx.recv() => {
                    if let Some(pe) = pe {
                        self.handle_pairing_event(pe).await;
                    }
                }
                ce = clipboard_rx.recv() => {
                    if let Some(ce) = ce {
                        self.handle_clipboard_task_event(ce, &disc_tx).await;
                    }
                }
                dg = self.platform.display.next_change() => {
                    if let Ok(new_group) = dg {
                        self.handle_display_group_change(new_group).await;
                    }
                }
                clip = self.platform.clipboard.next_change(), if clipboard_watch_enabled => {
                    if !self.handle_local_clipboard_change(clip).await {
                        clipboard_watch_enabled = false;
                    }
                }
                report = disc_rx.recv() => {
                    self.discovery_reconnect_inflight = false;
                    match report {
                        Some(Ok(report)) => self.handle_discovery_report(report),
                        Some(Err(err)) => debug!(error = %err, "background discovery reconnect scan failed"),
                        None => {}
                    }
                }
                _ = tick.tick() => {
                    self.maybe_trigger_discovery_reconnect(&disc_tx);
                }
            }
        }

        self.shutdown_cleanup().await;
        Ok(())
    }
}
