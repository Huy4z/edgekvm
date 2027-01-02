//! 后台引擎运行时封装（`DaemonRuntime`）与 `tokio::select!` 主事件循环。
//!
//! 所有内部状态字段均保持私有，仅通过 `DaemonRuntime::new` 与 `DaemonRuntime::run` 对外暴露窄边界。
//! 剪贴板由独立 actor 持有，状态与信任库均走单写者异步落盘执行器，主事件循环永不阻塞写盘。

mod actions;
mod events;
mod ops;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use kvm_core::PeerGroupEngine;
use kvm_event::DeviceId;
use kvm_platform::{
    DisplayGroupProvider, EdgeInputCapture, EdgePortalSegment, GrabMask as PlatformGrabMask, InputInjector,
};
use kvm_transport::{LanDiscovery, PeerPool, SharedTrustStore};
use tokio::sync::{Semaphore, broadcast, mpsc};
use tracing::{debug, warn};

use crate::config::DaemonConfig;
use crate::daemon_clipboard::{
    ClipboardActorEvent, ClipboardBackend, ClipboardTaskEvent, LocalClipboardCache, spawn_receive_slow_link,
};
use crate::daemon_handle::DaemonCommand;
use crate::daemon_pairing::{PairingManager, PairingTaskEvent};
use crate::daemon_state::{DaemonEvent, LayoutConflictSummary, compute_local_edge_portals};
use crate::daemon_trust::maybe_retry_dirty_trust;
pub(crate) use crate::daemon_trust::{lock_trust_read, lock_trust_write};
use crate::persist::StatePersister;

use self::events::DiscoveryScanMessage;

pub(crate) const MAX_CONCURRENT_PERSIST_CONFIRMS: usize = 32;

/// 装配到后台引擎的四项正交平台能力。
pub struct PlatformBundle<D, C, I, B> {
    pub display: D,
    pub capture: C,
    pub injector: I,
    pub clipboard: B,
}

/// 运行期使用的平台能力集合（剪贴板已移交给独立 actor）。
pub(crate) struct RuntimePlatform<D, C, I> {
    pub(crate) display: D,
    pub(crate) capture: C,
    pub(crate) injector: I,
}

/// 构造 [`DaemonRuntime`] 所需的装配参数。
pub(crate) struct DaemonRuntimeInit<D, C, I> {
    pub(crate) config: DaemonConfig,
    pub(crate) local_id: DeviceId,
    pub(crate) engine: PeerGroupEngine,
    pub(crate) pool: Arc<PeerPool>,
    pub(crate) trust: SharedTrustStore,
    pub(crate) discovery: Arc<dyn LanDiscovery>,
    pub(crate) platform: RuntimePlatform<D, C, I>,
    pub(crate) clipboard: ClipboardBackend,
    pub(crate) pairing: PairingManager,
    pub(crate) clipboard_tx: mpsc::UnboundedSender<ClipboardTaskEvent>,
    pub(crate) events_tx: broadcast::Sender<DaemonEvent>,
    pub(crate) persister: StatePersister,
    pub(crate) started_at: Instant,
}

/// 后台引擎运行时状态：严格封装内部组件、状态机与平台句柄，不对外暴露内部字段。
pub(crate) struct DaemonRuntime<D, C, I> {
    config: DaemonConfig,
    local_id: DeviceId,
    engine: PeerGroupEngine,
    pool: Arc<PeerPool>,
    trust: SharedTrustStore,
    discovery: Arc<dyn LanDiscovery>,
    platform: RuntimePlatform<D, C, I>,
    /// 剪贴板后端 actor 句柄（异步、保序、有界写入，配置更新原子无阻塞）。
    clipboard: ClipboardBackend,
    pairing: PairingManager,
    clipboard_cache: LocalClipboardCache,
    clipboard_tx: mpsc::UnboundedSender<ClipboardTaskEvent>,
    events_tx: broadcast::Sender<DaemonEvent>,
    /// 单路径、单写者异步落盘执行器：`persist_state()` 只入队，不阻塞事件循环。
    persister: StatePersister,
    /// 有界信任持久化确认任务许可，防止慢磁盘下派生无界等待任务。
    persist_confirm_sem: Arc<Semaphore>,
    last_grab: PlatformGrabMask,
    last_edge_portals: Vec<EdgePortalSegment>,
    recent_layout_conflict: Option<LayoutConflictSummary>,
    last_discovery_reconnect: Instant,
    discovery_reconnect_inflight: bool,
}

impl<D, C, I> DaemonRuntime<D, C, I>
where
    D: DisplayGroupProvider,
    C: EdgeInputCapture,
    I: InputInjector,
{
    pub(crate) fn new(mut init: DaemonRuntimeInit<D, C, I>) -> Self {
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
            clipboard: init.clipboard,
            pairing: init.pairing,
            clipboard_cache: LocalClipboardCache::default(),
            clipboard_tx: init.clipboard_tx,
            events_tx: init.events_tx,
            persister: init.persister,
            persist_confirm_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_PERSIST_CONFIRMS)),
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
        mut clipboard_actor_rx: mpsc::Receiver<ClipboardActorEvent>,
    ) -> Result<()> {
        let (disc_tx, mut disc_rx) = mpsc::unbounded_channel::<DiscoveryScanMessage>();
        let mut tick = tokio::time::interval(self.config.tick_interval.max(Duration::from_millis(10)));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let pool = self.pool.clone();
        let mut clipboard_actor_alive = true;
        let mut shutdown_reply = None;

        loop {
            tokio::select! {
                biased;
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(cmd) => {
                            if let Some(reply) = self.handle_command(cmd).await {
                                shutdown_reply = Some(reply);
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
                clip_event = clipboard_actor_rx.recv(), if clipboard_actor_alive => {
                    match clip_event {
                        Some(event) => self.handle_clipboard_actor_event(event).await,
                        None => clipboard_actor_alive = false,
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
                    maybe_retry_dirty_trust(&self.trust);
                    self.maybe_trigger_discovery_reconnect(&disc_tx);
                }
            }
        }

        self.shutdown_cleanup(shutdown_reply).await;
        Ok(())
    }
}
