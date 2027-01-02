//! 配对通道编解码测试与业务通道隔离性测试。

use kvm_event::{DeviceId, OsKind};
use kvm_proto::{Frame, PairingFrame, ProtoError, SlowFrame, WireMember, decode, pairing};

fn device(seed: u8) -> DeviceId {
    DeviceId([seed; 32])
}

fn sample_member(seed: u8) -> WireMember {
    WireMember {
        device_id: device(seed),
        display_name: format!("device-{seed}"),
        revoked: seed == 9,
        last_addrs: vec!["192.168.1.20:24800".to_string()],
    }
}

fn samples() -> Vec<PairingFrame> {
    vec![
        PairingFrame::PairingHello {
            device_id: device(1),
            display_name: "ubuntu-desktop".to_string(),
            os_kind: OsKind::Linux,
            tcp_port: 24800,
        },
        PairingFrame::PairingConfirm { accepted: true },
        PairingFrame::PairingConfirm { accepted: false },
        PairingFrame::PairingComplete { accepted: true, members: vec![sample_member(1), sample_member(9)] },
        PairingFrame::PairingComplete { accepted: false, members: Vec::new() },
    ]
}

#[test]
fn every_pairing_frame_roundtrips() {
    for frame in samples() {
        let bytes = frame.to_bytes();
        let (back, used) = PairingFrame::decode(&bytes).unwrap();
        assert_eq!(back, frame);
        assert_eq!(used, bytes.len());
        let (back2, used2) = pairing::decode(&bytes).unwrap();
        assert_eq!(back2, frame);
        assert_eq!(used2, bytes.len());
    }
}

#[test]
fn every_os_kind_roundtrips() {
    for os_kind in [OsKind::Linux, OsKind::Windows, OsKind::Other] {
        let frame = PairingFrame::PairingHello {
            device_id: device(5),
            display_name: "device".to_string(),
            os_kind,
            tcp_port: 1,
        };
        let bytes = frame.to_bytes();
        assert_eq!(PairingFrame::decode(&bytes).unwrap(), (frame, bytes.len()));
    }
}

#[test]
fn pairing_frames_report_incomplete_for_every_truncation() {
    for frame in samples() {
        let bytes = frame.to_bytes();
        for cut in 0..bytes.len() {
            assert!(matches!(PairingFrame::decode(&bytes[..cut]), Err(ProtoError::Incomplete { .. })));
        }
    }
}

#[test]
fn pairing_codec_rejects_unknown_oversize_and_malformed_frames() {
    assert_eq!(pairing::decode_header([0x7F, 0, 0xFF, 0xFF]), Err(ProtoError::UnknownType(0x7F)));
    assert_eq!(pairing::decode(&[0x7F, 0, 0, 0]), Err(ProtoError::UnknownType(0x7F)));
    assert!(matches!(pairing::decode_header([0x42, 0, 0, 2]), Err(ProtoError::BadLength { ty: 0x42, len: 2 })));
    assert!(matches!(pairing::decode(&[0x42, 0, 0, 1, 2]), Err(ProtoError::InvalidValue(0x42))));
    assert!(matches!(pairing::decode(&[0x42, 0, 0, 0]), Err(ProtoError::BadLength { ty: 0x42, .. })));

    // 非法操作系统枚举值。
    let mut hello = PairingFrame::PairingHello {
        device_id: device(1),
        display_name: "ab".to_string(),
        os_kind: OsKind::Linux,
        tcp_port: 24800,
    }
    .to_bytes();
    let os_at = pairing::PAIRING_HEADER_LEN + 32 + 2 + 2;
    hello[os_at] = 0x7F;
    assert_eq!(PairingFrame::decode(&hello), Err(ProtoError::InvalidValue(0x41)));

    // 非法 UTF-8 设备名。
    let mut hello = PairingFrame::PairingHello {
        device_id: device(1),
        display_name: "ab".to_string(),
        os_kind: OsKind::Windows,
        tcp_port: 24800,
    }
    .to_bytes();
    hello[pairing::PAIRING_HEADER_LEN + 32 + 2] = 0xFF;
    assert_eq!(PairingFrame::decode(&hello), Err(ProtoError::InvalidValue(0x41)));

    // 分配表里有非法 bool。
    let mut complete = PairingFrame::PairingComplete { accepted: true, members: vec![sample_member(2)] }.to_bytes();
    let member_revoked_at = pairing::PAIRING_HEADER_LEN + 1 + 2 + 32 + 2 + "device-2".len();
    complete[member_revoked_at] = 3;
    assert_eq!(PairingFrame::decode(&complete), Err(ProtoError::InvalidValue(0x43)));

    // 过长的设备名编码会安全失败。
    let oversized = PairingFrame::PairingHello {
        device_id: device(1),
        display_name: "x".repeat(70_000),
        os_kind: OsKind::Other,
        tcp_port: 1,
    };
    assert!(oversized.to_bytes().is_empty());
}

#[test]
fn pairing_and_business_codecs_never_cross_decode() {
    for frame in samples() {
        let bytes = frame.to_bytes();
        assert!(matches!(decode(&bytes), Err(ProtoError::UnknownType(_))));
    }

    let business =
        Frame::PeerHello { version: 1, capabilities: 0, device_id: device(2), display_name: "peer".to_string() };
    assert!(matches!(PairingFrame::decode(&business.to_bytes()), Err(ProtoError::UnknownType(_))));

    let slow = SlowFrame::DataEnd { rev: 1 };
    assert!(matches!(
        PairingFrame::decode(&slow.to_bytes()),
        Err(ProtoError::Incomplete { .. } | ProtoError::BadLength { .. } | ProtoError::UnknownType(_))
    ));
    let pairing_bytes = PairingFrame::PairingConfirm { accepted: true }.to_bytes();
    assert!(SlowFrame::decode(&pairing_bytes).is_err());
}
