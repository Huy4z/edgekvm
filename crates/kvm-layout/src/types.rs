//! 本机屏组与共享边使用的基础领域标识与方向枚举（纯领域类型，不含线缆编码细节）。

use std::fmt;

use serde::{Deserialize, Serialize};

/// 屏幕标识（由设备在本机屏组内稳定命名）。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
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

/// 屏幕类型（内置屏、外接屏、单屏设备或其它）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ScreenKind {
    Internal,
    External,
    Single,
    Other,
}

impl ScreenKind {
    /// 用于屏幕组合签名的稳定领域标记（与二进制线缆编码无关）。
    pub const fn signature_tag(self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::External => "external",
            Self::Single => "single",
            Self::Other => "other",
        }
    }
}

/// 共享边的方向（相对当前设备）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EdgeSide {
    Left,
    Right,
    Top,
    Bottom,
}
