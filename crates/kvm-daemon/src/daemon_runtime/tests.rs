//! `DaemonRuntime` 事件门禁与传输层心跳超时断线释放防卡键单元测试。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use kvm_core::{GroupMember, PeerGroupEngine};
use kvm_event::keycode::{BTN_RIGHT, KEY_A};
use kvm_event::{DeviceId, InputEvent, OsKind};
use kvm_layout::{DisplayGroup, EdgeSide, Screen, ScreenId, ScreenKind};
use kvm_platform::mock::MockInputInjector;
use kvm_platform::{NullCapture, NullClipboard, NullDisplayGroup};
use kvm_proto::Frame;
use kvm_transport::{
    DisconnectReason, DiscoveryConfig, Identity, InMemoryDiscoveryHub, LocalPairingInfo, PairingConfig, PeerEvent,
    PeerPool, PeerPoolConfig, SharedTrustStore, TrustStore, TrustedPeer,
};
use tokio::sync::{broadcast, mpsc};

use super::{DaemonRuntime, DaemonRuntimeInit, RuntimePlatform, lock_trust_read};
use crate::config::DaemonConfig;
use crate::daemon_clipboard::ClipboardBackend;
use crate::daemon_pairing::PairingManager;
use crate::persist::StatePersister;

fn test_temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("edgekvm-rt-{tag}-{}-{n}", std::process::id()))
}

async fn build_test_runtime(
    tag: &str,
    peers: &[DeviceId],
) -> (DaemonRuntime<NullDisplayGroup, NullCapture, MockInputInjector>, SharedTrustStore, MockInputInjector, PathBuf) {
    let local_id_obj = Identity::generate().unwrap();
    let local_id = local_id_obj.fingerprint.device_id();
    let dir = test_temp_dir(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut store = TrustStore::open(dir.join("trusted_peers.json")).unwrap();
    for (idx, &peer_id) in peers.iter().enumerate() {
        store
            .upsert_trusted(TrustedPeer {
                device_id: peer_id,
                display_name: format!("Peer-{idx}"),
                last_addrs: Vec::new(),
                paired_at_unix: 1,
                revoked: false,
            })
            .unwrap();
    }
    let trust: SharedTrustStore = Arc::new(RwLock::new(store));

    let pool = Arc::new(PeerPool::bind(local_id_obj.clone(), "127.0.0.1:0", PeerPoolConfig::default()).await.unwrap());
    let hub = InMemoryDiscoveryHub::new();
    let disc_cfg =
        DiscoveryConfig::new(local_id, "Local".to_string(), OsKind::Linux, pool.local_addr().port(), trust.clone());
    let discovery = Arc::new(hub.register(disc_cfg, Vec::new()));

    let now = Instant::now();
    let group = DisplayGroup::new(
        local_id,
        ScreenId::from("main"),
        vec![Screen {
            id: ScreenId::from("main"),
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
            scale_milli: 1000,
            kind: ScreenKind::Single,
        }],
    );
    let mut engine = PeerGroupEngine::new(local_id, "Local", group, now);
    for (idx, &peer_id) in peers.iter().enumerate() {
        let _ = engine.pair_device(peer_id, format!("Peer-{idx}"), Vec::new());
        let _ = engine.on_peer_connected(peer_id, now);
    }

    let (clipboard_tx, _clipboard_rx) = mpsc::unbounded_channel();
    let (pairing_tx, _pairing_rx) = mpsc::unbounded_channel();
    let (events_tx, _events_rx) = broadcast::channel(16);
    let pairing = PairingManager::new(
        Arc::new(local_id_obj),
        LocalPairingInfo {
            display_name: "Local".to_string(),
            os_kind: OsKind::Linux,
            tcp_port: pool.local_addr().port(),
        },
        PairingConfig::default(),
        Arc::new(AtomicBool::new(true)),
        trust.clone(),
        pairing_tx,
    );
    let injector = MockInputInjector::new();
    let config = DaemonConfig::new(&dir, "Local");
    let persister = StatePersister::spawn(config.state_path()).unwrap();
    let (clipboard_actor_tx, _clipboard_actor_rx) = mpsc::channel(16);
    let clipboard = ClipboardBackend::spawn(NullClipboard, config.clipboard_max_bytes, true, clipboard_actor_tx);
    let rt = DaemonRuntime::new(DaemonRuntimeInit {
        config,
        local_id,
        engine,
        pool,
        trust: trust.clone(),
        discovery,
        platform: RuntimePlatform { display: NullDisplayGroup, capture: NullCapture, injector: injector.clone() },
        clipboard,
        pairing,
        clipboard_tx,
        events_tx,
        persister,
        started_at: now,
    });
    (rt, trust, injector, dir)
}

#[tokio::test]
async fn legacy_and_keepalive_frames_still_enforce_revoked_gate() {
    let peer_id = DeviceId([0x42; 32]);
    let (mut rt, trust, _injector, dir) = build_test_runtime("legacy-gate", &[peer_id]).await;

    // Trusted connected peer sending a legacy/keepalive frame stays connected.
    rt.handle_peer_frame(peer_id, Frame::Hello { version: 1 }).await;
    rt.handle_peer_frame(peer_id, Frame::Ping { nonce: 7 }).await;
    assert!(rt.engine.is_peer_connected(&peer_id));

    // If the peer is revoked in membership, a legacy frame still triggers Revoked disconnect and revokes in TrustStore.
    rt.engine.seed_member(GroupMember {
        device_id: peer_id,
        display_name: "Peer".to_string(),
        revoked: true,
        last_addrs: Vec::new(),
    });
    rt.handle_peer_frame(peer_id, Frame::Enter { serial: 7 }).await;
    assert!(!rt.engine.is_peer_connected(&peer_id), "revoked peer must be disconnected even on legacy frames");
    assert!(!lock_trust_read(&trust).is_trusted(peer_id), "revoked peer must be revoked in TrustStore");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn transport_heartbeat_timeout_releases_only_timed_out_peers_keys() {
    let peer_b = DeviceId([0x22; 32]);
    let peer_c = DeviceId([0x33; 32]);
    let (mut rt, _trust, injector, dir) = build_test_runtime("hb-release", &[peer_b, peer_c]).await;

    // Peer B holds pointer lease + BTN_RIGHT; Peer C holds keyboard lease + KEY_A.
    rt.handle_peer_frame(
        peer_b,
        Frame::PointerEnter {
            serial: 1,
            target_screen: ScreenId::from("main"),
            entry_edge: EdgeSide::Left,
            norm_pos_milli: 500,
        },
    )
    .await;
    rt.handle_peer_frame(
        peer_b,
        Frame::Input { seq: 1, ts_us: 10, event: InputEvent::MouseButton { button: BTN_RIGHT, pressed: true } },
    )
    .await;
    rt.handle_peer_frame(peer_c, Frame::FocusAcquire { serial: 2, target_screen: ScreenId::from("main") }).await;
    rt.handle_peer_frame(
        peer_c,
        Frame::Input { seq: 2, ts_us: 20, event: InputEvent::Key { code: KEY_A, pressed: true } },
    )
    .await;
    let _ = injector.take();

    // Transport PeerPool detects HeartbeatTimeout for peer B -> emits PeerEvent::Disconnected.
    rt.handle_peer_event(PeerEvent::Disconnected { device_id: peer_b, reason: DisconnectReason::HeartbeatTimeout })
        .await;

    let injected = injector.take();
    assert!(injected.contains(&InputEvent::MouseButton { button: BTN_RIGHT, pressed: false }));
    assert!(!injected.contains(&InputEvent::Key { code: KEY_A, pressed: false }));
    assert!(!rt.engine.is_peer_connected(&peer_b));
    assert!(rt.engine.is_peer_connected(&peer_c));
    assert!(rt.engine.incoming_pointer_lease().is_none());
    assert_eq!(rt.engine.incoming_keyboard_lease().map(|(d, _)| d), Some(peer_c));

    let _ = std::fs::remove_dir_all(&dir);
}
