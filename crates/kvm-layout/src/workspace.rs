//! 全局排布：各台设备本机屏组在统一平面上的摆放位置与合法性校验。

use std::collections::{BTreeMap, HashMap};

use kvm_proto::{DeviceId, WireGroupPlacement};

use crate::config::LayoutConfig;
use crate::display_group::DisplayGroup;
use crate::edges::{PlacedGroup, SharedEdge, compute_shared_edges};
use crate::error::LayoutError;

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

    /// 从线缆快照转换。
    pub fn from_wire(rev: u64, author_id: DeviceId, placements: impl IntoIterator<Item = WireGroupPlacement>) -> Self {
        Self { rev, author_id, placements: placements.into_iter().map(GroupPlacement::from).collect() }
    }

    /// 转成线缆快照中的摆位列表。
    pub fn to_wire(&self) -> Vec<WireGroupPlacement> {
        self.placements.iter().cloned().map(WireGroupPlacement::from).collect()
    }

    pub fn placement(&self, device_id: &DeviceId) -> Option<&GroupPlacement> {
        self.placements.iter().find(|p| &p.device_id == device_id)
    }

    pub fn set_placement(&mut self, device_id: DeviceId, x: i32, y: i32) -> bool {
        if let Some(p) = self.placements.iter_mut().find(|p| p.device_id == device_id) {
            p.x = x;
            p.y = y;
            true
        } else {
            false
        }
    }

    /// 校验整份全局排布快照是否合法。
    ///
    /// 每台已知设备都必须有且只有一个摆位，摆位不能引用未知设备，且任意两台设备
    /// （含离线设备占位）的本机屏组都不得有正面积重叠。
    pub fn validate(&self, groups: &[DisplayGroup]) -> Result<(), LayoutError> {
        self.validate_groups(groups.iter())
    }

    pub(crate) fn validate_groups<'a, I>(&self, groups: I) -> Result<(), LayoutError>
    where
        I: IntoIterator<Item = &'a DisplayGroup>,
    {
        let mut group_map: HashMap<DeviceId, &DisplayGroup> = HashMap::new();
        let mut ordered_groups: Vec<&DisplayGroup> = Vec::new();
        for group in groups {
            group_map.insert(group.device_id, group);
            ordered_groups.push(group);
        }

        let mut placed: HashMap<DeviceId, (i32, i32)> = HashMap::new();
        for p in &self.placements {
            if !group_map.contains_key(&p.device_id) {
                return Err(LayoutError::UnknownDevice(p.device_id));
            }
            if placed.insert(p.device_id, (p.x, p.y)).is_some() {
                return Err(LayoutError::DuplicatePlacement(p.device_id));
            }
        }
        for group in &ordered_groups {
            if !placed.contains_key(&group.device_id) {
                return Err(LayoutError::MissingPlacement(group.device_id));
            }
        }

        for i in 0..self.placements.len() {
            let pa = &self.placements[i];
            let ga = group_map[&pa.device_id];
            let screens_a = ga.world_screens(pa.x, pa.y);
            for pb in self.placements.iter().skip(i + 1) {
                let gb = group_map[&pb.device_id];
                let screens_b = gb.world_screens(pb.x, pb.y);
                if screens_overlap(&screens_a, &screens_b) {
                    return Err(LayoutError::Overlap { a: pa.device_id, b: pb.device_id });
                }
            }
        }
        Ok(())
    }
}

fn screens_overlap(a: &[crate::display_group::WorldScreen], b: &[crate::display_group::WorldScreen]) -> bool {
    a.iter().any(|sa| {
        let ra = sa.rect();
        b.iter().any(|sb| ra.overlaps(&sb.rect()))
    })
}

#[derive(Debug, Clone)]
pub(crate) struct DeviceSlot {
    pub(crate) group: DisplayGroup,
    pub(crate) anchors: BTreeMap<String, (i32, i32)>,
}

/// 可变的全局排布工作区：持有各设备本机屏组、摆位与屏幕组合记忆。
///
/// 所有拖拽、热拔插与离线切换都通过这里的方法修改状态，并在任何时刻维持
/// 任意两台设备（含离线占位）零重叠的不变量。
#[derive(Debug, Clone)]
pub struct Workspace {
    pub layout: WorkspaceLayout,
    pub(crate) config: LayoutConfig,
    pub(crate) slots: Vec<DeviceSlot>,
}

impl Workspace {
    pub fn new(rev: u64, author_id: DeviceId) -> Self {
        Self::with_config(rev, author_id, LayoutConfig::default())
    }

    pub fn with_config(rev: u64, author_id: DeviceId, config: LayoutConfig) -> Self {
        Self { layout: WorkspaceLayout::new(rev, author_id), config, slots: Vec::new() }
    }

    pub fn config(&self) -> LayoutConfig {
        self.config
    }

    pub fn set_config(&mut self, config: LayoutConfig) {
        self.config = config;
    }

    pub(crate) fn device_index(&self, device_id: &DeviceId) -> Option<usize> {
        self.slots.iter().position(|s| &s.group.device_id == device_id)
    }

    pub fn group(&self, device_id: &DeviceId) -> Option<&DisplayGroup> {
        self.slots.iter().find(|s| &s.group.device_id == device_id).map(|s| &s.group)
    }

    pub fn groups(&self) -> impl Iterator<Item = &DisplayGroup> {
        self.slots.iter().map(|s| &s.group)
    }

    pub fn placement(&self, device_id: &DeviceId) -> Option<GroupPlacement> {
        self.layout.placement(device_id).cloned()
    }

    pub fn placement_xy(&self, device_id: &DeviceId) -> Option<(i32, i32)> {
        self.layout.placement(device_id).map(|p| (p.x, p.y))
    }

    pub fn anchors_for(&self, device_id: &DeviceId) -> Option<&BTreeMap<String, (i32, i32)>> {
        self.slots.iter().find(|s| &s.group.device_id == device_id).map(|s| &s.anchors)
    }

    pub fn anchor_for(&self, device_id: &DeviceId, combo_signature: &str) -> Option<(i32, i32)> {
        self.anchors_for(device_id).and_then(|anchors| anchors.get(combo_signature).copied())
    }

    pub fn set_anchor(&mut self, device_id: &DeviceId, combo_signature: String, xy: (i32, i32)) -> bool {
        if let Some(slot) = self.slots.iter_mut().find(|s| &s.group.device_id == device_id) {
            slot.anchors.insert(combo_signature, xy);
            true
        } else {
            false
        }
    }

    /// 按给定世界原点把设备加入工作区；与现有任何设备（含离线占位）重叠则拒绝。
    pub fn add_device(&mut self, group: DisplayGroup, x: i32, y: i32) -> Result<(), LayoutError> {
        let device_id = group.device_id;
        if self.device_index(&device_id).is_some() {
            return Err(LayoutError::DuplicateDevice(device_id));
        }
        let new_screens = group.world_screens(x, y);
        for slot in &self.slots {
            if let Some(p) = self.layout.placement(&slot.group.device_id) {
                let existing = slot.group.world_screens(p.x, p.y);
                if screens_overlap(&existing, &new_screens) {
                    return Err(LayoutError::Overlap { a: device_id, b: slot.group.device_id });
                }
            }
        }
        self.slots.push(DeviceSlot { group, anchors: BTreeMap::new() });
        self.layout.placements.push(GroupPlacement { device_id, x, y });
        Ok(())
    }

    pub(crate) fn set_placement_xy(&mut self, device_id: &DeviceId, x: i32, y: i32) -> bool {
        self.layout.set_placement(*device_id, x, y)
    }

    pub(crate) fn record_anchor(&mut self, idx: usize, x: i32, y: i32) {
        let signature = self.slots[idx].group.combo_signature();
        self.slots[idx].anchors.insert(signature, (x, y));
    }

    /// 当前工作区所有设备的世界摆位视图。
    pub fn placed_groups(&self) -> Vec<PlacedGroup<'_>> {
        self.slots
            .iter()
            .filter_map(|slot| {
                let p = self.layout.placement(&slot.group.device_id)?;
                Some(PlacedGroup::new(&slot.group, p.x, p.y))
            })
            .collect()
    }

    /// 当前生效的全部共享边（仅不同在线设备之间）。
    pub fn shared_edges(&self) -> Vec<SharedEdge> {
        compute_shared_edges(&self.placed_groups(), &self.config)
    }

    /// 校验当前工作区无重叠且摆位一致。
    pub fn validate(&self) -> Result<(), LayoutError> {
        self.layout.validate_groups(self.slots.iter().map(|s| &s.group))
    }

    /// 校验并应用一份对端广播的整份全局排布快照；非法快照不会改动当前状态。
    pub fn apply_snapshot(&mut self, snapshot: &WorkspaceLayout) -> Result<(), LayoutError> {
        snapshot.validate_groups(self.slots.iter().map(|s| &s.group))?;
        self.layout = snapshot.clone();
        Ok(())
    }

    /// 当前全局排布快照的副本。
    pub fn layout_snapshot(&self) -> WorkspaceLayout {
        self.layout.clone()
    }
}
