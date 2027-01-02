//! 协议数据结构在本地控制接口与配置文件中的 JSON 序列化测试。

use kvm_core::{ClipboardRejectReason, ControlChannel, RevokeReason};
use kvm_event::{DeviceId, OsKind};
use kvm_layout::{EdgeSide, ScreenId, ScreenKind};
use kvm_proto::{WireDisplayGroup, WireGroupPlacement, WireMember, WireScreen};

#[test]
fn shared_wire_dtos_roundtrip_through_json() {
    let group = WireDisplayGroup {
        device_id: DeviceId([1; 32]),
        display_rev: 9,
        online: true,
        primary: ScreenId::from("main"),
        screens: vec![WireScreen {
            id: ScreenId::from("main"),
            x: 0,
            y: -120,
            w: 1920,
            h: 1080,
            scale_milli: 1500,
            kind: ScreenKind::Internal,
        }],
    };
    let json = serde_json::to_string(&group).unwrap();
    assert_eq!(serde_json::from_str::<WireDisplayGroup>(&json).unwrap(), group);

    let placement = WireGroupPlacement { device_id: DeviceId([2; 32]), x: -1920, y: 40 };
    let json = serde_json::to_string(&placement).unwrap();
    assert_eq!(serde_json::from_str::<WireGroupPlacement>(&json).unwrap(), placement);

    let member = WireMember {
        device_id: DeviceId([3; 32]),
        display_name: "laptop".to_string(),
        revoked: false,
        last_addrs: vec!["192.168.1.2:24800".to_string()],
    };
    let json = serde_json::to_string(&member).unwrap();
    assert_eq!(serde_json::from_str::<WireMember>(&json).unwrap(), member);
}

#[test]
fn wire_enums_roundtrip_through_json() {
    fn json_roundtrip<T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug>(value: T) {
        let json = serde_json::to_string(&value).unwrap();
        assert_eq!(serde_json::from_str::<T>(&json).unwrap(), value);
    }

    for kind in [ScreenKind::Internal, ScreenKind::External, ScreenKind::Single, ScreenKind::Other] {
        json_roundtrip(kind);
    }

    for side in [EdgeSide::Left, EdgeSide::Right, EdgeSide::Top, EdgeSide::Bottom] {
        json_roundtrip(side);
    }
    for channel in [ControlChannel::Pointer, ControlChannel::Keyboard] {
        json_roundtrip(channel);
    }
    for reason in [
        RevokeReason::Preempted,
        RevokeReason::LocalActivity,
        RevokeReason::EscapeHotkey,
        RevokeReason::Disconnected,
        RevokeReason::Disabled,
    ] {
        json_roundtrip(reason);
    }
    for os in [OsKind::Linux, OsKind::Windows, OsKind::Other] {
        json_roundtrip(os);
    }
    for reason in [
        ClipboardRejectReason::TooLarge,
        ClipboardRejectReason::Disabled,
        ClipboardRejectReason::NotFound,
        ClipboardRejectReason::Busy,
    ] {
        json_roundtrip(reason);
    }
}
