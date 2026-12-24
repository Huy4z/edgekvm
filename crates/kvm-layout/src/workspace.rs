//! 全局排布：各台设备本机屏组在统一平面上的摆放位置。

use kvm_proto::{DeviceId, WireGroupPlacement};

/// 一台设备的本机屏组在全局排布中的整体原点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupPlacement {
    pub device_id: DeviceId,
    pub x: i32,
    pub y: i32,
}

impl From<WireGroupPlacement> for GroupPlacement {
    fn from(p: WireGroupPlacement) -> Self {
        Self { device_id: p.device_id, x: p.x, y: p.y }
    }
}

impl From<GroupPlacement> for WireGroupPlacement {
    fn from(p: GroupPlacement) -> Self {
        Self { device_id: p.device_id, x: p.x, y: p.y }
    }
}

/// 带递增版本号和作者的全局排布快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceLayout {
    pub rev: u64,
    pub author_id: DeviceId,
    pub placements: Vec<GroupPlacement>,
}

impl WorkspaceLayout {
    pub fn new(rev: u64, author_id: DeviceId) -> Self {
        Self { rev, author_id, placements: Vec::new() }
    }
}
