//! 场景 2：端到端模拟验证默认「点击切换焦点屏幕」、切换跟随模式、焦点锁定、边缘缓冲与逃生热键。

mod sim_harness;

use std::time::Duration;

use kvm_core::FocusMode;
use kvm_event::keycode::{BTN_LEFT, KEY_1, KEY_A, KEY_LEFTCTRL};
use kvm_event::{InputEvent, ScrollAxis};
use kvm_platform::GrabMask;
use kvm_transport::InMemoryDiscoveryHub;
use sim_harness::{SimNode, arrange_horizontal_line, pair_nodes, wait_group_converged, wait_until};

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
    assert!(!a.capture.barriers().is_empty(), "A must register local edge barriers");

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
