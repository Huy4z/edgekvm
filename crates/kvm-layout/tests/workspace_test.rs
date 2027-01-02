mod common;

use common::*;
use kvm_layout::{
    DisplayGroup, GroupPlacement, LayoutConfig, LayoutError, ScreenId, ScreenKind, Workspace, WorkspaceLayout,
    outer_contour_segments,
};

#[test]
fn layout_config_defaults_match_prototype_thresholds() {
    let c = LayoutConfig::default();
    assert_eq!(c.min_overlap, 24);
    assert_eq!(c.snap_distance, 18);
    assert_eq!(c.corner_snap_limit, 12);
    assert_eq!(c.inward_offset, 2);
    assert_eq!(c.touch_eps, 0);
    assert_eq!(c.effective_inward_offset(), 2);
}

#[test]
fn workspace_layout_manages_domain_placements() {
    let placements =
        vec![GroupPlacement { device_id: dev(1), x: 10, y: -20 }, GroupPlacement { device_id: dev(2), x: 110, y: -20 }];
    let mut layout = WorkspaceLayout { rev: 7, author_id: dev(0), placements };
    assert_eq!(layout.rev, 7);
    assert_eq!(layout.author_id, dev(0));
    assert_eq!(layout.placements.len(), 2);
    assert_eq!(layout.placement(&dev(2)), Some(&GroupPlacement { device_id: dev(2), x: 110, y: -20 }));
    assert!(layout.set_placement(dev(2), 140, -10));
    assert_eq!(layout.placement(&dev(2)), Some(&GroupPlacement { device_id: dev(2), x: 140, y: -10 }));
    assert!(!layout.set_placement(dev(9), 0, 0));
}

#[test]
fn combo_signature_is_deterministic_and_tracks_ids_and_dimensions() {
    let a = group(1, vec![screen("s2", 100, 0, 50, 50), screen("s1", 0, 0, 50, 50)]);
    let b = group(1, vec![screen("s1", 0, 0, 50, 50), screen("s2", 100, 0, 50, 50)]);
    assert_eq!(a.combo_signature(), b.combo_signature());

    let resized = group(1, vec![screen("s2", 100, 0, 60, 50), screen("s1", 0, 0, 50, 50)]);
    assert_ne!(a.combo_signature(), resized.combo_signature());

    let renamed = group(1, vec![screen("s2", 100, 0, 50, 50), screen("s3", 0, 0, 50, 50)]);
    assert_ne!(a.combo_signature(), renamed.combo_signature());
}

#[test]
fn snapshot_validation_accepts_legal_and_rejects_overlap_duplicates_missing_and_unknown() {
    let a = group(1, vec![screen("a", 0, 0, 100, 100)]);
    let b = group(2, vec![screen("b", 0, 0, 100, 100)]);
    let b_offline = group_online(2, false, vec![screen("b", 0, 0, 100, 100)]);
    let groups = [a.clone(), b.clone()];

    let legal = WorkspaceLayout {
        rev: 1,
        author_id: dev(0),
        placements: vec![
            GroupPlacement { device_id: dev(1), x: 0, y: 0 },
            GroupPlacement { device_id: dev(2), x: 100, y: 0 },
        ],
    };
    assert!(legal.validate(&groups).is_ok());

    let overlapping = WorkspaceLayout {
        rev: 2,
        author_id: dev(0),
        placements: vec![
            GroupPlacement { device_id: dev(1), x: 0, y: 0 },
            GroupPlacement { device_id: dev(2), x: 50, y: 0 },
        ],
    };
    assert!(matches!(overlapping.validate(&groups), Err(LayoutError::Overlap { .. })));
    // Offline placeholders are still part of the overlap legality check.
    let offline_groups = [a.clone(), b_offline];
    assert!(matches!(overlapping.validate(&offline_groups), Err(LayoutError::Overlap { .. })));

    let duplicate = WorkspaceLayout {
        rev: 3,
        author_id: dev(0),
        placements: vec![
            GroupPlacement { device_id: dev(1), x: 0, y: 0 },
            GroupPlacement { device_id: dev(1), x: 300, y: 0 },
            GroupPlacement { device_id: dev(2), x: 100, y: 0 },
        ],
    };
    assert_eq!(duplicate.validate(&groups), Err(LayoutError::DuplicatePlacement(dev(1))));

    let missing = WorkspaceLayout {
        rev: 4,
        author_id: dev(0),
        placements: vec![GroupPlacement { device_id: dev(1), x: 0, y: 0 }],
    };
    assert_eq!(missing.validate(&groups), Err(LayoutError::MissingPlacement(dev(2))));

    let unknown = WorkspaceLayout {
        rev: 5,
        author_id: dev(0),
        placements: vec![
            GroupPlacement { device_id: dev(1), x: 0, y: 0 },
            GroupPlacement { device_id: dev(2), x: 100, y: 0 },
            GroupPlacement { device_id: dev(9), x: 500, y: 500 },
        ],
    };
    assert_eq!(unknown.validate(&groups), Err(LayoutError::UnknownDevice(dev(9))));
}

#[test]
fn workspace_apply_snapshot_rejects_illegal_and_applies_legal_snapshot() {
    let mut ws = Workspace::new(1, dev(0));
    ws.add_device(group(1, vec![screen("a", 0, 0, 100, 100)]), 0, 0).unwrap();
    ws.add_device(group(2, vec![screen("b", 0, 0, 100, 100)]), 100, 0).unwrap();
    assert_eq!(ws.shared_edges().len(), 1);

    let illegal = WorkspaceLayout {
        rev: 2,
        author_id: dev(9),
        placements: vec![
            GroupPlacement { device_id: dev(1), x: 0, y: 0 },
            GroupPlacement { device_id: dev(2), x: 10, y: 0 },
        ],
    };
    assert!(matches!(ws.apply_snapshot(&illegal), Err(LayoutError::Overlap { .. })));
    assert_eq!(ws.layout.rev, 1);
    assert_eq!(ws.placement_xy(&dev(2)), Some((100, 0)));
    assert_eq!(ws.shared_edges().len(), 1);

    let legal = WorkspaceLayout {
        rev: 2,
        author_id: dev(9),
        placements: vec![
            GroupPlacement { device_id: dev(1), x: 0, y: 0 },
            GroupPlacement { device_id: dev(2), x: 400, y: 0 },
        ],
    };
    ws.apply_snapshot(&legal).unwrap();
    assert_eq!(ws.layout.rev, 2);
    assert_eq!(ws.layout.author_id, dev(9));
    assert_eq!(ws.placement_xy(&dev(2)), Some((400, 0)));
    assert!(ws.shared_edges().is_empty());
    assert!(ws.validate().is_ok());
}

#[test]
fn workspace_add_device_rejects_duplicates_and_overlap() {
    let mut ws = Workspace::new(1, dev(0));
    let a = group(1, vec![screen("a", 0, 0, 100, 100)]);
    ws.add_device(a.clone(), 0, 0).unwrap();
    assert_eq!(ws.add_device(a, 300, 0), Err(LayoutError::DuplicateDevice(dev(1))));
    let b = group(2, vec![screen("b", 0, 0, 100, 100)]);
    assert!(matches!(ws.add_device(b.clone(), 50, 0), Err(LayoutError::Overlap { .. })));
    ws.add_device(b, 100, 0).unwrap();
    assert_eq!(ws.shared_edges().len(), 1);
}

#[test]
fn display_group_geometry_helpers_cover_bounds_primary_and_world_screens() {
    let mut g = DisplayGroup::new(
        dev(1),
        ScreenId::from("missing-primary"),
        vec![
            screen_typed("top", 74, 0, 108, 120, 1500, ScreenKind::External),
            screen_typed("bottom", 0, 120, 256, 144, 1500, ScreenKind::Internal),
        ],
    );
    assert_eq!(g.local_bounds(), Some(kvm_layout::Rect::new(0, 0, 256, 264)));
    assert_eq!(g.world_bounds(10, 20), Some(kvm_layout::Rect::new(10, 20, 256, 264)));
    // Falls back to the first screen when the primary id is absent.
    assert_eq!(g.primary_screen().unwrap().id, ScreenId::from("top"));
    g.primary = ScreenId::from("bottom");
    assert_eq!(g.primary_screen().unwrap().id, ScreenId::from("bottom"));
    assert!((g.primary_screen().unwrap().scale() - 1.5).abs() < 1e-6);

    let world = g.world_screens(10, 20);
    assert_eq!(world.len(), 2);
    assert_eq!(world[0].rect(), kvm_layout::Rect::new(84, 20, 108, 120));
    assert_eq!(world[1].rect(), kvm_layout::Rect::new(10, 140, 256, 144));
    assert_eq!(world[0].device_id, dev(1));

    // Single screen has all four outer contour sides with no internal seam removed.
    let solo = group(2, vec![screen("s", 0, 0, 100, 50)]);
    let segs = outer_contour_segments(&solo);
    assert_eq!(segs.len(), 4);
    assert_eq!(segs.iter().map(|s| s.length).sum::<i32>(), 2 * (100 + 50));
}
