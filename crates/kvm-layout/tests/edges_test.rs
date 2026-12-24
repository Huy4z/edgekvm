mod common;

use common::*;
use kvm_layout::{Axis, compute_shared_edges, outer_contour_segments, outer_contour_segments_at};
use kvm_proto::{EdgeSide, ScreenId, ScreenKind};

fn inverted_t() -> kvm_layout::DisplayGroup {
    group(
        1,
        vec![
            screen_typed("top", 74, 0, 108, 120, 1500, ScreenKind::External),
            screen_typed("bottom", 0, 120, 256, 144, 1500, ScreenKind::Internal),
        ],
    )
}

#[test]
fn inner_seams_never_emit_shared_edges() {
    // One device with two screens touching along a seam.
    let g = group(1, vec![screen("left", 0, 0, 100, 100), screen("right", 100, 0, 100, 100)]);
    let edges = compute_shared_edges(&[placed(&g, 0, 0)], &cfg());
    assert!(edges.is_empty(), "internal seam must never produce a shared edge: {edges:?}");
}

#[test]
fn inverted_t_recess_docks_neighbor_with_multiple_shared_edges() {
    let a = inverted_t();
    // B fits into the left recess of the inverted-T: width 74 above the bottom screen.
    let b = group(2, vec![screen("dock", 0, 0, 74, 120)]);
    let edges = compute_shared_edges(&[placed(&a, 0, 0), placed(&b, 0, 0)], &cfg());
    assert_eq!(edges.len(), 2, "expected two shared edges along the recess, got {edges:?}");

    let v = edges.iter().find(|e| e.axis == Axis::Vertical).expect("vertical recess edge");
    assert_eq!(v.length, 120);
    assert_eq!(v.pos, 74);
    assert_eq!(side_between(v, dev(2)), EdgeSide::Right);
    assert_eq!(side_between(v, dev(1)), EdgeSide::Left);

    let h = edges.iter().find(|e| e.axis == Axis::Horizontal).expect("horizontal recess floor edge");
    assert_eq!(h.length, 74);
    assert_eq!(h.pos, 120);
    assert_eq!(side_between(h, dev(2)), EdgeSide::Bottom);
    assert_eq!(side_between(h, dev(1)), EdgeSide::Top);
}

#[test]
fn outer_contour_excludes_internal_seams_and_exposes_recess() {
    let a = inverted_t();
    let segments = outer_contour_segments(&a);

    // Top portrait's bottom side is entirely an internal seam.
    assert!(!segments.iter().any(|s| s.screen_id == ScreenId::from("top") && s.side == EdgeSide::Bottom));

    // Bottom screen's top side is exposed only on the two recess floors.
    let mut top_side: Vec<(i32, i32)> = segments
        .iter()
        .filter(|s| s.screen_id == ScreenId::from("bottom") && s.side == EdgeSide::Top)
        .map(|s| (s.x1, s.x2))
        .collect();
    top_side.sort();
    assert_eq!(top_side, vec![(0, 74), (182, 256)]);
    assert!(segments.iter().all(|s| s.length > 0));
    assert!(
        segments
            .iter()
            .all(|s| !(s.side == EdgeSide::Top && s.screen_id == ScreenId::from("bottom") && s.x1 < 74 && s.x2 > 74))
    );
}

#[test]
fn l_shape_outer_contour_has_no_seam_segments() {
    // L shape: top arm 200x100, left leg 100x200 below it.
    let g = group(1, vec![screen("arm", 0, 0, 200, 100), screen("leg", 0, 100, 100, 200)]);
    let segments = outer_contour_segments_at(&g, 10, 20);
    // Internal seam: arm bottom x 0..100 is occluded; arm bottom exposes 100..200.
    let arm_bottom: Vec<_> =
        segments.iter().filter(|s| s.screen_id == ScreenId::from("arm") && s.side == EdgeSide::Bottom).collect();
    assert_eq!(arm_bottom.len(), 1);
    assert_eq!((arm_bottom[0].x1, arm_bottom[0].x2, arm_bottom[0].y1), (110, 210, 120));
    // Leg top side is completely covered by the arm.
    assert!(!segments.iter().any(|s| s.screen_id == ScreenId::from("leg") && s.side == EdgeSide::Top));
    // Leg right side x = 100 is fully exposed (the notch wall).
    let leg_right: Vec<_> =
        segments.iter().filter(|s| s.screen_id == ScreenId::from("leg") && s.side == EdgeSide::Right).collect();
    assert_eq!(leg_right.len(), 1);
    assert_eq!((leg_right[0].y1, leg_right[0].y2, leg_right[0].x1), (120, 320, 110));
}

#[test]
fn corner_touch_and_sub_threshold_overlap_emit_no_edge() {
    let a = group(1, vec![screen("a", 0, 0, 100, 100)]);

    let corner = group(2, vec![screen("b", 100, 100, 100, 100)]);
    assert!(compute_shared_edges(&[placed(&a, 0, 0), placed(&corner, 0, 0)], &cfg()).is_empty());

    let short = group(3, vec![screen("c", 100, 90, 100, 100)]);
    assert!(compute_shared_edges(&[placed(&a, 0, 0), placed(&short, 0, 0)], &cfg()).is_empty());

    let mut small = cfg();
    small.min_overlap = 10;
    let edges = compute_shared_edges(&[placed(&a, 0, 0), placed(&short, 0, 0)], &small);
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].length, 10);
}

#[test]
fn touch_eps_controls_gap_tolerance() {
    let a = group(1, vec![screen("a", 0, 0, 100, 100)]);
    let b = group(2, vec![screen("b", 102, 0, 100, 100)]);

    assert!(compute_shared_edges(&[placed(&a, 0, 0), placed(&b, 0, 0)], &cfg()).is_empty());

    let mut tolerant = cfg();
    tolerant.touch_eps = 2;
    let edges = compute_shared_edges(&[placed(&a, 0, 0), placed(&b, 0, 0)], &tolerant);
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].length, 100);
}

#[test]
fn offline_devices_contribute_no_active_shared_edges() {
    let a = group(1, vec![screen("a", 0, 0, 100, 100)]);
    let b = group_online(2, false, vec![screen("b", 100, 0, 100, 100)]);
    assert!(compute_shared_edges(&[placed(&a, 0, 0), placed(&b, 0, 0)], &cfg()).is_empty());

    let mut online_b = b.clone();
    online_b.online = true;
    let edges = compute_shared_edges(&[placed(&a, 0, 0), placed(&online_b, 0, 0)], &cfg());
    assert_eq!(edges.len(), 1);
    assert_eq!(edge_between(&edges, dev(1), dev(2)).unwrap().length, 100);
}

#[test]
fn overlapping_groups_do_not_fabricate_shared_edges() {
    let a = group(1, vec![screen("a", 0, 0, 100, 100)]);
    let b = group(2, vec![screen("b", 99, 0, 100, 100)]);
    // 1px overlap is not contact.
    assert!(compute_shared_edges(&[placed(&a, 0, 0), placed(&b, 0, 0)], &cfg()).is_empty());
}

#[test]
fn edge_orientation_is_canonical_regardless_of_group_order() {
    let a = group(1, vec![screen("a", 0, 0, 100, 100)]);
    let b = group(2, vec![screen("b", 100, 0, 100, 100)]);
    let e1 = compute_shared_edges(&[placed(&a, 0, 0), placed(&b, 0, 0)], &cfg());
    let e2 = compute_shared_edges(&[placed(&b, 0, 0), placed(&a, 0, 0)], &cfg());
    assert_eq!(e1, e2);
    assert_eq!(e1[0].a.device_id, dev(1));
    assert_eq!(e1[0].b.device_id, dev(2));
    assert_eq!(e1[0].a.side, EdgeSide::Right);
    assert_eq!(e1[0].b.side, EdgeSide::Left);
}

#[test]
fn contiguous_seam_regions_do_not_merge_into_single_device_edge() {
    // Two screens of device A stacked vertically; device B touches both from the right.
    let a = group(1, vec![screen("top", 0, 0, 100, 100), screen("bot", 0, 100, 100, 100)]);
    let b = group(2, vec![screen("tall", 100, 0, 100, 200)]);
    let edges = compute_shared_edges(&[placed(&a, 0, 0), placed(&b, 0, 0)], &cfg());
    // B is a distinct device, so it can have one edge per own screen; still no edge
    // between A's own top and bottom screens.
    assert_eq!(edges.len(), 2);
    assert!(edges.iter().all(|e| e.a.device_id != e.b.device_id));
    assert!(edges.iter().any(|e| e.a.screen_id == ScreenId::from("top")));
    assert!(edges.iter().any(|e| e.a.screen_id == ScreenId::from("bot")));
}
