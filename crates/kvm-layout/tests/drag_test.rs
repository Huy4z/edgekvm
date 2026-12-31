mod common;

use common::*;
use kvm_layout::{LayoutError, SnapKind, Workspace};
use kvm_proto::ScreenKind;

fn new_ws() -> Workspace {
    Workspace::with_config(1, dev(0), cfg())
}

#[test]
fn drag_moves_whole_rigid_group_and_snaps_to_edge() {
    let mut ws = new_ws();
    let a = group(1, vec![screen("a", 0, 0, 200, 200)]);
    let b = group(2, vec![screen("b1", 20, 10, 80, 60), screen("b2", 20, 70, 80, 60)]);
    ws.add_device(a, 0, 0).unwrap();
    ws.add_device(b, 300, 0).unwrap();

    let res = ws.drag_device(&dev(2), 190, 0).unwrap();
    assert_eq!((res.x, res.y), (180, 0));
    assert_eq!(res.snapped, Some(SnapKind::Edge));
    assert!(!res.rejected);
    assert!(!res.detached);
    assert_eq!(res.shared_edges.len(), 2);
    assert_eq!(ws.placement_xy(&dev(2)), Some((180, 0)));
    assert_eq!(ws.shared_edges().len(), 2);

    // Rigid body: local screen offsets never change.
    let g = ws.group(&dev(2)).unwrap();
    assert_eq!((g.screens[0].x, g.screens[0].y), (20, 10));
    assert_eq!((g.screens[1].x, g.screens[1].y), (20, 70));
    assert!(ws.validate().is_ok());
}

#[test]
fn edge_snap_docks_into_inverted_t_recess_without_air_wall() {
    let mut ws = new_ws();
    let a = group(
        1,
        vec![
            screen_typed("top", 74, 0, 108, 120, 1500, ScreenKind::External),
            screen_typed("bottom", 0, 120, 256, 144, 1500, ScreenKind::Internal),
        ],
    );
    let b = group(2, vec![screen("dock", 0, 0, 74, 120)]);
    ws.add_device(a, 0, 0).unwrap();
    ws.add_device(b, 400, 400).unwrap();

    // Proposed position slightly overlaps both recess walls; combined snap fits exactly.
    let res = ws.drag_device(&dev(2), 3, 3).unwrap();
    assert_eq!((res.x, res.y), (0, 0));
    assert_eq!(res.snapped, Some(SnapKind::Edge));
    assert!(!res.rejected);
    assert_eq!(res.shared_edges.len(), 2);
    assert!(res.overlap_attempted);
    assert!(ws.validate().is_ok());
}

#[test]
fn corner_snap_aligns_corners_but_keeps_group_detached() {
    let mut ws = new_ws();
    let a = group(1, vec![screen("a", 0, 0, 200, 100)]);
    let b = group(2, vec![screen("b", 0, 0, 100, 80)]);
    ws.add_device(a, 0, 0).unwrap();
    ws.add_device(b, 500, 500).unwrap();

    let res = ws.drag_device(&dev(2), 197, 103).unwrap();
    assert_eq!((res.x, res.y), (200, 100));
    assert_eq!(res.snapped, Some(SnapKind::Corner));
    assert!(res.shared_edges.is_empty());
    assert!(res.detached, "corner-only alignment must report 0 shared edges");
    assert!(ws.validate().is_ok());
}

#[test]
fn proposed_overlap_is_pushed_to_nearest_non_overlapping_position() {
    let mut ws = new_ws();
    let a = group(1, vec![screen("a", 0, 0, 200, 100)]);
    let b = group(2, vec![screen("b", 0, 0, 100, 100)]);
    ws.add_device(a, 0, 0).unwrap();
    ws.add_device(b, 500, 500).unwrap();

    let res = ws.drag_device(&dev(2), 50, 10).unwrap();
    assert!(!res.rejected);
    assert!(res.resolved);
    assert!(!res.shared_edges.is_empty());
    assert!(ws.validate().is_ok());
    // Pushed flush against one of A's sides, no positive overlap.
    let (x, y) = (res.x, res.y);
    let br = kvm_layout::Rect::new(x, y, 100, 100);
    let ar = kvm_layout::Rect::new(0, 0, 200, 100);
    assert!(!ar.overlaps(&br));
    assert_eq!((res.x, res.y), (50, 100));
}

#[test]
fn offline_placeholder_blocks_drag_but_contributes_no_shared_edge() {
    let mut ws = new_ws();
    let a = group(1, vec![screen("a", 0, 0, 100, 100)]);
    let b = group_online(2, false, vec![screen("b", 0, 0, 100, 100)]);
    ws.add_device(a, 0, 0).unwrap();
    ws.add_device(b, 100, 0).unwrap();
    assert!(ws.shared_edges().is_empty());

    let res = ws.drag_device(&dev(1), 90, 0).unwrap();
    assert!(!res.rejected);
    assert!(res.detached, "only active online edges count");
    assert!(ws.shared_edges().is_empty());
    assert!(ws.validate().is_ok());
    // Offline placeholder stays put at exact same coordinates.
    assert_eq!(ws.placement_xy(&dev(2)), Some((100, 0)));
    let ar = kvm_layout::Rect::new(res.x, res.y, 100, 100);
    let br = kvm_layout::Rect::new(100, 0, 100, 100);
    assert!(!ar.overlaps(&br));

    let err = ws.drag_device(&dev(2), 0, 0).unwrap_err();
    assert_eq!(err, LayoutError::OfflineDevice(dev(2)));
}

#[test]
fn dragging_away_into_empty_space_yields_zero_shared_edges() {
    let mut ws = new_ws();
    let a = group(1, vec![screen("a", 0, 0, 100, 100)]);
    let b = group(2, vec![screen("b", 0, 0, 100, 100)]);
    ws.add_device(a, 0, 0).unwrap();
    ws.add_device(b, 100, 0).unwrap();
    assert_eq!(ws.shared_edges().len(), 1);

    let res = ws.drag_device(&dev(2), 500, 500).unwrap();
    assert_eq!((res.x, res.y), (500, 500));
    assert!(res.detached);
    assert!(res.shared_edges.is_empty());
    assert!(ws.shared_edges().is_empty());
    assert!(ws.validate().is_ok());
}

#[test]
fn unknown_device_drag_is_an_error() {
    let mut ws = new_ws();
    let err = ws.drag_device(&dev(9), 0, 0).unwrap_err();
    assert_eq!(err, LayoutError::UnknownDevice(dev(9)));
}

#[test]
fn random_drag_sequence_never_violates_strict_anti_overlap() {
    let mut ws = new_ws();
    let a = group(
        1,
        vec![
            screen_typed("top", 74, 0, 108, 120, 1500, ScreenKind::External),
            screen_typed("bottom", 0, 120, 256, 144, 1500, ScreenKind::Internal),
        ],
    );
    let b = group(2, vec![screen("b", 0, 0, 120, 90)]);
    let c = group_online(3, false, vec![screen("c", 0, 0, 80, 80)]);
    ws.add_device(a, 0, 0).unwrap();
    ws.add_device(b, 300, 0).unwrap();
    ws.add_device(c, -150, 200).unwrap();

    let mut state: u64 = 0x1234_5678_9ABC_DEF0;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let offline_before = ws.placement_xy(&dev(3)).unwrap();
    for _ in 0..120 {
        let target_id = if next().is_multiple_of(2) { dev(1) } else { dev(2) };
        let tx = (next() % 500) as i32 - 150;
        let ty = (next() % 450) as i32 - 100;
        let res = ws.drag_device(&target_id, tx, ty).unwrap();
        assert!(!res.rejected, "resolution should always find a legal position");
        ws.validate().expect("no overlaps after any drag");
        assert_eq!(ws.placement_xy(&dev(3)), Some(offline_before), "offline placeholder must not move");
    }
    let edges = ws.shared_edges();
    assert!(edges.iter().all(|e| !e.involves(&dev(3))));
}

#[test]
fn equal_distance_candidates_are_independent_of_device_insertion_order() {
    // 100 宽的移动屏幕目标 x=110，左右两块 100 宽在线屏幕在 x=0 与 x=220（等距候选 100/120）。
    // 结果必须只由几何决定，不随设备插入顺序漂移。
    let a = group(1, vec![screen("a", 0, 0, 100, 100)]);
    let b = group(2, vec![screen("b", 0, 0, 100, 100)]);
    let m = group(3, vec![screen("m", 0, 0, 100, 100)]);

    let mut ws_ab = new_ws();
    ws_ab.add_device(a.clone(), 0, 0).unwrap();
    ws_ab.add_device(b.clone(), 220, 0).unwrap();
    ws_ab.add_device(m.clone(), 110, 0).unwrap();
    let res_ab = ws_ab.drag_device(&dev(3), 110, 0).unwrap();

    let mut ws_ba = new_ws();
    ws_ba.add_device(m.clone(), 110, 0).unwrap();
    ws_ba.add_device(b.clone(), 220, 0).unwrap();
    ws_ba.add_device(a.clone(), 0, 0).unwrap();
    let res_ba = ws_ba.drag_device(&dev(3), 110, 0).unwrap();

    assert_eq!((res_ab.x, res_ab.y), (100, 0), "order A,B -> deterministic x=100");
    assert_eq!((res_ba.x, res_ba.y), (res_ab.x, res_ab.y), "reversed insertion order must agree");
    assert_eq!(res_ab.snapped, res_ba.snapped);
    assert_eq!(res_ab.shared_edge_count, res_ba.shared_edge_count);
    assert!(ws_ab.validate().is_ok() && ws_ba.validate().is_ok());
}

#[test]
fn offline_placeholder_blocks_closest_candidate_and_next_candidate_wins() {
    // A 在 (0,0)..(100,100) 给候选 y=100（dx 0, dy 5），B 在 (60,210)..(160,310) 给候选 y=110（dy 15）。
    // 离线占位 (70,100)..(170,110) 只挡住最近候选 (70,100)；下一候选 (70,110) 合法并被选中。
    let mut ws = new_ws();
    ws.add_device(group(1, vec![screen("a", 0, 0, 100, 100)]), 0, 0).unwrap();
    ws.add_device(group(2, vec![screen("b", 0, 0, 100, 100)]), 60, 210).unwrap();
    ws.add_device(group_online(4, false, vec![screen("off", 0, 0, 100, 10)]), 70, 100).unwrap();
    let m = group(3, vec![screen("m", 0, 0, 100, 100)]);
    ws.add_device(m, 400, 400).unwrap();

    let res = ws.drag_device(&dev(3), 70, 95).unwrap();
    assert_eq!((res.x, res.y), (70, 110));
    assert_eq!(res.snapped, Some(SnapKind::Edge));
    assert!(!res.resolved && !res.rejected);
    assert_eq!(res.shared_edges.len(), 1);
    assert!(ws.validate().is_ok());
}

#[test]
fn drag_with_unrelated_shared_edge_reports_moving_edges_separately() {
    // A-B 先形成一条共享边；C 被拖到远处后，工作区仍有 1 条共享边，但 C 自身 0 条（悬空）。
    let mut ws = new_ws();
    ws.add_device(group(1, vec![screen("a", 0, 0, 100, 100)]), 0, 0).unwrap();
    ws.add_device(group(2, vec![screen("b", 0, 0, 100, 100)]), 100, 0).unwrap();
    ws.add_device(group(3, vec![screen("m", 0, 0, 100, 100)]), 500, 500).unwrap();
    assert_eq!(ws.shared_edges().len(), 1);

    let res = ws.drag_device(&dev(3), 400, 400).unwrap();
    assert_eq!((res.x, res.y), (400, 400));
    assert!(res.detached);
    assert!(res.shared_edges.is_empty(), "moving device edges must exclude unrelated A-B edge");
    assert_eq!(res.shared_edge_count, 0);
    assert_eq!(res.total_shared_edge_count, 1, "workspace still has the unrelated A-B edge");
    assert_eq!(ws.shared_edges().len(), 1);
    assert!(ws.validate().is_ok());
}
