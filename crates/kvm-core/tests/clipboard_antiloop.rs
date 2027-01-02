use kvm_core::{
    ClipboardRejectReason, ClipboardState, DEFAULT_CLIPBOARD_MAX_BYTES, LocalClipboardOutcome, PeerMessage,
    RemoteOfferOutcome, sha256_text,
};
use kvm_event::DeviceId;

fn dev(id: u8) -> DeviceId {
    DeviceId([id; 32])
}

#[test]
fn clipboard_two_layer_antiloop_prevents_a_to_b_to_a_ping_pong() {
    let dev_a = dev(1);
    let dev_b = dev(2);
    let mut clip_a = ClipboardState::new(dev_a);
    let mut clip_b = ClipboardState::new(dev_b);

    // 1. User copies text on Device A -> emits ClipboardOffer.
    let offer_a = match clip_a.on_local_text_changed("hello from A", false, true) {
        LocalClipboardOutcome::EmitOffer(meta) => meta,
        other => panic!("expected EmitOffer, got {other:?}"),
    };
    assert_eq!(offer_a.owner, dev_a);
    assert_eq!(offer_a.byte_len, "hello from A".len() as u32);
    assert_eq!(offer_a.sha256, sha256_text("hello from A"));

    // 2. Device B receives offer, fetches on focus/paste demand.
    assert_eq!(
        clip_b.on_remote_offer(offer_a.rev, offer_a.owner, offer_a.byte_len, offer_a.sha256, true),
        RemoteOfferOutcome::Accepted(offer_a)
    );
    let (to, fetch) = clip_b.request_fetch_if_needed(true).expect("should request fetch");
    assert_eq!(to, dev_a);
    assert_eq!(fetch, PeerMessage::ClipboardFetch { rev: offer_a.rev, owner: dev_a });
    // Duplicate demand before new offer does not spam ClipboardFetch.
    assert!(clip_b.request_fetch_if_needed(true).is_none());

    // 3. Device A validates fetch request.
    assert_eq!(clip_a.can_serve_fetch(offer_a.rev, dev_a, true), Ok(()));

    // 4. Device B applies received text from A.
    let applied_sha =
        clip_b.on_remote_text_received(offer_a.rev, dev_a, "hello from A", true).unwrap().expect("should apply text");
    assert_eq!(applied_sha, offer_a.sha256);

    // 5. Layer 1: OS notifies B of our own write with self_write_marker = true -> suppressed!
    assert_eq!(clip_b.on_local_text_changed("hello from A", true, true), LocalClipboardOutcome::SuppressedSelfWrite);

    // 6. Layer 2: A 3rd-party clipboard history tool re-writes the same text later
    // WITHOUT our self-write marker -> STILL suppressed by content SHA-256 ring buffer!
    assert_eq!(clip_b.on_local_text_changed("hello from A", false, true), LocalClipboardOutcome::SuppressedFingerprint);

    // 7. Even after B copies other text and a history manager replays A's old text,
    // Layer 2 ring buffer still catches the bounce-back!
    assert!(matches!(
        clip_b.on_local_text_changed("fresh text on B", false, true),
        LocalClipboardOutcome::EmitOffer(_)
    ));
    assert_eq!(clip_b.on_local_text_changed("hello from A", false, true), LocalClipboardOutcome::SuppressedFingerprint);
}

#[test]
fn clipboard_enforces_max_bytes_and_allow_sync_switch() {
    let dev_a = dev(1);
    let dev_b = dev(2);
    let mut clip = ClipboardState::with_limits(dev_a, 16, 4);
    assert_eq!(ClipboardState::new(dev_a).max_bytes(), DEFAULT_CLIPBOARD_MAX_BYTES);

    // Oversized local text is rejected without emitting an offer.
    let big = "x".repeat(17);
    assert_eq!(
        clip.on_local_text_changed(&big, false, true),
        LocalClipboardOutcome::TooLarge { byte_len: 17, max_bytes: 16 }
    );

    // Oversized remote offer is rejected and never fetched.
    assert_eq!(
        clip.on_remote_offer(5, dev_b, 17, sha256_text(&big), true),
        RemoteOfferOutcome::TooLarge { byte_len: 17, max_bytes: 16 }
    );
    assert!(clip.request_fetch_if_needed(true).is_none());

    // When allow_clipboard_sync = false, neither local emits nor remote offers/fetches work.
    assert_eq!(clip.on_local_text_changed("ok", false, false), LocalClipboardOutcome::Disabled);
    assert_eq!(clip.on_remote_offer(6, dev_b, 2, sha256_text("ok"), false), RemoteOfferOutcome::Disabled);
    assert_eq!(clip.can_serve_fetch(1, dev_a, false), Err(ClipboardRejectReason::Disabled));
    assert!(clip.on_remote_text_received(6, dev_b, "ok", false).unwrap().is_none());
}

#[test]
fn clipboard_ring_buffer_is_bounded_and_evicts_oldest() {
    let dev_a = dev(1);
    let dev_b = dev(2);
    let mut clip = ClipboardState::with_limits(dev_a, 1024, 2);

    clip.on_remote_text_received(1, dev_b, "one", true).unwrap();
    clip.on_remote_text_received(2, dev_b, "two", true).unwrap();
    clip.on_remote_text_received(3, dev_b, "three", true).unwrap();

    // "two" and "three" remain in ring buffer (capacity 2), while "one" was evicted.
    assert_eq!(clip.on_local_text_changed("two", false, true), LocalClipboardOutcome::SuppressedFingerprint);
    assert_eq!(clip.on_local_text_changed("three", false, true), LocalClipboardOutcome::SuppressedFingerprint);
    assert!(matches!(clip.on_local_text_changed("one", false, true), LocalClipboardOutcome::EmitOffer(_)));
}
