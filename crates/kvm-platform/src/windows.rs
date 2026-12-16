//! Windows 平台占位（二期扩展：`SetWindowsHookExW` + `SendInput`）。

use crate::{InputCapture, InputEmulation, PlatformError};
use kvm_event::InputEvent;

pub struct WindowsCapture;
pub struct WindowsEmulation;

impl WindowsCapture {
    pub fn open() -> Result<Self, PlatformError> {
        Err(PlatformError::Unsupported("Windows input capture is planned for Phase 2"))
    }
}

impl InputCapture for WindowsCapture {
    async fn next_event(&mut self) -> Result<InputEvent, PlatformError> {
        Err(PlatformError::Unsupported("Windows input capture is planned for Phase 2"))
    }

    fn set_grab(&mut self, _grab: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("Windows input capture is planned for Phase 2"))
    }
}

impl WindowsEmulation {
    pub fn open() -> Result<Self, PlatformError> {
        Err(PlatformError::Unsupported("Windows input emulation is planned for Phase 2"))
    }
}

impl InputEmulation for WindowsEmulation {
    fn inject(&mut self, _event: InputEvent) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("Windows input emulation is planned for Phase 2"))
    }
}
