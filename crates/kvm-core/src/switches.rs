//! 本机独立功能开关（严格对齐规格与 ADR-0001 / ADR-0003）。
//!
//! 权限不靠中心角色，而由每台设备的 5 个独立本机开关决定。

use serde::{Deserialize, Serialize};

/// 每台设备的 5 项独立本机功能开关。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSwitches {
    /// 允许新设备发现与配对（默认开；关闭后不对外广播、拒绝陌生配对，但老设备照常重连）。
    pub allow_discovery_and_pairing: bool,
    /// 暂停本机共享（默认关；开启后立即切断一切入站与出站键鼠/剪贴板共享）。
    pub pause_local_sharing: bool,
    /// 允许接收键鼠控制（默认开；关闭后拒绝入站控制并释放现有入站租约）。
    pub allow_incoming_control: bool,
    /// 允许同步文本剪贴板（默认开；关闭后既不广播也不拉取/写入剪贴板）。
    pub allow_clipboard_sync: bool,
    /// 允许群内其他设备引入新设备（默认开；关闭后他人拉入的新设备进入待审批列表）。
    pub allow_peer_introduced_join: bool,
}

impl Default for LocalSwitches {
    fn default() -> Self {
        Self {
            allow_discovery_and_pairing: true,
            pause_local_sharing: false,
            allow_incoming_control: true,
            allow_clipboard_sync: true,
            allow_peer_introduced_join: true,
        }
    }
}

impl LocalSwitches {
    /// 是否允许广播发现与陌生设备配对。
    pub const fn can_discover_or_pair(&self) -> bool {
        self.allow_discovery_and_pairing
    }

    /// 是否允许本机作为控制方向远端设备输出键鼠操作。
    pub const fn can_share_outbound(&self) -> bool {
        !self.pause_local_sharing
    }

    /// 是否允许本机作为被控端接收远端键鼠控制。
    pub const fn can_accept_incoming_control(&self) -> bool {
        !self.pause_local_sharing && self.allow_incoming_control
    }

    /// 是否允许发送或接收文本剪贴板同步。
    pub const fn can_sync_clipboard(&self) -> bool {
        !self.pause_local_sharing && self.allow_clipboard_sync
    }

    /// 群内其他设备引入新成员时是否自动信任（否则需本机人工审批）。
    pub const fn auto_trust_peer_introduced(&self) -> bool {
        self.allow_peer_introduced_join
    }
}
