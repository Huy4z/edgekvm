//! 多设备对等后台引擎装配入口。
//!
//! 将 `kvm-core`、`kvm-layout`、`kvm-transport` 与 `kvm-platform` 四个正交接口组装成
//! 可独立运行的 [`EdgeKvmDaemon`]，对外暴露 [`DaemonHandle`] 控制接缝。

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use anyhow::{Context, Result};
use kvm_core::{GroupMember, PeerGroupEngine};
use kvm_platform::{DisplayGroupProvider, EdgeInputCapture, InputInjector, TextClipboard};
use kvm_transport::{
    DiscoveryConfig, Identity, LanDiscovery, LocalPairingInfo, PeerPool, SharedTrustStore, TrustStore, UdpDiscovery,
};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tracing::info;

use crate::config::{DaemonConfig, DaemonStateFile};
use crate::daemon_handle::DaemonHandle;
use crate::daemon_pairing::PairingManager;
use crate::daemon_runtime::{DaemonRuntime, DaemonRuntimeInit, PlatformBundle, lock_trust_read};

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
        apply_persisted_state(&mut engine, &state_file, &trust, now);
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

        let runtime = DaemonRuntime::new(DaemonRuntimeInit {
            config,
            local_id,
            engine,
            pool,
            trust,
            discovery,
            platform,
            pairing,
            clipboard_tx,
            events_tx: events_tx.clone(),
            started_at: now,
        });

        let handle = DaemonHandle::new(local_id, listen_addr, cmd_tx, events_tx);
        let task = tokio::spawn(runtime.run(cmd_rx, pairing_rx, clipboard_rx));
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
