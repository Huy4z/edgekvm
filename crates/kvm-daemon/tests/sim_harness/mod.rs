//! 单机多后台引擎模拟群测公共脚手架（真实回环 TLS 1.3 + `InMemoryDiscoveryHub` + 4 项平台模拟替身）。
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use kvm_daemon::{DaemonConfig, DaemonEvent, DaemonHandle, EdgeKvmDaemon, PairingSessionSummary, PlatformBundle};
use kvm_layout::{DisplayGroup, Screen};
use kvm_platform::mock::{
    MockDisplayGroupHandle, MockDisplayGroupProvider, MockEdgeCapture, MockEdgeCaptureHandle, MockInputInjector,
    MockTextClipboard, MockTextClipboardHandle,
};
use kvm_proto::{DeviceId, ScreenId, ScreenKind};
use kvm_transport::{
    DiscoveryInterface, InMemoryDiscoveryHub, LanDiscovery, MockDiscovery, PairingConfig, PeerPoolConfig,
};
use tokio::task::JoinHandle;
use tokio::time::sleep;

pub fn temp_config_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("edgekvm-sim-{tag}-{}-{n}", std::process::id()))
}

pub fn default_screen_1080p(id: &str) -> Screen {
    Screen { id: ScreenId::from(id), x: 0, y: 0, w: 1920, h: 1080, scale_milli: 1000, kind: ScreenKind::Internal }
}

pub fn fast_sim_config(config_dir: PathBuf, name: &str) -> DaemonConfig {
    let mut cfg = DaemonConfig::new(config_dir, name);
    cfg.bind_addr = "127.0.0.1:0".to_string();
    cfg.peer_pool = PeerPoolConfig {
        ping_interval: Duration::from_millis(250),
        heartbeat_timeout: Duration::from_millis(1500),
        handshake_timeout: Duration::from_secs(3),
        reconnect_interval: Duration::from_millis(40),
        ..Default::default()
    };
    cfg.pairing = PairingConfig { session_ttl: Duration::from_secs(5), ..Default::default() };
    cfg.tick_interval = Duration::from_millis(30);
    cfg.discovery_scan_timeout = Duration::from_millis(100);
    cfg.discovery_reconnect_interval = Duration::from_millis(80);
    cfg
}

pub struct SimNode {
    pub name: String,
    pub config_dir: PathBuf,
    pub handle: DaemonHandle,
    pub display: MockDisplayGroupHandle,
    pub capture: MockEdgeCaptureHandle,
    pub injector: MockInputInjector,
    pub clipboard: MockTextClipboardHandle,
    pub discovery: MockDiscovery,
    task: Option<JoinHandle<anyhow::Result<()>>>,
    cleanup_dir: bool,
}

impl SimNode {
    /// 仅消费既有配置目录中的状态，不阻塞等待后台写盘完成（用于验证异步落盘收敛）。
    pub fn read_state_file(config_dir: &std::path::Path) -> Option<kvm_daemon::DaemonStateFile> {
        let raw = fs::read(config_dir.join(kvm_daemon::DAEMON_STATE_FILE)).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    pub async fn spawn(hub: &InMemoryDiscoveryHub, tag: &str, name: &str) -> Self {
        let dir = temp_config_dir(tag);
        let cfg = fast_sim_config(dir, name);
        Self::spawn_with_config(hub, cfg, vec![default_screen_1080p("main")]).await
    }

    pub async fn spawn_with_config(hub: &InMemoryDiscoveryHub, cfg: DaemonConfig, screens: Vec<Screen>) -> Self {
        Self::spawn_with_test_writers(hub, cfg, screens, None, None).await
    }

    pub async fn spawn_with_test_writers(
        hub: &InMemoryDiscoveryHub,
        cfg: DaemonConfig,
        screens: Vec<Screen>,
        trust_writer: Option<Arc<dyn kvm_transport::TrustWriter>>,
        state_persister: Option<kvm_daemon::StatePersister>,
    ) -> Self {
        let config_dir = cfg.config_dir.clone();
        let name = cfg.display_name.clone();
        let primary = screens.first().map(|s| s.id.clone()).unwrap_or_else(|| ScreenId::from("main"));
        let group = DisplayGroup::new(DeviceId::default(), primary, screens);
        let (display_provider, display_handle) = MockDisplayGroupProvider::new(group);
        let (capture, capture_handle) = MockEdgeCapture::new();
        let injector = MockInputInjector::new();
        let injector_obs = injector.clone();
        let (clipboard, clipboard_handle) = MockTextClipboard::new();

        let platform = PlatformBundle { display: display_provider, capture, injector, clipboard };
        let hub_clone = hub.clone();
        let disc_slot: Arc<std::sync::Mutex<Option<MockDiscovery>>> = Arc::new(std::sync::Mutex::new(None));
        let disc_slot_inner = disc_slot.clone();

        let (handle, task) =
            EdgeKvmDaemon::start_with_test_writers(cfg, platform, trust_writer, state_persister, move |disc_cfg| {
                let port = disc_cfg.tcp_port;
                let nic =
                    DiscoveryInterface::ipv4("eth0", Ipv4Addr::new(192, 168, 10, 10), Ipv4Addr::new(255, 255, 255, 0));
                let mock = hub_clone.register(disc_cfg, vec![nic]);
                mock.set_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
                *disc_slot_inner.lock().unwrap() = Some(mock.clone());
                Ok(Arc::new(mock) as Arc<dyn LanDiscovery>)
            })
            .await
            .expect("start simulated daemon");

        let discovery = disc_slot.lock().unwrap().take().expect("discovery registered");
        Self {
            name,
            config_dir,
            handle,
            display: display_handle,
            capture: capture_handle,
            injector: injector_obs,
            clipboard: clipboard_handle,
            discovery,
            task: Some(task),
            cleanup_dir: true,
        }
    }

    pub fn id(&self) -> DeviceId {
        self.handle.device_id()
    }

    pub fn addr(&self) -> SocketAddr {
        self.handle.listen_addr()
    }

    /// 模拟突然断电/断网：直接中止后台任务且不走优雅退群流程。
    pub fn kill_abruptly(mut self) {
        self.discovery.set_online(false);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }

    /// 保留身份与配置目录重启到全新端口，模拟 DHCP 换地址或进程重启。
    pub async fn restart_on_new_port(mut self, hub: &InMemoryDiscoveryHub) -> Self {
        self.discovery.set_online(false);
        let _ = self.handle.shutdown().await;
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        self.cleanup_dir = false;
        let cfg = fast_sim_config(self.config_dir.clone(), &self.name);
        Self::spawn_with_config(hub, cfg, vec![default_screen_1080p("main")]).await
    }

    pub async fn shutdown(mut self) {
        self.discovery.set_online(false);
        let _ = self.handle.shutdown().await;
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for SimNode {
    fn drop(&mut self) {
        self.discovery.set_online(false);
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if self.cleanup_dir {
            let _ = fs::remove_dir_all(&self.config_dir);
        }
    }
}

pub async fn wait_until<F, Fut>(desc: &str, timeout: Duration, mut cond: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = Instant::now() + timeout;
    while !cond().await {
        assert!(Instant::now() < deadline, "timed out waiting for: {desc}");
        sleep(Duration::from_millis(15)).await;
    }
}

/// 发起 6 位配对码握手并验证双端派生出完全一致的 6 位配对码，双端确认后等待直连建立。
pub async fn pair_nodes(initiator: &SimNode, responder: &SimNode) -> String {
    let mut resp_events = responder.handle.subscribe();
    let init_summary =
        initiator.handle.start_pairing(responder.addr().to_string()).await.expect("start_pairing should succeed");

    let resp_summary: PairingSessionSummary = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match resp_events.recv().await {
                Ok(DaemonEvent::PairingRequested(summary)) if summary.peer_device_id == initiator.id() => {
                    return summary;
                }
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(err) => panic!("responder event stream closed: {err}"),
            }
        }
    })
    .await
    .expect("responder should receive PairingRequested");

    assert_eq!(init_summary.code, resp_summary.code, "both sides must derive the exact same 6-digit pairing code");
    assert_eq!(init_summary.code.len(), 7);

    initiator.handle.respond_pairing(init_summary.session_id, true).await.expect("initiator confirm");
    responder.handle.respond_pairing(resp_summary.session_id, true).await.expect("responder confirm");

    wait_until("paired nodes connect over mTLS", Duration::from_secs(5), || async {
        let a_ok = initiator
            .handle
            .snapshot()
            .await
            .map(|s| s.peers.iter().any(|p| p.device_id == responder.id() && p.online))
            .unwrap_or(false);
        let b_ok = responder
            .handle
            .snapshot()
            .await
            .map(|s| s.peers.iter().any(|p| p.device_id == initiator.id() && p.online))
            .unwrap_or(false);
        a_ok && b_ok
    })
    .await;

    init_summary.code
}

/// 等待群内所有设备两两在线且互相收到本机屏组快照。
pub async fn wait_group_converged(nodes: &[&SimNode]) {
    let ids: Vec<DeviceId> = nodes.iter().map(|n| n.id()).collect();
    wait_until("all nodes online and display groups synced", Duration::from_secs(6), || async {
        for node in nodes {
            let Ok(snap) = node.handle.snapshot().await else {
                return false;
            };
            for &peer_id in &ids {
                if peer_id != node.id() && !snap.peers.iter().any(|p| p.device_id == peer_id && p.online) {
                    return false;
                }
                if !snap.workspace.groups.iter().any(|g| g.device_id == peer_id && g.online) {
                    return false;
                }
            }
        }
        true
    })
    .await;
}

/// 由指定设备把多台设备沿水平直线紧贴摆放（每台 1920×1080）并等待全群排布收敛。
pub async fn arrange_horizontal_line(driver: &SimNode, ordered: &[&SimNode]) {
    // 先拉开到高位避免中间拖拽碰撞，再逐一贴边对齐。
    for (idx, node) in ordered.iter().enumerate() {
        let _ = driver.handle.drag_device(node.id(), (idx as i32) * 3000, 2000).await.unwrap();
    }
    let mut target_rev = 0;
    for (idx, node) in ordered.iter().enumerate() {
        let ws = driver.handle.drag_device(node.id(), (idx as i32) * 1920, 0).await.unwrap();
        target_rev = ws.rev;
    }
    wait_until("all nodes converge to horizontal line layout", Duration::from_secs(5), || async {
        for node in ordered {
            let Ok(snap) = node.handle.snapshot().await else {
                return false;
            };
            if snap.workspace.rev < target_rev {
                return false;
            }
            for (idx, target) in ordered.iter().enumerate() {
                let expected_x = (idx as i32) * 1920;
                let ok = snap
                    .workspace
                    .placements
                    .iter()
                    .any(|p| p.device_id == target.id() && p.x == expected_x && p.y == 0);
                if !ok {
                    return false;
                }
            }
        }
        true
    })
    .await;
}
