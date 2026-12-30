//! 多设备对等后台引擎装配与 `tokio::select!` 主事件循环。
//!
//! 将 `kvm-core`、`kvm-layout`、`kvm-transport` 与 `kvm-platform` 四个正交接口组装成
//! 可独立运行的 [`EdgeKvmDaemon`]，对外暴露 [`DaemonHandle`] 控制接缝。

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
    DiscoveryConfig, Identity, LanDiscovery, LocalPairingInfo, PeerPool, SharedTrustStore, TrustStore, UdpDiscovery,
};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::config::{DaemonConfig, DaemonStateFile};
use crate::daemon_actions::{DaemonRuntime, PlatformBundle, lock_trust_read};
use crate::daemon_clipboard::{ClipboardTaskEvent, LocalClipboardCache, spawn_receive_slow_link};
use crate::daemon_events::{
    DiscoveryScanMessage, handle_capture_event, handle_clipboard_task_event, handle_discovery_report,
    handle_pairing_event, handle_peer_event, handle_peer_frame, maybe_trigger_discovery_reconnect,
};
use crate::daemon_handle::DaemonHandle;
use crate::daemon_pairing::{PairingManager, PairingTaskEvent};
use crate::daemon_state::DaemonEvent;

const CMD_QUEUE_CAPACITY: usize = 256;
const EVENT_BUS_CAPACITY: usize = 256;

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
        Self::start_with_async_discovery(config, platform, |disc_cfg| async move {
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
        Self::start_with_async_discovery(config, platform, |disc_cfg| async move { make_discovery(disc_cfg) }).await
    }

    async fn start_with_async_discovery<D, C, I, B, F, Fut>(
        mut config: DaemonConfig,
        mut platform: PlatformBundle<D, C, I, B>,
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
        let trust: SharedTrustStore = Arc::new(RwLock::new(TrustStore::open(config.trust_store_path())?));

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
        platform.clipboard.set_max_bytes(state_file.clipboard_max_bytes);
        pool.sync_trust_store(&trust)?;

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

        let runtime = DaemonRuntime {
            config,
            local_id,
            engine,
            pool,
            trust,
            discovery,
            platform,
            pairing,
            clipboard_cache: LocalClipboardCache::default(),
            clipboard_tx,
            events_tx: events_tx.clone(),
            last_grab: PlatformGrabMask::NONE,
            last_edge_portals: initial_edge_portals,
            recent_layout_conflict: None,
            last_discovery_reconnect: now,
            discovery_reconnect_inflight: false,
        };

        let handle = DaemonHandle::new(local_id, listen_addr, cmd_tx, events_tx);
        let task = tokio::spawn(run_loop(runtime, cmd_rx, pairing_rx, clipboard_rx));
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

async fn run_loop<D, C, I, B>(
    mut rt: DaemonRuntime<D, C, I, B>,
    mut cmd_rx: mpsc::Receiver<crate::daemon_handle::DaemonCommand>,
    mut pairing_rx: mpsc::UnboundedReceiver<PairingTaskEvent>,
    mut clipboard_rx: mpsc::UnboundedReceiver<ClipboardTaskEvent>,
) -> Result<()>
where
    D: DisplayGroupProvider,
    C: EdgeInputCapture,
    I: InputInjector,
    B: TextClipboard,
{
    let (disc_tx, mut disc_rx) = mpsc::unbounded_channel::<DiscoveryScanMessage>();
    let mut tick = tokio::time::interval(rt.config.tick_interval.max(Duration::from_millis(10)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let pool = rt.pool.clone();
    let mut clipboard_watch_enabled = true;

    loop {
        tokio::select! {
            biased;
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(cmd) => {
                        if rt.handle_command(cmd).await {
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
            clip = rt.platform.clipboard.next_change(), if clipboard_watch_enabled => {
                match clip {
                    Ok(change) => {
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
                    Err(PlatformError::ClipboardTooLarge { byte_len, max_bytes }) => {
                        if rt.engine.switches().can_sync_clipboard() {
                            rt.emit(DaemonEvent::ClipboardSkipped { byte_len, max_bytes });
                        }
                    }
                    Err(PlatformError::Unsupported(reason)) => {
                        clipboard_watch_enabled = false;
                        warn!(%reason, "clipboard watch unsupported by backend; disabling clipboard watch branch");
                    }
                    Err(err) => {
                        clipboard_watch_enabled = false;
                        warn!(error = %err, "clipboard watch ended with error; disabling clipboard watch branch");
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
                maybe_trigger_discovery_reconnect(&mut rt, &disc_tx);
            }
        }
    }

    let now = Instant::now();
    let escape = rt.engine.emergency_escape(now);
    rt.apply_actions(escape, now).await;
    let _ = rt.platform.capture.set_grab_mask(PlatformGrabMask::NONE);
    let _ = rt.platform.injector.release_all();
    rt.persist_state();
    Ok(())
}
