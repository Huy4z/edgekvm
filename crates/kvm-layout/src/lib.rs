//! 本机屏组与全局排布的纯逻辑几何（零 IO）。
//!
//! 这一层只处理逻辑视觉矩形、设备内多屏刚体、共享边计算、拖拽防重叠、
//! 跨边换算与拔插记忆；不读系统接口、不碰网络，也不启动后台任务。

#![forbid(unsafe_code)]

pub mod config;
pub mod crossing;
pub mod display_group;
pub mod drag;
pub mod edges;
pub mod error;
pub mod hotplug;
pub mod overlap;
pub mod types;
pub mod workspace;

pub use config::LayoutConfig;
pub use crossing::{
    CrossingError, CrossingPoint, EdgeCrossing, cross_edge, device_local_to_world, norm_pos_to_t,
    screen_local_to_world, t_to_norm_pos, world_to_device_local, world_to_screen_local,
};
pub use display_group::{DisplayGroup, Rect, Screen, ScreenDef, WorldScreen};
pub use drag::{SnapGuide, SnapKind, SnapResult, snap_and_resolve};
pub use edges::{
    Axis, ContourSegment, EdgeEndpoint, EdgePortal, PlacedGroup, SharedEdge, compute_shared_edges,
    outer_contour_segments, outer_contour_segments_at,
};
pub use error::LayoutError;
pub use hotplug::{HotplugResult, OnlineResult};
pub use overlap::{OverlapResolution, resolve_overlap_position};
pub use types::{EdgeSide, ScreenId, ScreenKind};
pub use workspace::{GroupPlacement, Workspace, WorkspaceLayout};

#[cfg(test)]
mod tests {
    use kvm_event::DeviceId;

    use super::*;

    #[test]
    fn workspace_layout_tracks_revision_and_author() {
        let layout = WorkspaceLayout::new(4, DeviceId([1; 32]));
        assert_eq!(layout.rev, 4);
        assert!(layout.placements.is_empty());
    }
}
