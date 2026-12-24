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
