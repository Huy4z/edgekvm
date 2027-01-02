use super::*;
use kvm_event::InputEvent;
use kvm_proto::Frame;
use std::time::Duration;

fn dev(seed: u8) -> DeviceId {
    DeviceId([seed; 32])
}

fn insert_dummy_link(pool: &PeerPool, peer_id: DeviceId) -> u64 {
    let mut state = lock_state(&pool.inner);
    state.next_epoch += 1;
    let epoch = state.next_epoch;
    let (tx_link, rx_link) = {
        let (a, _b) = tokio::io::duplex(1024);
        crate::channel::PeerLink::spawn(a, peer_id, "127.0.0.1:1".parse().unwrap(), PeerLinkConfig::default()).split()
    };
    let driver = tokio::spawn(async move {
        let _ = rx_link;
    });
    state.links.insert(
        peer_id,
        ActiveLink {
            epoch,
            sender: tx_link,
            peer_addr: "127.0.0.1:1".parse().unwrap(),
            initiated_by_local: true,
            driver,
        },
    );
    epoch
}

#[test]
fn event_slots_are_lossless_bounded_and_ordered_disconnect_before_connect() {
    let mut slots = EventSlots::default();
    // 重复抖动：多次连/断折叠后每个设备最多保留 2 条（Disconnected 先于最新 Connected）。
    for _ in 0..50 {
        slots.push(PeerEvent::Connected {
            device_id: dev(1),
            peer_addr: "127.0.0.1:1".parse().unwrap(),
            initiated_by_local: true,
        });
        slots.push(PeerEvent::Disconnected { device_id: dev(1), reason: DisconnectReason::PeerClosed });
    }
    slots.push(PeerEvent::Connected {
        device_id: dev(1),
        peer_addr: "127.0.0.1:1".parse().unwrap(),
        initiated_by_local: true,
    });
    assert!(slots.len() <= MAX_PENDING_EVENTS_PER_DEVICE, "event slots must stay bounded, got {}", slots.len());

    // 取出顺序：先 Disconnected 再 Connected。
    let first = slots.pop_any().expect("disconnect event");
    assert!(matches!(first, PeerEvent::Disconnected { .. }));
    let second = slots.pop_any().expect("connected event");
    assert!(matches!(second, PeerEvent::Connected { .. }));
    assert!(slots.pop_any().is_none());
}

#[test]
fn event_slots_disconnect_connected_disconnect_collapses_to_latest_disconnect() {
    let mut slots = EventSlots::default();
    let other_connected = PeerEvent::Connected {
        device_id: dev(9),
        peer_addr: "127.0.0.1:9".parse().unwrap(),
        initiated_by_local: false,
    };
    slots.push(PeerEvent::Disconnected { device_id: dev(1), reason: DisconnectReason::PeerClosed });
    slots.push(other_connected.clone());
    slots.push(PeerEvent::Connected {
        device_id: dev(1),
        peer_addr: "127.0.0.1:1".parse().unwrap(),
        initiated_by_local: true,
    });
    // 此时 dev(1) 队列为 [Disconnected(PeerClosed), Connected]，再推入 Disconnected(Backpressure)
    // 必须折叠为 [Disconnected(Backpressure)]，不得出现 [Connected, Disconnected]。
    slots.push(PeerEvent::Disconnected { device_id: dev(1), reason: DisconnectReason::Backpressure });

    assert_eq!(slots.count_for(dev(1)), 1);
    assert_eq!(slots.count_for(dev(9)), 1);
    assert_eq!(slots.pop_any(), Some(other_connected));
    assert_eq!(
        slots.pop_any(),
        Some(PeerEvent::Disconnected { device_id: dev(1), reason: DisconnectReason::Backpressure })
    );
    assert!(slots.pop_any().is_none());
}

#[tokio::test]
async fn revoke_before_registration_blocks_in_flight_fast_link() {
    let identity = Identity::generate().unwrap();
    let peer_identity = Identity::generate().unwrap();
    let peer_id = peer_identity.fingerprint.device_id();
    let pool = PeerPool::bind(identity, "127.0.0.1:0", PeerPoolConfig::default()).await.unwrap();
    // 模拟握手已完成但注册尚未发生；此时撤销完成。
    pool.inner.trusted.trust_device(peer_id);
    pool.revoke_peer(peer_id);
    let (a, _b) = tokio::io::duplex(1024);
    crate::peer_driver::register_active(&pool.inner, peer_id, "127.0.0.1:9".parse().unwrap(), Box::new(a), false);
    assert!(!pool.is_connected(peer_id), "revoked in-flight fast link must not register");
}

#[tokio::test]
async fn stale_epoch_frames_are_rejected_and_per_peer_quota_is_isolated() {
    let identity = Identity::generate().unwrap();
    let pool = PeerPool::bind(
        identity,
        "127.0.0.1:0",
        PeerPoolConfig { inbox_per_peer_capacity: 2, inbox_queue_capacity: 16, ..Default::default() },
    )
    .await
    .unwrap();
    let peer_a = dev(11);
    let peer_b = dev(22);
    let epoch_a = insert_dummy_link(&pool, peer_a);

    // B 没有登记链接（current_epoch = None），任何 epoch 都不应被接受进队列。
    assert!(pool.inner.try_route_inbox(peer_b, 999, Frame::Ping { nonce: 1 }));
    assert!(pool.try_recv_frame().is_none(), "frame for peer without current link must be rejected");

    // A 的旧 epoch 帧被拒绝（不消耗配额、不影响新连接）。
    assert!(pool.inner.try_route_inbox(peer_a, epoch_a + 100, Frame::Ping { nonce: 2 }));
    assert!(pool.try_recv_frame().is_none(), "stale epoch frame must not enter inbox");

    // A 的当前 epoch 配额为 2：第 3 帧超限返回 false（由驱动断开 A），不会影响 B。
    assert!(pool.inner.try_route_inbox(peer_a, epoch_a, Frame::Ack { serial: 1 }));
    assert!(pool.inner.try_route_inbox(peer_a, epoch_a, Frame::Ack { serial: 2 }));
    assert!(!pool.inner.try_route_inbox(peer_a, epoch_a, Frame::Ack { serial: 3 }));
    let (from, frame) = pool.try_recv_frame().expect("frame from peer A");
    assert_eq!(from, peer_a);
    assert_eq!(frame, Frame::Ack { serial: 1 });
}

#[tokio::test]
async fn disconnect_revoke_and_pop_filter_purge_stale_epoch_frames() {
    let identity = Identity::generate().unwrap();
    let pool = PeerPool::bind(
        identity,
        "127.0.0.1:0",
        PeerPoolConfig { inbox_per_peer_capacity: 2, inbox_queue_capacity: 8, ..Default::default() },
    )
    .await
    .unwrap();
    let peer_a = dev(31);
    let key_down = Frame::Input { seq: 1, ts_us: 1, event: InputEvent::Key { code: 30, pressed: true } };

    // 1) 连接 e1 填满 2 帧后断连：inbox 中旧帧与 total 必须立刻清空。
    let e1 = insert_dummy_link(&pool, peer_a);
    assert!(pool.inner.try_route_inbox(peer_a, e1, key_down.clone()));
    assert!(pool.inner.try_route_inbox(peer_a, e1, key_down.clone()));
    assert_eq!(lock_inbox(&pool.inner).total, 2);
    pool.disconnect_peer(peer_a, DisconnectReason::Backpressure);
    assert_eq!(lock_inbox(&pool.inner).total, 0);
    assert!(pool.try_recv_frame().is_none(), "stale KeyDown must not be delivered after disconnect");

    // 2) 重连得到 e2：旧配额已清零，可完整收满 2 帧；撤销后同样立刻清空。
    let e2 = insert_dummy_link(&pool, peer_a);
    assert_ne!(e1, e2);
    assert!(pool.inner.try_route_inbox(peer_a, e2, Frame::Ack { serial: 10 }));
    assert!(pool.inner.try_route_inbox(peer_a, e2, Frame::Ack { serial: 11 }));
    pool.revoke_peer(peer_a);
    assert_eq!(lock_inbox(&pool.inner).total, 0);
    assert!(pool.try_recv_frame().is_none(), "stale frames must not be delivered after revoke");

    // 3) 弹出时校验 epoch：即便 inbox 中残留旧 epoch 帧，pop_inbox 也必须跳过并只交付当前 epoch。
    let e3 = insert_dummy_link(&pool, peer_a);
    {
        let mut inbox = lock_inbox(&pool.inner);
        inbox.push(peer_a, e2, key_down);
        inbox.push(peer_a, e3, Frame::Ack { serial: 99 });
    }
    assert_eq!(pool.try_recv_frame(), Some((peer_a, Frame::Ack { serial: 99 })));
    assert_eq!(lock_inbox(&pool.inner).total, 0);
}

#[tokio::test]
async fn inbox_pops_fairly_round_robin_without_starving_large_device_id() {
    let identity = Identity::generate().unwrap();
    let pool = PeerPool::bind(
        identity,
        "127.0.0.1:0",
        PeerPoolConfig { inbox_per_peer_capacity: 4, inbox_queue_capacity: 16, ..Default::default() },
    )
    .await
    .unwrap();
    let small = dev(1);
    let large = dev(250);
    let e_small = insert_dummy_link(&pool, small);
    let e_large = insert_dummy_link(&pool, large);

    for seq in 0..3u32 {
        assert!(pool.inner.try_route_inbox(small, e_small, Frame::Ack { serial: seq }));
        assert!(pool.inner.try_route_inbox(large, e_large, Frame::Ack { serial: 100 + seq }));
    }

    let mut order = Vec::new();
    while let Some((from, _)) = pool.try_recv_frame() {
        order.push(from);
    }
    assert_eq!(order, vec![small, large, small, large, small, large], "round-robin must interleave small and large");
}

#[tokio::test]
async fn inbox_global_limit_evicts_hog_instead_of_disconnecting_innocent_peer() {
    let identity = Identity::generate().unwrap();
    let pool = PeerPool::bind(
        identity,
        "127.0.0.1:0",
        PeerPoolConfig { inbox_per_peer_capacity: 3, inbox_queue_capacity: 4, ..Default::default() },
    )
    .await
    .unwrap();
    let hog_a = dev(10);
    let hog_b = dev(20);
    let innocent = dev(30);
    let ea = insert_dummy_link(&pool, hog_a);
    let eb = insert_dummy_link(&pool, hog_b);
    let ec = insert_dummy_link(&pool, innocent);

    // hog_a 与 hog_b 联手把全局总容量 4 占满，而 innocent 当前占 0 槽位。
    assert!(pool.inner.try_route_inbox(hog_a, ea, Frame::Ack { serial: 1 }));
    assert!(pool.inner.try_route_inbox(hog_a, ea, Frame::Ack { serial: 2 }));
    assert!(pool.inner.try_route_inbox(hog_b, eb, Frame::Ack { serial: 3 }));
    assert!(pool.inner.try_route_inbox(hog_b, eb, Frame::Ack { serial: 4 }));
    assert_eq!(lock_inbox(&pool.inner).total, 4);

    // innocent 发来第 1 帧时不得被断开；应驱逐占满配额的源头设备并接纳 innocent 的帧。
    assert!(pool.inner.try_route_inbox(innocent, ec, Frame::Ack { serial: 99 }));
    assert!(pool.is_connected(innocent), "innocent peer must remain connected");
    assert!(!pool.is_connected(hog_a), "hog peer must be evicted under global backpressure");
    assert!(lock_inbox(&pool.inner).total <= 4);

    let ev = pool.try_next_event().expect("evicted hog disconnect event");
    assert_eq!(ev, PeerEvent::Disconnected { device_id: hog_a, reason: DisconnectReason::Backpressure });

    let mut received = Vec::new();
    while let Some(item) = pool.try_recv_frame() {
        received.push(item);
    }
    assert!(received.contains(&(innocent, Frame::Ack { serial: 99 })), "innocent peer's frame must be delivered");
    assert!(!received.iter().any(|(id, _)| *id == hog_a), "evicted hog frames must be purged");
}

#[test]
fn config_validate_enforces_queue_bounds_including_tokio_semaphore_limit() {
    assert!(PeerPoolConfig::default().validate().is_ok());
    // 边界值：0、超过 Tokio Semaphore::MAX_PERMITS、以及单设备配额大于总配额都拒绝并返回 InvalidConfig。
    assert!(matches!(
        PeerPoolConfig { send_queue_capacity: 0, ..Default::default() }.validate(),
        Err(TransportError::InvalidConfig(_))
    ));
    assert!(matches!(
        PeerPoolConfig { inbox_queue_capacity: MAX_QUEUE_CAPACITY + 1, ..Default::default() }.validate(),
        Err(TransportError::InvalidConfig(_))
    ));
    assert!(matches!(
        PeerPoolConfig { inbox_per_peer_capacity: 10, inbox_queue_capacity: 5, ..Default::default() }.validate(),
        Err(TransportError::InvalidConfig(_))
    ));
    assert!(
        PeerPoolConfig { inbox_per_peer_capacity: 1, inbox_queue_capacity: 1, ..Default::default() }.validate().is_ok()
    );
    assert!(PeerPoolConfig { inbox_queue_capacity: MAX_QUEUE_CAPACITY, ..Default::default() }.validate().is_ok());
}

#[tokio::test]
async fn shutdown_wakes_and_terminates_recv_frame_and_next_event() {
    let identity = Identity::generate().unwrap();
    let pool = Arc::new(PeerPool::bind(identity, "127.0.0.1:0", PeerPoolConfig::default()).await.unwrap());

    let p1 = pool.clone();
    let recv_task = tokio::spawn(async move { p1.recv_frame().await });
    let p2 = pool.clone();
    let event_task = tokio::spawn(async move { p2.next_event().await });

    tokio::task::yield_now().await;
    crate::peer_driver::shutdown(&pool.inner);

    assert_eq!(tokio::time::timeout(Duration::from_secs(1), recv_task).await.unwrap().unwrap(), None);
    assert_eq!(tokio::time::timeout(Duration::from_secs(1), event_task).await.unwrap().unwrap(), None);
    // 关闭后再次调用也应立即返回 None 而非永久阻塞。
    assert_eq!(tokio::time::timeout(Duration::from_secs(1), pool.recv_frame()).await.unwrap(), None);
    assert_eq!(tokio::time::timeout(Duration::from_secs(1), pool.next_event()).await.unwrap(), None);
}

#[tokio::test]
async fn stale_epoch_disconnect_and_frames_cannot_tear_down_replacement_link() {
    let identity = Identity::generate().unwrap();
    let pool = PeerPool::bind(
        identity,
        "127.0.0.1:0",
        PeerPoolConfig { reconnect_interval: Duration::from_secs(60), ..Default::default() },
    )
    .await
    .unwrap();
    let peer_id = DeviceId([0xAB; 32]);
    pool.inner.trusted.trust_device(peer_id);

    // 第一次登记：拿到 epoch e1。
    let (s1, _r1) = tokio::io::duplex(1024);
    crate::peer_driver::register_active(&pool.inner, peer_id, "127.0.0.1:1".parse().unwrap(), Box::new(s1), true);
    let e1 = lock_state(&pool.inner).links.get(&peer_id).unwrap().epoch;

    // 模拟重连：移除旧链接并登记新链接 e2（替代链接）。
    pool.disconnect_peer(peer_id, DisconnectReason::PeerClosed);
    assert!(!pool.is_connected(peer_id));
    let (s2, _r2) = tokio::io::duplex(1024);
    crate::peer_driver::register_active(&pool.inner, peer_id, "127.0.0.1:2".parse().unwrap(), Box::new(s2), true);
    let e2 = lock_state(&pool.inner).links.get(&peer_id).unwrap().epoch;
    assert_ne!(e1, e2);

    // 旧驱动晚到：用过期的 e1 发起 disconnect_if_epoch 不得摘除替代链接 e2。
    crate::peer_driver::disconnect_if_epoch(&pool.inner, peer_id, e1, DisconnectReason::Backpressure);
    assert!(pool.is_connected(peer_id), "late old-epoch cleanup must not remove the replacement link");

    // 旧驱动晚到的帧（携带 e1）不得进入聚合收帧队列，且不影响新链接。
    assert!(pool.inner.try_route_inbox(peer_id, e1, Frame::Ack { serial: 1 }));
    assert!(pool.try_recv_frame().is_none(), "stale-epoch frame must not be delivered");
    assert!(pool.inner.try_route_inbox(peer_id, e2, Frame::Ack { serial: 2 }));
    assert_eq!(pool.try_recv_frame().map(|(_, f)| f), Some(Frame::Ack { serial: 2 }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_and_concurrent_reconnect_preserve_disconnect_before_connect_order() {
    let identity = Identity::generate().unwrap();
    let pool = Arc::new(
        PeerPool::bind(
            identity,
            "127.0.0.1:0",
            PeerPoolConfig { reconnect_interval: Duration::from_secs(60), ..Default::default() },
        )
        .await
        .unwrap(),
    );
    let peer_id = DeviceId([0xCD; 32]);
    pool.inner.trusted.trust_device(peer_id);

    // 建立初始连接 e1 并消费初始 Connected 事件。
    let (s1, _r1) = tokio::io::duplex(1024);
    crate::peer_driver::register_active(&pool.inner, peer_id, "127.0.0.1:1".parse().unwrap(), Box::new(s1), true);
    assert!(matches!(pool.try_next_event(), Some(PeerEvent::Connected { device_id, .. }) if device_id == peer_id));

    // 先占住 events 锁，强制并发的 disconnect_peer 在持有 state 锁等待 events 时暂停；
    // 此时发起并发重连 register_active，必须被 state 锁串行化在 Disconnected 之后，
    // 绝不能抢先写入 Connected 再被后到的 Disconnected 抹掉。
    let events_guard = lock_events(&pool.inner);
    let pool_disc = pool.clone();
    let disc_thread = std::thread::spawn(move || {
        pool_disc.disconnect_peer(peer_id, DisconnectReason::Backpressure);
    });

    // 确定性等待 disconnect_peer 已拿到 state 锁并阻塞在 events 锁上。
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while pool.inner.state.try_lock().is_ok() {
        assert!(std::time::Instant::now() < deadline, "timed out waiting for disconnect_peer to hold state lock");
        std::thread::yield_now();
    }

    // 保留对端 duplex 句柄 _r2 在整个测试期间存活，避免线程退出释放 _r2 触发 PeerClosed 断连。
    let (s2, _r2) = tokio::io::duplex(1024);
    let pool_reconn = pool.clone();
    let handle = tokio::runtime::Handle::current();
    let addr2: SocketAddr = "127.0.0.1:2".parse().unwrap();
    let reconn_thread = std::thread::spawn(move || {
        let _enter = handle.enter();
        crate::peer_driver::register_active(&pool_reconn.inner, peer_id, addr2, Box::new(s2), true);
    });

    // 释放 events 锁，让两线程按 state -> events 锁顺序完成。
    drop(events_guard);
    disc_thread.join().unwrap();
    reconn_thread.join().unwrap();

    assert!(pool.is_connected(peer_id), "reconnected link must remain live");
    assert_eq!(
        pool.try_next_event(),
        Some(PeerEvent::Disconnected { device_id: peer_id, reason: DisconnectReason::Backpressure })
    );
    assert_eq!(
        pool.try_next_event(),
        Some(PeerEvent::Connected { device_id: peer_id, peer_addr: addr2, initiated_by_local: true })
    );
    assert!(pool.try_next_event().is_none());
}
