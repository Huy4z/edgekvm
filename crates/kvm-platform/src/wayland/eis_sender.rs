//! libei / EIS 注入上下文（Sender）：有界队列背压、写停滞超时与全量释放。

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use reis::tokio::{EiEventStream, ei_handshake};
use reis::{PendingRequestResult, ei};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use super::injector_logic::{WriteStallGuard, try_enqueue};
use crate::PlatformError;

const EIS_STALL_TIMEOUT: Duration = Duration::from_secs(5);
const EIS_HANDSHAKE_NAME: &str = "EdgeKVM";

/// 注入侧发往 EIS 的命令。
#[derive(Debug, Clone, PartialEq)]
pub enum EisInjectCommand {
    PointerMotion { dx: f32, dy: f32 },
    PointerAbsolute { x: f32, y: f32 },
    Button { button: u32, pressed: bool },
    Scroll { x: f32, y: f32, discrete_x: i32, discrete_y: i32 },
    Key { code: u32, pressed: bool },
    ReleaseAll { keys: Vec<u16>, buttons: Vec<u16> },
    StopEmulating,
}

/// Sender 注入句柄：普通命令走有界队列，释放类紧急命令走无界优先通道。
#[derive(Clone)]
pub struct EisSender {
    normal_tx: mpsc::Sender<EisInjectCommand>,
    urgent_tx: mpsc::UnboundedSender<EisInjectCommand>,
    stalled: Arc<AtomicBool>,
}

impl EisSender {
    /// 建立 Sender 上下文并启动独立写任务；握手失败立即可见。
    pub async fn connect(stream: UnixStream, queue_capacity: usize) -> Result<Self, PlatformError> {
        let context = ei::Context::new(stream).map_err(PlatformError::Io)?;
        let mut events = EiEventStream::new(context.clone()).map_err(PlatformError::Io)?;
        let resp = ei_handshake(&mut events, EIS_HANDSHAKE_NAME, ei::handshake::ContextType::Sender)
            .await
            .map_err(map_handshake_error)?;
        let (normal_tx, normal_rx) = mpsc::channel(queue_capacity.max(1));
        let (urgent_tx, urgent_rx) = mpsc::unbounded_channel();
        let stalled = Arc::new(AtomicBool::new(false));
        tokio::spawn(run_sender_task(context, events, resp.serial, normal_rx, urgent_rx, stalled.clone()));
        Ok(Self { normal_tx, urgent_tx, stalled })
    }

    pub fn try_send(&self, command: EisInjectCommand) -> Result<(), PlatformError> {
        if self.stalled.load(Ordering::Relaxed) {
            return Err(PlatformError::Timeout("EI writer stalled"));
        }
        try_enqueue(&self.normal_tx, command)
    }

    pub fn send_urgent(&self, command: EisInjectCommand) -> Result<(), PlatformError> {
        self.urgent_tx.send(command).map_err(|_| PlatformError::Closed)
    }

    pub fn is_stalled(&self) -> bool {
        self.stalled.load(Ordering::Relaxed)
    }
}

struct SenderDevice {
    device: ei::Device,
    pointer: Option<ei::Pointer>,
    pointer_abs: Option<ei::PointerAbsolute>,
    button: Option<ei::Button>,
    scroll: Option<ei::Scroll>,
    keyboard: Option<ei::Keyboard>,
    resumed: bool,
    emulating: bool,
    sequence: u32,
}

impl SenderDevice {
    fn new(device: ei::Device) -> Self {
        Self {
            device,
            pointer: None,
            pointer_abs: None,
            button: None,
            scroll: None,
            keyboard: None,
            resumed: false,
            emulating: false,
            sequence: 0,
        }
    }
}

struct SenderEventOutcome {
    needs_flush: bool,
    disconnected: bool,
}

async fn run_sender_task(
    context: ei::Context,
    mut events: EiEventStream,
    mut last_serial: u32,
    mut normal_rx: mpsc::Receiver<EisInjectCommand>,
    mut urgent_rx: mpsc::UnboundedReceiver<EisInjectCommand>,
    stalled: Arc<AtomicBool>,
) {
    let mut devices: Vec<SenderDevice> = Vec::new();
    let mut seats: HashMap<ei::Seat, u64> = HashMap::new();
    let mut guard = WriteStallGuard::new(EIS_STALL_TIMEOUT);
    loop {
        tokio::select! {
            biased;
            urgent = urgent_rx.recv() => {
                let Some(command) = urgent else { break };
                // 先处理已排队的普通命令，确保按键按下/抬起顺序不乱。
                while let Ok(pending) = normal_rx.try_recv() {
                    if let Err(err) = dispatch_command(pending, &mut devices, last_serial, &context, &mut guard).await {
                        warn!(error = %err, "EI urgent drain failed");
                        stalled.store(true, Ordering::Relaxed);
                        return;
                    }
                }
                if let Err(err) = dispatch_command(command, &mut devices, last_serial, &context, &mut guard).await {
                    warn!(error = %err, "EI urgent command failed");
                    stalled.store(true, Ordering::Relaxed);
                    return;
                }
            }
            command = normal_rx.recv() => {
                let Some(command) = command else { break };
                if let Err(err) = dispatch_command(command, &mut devices, last_serial, &context, &mut guard).await {
                    warn!(error = %err, "EI command failed");
                    stalled.store(true, Ordering::Relaxed);
                    return;
                }
            }
            event = events.next() => match event {
                Some(Ok(PendingRequestResult::Request(event))) => {
                    let outcome = handle_sender_event(event, &mut devices, &mut seats, &mut last_serial);
                    if outcome.disconnected {
                        debug!("EI sender disconnected");
                        return;
                    }
                    if outcome.needs_flush && let Err(err) = flush_with_guard(&context, &mut guard).await {
                        warn!(error = %err, "EI event flush failed");
                        stalled.store(true, Ordering::Relaxed);
                        return;
                    }
                }
                Some(Ok(PendingRequestResult::ParseError(msg))) => {
                    warn!(error = %msg, "EI sender parse error");
                }
                Some(Ok(PendingRequestResult::InvalidObject(id))) => {
                    debug!(object = id, "EI sender ignored invalid object");
                }
                Some(Err(err)) => {
                    warn!(error = %err, "EI event stream error");
                    return;
                }
                None => return,
            }
        }
    }
}

fn handle_sender_event(
    event: ei::Event,
    devices: &mut Vec<SenderDevice>,
    seats: &mut HashMap<ei::Seat, u64>,
    last_serial: &mut u32,
) -> SenderEventOutcome {
    let mut outcome = SenderEventOutcome { needs_flush: false, disconnected: false };
    match event {
        ei::Event::Connection(_conn, event) => match event {
            ei::connection::Event::Seat { seat } => {
                seats.entry(seat).or_insert(0);
            }
            ei::connection::Event::Ping { ping } => {
                ping.done(0);
                outcome.needs_flush = true;
            }
            ei::connection::Event::Disconnected { .. } => outcome.disconnected = true,
            _ => {}
        },
        ei::Event::Seat(seat, event) => match event {
            ei::seat::Event::Capability { mask, .. } => {
                *seats.entry(seat).or_insert(0) |= mask;
            }
            ei::seat::Event::Done => {
                if let Some(caps) = seats.get(&seat) {
                    seat.bind(*caps);
                    outcome.needs_flush = true;
                }
            }
            _ => {}
        },
        ei::Event::Device(device_obj, event) => {
            let idx = devices.iter().position(|d| d.device == device_obj).unwrap_or_else(|| {
                devices.push(SenderDevice::new(device_obj.clone()));
                devices.len() - 1
            });
            match event {
                ei::device::Event::Interface { object } => {
                    let name = object.interface().to_owned();
                    let device = &mut devices[idx];
                    match name.as_str() {
                        "ei_pointer" => device.pointer = object.downcast::<ei::Pointer>(),
                        "ei_pointer_absolute" => {
                            device.pointer_abs = object.downcast::<ei::PointerAbsolute>();
                        }
                        "ei_button" => device.button = object.downcast::<ei::Button>(),
                        "ei_scroll" => device.scroll = object.downcast::<ei::Scroll>(),
                        "ei_keyboard" => device.keyboard = object.downcast::<ei::Keyboard>(),
                        _ => {}
                    }
                }
                ei::device::Event::Resumed { serial } => {
                    *last_serial = serial;
                    let device = &mut devices[idx];
                    device.resumed = true;
                    if !device.emulating {
                        device.device.start_emulating(*last_serial, device.sequence);
                        device.sequence = device.sequence.wrapping_add(1);
                        device.emulating = true;
                        outcome.needs_flush = true;
                    }
                }
                ei::device::Event::Paused { serial } => {
                    *last_serial = serial;
                    let device = &mut devices[idx];
                    device.resumed = false;
                    device.emulating = false;
                }
                ei::device::Event::Destroyed { serial } => {
                    *last_serial = serial;
                    devices.remove(idx);
                }
                _ => {}
            }
        }
        _ => {}
    }
    outcome
}

async fn dispatch_command(
    command: EisInjectCommand,
    devices: &mut [SenderDevice],
    last_serial: u32,
    context: &ei::Context,
    guard: &mut WriteStallGuard,
) -> Result<(), PlatformError> {
    match command {
        EisInjectCommand::PointerMotion { dx, dy } => {
            if let Some(idx) = devices.iter().position(|d| d.pointer.is_some())
                && ensure_emulating(&mut devices[idx], last_serial)
            {
                let pointer = devices[idx].pointer.clone().expect("checked interface");
                pointer.motion_relative(dx, dy);
                frame_device(&devices[idx], last_serial);
            }
        }
        EisInjectCommand::PointerAbsolute { x, y } => {
            if let Some(idx) = devices.iter().position(|d| d.pointer_abs.is_some())
                && ensure_emulating(&mut devices[idx], last_serial)
            {
                let pointer = devices[idx].pointer_abs.clone().expect("checked interface");
                pointer.motion_absolute(x, y);
                frame_device(&devices[idx], last_serial);
            }
        }
        EisInjectCommand::Button { button, pressed } => {
            if let Some(idx) = devices.iter().position(|d| d.button.is_some())
                && ensure_emulating(&mut devices[idx], last_serial)
            {
                let iface = devices[idx].button.clone().expect("checked interface");
                let state = if pressed { ei::button::ButtonState::Press } else { ei::button::ButtonState::Released };
                iface.button(button, state);
                frame_device(&devices[idx], last_serial);
            }
        }
        EisInjectCommand::Scroll { x, y, discrete_x, discrete_y } => {
            if let Some(idx) = devices.iter().position(|d| d.scroll.is_some())
                && ensure_emulating(&mut devices[idx], last_serial)
            {
                let scroll = devices[idx].scroll.clone().expect("checked interface");
                if discrete_x != 0 || discrete_y != 0 {
                    scroll.scroll_discrete(discrete_x, discrete_y);
                } else {
                    scroll.scroll(x, y);
                }
                frame_device(&devices[idx], last_serial);
            }
        }
        EisInjectCommand::Key { code, pressed } => {
            if let Some(idx) = devices.iter().position(|d| d.keyboard.is_some())
                && ensure_emulating(&mut devices[idx], last_serial)
            {
                let keyboard = devices[idx].keyboard.clone().expect("checked interface");
                let state = if pressed { ei::keyboard::KeyState::Press } else { ei::keyboard::KeyState::Released };
                keyboard.key(code, state);
                frame_device(&devices[idx], last_serial);
            }
        }
        EisInjectCommand::ReleaseAll { keys, buttons } => {
            release_all_devices(devices, last_serial, &keys, &buttons);
        }
        EisInjectCommand::StopEmulating => {
            stop_all_emulating(devices, last_serial);
        }
    }
    flush_with_guard(context, guard).await
}

fn ensure_emulating(device: &mut SenderDevice, last_serial: u32) -> bool {
    if !device.resumed {
        return false;
    }
    if !device.emulating {
        device.device.start_emulating(last_serial, device.sequence);
        device.sequence = device.sequence.wrapping_add(1);
        device.emulating = true;
    }
    true
}

fn frame_device(device: &SenderDevice, last_serial: u32) {
    device.device.frame(last_serial, now_micros());
}

fn release_all_devices(devices: &mut [SenderDevice], last_serial: u32, keys: &[u16], buttons: &[u16]) {
    let mut touched: Vec<usize> = Vec::new();
    for &code in keys {
        if let Some(idx) = devices.iter().position(|d| d.keyboard.is_some())
            && ensure_emulating(&mut devices[idx], last_serial)
        {
            let keyboard = devices[idx].keyboard.clone().expect("checked interface");
            keyboard.key(code as u32, ei::keyboard::KeyState::Released);
            if !touched.contains(&idx) {
                touched.push(idx);
            }
        }
    }
    for &button in buttons {
        if let Some(idx) = devices.iter().position(|d| d.button.is_some())
            && ensure_emulating(&mut devices[idx], last_serial)
        {
            let iface = devices[idx].button.clone().expect("checked interface");
            iface.button(button as u32, ei::button::ButtonState::Released);
            if !touched.contains(&idx) {
                touched.push(idx);
            }
        }
    }
    for idx in touched {
        frame_device(&devices[idx], last_serial);
    }
    stop_all_emulating(devices, last_serial);
}

fn stop_all_emulating(devices: &mut [SenderDevice], last_serial: u32) {
    for device in devices {
        if device.emulating {
            device.device.stop_emulating(last_serial);
            device.emulating = false;
        }
    }
}

async fn flush_with_guard(context: &ei::Context, guard: &mut WriteStallGuard) -> Result<(), PlatformError> {
    loop {
        match context.flush() {
            Ok(()) => {
                guard.on_success();
                return Ok(());
            }
            Err(err) => {
                let io_err = std::io::Error::from_raw_os_error(err.raw_os_error());
                if io_err.kind() == std::io::ErrorKind::WouldBlock {
                    guard.on_would_block(Instant::now())?;
                    tokio::time::sleep(Duration::from_millis(1)).await;
                } else {
                    return Err(PlatformError::Io(io_err));
                }
            }
        }
    }
}

fn now_micros() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_micros() as u64
}

fn map_handshake_error(err: reis::Error) -> PlatformError {
    PlatformError::Unavailable(format!("EIS handshake failed: {err}"))
}
