//! 信任设备群的本地只读快照视图。

use kvm_event::DeviceId;
use kvm_layout::WorkspaceLayout;

use crate::message::GroupMember;

/// 信任设备群的本地只读快照视图（用于控制界面与持久化）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedPeerGroup {
    /// 当前采用的全局排布。
    pub layout: WorkspaceLayout,
    /// 群成员（含撤销墓碑）。
    pub members: Vec<GroupMember>,
}

impl TrustedPeerGroup {
    pub fn new(rev: u64, author_id: DeviceId) -> Self {
        Self { layout: WorkspaceLayout::new(rev, author_id), members: Vec::new() }
    }
}
