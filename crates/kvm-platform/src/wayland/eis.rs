//! libei / EIS 捕获上下文（Receiver）：低层 `EiEventStream` 翻译为简化输入事件。
//!
//! 注意：这里使用 `reis` 的低层 `EiEventStream` 而不是高层 `EiEventConverter`，
//! 因为后者内部持有 `Box<dyn FnOnce>`，不满足 `Send`，无法在 Tokio 多线程任务中运行。

use std::collections::HashMap;
use std::os::unix::net::UnixStream;

use futures_util::StreamExt;
use reis::tokio::{EiEventStream, ei_handshake};
use reis::{PendingRequestResult, ei};
use tracing::{debug, warn};

use crate::PlatformError;

pub use super::eis_sender::{EisInjectCommand, EisSender};

const EIS_HANDSHAKE_NAME: &str = "EdgeKVM";

/// Receiver 侧简化后的输入事件。
#[derive(Debug, Clone, PartialEq)]
pub enum EisReceiverEvent {
    DeviceAdded,
    DeviceRemoved,
    DevicePaused,
    DeviceResumed,
    PointerMotion { dx: f32, dy: f32 },
    PointerAbsolute { x: f32, y: f32 },
    Button { button: u32, pressed: bool },
    Scroll { x: f32, y: f32, discrete_x: i32, discrete_y: i32 },
    Key { key: u32, pressed: bool },
    Disconnected,
}

/// Receiver 上下文（合成器经 EIS 送来的捕获事件）。
pub struct EisReceiver {
    context: ei::Context,
    events: EiEventStream,
    seats: HashMap<ei::Seat, u64>,
    devices: std::collections::HashSet<ei::Device>,
}

impl EisReceiver {
    /// 建立 Receiver 上下文并完成握手。
    pub async fn connect(stream: UnixStream) -> Result<Self, PlatformError> {
        let context = ei::Context::new(stream).map_err(PlatformError::Io)?;
        let mut events = EiEventStream::new(context.clone()).map_err(PlatformError::Io)?;
        let _resp = ei_handshake(&mut events, EIS_HANDSHAKE_NAME, ei::handshake::ContextType::Receiver)
            .await
            .map_err(map_handshake_error)?;
        Ok(Self { context, events, seats: HashMap::new(), devices: std::collections::HashSet::new() })
    }

    /// 等待下一条捕获输入/生命周期事件。
    pub async fn next_event(&mut self) -> Result<EisReceiverEvent, PlatformError> {
        loop {
            let pending = match self.events.next().await {
                Some(Ok(pending)) => pending,
                Some(Err(err)) => return Err(PlatformError::Io(err)),
                None => return Ok(EisReceiverEvent::Disconnected),
            };
            let event = match pending {
                PendingRequestResult::Request(event) => event,
                PendingRequestResult::ParseError(msg) => {
                    warn!(error = %msg, "EI receiver parse error");
                    continue;
                }
                PendingRequestResult::InvalidObject(id) => {
                    debug!(object = id, "EI receiver ignored invalid object");
                    continue;
                }
            };
            let mut needs_flush = false;
            let translated = self.translate(event, &mut needs_flush);
            if needs_flush
                && let Err(err) = self.context.flush()
                && std::io::Error::from_raw_os_error(err.raw_os_error()).kind() != std::io::ErrorKind::WouldBlock
            {
                return Err(PlatformError::Io(std::io::Error::from_raw_os_error(err.raw_os_error())));
            }
            if let Some(event) = translated {
                return Ok(event);
            }
        }
    }

    fn translate(&mut self, event: ei::Event, needs_flush: &mut bool) -> Option<EisReceiverEvent> {
        match event {
            ei::Event::Connection(_conn, event) => match event {
                ei::connection::Event::Seat { seat } => {
                    self.seats.entry(seat).or_insert(0);
                }
                ei::connection::Event::Ping { ping } => {
                    ping.done(0);
                    *needs_flush = true;
                }
                ei::connection::Event::Disconnected { .. } => return Some(EisReceiverEvent::Disconnected),
                _ => {}
            },
            ei::Event::Seat(seat, event) => match event {
                ei::seat::Event::Capability { mask, .. } => {
                    *self.seats.entry(seat).or_insert(0) |= mask;
                }
                ei::seat::Event::Done => {
                    if let Some(caps) = self.seats.get(&seat) {
                        seat.bind(*caps);
                        *needs_flush = true;
                    }
                }
                _ => {}
            },
            ei::Event::Device(device, event) => match event {
                ei::device::Event::Done => {
                    if self.devices.insert(device) {
                        return Some(EisReceiverEvent::DeviceAdded);
                    }
                }
                ei::device::Event::Destroyed { .. } => {
                    self.devices.remove(&device);
                    return Some(EisReceiverEvent::DeviceRemoved);
                }
                ei::device::Event::Paused { .. } => return Some(EisReceiverEvent::DevicePaused),
                ei::device::Event::Resumed { .. } => return Some(EisReceiverEvent::DeviceResumed),
                _ => {}
            },
            ei::Event::Pointer(_pointer, ei::pointer::Event::MotionRelative { x, y }) => {
                return Some(EisReceiverEvent::PointerMotion { dx: x, dy: y });
            }
            ei::Event::PointerAbsolute(_pointer, ei::pointer_absolute::Event::MotionAbsolute { x, y }) => {
                return Some(EisReceiverEvent::PointerAbsolute { x, y });
            }
            ei::Event::Button(_button, ei::button::Event::Button { button, state }) => {
                return Some(EisReceiverEvent::Button {
                    button,
                    pressed: matches!(state, ei::button::ButtonState::Press),
                });
            }
            ei::Event::Scroll(_scroll, event) => match event {
                ei::scroll::Event::Scroll { x, y } => {
                    return Some(EisReceiverEvent::Scroll { x, y, discrete_x: 0, discrete_y: 0 });
                }
                ei::scroll::Event::ScrollDiscrete { x, y } => {
                    return Some(EisReceiverEvent::Scroll { x: 0.0, y: 0.0, discrete_x: x, discrete_y: y });
                }
                _ => {}
            },
            ei::Event::Keyboard(_keyboard, ei::keyboard::Event::Key { key, state }) => {
                return Some(EisReceiverEvent::Key { key, pressed: matches!(state, ei::keyboard::KeyState::Press) });
            }
            _ => {}
        }
        None
    }
}

fn map_handshake_error(err: reis::Error) -> PlatformError {
    PlatformError::Unavailable(format!("EIS handshake failed: {err}"))
}
