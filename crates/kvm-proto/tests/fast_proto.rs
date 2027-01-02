//! 快通道新版帧的公开边界测试：往返、截断、越界与畸形输入拒绝。

use kvm_core::{ControlChannel, RevokeReason};
use kvm_event::DeviceId;
use kvm_layout::{EdgeSide, ScreenId, ScreenKind};
use kvm_proto::{
    ALPN_BUSINESS, ALPN_PAIRING, ChannelRole, DEFAULT_CLIPBOARD_MAX_BYTES, Frame, HEADER_LEN, MAX_FAST_FRAME_PAYLOAD,
    MAX_SLOW_CHUNK_LEN, PROTOCOL_VERSION, ProtoError, WireDisplayGroup, WireGroupPlacement, WireMember, WireScreen,
    decode, decode_header,
};

fn device(seed: u8) -> DeviceId {
    DeviceId([seed; 32])
}

fn screen(id: &str, x: i32, y: i32, w: i32, h: i32) -> WireScreen {
    WireScreen { id: ScreenId::from(id), x, y, w, h, scale_milli: 1500, kind: ScreenKind::External }
}

fn member(seed: u8, name: &str, revoked: bool) -> WireMember {
    WireMember {
        device_id: device(seed),
        display_name: name.to_string(),
        revoked,
        last_addrs: vec!["192.168.1.10:24800".to_string(), "192.168.1.11:24800".to_string()],
    }
}

fn new_fast_samples() -> Vec<Frame> {
    let group = WireDisplayGroup {
        device_id: device(2),
        display_rev: 12,
        online: true,
        primary: ScreenId::from("main"),
        screens: vec![
            screen("main", 0, 0, 1920, 1080),
            WireScreen {
                id: ScreenId::from("portrait"),
                x: -1080,
                y: 0,
                w: 1080,
                h: 1920,
                scale_milli: 1000,
                kind: ScreenKind::Internal,
            },
        ],
    };
    vec![
        Frame::PeerHello {
            version: PROTOCOL_VERSION,
            capabilities: 0xA5A5_5A5A_1234_5678,
            device_id: device(1),
            display_name: "ubuntu-laptop".to_string(),
        },
        Frame::PointerEnter {
            serial: 7,
            target_screen: ScreenId::from("main"),
            entry_edge: EdgeSide::Left,
            norm_pos_milli: 500,
        },
        Frame::PointerLeave { serial: 8 },
        Frame::FocusAcquire { serial: 9, target_screen: ScreenId::from("portrait") },
        Frame::FocusRelease { serial: 10 },
        Frame::ControlRevoked { channel: ControlChannel::Keyboard, serial: 11, reason: RevokeReason::EscapeHotkey },
        Frame::Handoff {
            target_device: device(3),
            target_screen: ScreenId::from("right"),
            entry_edge: EdgeSide::Right,
            norm_pos_milli: 250,
        },
        Frame::DisplayGroupUpdate(group),
        Frame::LayoutSnapshot {
            rev: 42,
            author_id: device(4),
            groups: vec![
                WireGroupPlacement { device_id: device(1), x: 0, y: 0 },
                WireGroupPlacement { device_id: device(2), x: 1920, y: -120 },
            ],
        },
        Frame::LayoutDigest { rev: 42, author_id: device(4), sha256: [0x5A; 32] },
        Frame::LayoutRequest,
        Frame::MembershipSync {
            rev: 5,
            author_id: device(2),
            members: vec![member(1, "laptop", false), member(3, "old-machine", true)],
        },
        Frame::ClipboardOffer { rev: 77, owner: device(1), byte_len: 4 * 1024 * 1024, sha256: [0x33; 32] },
        Frame::ClipboardFetch { rev: 77, owner: device(1) },
    ]
}

#[test]
fn protocol_constants_match_contract() {
    assert_eq!(ALPN_BUSINESS, b"edgekvm/1");
    assert_eq!(ALPN_PAIRING, b"edgekvm-pair/1");
    assert_eq!(DEFAULT_CLIPBOARD_MAX_BYTES, 4 * 1024 * 1024);
    assert_eq!(MAX_FAST_FRAME_PAYLOAD, 65_535);
    assert_eq!(MAX_SLOW_CHUNK_LEN, 65_535);
    assert_eq!(ChannelRole::FastControl.as_u8(), 1);
    assert_eq!(ChannelRole::SlowData.as_u8(), 2);
    assert_eq!(ChannelRole::from_byte(1), Some(ChannelRole::FastControl));
    assert_eq!(ChannelRole::from_byte(2), Some(ChannelRole::SlowData));
    assert_eq!(ChannelRole::from_byte(0), None);
    assert_eq!(ChannelRole::from_byte(3), None);
}

#[test]
fn every_new_fast_frame_roundtrips() {
    for frame in new_fast_samples() {
        let bytes = frame.to_bytes();
        let (back, used) = decode(&bytes).unwrap();
        assert_eq!(back, frame);
        assert_eq!(used, bytes.len());
    }
}

#[test]
fn new_fast_frames_are_empty_for_layout_request_and_reject_truncation() {
    let layout_request = Frame::LayoutRequest.to_bytes();
    assert_eq!(layout_request.len(), HEADER_LEN);

    for frame in new_fast_samples() {
        let bytes = frame.to_bytes();
        for cut in 0..bytes.len() {
            assert!(matches!(decode(&bytes[..cut]), Err(ProtoError::Incomplete { .. })), "cut={cut} frame={frame:?}");
        }
    }
}

#[test]
fn oversize_and_malformed_fast_frames_are_rejected() {
    // 固定长度帧在帧头阶段就拒绝超长声明。
    assert!(matches!(decode_header([0x13, 0, 0xFF, 0xFF]), Err(ProtoError::BadLength { ty: 0x13, .. })));
    // LayoutRequest 的负载必须为空。
    assert!(matches!(decode(&[0x2A, 0, 0, 1, 0]), Err(ProtoError::BadLength { ty: 0x2A, len: 1 })));
    // 未知类型在帧头阶段即被拒绝（即使声明了 65 KiB 负载也不预分配）。
    assert_eq!(decode_header([0x7F, 0, 0xFF, 0xFF]), Err(ProtoError::UnknownType(0x7F)));
    assert_eq!(decode(&[0x7F, 0, 0, 0]), Err(ProtoError::UnknownType(0x7F)));

    // 非法枚举值（ControlRevoked.channel）。
    let mut bytes =
        Frame::ControlRevoked { channel: ControlChannel::Pointer, serial: 1, reason: RevokeReason::Preempted }
            .to_bytes();
    bytes[HEADER_LEN] = 0x7F;
    assert_eq!(decode(&bytes), Err(ProtoError::InvalidValue(0x25)));

    // 非法布尔值（PeerHello 之后没有 bool，用 MembershipSync.member.revoked 测试）。
    let mut bytes =
        Frame::MembershipSync { rev: 1, author_id: device(1), members: vec![member(2, "peer", false)] }.to_bytes();
    // payload: rev(8) + author(32) + count(2) + device(32) + name_len(2) + name(4) + revoked(1)
    let revoked_at = HEADER_LEN + 8 + 32 + 2 + 32 + 2 + "peer".len();
    bytes[revoked_at] = 2;
    assert_eq!(decode(&bytes), Err(ProtoError::InvalidValue(0x2B)));

    // 非法 UTF-8 屏幕名。
    let mut bytes = Frame::FocusAcquire { serial: 1, target_screen: ScreenId::from("ab") }.to_bytes();
    let name_at = HEADER_LEN + 4 + 2;
    bytes[name_at] = 0xFF;
    assert_eq!(decode(&bytes), Err(ProtoError::InvalidValue(0x23)));

    // 多余尾部字节。
    let mut bytes = Frame::PointerLeave { serial: 1 }.to_bytes();
    bytes.extend_from_slice(&[0]);
    bytes[2..4].copy_from_slice(&5u16.to_be_bytes());
    assert!(matches!(decode(&bytes), Err(ProtoError::BadLength { ty: 0x22, .. })));

    // 字符串过长时编码安全回滚且不写入任何字节。
    let huge = Frame::FocusAcquire { serial: 1, target_screen: ScreenId::from("x".repeat(70_000)) };
    assert!(huge.to_bytes().is_empty());
    let mut out = vec![0xAA];
    assert!(huge.try_encode(&mut out).is_err());
    assert_eq!(out, vec![0xAA]);
}
