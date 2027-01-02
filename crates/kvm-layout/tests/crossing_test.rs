mod common;

use common::*;
use kvm_layout::{
    Axis, CrossingError, CrossingPoint, compute_shared_edges, cross_edge, device_local_to_world, norm_pos_to_t,
    screen_local_to_world, t_to_norm_pos, world_to_device_local, world_to_screen_local,
};
use kvm_proto::{EdgeSide, ScreenKind};

#[test]
fn vertical_edge_maps_proportionally_with_inward_offset_both_ways() {
    let a = group(1, vec![screen("a", 0, 0, 100, 100)]);
    let b = group(2, vec![screen("b", 0, 0, 200, 200)]);
    let groups = [placed(&a, 0, 0), placed(&b, 100, 50)];
    let edges = compute_shared_edges(&groups, &cfg());
    assert_eq!(edges.len(), 1);
    let edge = &edges[0];
    assert_eq!(edge.axis, Axis::Vertical);
    assert_eq!((edge.pos, edge.length), (100, 50));

    let forward = cross_edge(edge, &dev(1), CrossingPoint::Normalized(0.25), &groups, &cfg()).unwrap();
    assert_eq!(forward.from.device_id, dev(1));
    assert_eq!(forward.from.side, EdgeSide::Right);
    assert_eq!(forward.to.device_id, dev(2));
    assert_eq!(forward.to.screen_id.as_str(), "b");
    assert_eq!(forward.to.side, EdgeSide::Left);
    assert!((forward.t - 0.25).abs() < 1e-6);
    assert_eq!(forward.norm_pos_milli, 250);
    assert_eq!((forward.target_local_x, forward.target_local_y), (2, 50));
    assert_eq!((forward.target_device_x, forward.target_device_y), (2, 50));
    assert_eq!((forward.target_world_x, forward.target_world_y), (102, 100));

    // Reverse crossing enters the left screen from its right side.
    let reverse = cross_edge(edge, &dev(2), CrossingPoint::Normalized(0.5), &groups, &cfg()).unwrap();
    assert_eq!(reverse.to.device_id, dev(1));
    assert_eq!(reverse.to.side, EdgeSide::Right);
    assert_eq!((reverse.target_local_x, reverse.target_local_y), (98, 50));
    assert_eq!((reverse.target_world_x, reverse.target_world_y), (98, 50));
}

#[test]
fn crossing_at_world_point_maps_overlap_ratio_not_absolute_world_y() {
    let a = group(1, vec![screen("a", 0, 0, 100, 100)]);
    let b = group(2, vec![screen("b", 0, 0, 200, 300)]);
    let groups = [placed(&a, 0, 0), placed(&b, 100, 20)];
    let edges = compute_shared_edges(&groups, &cfg());
    assert_eq!(edges.len(), 1);
    let edge = &edges[0];
    // Overlap is y 20..100 (length 80); crossing at world y=60 is t=0.5.
    let crossing = cross_edge(edge, &dev(1), CrossingPoint::World { x: 100, y: 60 }, &groups, &cfg()).unwrap();
    assert!((crossing.t - 0.5).abs() < 1e-6);
    assert_eq!(crossing.norm_pos_milli, 500);
    assert_eq!((crossing.target_local_x, crossing.target_local_y), (2, 150));
    assert_eq!((crossing.target_world_x, crossing.target_world_y), (102, 170));
}

#[test]
fn mixed_dpi_4k_150_to_1080p_100_maps_by_ratio_with_antibiounce_inset() {
    let a = group(1, vec![screen_typed("4k", 0, 0, 2560, 1440, 1500, ScreenKind::Internal)]);
    let b = group(2, vec![screen_typed("fhd", 0, 0, 1920, 1080, 1000, ScreenKind::Single)]);
    let groups = [placed(&a, 0, 0), placed(&b, 2560, 180)];
    let edges = compute_shared_edges(&groups, &cfg());
    assert_eq!(edges.len(), 1);
    let edge = &edges[0];
    assert_eq!(edge.length, 1080);

    // 4K @150% logical -> 1080p @100%: t=0.25 along overlap maps to 25% of target height.
    let to_fhd = cross_edge(edge, &dev(1), CrossingPoint::Normalized(0.25), &groups, &cfg()).unwrap();
    assert_eq!(to_fhd.norm_pos_milli, 250);
    assert_eq!((to_fhd.target_local_x, to_fhd.target_local_y), (2, 270));
    assert_eq!((to_fhd.target_world_x, to_fhd.target_world_y), (2562, 450));
    // Inset from target left edge prevents instant re-trigger of the return edge.
    assert_eq!(to_fhd.target_local_x, cfg().effective_inward_offset());

    // Reverse 1080p -> 4K: t=0.75 maps to 75% of the 4K logical height.
    let to_4k = cross_edge(edge, &dev(2), CrossingPoint::Normalized(0.75), &groups, &cfg()).unwrap();
    assert_eq!(to_4k.norm_pos_milli, 750);
    assert_eq!((to_4k.target_local_x, to_4k.target_local_y), (2558, 1080));
    assert_eq!(to_4k.target_world_x, 2560 - cfg().effective_inward_offset());
    assert_eq!(to_4k.target_world_y, 1080);
}

#[test]
fn horizontal_edge_crossing_maps_top_bottom_sides_and_clamps_corners() {
    let a = group(1, vec![screen("a", 0, 0, 100, 100)]);
    let b = group(2, vec![screen("b", 0, 0, 300, 100)]);
    let groups = [placed(&a, 0, 0), placed(&b, 20, 100)];
    let edges = compute_shared_edges(&groups, &cfg());
    assert_eq!(edges.len(), 1);
    let edge = &edges[0];
    assert_eq!(edge.axis, Axis::Horizontal);
    let down = cross_edge(edge, &dev(1), CrossingPoint::Normalized(0.5), &groups, &cfg()).unwrap();
    assert_eq!(down.from.side, EdgeSide::Bottom);
    assert_eq!(down.to.side, EdgeSide::Top);
    assert_eq!((down.target_local_x, down.target_local_y), (150, 2));
    assert_eq!((down.target_world_x, down.target_world_y), (170, 102));

    let up = cross_edge(edge, &dev(2), CrossingPoint::Normalized(0.0), &groups, &cfg()).unwrap();
    assert_eq!(up.to.side, EdgeSide::Bottom);
    // x is clamped inward from the target side too.
    assert_eq!((up.target_local_x, up.target_local_y), (2, 98));
}

#[test]
fn inward_offset_is_clamped_to_at_least_one_and_small_screens_stay_inside() {
    let a = group(1, vec![screen("a", 0, 0, 100, 100)]);
    let b = group(2, vec![screen("b", 0, 0, 100, 100)]);
    let groups = [placed(&a, 0, 0), placed(&b, 100, 0)];
    let edges = compute_shared_edges(&groups, &cfg());

    let mut zero = cfg();
    zero.inward_offset = 0;
    assert_eq!(zero.effective_inward_offset(), 1);
    let c0 = cross_edge(&edges[0], &dev(1), CrossingPoint::Normalized(0.0), &groups, &zero).unwrap();
    assert_eq!((c0.target_local_x, c0.target_local_y), (1, 1));

    let mut big = cfg();
    big.inward_offset = 10;
    let cb = cross_edge(&edges[0], &dev(1), CrossingPoint::Normalized(1.0), &groups, &big).unwrap();
    assert_eq!((cb.target_local_x, cb.target_local_y), (10, 90));

    // Target smaller than twice the inward offset must still land inside the screen.
    let tiny = group(2, vec![screen("tiny", 0, 0, 4, 30)]);
    let groups_tiny = [placed(&a, 0, 0), placed(&tiny, 100, 0)];
    let edges_tiny = compute_shared_edges(&groups_tiny, &cfg());
    let ct = cross_edge(&edges_tiny[0], &dev(1), CrossingPoint::Normalized(0.5), &groups_tiny, &big).unwrap();
    assert!((0..=4).contains(&ct.target_local_x));
    assert!((0..=30).contains(&ct.target_local_y));
}

#[test]
fn normalized_milli_and_coordinate_helpers_roundtrip() {
    assert_eq!(t_to_norm_pos(0.0), 0);
    assert_eq!(t_to_norm_pos(0.5), 500);
    assert_eq!(t_to_norm_pos(1.0), 1000);
    assert_eq!(t_to_norm_pos(1.5), 1000);
    assert_eq!(t_to_norm_pos(-0.2), 0);
    assert_eq!(norm_pos_to_t(0), 0.0);
    assert_eq!(norm_pos_to_t(1000), 1.0);
    assert_eq!(norm_pos_to_t(1500), 1.0);
    assert!((norm_pos_to_t(250) - 0.25).abs() < 1e-6);

    let g = group(1, vec![screen("s", 10, 20, 100, 50)]);
    assert_eq!(screen_local_to_world(&g, 1000, 2000, &"s".into(), 5, 7), Some((1015, 2027)));
    assert_eq!(world_to_screen_local(&g, 1000, 2000, &"s".into(), 1015, 2027), Some((5, 7)));
    assert_eq!(screen_local_to_world(&g, 1000, 2000, &"missing".into(), 5, 7), None);
    assert_eq!(device_local_to_world(1000, 2000, 15, 27), (1015, 2027));
    assert_eq!(world_to_device_local(1000, 2000, 1015, 2027), (15, 27));
}

#[test]
fn crossing_reports_errors_for_bad_source_offline_target_and_non_finite_point() {
    let a = group(1, vec![screen("a", 0, 0, 100, 100)]);
    let b = group(2, vec![screen("b", 0, 0, 100, 100)]);
    let groups = [placed(&a, 0, 0), placed(&b, 100, 0)];
    let edges = compute_shared_edges(&groups, &cfg());
    let edge = &edges[0];

    let err = cross_edge(edge, &dev(9), CrossingPoint::Normalized(0.5), &groups, &cfg()).unwrap_err();
    assert_eq!(err, CrossingError::SourceNotEndpoint);

    let b_offline = group_online(2, false, vec![screen("b", 0, 0, 100, 100)]);
    let offline_groups = [placed(&a, 0, 0), placed(&b_offline, 100, 0)];
    let err = cross_edge(edge, &dev(1), CrossingPoint::Normalized(0.5), &offline_groups, &cfg()).unwrap_err();
    assert_eq!(err, CrossingError::TargetUnavailable);

    let err = cross_edge(edge, &dev(1), CrossingPoint::Normalized(f32::NAN), &groups, &cfg()).unwrap_err();
    assert_eq!(err, CrossingError::InvalidPosition);
}
