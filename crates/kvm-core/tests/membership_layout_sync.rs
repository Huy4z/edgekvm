use kvm_core::{
    DigestOutcome, DisplayGroupOutcome, LayoutSync, LayoutSyncOutcome, MembershipState, MembershipSyncOutcome,
};
use kvm_layout::{DisplayGroup, LayoutError, Screen};
use kvm_proto::{DeviceId, Frame, ScreenId, ScreenKind, WireDisplayGroup, WireGroupPlacement};

fn dev(id: u8) -> DeviceId {
    DeviceId([id; 32])
}

fn single_group(id: u8, rev: u64, w: i32, h: i32) -> DisplayGroup {
    let mut g = DisplayGroup::new(
        dev(id),
        ScreenId::from("main"),
        vec![Screen { id: ScreenId::from("main"), x: 0, y: 0, w, h, scale_milli: 1000, kind: ScreenKind::Single }],
    );
    g.display_rev = rev;
    g
}

#[test]
fn membership_supports_join_remove_tombstone_self_leave_and_explicit_repair() {
    let dev_a = dev(1);
    let dev_b = dev(2);
    let dev_c = dev(3);

    let mut mem_a = MembershipState::new(dev_a, "A");
    let mut mem_b = MembershipState::new(dev_b, "B");

    // A pairs with B and broadcasts sync -> B accepts.
    let sync1 = mem_a.pair_device(dev_b, "B", vec!["10.0.0.2:24800".into()]);
    let Frame::MembershipSync { rev, author_id, members } = sync1 else { panic!("expected MembershipSync") };
    assert!(matches!(mem_b.apply_sync(rev, author_id, members, true), MembershipSyncOutcome::Accepted { .. }));
    assert!(mem_b.is_trusted(&dev_a));
    assert!(mem_b.is_trusted(&dev_b));

    // A pairs with C -> B automatically trusts C when allow_peer_introduced_join = true.
    let sync2 = mem_a.pair_device(dev_c, "C", vec!["10.0.0.3:24800".into()]);
    let Frame::MembershipSync { rev, author_id, members } = sync2.clone() else { panic!() };
    let MembershipSyncOutcome::Accepted { newly_trusted, .. } = mem_b.apply_sync(rev, author_id, members, true) else {
        panic!("expected Accepted");
    };
    assert_eq!(newly_trusted, vec![dev_c]);
    assert!(mem_b.is_trusted(&dev_c));

    // A removes C -> marks revoked tombstone, B propagates tombstone even while C is offline.
    let sync3 = mem_a.remove_device(dev_c).expect("remove C");
    let Frame::MembershipSync { rev, author_id, members } = sync3 else { panic!() };
    let MembershipSyncOutcome::Accepted { newly_revoked, .. } = mem_b.apply_sync(rev, author_id, members, true) else {
        panic!("expected Accepted");
    };
    assert_eq!(newly_revoked, vec![dev_c]);
    assert!(!mem_b.is_trusted(&dev_c));
    assert!(mem_b.is_revoked(&dev_c));

    // A stale sync2 (older rev where C was not revoked) is rejected and replied with newer sync!
    let Frame::MembershipSync { rev: old_rev, author_id: old_author, members: old_members } = sync2 else { panic!() };
    assert!(matches!(
        mem_b.apply_sync(old_rev, old_author, old_members, true),
        MembershipSyncOutcome::LocalNewer { .. }
    ));
    assert!(mem_b.is_revoked(&dev_c));

    // Explicit re-pairing on B clears tombstone and bumps rev.
    let repair = mem_b.pair_device(dev_c, "C-new", vec!["10.0.0.33:24800".into()]);
    assert!(mem_b.is_trusted(&dev_c));
    assert!(!mem_b.is_revoked(&dev_c));
    let Frame::MembershipSync { rev, author_id, members } = repair else { panic!() };
    assert!(matches!(mem_a.apply_sync(rev, author_id, members, true), MembershipSyncOutcome::Accepted { .. }));
    assert!(mem_a.is_trusted(&dev_c));

    // Self-leave marks B revoked in outgoing sync so A drops B.
    let leave_sync = mem_b.self_leave();
    assert!(mem_b.is_revoked(&dev_b));
    let Frame::MembershipSync { rev, author_id, members } = leave_sync else { panic!() };
    let MembershipSyncOutcome::Accepted { newly_revoked, .. } = mem_a.apply_sync(rev, author_id, members, true) else {
        panic!("expected Accepted");
    };
    assert_eq!(newly_revoked, vec![dev_b]);
    assert!(mem_a.is_revoked(&dev_b));
}

#[test]
fn peer_introduced_join_stages_pending_approval_when_switch_is_off() {
    let dev_a = dev(1);
    let dev_b = dev(2);
    let dev_c = dev(3);

    let mut mem_a = MembershipState::new(dev_a, "A");
    let mut mem_b = MembershipState::new(dev_b, "B");

    let sync1 = mem_a.pair_device(dev_b, "B", vec![]);
    let _ = mem_b.pair_device(dev_a, "A", vec![]);
    let Frame::MembershipSync { rev, author_id, members } = sync1 else { panic!() };
    mem_b.apply_sync(rev, author_id, members, false);

    // A introduces C, but B has allow_peer_introduced_join = false.
    let sync2 = mem_a.pair_device(dev_c, "C", vec![]);
    let Frame::MembershipSync { rev, author_id, members } = sync2 else { panic!() };
    let MembershipSyncOutcome::Accepted { newly_pending, newly_trusted, .. } =
        mem_b.apply_sync(rev, author_id, members, false)
    else {
        panic!("expected Accepted");
    };
    assert!(newly_trusted.is_empty());
    assert_eq!(newly_pending.len(), 1);
    assert_eq!(newly_pending[0].device_id, dev_c);
    assert!(!mem_b.is_trusted(&dev_c));
    assert!(mem_b.is_pending_approval(&dev_c));

    // Once user on B approves C, C becomes trusted!
    let approved = mem_b.approve_pending(dev_c);
    assert!(approved.is_some());
    assert!(mem_b.is_trusted(&dev_c));
    assert!(!mem_b.is_pending_approval(&dev_c));
}

#[test]
fn layout_sync_enforces_single_writer_total_order_zero_overlap_and_conflict_notice() {
    let dev_a = dev(1);
    let dev_b = dev(2);
    let mut sync_a = LayoutSync::new(dev_a, single_group(1, 1, 1000, 800));
    let mut sync_b = LayoutSync::new(dev_b, single_group(2, 1, 1000, 800));

    // Wrong author DisplayGroupUpdate is rejected.
    let forged = WireDisplayGroup::from(single_group(2, 2, 1000, 800));
    assert_eq!(sync_a.apply_remote_display_group(dev_a, forged).unwrap(), DisplayGroupOutcome::RejectedWrongAuthor);

    // Exchange DisplayGroupUpdates so both workspaces know both devices.
    let wire_b = WireDisplayGroup::from(single_group(2, 1, 1000, 800));
    assert!(matches!(sync_a.apply_remote_display_group(dev_b, wire_b).unwrap(), DisplayGroupOutcome::Added { .. }));
    let wire_a = WireDisplayGroup::from(single_group(1, 1, 1000, 800));
    assert!(matches!(sync_b.apply_remote_display_group(dev_a, wire_a).unwrap(), DisplayGroupOutcome::Added { .. }));

    // Stale DisplayGroupUpdate (same or lower display_rev) is ignored.
    let stale_b = WireDisplayGroup::from(single_group(2, 1, 1200, 800));
    assert_eq!(sync_a.apply_remote_display_group(dev_b, stale_b).unwrap(), DisplayGroupOutcome::IgnoredStale);

    // Both A and B drag concurrently at rev 1 -> both bump to rev 2 with different authors (B > A).
    let (_, snap_a) = sync_a.drag_device(&dev_b, 1000, 0).unwrap();
    let (_, snap_b) = sync_b.drag_device(&dev_a, -1000, 50).unwrap();

    // B receives A's (rev=2, author=1) < B's (rev=2, author=2) -> B keeps local and replies with B's snapshot.
    let Frame::LayoutSnapshot { rev: ra, author_id: aa, groups: ga } = snap_a else { panic!() };
    assert!(matches!(sync_b.apply_remote_snapshot(ra, aa, ga), LayoutSyncOutcome::LocalNewer { .. }));

    // A receives B's (rev=2, author=2) > A's (rev=2, author=1) -> A accepts, forwards once, AND emits LayoutConflictNotice!
    let Frame::LayoutSnapshot { rev: rb, author_id: ab, groups: gb } = snap_b.clone() else { panic!() };
    let LayoutSyncOutcome::Accepted { forward, conflict } = sync_a.apply_remote_snapshot(rb, ab, gb.clone()) else {
        panic!("expected Accepted");
    };
    assert_eq!(forward, snap_b);
    let notice = conflict.expect("concurrent edit at same rev must emit gentle LayoutConflictNotice");
    assert_eq!(notice.local_rev, 2);
    assert_eq!(notice.local_author, dev_a);
    assert_eq!(notice.remote_rev, 2);
    assert_eq!(notice.remote_author, dev_b);

    // Re-receiving identical (rev=2, author=2) is ignored.
    assert_eq!(sync_a.apply_remote_snapshot(rb, ab, gb), LayoutSyncOutcome::Ignored);

    // Overlapping remote snapshot at higher rev is rejected without corrupting workspace!
    let overlapping = vec![
        WireGroupPlacement { device_id: dev_a, x: 0, y: 0 },
        WireGroupPlacement { device_id: dev_b, x: 100, y: 100 },
    ];
    assert!(matches!(
        sync_a.apply_remote_snapshot(99, dev_b, overlapping),
        LayoutSyncOutcome::RejectedInvalid(LayoutError::Overlap { .. })
    ));
    assert_eq!(sync_a.workspace().layout.rev, 2);

    // LayoutDigest anti-entropy detects newer remote rev and asks for LayoutRequest.
    assert_eq!(sync_a.on_remote_digest(5, dev_b, [0u8; 32]), DigestOutcome::NeedSnapshot(Frame::LayoutRequest));
    assert!(matches!(sync_a.on_remote_digest(1, dev_b, [0u8; 32]), DigestOutcome::LocalNewer(_)));
    assert_eq!(sync_a.on_remote_digest(2, dev_b, [0u8; 32]), DigestOutcome::UpToDate);
}
