//! `linux_capture` 真实后端测试：用可控异步事件流、脚本化 `ioctl` 替身与虚拟回注替身
//! 覆盖独立鼠标抓取、队列满不阻塞、旧代次输入丢弃、触发键不吞下一击、释放失败重试/关闭兜底与重新抓取。

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use super::*;
use crate::CaptureCapabilities;
use evdev::{EventType, InputEvent as RawEvdevEvent, RelativeAxisCode};
use kvm_event::InputEvent;
use kvm_event::keycode::{BTN_LEFT, KEY_1, KEY_A, KEY_BACKSPACE, KEY_LEFTALT, KEY_LEFTCTRL};

#[derive(Default)]
struct FakeIoState {
    script: VecDeque<Result<(), &'static str>>,
    calls: Vec<&'static str>,
}

type FakeEventTx = mpsc::UnboundedSender<Result<RawEvdevEvent, &'static str>>;

struct FakeDeviceStream {
    rx: mpsc::UnboundedReceiver<Result<RawEvdevEvent, &'static str>>,
    io: Arc<Mutex<FakeIoState>>,
}

impl FakeDeviceStream {
    fn new(script: impl IntoIterator<Item = Result<(), &'static str>>) -> (Self, FakeEventTx, Arc<Mutex<FakeIoState>>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let io = Arc::new(Mutex::new(FakeIoState { script: script.into_iter().collect(), calls: Vec::new() }));
        (Self { rx, io: io.clone() }, tx, io)
    }

    fn run_io(&self, op: &'static str) -> Result<(), &'static str> {
        let mut st = self.io.lock().unwrap();
        st.calls.push(op);
        st.script.pop_front().unwrap_or(Ok(()))
    }
}

impl CaptureDeviceStream for FakeDeviceStream {
    type Error = &'static str;

    async fn next_raw_event(&mut self) -> Result<RawEvdevEvent, Self::Error> {
        match self.rx.recv().await {
            Some(ev) => ev,
            None => Err("stream-closed"),
        }
    }

    fn grab(&mut self) -> Result<(), Self::Error> {
        self.run_io("grab")
    }

    fn ungrab(&mut self) -> Result<(), Self::Error> {
        self.run_io("ungrab")
    }
}

#[derive(Default)]
struct FakeReinjectLog {
    opens: usize,
    drops: usize,
    emitted: Vec<InputEvent>,
    released: Vec<(Vec<u16>, Vec<u16>)>,
    emit_script: VecDeque<Result<(), &'static str>>,
    release_script: VecDeque<Result<(), &'static str>>,
}

struct FakeReinjector {
    log: Arc<Mutex<FakeReinjectLog>>,
}

impl Drop for FakeReinjector {
    fn drop(&mut self) {
        self.log.lock().unwrap().drops += 1;
    }
}

impl LocalReinjector for FakeReinjector {
    fn emit(&mut self, event: InputEvent) -> Result<(), PlatformError> {
        let mut log = self.log.lock().unwrap();
        let res = log.emit_script.pop_front().unwrap_or(Ok(()));
        match res {
            Ok(()) => {
                log.emitted.push(event);
                Ok(())
            }
            Err(msg) => Err(PlatformError::Io(std::io::Error::other(msg))),
        }
    }

    fn release_held(&mut self, keys: &[u16], buttons: &[u16]) -> Result<(), PlatformError> {
        let mut log = self.log.lock().unwrap();
        log.released.push((keys.to_vec(), buttons.to_vec()));
        match log.release_script.pop_front().unwrap_or(Ok(())) {
            Ok(()) => Ok(()),
            Err(msg) => Err(PlatformError::Io(std::io::Error::other(msg))),
        }
    }
}

struct FakeReinjectorFactory {
    log: Arc<Mutex<FakeReinjectLog>>,
}

impl FakeReinjectorFactory {
    fn new() -> (Self, Arc<Mutex<FakeReinjectLog>>) {
        let log = Arc::new(Mutex::new(FakeReinjectLog::default()));
        (Self { log: log.clone() }, log)
    }
}

impl ReinjectorFactory for FakeReinjectorFactory {
    type Device = FakeReinjector;

    fn open(&mut self) -> Result<Self::Device, PlatformError> {
        self.log.lock().unwrap().opens += 1;
        Ok(FakeReinjector { log: self.log.clone() })
    }
}

fn raw_key(code: u16, value: i32) -> RawEvdevEvent {
    RawEvdevEvent::new(EventType::KEY.0, code, value)
}

fn raw_rel_x(dx: i32) -> RawEvdevEvent {
    RawEvdevEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_X.0, dx)
}

fn raw_syn() -> RawEvdevEvent {
    RawEvdevEvent::new(EventType::SYNCHRONIZATION.0, 0, 0)
}

async fn wait_for(desc: &str, mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !cond() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for: {desc}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[test]
fn fallback_capture_capabilities_mark_limitations() {
    assert_eq!(
        LinuxFallbackCapture::CAPABILITIES,
        CaptureCapabilities { independent_pointer_keyboard_grab: true, edge_portal_capture: false }
    );
}

#[tokio::test]
async fn separate_mouse_grab_escape_blocks_regrab_until_reset_and_release_then_regrabs() {
    let (kbd_stream, kbd_tx, kbd_io) = FakeDeviceStream::new([]);
    let (mouse_stream, mouse_tx, mouse_io) = FakeDeviceStream::new([]);
    let (kbd_factory, _) = FakeReinjectorFactory::new();
    let (mouse_factory, _) = FakeReinjectorFactory::new();

    let mut cap = LinuxFallbackCapture::from_streams(
        vec![
            ("kbd".into(), true, false, kbd_stream, kbd_factory),
            ("mouse".into(), false, true, mouse_stream, mouse_factory),
        ],
        Vec::new(),
        64,
    );

    // 仅抓取独立鼠标，键盘未抓取。
    cap.set_grab_mask(GrabMask::POINTER).unwrap();
    wait_for("mouse grabbed", || mouse_io.lock().unwrap().calls == ["grab"]).await;
    assert!(kbd_io.lock().unwrap().calls.is_empty(), "keyboard must not be grabbed for POINTER-only mask");

    // 逃生前先积压一条鼠标位移和一条按键事件（代次 0）。
    mouse_tx.send(Ok(raw_rel_x(7))).unwrap();
    mouse_tx.send(Ok(raw_syn())).unwrap();
    kbd_tx.send(Ok(raw_key(KEY_A, 1))).unwrap();

    // 未抓取键盘触发三键逃生热键。
    kbd_tx.send(Ok(raw_key(KEY_LEFTCTRL, 1))).unwrap();
    kbd_tx.send(Ok(raw_key(KEY_LEFTALT, 1))).unwrap();
    kbd_tx.send(Ok(raw_key(KEY_BACKSPACE, 1))).unwrap();

    // 独立鼠标必须立刻被 ungrab，且逃生事件送达上层；旧代次输入全部被丢弃。
    wait_for("mouse ungrabbed on escape", || mouse_io.lock().unwrap().calls == ["grab", "ungrab"]).await;
    wait_for("all devices acked escape", || cap.all_devices_released(1)).await;

    let ev = tokio::time::timeout(Duration::from_secs(1), cap.next_event()).await.unwrap().unwrap();
    assert_eq!(ev, CaptureEvent::EscapeHotkeyTriggered);

    // 尚未调用 reset_after_escape 时，非空抓取必须被拒绝（不返回假成功）。
    assert!(matches!(cap.set_grab_mask(GrabMask::POINTER), Err(PlatformError::Backpressure)));
    // 上层先下发 NONE 再复位：允许重新抓取，且真正触发一次新的 mouse grab。
    cap.set_grab_mask(GrabMask::NONE).unwrap();
    cap.reset_after_escape();
    cap.set_grab_mask(GrabMask::POINTER).unwrap();
    wait_for("mouse regrabbed", || mouse_io.lock().unwrap().calls == ["grab", "ungrab", "grab"]).await;

    // 放开逃生组合后，下一次正常的 Backspace 按下绝不被吞掉。
    kbd_tx.send(Ok(raw_key(KEY_BACKSPACE, 0))).unwrap();
    kbd_tx.send(Ok(raw_key(KEY_LEFTALT, 0))).unwrap();
    kbd_tx.send(Ok(raw_key(KEY_LEFTCTRL, 0))).unwrap();
    kbd_tx.send(Ok(raw_key(KEY_BACKSPACE, 1))).unwrap();

    let mut saw_normal_backspace_down = false;
    let mut saw_stale_key_a = false;
    for _ in 0..10 {
        let ev = tokio::time::timeout(Duration::from_secs(1), cap.next_event()).await.unwrap().unwrap();
        if ev == CaptureEvent::Input(InputEvent::Key { code: KEY_A, pressed: true }) {
            saw_stale_key_a = true;
        }
        if ev == CaptureEvent::Input(InputEvent::Key { code: KEY_BACKSPACE, pressed: true }) {
            saw_normal_backspace_down = true;
            break;
        }
    }
    assert!(!saw_stale_key_a, "stale pre-escape input must be dropped by generation");
    assert!(saw_normal_backspace_down, "next normal Backspace press after escape must not be swallowed");
}

#[tokio::test]
async fn full_event_queue_does_not_block_escape_and_coalesces_duplicates() {
    let (kbd_stream, kbd_tx, _kbd_io) = FakeDeviceStream::new([]);
    let (kbd_factory, _) = FakeReinjectorFactory::new();

    // 队列容量设为 1，立刻填满。
    let mut cap =
        LinuxFallbackCapture::from_streams(vec![("kbd".into(), true, false, kbd_stream, kbd_factory)], Vec::new(), 1);

    kbd_tx.send(Ok(raw_key(KEY_A, 1))).unwrap();
    kbd_tx.send(Ok(raw_key(KEY_1, 1))).unwrap();
    // 连续触发两次逃生（队列已满，设备任务不得阻塞）。
    for _ in 0..2 {
        kbd_tx.send(Ok(raw_key(KEY_LEFTCTRL, 1))).unwrap();
        kbd_tx.send(Ok(raw_key(KEY_LEFTALT, 1))).unwrap();
        kbd_tx.send(Ok(raw_key(KEY_BACKSPACE, 1))).unwrap();
        kbd_tx.send(Ok(raw_key(KEY_BACKSPACE, 0))).unwrap();
        kbd_tx.send(Ok(raw_key(KEY_LEFTALT, 0))).unwrap();
        kbd_tx.send(Ok(raw_key(KEY_LEFTCTRL, 0))).unwrap();
    }
    wait_for("both escapes published without blocking", || cap.current_escape_gen() == 2).await;

    // 重复逃生通知合并为一次 EscapeHotkeyTriggered，随后再推新按键即可收到。
    let ev = tokio::time::timeout(Duration::from_secs(1), cap.next_event()).await.unwrap().unwrap();
    assert_eq!(ev, CaptureEvent::EscapeHotkeyTriggered);

    kbd_tx.send(Ok(raw_key(KEY_1, 0))).unwrap();
    let next = tokio::time::timeout(Duration::from_secs(1), cap.next_event()).await.unwrap().unwrap();
    assert_eq!(next, CaptureEvent::Input(InputEvent::Key { code: KEY_1, pressed: false }));
}

#[tokio::test]
async fn ungrab_failure_blocks_regrab_until_retry_succeeds_and_exhaustion_closes_device() {
    // 设备 1：grab Ok, escape ungrab Err, retry ungrab Ok, regrab Ok。
    let (kbd_stream, kbd_tx, kbd_io) = FakeDeviceStream::new([Ok(()), Err("EBUSY"), Ok(()), Ok(())]);
    let (kbd_factory, _) = FakeReinjectorFactory::new();

    let mut cap =
        LinuxFallbackCapture::from_streams(vec![("kbd".into(), true, false, kbd_stream, kbd_factory)], Vec::new(), 32);
    cap.set_grab_mask(GrabMask::KEYBOARD).unwrap();
    wait_for("kbd grabbed", || kbd_io.lock().unwrap().calls == ["grab"]).await;

    // 触发逃生：首次 ungrab 失败。
    kbd_tx.send(Ok(raw_key(KEY_LEFTCTRL, 1))).unwrap();
    kbd_tx.send(Ok(raw_key(KEY_LEFTALT, 1))).unwrap();
    kbd_tx.send(Ok(raw_key(KEY_BACKSPACE, 1))).unwrap();

    let ev = tokio::time::timeout(Duration::from_secs(1), cap.next_event()).await.unwrap().unwrap();
    assert_eq!(ev, CaptureEvent::EscapeHotkeyTriggered);
    cap.reset_after_escape();

    // 在重试成功前（或一旦重试成功），必须看到两次 ungrab；成功后允许重新抓取。
    wait_for("ungrab retry succeeded", || kbd_io.lock().unwrap().calls == ["grab", "ungrab", "ungrab"]).await;
    wait_for("device acked escape after retry", || cap.all_devices_released(1)).await;
    cap.set_grab_mask(GrabMask::KEYBOARD).unwrap();
    wait_for("regrab after retry", || kbd_io.lock().unwrap().calls == ["grab", "ungrab", "ungrab", "grab"]).await;

    // 设备 2：grab Ok，随后 ungrab 连续失败 6 次 → 超限后自动退出任务释放设备 fd，不永久锁死 regrab。
    let (bad_stream, bad_tx, bad_io) =
        FakeDeviceStream::new([Ok(()), Err("EIO"), Err("EIO"), Err("EIO"), Err("EIO"), Err("EIO"), Err("EIO")]);
    let (bad_factory, _) = FakeReinjectorFactory::new();
    let mut cap2 =
        LinuxFallbackCapture::from_streams(vec![("bad".into(), true, false, bad_stream, bad_factory)], Vec::new(), 32);
    cap2.set_grab_mask(GrabMask::KEYBOARD).unwrap();
    wait_for("bad grabbed", || bad_io.lock().unwrap().calls == ["grab"]).await;
    bad_tx.send(Ok(raw_key(KEY_LEFTCTRL, 1))).unwrap();
    bad_tx.send(Ok(raw_key(KEY_LEFTALT, 1))).unwrap();
    bad_tx.send(Ok(raw_key(KEY_BACKSPACE, 1))).unwrap();
    let ev = tokio::time::timeout(Duration::from_secs(1), cap2.next_event()).await.unwrap().unwrap();
    assert_eq!(ev, CaptureEvent::EscapeHotkeyTriggered);
    // 复位前拒绝非空抓取；复位后即便释放仍在重试也保留掩码，直到重试耗尽退出设备任务释放 fd。
    assert!(matches!(cap2.set_grab_mask(GrabMask::KEYBOARD), Err(PlatformError::Backpressure)));
    cap2.reset_after_escape();
    assert!(cap2.set_grab_mask(GrabMask::KEYBOARD).is_ok());
    wait_for("bad device exited after exhausting ungrab retries", || cap2.all_devices_released(1)).await;
}

#[tokio::test]
async fn set_grab_mask_both_during_pending_ungrab_retry_is_deferred_and_applied_after_release() {
    // 键盘首次逃生 ungrab 失败（进入重试窗口），随后第 2 次重试成功；独立鼠标首次 ungrab 立即成功。
    let (kbd_stream, kbd_tx, kbd_io) = FakeDeviceStream::new([Ok(()), Err("EBUSY"), Ok(()), Ok(())]);
    let (mouse_stream, _mouse_tx, mouse_io) = FakeDeviceStream::new([]);
    let (kbd_factory, _) = FakeReinjectorFactory::new();
    let (mouse_factory, _) = FakeReinjectorFactory::new();

    let mut cap = LinuxFallbackCapture::from_streams(
        vec![
            ("kbd".into(), true, false, kbd_stream, kbd_factory),
            ("mouse".into(), false, true, mouse_stream, mouse_factory),
        ],
        Vec::new(),
        32,
    );
    cap.set_grab_mask(GrabMask::BOTH).unwrap();
    wait_for("both devices initially grabbed", || {
        kbd_io.lock().unwrap().calls == ["grab"] && mouse_io.lock().unwrap().calls == ["grab"]
    })
    .await;

    // 触发逃生：键盘首次 ungrab 失败并开始重试，鼠标立即完成 ungrab。
    kbd_tx.send(Ok(raw_key(KEY_LEFTCTRL, 1))).unwrap();
    kbd_tx.send(Ok(raw_key(KEY_LEFTALT, 1))).unwrap();
    kbd_tx.send(Ok(raw_key(KEY_BACKSPACE, 1))).unwrap();
    let ev = tokio::time::timeout(Duration::from_secs(1), cap.next_event()).await.unwrap().unwrap();
    assert_eq!(ev, CaptureEvent::EscapeHotkeyTriggered);
    wait_for("kbd failed first ungrab and mouse ungrabbed", || {
        kbd_io.lock().unwrap().calls == ["grab", "ungrab"] && mouse_io.lock().unwrap().calls == ["grab", "ungrab"]
    })
    .await;
    assert!(!cap.all_devices_released(1), "kbd ungrab retry must still be pending");

    // 在键盘 ungrab 重试尚未完成时上层复位并立即请求 set_grab_mask(BOTH)：
    // 请求不得丢失，且在键盘完成释放前鼠标也不得抢跑重新抓取；释放完成后两台设备自动补抓。
    cap.reset_after_escape();
    cap.set_grab_mask(GrabMask::BOTH).unwrap();
    assert_eq!(
        mouse_io.lock().unwrap().calls,
        vec!["grab", "ungrab"],
        "mouse must defer re-grab until pending kbd ungrab finishes"
    );

    wait_for("kbd retries ungrab then both devices apply deferred BOTH grab", || {
        kbd_io.lock().unwrap().calls == ["grab", "ungrab", "ungrab", "grab"]
            && mouse_io.lock().unwrap().calls == ["grab", "ungrab", "grab"]
    })
    .await;
}

#[tokio::test]
async fn reinjector_records_only_successful_emits_and_recreates_device_on_release_failure() {
    let (combo_stream, combo_tx, combo_io) = FakeDeviceStream::new([]);
    let (factory, log) = FakeReinjectorFactory::new();
    {
        let mut st = log.lock().unwrap();
        // 第 1 次 emit（KEY_A）失败、第 2 次（KEY_B）成功；逃生松键 release_held 失败 → 关闭重建。
        st.emit_script.push_back(Err("EAGAIN"));
        st.emit_script.push_back(Ok(()));
        st.release_script.push_back(Err("ENODEV"));
    }

    let mut cap =
        LinuxFallbackCapture::from_streams(vec![("combo".into(), true, true, combo_stream, factory)], Vec::new(), 64);
    // 复合设备只抓鼠标 → 键盘事件走本地回注。
    cap.set_grab_mask(GrabMask::POINTER).unwrap();
    wait_for("combo grabbed", || combo_io.lock().unwrap().calls == ["grab"]).await;

    combo_tx.send(Ok(raw_key(KEY_A, 1))).unwrap();
    combo_tx.send(Ok(raw_key(KEY_1, 1))).unwrap();
    wait_for("KEY_1 emitted to reinjector", || log.lock().unwrap().emitted.len() == 1).await;

    // 触发逃生并紧跟着 SetMask(NONE)：仍必须执行虚拟键松键，且只尝试松开成功回注的 KEY_1（不含失败的 KEY_A）。
    combo_tx.send(Ok(raw_key(KEY_LEFTCTRL, 1))).unwrap();
    combo_tx.send(Ok(raw_key(KEY_LEFTALT, 1))).unwrap();
    combo_tx.send(Ok(raw_key(KEY_BACKSPACE, 1))).unwrap();
    cap.set_grab_mask(GrabMask::NONE).unwrap();

    wait_for("reinjector dropped after release failure", || log.lock().unwrap().drops == 1).await;
    {
        let st = log.lock().unwrap();
        assert_eq!(st.released.len(), 1);
        assert!(!st.released[0].0.contains(&KEY_A), "failed emit must not be tracked as held");
        assert!(st.released[0].0.contains(&KEY_1), "successful emit must be released on escape");
    }

    let ev = tokio::time::timeout(Duration::from_secs(1), cap.next_event()).await.unwrap().unwrap();
    assert_eq!(ev, CaptureEvent::EscapeHotkeyTriggered);
    cap.reset_after_escape();

    // 再次只抓鼠标并回注：虚拟设备被重建（opens == 2），且按钮回注成功记录。
    cap.set_grab_mask(GrabMask::KEYBOARD).unwrap();
    wait_for("combo regrabbed for keyboard", || combo_io.lock().unwrap().calls.len() == 3).await;
    combo_tx.send(Ok(raw_key(BTN_LEFT, 1))).unwrap();
    wait_for("reinjector reopened", || log.lock().unwrap().opens == 2).await;
}
