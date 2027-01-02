//! 跨模块共享的基础设备标识与系统类型（纯领域值类型，零 IO、零线缆编码细节）。

use serde::{Deserialize, Serialize};

/// 设备长期身份：证书 DER 编码的 SHA-256 指纹。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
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

/// 设备操作系统类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OsKind {
    Linux,
    Windows,
    Other,
}
