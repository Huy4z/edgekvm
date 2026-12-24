//! 排布合法性错误。

use kvm_proto::DeviceId;
use thiserror::Error;

/// 全局排布或本机屏组操作被拒绝的原因。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LayoutError {
    #[error("unknown device {0:?}")]
    UnknownDevice(DeviceId),
    #[error("duplicate device {0:?}")]
    DuplicateDevice(DeviceId),
    #[error("device is offline: {0:?}")]
    OfflineDevice(DeviceId),
    #[error("duplicate placement for device {0:?}")]
    DuplicatePlacement(DeviceId),
    #[error("missing placement for device {0:?}")]
    MissingPlacement(DeviceId),
    #[error("devices overlap: {a:?} and {b:?}")]
    Overlap { a: DeviceId, b: DeviceId },
}
