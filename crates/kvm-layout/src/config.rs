//! 排布几何的可配置阈值（逻辑像素）。

/// 几何判定阈值。默认值沿用原型语义并按逻辑像素配置，测试可按需覆盖。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutConfig {
    /// 共享边最小重合长度；角碰或短于该值不生成共享边。
    pub min_overlap: i32,
    /// 拖拽时的磁吸贴边距离。
    pub snap_distance: i32,
    /// 边角对齐的轻微吸附上限。
    pub corner_snap_limit: i32,
    /// 跨过共享边后向目标屏幕内部的偏移（实际使用时至少 1 像素）。
    pub inward_offset: i32,
    /// 外轮廓相切判定允许的间隙容差。
    pub touch_eps: i32,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self { min_overlap: 24, snap_distance: 18, corner_snap_limit: 12, inward_offset: 2, touch_eps: 0 }
    }
}

impl LayoutConfig {
    /// 实际生效的向屏内偏移，保证至少 1 个逻辑像素以防回弹。
    pub const fn effective_inward_offset(&self) -> i32 {
        if self.inward_offset < 1 { 1 } else { self.inward_offset }
    }
}
