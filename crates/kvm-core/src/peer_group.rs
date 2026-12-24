//! 信任设备群状态骨架：持有成员列表与当前全局排布快照。

use kvm_layout::WorkspaceLayout;
use kvm_proto::{DeviceId, WireMember};

/// 信任设备群的本地视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedPeerGroup {
    /// 当前采用的全局排布。
    pub layout: WorkspaceLayout,
    /// 群成员（含撤销墓碑）。
    pub members: Vec<WireMember>,
}

impl TrustedPeerGroup {
    pub fn new(rev: u64, author_id: DeviceId) -> Self {
        Self { layout: WorkspaceLayout::new(rev, author_id), members: Vec::new() }
    }
}
