//! 多设备对等后台引擎装配与 `tokio::select!` 主事件循环。
//!
//! 关键约束：
//! - 剪贴板 actor 放到所有可失败启动步骤之后再派生，避免半初始化泄漏；
//! - `clipboard_actor_rx` 保持持续可用，确保即使 `next_change` 终止报错也能回收 `WriteDone` / `WriteSkipped`；
//! - 周期滴答自动重试未落盘脏信任快照；
//! - 关停路径在完成剪贴板停止、状态 `flush_async` 与信任 `retry_and_flush_trust_async` 后才回复调用方并透传失败。

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use kvm_core::{LocalClipboardOutcome, PeerGroupEngine};
use kvm_platform::{
    DisplayGroupProvider, EdgeInputCapture, GrabMask as PlatformGrabMask, InputInjector, PlatformError, TextClipboard,
};
use kvm_proto::{DeviceId, WireMember};
use kvm_transport::{
    AsyncTrustWriter, DiscoveryConfig, Identity, LanDiscovery, LocalPairingInfo, PeerPool, SharedTrustStore,
    TrustStore, TrustWriter, UdpDiscovery,
};
use tokio::sync::{Semaphore, broadcast, mpsc};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::config::{DaemonConfig, DaemonStateFile};
use crate::daemon_actions::{
    DaemonRuntime, MAX_CONCURRENT_PERSIST_CONFIRMS, PlatformBundle, RuntimePlatform, lock_trust_read,
};
use crate::daemon_clipboard::{
    ClipboardActorEvent, ClipboardBackend, ClipboardTaskEvent, LocalClipboardCache, spawn_receive_slow_link,
};
use crate::daemon_events::{
    DiscoveryScanMessage, handle_capture_event, handle_clipboard_task_event, handle_discovery_report,
    handle_pairing_event, handle_peer_event, handle_peer_frame, maybe_trigger_discovery_reconnect,
};
use crate::daemon_handle::DaemonHandle;
use crate::daemon_pairing::{PairingManager, PairingTaskEvent};
use crate::daemon_state::DaemonEvent;
use crate::daemon_trust::{maybe_retry_dirty_trust, retry_and_flush_trust_async};
use crate::persist::StatePersister;

const CMD_QUEUE_CAPACITY: usize = 256;
const EVENT_BUS_CAPACITY: usize = 256;
const CLIPBOARD_ACTOR_QUEUE: usize = 16;

/// 多设备信任设备群后台引擎入口。
pub struct EdgeKvmDaemon;

impl EdgeKvmDaemon {
    /// 启动后台引擎（使用真实逐网卡 UDP 广播发现通道）。
    pub async fn start_udp<D, C, I, B>(
        config: DaemonConfig,
        platform: PlatformBundle<D, C, I, B>,
    ) -> Result<(DaemonHandle, JoinHandle<Result<()>>)>
    where
        D: DisplayGroupProvider + 'static,
        C: EdgeInputCapture + 'static,
        I: InputInjector + 'static,
        B: TextClipboard + 'static,
    {
        Self::start_inner(config, platform, None, None, |disc_cfg| async move {
            let udp = UdpDiscovery::bind(disc_cfg).await?;
            Ok(Arc::new(udp) as Arc<dyn LanDiscovery>)
        })
        .await
    }

    /// 启动后台引擎（允许注入自定义或内存发现通道，便于单机多机模拟群测）。
    pub async fn start_with_discovery<D, C, I, B, F>(
        config: DaemonConfig,
        platform: PlatformBundle<D, C, I, B>,
        make_discovery: F,
    ) -> Result<(DaemonHandle, JoinHandle<Result<()>>)>
    where
        D: DisplayGroupProvider + 'static,
        C: EdgeInputCapture + 'static,
        I: InputInjector + 'static,
        B: TextClipboard + 'static,
        F: FnOnce(DiscoveryConfig) -> Result<Arc<dyn LanDiscovery>>,
    {
        Self::start_inner(config, platform, None, None, |disc_cfg| async move { make_discovery(disc_cfg) }).await
    }

    /// 测试专用入口：允许同时注入可控 `TrustWriter` 与 `StatePersister`，验证慢写盘、失败重试与关停屏障。
    #[cfg(any(test, feature = "test-utils"))]
    pub async fn start_with_test_writers<D, C, I, B, F>(
        config: DaemonConfig,
        platform: PlatformBundle<D, C, I, B>,
        trust_writer: Option<Arc<dyn TrustWriter>>,
        state_persister: Option<StatePersister>,
        make_discovery: F,
    ) -> Result<(DaemonHandle, JoinHandle<Result<()>>)>
    where
        D: DisplayGroupProvider + 'static,
        C: EdgeInputCapture + 'static,
        I: InputInjector + 'static,
        B: TextClipboard + 'static,
        F: FnOnce(DiscoveryConfig) -> Result<Arc<dyn LanDiscovery>>,
    {
        Self::start_inner(config, platform, trust_writer, state_persister, |disc_cfg| async move {
            make_discovery(disc_cfg)
        })
        .await
    }

    async fn start_inner<D, C, I, B, F, Fut>(
        mut config: DaemonConfig,
        mut platform: PlatformBundle<D, C, I, B>,
        custom_trust_writer: Option<Arc<dyn TrustWriter>>,
        custom_persister: Option<StatePersister>,
        make_discovery: F,
    ) -> Result<(DaemonHandle, JoinHandle<Result<()>>)>
    where
        D: DisplayGroupProvider + 'static,
        C: EdgeInputCapture + 'static,
        I: InputInjector + 'static,
        B: TextClipboard + 'static,
        F: FnOnce(DiscoveryConfig) -> Fut,
        Fut: std::future::Future<Output = Result<Arc<dyn LanDiscovery>>>,
    {
        let pool_identity = Identity::load_or_generate(&config.config_dir)
            .with_context(|| format!("load identity from {}", config.config_dir.display()))?;
        let pairing_identity = Arc::new(pool_identity.clone());
        let local_id = pool_identity.fingerprint.device_id();

        let state_exists = config.state_path().exists();
        let mut state_file = DaemonStateFile::load_or_default(&config.state_path(), &config.display_name)?;
        if !state_exists {
            state_file.clipboard_max_bytes = config.clipboard_max_bytes;
        }
        if config.display_name.is_empty() {
            config.display_name = state_file.display_name.clone();
        }
        let trust_writer: Arc<dyn TrustWriter> = match custom_trust_writer {
            Some(w) => w,
            None => Arc::new(AsyncTrustWriter::spawn(config.trust_store_path()).context("spawn trust store writer")?),
        };
        let trust: SharedTrustStore =
            Arc::new(RwLock::new(TrustStore::open_with_writer(config.trust_store_path(), trust_writer)?));

        let mut pool_cfg = config.peer_pool.clone();
        pool_cfg.max_clipboard_bytes = state_file.clipboard_max_bytes;
        let pool = Arc::new(PeerPool::bind(pool_identity, &config.bind_addr, pool_cfg).await?);
        let listen_addr = pool.local_addr();

        let allow_flag = Arc::new(AtomicBool::new(state_file.switches.allow_discovery_and_pairing));
        let disc_cfg = DiscoveryConfig::new(
            local_id,
            config.display_name.clone(),
            config.os_kind,
            listen_addr.port(),
            trust.clone(),
        )
        .with_allow_flag(allow_flag.clone());
        let discovery = make_discovery(disc_cfg).await?;

        let mut local_group = platform.display.current_display_group().await?;
        local_group.device_id = local_id;
        local_group.online = true;

        let now = Instant::now();
        let mut engine =
            PeerGroupEngine::with_layout_config(local_id, config.display_name.clone(), local_group, config.layout, now);
        apply_persisted_state(&mut engine, &state_file, &trust, local_id, now);
        pool.sync_trust_store(&trust)?;

        let persister = match custom_persister {
            Some(p) => p,
            None => StatePersister::spawn(config.state_path())
                .map_err(|err| anyhow::anyhow!("spawn state writer: {err}"))?,
        };

        let (cmd_tx, cmd_rx) = mpsc::channel(CMD_QUEUE_CAPACITY);
        let (events_tx, _) = broadcast::channel(EVENT_BUS_CAPACITY);
        let (pairing_tx, pairing_rx) = mpsc::unbounded_channel();
        let (clipboard_tx, clipboard_rx) = mpsc::unbounded_channel();

        let local_info = LocalPairingInfo {
            display_name: config.display_name.clone(),
            os_kind: config.os_kind,
            tcp_port: listen_addr.port(),
        };
        let pairing = PairingManager::new(
            pairing_identity,
            local_info,
            config.pairing.clone(),
            allow_flag,
            trust.clone(),
            pairing_tx,
        );

        let initial_edge_portals = crate::daemon_state::compute_local_edge_portals(
            engine.workspace(),
            &local_id,
            engine.routing().focus_locked,
            engine.switches().can_share_outbound(),
        );
        let _ = platform.capture.update_edge_portals(&initial_edge_portals);

        // 所有可失败启动步骤都已成功后，再启动剪贴板独立 actor（且拥有者 Drop 自动 abort）。
        let mut clipboard_raw = platform.clipboard;
        clipboard_raw.set_max_bytes(state_file.clipboard_max_bytes);
        let (clipboard_actor_tx, clipboard_actor_rx) = mpsc::channel(CLIPBOARD_ACTOR_QUEUE);
        let clipboard = ClipboardBackend::spawn(
            clipboard_raw,
            state_file.clipboard_max_bytes,
            engine.switches().can_sync_clipboard(),
            clipboard_actor_tx,
        );

        let runtime_platform =
            RuntimePlatform { display: platform.display, capture: platform.capture, injector: platform.injector };
        let runtime = DaemonRuntime {
            config,
            local_id,
            engine,
            pool,
            trust,
            discovery,
            platform: runtime_platform,
            clipboard,
            pairing,
            clipboard_cache: LocalClipboardCache::default(),
            clipboard_tx,
            events_tx: events_tx.clone(),
            persister,
            persist_confirm_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_PERSIST_CONFIRMS)),
            last_grab: PlatformGrabMask::NONE,
            last_edge_portals: initial_edge_portals,
            recent_layout_conflict: None,
            last_discovery_reconnect: now,
            discovery_reconnect_inflight: false,
        };

        let handle = DaemonHandle::new(local_id, listen_addr, cmd_tx, events_tx);
        let task = tokio::spawn(run_loop(runtime, cmd_rx, pairing_rx, clipboard_rx, clipboard_actor_rx));
        info!(%listen_addr, "EdgeKVM multi-device daemon started");
        Ok((handle, task))
    }
}

fn apply_persisted_state(
    engine: &mut PeerGroupEngine,
    state: &DaemonStateFile,
    trust: &SharedTrustStore,
    local_id: DeviceId,
    now: Instant,
) {
    let _ = engine.set_switches(state.switches, now);
    let _ = engine.set_focus_mode(state.focus_mode, now);
    engine.set_focus_locked(state.focus_locked);
    engine.set_edge_buffer(state.edge_buffer);
    engine.set_edge_buffer_threshold(state.edge_buffer_threshold);
    engine.set_shortcut_move_cursor(state.shortcut_move_cursor);
    engine.set_clipboard_max_bytes(state.clipboard_max_bytes);
    if let Some(saved_layout) = &state.layout {
        saved_layout.restore_into(engine.workspace_mut(), local_id);
    }
    let store = lock_trust_read(trust);
    for peer in store.peers() {
        engine.membership_mut().seed_member(WireMember {
            device_id: peer.device_id,
            display_name: peer.display_name.clone(),
            revoked: peer.revoked,
            last_addrs: peer.last_addrs.iter().map(ToString::to_string).collect(),
        });
    }
}

async fn run_loop<D, C, I>(
    mut rt: DaemonRuntime<D, C, I>,
    mut cmd_rx: mpsc::Receiver<crate::daemon_handle::DaemonCommand>,
    mut pairing_rx: mpsc::UnboundedReceiver<PairingTaskEvent>,
    mut clipboard_rx: mpsc::UnboundedReceiver<ClipboardTaskEvent>,
    mut clipboard_actor_rx: mpsc::Receiver<ClipboardActorEvent>,
) -> Result<()>
where
    D: DisplayGroupProvider,
    C: EdgeInputCapture,
    I: InputInjector,
{
    let (disc_tx, mut disc_rx) = mpsc::unbounded_channel::<DiscoveryScanMessage>();
    let mut tick = tokio::time::interval(rt.config.tick_interval.max(Duration::from_millis(10)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let pool = rt.pool.clone();
    let mut clipboard_actor_alive = true;
    let mut shutdown_reply = None;

    loop {
        tokio::select! {
            biased;
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(cmd) => {
                        if let Some(reply) = rt.handle_command(cmd).await {
                            shutdown_reply = Some(reply);
                            break;
                        }
                    }
                    None => break,
                }
            }
            ev = rt.platform.capture.next_event() => {
                match ev {
                    Ok(ev) => handle_capture_event(&mut rt, ev).await,
                    Err(err) => {
                        warn!(error = %err, "capture stream ended; triggering emergency escape");
                        let actions = rt.engine.emergency_escape(Instant::now());
                        rt.apply_actions(actions, Instant::now()).await;
                        let _ = rt.platform.injector.release_all();
                        break;
                    }
                }
            }
            peer_ev = pool.next_event() => {
                let Some(peer_ev) = peer_ev else { break; };
                handle_peer_event(&mut rt, peer_ev).await;
            }
            frame = pool.recv_frame() => {
                let Some((from, frame)) = frame else { break; };
                handle_peer_frame(&mut rt, from, frame).await;
            }
            slow = pool.next_slow() => {
                if let Some(link) = slow {
                    spawn_receive_slow_link(link, rt.clipboard_tx.clone());
                }
            }
            conn = pool.next_pairing() => {
                if let Some(conn) = conn {
                    rt.pairing.spawn_responder(conn);
                }
            }
            pe = pairing_rx.recv() => {
                if let Some(pe) = pe {
                    handle_pairing_event(&mut rt, pe).await;
                }
            }
            ce = clipboard_rx.recv() => {
                if let Some(ce) = ce {
                    handle_clipboard_task_event(&mut rt, ce, &disc_tx).await;
                }
            }
            dg = rt.platform.display.next_change() => {
                if let Ok(mut new_group) = dg {
                    new_group.device_id = rt.local_id;
                    new_group.online = true;
                    match rt.engine.update_local_display_group(new_group) {
                        Ok((_res, actions)) => {
                            rt.apply_actions(actions, Instant::now()).await;
                            rt.sync_edge_portals();
                            rt.persist_state();
                            rt.emit(DaemonEvent::StateChanged);
                        }
                        Err(err) => warn!(error = %err, "failed to apply local display group change"),
                    }
                }
            }
            clip_event = clipboard_actor_rx.recv(), if clipboard_actor_alive => {
                match clip_event {
                    Some(ClipboardActorEvent::Change(Ok(change))) => {
                        let (outcome, actions) = rt.engine.on_local_clipboard_changed(&change.text, false);
                        match outcome {
                            LocalClipboardOutcome::EmitOffer(meta) => {
                                rt.clipboard_cache.store(meta.rev, change.text);
                                rt.apply_actions(actions, Instant::now()).await;
                            }
                            LocalClipboardOutcome::TooLarge { byte_len, max_bytes } => {
                                rt.emit(DaemonEvent::ClipboardSkipped { byte_len, max_bytes });
                            }
                            _ => {}
                        }
                    }
                    Some(ClipboardActorEvent::Change(Err(PlatformError::ClipboardTooLarge { byte_len, max_bytes }))) => {
                        if rt.engine.switches().can_sync_clipboard() {
                            rt.emit(DaemonEvent::ClipboardSkipped { byte_len, max_bytes });
                        }
                    }
                    Some(ClipboardActorEvent::Change(Err(PlatformError::Unsupported(reason)))) => {
                        // 仅监听分支在 actor 内停止，通道保持存活以继续接收 WriteDone/WriteSkipped。
                        warn!(%reason, "clipboard watch unsupported by backend; keeping write completion channel active");
                    }
                    Some(ClipboardActorEvent::Change(Err(err))) => {
                        warn!(error = %err, "clipboard watch ended with error; keeping write completion channel active");
                    }
                    Some(ClipboardActorEvent::WriteDone { rev, owner, sha256, byte_len, result }) => {
                        match result {
                            Ok(()) => {
                                rt.engine.on_remote_clipboard_apply_succeeded(rev, owner, sha256);
                                rt.emit(DaemonEvent::ClipboardSynced { rev, owner, byte_len });
                            }
                            Err(PlatformError::ClipboardTooLarge { byte_len, max_bytes }) => {
                                rt.engine.on_remote_clipboard_apply_failed(rev, owner, sha256);
                                rt.emit(DaemonEvent::ClipboardSkipped { byte_len, max_bytes });
                            }
                            Err(err) => {
                                rt.engine.on_remote_clipboard_apply_failed(rev, owner, sha256);
                                rt.emit(DaemonEvent::StateChanged);
                                warn!(rev, ?owner, error = %err, "failed to write synced clipboard text");
                            }
                        }
                    }
                    Some(ClipboardActorEvent::WriteSkipped { rev, owner, sha256 }) => {
                        rt.engine.on_remote_clipboard_apply_failed(rev, owner, sha256);
                        rt.emit(DaemonEvent::StateChanged);
                    }
                    None => {
                        clipboard_actor_alive = false;
                    }
                }
            }
            report = disc_rx.recv() => {
                rt.discovery_reconnect_inflight = false;
                match report {
                    Some(Ok(report)) => handle_discovery_report(&mut rt, report),
                    Some(Err(err)) => debug!(error = %err, "background discovery reconnect scan failed"),
                    None => {}
                }
            }
            _ = tick.tick() => {
                maybe_retry_dirty_trust(&rt.trust);
                maybe_trigger_discovery_reconnect(&mut rt, &disc_tx);
            }
        }
    }

    let now = Instant::now();
    let escape = rt.engine.emergency_escape(now);
    rt.apply_actions(escape, now).await;
    let _ = rt.platform.capture.set_grab_mask(PlatformGrabMask::NONE);
    let _ = rt.platform.injector.release_all();
    rt.clipboard.shutdown().await;
    rt.persist_state();

    // 关停路径在完成状态与信任库落盘（含脏快照重试）后才回复调用方，并透传失败原因。
    let state_flush = rt.persister.flush_async().await;
    let trust_flush = retry_and_flush_trust_async(rt.trust.clone()).await;
    let shutdown_res = match (state_flush, trust_flush) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(e), Ok(())) => {
            warn!(error = %e, "failed to flush daemon state on shutdown");
            Err(anyhow::anyhow!("failed to flush daemon state on shutdown: {e}"))
        }
        (Ok(()), Err(e)) => {
            warn!(error = %e, "failed to flush trust store on shutdown");
            Err(anyhow::anyhow!("failed to flush trust store on shutdown: {e}"))
        }
        (Err(se), Err(te)) => {
            warn!(state_err = %se, trust_err = %te, "failed to flush daemon state and trust store on shutdown");
            Err(anyhow::anyhow!("shutdown flush failed: state={se}; trust={te}"))
        }
    };
    if let Some(reply) = shutdown_reply {
        let _ = reply.send(shutdown_res);
    }
    Ok(())
}
