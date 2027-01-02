//! 场景 2：端到端模拟验证默认「点击切换焦点屏幕」、切换跟随模式、焦点锁定、边缘缓冲与逃生热键。

mod sim_harness;

use std::time::Duration;

use kvm_core::{FocusMode, LocalSwitches};
use kvm_event::keycode::{BTN_LEFT, KEY_1, KEY_A, KEY_LEFTALT, KEY_LEFTCTRL};
use kvm_event::{InputEvent, ScrollAxis};
use kvm_platform::GrabMask;
use kvm_transport::InMemoryDiscoveryHub;
use sim_harness::{SimNode, arrange_horizontal_line, pair_nodes, wait_group_converged, wait_until};

async fn push_left_alt_digit(node: &SimNode, index: u16) {
    let code = KEY_1 + index;
    node.capture.push_input(InputEvent::Key { code: KEY_LEFTALT, pressed: true }).await;
    node.capture.push_input(InputEvent::Key { code, pressed: true }).await;
    node.capture.push_input(InputEvent::Key { code, pressed: false }).await;
    node.capture.push_input(InputEvent::Key { code: KEY_LEFTALT, pressed: false }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn click_to_focus_follow_mode_focus_lock_edge_buffer_and_escape_hotkey() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc2-a", "Dev-A").await;
    let b = SimNode::spawn(&hub, "sc2-b", "Dev-B").await;
    let c = SimNode::spawn(&hub, "sc2-c", "Dev-C").await;

    pair_nodes(&a, &b).await;
    pair_nodes(&b, &c).await;
    wait_group_converged(&[&a, &b, &c]).await;
    arrange_horizontal_line(&a, &[&a, &b, &c]).await;

    // 确认 A 与 B 之间产生了共享边，且平台层注册了外轮廓边缘屏障。
    let snap_a = a.handle.snapshot().await.unwrap();
    assert!(
        snap_a.workspace.shared_edges.iter().any(|e| {
            (e.a_device == a.id() && e.b_device == b.id()) || (e.a_device == b.id() && e.b_device == a.id())
        }),
        "A and B must share an edge portal"
    );
    assert!(!a.capture.edge_portals().is_empty(), "A must register local edge portals");

    // 1) 默认 Click 模式：把 A 的指针放到右边缘附近，向右滑过共享边进入 B（未点击）。
    a.handle.set_local_pointer_xy(1910, 540).await.unwrap();
    a.capture.push_input(InputEvent::MouseMotion { dx: 20, dy: 0 }).await;

    wait_until("A pointer crosses to B without grabbing keyboard", Duration::from_secs(3), || async {
        a.capture.grab_mask() == GrabMask::POINTER
            && a.handle
                .snapshot()
                .await
                .map(|s| s.routing.pointer_device == b.id() && s.routing.focused_device == a.id())
                .unwrap_or(false)
    })
    .await;

    // 未点击前：滚轮与鼠标移动注入到 B，但键盘按键留在 A（不发给 B）！
    let _ = b.injector.take();
    a.capture.push_input(InputEvent::MouseMotion { dx: 5, dy: 3 }).await;
    a.capture.push_input(InputEvent::MouseScroll { axis: ScrollAxis::Vertical, value: -2 }).await;
    a.capture.push_input(InputEvent::Key { code: KEY_A, pressed: true }).await;
    a.capture.push_input(InputEvent::Key { code: KEY_A, pressed: false }).await;

    wait_until("B receives mouse motion and scroll", Duration::from_secs(3), || async {
        let evs = b.injector.snapshot();
        evs.contains(&InputEvent::MouseMotion { dx: 5, dy: 3 })
            && evs.contains(&InputEvent::MouseScroll { axis: ScrollAxis::Vertical, value: -2 })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    let b_evs = b.injector.take();
    assert!(
        !b_evs.iter().any(|e| matches!(e, InputEvent::Key { .. })),
        "keystrokes must stay on A before clicking on B, got {b_evs:?}"
    );

    // 在 B 上点击鼠标左键 -> 焦点屏幕切到 B，随后键盘按键注入 B！
    a.capture.push_input(InputEvent::MouseButton { button: BTN_LEFT, pressed: true }).await;
    a.capture.push_input(InputEvent::MouseButton { button: BTN_LEFT, pressed: false }).await;

    wait_until("click switches keyboard focus to B", Duration::from_secs(3), || async {
        a.capture.grab_mask() == GrabMask::BOTH
            && a.handle.snapshot().await.map(|s| s.routing.focused_device == b.id()).unwrap_or(false)
    })
    .await;

    a.capture.push_input(InputEvent::Key { code: KEY_1, pressed: true }).await;
    a.capture.push_input(InputEvent::Key { code: KEY_1, pressed: false }).await;
    wait_until("B receives KEY_1 after click", Duration::from_secs(3), || async {
        let evs = b.injector.snapshot();
        evs.contains(&InputEvent::Key { code: KEY_1, pressed: true })
            && evs.contains(&InputEvent::Key { code: KEY_1, pressed: false })
    })
    .await;
    let _ = b.injector.take();

    // 2) 触发逃生热键：按住 Ctrl 时按下逃生热键 -> A 立即释放全部抓取归还本机，B 收到 Ctrl 抬起且不卡键！
    a.capture.push_input(InputEvent::Key { code: KEY_LEFTCTRL, pressed: true }).await;
    wait_until("B receives Ctrl down", Duration::from_secs(3), || async {
        b.injector.snapshot().contains(&InputEvent::Key { code: KEY_LEFTCTRL, pressed: true })
    })
    .await;
    let _ = b.injector.take();

    a.capture.trigger_escape_hotkey().await;
    wait_until("escape hotkey returns A grab to NONE and releases Ctrl on B", Duration::from_secs(3), || async {
        a.capture.grab_mask() == GrabMask::NONE
            && a.handle
                .snapshot()
                .await
                .map(|s| s.routing.pointer_device == a.id() && s.routing.focused_device == a.id())
                .unwrap_or(false)
            && b.injector.snapshot().contains(&InputEvent::Key { code: KEY_LEFTCTRL, pressed: false })
    })
    .await;
    let _ = b.injector.take();

    // 3) 开启焦点锁定：鼠标推过共享边被拦截，无法切到 B。
    a.handle.set_focus_locked(true).await.unwrap();
    a.handle.set_local_pointer_xy(1915, 540).await.unwrap();
    a.capture.push_input(InputEvent::MouseMotion { dx: 30, dy: 0 }).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(a.capture.grab_mask(), GrabMask::NONE, "focus_locked must block crossing");
    assert_eq!(a.handle.snapshot().await.unwrap().routing.pointer_device, a.id());
    a.handle.set_focus_locked(false).await.unwrap();

    // 4) 开启边缘缓冲（阈值 14px）并切到 Follow 模式：
    //    第一次只超出 5px 被拦住，继续再推 12px（累计 17px >= 14px）才跨边且键鼠同步切到 B！
    a.handle.set_focus_mode(FocusMode::Follow).await.unwrap();
    a.handle.set_edge_buffer(true).await.unwrap();
    a.handle.set_edge_buffer_threshold(14).await.unwrap();
    a.handle.set_local_pointer_xy(1915, 540).await.unwrap();

    // 1915 + 10 = 1925 -> 超出 1920 共 5px (< 14px)，仍被拦在 A 上。
    a.capture.push_input(InputEvent::MouseMotion { dx: 10, dy: 0 }).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(a.capture.grab_mask(), GrabMask::NONE, "edge buffer must block small push");
    assert_eq!(a.handle.snapshot().await.unwrap().routing.pointer_device, a.id());

    // 从钳位边缘 1920 再向右推 12px（累计 5 + 12 = 17px >= 14px）-> 成功跨边，且 Follow 模式下键鼠双切 B！
    a.capture.push_input(InputEvent::MouseMotion { dx: 12, dy: 0 }).await;
    wait_until("edge buffer threshold crossed in Follow mode", Duration::from_secs(3), || async {
        a.capture.grab_mask() == GrabMask::BOTH
            && a.handle
                .snapshot()
                .await
                .map(|s| s.routing.pointer_device == b.id() && s.routing.focused_device == b.id())
                .unwrap_or(false)
    })
    .await;

    a.shutdown().await;
    b.shutdown().await;
    c.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejected_platform_edge_crossing_releases_capture_to_local() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc2-reject-a", "Dev-A").await;
    let b = SimNode::spawn(&hub, "sc2-reject-b", "Dev-B").await;

    pair_nodes(&a, &b).await;
    wait_group_converged(&[&a, &b]).await;
    arrange_horizontal_line(&a, &[&a, &b]).await;

    let snap = a.handle.snapshot().await.unwrap();
    let edge = snap
        .workspace
        .shared_edges
        .iter()
        .find(|e| e.a_device == a.id() || e.b_device == a.id())
        .expect("A and B must share an edge portal")
        .clone();
    let edge_id = edge.id;
    let (screen_id, side) =
        if edge.a_device == a.id() { (edge.a_screen, edge.a_side) } else { (edge.b_screen, edge.b_side) };

    // 1) 焦点锁定拦截跨边 -> 平台释放激活，避免 Wayland 输入捕获永久困住键鼠。
    a.handle.set_focus_locked(true).await.unwrap();
    let before = a.capture.release_calls().len();
    a.capture.push_edge_crossed(edge_id.clone(), screen_id.clone(), side, 500).await;
    wait_until("focus-locked crossing returns pointer to local", Duration::from_secs(3), || async {
        a.capture.release_calls().len() > before
            && a.capture.grab_mask() == GrabMask::NONE
            && a.handle.snapshot().await.map(|s| s.routing.pointer_device == a.id()).unwrap_or(false)
    })
    .await;
    assert_eq!(a.capture.release_calls().last().unwrap().screen_id, screen_id);
    a.handle.set_focus_locked(false).await.unwrap();

    // 2) 暂停本机共享拦截跨边 -> 同样调用 release_to_local。
    a.handle.set_switches(LocalSwitches { pause_local_sharing: true, ..LocalSwitches::default() }).await.unwrap();
    let before = a.capture.release_calls().len();
    a.capture.push_edge_crossed(edge_id.clone(), screen_id.clone(), side, 500).await;
    wait_until("paused sharing crossing returns pointer to local", Duration::from_secs(3), || async {
        a.capture.release_calls().len() > before
            && a.capture.grab_mask() == GrabMask::NONE
            && a.handle.snapshot().await.map(|s| s.routing.pointer_device == a.id()).unwrap_or(false)
    })
    .await;
    a.handle.set_switches(LocalSwitches::default()).await.unwrap();

    // 3) 按住鼠标按钮时拒绝跨边 -> 同样调用 release_to_local。
    a.capture.push_input(InputEvent::MouseButton { button: BTN_LEFT, pressed: true }).await;
    let before = a.capture.release_calls().len();
    a.capture.push_edge_crossed(edge_id.clone(), screen_id.clone(), side, 500).await;
    wait_until("held-button crossing returns pointer to local", Duration::from_secs(3), || async {
        a.capture.release_calls().len() > before
            && a.capture.grab_mask() == GrabMask::NONE
            && a.handle.snapshot().await.map(|s| s.routing.pointer_device == a.id()).unwrap_or(false)
    })
    .await;
    a.capture.push_input(InputEvent::MouseButton { button: BTN_LEFT, pressed: false }).await;

    // 4) 对端离线后旧共享边触发被拒 -> 仍然调用 release_to_local。
    let b_id = b.id();
    b.shutdown().await;
    wait_until("A observes B offline", Duration::from_secs(5), || async {
        a.handle.snapshot().await.map(|s| s.peers.iter().all(|p| p.device_id != b_id || !p.online)).unwrap_or(false)
    })
    .await;
    let before = a.capture.release_calls().len();
    a.capture.push_edge_crossed(edge_id, screen_id, side, 500).await;
    wait_until("offline-peer crossing returns pointer to local", Duration::from_secs(3), || async {
        a.capture.release_calls().len() > before
            && a.capture.grab_mask() == GrabMask::NONE
            && a.handle.snapshot().await.map(|s| s.routing.pointer_device == a.id()).unwrap_or(false)
    })
    .await;

    a.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn left_alt_digit_shortcut_directly_switches_focus_in_simulated_group() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc2-shortcut-a", "Dev-A").await;
    let b = SimNode::spawn(&hub, "sc2-shortcut-b", "Dev-B").await;
    let c = SimNode::spawn(&hub, "sc2-shortcut-c", "Dev-C").await;

    pair_nodes(&a, &b).await;
    pair_nodes(&b, &c).await;
    wait_group_converged(&[&a, &b, &c]).await;

    // 设备顺序：本机 A 固定为 1，其余按 DeviceId 升序对应 2、3。
    let mut remotes = [(&b, b.id()), (&c, c.id())];
    remotes.sort_by_key(|(_, id)| id.0);
    let order = [(&a, a.id()), remotes[0], remotes[1]];

    for (index, &(_, target_id)) in order.iter().enumerate().skip(1) {
        push_left_alt_digit(&a, index as u16).await;
        wait_until("LeftAlt + digit switches focus without moving pointer", Duration::from_secs(3), || async {
            a.handle
                .snapshot()
                .await
                .map(|s| s.routing.focused_device == target_id && s.routing.pointer_device == a.id())
                .unwrap_or(false)
        })
        .await;
    }

    // 焦点现在在序号 3 的设备上：验证切换后的键盘输入到达该设备，且快捷键数字本身未转发。
    let (target, _) = order[2];
    let (other, _) = order[1];
    let _ = target.injector.take();
    let _ = other.injector.take();
    a.capture.push_input(InputEvent::Key { code: KEY_A, pressed: true }).await;
    a.capture.push_input(InputEvent::Key { code: KEY_A, pressed: false }).await;
    wait_until("shortcut target receives keyboard input", Duration::from_secs(3), || async {
        target.injector.snapshot().contains(&InputEvent::Key { code: KEY_A, pressed: true })
    })
    .await;
    let target_events = target.injector.take();
    assert!(
        !target_events.iter().any(|e| matches!(
            e,
            InputEvent::Key { code, .. } if *code == KEY_1 + 1 || *code == KEY_1 + 2
        )),
        "shortcut digits must never be forwarded as normal keys: {target_events:?}"
    );
    assert!(other.injector.snapshot().is_empty(), "non-target device must not receive switched input");

    // LeftAlt + 1 直切回本机。
    push_left_alt_digit(&a, 0).await;
    wait_until("LeftAlt + 1 switches focus back to local", Duration::from_secs(3), || async {
        a.handle
            .snapshot()
            .await
            .map(|s| s.routing.focused_device == a.id() && s.routing.pointer_device == a.id())
            .unwrap_or(false)
    })
    .await;

    a.shutdown().await;
    b.shutdown().await;
    c.shutdown().await;
}

#[test]
fn windows_keyboard_hook_switches_focus_from_local_via_left_alt_digit_without_stuck_keys() {
    use std::time::Instant;

    use kvm_core::PeerGroupEngine;
    use kvm_event::keycode::KEY_TAB;
    use kvm_layout::DisplayGroup;
    use kvm_platform::CaptureEvent;
    use kvm_platform::windows::capture_logic::{HookDisposition, WindowsKeyboardHookLogic};
    use kvm_proto::{DeviceId, ScreenId};
    use sim_harness::default_screen_1080p;

    const KEY_2: u16 = KEY_1 + 1;

    let dev_a = DeviceId([1; 32]);
    let dev_b = DeviceId([2; 32]);
    let group_a = DisplayGroup::new(dev_a, ScreenId::from("main"), vec![default_screen_1080p("main")]);
    let group_b = DisplayGroup::new(dev_b, ScreenId::from("main"), vec![default_screen_1080p("main")]);

    let now = Instant::now();
    let mut engine = PeerGroupEngine::new(dev_a, "Win-A", group_a, now);
    engine.pair_device(dev_b, "Peer-B", vec![]);
    // 把远端设备 B 摆在悬空位置（无任何共享边），验证本地焦点下仍可用 LeftAlt + 2 切入。
    engine.workspace_mut().add_device(group_b, 5000, 0).unwrap();
    assert!(engine.workspace().shared_edges().is_empty(), "remote device B must be floating with no shared edge");
    let _ = engine.on_peer_connected(dev_b, now);
    assert_eq!(engine.routing().focused_device, dev_a);
    assert!(!engine.grab_mask().keyboard);

    let mut hook = WindowsKeyboardHookLogic::new();

    // 1) 普通本机键入与 Alt+Tab、Ctrl+Alt+2 在本地放行态下必须完全放行，不触发远端切焦。
    for (code, pressed) in [
        (KEY_A, true),
        (KEY_A, false),
        (KEY_LEFTALT, true),
        (KEY_TAB, true),
        (KEY_TAB, false),
        (KEY_LEFTALT, false),
        (KEY_LEFTCTRL, true),
        (KEY_LEFTALT, true),
        (KEY_2, true),
        (KEY_2, false),
        (KEY_LEFTALT, false),
        (KEY_LEFTCTRL, false),
    ] {
        let out = hook.on_key(Some(code), pressed, engine.grab_mask().keyboard);
        assert_eq!(out.disposition, HookDisposition::Pass, "ordinary local key {code} ({pressed}) must pass");
        for ev in out.events {
            if let CaptureEvent::Input(input) = ev {
                let _ = engine.on_local_input(input, now);
            }
        }
    }
    assert_eq!(engine.routing().focused_device, dev_a);
    assert!(!engine.grab_mask().keyboard);

    // 2) 本地焦点下按 LeftAlt + 2 -> 放行 LeftAlt down，吞并 2 down，并将焦点切到悬空远端 B。
    let alt_down = hook.on_key(Some(KEY_LEFTALT), true, engine.grab_mask().keyboard);
    assert_eq!(alt_down.disposition, HookDisposition::Pass);
    for ev in alt_down.events {
        if let CaptureEvent::Input(input) = ev {
            let _ = engine.on_local_input(input, now);
        }
    }

    let digit_down = hook.on_key(Some(KEY_2), true, engine.grab_mask().keyboard);
    assert_eq!(digit_down.disposition, HookDisposition::Swallow, "focus shortcut digit must be swallowed from Windows");
    for ev in digit_down.events {
        if let CaptureEvent::Input(input) = ev {
            let _ = engine.on_local_input(input, now);
        }
    }
    assert_eq!(engine.routing().focused_device, dev_b, "LeftAlt + 2 from local Windows must focus remote device B");
    assert!(engine.grab_mask().keyboard, "keyboard grab must activate after switching focus to B");

    // 3) 松开 2 与 LeftAlt：2 up 必须被吞并，而先前放行给 Windows 的 LeftAlt up 必须放行给 Windows 防卡键；
    //    同时远端 outbound_key_guard 不得残留任何按键。
    let digit_up = hook.on_key(Some(KEY_2), false, engine.grab_mask().keyboard);
    assert_eq!(digit_up.disposition, HookDisposition::Swallow);
    for ev in digit_up.events {
        if let CaptureEvent::Input(input) = ev {
            let _ = engine.on_local_input(input, now);
        }
    }

    let alt_up = hook.on_key(Some(KEY_LEFTALT), false, engine.grab_mask().keyboard);
    assert_eq!(
        alt_up.disposition,
        HookDisposition::Pass,
        "LeftAlt up must pass to Windows because LeftAlt down was passed to Windows"
    );
    for ev in alt_up.events {
        if let CaptureEvent::Input(input) = ev {
            let _ = engine.on_local_input(input, now);
        }
    }
    assert!(engine.outbound_key_guard().is_empty(), "remote key guard must stay clean after shortcut switch");

    // 4) 切入远端后再按普通键 A，必须吞并并正常发往远端 B；随后按 LeftAlt + 1 切回本机 A。
    let a_down = hook.on_key(Some(KEY_A), true, engine.grab_mask().keyboard);
    assert_eq!(a_down.disposition, HookDisposition::Swallow);
    for ev in a_down.events {
        if let CaptureEvent::Input(input) = ev {
            let _ = engine.on_local_input(input, now);
        }
    }
    let a_up = hook.on_key(Some(KEY_A), false, engine.grab_mask().keyboard);
    assert_eq!(a_up.disposition, HookDisposition::Swallow);
    for ev in a_up.events {
        if let CaptureEvent::Input(input) = ev {
            let _ = engine.on_local_input(input, now);
        }
    }
    assert!(engine.outbound_key_guard().is_empty());

    for (code, pressed) in [(KEY_LEFTALT, true), (KEY_1, true), (KEY_1, false), (KEY_LEFTALT, false)] {
        let out = hook.on_key(Some(code), pressed, engine.grab_mask().keyboard);
        for ev in out.events {
            if let CaptureEvent::Input(input) = ev {
                let _ = engine.on_local_input(input, now);
            }
        }
    }
    assert_eq!(engine.routing().focused_device, dev_a, "LeftAlt + 1 must switch focus back to local Windows");
    assert!(!engine.grab_mask().keyboard);
    assert!(engine.outbound_key_guard().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn escape_hotkey_returns_control_without_exiting_daemon_or_capture() {
    let hub = InMemoryDiscoveryHub::new();
    let a = SimNode::spawn(&hub, "sc2-escape-a", "Dev-A").await;
    let b = SimNode::spawn(&hub, "sc2-escape-b", "Dev-B").await;
    pair_nodes(&a, &b).await;
    wait_group_converged(&[&a, &b]).await;
    arrange_horizontal_line(&a, &[&a, &b]).await;

    // 进入跨屏抓取：A 鼠标滑过共享边并由点击切焦进入 B（GrabMask::BOTH）。
    a.handle.set_local_pointer_xy(1910, 540).await.unwrap();
    a.capture.push_input(InputEvent::MouseMotion { dx: 20, dy: 0 }).await;
    a.capture.push_input(InputEvent::MouseButton { button: BTN_LEFT, pressed: true }).await;
    a.capture.push_input(InputEvent::MouseButton { button: BTN_LEFT, pressed: false }).await;
    wait_until("A grabs both modalities on B", Duration::from_secs(3), || async {
        a.capture.grab_mask() == GrabMask::BOTH
    })
    .await;

    // 先确认对端确实收到了 LeftCtrl 按下：逃生后必须补发其抬起（松键）。
    let _ = b.injector.take();
    a.capture.push_input(InputEvent::Key { code: KEY_LEFTCTRL, pressed: true }).await;
    wait_until("B receives LeftCtrl down before escape", Duration::from_secs(3), || async {
        b.injector.snapshot().contains(&InputEvent::Key { code: KEY_LEFTCTRL, pressed: true })
    })
    .await;

    // 触发底层逃生热键：抓取清零、焦点/指针归还本机、已按下键位释放。
    a.capture.trigger_escape_hotkey().await;
    wait_until("escape releases grab and returns local control", Duration::from_secs(3), || async {
        a.capture.grab_mask() == GrabMask::NONE
            && a.handle
                .snapshot()
                .await
                .map(|s| s.routing.pointer_device == a.id() && s.routing.focused_device == a.id())
                .unwrap_or(false)
    })
    .await;
    wait_until("B receives LeftCtrl up after escape (no stuck key on peer)", Duration::from_secs(3), || async {
        b.injector.snapshot().contains(&InputEvent::Key { code: KEY_LEFTCTRL, pressed: false })
    })
    .await;

    // 后台引擎必须继续存活：快照仍可用、且能重新跨屏建立抓取（证明 escape 不会退出事件循环）。
    let still_alive = a.handle.snapshot().await.expect("daemon must stay alive after escape hotkey");
    assert_eq!(still_alive.routing.focused_device, a.id());
    a.clipboard.simulate_external_change("alive-after-escape").await;
    a.handle.set_local_pointer_xy(1910, 540).await.unwrap();
    a.capture.push_input(InputEvent::MouseMotion { dx: 20, dy: 0 }).await;
    wait_until("A can re-grab after escape (engine still running)", Duration::from_secs(3), || async {
        a.capture.grab_mask() == GrabMask::POINTER
            && a.handle.snapshot().await.map(|s| s.routing.pointer_device == b.id()).unwrap_or(false)
    })
    .await;

    a.shutdown().await;
    b.shutdown().await;
}
