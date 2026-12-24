//! 平台后端装配：把 Linux 兜底实现或空实现适配成守护进程使用的接口类型。

use std::path::PathBuf;

use anyhow::Result;
#[cfg(not(target_os = "linux"))]
use anyhow::bail;
use kvm_event::InputEvent;
use kvm_platform::{
    BarrierSegment, CaptureCapabilities, CaptureEvent, EdgeInputCapture, GrabMask, InputInjector, NullCapture,
    NullInjector, PlatformError,
};
use kvm_proto::ScreenId;
use tracing::info;

pub enum CaptureBackend {
    #[cfg(target_os = "linux")]
    Linux(kvm_platform::linux_fallback::LinuxFallbackCapture),
    Null(NullCapture),
}

impl CaptureBackend {
    pub fn open(no_capture: bool, devices: &[PathBuf]) -> Result<Self> {
        if no_capture {
            info!("capture disabled (--no-capture)");
            return Ok(Self::Null(NullCapture));
        }
        #[cfg(target_os = "linux")]
        {
            let cap = kvm_platform::linux_fallback::LinuxFallbackCapture::open(devices)?;
            Ok(Self::Linux(cap))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = devices;
            bail!("only Linux evdev capture is implemented in Phase 1")
        }
    }
}

impl EdgeInputCapture for CaptureBackend {
    async fn next_event(&mut self) -> std::result::Result<CaptureEvent, PlatformError> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Linux(c) => c.next_event().await,
            Self::Null(c) => c.next_event().await,
        }
    }

    fn set_grab_mask(&mut self, mask: GrabMask) -> std::result::Result<(), PlatformError> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Linux(c) => c.set_grab_mask(mask),
            Self::Null(c) => c.set_grab_mask(mask),
        }
    }

    fn update_barriers(&mut self, segments: &[BarrierSegment]) -> std::result::Result<(), PlatformError> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Linux(c) => c.update_barriers(segments),
            Self::Null(c) => c.update_barriers(segments),
        }
    }

    fn release_to_local(&mut self, screen_id: &ScreenId, x: i32, y: i32) -> std::result::Result<(), PlatformError> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Linux(c) => c.release_to_local(screen_id, x, y),
            Self::Null(c) => c.release_to_local(screen_id, x, y),
        }
    }

    fn capabilities(&self) -> CaptureCapabilities {
        match self {
            #[cfg(target_os = "linux")]
            Self::Linux(c) => c.capabilities(),
            Self::Null(c) => c.capabilities(),
        }
    }
}

pub enum InjectorBackend {
    #[cfg(target_os = "linux")]
    Linux(kvm_platform::linux_fallback::LinuxFallbackInjector),
    Null(NullInjector),
}

impl InjectorBackend {
    pub fn open(no_emulate: bool) -> Result<Self> {
        if no_emulate {
            info!("emulation disabled (--no-emulate)");
            return Ok(Self::Null(NullInjector));
        }
        #[cfg(target_os = "linux")]
        {
            let emu = kvm_platform::linux_fallback::LinuxFallbackInjector::open()?;
            Ok(Self::Linux(emu))
        }
        #[cfg(not(target_os = "linux"))]
        {
            bail!("only Linux uinput emulation is implemented in Phase 1")
        }
    }
}

impl InputInjector for InjectorBackend {
    fn inject(&mut self, event: InputEvent) -> std::result::Result<(), PlatformError> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Linux(e) => e.inject(event),
            Self::Null(e) => e.inject(event),
        }
    }

    fn warp_pointer(
        &mut self,
        screen_id: &ScreenId,
        logical_x: i32,
        logical_y: i32,
    ) -> std::result::Result<(), PlatformError> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Linux(e) => e.warp_pointer(screen_id, logical_x, logical_y),
            Self::Null(e) => e.warp_pointer(screen_id, logical_x, logical_y),
        }
    }

    fn release_all(&mut self) -> std::result::Result<(), PlatformError> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Linux(e) => e.release_all(),
            Self::Null(e) => e.release_all(),
        }
    }
}
