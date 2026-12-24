//! 全局排布快照同步与单写权威本机屏组更新（纯逻辑，零 IO）。
//!
//! - 每台设备单写权威发布自己的 `DisplayGroupUpdate`（单调递增 `display_rev`）；
//! - 全局排布整份快照按 `(rev, author_id)` 全序收敛：更大则校验零重叠后接受并单跳转发、
//!   相等忽略、更小则回推本机更高版本快照；
//! - 若本机存在未同步的并发编辑被他人同版本或更高版本覆盖，产出温和的 `LayoutConflictNotice`。

use std::cmp::Ordering;

use kvm_layout::{
    DisplayGroup, HotplugResult, LayoutConfig, LayoutError, SnapResult, Workspace, WorkspaceLayout,
    resolve_overlap_position,
};
use kvm_proto::{DeviceId, Frame, WireDisplayGroup, WireGroupPlacement};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 并发修改全局排布被更高全序快照覆盖时的温和冲突提示。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutConflictNotice {
    pub local_rev: u64,
    pub local_author: DeviceId,
    pub remote_rev: u64,
    pub remote_author: DeviceId,
}

/// 收到远端 `LayoutSnapshot` 后的收敛结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutSyncOutcome {
    Accepted { forward: Frame, conflict: Option<LayoutConflictNotice> },
    Ignored,
    LocalNewer { reply: Frame },
    RejectedInvalid(LayoutError),
}

/// 收到远端 `LayoutDigest` 后的反熵比对结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DigestOutcome {
    UpToDate,
    NeedSnapshot(Frame),
    LocalNewer(Frame),
}

/// 收到远端 `DisplayGroupUpdate` 后的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayGroupOutcome {
    Updated(HotplugResult),
    Added { x: i32, y: i32 },
    IgnoredStale,
    RejectedWrongAuthor,
}

/// 计算全局排布快照的规范 SHA-256 摘要（按 `DeviceId` 排序，与切片顺序无关）。
pub fn compute_layout_digest(layout: &WorkspaceLayout) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(layout.rev.to_be_bytes());
    hasher.update(layout.author_id.0);
    let mut placements = layout.placements.clone();
    placements.sort_by_key(|p| p.device_id.0);
    for p in placements {
        hasher.update(p.device_id.0);
        hasher.update(p.x.to_be_bytes());
        hasher.update(p.y.to_be_bytes());
    }
    hasher.finalize().into()
}

/// 持有 `Workspace` 并管理快照同步与单写权威屏组更新的状态机。
#[derive(Debug, Clone)]
pub struct LayoutSync {
    local_device: DeviceId,
    workspace: Workspace,
    /// 本机最近一次主动修改但尚未被远端新版本覆盖的排布版本号。
    pending_local_edit_rev: Option<u64>,
}

impl LayoutSync {
    pub fn new(local_device: DeviceId, local_group: DisplayGroup) -> Self {
        Self::with_config(local_device, local_group, LayoutConfig::default())
    }

    pub fn with_config(local_device: DeviceId, local_group: DisplayGroup, config: LayoutConfig) -> Self {
        let mut workspace = Workspace::with_config(1, local_device, config);
        let _ = workspace.add_device(local_group, 0, 0);
        Self { local_device, workspace, pending_local_edit_rev: None }
    }

    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    pub fn workspace_mut(&mut self) -> &mut Workspace {
        &mut self.workspace
    }

    pub fn rev(&self) -> u64 {
        self.workspace.layout.rev
    }

    pub fn author_id(&self) -> DeviceId {
        self.workspace.layout.author_id
    }

    /// 构造当前的整份 `LayoutSnapshot` 广播帧。
    pub fn snapshot_frame(&self) -> Frame {
        Frame::LayoutSnapshot {
            rev: self.workspace.layout.rev,
            author_id: self.workspace.layout.author_id,
            groups: self.workspace.layout.to_wire(),
        }
    }

    /// 构造当前的 `LayoutDigest` 反熵帧。
    pub fn digest_frame(&self) -> Frame {
        Frame::LayoutDigest {
            rev: self.workspace.layout.rev,
            author_id: self.workspace.layout.author_id,
            sha256: compute_layout_digest(&self.workspace.layout),
        }
    }

    /// 构造本机当前的 `DisplayGroupUpdate` 帧。
    pub fn local_display_group_frame(&self) -> Option<Frame> {
        self.workspace.group(&self.local_device).cloned().map(|g| Frame::DisplayGroupUpdate(WireDisplayGroup::from(g)))
    }

    /// 在工作区中添加一台设备（用于初始化或测试摆放），若已存在则报错。
    pub fn add_device(&mut self, group: DisplayGroup, x: i32, y: i32) -> Result<(), LayoutError> {
        self.workspace.add_device(group, x, y)
    }

    /// 在工作区中拖动某台设备的本机屏组，递增排布版本并返回需要广播的整份快照。
    pub fn drag_device(
        &mut self,
        device_id: &DeviceId,
        target_x: i32,
        target_y: i32,
    ) -> Result<(SnapResult, Frame), LayoutError> {
        let result = self.workspace.drag_device(device_id, target_x, target_y)?;
        self.workspace.layout.rev = self.workspace.layout.rev.saturating_add(1);
        self.workspace.layout.author_id = self.local_device;
        self.pending_local_edit_rev = Some(self.workspace.layout.rev);
        Ok((result, self.snapshot_frame()))
    }

    /// 本机操作系统屏幕发生变化时更新本机屏组（单写权威递增 `display_rev`）。
    pub fn update_local_display_group(
        &mut self,
        mut new_group: DisplayGroup,
    ) -> Result<(HotplugResult, Frame), LayoutError> {
        if new_group.device_id != self.local_device {
            return Err(LayoutError::UnknownDevice(new_group.device_id));
        }
        let current_rev = self.workspace.group(&self.local_device).map_or(0, |g| g.display_rev);
        if new_group.display_rev <= current_rev {
            new_group.display_rev = current_rev.saturating_add(1);
        }
        let wire = WireDisplayGroup::from(new_group.clone());
        let res = self.workspace.update_display_group(new_group)?;
        Ok((res, Frame::DisplayGroupUpdate(wire)))
    }

    /// 处理远端单写权威发来的 `DisplayGroupUpdate`。
    pub fn apply_remote_display_group(
        &mut self,
        from: DeviceId,
        wire: WireDisplayGroup,
    ) -> Result<DisplayGroupOutcome, LayoutError> {
        if wire.device_id != from {
            return Ok(DisplayGroupOutcome::RejectedWrongAuthor);
        }
        if let Some(existing) = self.workspace.group(&from) {
            if wire.display_rev <= existing.display_rev {
                return Ok(DisplayGroupOutcome::IgnoredStale);
            }
            let res = self.workspace.update_display_group(DisplayGroup::from(wire))?;
            return Ok(DisplayGroupOutcome::Updated(res));
        }

        let group = DisplayGroup::from(wire);
        let (x, y) = self.find_non_overlapping_origin(&group);
        self.workspace.add_device(group, x, y)?;
        Ok(DisplayGroupOutcome::Added { x, y })
    }

    /// 按 `(rev, author_id)` 全序收敛远端整份 `LayoutSnapshot`。
    pub fn apply_remote_snapshot(
        &mut self,
        rev: u64,
        author_id: DeviceId,
        groups: Vec<WireGroupPlacement>,
    ) -> LayoutSyncOutcome {
        let local_rev = self.workspace.layout.rev;
        let local_author = self.workspace.layout.author_id;
        match (rev, author_id.0).cmp(&(local_rev, local_author.0)) {
            Ordering::Equal => return LayoutSyncOutcome::Ignored,
            Ordering::Less => return LayoutSyncOutcome::LocalNewer { reply: self.snapshot_frame() },
            Ordering::Greater => {}
        }

        let candidate = WorkspaceLayout::from_wire(rev, author_id, groups.clone());
        if let Err(err) = self.workspace.apply_snapshot(&candidate) {
            return LayoutSyncOutcome::RejectedInvalid(err);
        }

        let conflict = if author_id != self.local_device && self.pending_local_edit_rev.is_some_and(|lrev| rev >= lrev)
        {
            Some(LayoutConflictNotice { local_rev, local_author, remote_rev: rev, remote_author: author_id })
        } else {
            None
        };
        self.pending_local_edit_rev = None;

        LayoutSyncOutcome::Accepted { forward: Frame::LayoutSnapshot { rev, author_id, groups }, conflict }
    }

    /// 反熵比对远端 `LayoutDigest`。
    pub fn on_remote_digest(&self, rev: u64, author_id: DeviceId, _sha256: [u8; 32]) -> DigestOutcome {
        match (rev, author_id.0).cmp(&(self.workspace.layout.rev, self.workspace.layout.author_id.0)) {
            Ordering::Greater => DigestOutcome::NeedSnapshot(Frame::LayoutRequest),
            Ordering::Less => DigestOutcome::LocalNewer(self.snapshot_frame()),
            Ordering::Equal => DigestOutcome::UpToDate,
        }
    }

    fn find_non_overlapping_origin(&self, group: &DisplayGroup) -> (i32, i32) {
        let placed = self.workspace.placed_groups();
        let mut start_x = 0i32;
        for pg in &placed {
            if let Some(bounds) = pg.group.world_bounds(pg.x, pg.y) {
                start_x = start_x.max(bounds.right());
            }
        }
        let local_left = group.local_bounds().map_or(0, |b| b.x);
        let initial_x = start_x - local_left;
        let resolved = resolve_overlap_position(group, initial_x, 0, &placed);
        (resolved.x, resolved.y)
    }
}
