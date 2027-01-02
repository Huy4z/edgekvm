//! Slow-data channel isolation: multi-MB clipboard streaming, cap enforcement,
//! and immediate rejection without touching fast control.

mod support;

use std::time::{Duration, Instant};

use kvm_core::ClipboardRejectReason;
use kvm_event::InputEvent;
use kvm_proto::{Frame, SlowFrame};
use kvm_transport::{DEFAULT_CLIPBOARD_MAX_BYTES, PeerPoolConfig, SlowEvent};
use support::pool::{recv_frame_from, spawn_device, spawn_device_with, test_config, wait_for_connected};

async fn connect_pair(a: &support::pool::SimDevice, b: &support::pool::SimDevice) {
    a.pool.upsert_trusted_peer(b.id, [b.addr]);
    b.pool.upsert_trusted_peer(a.id, [a.addr]);
    wait_for_connected(&a.pool, 1, Duration::from_secs(3)).await;
    wait_for_connected(&b.pool, 1, Duration::from_secs(3)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_megabyte_clipboard_stream_does_not_block_fast_control() {
    let mut config_a = test_config();
    config_a.clipboard_chunk_bytes = 4 * 1024;
    let a = spawn_device_with(config_a).await;
    let b = spawn_device().await;
    connect_pair(&a, &b).await;

    let sender = a.pool.open_slow_channel(b.id).await.unwrap();
    let mut receiver = tokio::time::timeout(Duration::from_secs(2), b.pool.next_slow()).await.unwrap().unwrap();
    assert_eq!(receiver.peer_id(), a.id);

    let pattern = "EdgeKVM-text-clipboard-stream-0123456789\n";
    let mut text = String::with_capacity(3 * 1024 * 1024);
    while text.len() < 3 * 1024 * 1024 {
        text.push_str(pattern);
    }
    text.truncate(3 * 1024 * 1024);
    let expected = text.clone();
    let slow_bytes = text.into_bytes();
    let rev = 42;
    let owner = a.id;

    let sender_task = tokio::spawn(async move {
        sender.send_clipboard(rev, owner, &slow_bytes).await.unwrap();
    });
    let receiver_task = tokio::spawn(async move {
        let event = tokio::time::timeout(Duration::from_secs(10), receiver.next_event())
            .await
            .expect("timed out waiting for clipboard completion")
            .expect("slow link closed");
        match event {
            SlowEvent::Completed(text) => text,
            other => panic!("unexpected slow event: {other:?}"),
        }
    });

    let mut max_latency = Duration::ZERO;
    for seq in 0..120u32 {
        let frame =
            Frame::Input { seq, ts_us: seq as u64, event: InputEvent::MouseMotion { dx: (seq as i16 % 7) - 3, dy: 1 } };
        let started = Instant::now();
        a.pool.try_send(b.id, frame.clone()).unwrap();
        let got = recv_frame_from(&b.pool, a.id, Duration::from_secs(2)).await;
        assert_eq!(got, frame);
        max_latency = max_latency.max(started.elapsed());
    }
    assert!(
        max_latency < Duration::from_millis(500),
        "fast control latency spiked to {max_latency:?} while slow clipboard streamed"
    );

    tokio::time::timeout(Duration::from_secs(10), sender_task)
        .await
        .expect("sender timed out")
        .expect("sender task panicked");
    let completed = tokio::time::timeout(Duration::from_secs(10), receiver_task)
        .await
        .expect("receiver timed out")
        .expect("receiver task panicked");
    assert_eq!(completed.rev, rev);
    assert_eq!(completed.owner, owner);
    assert_eq!(completed.text, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_clipboard_stream_is_rejected_without_affecting_fast_control() {
    assert_eq!(PeerPoolConfig::default().max_clipboard_bytes, DEFAULT_CLIPBOARD_MAX_BYTES);
    assert_eq!(DEFAULT_CLIPBOARD_MAX_BYTES, 4 * 1024 * 1024);

    let a = spawn_device().await;
    let b = spawn_device().await;
    connect_pair(&a, &b).await;

    let mut sender = a.pool.open_slow_channel(b.id).await.unwrap();
    let mut receiver = tokio::time::timeout(Duration::from_secs(2), b.pool.next_slow()).await.unwrap().unwrap();

    // Declaring more than the default 4 MiB cap is rejected at DataStart.
    let oversized_total = (4 * 1024 * 1024 + 1) as u32;
    sender
        .send_frame(SlowFrame::DataStart { rev: 9, owner: a.id, total_len: oversized_total, sha256: [0u8; 32] })
        .await
        .unwrap();
    sender.flush().await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(2), receiver.next_event())
        .await
        .expect("rejection should arrive promptly")
        .unwrap();
    match event {
        SlowEvent::Rejected { rev, reason } => {
            assert_eq!(rev, 9);
            assert_eq!(reason, ClipboardRejectReason::TooLarge);
        }
        other => panic!("unexpected slow event: {other:?}"),
    }
    assert_eq!(receiver.buffered_bytes(), 0, "oversized stream must clear its buffer immediately");

    let reply = tokio::time::timeout(Duration::from_secs(2), sender.next_event())
        .await
        .expect("sender should receive DataReject")
        .unwrap();
    assert!(matches!(reply, SlowEvent::Rejected { rev: 9, reason: ClipboardRejectReason::TooLarge }));

    // Fast control is unaffected by the rejected slow stream.
    let fast = Frame::Input { seq: 1, ts_us: 2, event: InputEvent::Key { code: 30, pressed: true } };
    a.pool.try_send(b.id, fast.clone()).unwrap();
    assert_eq!(recv_frame_from(&b.pool, a.id, Duration::from_secs(2)).await, fast);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chunk_overflow_clears_memory_and_recovers_for_next_stream() {
    let mut config = test_config();
    config.max_clipboard_bytes = 64 * 1024;
    let c = spawn_device_with(config.clone()).await;
    let d = spawn_device_with(config).await;
    connect_pair(&c, &d).await;

    let sender = c.pool.open_slow_channel(d.id).await.unwrap();
    let mut receiver = tokio::time::timeout(Duration::from_secs(2), d.pool.next_slow()).await.unwrap().unwrap();

    // Declare exactly the configured cap, then stream chunks beyond it.
    sender
        .send_frame(SlowFrame::DataStart { rev: 5, owner: c.id, total_len: 64 * 1024, sha256: [0u8; 32] })
        .await
        .unwrap();
    let chunk = vec![b'a'; 32 * 1024];
    for seq in 0..3u32 {
        sender.send_frame(SlowFrame::DataChunk { rev: 5, seq, data: chunk.clone() }).await.unwrap();
    }
    sender.flush().await.unwrap();

    let event = tokio::time::timeout(Duration::from_secs(2), receiver.next_event())
        .await
        .expect("overflow should be rejected while streaming")
        .unwrap();
    match event {
        SlowEvent::Rejected { rev, reason } => {
            assert_eq!(rev, 5);
            assert_eq!(reason, ClipboardRejectReason::TooLarge);
        }
        other => panic!("unexpected slow event: {other:?}"),
    }
    assert_eq!(receiver.buffered_bytes(), 0, "overflow must clear buffered bytes immediately");

    // The same channel can still assemble a valid small stream after rejection.
    sender.send_clipboard(6, c.id, b"recovered clipboard").await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(2), receiver.next_event())
        .await
        .expect("valid stream after rejection")
        .unwrap();
    match event {
        SlowEvent::Completed(text) => {
            assert_eq!(text.rev, 6);
            assert_eq!(text.owner, c.id);
            assert_eq!(text.text, "recovered clipboard");
        }
        other => panic!("unexpected slow event: {other:?}"),
    }
    assert_eq!(receiver.buffered_bytes(), 0);

    let fast = Frame::Enter { serial: 11 };
    c.pool.try_send(d.id, fast.clone()).unwrap();
    assert_eq!(recv_frame_from(&d.pool, c.id, Duration::from_secs(2)).await, fast);
}
