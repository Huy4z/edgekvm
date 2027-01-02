//! 多设备对等后台引擎装配入口。
//!
//! 关键约束：
//! - 剪贴板 actor 放到所有可失败启动步骤之后再派生，避免半初始化泄漏；
//! - `clipboard_actor_rx` 保持持续可用，确保即使 `next_change` 终止报错也能回收 `WriteDone` / `WriteSkipped`；
//! - 周期滴答自动重试未落盘脏信任快照；
//! - 关停路径在完成剪贴板停止、状态 `flush_async` 与信任 `retry_and_flush_trust_async` 后才回复调用方并透传失败。

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use anyhow::{Context, Result};
use kvm_core::{GroupMember, PeerGroupEngine};
use kvm_platform::{DisplayGroupProvider, EdgeInputCapture, InputInjector, TextClipboard};
use kvm_transport::{
    AsyncTrustWriter, DiscoveryConfig, Identity, LanDiscovery, LocalPairingInfo, PeerPool, SharedTrustStore,
    TrustStore, TrustWriter, UdpDiscovery,
};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tracing::info;

use crate::config::{DaemonConfig, DaemonStateFile};
use crate::daemon_clipboard::ClipboardBackend;
use crate::daemon_handle::DaemonHandle;
use crate::daemon_pairing::PairingManager;
use crate::daemon_runtime::{DaemonRuntime, DaemonRuntimeInit, PlatformBundle, RuntimePlatform, lock_trust_read};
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
        platform: PlatformBundle<D, C, I, B>,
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
        apply_persisted_state(&mut engine, &state_file, &trust, now);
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
        let runtime = DaemonRuntime::new(DaemonRuntimeInit {
            config,
            local_id,
            engine,
            pool,
            trust,
            discovery,
            platform: runtime_platform,
            clipboard,
            pairing,
            clipboard_tx,
            events_tx: events_tx.clone(),
            persister,
            started_at: now,
        });

        let handle = DaemonHandle::new(local_id, listen_addr, cmd_tx, events_tx);
        let task = tokio::spawn(runtime.run(cmd_rx, pairing_rx, clipboard_rx, clipboard_actor_rx));
        info!(%listen_addr, "EdgeKVM multi-device daemon started");
        Ok((handle, task))
    }
}

fn apply_persisted_state(
    engine: &mut PeerGroupEngine,
    state: &DaemonStateFile,
    trust: &SharedTrustStore,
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
        engine.restore_workspace(|ws, local_device| saved_layout.restore_into(ws, local_device));
    }
    let store = lock_trust_read(trust);
    for peer in store.peers() {
        engine.seed_member(GroupMember {
            device_id: peer.device_id,
            display_name: peer.display_name.clone(),
            revoked: peer.revoked,
            last_addrs: peer.last_addrs.iter().map(ToString::to_string).collect(),
        });
    }
}
