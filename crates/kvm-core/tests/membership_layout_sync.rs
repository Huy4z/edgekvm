use kvm_core::{
    DigestOutcome, DisplayGroupOutcome, LayoutSync, LayoutSyncOutcome, MembershipState, MembershipSyncOutcome,
    PeerMessage,
};
use kvm_event::DeviceId;
use kvm_layout::{DisplayGroup, GroupPlacement, LayoutError, Screen, ScreenId, ScreenKind, WorkspaceLayout};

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
    let PeerMessage::MembershipSync { rev, author_id, members } = sync1 else { panic!("expected MembershipSync") };
    assert!(matches!(mem_b.apply_sync(rev, author_id, members, true), MembershipSyncOutcome::Accepted { .. }));
    assert!(mem_b.is_trusted(&dev_a));
    assert!(mem_b.is_trusted(&dev_b));

    // A pairs with C -> B automatically trusts C when allow_peer_introduced_join = true.
    let sync2 = mem_a.pair_device(dev_c, "C", vec!["10.0.0.3:24800".into()]);
    let PeerMessage::MembershipSync { rev, author_id, members } = sync2.clone() else { panic!() };
    let MembershipSyncOutcome::Accepted { newly_trusted, .. } = mem_b.apply_sync(rev, author_id, members, true) else {
        panic!("expected Accepted");
    };
    assert_eq!(newly_trusted, vec![dev_c]);
    assert!(mem_b.is_trusted(&dev_c));

    // A removes C -> marks revoked tombstone, B propagates tombstone even while C is offline.
    let sync3 = mem_a.remove_device(dev_c).expect("remove C");
    let PeerMessage::MembershipSync { rev, author_id, members } = sync3 else { panic!() };
    let MembershipSyncOutcome::Accepted { newly_revoked, .. } = mem_b.apply_sync(rev, author_id, members, true) else {
        panic!("expected Accepted");
    };
    assert_eq!(newly_revoked, vec![dev_c]);
    assert!(!mem_b.is_trusted(&dev_c));
    assert!(mem_b.is_revoked(&dev_c));

    // A stale sync2 (older rev where C was not revoked) is rejected and replied with newer sync!
    let PeerMessage::MembershipSync { rev: old_rev, author_id: old_author, members: old_members } = sync2 else {
        panic!()
    };
    assert!(matches!(
        mem_b.apply_sync(old_rev, old_author, old_members, true),
        MembershipSyncOutcome::LocalNewer { .. }
    ));
    assert!(mem_b.is_revoked(&dev_c));

    // Explicit re-pairing on B clears tombstone and bumps rev.
    let repair = mem_b.pair_device(dev_c, "C-new", vec!["10.0.0.33:24800".into()]);
    assert!(mem_b.is_trusted(&dev_c));
    assert!(!mem_b.is_revoked(&dev_c));
    let PeerMessage::MembershipSync { rev, author_id, members } = repair else { panic!() };
    assert!(matches!(mem_a.apply_sync(rev, author_id, members, true), MembershipSyncOutcome::Accepted { .. }));
    assert!(mem_a.is_trusted(&dev_c));

    // Self-leave marks B revoked in outgoing sync so A drops B.
    let leave_sync = mem_b.self_leave();
    assert!(mem_b.is_revoked(&dev_b));
    let PeerMessage::MembershipSync { rev, author_id, members } = leave_sync else { panic!() };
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
    let PeerMessage::MembershipSync { rev, author_id, members } = sync1 else { panic!() };
    mem_b.apply_sync(rev, author_id, members, false);

    // A introduces C, but B has allow_peer_introduced_join = false.
    let sync2 = mem_a.pair_device(dev_c, "C", vec![]);
    let PeerMessage::MembershipSync { rev, author_id, members } = sync2 else { panic!() };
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
    let forged = single_group(2, 2, 1000, 800);
    assert_eq!(sync_a.apply_remote_display_group(dev_a, forged).unwrap(), DisplayGroupOutcome::RejectedWrongAuthor);

    // Exchange DisplayGroupUpdates so both workspaces know both devices.
    let group_b = single_group(2, 1, 1000, 800);
    assert!(matches!(sync_a.apply_remote_display_group(dev_b, group_b).unwrap(), DisplayGroupOutcome::Added { .. }));
    let group_a = single_group(1, 1, 1000, 800);
    assert!(matches!(sync_b.apply_remote_display_group(dev_a, group_a).unwrap(), DisplayGroupOutcome::Added { .. }));

    // Stale DisplayGroupUpdate (same or lower display_rev) is ignored.
    let stale_b = single_group(2, 1, 1200, 800);
    assert_eq!(sync_a.apply_remote_display_group(dev_b, stale_b).unwrap(), DisplayGroupOutcome::IgnoredStale);

    // Both A and B drag concurrently at rev 1 -> both bump to rev 2 with different authors (B > A).
    let (_, snap_a) = sync_a.drag_device(&dev_b, 1000, 0).unwrap();
    let (_, snap_b) = sync_b.drag_device(&dev_a, -1000, 50).unwrap();

    // B receives A's (rev=2, author=1) < B's (rev=2, author=2) -> B keeps local and replies with B's snapshot.
    let PeerMessage::LayoutSnapshot(layout_a) = snap_a else { panic!() };
    assert!(matches!(sync_b.apply_remote_snapshot(layout_a), LayoutSyncOutcome::LocalNewer { .. }));

    // A receives B's (rev=2, author=2) > A's (rev=2, author=1) -> A accepts, forwards once, AND emits LayoutConflictNotice!
    let PeerMessage::LayoutSnapshot(layout_b) = snap_b.clone() else { panic!() };
    let LayoutSyncOutcome::Accepted { forward, conflict } = sync_a.apply_remote_snapshot(layout_b.clone()) else {
        panic!("expected Accepted");
    };
    assert_eq!(forward, snap_b);
    let notice = conflict.expect("concurrent edit at same rev must emit gentle LayoutConflictNotice");
    assert_eq!(notice.local_rev, 2);
    assert_eq!(notice.local_author, dev_a);
    assert_eq!(notice.remote_rev, 2);
    assert_eq!(notice.remote_author, dev_b);

    // Re-receiving identical (rev=2, author=2) is ignored.
    assert_eq!(sync_a.apply_remote_snapshot(layout_b), LayoutSyncOutcome::Ignored);

    // Overlapping remote snapshot at higher rev is rejected without corrupting workspace!
    let overlapping = WorkspaceLayout {
        rev: 99,
        author_id: dev_b,
        placements: vec![
            GroupPlacement { device_id: dev_a, x: 0, y: 0 },
            GroupPlacement { device_id: dev_b, x: 100, y: 100 },
        ],
    };
    assert!(matches!(
        sync_a.apply_remote_snapshot(overlapping),
        LayoutSyncOutcome::RejectedInvalid(LayoutError::Overlap { .. })
    ));
    assert_eq!(sync_a.workspace().layout.rev, 2);

    // LayoutDigest version comparison detects newer remote rev and asks for LayoutRequest.
    assert_eq!(sync_a.on_remote_digest(5, dev_b, [0u8; 32]), DigestOutcome::NeedSnapshot(PeerMessage::LayoutRequest));
    assert!(matches!(sync_a.on_remote_digest(1, dev_b, [0u8; 32]), DigestOutcome::LocalNewer(_)));
    assert_eq!(sync_a.on_remote_digest(2, dev_b, [0u8; 32]), DigestOutcome::UpToDate);
}

#[test]
fn repair_after_self_leave_clears_local_revoked_in_same_session() {
    let dev_a = dev(1);
    let dev_b = dev(2);
    let mut mem_a = MembershipState::new(dev_a, "A");
    let _ = mem_a.pair_device(dev_b, "B", vec!["10.0.0.2:24800".into()]);
    let _ = mem_a.self_leave();
    assert!(mem_a.is_revoked(&dev_a));

    let repair = mem_a.pair_device(dev_b, "B", vec!["10.0.0.2:24800".into()]);
    assert!(!mem_a.is_revoked(&dev_a), "pair_device must clear local revoked flag");
    assert!(mem_a.is_trusted(&dev_a));
    assert!(mem_a.is_trusted(&dev_b));
    let PeerMessage::MembershipSync { members, .. } = repair else { panic!("expected MembershipSync") };
    assert!(members.iter().any(|m| m.device_id == dev_a && !m.revoked));
    assert!(members.iter().any(|m| m.device_id == dev_b && !m.revoked));
}

#[test]
fn membership_apply_sync_union_merges_two_groups_without_dropping_local_only_members() {
    let dev_a = dev(1);
    let dev_b = dev(2);
    let dev_c = dev(3);

    // Group 1: A paired with B (rev=2, author=A).
    let mut mem_a = MembershipState::new(dev_a, "A");
    let _ = mem_a.pair_device(dev_b, "B", vec!["10.0.0.2:24800".into()]);

    // Group 2: B paired with C at higher rev (rev=3, author=C).
    let mut mem_b = MembershipState::new(dev_b, "B");
    let _ = mem_b.pair_device(dev_c, "C", vec!["10.0.0.3:24800".into()]);
    let sync_b = mem_b.pair_device(dev_c, "C", vec!["10.0.0.3:24800".into()]);
    let PeerMessage::MembershipSync { rev, author_id, members } = sync_b else { panic!() };

    // A applies B's higher-rev [B, C]; A keeps local-only A, bumps rev, and replies with full union [A, B, C]!
    let MembershipSyncOutcome::Accepted { reply, newly_trusted, .. } = mem_a.apply_sync(rev, author_id, members, true)
    else {
        panic!("expected Accepted");
    };
    assert_eq!(newly_trusted, vec![dev_c]);
    assert!(mem_a.is_trusted(&dev_a));
    assert!(mem_a.is_trusted(&dev_b));
    assert!(mem_a.is_trusted(&dev_c));

    let merged_reply = reply.expect("must emit merged reply so remote also learns local-only members");
    let PeerMessage::MembershipSync { rev: mrev, author_id: mauthor, members: mmembers } = merged_reply else {
        panic!()
    };
    assert!(mrev > rev);

    // B applies merged reply -> both converge to {A, B, C} with no further reply loop!
    let MembershipSyncOutcome::Accepted { reply: b_reply, newly_trusted: b_trusted, .. } =
        mem_b.apply_sync(mrev, mauthor, mmembers, true)
    else {
        panic!("expected B to accept merged union");
    };
    assert!(b_reply.is_none());
    assert_eq!(b_trusted, vec![dev_a]);
    assert!(mem_b.is_trusted(&dev_a));
    assert!(mem_b.is_trusted(&dev_b));
    assert!(mem_b.is_trusted(&dev_c));
}

#[test]
fn on_peer_connected_broadcasts_cached_offline_display_groups_before_layout_snapshot() {
    use std::time::Instant;
    let now = Instant::now();
    let dev_a = dev(1);
    let dev_b = dev(2);
    let dev_c = dev(3);

    // A knows A, B, and offline C, with a higher-rev layout including offline C.
    let mut eng_a = kvm_core::PeerGroupEngine::new(dev_a, "A", single_group(1, 1, 1000, 800), now);
    eng_a.pair_device(dev_b, "B", vec![]);
    eng_a.pair_device(dev_c, "C", vec![]);
    eng_a.add_device_to_workspace(single_group(2, 1, 1000, 800), 1000, 0).unwrap();
    eng_a.add_device_to_workspace(single_group(3, 1, 800, 600), 2000, 0).unwrap();
    let _ = eng_a.drag_device(&dev_c, 2000, 100).unwrap();
    let _ = eng_a.on_peer_disconnected(dev_c, now);

    // B only knows itself so far (fresh reconnect, C is offline).
    let mut eng_b = kvm_core::PeerGroupEngine::new(dev_b, "B", single_group(2, 1, 1000, 800), now);
    eng_b.pair_device(dev_a, "A", vec![]);
    eng_b.pair_device(dev_c, "C", vec![]);

    let acts_a = eng_a.on_peer_connected(dev_b, now);
    let acts_b = eng_b.on_peer_connected(dev_a, now);

    // Deliver A's initial handshake messages to B, then deliver B's LayoutRequest to A and A's LayoutSnapshot back to B.
    let mut to_a = Vec::new();
    for act in acts_b {
        if let kvm_core::CoreAction::Send { message, .. } = act {
            to_a.push(message);
        }
    }
    for act in acts_a {
        if let kvm_core::CoreAction::Send { message, .. } = act {
            for reply in eng_b.on_message(dev_a, message, now) {
                if let kvm_core::CoreAction::Send { message: rm, .. } = reply {
                    to_a.push(rm);
                }
            }
        }
    }
    for message in to_a {
        for reply in eng_a.on_message(dev_b, message, now) {
            if let kvm_core::CoreAction::Send { message: rm, .. } = reply {
                let _ = eng_b.on_message(dev_a, rm, now);
            }
        }
    }

    assert!(eng_b.workspace().group(&dev_c).is_some(), "B must receive cached offline DisplayGroup for C");
    assert!(!eng_b.workspace().group(&dev_c).unwrap().online, "cached 3rd-party group must stay marked offline");
    assert_eq!(eng_b.workspace().layout.rev, eng_a.workspace().layout.rev);
    assert_eq!(eng_b.workspace().placement_xy(&dev_c), Some((2000, 100)));
}
