//! 四个正交平台能力接口与共享数据类型。
//!
//! 旧版单一布尔抓取接口已彻底移除：鼠标与键盘各自拥有独立抓取掩码，
//! 本机屏组读取、共享边捕获、键鼠注入与纯文本剪贴板互不耦合。

use std::future::Future;
use std::sync::Arc;

use kvm_event::InputEvent;
use kvm_layout::{ContourSegment, DisplayGroup};
use kvm_proto::{EdgeSide, ScreenId};

use crate::PlatformError;

/// 抓取掩码：鼠标与键盘分别表示是否由 EdgeKVM 独占捕获。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct GrabMask {
    pub pointer: bool,
    pub keyboard: bool,
}

impl GrabMask {
    pub const NONE: Self = Self { pointer: false, keyboard: false };
    pub const POINTER: Self = Self { pointer: true, keyboard: false };
    pub const KEYBOARD: Self = Self { pointer: false, keyboard: true };
    pub const BOTH: Self = Self { pointer: true, keyboard: true };

    /// 是否抓取了任一通道。
    pub const fn is_any(self) -> bool {
        self.pointer || self.keyboard
    }
}

/// 平台捕获层自报能力，便于上层识别不同平台后端的限制。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CaptureCapabilities {
    /// 是否支持鼠标与键盘分别开启/关闭抓取。
    pub independent_pointer_keyboard_grab: bool,
    /// 是否支持向操作系统注册外轮廓共享边触发区并收到共享边跨越事件。
    pub edge_portal_capture: bool,
}

impl CaptureCapabilities {
    /// Wayland/Windows 等完整实现的目标能力。
    pub const FULL: Self = Self { independent_pointer_keyboard_grab: true, edge_portal_capture: true };
}

/// 注册给操作系统的外轮廓共享边线段。
///
/// 坐标沿用平台层原生坐标系（见 ADR-0002），同一设备内部屏幕接缝永不注册共享边。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgePortalSegment {
    /// 对应 `kvm-layout` 共享边标识（`SharedEdge::id`）。
    pub edge_id: String,
    pub screen_id: ScreenId,
    pub side: EdgeSide,
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
}

impl EdgePortalSegment {
    /// 从 `kvm-layout` 外轮廓线段构造共享边注册段，并附带对应共享边标识。
    pub fn from_contour(edge_id: impl Into<String>, segment: &ContourSegment) -> Self {
        Self {
            edge_id: edge_id.into(),
            screen_id: segment.screen_id.clone(),
            side: segment.side,
            x1: segment.x1,
            y1: segment.y1,
            x2: segment.x2,
            y2: segment.y2,
        }
    }
}

/// 捕获层产出的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureEvent {
    /// 规范化键鼠输入事件。
    Input(InputEvent),
    /// 鼠标跨过共享边；`edge` 为本地屏幕朝外的边侧。
    EdgeCrossed { edge_id: String, screen_id: ScreenId, edge: EdgeSide, norm_pos_milli: u16 },
    /// 不可关闭的底层逃生热键 `左Ctrl + 左Alt + 退格键`。
    EscapeHotkeyTriggered,
    /// 本机物理键鼠活动（用于被控端收回控制权）。
    LocalActivity,
    /// 捕获会话重置/外设热插拔/会话停用：上层必须立即全量释放已注入按键与按钮。
    SessionReset,
}

/// 纯文本剪贴板变化通知。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardChange {
    pub text: String,
    pub sequence: u64,
}

/// 接口 1：读取本机 **设备显示组（本机屏组）** 并订阅拔插/缩放/旋转变化。
pub trait DisplayGroupProvider: Send {
    /// 读取当前本机屏组快照。
    fn current_display_group(&self) -> impl Future<Output = Result<DisplayGroup, PlatformError>> + Send;

    /// 等待下一次本机屏组变化（热插拔、DPI 缩放或旋转）。
    fn next_change(&mut self) -> impl Future<Output = Result<DisplayGroup, PlatformError>> + Send;
}

/// 接口 2：**共享边**捕获与独立的鼠标/键盘抓取掩码。
pub trait EdgeInputCapture: Send {
    /// 等待下一个捕获事件；实现必须可在 `tokio::select!` 中安全取消。
    fn next_event(&mut self) -> impl Future<Output = Result<CaptureEvent, PlatformError>> + Send;

    /// 分别设置鼠标与键盘的独占抓取掩码。
    fn set_grab_mask(&mut self, mask: GrabMask) -> Result<(), PlatformError>;

    /// 注册/更新当前设备外轮廓上的共享边线段。
    fn update_edge_portals(&mut self, segments: &[EdgePortalSegment]) -> Result<(), PlatformError>;

    /// 把光标归还到本机指定屏幕，并带向屏内偏移避免立刻回弹。
    fn release_to_local(&mut self, screen_id: &ScreenId, x: i32, y: i32) -> Result<(), PlatformError>;

    /// 上报当前后端支持的捕获能力。
    fn capabilities(&self) -> CaptureCapabilities;

    /// 上层处理完 `EscapeHotkeyTriggered` 并完成抓取释放/归还后调用：复位后端逃生状态，
    /// 允许后续 `set_grab_mask` 重新生效（只有 `evdev` 兜底后端需要显式复位，其余为空实现）。
    fn reset_after_escape(&mut self) {}
}

/// 接口 3：键鼠注入、跨屏绝对入口落点与全量松键释放。
pub trait InputInjector: Send {
    /// 注入一个规范化输入事件。
    fn inject(&mut self, event: InputEvent) -> Result<(), PlatformError>;

    /// 把指针放到指定屏幕的逻辑坐标（跨共享边进入目标屏幕时的绝对入口）。
    fn warp_pointer(&mut self, screen_id: &ScreenId, logical_x: i32, logical_y: i32) -> Result<(), PlatformError>;

    /// 释放本注入器已按下的全部按键与鼠标按钮（应急/断线兜底）。
    fn release_all(&mut self) -> Result<(), PlatformError>;
}

/// 接口 4：UTF-8 纯文本剪贴板读写与监听。
pub trait TextClipboard: Send {
    /// 读取当前纯文本内容；剪贴板为空或仅含非文本时返回 `None`。
    fn read_text(&self) -> impl Future<Output = Result<Option<String>, PlatformError>> + Send;

    /// 写入纯文本，并在内部记录本机写入标记以支持防回环。
    fn write_text(&mut self, text: &str) -> impl Future<Output = Result<(), PlatformError>> + Send;

    /// 等待下一次外部（非本机写入）剪贴板变化。
    fn next_change(&mut self) -> impl Future<Output = Result<ClipboardChange, PlatformError>> + Send;

    /// 运行时同步文本剪贴板字节上限（供后台引擎在启动加载配置或用户调整上限时调用）。
    fn set_max_bytes(&mut self, _max_bytes: usize) {}

    /// 可选的无阻塞共享上限更新器：返回后允许后台引擎热路径在不等待慢写入的情况下立即同步上限。
    fn max_bytes_updater(&self) -> Option<Arc<dyn Fn(usize) + Send + Sync>> {
        None
    }

    /// 优雅关闭剪贴板后端并等待后台线程在有界超时内退出（避免在 Tokio 工作线程上阻塞 `join`）。
    fn shutdown(&mut self) -> impl Future<Output = Result<(), PlatformError>> + Send {
        async { Ok(()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvm_layout::Axis;

    #[test]
    fn grab_mask_exposes_independent_modality_helpers() {
        assert!(!GrabMask::NONE.is_any());
        assert!(GrabMask::POINTER.is_any());
        assert!(GrabMask::KEYBOARD.is_any());
        assert!(GrabMask::BOTH.is_any());
        assert_eq!(GrabMask::POINTER, GrabMask { pointer: true, keyboard: false });
        assert_eq!(GrabMask::KEYBOARD, GrabMask { pointer: false, keyboard: true });
        assert_eq!(GrabMask::NONE, GrabMask { pointer: false, keyboard: false });
        assert_eq!(GrabMask::BOTH, GrabMask { pointer: true, keyboard: true });
    }

    #[test]
    fn edge_portal_segment_converts_from_layout_outer_contour() {
        let segment = ContourSegment {
            screen_id: ScreenId::from("top"),
            side: EdgeSide::Bottom,
            axis: Axis::Horizontal,
            x1: 74,
            y1: 120,
            x2: 182,
            y2: 120,
            length: 108,
        };
        let portal = EdgePortalSegment::from_contour("edge-42", &segment);
        assert_eq!(portal.edge_id, "edge-42");
        assert_eq!(portal.screen_id, ScreenId::from("top"));
        assert_eq!(portal.side, EdgeSide::Bottom);
        assert_eq!((portal.x1, portal.y1, portal.x2, portal.y2), (74, 120, 182, 120));
    }
}
