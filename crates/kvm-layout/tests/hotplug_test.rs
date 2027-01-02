mod common;

use common::*;
use kvm_layout::{LayoutError, Workspace};
use kvm_proto::{ScreenId, ScreenKind};

fn new_ws() -> Workspace {
    Workspace::with_config(1, dev(0), cfg())
}

fn inverted_t_group(online: bool) -> kvm_layout::DisplayGroup {
    group_online(
        1,
        online,
        vec![
            screen_typed("bottom", 0, 120, 256, 144, 1500, ScreenKind::Internal),
            screen_typed("top", 74, 0, 108, 120, 1500, ScreenKind::External),
        ],
    )
}

fn single_bottom_group() -> kvm_layout::DisplayGroup {
    group(1, vec![screen_typed("bottom", 0, 120, 256, 144, 1500, ScreenKind::Internal)])
}

#[test]
fn unplug_pulls_adjacent_neighbor_and_replug_restores_old_combo_without_overlap() {
    let mut ws = new_ws();
    let a = inverted_t_group(true);
    let b = group(2, vec![screen("b", 0, 0, 100, 100)]);
    let old_sig = a.combo_signature();
    ws.add_device(a.clone(), 0, 0).unwrap();
    // B touches the portrait's right edge along its full height.
    ws.add_device(b, 182, 10).unwrap();
    assert_eq!(ws.shared_edges().len(), 1);

    // First-time unplug: pull B down so it keeps a shared edge with the remaining screen.
    let res = ws.update_display_group(single_bottom_group()).unwrap();
    assert_eq!(res.removed, vec![ScreenId::from("top")]);
    assert!(res.added.is_empty());
    assert!(!res.restored);
    assert_eq!(res.pulled_neighbors, vec![dev(2)]);
    assert_eq!(ws.placement_xy(&dev(2)), Some((182, 20)));
    assert_eq!(ws.placement_xy(&dev(1)), Some((0, 0)));
    assert_eq!(res.shared_edge_count, 1);
    assert_eq!(res.device_shared_edge_count, 1);
    assert!(ws.validate().is_ok());
    assert_eq!(ws.anchor_for(&dev(1), &old_sig), Some((0, 0)));
    let single_sig = ws.group(&dev(1)).unwrap().combo_signature();
    assert_eq!(ws.anchor_for(&dev(1), &single_sig), Some((0, 0)));

    // Replug: remembered old combo anchor restored; edges reappear; zero overlap.
    let replug = ws.update_display_group(a.clone()).unwrap();
    assert_eq!(replug.added, vec![ScreenId::from("top")]);
    assert!(replug.restored);
    assert_eq!(ws.placement_xy(&dev(1)), Some((0, 0)));
    assert!(ws.validate().is_ok());
    assert!(!ws.shared_edges().is_empty());
    assert!(ws.shared_edges().iter().any(|e| e.involves(&dev(1)) && e.involves(&dev(2))));
    assert_eq!(ws.anchor_for(&dev(1), &old_sig), Some((0, 0)));
}

#[test]
fn replug_restores_saved_anchor_and_pushes_neighbors_inside_old_footprint() {
    let mut ws = new_ws();
    let a = inverted_t_group(true);
    let old_sig = a.combo_signature();
    ws.add_device(a.clone(), 0, 0).unwrap();
    ws.add_device(group(2, vec![screen("b", 0, 0, 100, 100)]), 500, 0).unwrap();

    // Unplug and drag the single-screen combo far away; that records a new anchor for
    // the single-screen combo without erasing the old combo's anchor.
    ws.update_display_group(single_bottom_group()).unwrap();
    let dragged = ws.drag_device(&dev(1), 700, 100).unwrap();
    assert_eq!((dragged.x, dragged.y), (700, 100));
    // Move B into the footprint the portrait used to occupy.
    let moved_b = ws.drag_device(&dev(2), 74, 0).unwrap();
    assert_eq!((moved_b.x, moved_b.y), (74, 0));
    assert!(ws.validate().is_ok());

    // Replug: restore the saved (0,0) anchor and push B out of the restored footprint.
    let replug = ws.update_display_group(a).unwrap();
    assert!(replug.restored);
    assert_eq!(ws.placement_xy(&dev(1)), Some((0, 0)));
    assert!(replug.pushed_neighbors.contains(&dev(2)));
    assert_ne!(ws.placement_xy(&dev(2)), Some((74, 0)));
    assert!(ws.validate().is_ok());
    assert_eq!(ws.anchor_for(&dev(1), &old_sig), Some((0, 0)));
}

#[test]
fn first_time_growth_pushes_overlapping_neighbors_and_keeps_zero_overlap() {
    let mut ws = new_ws();
    let a = group(1, vec![screen("a1", 0, 0, 100, 100)]);
    let b = group(2, vec![screen("b", 0, 0, 100, 100)]);
    ws.add_device(a, 0, 0).unwrap();
    ws.add_device(b, 100, 0).unwrap();
    assert_eq!(ws.shared_edges().len(), 1);

    let grown = group(1, vec![screen("a1", 0, 0, 100, 100), screen("a2", 100, 0, 100, 100)]);
    let res = ws.update_display_group(grown).unwrap();
    assert!(!res.restored);
    assert_eq!(res.added, vec![ScreenId::from("a2")]);
    assert!(res.pushed_neighbors.contains(&dev(2)));
    assert_eq!(ws.placement_xy(&dev(1)), Some((0, 0)));
    assert_ne!(ws.placement_xy(&dev(2)), Some((100, 0)));
    assert!(ws.validate().is_ok());
    assert!(res.shared_edge_count >= 1);
}

#[test]
fn growth_pushes_offline_placeholder_too_to_preserve_strict_anti_overlap() {
    let mut ws = new_ws();
    let a = group(1, vec![screen("a1", 0, 0, 100, 100)]);
    let b = group_online(2, false, vec![screen("b", 0, 0, 100, 100)]);
    ws.add_device(a, 0, 0).unwrap();
    ws.add_device(b, 100, 0).unwrap();
    assert!(ws.shared_edges().is_empty());

    let grown = group(1, vec![screen("a1", 0, 0, 100, 100), screen("a2", 100, 0, 100, 100)]);
    let res = ws.update_display_group(grown).unwrap();
    assert!(res.pushed_neighbors.contains(&dev(2)));
    assert_ne!(ws.placement_xy(&dev(2)), Some((100, 0)));
    assert!(ws.validate().is_ok());
    assert!(ws.shared_edges().is_empty());
}

#[test]
fn first_time_unplug_skips_pull_that_would_collide_with_another_device() {
    let mut ws = new_ws();
    let a = inverted_t_group(true);
    let b = group(2, vec![screen("b", 0, 0, 100, 100)]);
    ws.add_device(a, 0, 0).unwrap();
    ws.add_device(b, 182, 10).unwrap();
    // C blocks the spot B would be pulled into, without overlapping anyone initially.
    let c = group(3, vec![screen("c", 0, 0, 100, 100)]);
    ws.add_device(c, 260, 110).unwrap();
    assert!(ws.validate().is_ok());

    let res = ws.update_display_group(single_bottom_group()).unwrap();
    assert!(res.pulled_neighbors.is_empty());
    assert_eq!(ws.placement_xy(&dev(2)), Some((182, 10)));
    assert_eq!(ws.placement_xy(&dev(3)), Some((260, 110)));
    assert!(ws.validate().is_ok());
}

#[test]
fn offline_toggle_places_placeholder_in_place_and_does_not_merge_neighbors() {
    let mut ws = new_ws();
    let a = inverted_t_group(true);
    let b = group(2, vec![screen("b", 0, 0, 100, 100)]);
    let c = group(3, vec![screen("c", 0, 0, 100, 100)]);
    ws.add_device(a, 0, 0).unwrap();
    ws.add_device(b, 182, 10).unwrap();
    ws.add_device(c, 256, 140).unwrap();
    assert_eq!(ws.shared_edges().len(), 2);
    assert!(ws.validate().is_ok());

    let offline = ws.set_online(&dev(1), false).unwrap();
    assert!(!offline.online);
    assert_eq!(offline.shared_edge_count, 0);
    assert_eq!(offline.device_shared_edge_count, 0);
    assert_eq!(ws.placement_xy(&dev(1)), Some((0, 0)));
    assert_eq!(ws.placement_xy(&dev(2)), Some((182, 10)));
    assert_eq!(ws.placement_xy(&dev(3)), Some((256, 140)));
    assert!(ws.shared_edges().is_empty());
    assert!(ws.validate().is_ok());

    let online = ws.set_online(&dev(1), true).unwrap();
    assert!(online.online);
    assert_eq!(online.shared_edge_count, 2);
    assert_eq!(online.device_shared_edge_count, 2);
    assert_eq!(ws.placement_xy(&dev(1)), Some((0, 0)));
    assert_eq!(ws.placement_xy(&dev(2)), Some((182, 10)));
    assert_eq!(ws.placement_xy(&dev(3)), Some((256, 140)));
    assert_eq!(ws.shared_edges().len(), 2);
    assert!(ws.validate().is_ok());
}

#[test]
fn hotplug_and_online_operations_reject_unknown_devices() {
    let mut ws = new_ws();
    let err = ws.update_display_group(group(9, vec![screen("x", 0, 0, 100, 100)])).unwrap_err();
    assert_eq!(err, LayoutError::UnknownDevice(dev(9)));
    let err = ws.set_online(&dev(9), false).unwrap_err();
    assert_eq!(err, LayoutError::UnknownDevice(dev(9)));
}
