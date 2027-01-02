//! 协议边界转换测试：验证线缆 DTO/帧与纯领域类型之间的 `From`/`TryFrom` 无损往返与旧帧拒绝。

use kvm_core::{ClipboardOfferMeta, ControlChannel, GroupMember, PEER_PROTOCOL_VERSION, PeerMessage, RevokeReason};
use kvm_event::{DeviceId, InputEvent, ScrollAxis};
use kvm_layout::{DisplayGroup, EdgeSide, GroupPlacement, Screen, ScreenId, ScreenKind, WorkspaceLayout};
use kvm_proto::{
    Frame, PROTOCOL_VERSION, WireConversionError, WireDisplayGroup, WireGroupPlacement, WireMember, WireScreen, decode,
};

fn dev(seed: u8) -> DeviceId {
    DeviceId([seed; 32])
}

#[test]
fn protocol_version_matches_domain_peer_protocol_version() {
    assert_eq!(PROTOCOL_VERSION, PEER_PROTOCOL_VERSION);
}

#[test]
fn domain_display_group_and_member_roundtrip_through_wire_dtos() {
    let group = DisplayGroup {
        device_id: dev(7),
        display_rev: 3,
        online: true,
        primary: ScreenId::from("main"),
        screens: vec![Screen {
            id: ScreenId::from("main"),
            x: 0,
            y: -40,
            w: 1920,
            h: 1080,
            scale_milli: 1500,
            kind: ScreenKind::External,
        }],
    };
    let wire_group = WireDisplayGroup::from(group.clone());
    assert_eq!(DisplayGroup::from(wire_group.clone()), group);
    assert_eq!(WireScreen::from(group.screens[0].clone()), wire_group.screens[0]);
    assert_eq!(Screen::from(wire_group.screens[0].clone()), group.screens[0]);

    let placement = GroupPlacement { device_id: dev(2), x: -1920, y: 120 };
    let wire_placement = WireGroupPlacement::from(placement.clone());
    assert_eq!(GroupPlacement::from(wire_placement), placement);

    let member = GroupMember {
        device_id: dev(3),
        display_name: "workstation".to_string(),
        revoked: false,
        last_addrs: vec!["192.168.1.9:24800".to_string()],
    };
    let wire_member = WireMember::from(member.clone());
    assert_eq!(GroupMember::from(wire_member), member);
}

#[test]
fn every_peer_message_roundtrips_through_wire_frame_and_binary_codec() {
    let samples = vec![
        PeerMessage::PeerHello {
            version: PEER_PROTOCOL_VERSION,
            capabilities: 0x0102_0304_0506_0708,
            device_id: dev(1),
            display_name: "ubuntu-laptop".to_string(),
        },
        PeerMessage::Input { seq: 1, ts_us: 2, event: InputEvent::MouseMotion { dx: -4, dy: 9 } },
        PeerMessage::Input {
            seq: 2,
            ts_us: 3,
            event: InputEvent::MouseScroll { axis: ScrollAxis::Horizontal, value: -1 },
        },
        PeerMessage::Ack { serial: 7 },
        PeerMessage::PointerEnter {
            serial: 8,
            target_screen: ScreenId::from("main"),
            entry_edge: EdgeSide::Left,
            norm_pos_milli: 500,
        },
        PeerMessage::PointerLeave { serial: 8 },
        PeerMessage::FocusAcquire { serial: 9, target_screen: ScreenId::from("side") },
        PeerMessage::FocusRelease { serial: 9 },
        PeerMessage::ControlRevoked {
            channel: ControlChannel::Keyboard,
            serial: 9,
            reason: RevokeReason::EscapeHotkey,
        },
        PeerMessage::Handoff {
            target_device: dev(3),
            target_screen: ScreenId::from("right"),
            entry_edge: EdgeSide::Right,
            norm_pos_milli: 750,
        },
        PeerMessage::DisplayGroupUpdate(DisplayGroup {
            device_id: dev(2),
            display_rev: 4,
            online: true,
            primary: ScreenId::from("main"),
            screens: vec![Screen {
                id: ScreenId::from("main"),
                x: 0,
                y: 0,
                w: 2560,
                h: 1440,
                scale_milli: 1250,
                kind: ScreenKind::Internal,
            }],
        }),
        PeerMessage::LayoutSnapshot(WorkspaceLayout {
            rev: 5,
            author_id: dev(2),
            placements: vec![
                GroupPlacement { device_id: dev(1), x: 0, y: 0 },
                GroupPlacement { device_id: dev(2), x: 1920, y: 0 },
            ],
        }),
        PeerMessage::LayoutDigest { rev: 5, author_id: dev(2), sha256: [0xAB; 32] },
        PeerMessage::LayoutRequest,
        PeerMessage::MembershipSync {
            rev: 6,
            author_id: dev(1),
            members: vec![GroupMember {
                device_id: dev(1),
                display_name: "laptop".to_string(),
                revoked: false,
                last_addrs: vec!["10.0.0.1:24800".to_string()],
            }],
        },
        PeerMessage::ClipboardOffer(ClipboardOfferMeta { rev: 7, owner: dev(1), byte_len: 128, sha256: [0xCD; 32] }),
        PeerMessage::ClipboardFetch { rev: 7, owner: dev(1) },
    ];

    for msg in samples {
        let frame = Frame::from(msg.clone());
        let bytes = frame.to_bytes();
        let (decoded_frame, used) = decode(&bytes).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(decoded_frame, frame);
        assert_eq!(PeerMessage::try_from(decoded_frame).unwrap(), msg);
    }
}

#[test]
fn legacy_and_transport_keepalive_frames_are_rejected_at_domain_boundary() {
    for legacy in [Frame::Hello { version: 1 }, Frame::Enter { serial: 1 }, Frame::Leave { serial: 1 }] {
        assert_eq!(PeerMessage::try_from(legacy), Err(WireConversionError::LegacyFrame));
    }
    for keepalive in [Frame::Ping { nonce: 11 }, Frame::Pong { nonce: 22 }] {
        assert_eq!(PeerMessage::try_from(keepalive), Err(WireConversionError::TransportKeepaliveFrame));
    }
}
