//! 信任设备群成员同步、撤销墓碑与待审批暂存（纯逻辑，零 IO）。
//!
//! 任意成员配对新设备、主动退群或移除旧设备都会递增全局版本号并广播 `MembershipSync`；
//! 被移除的设备以 `revoked = true` 墓碑保留，即使移除时离线，再次上线仍被拒绝，
//! 必须通过 6 位配对码重新配对才可清掉墓碑重新入群。

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use kvm_event::DeviceId;

use crate::message::{GroupMember, PeerMessage};

/// 收到远端 `MembershipSync` 后的处理结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MembershipSyncOutcome {
    Accepted {
        /// 需要单跳转发给其他已连接在线成员的同步消息。
        forward: PeerMessage,
        /// 本机包含远端缺失的本地成员且完成并集合并后，需要回推给发送方的合并同步消息。
        reply: Option<PeerMessage>,
        /// 本次新被标记撤销墓碑的设备列表（调用方应立刻断开连接）。
        newly_revoked: Vec<DeviceId>,
        /// 因关闭「允许群内其他设备引入新设备」而进入待审批列表的成员。
        newly_pending: Vec<GroupMember>,
        /// 本次新自动加入信任列表的成员。
        newly_trusted: Vec<DeviceId>,
    },
    /// 版本与作者完全一致，幂等忽略。
    Ignored,
    /// 本机版本更高，应把本机最新成员列表回推给发送方。
    LocalNewer { reply: PeerMessage },
}

/// 信任设备群成员状态机（含撤销墓碑与待审批暂存）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MembershipState {
    local_device: DeviceId,
    rev: u64,
    author_id: DeviceId,
    members: BTreeMap<[u8; 32], GroupMember>,
    pending_approval: BTreeMap<[u8; 32], GroupMember>,
}

impl MembershipState {
    pub fn new(local_device: DeviceId, display_name: impl Into<String>) -> Self {
        let mut members = BTreeMap::new();
        members.insert(
            local_device.0,
            GroupMember {
                device_id: local_device,
                display_name: display_name.into(),
                revoked: false,
                last_addrs: Vec::new(),
            },
        );
        Self { local_device, rev: 1, author_id: local_device, members, pending_approval: BTreeMap::new() }
    }

    pub const fn local_device(&self) -> DeviceId {
        self.local_device
    }

    pub const fn rev(&self) -> u64 {
        self.rev
    }

    pub const fn author_id(&self) -> DeviceId {
        self.author_id
    }

    /// 导出按 `DeviceId` 排序的完整成员记录（含撤销墓碑）。
    pub fn members(&self) -> Vec<GroupMember> {
        self.members.values().cloned().collect()
    }

    /// 所有当前受信任的远端成员（不含本机、不含撤销墓碑、不含待审批）。
    pub fn trusted_peers(&self) -> Vec<DeviceId> {
        self.members.values().filter(|m| !m.revoked && m.device_id != self.local_device).map(|m| m.device_id).collect()
    }

    /// 等待本机用户手工审批的群内新引入设备。
    pub fn pending_approvals(&self) -> Vec<GroupMember> {
        self.pending_approval.values().cloned().collect()
    }

    pub fn is_trusted(&self, device_id: &DeviceId) -> bool {
        self.members.get(&device_id.0).is_some_and(|m| !m.revoked)
    }

    pub fn is_revoked(&self, device_id: &DeviceId) -> bool {
        self.members.get(&device_id.0).is_some_and(|m| m.revoked)
    }

    pub fn is_pending_approval(&self, device_id: &DeviceId) -> bool {
        self.pending_approval.contains_key(&device_id.0)
    }

    pub fn member(&self, device_id: &DeviceId) -> Option<&GroupMember> {
        self.members.get(&device_id.0)
    }

    /// 启动时从持久化信任名单预加载成员，不递增版本号以免覆盖群内较新状态。
    pub fn seed_member(&mut self, member: GroupMember) {
        if member.device_id == self.local_device {
            return;
        }
        self.members.insert(member.device_id.0, member);
    }

    /// 构造当前的 `MembershipSync` 广播消息。
    pub fn sync_message(&self) -> PeerMessage {
        PeerMessage::MembershipSync { rev: self.rev, author_id: self.author_id, members: self.members() }
    }

    /// 本机通过 6 位配对码完成直接配对：清除旧墓碑/待审批、恢复本机活跃状态、递增版本并产出广播消息。
    pub fn pair_device(
        &mut self,
        device_id: DeviceId,
        display_name: impl Into<String>,
        last_addrs: Vec<String>,
    ) -> PeerMessage {
        if let Some(local) = self.members.get_mut(&self.local_device.0) {
            local.revoked = false;
        }
        self.pending_approval.remove(&device_id.0);
        self.members.insert(
            device_id.0,
            GroupMember { device_id, display_name: display_name.into(), revoked: false, last_addrs },
        );
        self.bump_local_rev();
        self.sync_message()
    }

    /// 人工同意一台待审批的群内新引入设备。
    pub fn approve_pending(&mut self, device_id: DeviceId) -> Option<PeerMessage> {
        let mut record = self.pending_approval.remove(&device_id.0)?;
        record.revoked = false;
        self.members.insert(device_id.0, record);
        self.bump_local_rev();
        Some(self.sync_message())
    }

    /// 人工拒绝一台待审批的群内新引入设备（将其从待审批移除，不加入信任列表）。
    pub fn reject_pending(&mut self, device_id: &DeviceId) -> bool {
        self.pending_approval.remove(&device_id.0).is_some()
    }

    /// 移除群内指定设备：写入 `revoked = true` 墓碑、递增版本并广播全群。
    pub fn remove_device(&mut self, device_id: DeviceId) -> Option<PeerMessage> {
        if device_id == self.local_device {
            return Some(self.self_leave());
        }
        self.pending_approval.remove(&device_id.0);
        let entry = self.members.get_mut(&device_id.0)?;
        entry.revoked = true;
        self.bump_local_rev();
        Some(self.sync_message())
    }

    /// 本机主动退出信任设备群：将本机置为撤销墓碑并产出通知群内其余成员的同步消息。
    pub fn self_leave(&mut self) -> PeerMessage {
        if let Some(local) = self.members.get_mut(&self.local_device.0) {
            local.revoked = true;
        }
        self.pending_approval.clear();
        self.bump_local_rev();
        self.sync_message()
    }

    /// 合并远端发来的 `MembershipSync`，按 `(rev, author_id)` 全序收敛。
    pub fn apply_sync(
        &mut self,
        rev: u64,
        author_id: DeviceId,
        remote_members: Vec<GroupMember>,
        allow_peer_introduced_join: bool,
    ) -> MembershipSyncOutcome {
        match (rev, author_id.0).cmp(&(self.rev, self.author_id.0)) {
            Ordering::Equal => return MembershipSyncOutcome::Ignored,
            Ordering::Less => return MembershipSyncOutcome::LocalNewer { reply: self.sync_message() },
            Ordering::Greater => {}
        }

        self.rev = rev;
        self.author_id = author_id;

        let mut newly_revoked = Vec::new();
        let mut newly_pending = Vec::new();
        let mut newly_trusted = Vec::new();

        for rm in &remote_members {
            if rm.device_id == self.local_device {
                if rm.revoked && !self.is_revoked(&self.local_device) {
                    if let Some(local) = self.members.get_mut(&self.local_device.0) {
                        local.revoked = true;
                    }
                    newly_revoked.push(self.local_device);
                }
                continue;
            }

            if rm.revoked {
                let was_trusted = self.is_trusted(&rm.device_id);
                self.pending_approval.remove(&rm.device_id.0);
                self.members.insert(rm.device_id.0, rm.clone());
                if was_trusted {
                    newly_revoked.push(rm.device_id);
                }
                continue;
            }

            if let Some(existing) = self.members.get_mut(&rm.device_id.0)
                && !existing.revoked
            {
                existing.display_name = rm.display_name.clone();
                merge_addrs(&mut existing.last_addrs, &rm.last_addrs);
                continue;
            }

            // 远端引入的新成员（或他人重新配对过的旧成员）。
            if allow_peer_introduced_join {
                self.pending_approval.remove(&rm.device_id.0);
                self.members.insert(rm.device_id.0, rm.clone());
                newly_trusted.push(rm.device_id);
            } else {
                let is_new_pending = !self.pending_approval.contains_key(&rm.device_id.0);
                self.pending_approval.insert(rm.device_id.0, rm.clone());
                if is_new_pending {
                    newly_pending.push(rm.clone());
                }
            }
        }

        let remote_ids: BTreeSet<[u8; 32]> = remote_members.iter().map(|m| m.device_id.0).collect();
        let all_remote_accepted =
            remote_members.iter().all(|rm| rm.revoked || self.members.contains_key(&rm.device_id.0));
        let has_local_only_member = !self.is_revoked(&self.local_device)
            && all_remote_accepted
            && self.members.values().any(|m| !m.revoked && !remote_ids.contains(&m.device_id.0));

        if has_local_only_member {
            self.bump_local_rev();
            let merged = self.sync_message();
            return MembershipSyncOutcome::Accepted {
                forward: merged.clone(),
                reply: Some(merged),
                newly_revoked,
                newly_pending,
                newly_trusted,
            };
        }

        MembershipSyncOutcome::Accepted {
            forward: PeerMessage::MembershipSync { rev, author_id, members: remote_members },
            reply: None,
            newly_revoked,
            newly_pending,
            newly_trusted,
        }
    }

    fn bump_local_rev(&mut self) {
        self.rev = self.rev.saturating_add(1);
        self.author_id = self.local_device;
    }
}

fn merge_addrs(dst: &mut Vec<String>, src: &[String]) {
    for addr in src {
        if !dst.contains(addr) {
            dst.push(addr.clone());
        }
    }
}
