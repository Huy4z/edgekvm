//! 双端端到端集成测试：真实回环 TCP+TLS 1.3 (mTLS) + `run_session` +
//! `MockEdgeCapture`/`MockInputInjector`。
//!
//! 覆盖四个核心场景：
//! 1. A 热键切到 B，发送鼠标/键盘，B 正确注入；
//! 2. 按住键切回，B 自动收到合成抬起、A 松键后解除抓取；
//! 3. 反向切换：B 热键控制 A；
//! 4. 按住 Ctrl 和鼠标左键时突然断网，B 必须自动释放所有卡键。

use std::time::Duration;

use kvm_daemon::runtime::{SessionOutcome, run_session};
use kvm_event::InputEvent;
use kvm_event::keycode::{BTN_LEFT, Hotkey, KEY_A, KEY_LEFTALT, KEY_LEFTCTRL, KEY_LEFTSHIFT, KEY_SPACE};
use kvm_platform::GrabMask;
use kvm_platform::mock::{MockEdgeCapture, MockEdgeCaptureHandle, MockInputInjector};
use kvm_transport::{Identity, TcpListener, TlsSetup, connect};
use tokio::sync::watch;
use tokio::time::{Instant, sleep};

fn hk() -> Hotkey {
    Hotkey::parse("LEFTCTRL+LEFTALT+SPACE").unwrap()
}

async fn press_hotkey(h: &MockEdgeCaptureHandle) {
    for k in [KEY_LEFTCTRL, KEY_LEFTALT, KEY_SPACE] {
        h.push_input(InputEvent::Key { code: k, pressed: true }).await;
    }
    for k in [KEY_SPACE, KEY_LEFTALT, KEY_LEFTCTRL] {
        h.push_input(InputEvent::Key { code: k, pressed: false }).await;
    }
}

async fn wait_until(desc: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for: {desc}");
        sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn bidirectional_control_and_disconnect_stuck_key_recovery() {
    let id_a = Identity::generate().unwrap();
    let id_b = Identity::generate().unwrap();
    let tls_a = TlsSetup::new(&id_a, &[id_b.fingerprint]).unwrap();
    let tls_b = TlsSetup::new(&id_b, &[id_a.fingerprint]).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0", &tls_a).await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (conn_a_task, conn_b_res) = tokio::join!(listener.accept(), connect(addr, &tls_b));
    let conn_a = conn_a_task.unwrap();
    let conn_b = conn_b_res.unwrap();

    let (mut cap_a, handle_a) = MockEdgeCapture::new();
    let (mut cap_b, handle_b) = MockEdgeCapture::new();
    let mut emu_a = MockInputInjector::new();
    let mut emu_b = MockInputInjector::new();
    let emu_a_obs = emu_a.clone();
    let emu_b_obs = emu_b.clone();

    let (shut_a_tx, shut_a_rx) = watch::channel(false);
    let (shut_b_tx, shut_b_rx) = watch::channel(false);

    let task_a = tokio::spawn(async move { run_session(conn_a, &mut cap_a, &mut emu_a, hk(), true, shut_a_rx).await });
    let task_b = tokio::spawn(async move { run_session(conn_b, &mut cap_b, &mut emu_b, hk(), false, shut_b_rx).await });

    // 留一点时间完成初始 Hello 握手
    sleep(Duration::from_millis(50)).await;

    // 1) A 热键切到 B，移动鼠标并输入 Shift+A
    press_hotkey(&handle_a).await;
    wait_until("A grabbed both pointer and keyboard", || handle_a.grab_mask() == GrabMask::BOTH).await;

    handle_a.push_input(InputEvent::MouseMotion { dx: 12, dy: -8 }).await;
    handle_a.push_input(InputEvent::Key { code: KEY_LEFTSHIFT, pressed: true }).await;
    handle_a.push_input(InputEvent::Key { code: KEY_A, pressed: true }).await;
    handle_a.push_input(InputEvent::Key { code: KEY_A, pressed: false }).await;

    wait_until("B received 4 events", || emu_b_obs.snapshot().len() >= 4).await;
    assert_eq!(
        emu_b_obs.take(),
        vec![
            InputEvent::MouseMotion { dx: 12, dy: -8 },
            InputEvent::Key { code: KEY_LEFTSHIFT, pressed: true },
            InputEvent::Key { code: KEY_A, pressed: true },
            InputEvent::Key { code: KEY_A, pressed: false },
        ]
    );

    // 2) 在 Shift 仍按住时按热键切回：B 必须收到合成的 Shift 抬起，A 松键后解除抓取
    press_hotkey(&handle_a).await;
    handle_a.push_input(InputEvent::Key { code: KEY_LEFTSHIFT, pressed: false }).await;
    wait_until("A ungrabbed", || handle_a.grab_mask() == GrabMask::NONE).await;
    wait_until("B got synthetic Shift release", || {
        emu_b_obs.snapshot().contains(&InputEvent::Key { code: KEY_LEFTSHIFT, pressed: false })
    })
    .await;
    let _ = emu_b_obs.take();

    // 3) 反向：B 热键控制 A，按住 Ctrl 和鼠标左键，然后 B 突然断开
    press_hotkey(&handle_b).await;
    wait_until("B grabbed both pointer and keyboard", || handle_b.grab_mask() == GrabMask::BOTH).await;

    handle_b.push_input(InputEvent::Key { code: KEY_LEFTCTRL, pressed: true }).await;
    handle_b.push_input(InputEvent::MouseButton { button: BTN_LEFT, pressed: true }).await;
    wait_until("A received Ctrl+BTN_LEFT down", || emu_a_obs.snapshot().len() >= 2).await;
    let _ = emu_a_obs.take();

    // 模拟 B 突然退出/断网
    let _ = shut_b_tx.send(true);
    let outcome_b = task_b.await.unwrap();
    assert_eq!(outcome_b, SessionOutcome::Shutdown);
    assert_eq!(handle_b.grab_mask(), GrabMask::NONE, "B must release grab on shutdown");

    // A 检测到断线后，必须自动合成 Ctrl 与左键的抬起事件（绝不卡键）
    let outcome_a = task_a.await.unwrap();
    assert_eq!(outcome_a, SessionOutcome::PeerDisconnected);
    assert!(emu_a_obs.release_all_count() >= 1, "cleanup must call injector release_all");
    let cleanup_events = emu_a_obs.take();
    assert!(
        cleanup_events.contains(&InputEvent::Key { code: KEY_LEFTCTRL, pressed: false }),
        "expected synthetic Ctrl release, got {cleanup_events:?}"
    );
    assert!(
        cleanup_events.contains(&InputEvent::MouseButton { button: BTN_LEFT, pressed: false }),
        "expected synthetic BTN_LEFT release, got {cleanup_events:?}"
    );
    drop(shut_a_tx);
}

#[tokio::test]
async fn escape_hotkey_capture_event_ends_session_and_releases_grab() {
    let id_a = Identity::generate().unwrap();
    let id_b = Identity::generate().unwrap();
    let tls_a = TlsSetup::new(&id_a, &[id_b.fingerprint]).unwrap();
    let tls_b = TlsSetup::new(&id_b, &[id_a.fingerprint]).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0", &tls_a).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (conn_a_task, conn_b_res) = tokio::join!(listener.accept(), connect(addr, &tls_b));
    let conn_a = conn_a_task.unwrap();
    let conn_b = conn_b_res.unwrap();

    let (mut cap_a, handle_a) = MockEdgeCapture::new();
    let (mut cap_b, _handle_b) = MockEdgeCapture::new();
    let mut emu_a = MockInputInjector::new();
    let emu_a_obs = emu_a.clone();
    let mut emu_b = MockInputInjector::new();

    let (shut_a_tx, shut_a_rx) = watch::channel(false);
    let (shut_b_tx, shut_b_rx) = watch::channel(false);

    let task_a = tokio::spawn(async move { run_session(conn_a, &mut cap_a, &mut emu_a, hk(), true, shut_a_rx).await });
    let task_b = tokio::spawn(async move { run_session(conn_b, &mut cap_b, &mut emu_b, hk(), false, shut_b_rx).await });

    sleep(Duration::from_millis(50)).await;
    press_hotkey(&handle_a).await;
    wait_until("A grabbed both pointer and keyboard", || handle_a.grab_mask() == GrabMask::BOTH).await;

    handle_a.trigger_escape_hotkey().await;
    let outcome_a = task_a.await.unwrap();
    assert_eq!(outcome_a, SessionOutcome::EscapeHotkey);
    assert_eq!(handle_a.grab_mask(), GrabMask::NONE);
    assert!(emu_a_obs.release_all_count() >= 1);

    let _ = shut_b_tx.send(true);
    let _ = task_b.await.unwrap();
    drop(shut_a_tx);
}
