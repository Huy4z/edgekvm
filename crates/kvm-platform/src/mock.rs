//! 内存假设备：脱离真实硬件即可在单元测试/集成测试里完整跑通双端会话。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use kvm_event::InputEvent;
use tokio::sync::mpsc;

use crate::{InputCapture, InputEmulation, PlatformError};

pub struct MockCapture {
    rx: mpsc::Receiver<InputEvent>,
    grabbed: Arc<AtomicBool>,
}

#[derive(Clone)]
pub struct MockCaptureHandle {
    tx: mpsc::Sender<InputEvent>,
    grabbed: Arc<AtomicBool>,
}

impl MockCapture {
    pub fn new() -> (Self, MockCaptureHandle) {
        let (tx, rx) = mpsc::channel(256);
        let grabbed = Arc::new(AtomicBool::new(false));
        (Self { rx, grabbed: grabbed.clone() }, MockCaptureHandle { tx, grabbed })
    }
}

impl MockCaptureHandle {
    pub async fn push(&self, ev: InputEvent) {
        self.tx.send(ev).await.expect("mock capture receiver dropped");
    }

    pub fn is_grabbed(&self) -> bool {
        self.grabbed.load(Ordering::SeqCst)
    }
}

impl InputCapture for MockCapture {
    async fn next_event(&mut self) -> Result<InputEvent, PlatformError> {
        self.rx.recv().await.ok_or(PlatformError::Closed)
    }

    fn set_grab(&mut self, grab: bool) -> Result<(), PlatformError> {
        self.grabbed.store(grab, Ordering::SeqCst);
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct MockEmulation {
    events: Arc<Mutex<Vec<InputEvent>>>,
}

impl MockEmulation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> Vec<InputEvent> {
        self.events.lock().unwrap().clone()
    }

    pub fn take(&self) -> Vec<InputEvent> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }
}

impl InputEmulation for MockEmulation {
    fn inject(&mut self, event: InputEvent) -> Result<(), PlatformError> {
        self.events.lock().unwrap().push(event);
        Ok(())
    }
}
