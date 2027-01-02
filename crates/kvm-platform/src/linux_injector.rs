//! Linux `uinput` 注入器：拆成虚拟键盘和虚拟鼠标两个设备，便于 `libinput` 分别应用键位和指针加速。

use std::collections::HashSet;
use std::io::ErrorKind;

use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, EventType, InputEvent as RawEvent, KeyCode, RelativeAxisCode};
use kvm_event::{InputEvent, ScrollAxis};
use kvm_layout::ScreenId;
use tracing::info;

use super::{UINPUT_HINT, VIRTUAL_KBD_NAME, VIRTUAL_MOUSE_NAME};
use crate::{InputInjector, PlatformError};

/// 一对虚拟键盘/鼠标设备；远端注入与复合设备本地回注共用这一层。
pub(crate) struct UinputDevices {
    keyboard: VirtualDevice,
    mouse: VirtualDevice,
}

impl UinputDevices {
    pub(crate) fn open() -> Result<Self, PlatformError> {
        let mut keys = AttributeSet::<KeyCode>::new();
        for code in 1..=248u16 {
            keys.insert(KeyCode(code));
        }
        let keyboard = VirtualDevice::builder()
            .map_err(map_uinput_err)?
            .name(VIRTUAL_KBD_NAME)
            .with_keys(&keys)
            .map_err(map_uinput_err)?
            .build()
            .map_err(map_uinput_err)?;

        let mut buttons = AttributeSet::<KeyCode>::new();
        for code in 0x110..=0x117u16 {
            buttons.insert(KeyCode(code));
        }
        let mut axes = AttributeSet::<RelativeAxisCode>::new();
        axes.insert(RelativeAxisCode::REL_X);
        axes.insert(RelativeAxisCode::REL_Y);
        axes.insert(RelativeAxisCode::REL_WHEEL);
        axes.insert(RelativeAxisCode::REL_HWHEEL);

        let mouse = VirtualDevice::builder()
            .map_err(map_uinput_err)?
            .name(VIRTUAL_MOUSE_NAME)
            .with_keys(&buttons)
            .map_err(map_uinput_err)?
            .with_relative_axes(&axes)
            .map_err(map_uinput_err)?
            .build()
            .map_err(map_uinput_err)?;

        Ok(Self { keyboard, mouse })
    }

    pub(crate) fn emit(&mut self, event: InputEvent) -> Result<(), PlatformError> {
        match event {
            InputEvent::MouseMotion { dx, dy } => {
                let mut evs = [RawEvent::new(0, 0, 0); 2];
                let mut n = 0;
                if dx != 0 {
                    evs[n] = RawEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_X.0, dx as i32);
                    n += 1;
                }
                if dy != 0 {
                    evs[n] = RawEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_Y.0, dy as i32);
                    n += 1;
                }
                if n > 0 {
                    self.mouse.emit(&evs[..n])?;
                }
            }
            InputEvent::MouseButton { button, pressed } => {
                if (0x110..=0x117).contains(&button) {
                    self.mouse.emit(&[RawEvent::new(EventType::KEY.0, button, pressed as i32)])?;
                }
            }
            InputEvent::MouseScroll { axis, value } => {
                if value != 0 {
                    let code = match axis {
                        ScrollAxis::Vertical => RelativeAxisCode::REL_WHEEL.0,
                        ScrollAxis::Horizontal => RelativeAxisCode::REL_HWHEEL.0,
                    };
                    self.mouse.emit(&[RawEvent::new(EventType::RELATIVE.0, code, value as i32)])?;
                }
            }
            InputEvent::Key { code, pressed } => {
                if (1..=248).contains(&code) {
                    self.keyboard.emit(&[RawEvent::new(EventType::KEY.0, code, pressed as i32)])?;
                }
            }
        }
        Ok(())
    }
}

impl UinputDevices {
    /// 抬起指定虚拟设备上仍按住的键与鼠标按钮（复合设备本地回注逃生/释放时使用）。
    /// 传入的键码范围与 `emit` 相同：键盘 `1..=248`、鼠标按钮 `0x110..=0x117`。
    pub(crate) fn release_held(&mut self, keys: &[u16], buttons: &[u16]) -> Result<(), PlatformError> {
        let mut first_err: Option<PlatformError> = None;
        for &code in keys {
            if (1..=248).contains(&code)
                && let Err(e) = self.emit(InputEvent::Key { code, pressed: false })
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        }
        for &button in buttons {
            if (0x110..=0x117).contains(&button)
                && let Err(e) = self.emit(InputEvent::MouseButton { button, pressed: false })
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

fn map_uinput_err(e: std::io::Error) -> PlatformError {
    if e.kind() == ErrorKind::PermissionDenied {
        PlatformError::PermissionDenied { path: "/dev/uinput".into(), hint: UINPUT_HINT }
    } else {
        PlatformError::Io(e)
    }
}

/// Linux 兜底注入器：使用 `uinput` 虚拟设备并跟踪已按下键位以支持全量释放。
pub struct LinuxFallbackInjector {
    devices: UinputDevices,
    held_keys: HashSet<u16>,
    held_buttons: HashSet<u16>,
}

impl LinuxFallbackInjector {
    pub fn open() -> Result<Self, PlatformError> {
        let devices = UinputDevices::open()?;
        info!("created uinput virtual keyboard and mouse");
        Ok(Self { devices, held_keys: HashSet::new(), held_buttons: HashSet::new() })
    }
}

impl InputInjector for LinuxFallbackInjector {
    fn inject(&mut self, event: InputEvent) -> Result<(), PlatformError> {
        self.devices.emit(event)?;
        match event {
            InputEvent::Key { code, pressed } if (1..=248).contains(&code) => {
                if pressed {
                    self.held_keys.insert(code);
                } else {
                    self.held_keys.remove(&code);
                }
            }
            InputEvent::MouseButton { button, pressed } if (0x110..=0x117).contains(&button) => {
                if pressed {
                    self.held_buttons.insert(button);
                } else {
                    self.held_buttons.remove(&button);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn warp_pointer(&mut self, _screen_id: &ScreenId, _logical_x: i32, _logical_y: i32) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported(
            "Linux evdev/uinput fallback cannot place pointer at absolute screen coordinates",
        ))
    }

    fn release_all(&mut self) -> Result<(), PlatformError> {
        let keys: Vec<u16> = self.held_keys.drain().collect();
        let buttons: Vec<u16> = self.held_buttons.drain().collect();
        let mut first_err: Option<PlatformError> = None;
        for code in keys {
            if let Err(e) = self.devices.emit(InputEvent::Key { code, pressed: false })
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        }
        for button in buttons {
            if let Err(e) = self.devices.emit(InputEvent::MouseButton { button, pressed: false })
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}
