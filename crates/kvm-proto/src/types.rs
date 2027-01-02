//! 线缆 DTO 定义与二进制枚举编码映射（隔离 `#[repr(u8)]` 线缆字节细节，不泄漏至纯领域层）。

use kvm_core::{ClipboardRejectReason, ControlChannel, RevokeReason};
use kvm_event::{DeviceId, OsKind};
use kvm_layout::{EdgeSide, ScreenId, ScreenKind};
use serde::{Deserialize, Serialize};

pub(crate) use crate::codec::{
    FieldError, Reader, parse, put_bool, put_bytes32, put_count, put_i32, put_string, put_u16, put_u32, put_u64,
};

macro_rules! wire_enum_codec {
    ($wire:ident <=> $domain:path { $($variant:ident = $value:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(u8)]
        pub(crate) enum $wire {
            $($variant = $value,)+
        }

        impl $wire {
            pub(crate) const fn to_wire(self) -> u8 {
                self as u8
            }
        }

        impl TryFrom<u8> for $wire {
            type Error = FieldError;

            fn try_from(byte: u8) -> Result<Self, Self::Error> {
                match byte {
                    $($value => Ok(Self::$variant),)+
                    _ => Err(FieldError::InvalidValue),
                }
            }
        }

        impl From<$domain> for $wire {
            fn from(value: $domain) -> Self {
                match value {
                    $(<$domain>::$variant => Self::$variant,)+
                }
            }
        }

        impl From<$wire> for $domain {
            fn from(value: $wire) -> Self {
                match value {
                    $($wire::$variant => Self::$variant,)+
                }
            }
        }
    };
}

wire_enum_codec! {
    WireScreenKind <=> ScreenKind {
        Internal = 0,
        External = 1,
        Single = 2,
        Other = 3,
    }
}

wire_enum_codec! {
    WireEdgeSide <=> EdgeSide {
        Left = 0,
        Right = 1,
        Top = 2,
        Bottom = 3,
    }
}

wire_enum_codec! {
    WireControlChannel <=> ControlChannel {
        Pointer = 0,
        Keyboard = 1,
    }
}

wire_enum_codec! {
    WireRevokeReason <=> RevokeReason {
        Preempted = 0,
        LocalActivity = 1,
        EscapeHotkey = 2,
        Disconnected = 3,
        Disabled = 4,
    }
}

wire_enum_codec! {
    WireOsKind <=> OsKind {
        Linux = 0,
        Windows = 1,
        Other = 2,
    }
}

wire_enum_codec! {
    WireClipboardRejectReason <=> ClipboardRejectReason {
        TooLarge = 0,
        Disabled = 1,
        NotFound = 2,
        Busy = 3,
    }
}

/// 单块屏幕的逻辑视觉矩形与缩放倍率（线缆/快照 DTO）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireScreen {
    pub id: ScreenId,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// 缩放倍率 × 1000。
    pub scale_milli: u32,
    pub kind: ScreenKind,
}

/// 单台设备权威发布的本机屏组（线缆/快照 DTO）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireDisplayGroup {
    pub device_id: DeviceId,
    pub display_rev: u64,
    pub online: bool,
    pub primary: ScreenId,
    pub screens: Vec<WireScreen>,
}

/// 全局排布中一台设备本机屏组的整体坐标（线缆/快照 DTO）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireGroupPlacement {
    pub device_id: DeviceId,
    pub x: i32,
    pub y: i32,
}

/// 信任设备群的成员记录（线缆 DTO）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireMember {
    pub device_id: DeviceId,
    pub display_name: String,
    pub revoked: bool,
    pub last_addrs: Vec<String>,
}

impl WireScreen {
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), FieldError> {
        put_string(out, self.id.as_str())?;
        put_i32(out, self.x);
        put_i32(out, self.y);
        put_i32(out, self.w);
        put_i32(out, self.h);
        put_u32(out, self.scale_milli);
        out.push(WireScreenKind::from(self.kind).to_wire());
        Ok(())
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self, FieldError> {
        Ok(Self {
            id: ScreenId(r.string()?),
            x: r.i32()?,
            y: r.i32()?,
            w: r.i32()?,
            h: r.i32()?,
            scale_milli: r.u32()?,
            kind: WireScreenKind::try_from(r.u8()?)?.into(),
        })
    }
}

impl WireDisplayGroup {
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), FieldError> {
        put_bytes32(out, &self.device_id.0);
        put_u64(out, self.display_rev);
        put_bool(out, self.online);
        put_string(out, self.primary.as_str())?;
        put_count(out, self.screens.len())?;
        for screen in &self.screens {
            screen.encode(out)?;
        }
        Ok(())
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self, FieldError> {
        let device_id = DeviceId(r.bytes32()?);
        let display_rev = r.u64()?;
        let online = r.bool()?;
        let primary = ScreenId(r.string()?);
        let count = r.count()?;
        let mut screens = Vec::with_capacity(count.min(256));
        for _ in 0..count {
            screens.push(WireScreen::decode(r)?);
        }
        Ok(Self { device_id, display_rev, online, primary, screens })
    }
}

impl WireGroupPlacement {
    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        put_bytes32(out, &self.device_id.0);
        put_i32(out, self.x);
        put_i32(out, self.y);
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self, FieldError> {
        Ok(Self { device_id: DeviceId(r.bytes32()?), x: r.i32()?, y: r.i32()? })
    }
}

impl WireMember {
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), FieldError> {
        put_bytes32(out, &self.device_id.0);
        put_string(out, &self.display_name)?;
        put_bool(out, self.revoked);
        put_count(out, self.last_addrs.len())?;
        for addr in &self.last_addrs {
            put_string(out, addr)?;
        }
        Ok(())
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self, FieldError> {
        let device_id = DeviceId(r.bytes32()?);
        let display_name = r.string()?;
        let revoked = r.bool()?;
        let count = r.count()?;
        let mut last_addrs = Vec::with_capacity(count.min(64));
        for _ in 0..count {
            last_addrs.push(r.string()?);
        }
        Ok(Self { device_id, display_name, revoked, last_addrs })
    }
}
