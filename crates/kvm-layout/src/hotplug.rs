//! 屏幕拔插组合记忆、首次新组合推开/拉近与设备离线占位。

use kvm_event::DeviceId;

use crate::types::ScreenId;

use crate::display_group::{DisplayGroup, Rect, WorldScreen};
use crate::edges::{PlacedGroup, SharedEdge, compute_shared_edges};
use crate::error::LayoutError;
use crate::overlap::resolve_overlap_position;
use crate::workspace::Workspace;

/// 一次本机屏组更新（拔插屏幕）的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotplugResult {
    pub removed: Vec<ScreenId>,
    pub added: Vec<ScreenId>,
    pub restored: bool,
    pub pushed_neighbors: Vec<DeviceId>,
    pub pulled_neighbors: Vec<DeviceId>,
    pub combo_signature: String,
    pub shared_edge_count: usize,
    pub device_shared_edge_count: usize,
}

/// 设备在线/离线切换结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OnlineResult {
    pub online: bool,
    pub shared_edge_count: usize,
    pub device_shared_edge_count: usize,
}

fn world_rects(group: &DisplayGroup, x: i32, y: i32) -> Vec<Rect> {
    group.world_screens(x, y).iter().map(WorldScreen::rect).collect()
}

fn rects_overlap(a: &[Rect], b: &[Rect]) -> bool {
    a.iter().any(|ra| b.iter().any(|rb| ra.overlaps(rb)))
}

fn removed_screens(old: &DisplayGroup, new: &DisplayGroup) -> Vec<ScreenId> {
    old.screens.iter().filter(|s| new.screen(&s.id).is_none()).map(|s| s.id.clone()).collect()
}

fn added_screens(old: &DisplayGroup, new: &DisplayGroup) -> Vec<ScreenId> {
    new.screens.iter().filter(|s| old.screen(&s.id).is_none()).map(|s| s.id.clone()).collect()
}

impl Workspace {
    /// 用新的本机屏组替换某台设备的屏幕组合，并维护组合记忆与零重叠不变量。
    pub fn update_display_group(&mut self, new_group: DisplayGroup) -> Result<HotplugResult, LayoutError> {
        let device_id = new_group.device_id;
        let idx = self.device_index(&device_id).ok_or(LayoutError::UnknownDevice(device_id))?;
        let (old_x, old_y) = self.placement_xy(&device_id).ok_or(LayoutError::MissingPlacement(device_id))?;
        let old_group = self.slots[idx].group.clone();
        let old_sig = old_group.combo_signature();
        self.slots[idx].anchors.insert(old_sig.clone(), (old_x, old_y));
        let old_edges = self.shared_edges();
        let removed = removed_screens(&old_group, &new_group);
        let added = added_screens(&old_group, &new_group);

        self.slots[idx].group = new_group;
        let new_sig = self.slots[idx].group.combo_signature();
        let new_online = self.slots[idx].group.online;
        // Same combo key is not a restore; dimensions/online changes still resolve overlaps.
        let saved = if new_sig == old_sig { None } else { self.slots[idx].anchors.get(&new_sig).copied() };

        let mut restored = false;
        let mut pushed_neighbors = Vec::new();
        let mut pulled_neighbors = Vec::new();

        if let Some((saved_x, saved_y)) = saved {
            self.set_placement_xy(&device_id, saved_x, saved_y);
            restored = true;
            pushed_neighbors.extend(self.push_overlapping_neighbors(idx));
        } else if new_online {
            // First time seeing this combo: push any overlapped neighbor out, then pull
            // neighbors that lost a shared edge due to an unplugged screen closer.
            pushed_neighbors.extend(self.push_overlapping_neighbors(idx));
            if !removed.is_empty() {
                pulled_neighbors.extend(self.pull_adjacent_neighbors_for_removed(idx, &old_edges, &removed));
            }
        } else {
            // Offline placeholder geometry changed: stay in place and clear overlaps.
            pushed_neighbors.extend(self.push_overlapping_neighbors(idx));
        }

        let (final_x, final_y) = self.placement_xy(&device_id).ok_or(LayoutError::MissingPlacement(device_id))?;
        self.slots[idx].anchors.insert(new_sig.clone(), (final_x, final_y));
        let active_edges = self.shared_edges();
        let device_shared_edge_count = active_edges.iter().filter(|e| e.involves(&device_id)).count();

        Ok(HotplugResult {
            removed,
            added,
            restored,
            pushed_neighbors,
            pulled_neighbors,
            combo_signature: new_sig,
            shared_edge_count: active_edges.len(),
            device_shared_edge_count,
        })
    }

    /// 切换设备在线状态；离线时本机屏组原地占位，不拉近也不跳过邻居。
    pub fn set_online(&mut self, device_id: &DeviceId, online: bool) -> Result<OnlineResult, LayoutError> {
        let idx = self.device_index(device_id).ok_or(LayoutError::UnknownDevice(*device_id))?;
        self.slots[idx].group.online = online;
        let active_edges = self.shared_edges();
        let device_shared_edge_count = active_edges.iter().filter(|e| e.involves(device_id)).count();
        Ok(OnlineResult { online, shared_edge_count: active_edges.len(), device_shared_edge_count })
    }

    fn push_overlapping_neighbors(&mut self, anchor_idx: usize) -> Vec<DeviceId> {
        let anchor_id = self.slots[anchor_idx].group.device_id;
        let Some((ax, ay)) = self.placement_xy(&anchor_id) else {
            return Vec::new();
        };
        let anchor_rects = world_rects(&self.slots[anchor_idx].group, ax, ay);
        let mut pushed = Vec::new();

        for nb_idx in 0..self.slots.len() {
            if nb_idx == anchor_idx {
                continue;
            }
            let nb_id = self.slots[nb_idx].group.device_id;
            let Some((nx, ny)) = self.placement_xy(&nb_id) else {
                continue;
            };
            let nb_rects = world_rects(&self.slots[nb_idx].group, nx, ny);
            if !rects_overlap(&nb_rects, &anchor_rects) {
                continue;
            }
            let res = {
                let moving = &self.slots[nb_idx].group;
                let others: Vec<PlacedGroup<'_>> = self
                    .slots
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != nb_idx)
                    .filter_map(|(_, slot)| {
                        let (x, y) = self.placement_xy(&slot.group.device_id)?;
                        Some(PlacedGroup::new(&slot.group, x, y))
                    })
                    .collect();
                resolve_overlap_position(moving, nx, ny, &others)
            };
            if !res.still_overlap && (res.x != nx || res.y != ny) {
                self.set_placement_xy(&nb_id, res.x, res.y);
                self.record_anchor(nb_idx, res.x, res.y);
                pushed.push(nb_id);
            }
        }
        pushed
    }

    fn pull_adjacent_neighbors_for_removed(
        &mut self,
        anchor_idx: usize,
        old_edges: &[SharedEdge],
        removed: &[ScreenId],
    ) -> Vec<DeviceId> {
        let anchor_id = self.slots[anchor_idx].group.device_id;
        let mut candidates: Vec<DeviceId> = Vec::new();
        for edge in old_edges {
            let a_removed = edge.a.device_id == anchor_id && removed.contains(&edge.a.screen_id);
            let b_removed = edge.b.device_id == anchor_id && removed.contains(&edge.b.screen_id);
            let other = if a_removed && edge.b.device_id != anchor_id {
                Some(edge.b.device_id)
            } else if b_removed && edge.a.device_id != anchor_id {
                Some(edge.a.device_id)
            } else {
                None
            };
            if let Some(id) = other
                && !candidates.contains(&id)
            {
                candidates.push(id);
            }
        }

        let mut pulled = Vec::new();
        for other_id in candidates {
            let Some(nb_idx) = self.device_index(&other_id) else {
                continue;
            };
            if !self.slots[nb_idx].group.online {
                continue;
            }
            if self.shared_edges().iter().any(|e| e.involves(&anchor_id) && e.involves(&other_id)) {
                continue;
            }
            let Some((ax, ay)) = self.placement_xy(&anchor_id) else {
                continue;
            };
            let Some((nx, ny)) = self.placement_xy(&other_id) else {
                continue;
            };
            let Some(dev_box) = self.slots[anchor_idx].group.world_bounds(ax, ay) else {
                continue;
            };
            let Some(nb_box) = self.slots[nb_idx].group.world_bounds(nx, ny) else {
                continue;
            };

            let mut sx = 0;
            let mut sy = 0;
            if nb_box.x >= dev_box.right() {
                sx = dev_box.right() - nb_box.x;
            } else if nb_box.right() <= dev_box.x {
                sx = dev_box.x - nb_box.right();
            } else if nb_box.y >= dev_box.bottom() {
                sy = dev_box.bottom() - nb_box.y;
            } else if nb_box.bottom() <= dev_box.y {
                sy = dev_box.y - nb_box.bottom();
            }
            if sx == 0 && sy == 0 {
                continue;
            }
            let new_x = nx + sx;
            let new_y = ny + sy;
            let moved_rects = world_rects(&self.slots[nb_idx].group, new_x, new_y);
            let mut collides = false;
            for (j, slot) in self.slots.iter().enumerate() {
                if j == nb_idx {
                    continue;
                }
                let Some((ox, oy)) = self.placement_xy(&slot.group.device_id) else {
                    continue;
                };
                let other_rects = world_rects(&slot.group, ox, oy);
                if rects_overlap(&moved_rects, &other_rects) {
                    collides = true;
                    break;
                }
            }
            if collides {
                continue;
            }
            let forms_edge = {
                let placed: Vec<PlacedGroup<'_>> = self
                    .slots
                    .iter()
                    .enumerate()
                    .filter_map(|(i, slot)| {
                        let (x, y) =
                            if i == nb_idx { (new_x, new_y) } else { self.placement_xy(&slot.group.device_id)? };
                        Some(PlacedGroup::new(&slot.group, x, y))
                    })
                    .collect();
                compute_shared_edges(&placed, &self.config)
                    .iter()
                    .any(|e| e.involves(&anchor_id) && e.involves(&other_id))
            };
            if !forms_edge {
                continue;
            }
            self.set_placement_xy(&other_id, new_x, new_y);
            self.record_anchor(nb_idx, new_x, new_y);
            pulled.push(other_id);
        }
        pulled
    }
}
