//! 线缆共享数据类型（严格对齐 `GLOSSARY.md` 术语）与内部读写工具。

use std::fmt;

use serde::{Deserialize, Serialize};

/// 设备长期身份：证书 DER 编码的 SHA-256 指纹。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct DeviceId(pub [u8; 32]);

impl DeviceId {
    pub const LEN: usize = 32;

    pub const fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// 屏幕标识（由设备在本机屏组内稳定命名）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ScreenId(pub String);

impl ScreenId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for ScreenId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for ScreenId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl From<ScreenId> for String {
    fn from(value: ScreenId) -> Self {
        value.0
    }
}

impl fmt::Display for ScreenId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

macro_rules! wire_enum {
    ($(#[$meta:meta])* $vis:vis enum $name:ident { $($variant:ident = $value:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[repr(u8)]
        $vis enum $name {
            $($variant = $value,)+
        }

        impl $name {
            pub const fn to_wire(self) -> u8 {
                self as u8
            }

            pub(crate) fn from_wire(byte: u8) -> Result<Self, FieldError> {
                match byte {
                    $($value => Ok(Self::$variant),)+
                    _ => Err(FieldError::InvalidValue),
                }
            }
        }
    };
}

wire_enum! {
    /// 屏幕类型（内置屏、外接屏、单屏设备或其它）。
    pub enum ScreenKind {
        Internal = 0,
        External = 1,
        Single = 2,
        Other = 3,
    }
}

wire_enum! {
    /// 共享边的方向（相对当前设备）。
    pub enum EdgeSide {
        Left = 0,
        Right = 1,
        Top = 2,
        Bottom = 3,
    }
}

wire_enum! {
    /// 被独立租约控制的输入通道。
    pub enum ControlChannel {
        Pointer = 0,
        Keyboard = 1,
    }
}

wire_enum! {
    /// 控制权被收回的原因。
    pub enum RevokeReason {
        Preempted = 0,
        LocalActivity = 1,
        EscapeHotkey = 2,
        Disconnected = 3,
        Disabled = 4,
    }
}

wire_enum! {
    /// 对端操作系统类型。
    pub enum OsKind {
        Linux = 0,
        Windows = 1,
        Other = 2,
    }
}

wire_enum! {
    /// 文本剪贴板流被拒绝的原因。
    pub enum ClipboardRejectReason {
        TooLarge = 0,
        Disabled = 1,
        NotFound = 2,
        Busy = 3,
    }
}

/// 单块屏幕的逻辑视觉矩形与缩放倍率。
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

/// 单台设备权威发布的本机屏组。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireDisplayGroup {
    pub device_id: DeviceId,
    pub display_rev: u64,
    pub online: bool,
    pub primary: ScreenId,
    pub screens: Vec<WireScreen>,
}

/// 全局排布中一台设备本机屏组的整体坐标。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireGroupPlacement {
    pub device_id: DeviceId,
    pub x: i32,
    pub y: i32,
}

/// 信任设备群的成员记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireMember {
    pub device_id: DeviceId,
    pub display_name: String,
    pub revoked: bool,
    pub last_addrs: Vec<String>,
}

pub(crate) use crate::codec::{
    FieldError, Reader, parse, put_bool, put_bytes32, put_count, put_i32, put_string, put_u16, put_u32, put_u64,
};

impl WireScreen {
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), FieldError> {
        put_string(out, self.id.as_str())?;
        put_i32(out, self.x);
        put_i32(out, self.y);
        put_i32(out, self.w);
        put_i32(out, self.h);
        put_u32(out, self.scale_milli);
        out.push(self.kind.to_wire());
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
            kind: ScreenKind::from_wire(r.u8()?)?,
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
