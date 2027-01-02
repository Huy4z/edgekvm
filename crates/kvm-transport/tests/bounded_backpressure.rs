//! 有界聚合通道与确定性背压测试（ADR-0003 + CODING_STANDARDS §3）：
//! - 聚合收帧队列按来源设备隔离配额：A 填满配额只断开 A，绝不影响同池中的 B；
//! - 生命周期事件按设备合并、有界且不丢失关键断连（`Connected` 也不会被随意丢弃）；
//! - 满载策略覆盖：生命周期、已完成握手队列、待取配对队列与慢通道事件队列；
//! - 慢通道事件队列满时关闭该慢通道（`next_event()` 结束等待），快通道保持可用。
//!
//! 所有测试均控制自动重连时机（`reconnect_interval` 设得足够长）避免与 20 ms 重拨竞争。
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use kvm_event::InputEvent;
use kvm_proto::{ChannelRole, Frame};
use kvm_transport::{
    AcceptedTransport, DisconnectReason, Identity, PairingBackend, PairingTransport, PeerEvent, PeerPool,
    PeerPoolConfig, TcpTlsBackend, TcpTlsPairingBackend, TransportBackend, TransportContext, TrustedSet,
};
use support::pool::{SimDevice, expect_disconnect, raw_dial, test_config, wait_for_connected};
use tokio::io::AsyncReadExt;
use tokio::time::timeout;

async fn bind_device(identity: Identity, config: PeerPoolConfig) -> SimDevice {
    let id = identity.fingerprint.device_id();
    let pool = PeerPool::bind(identity, "127.0.0.1:0", config).await.unwrap();
    let addr = pool.local_addr();
    SimDevice { id, addr, pool: Arc::new(pool) }
}

/// 生成一个确定性排序的 (小 id, 大 id) 身份对，避免把配置挂到随机一端。
fn ordered_pair() -> (Identity, Identity) {
    let first = Identity::generate().unwrap();
    let second = Identity::generate().unwrap();
    if first.fingerprint.device_id().0 < second.fingerprint.device_id().0 { (first, second) } else { (second, first) }
}

async fn wait_until_disconnected(pool: &PeerPool, peer_id: kvm_event::DeviceId, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    while pool.is_connected(peer_id) {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for disconnect of {peer_id:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_until(label: &str, timeout: Duration, mut pred: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + timeout;
    while !pred() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {label}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn connect_pair(a: &SimDevice, b: &SimDevice) {
    a.pool.upsert_trusted_peer(b.id, [b.addr]);
    b.pool.upsert_trusted_peer(a.id, [a.addr]);
    wait_for_connected(&a.pool, 1, Duration::from_secs(3)).await;
    wait_for_connected(&b.pool, 1, Duration::from_secs(3)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbox_backpressure_disconnects_only_the_flooding_peer_not_innocent_peer() {
    // 三个设备：中间设备 M 的每来源收帧配额为 2。A 淹没自己那条配额，只应断开 A；
    // 无辜设备 C 的帧仍能被 M 接收且 C 保持连接。
    let m_identity = Identity::generate().unwrap();
    let m_id = m_identity.fingerprint.device_id();
    let less_than = |limit: kvm_event::DeviceId| loop {
        let candidate = Identity::generate().unwrap();
        if candidate.fingerprint.device_id().0 < limit.0 {
            return candidate;
        }
    };
    let flood_id = less_than(m_id);
    let innocent_id = less_than(m_id);

    let mut config = test_config();
    config.inbox_per_peer_capacity = 2;
    config.inbox_queue_capacity = 64;
    config.recv_queue_capacity = 64;
    config.send_queue_capacity = 1024;
    config.reconnect_interval = Duration::from_secs(60);
    config.heartbeat_timeout = Duration::from_secs(5);
    config.ping_interval = Duration::from_secs(1);

    let m = bind_device(m_identity, config).await;
    let flood = bind_device(flood_id, test_config()).await;
    let innocent = bind_device(innocent_id, test_config()).await;

    // 两个发起方 id 均小于 M，均由各自本地主动向 M 建链。
    for peer in [&flood, &innocent] {
        peer.pool.upsert_trusted_peer(m.id, [m.addr]);
        m.pool.upsert_trusted_peer(peer.id, [peer.addr]);
        peer.pool.connect_peer(m.id).unwrap();
    }
    wait_for_connected(&flood.pool, 1, Duration::from_secs(3)).await;
    wait_for_connected(&innocent.pool, 1, Duration::from_secs(3)).await;
    wait_for_connected(&m.pool, 2, Duration::from_secs(3)).await;

    // 先让 C 发一帧确认正常，并让 M 消费掉它。
    innocent.pool.try_send(m.id, Frame::Ack { serial: 100 }).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), m.pool.recv_frame()).await.unwrap().unwrap().1,
        Frame::Ack { serial: 100 }
    );

    // A 淹没 M 的 inbox 配额（M 不消费），至多 2 帧入队后 M 断开 A。
    let flood_frame = Frame::Input { seq: 1, ts_us: 2, event: InputEvent::Key { code: 30, pressed: true } };
    for _ in 0..8 {
        let _ = flood.pool.try_send(m.id, flood_frame.clone());
        tokio::time::sleep(Duration::from_millis(10)).await;
        if !m.pool.is_connected(flood.id) {
            break;
        }
    }
    expect_disconnect(&m.pool, flood.id, DisconnectReason::Backpressure, Duration::from_secs(2)).await;
    assert!(
        m.pool.is_connected(innocent.id),
        "innocent peer C must remain connected when A overflows its own per-peer quota"
    );

    // A 断连时其旧帧必须立刻清空，绝不向后台引擎投递断连后的残留 KeyDown。
    assert!(m.pool.try_recv_frame().is_none(), "stale frames from disconnected peer A must be purged immediately");
    innocent.pool.try_send(m.id, Frame::Ack { serial: 101 }).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), m.pool.recv_frame()).await.unwrap().unwrap().1,
        Frame::Ack { serial: 101 }
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoke_purges_stale_frames_and_reconnected_epoch_gets_fresh_quota() {
    let (small_id, large_id) = ordered_pair();
    let mut server_cfg = test_config();
    server_cfg.inbox_per_peer_capacity = 2;
    server_cfg.inbox_queue_capacity = 8;
    server_cfg.reconnect_interval = Duration::from_secs(60);
    let mut client_cfg = test_config();
    client_cfg.reconnect_interval = Duration::from_secs(60);

    let a = bind_device(small_id, client_cfg).await;
    let b = bind_device(large_id, server_cfg).await;
    connect_pair(&a, &b).await;

    // A 发 2 帧填满 B 的单设备收帧配额（B 暂不消费），确认确实已入队后再撤销 A。
    let key_down = Frame::Input { seq: 1, ts_us: 1, event: InputEvent::Key { code: 30, pressed: true } };
    a.pool.try_send(b.id, key_down.clone()).unwrap();
    a.pool.try_send(b.id, key_down).unwrap();
    wait_until("2 queued KeyDown frames in B inbox", Duration::from_secs(2), || b.pool.pending_inbox_count() == 2)
        .await;

    b.pool.revoke_peer(a.id);
    expect_disconnect(&b.pool, a.id, DisconnectReason::Revoked, Duration::from_secs(2)).await;
    assert!(b.pool.try_recv_frame().is_none(), "revoked peer's queued KeyDown frames must be cleared immediately");

    // 等待 A 侧感知断连并重新信任重连：新 epoch 应获得完整 2 帧配额，不受旧连接残留影响。
    wait_until_disconnected(&a.pool, b.id, Duration::from_secs(2)).await;
    b.pool.upsert_trusted_peer(a.id, [a.addr]);
    a.pool.upsert_trusted_peer(b.id, [b.addr]);
    a.pool.connect_peer(b.id).unwrap();
    wait_for_connected(&a.pool, 1, Duration::from_secs(3)).await;
    wait_for_connected(&b.pool, 1, Duration::from_secs(3)).await;

    a.pool.try_send(b.id, Frame::Ack { serial: 201 }).unwrap();
    a.pool.try_send(b.id, Frame::Ack { serial: 202 }).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), b.pool.recv_frame()).await.unwrap().unwrap(),
        (a.id, Frame::Ack { serial: 201 })
    );
    assert_eq!(
        timeout(Duration::from_secs(2), b.pool.recv_frame()).await.unwrap().unwrap(),
        (a.id, Frame::Ack { serial: 202 })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_events_are_bounded_and_lossless_under_disconnect_and_revoke() {
    // 连接/撤销/重连/同步断连混合：事件槽有界，Connected 与 Disconnected 按因果顺序交付且不丢失。
    let (small_id, large_id) = ordered_pair();
    let mut server_cfg = test_config();
    server_cfg.reconnect_interval = Duration::from_secs(60);
    let mut client_cfg = test_config();
    client_cfg.reconnect_interval = Duration::from_secs(60);

    let a = bind_device(small_id, client_cfg).await;
    let b = bind_device(large_id, server_cfg).await;

    a.pool.upsert_trusted_peer(b.id, [b.addr]);
    b.pool.upsert_trusted_peer(a.id, [a.addr]);
    wait_for_connected(&b.pool, 1, Duration::from_secs(3)).await;
    let connected = timeout(Duration::from_secs(2), b.pool.next_event()).await.unwrap().unwrap();
    assert!(matches!(connected, PeerEvent::Connected { device_id, .. } if device_id == a.id));

    // 1) 连接中撤销：必须先交付 Disconnected(Revoked)，且连接被移除。
    b.pool.revoke_peer(a.id);
    assert!(!b.pool.is_connected(a.id));
    let revoked = timeout(Duration::from_secs(2), b.pool.next_event()).await.unwrap().unwrap();
    match revoked {
        PeerEvent::Disconnected { device_id, reason } => {
            assert_eq!(device_id, a.id);
            assert_eq!(reason, DisconnectReason::Revoked);
        }
        other => panic!("expected Disconnected(Revoked), got {other:?}"),
    }

    // 2) 等待 A 侧也感知到断连，再重新信任并重复连接（重复 upsert/connect）：
    // 只产生一次 Connected，事件有序。
    wait_until_disconnected(&a.pool, b.id, Duration::from_secs(2)).await;
    b.pool.upsert_trusted_peer(a.id, [a.addr]);
    a.pool.upsert_trusted_peer(b.id, [b.addr]);
    a.pool.connect_peer(b.id).unwrap();
    a.pool.connect_peer(b.id).unwrap();
    wait_for_connected(&b.pool, 1, Duration::from_secs(3)).await;
    let reconnected = timeout(Duration::from_secs(2), b.pool.next_event()).await.unwrap().unwrap();
    assert!(matches!(reconnected, PeerEvent::Connected { device_id, .. } if device_id == a.id));

    // 3) 同步断连：交付 Disconnected(Backpressure)。
    b.pool.disconnect_peer(a.id, DisconnectReason::Backpressure);
    let disc = timeout(Duration::from_secs(2), b.pool.next_event()).await.unwrap().unwrap();
    match disc {
        PeerEvent::Disconnected { device_id, reason } => {
            assert_eq!(device_id, a.id);
            assert_eq!(reason, DisconnectReason::Backpressure);
        }
        other => panic!("expected Disconnected(Backpressure), got {other:?}"),
    }
    assert!(b.pool.pending_event_count() <= 2, "pending event count must stay bounded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pairing_queue_saturation_drops_excess_pairing_but_keeps_first() {
    // 待取配对队列容量为 1：两条配对 ALPN 入站连接只保留第一条，第二条被有界丢弃。
    let b_identity = Identity::generate().unwrap();
    let a_identity = Identity::generate().unwrap();
    let c_identity = Identity::generate().unwrap();
    let mut config = test_config();
    config.pairing_queue_capacity = 1;
    let b = bind_device(b_identity, config).await;

    // 使用 PairingBackend 的生产拨号路径建立两条配对连接（对方在 b 的配对队列里排队）。
    let backend = TcpTlsPairingBackend::new();
    let ctx = |id: &Identity| TransportContext {
        identity: Arc::new(id.clone()),
        trusted: TrustedSet::new(),
        handshake_timeout: Duration::from_secs(2),
    };
    let a_conn = backend
        .dial_pairing(b.addr, ctx(&a_identity))
        .await
        .unwrap_or_else(|e| panic!("first pairing dial must succeed: {e}"));
    // 第二条配对连接入站后会被容量为 1 的配对队列丢弃并关闭，直接等待对端看到关闭错误。
    if let Ok(mut c_conn) = backend.dial_pairing(b.addr, ctx(&c_identity)).await {
        let closed = timeout(Duration::from_secs(2), c_conn.recv_frame())
            .await
            .expect("timed out waiting for overflow pairing connection to close");
        assert!(closed.is_err(), "overflow pairing connection must be closed by server");
    }

    // B 从配对队列取一条：必须是先到的 A，且之后再取应为空（第二条已被有界丢弃）。
    let first: Box<dyn PairingTransport> = timeout(Duration::from_secs(2), b.pool.next_pairing())
        .await
        .unwrap()
        .expect("first pairing connection must be queued");
    assert_eq!(first.peer_device_id().unwrap(), a_identity.fingerprint.device_id());
    assert!(
        timeout(Duration::from_millis(200), b.pool.next_pairing()).await.is_err(),
        "second pairing connection must be dropped by bounded pairing queue"
    );
    drop(a_conn);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_handshake_queue_overflows_cleanly_and_stays_bounded() {
    // 已完成握手队列容量设 1：未消费的已接受业务连接只保留 1 条，多余新连接被丢弃并释放，不无限堆积。
    let server_id = Identity::generate().unwrap();
    let client_id = Identity::generate().unwrap();
    let server_dev = server_id.fingerprint.device_id();
    let client_dev = client_id.fingerprint.device_id();

    let backend = TcpTlsBackend::with_limits(8, 1, 1);
    let listener = backend
        .bind(
            "127.0.0.1:0".parse().unwrap(),
            TransportContext {
                identity: Arc::new(server_id),
                trusted: TrustedSet::from_device_ids([client_dev]),
                handshake_timeout: Duration::from_secs(2),
            },
        )
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();

    // 连续完成 3 次握手而不消费 listener.accept()：前 1 条入队，后 2 条被有界丢弃。
    let client_ctx = || TransportContext {
        identity: Arc::new(client_id.clone()),
        trusted: TrustedSet::from_device_ids([server_dev]),
        handshake_timeout: Duration::from_secs(2),
    };
    let mut streams = Vec::new();
    for _ in 0..3 {
        streams.push(backend.dial_fast(addr, server_dev, client_ctx()).await.unwrap());
    }
    let (closed_tx, mut closed_rx) = tokio::sync::mpsc::channel::<usize>(3);
    for (idx, mut stream) in streams.into_iter().enumerate() {
        let tx = closed_tx.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 1];
            if matches!(stream.read(&mut buf).await, Ok(0) | Err(_)) {
                let _ = tx.send(idx).await;
            }
        });
    }
    // 3 条已完成握手中，容量为 1 的队列必须丢弃并关闭其中 2 条。
    for _ in 0..2 {
        timeout(Duration::from_secs(2), closed_rx.recv())
            .await
            .expect("timed out waiting for overflow handshake stream to close")
            .expect("closed channel unexpectedly ended");
    }
    let accepted = listener.accept().await.unwrap();
    match accepted {
        AcceptedTransport::Fast { peer_id, .. } => assert_eq!(peer_id, client_dev),
        _ => panic!("expected fast"),
    }
    // 再取一条：队列里只保留容量内的一条，取走后应等待而不是拿到第 2/3 条。
    let extra = timeout(Duration::from_millis(150), listener.accept()).await;
    assert!(extra.is_err(), "excess completed handshakes must be dropped by bounded queue");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_channel_saturation_closes_only_slow_link_keeping_fast_control() {
    // 两次慢通道中，待取队列容量 1：第二条被有界丢弃，快通道不受影响。
    let (small, large) = ordered_pair();
    let mut b_cfg = test_config();
    b_cfg.slow_link_queue_capacity = 1;
    b_cfg.reconnect_interval = Duration::from_secs(60);
    let a = bind_device(small, test_config()).await;
    let b = bind_device(large, b_cfg).await;
    connect_pair(&a, &b).await;

    let mut s1 = a.pool.open_slow_channel(b.id).await.unwrap();
    let mut s2 = a.pool.open_slow_channel(b.id).await.unwrap();
    // 队列容量 1：被丢弃的那一条慢通道会立即关闭（next_event 返回 None）。
    timeout(Duration::from_secs(2), async {
        tokio::select! {
            ev = s1.next_event() => assert!(ev.is_none(), "overflow slow link must close cleanly"),
            ev = s2.next_event() => assert!(ev.is_none(), "overflow slow link must close cleanly"),
        }
    })
    .await
    .expect("timed out waiting for overflow slow link to close");

    let fast = Frame::Input { seq: 7, ts_us: 8, event: InputEvent::Key { code: 30, pressed: true } };
    a.pool.try_send(b.id, fast.clone()).unwrap();
    let got = timeout(Duration::from_secs(2), b.pool.recv_frame()).await.unwrap().unwrap();
    assert_eq!(got.1, fast, "fast control must remain usable under slow queue saturation");

    // 待取队列里只有 1 条慢链接；取走后不应立刻出现第二条。
    let first = timeout(Duration::from_secs(2), b.pool.next_slow()).await.unwrap().unwrap();
    let second = timeout(Duration::from_millis(150), b.pool.next_slow()).await;
    assert!(second.is_err(), "overflow slow link must be dropped, not queued");
    drop(s1);
    drop(s2);
    drop(first);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_channel_event_queue_overflow_closes_channel_so_waiter_finishes() {
    // 慢通道默认事件队列容量为 DEFAULT_SLOW_EVENTS_QUEUE (8)：消费端不读取时，超过容量触发满载，
    // 慢通道关闭（next_event 返回 None），调用方不会永远等待；同一对等设备的快通道不受影响。
    let (small, large) = ordered_pair();
    let mut a_cfg = test_config();
    a_cfg.reconnect_interval = Duration::from_secs(60);
    let mut b_cfg = test_config();
    b_cfg.reconnect_interval = Duration::from_secs(60);
    let a = bind_device(small, a_cfg).await;
    let b = bind_device(large, b_cfg).await;
    connect_pair(&a, &b).await;

    let sender = a.pool.open_slow_channel(b.id).await.unwrap();
    let mut receiver = timeout(Duration::from_secs(2), b.pool.next_slow()).await.unwrap().unwrap();

    // 慢通道默认事件队列容量为 8。发送 10 份小剪贴板且消费端不读取事件：
    // 第 9 份完成时会撑满事件队列并关闭慢通道，等待方最终看到 None 而不是无限悬挂。
    for rev in 0..10u64 {
        sender.send_clipboard(rev, a.id, b"payload").await.unwrap();
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !receiver.is_event_stream_closed() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "slow reader must close event stream once 8-slot queue overflows"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let mut got_completed = 0usize;
    let mut saw_end = false;
    for _ in 0..12 {
        match timeout(Duration::from_secs(2), receiver.next_event()).await {
            Ok(Some(kvm_transport::SlowEvent::Completed(_))) => got_completed += 1,
            Ok(None) => {
                saw_end = true;
                break;
            }
            Ok(Some(_)) => {}
            Err(_) => break,
        }
    }
    assert!(got_completed >= 1, "buffered completed events must still be delivered");
    assert!(saw_end, "event stream must end (None) after overflow closes the slow channel");

    // 快通道仍可用。
    let fast = Frame::Enter { serial: 9 };
    a.pool.try_send(b.id, fast.clone()).unwrap();
    let got = timeout(Duration::from_secs(2), b.pool.recv_frame()).await.unwrap().unwrap();
    assert_eq!(got.1, fast);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_capacity_bounds_are_enforced_before_queue_construction() {
    let identity = Identity::generate().unwrap();
    let config = PeerPoolConfig { inbox_queue_capacity: kvm_transport::MAX_QUEUE_CAPACITY + 1, ..Default::default() };
    let err = PeerPool::bind(identity, "127.0.0.1:0", config).await;
    assert!(matches!(err, Err(kvm_transport::TransportError::InvalidConfig(_))));

    let zero = PeerPoolConfig { send_queue_capacity: 0, ..Default::default() };
    let identity2 = Identity::generate().unwrap();
    assert!(matches!(
        PeerPool::bind(identity2, "127.0.0.1:0", zero).await,
        Err(kvm_transport::TransportError::InvalidConfig(_))
    ));

    let inverted = PeerPoolConfig { inbox_per_peer_capacity: 16, inbox_queue_capacity: 8, ..Default::default() };
    let identity3 = Identity::generate().unwrap();
    assert!(matches!(
        PeerPool::bind(identity3, "127.0.0.1:0", inverted).await,
        Err(kvm_transport::TransportError::InvalidConfig(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_dial_still_works_and_uses_production_role_dispatch() {
    let identity_b = Arc::new(Identity::generate().unwrap());
    let b_id = identity_b.fingerprint.device_id();
    let pool = Arc::new(PeerPool::bind((*identity_b).clone(), "127.0.0.1:0", test_config()).await.unwrap());
    let addr = pool.local_addr();
    let identity_a = Arc::new(support::pool::identity_less_than(b_id));
    let a_id = identity_a.fingerprint.device_id();
    pool.upsert_trusted_peer(a_id, [addr]);
    let _stream = raw_dial(identity_a, b_id, [b_id], addr, ChannelRole::FastControl).await;
    wait_for_connected(&pool, 1, Duration::from_secs(2)).await;
}
