//! 跨平台黄金夹具：Rust `kvm-layout` 与 `ui/canvas_geom.js` 共享同一份几何场景 JSON，
//! 双端分别断言共享边、拖拽磁吸落点与悬空/推开结果逐字段一致，防止两端几何口径漂移。
//!
//! 同一份夹具由 `scripts/test_canvas_geom.mjs` 在 Node ES 模块侧校验；修改 JSON 夹具后
//! 必须同时让 Rust 测试与 Node 脚本通过。

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use kvm_event::DeviceId;
use kvm_layout::{
    Axis, DisplayGroup, EdgeSide, LayoutConfig, PlacedGroup, Screen, ScreenId, ScreenKind, SharedEdge, SnapKind,
    compute_shared_edges, snap_and_resolve,
};
use serde_json::Value;

const FIXTURE: &str = include_str!("fixtures/canvas_geom_golden.json");

fn parse_key(hex: &str) -> DeviceId {
    let mut bytes = [0u8; 32];
    for (idx, byte) in bytes.iter_mut().enumerate() {
        let start = idx * 2;
        *byte = u8::from_str_radix(&hex[start..start + 2], 16).expect("64 位十六进制设备标识");
    }
    DeviceId(bytes)
}

fn hex_key(device_id: DeviceId) -> String {
    device_id.0.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn v_i32(value: &Value, key: &str) -> i32 {
    value.get(key).and_then(Value::as_i64).expect(key).try_into().expect("i32 范围内的整数字段")
}

fn parse_groups(devices: &Value) -> Vec<DisplayGroup> {
    devices
        .as_array()
        .expect("devices 数组")
        .iter()
        .map(|device| {
            let key = device.get("key").and_then(Value::as_str).expect("device.key");
            let screens: Vec<Screen> = device
                .get("screens")
                .and_then(Value::as_array)
                .expect("device.screens 数组")
                .iter()
                .map(|screen| Screen {
                    id: ScreenId::from(screen.get("id").and_then(Value::as_str).expect("screen.id")),
                    x: v_i32(screen, "x"),
                    y: v_i32(screen, "y"),
                    w: v_i32(screen, "w"),
                    h: v_i32(screen, "h"),
                    scale_milli: 1000,
                    kind: ScreenKind::Single,
                })
                .collect();
            let primary = screens.first().map(|screen| screen.id.clone()).unwrap_or_default();
            let mut group = DisplayGroup::new(parse_key(key), primary, screens);
            group.online = device.get("online").and_then(Value::as_bool).expect("device.online");
            group
        })
        .collect()
}

fn placements(devices: &Value) -> Vec<(i32, i32)> {
    devices.as_array().expect("devices 数组").iter().map(|device| (v_i32(device, "x"), v_i32(device, "y"))).collect()
}

/// 场景没有覆盖阈值时必须走生产默认 `LayoutConfig::default()`，以免共享夹具漏检默认值漂移。
fn parse_config(scenario: &Value) -> LayoutConfig {
    if scenario.get("usesDefaults").and_then(Value::as_bool) == Some(true) {
        return LayoutConfig::default();
    }
    let config = scenario.get("config").expect("scenario.config");
    LayoutConfig {
        min_overlap: v_i32(config, "min_overlap"),
        snap_distance: v_i32(config, "snap_distance"),
        corner_snap_limit: v_i32(config, "corner_snap_limit"),
        inward_offset: 2,
        touch_eps: v_i32(config, "touch_eps"),
    }
}

fn side_label(side: EdgeSide) -> &'static str {
    match side {
        EdgeSide::Left => "Left",
        EdgeSide::Right => "Right",
        EdgeSide::Top => "Top",
        EdgeSide::Bottom => "Bottom",
    }
}

fn assert_edges_match(edges: &[SharedEdge], expected: &Value, label: &str) {
    let expected = expected.as_array().expect("expectedSharedEdges 数组");
    assert_eq!(edges.len(), expected.len(), "{label}: shared edge count mismatch: {edges:?}");
    for (edge, exp) in edges.iter().zip(expected) {
        assert_eq!(edge.id, exp.get("id").and_then(Value::as_str).expect("edge.id"), "{label}: edge id");
        let vertical = edge.axis == Axis::Vertical;
        assert_eq!(vertical, exp.get("vertical").and_then(Value::as_bool).expect("edge.vertical"), "{label}: vertical");
        assert_eq!(edge.pos, v_i32(exp, "pos"), "{label}: pos");
        assert_eq!(
            (edge.x1, edge.y1, edge.x2, edge.y2, edge.length),
            (v_i32(exp, "x1"), v_i32(exp, "y1"), v_i32(exp, "x2"), v_i32(exp, "y2"), v_i32(exp, "length")),
            "{label}: edge geometry"
        );
        assert_eq!(
            hex_key(edge.a.device_id),
            exp.get("aDevice").and_then(Value::as_str).expect("aDevice"),
            "{label}: aDevice"
        );
        assert_eq!(
            edge.a.screen_id.as_str(),
            exp.get("aScreen").and_then(Value::as_str).expect("aScreen"),
            "{label}: aScreen"
        );
        assert_eq!(side_label(edge.a.side), exp.get("aSide").and_then(Value::as_str).expect("aSide"), "{label}: aSide");
        assert_eq!(
            hex_key(edge.b.device_id),
            exp.get("bDevice").and_then(Value::as_str).expect("bDevice"),
            "{label}: bDevice"
        );
        assert_eq!(
            edge.b.screen_id.as_str(),
            exp.get("bScreen").and_then(Value::as_str).expect("bScreen"),
            "{label}: bScreen"
        );
        assert_eq!(side_label(edge.b.side), exp.get("bSide").and_then(Value::as_str).expect("bSide"), "{label}: bSide");
    }
}

fn snap_kind_label(kind: Option<SnapKind>) -> Value {
    match kind {
        Some(SnapKind::Edge) => Value::String("Edge".to_string()),
        Some(SnapKind::Corner) => Value::String("Corner".to_string()),
        None => Value::Null,
    }
}

#[test]
fn rust_outputs_match_shared_canvas_geom_golden_fixture() {
    let root: Value = serde_json::from_str(FIXTURE).expect("golden fixture JSON");
    // 生产默认阈值直接与共享夹具 defaults 对比，逐项锁死默认值漂移
    // （即使场景输出恰好不变，snap_distance / corner_snap_limit / touch_eps 改动也会在此失败）。
    let defaults = root.get("defaults").expect("fixture.defaults");
    let production = LayoutConfig::default();
    assert_eq!(production.min_overlap, v_i32(defaults, "min_overlap"), "LayoutConfig::default().min_overlap");
    assert_eq!(production.snap_distance, v_i32(defaults, "snap_distance"), "LayoutConfig::default().snap_distance");
    assert_eq!(
        production.corner_snap_limit,
        v_i32(defaults, "corner_snap_limit"),
        "LayoutConfig::default().corner_snap_limit"
    );
    assert_eq!(production.touch_eps, v_i32(defaults, "touch_eps"), "LayoutConfig::default().touch_eps");
    assert_eq!(production.inward_offset, v_i32(defaults, "inward_offset"), "LayoutConfig::default().inward_offset");
    let scenarios = root.get("scenarios").and_then(Value::as_array).expect("scenarios 数组");
    assert!(!scenarios.is_empty());

    for scenario in scenarios {
        let name = scenario.get("name").and_then(Value::as_str).expect("scenario.name");
        let groups = parse_groups(scenario.get("devices").expect("scenario.devices"));
        let base_xy = placements(scenario.get("devices").expect("scenario.devices"));
        let config = parse_config(scenario);

        // 共享边期望值是「拖拽完成后的摆位」下的结果：无 snap 场景用 devices 的摆位，
        // 有 snap 场景用 expectedSnap 的最终落点覆盖被拖设备的位置。
        let mut placed_xy = base_xy.clone();
        let snap = scenario.get("snap").filter(|value| !value.is_null());
        let mut moving_idx = None;
        let mut current = (0, 0);
        let mut target = (0, 0);
        let mut expected_snap = None;
        let mut moving_key: Option<DeviceId> = None;
        if let Some(snap) = snap {
            let expected = scenario.get("expectedSnap").expect("expectedSnap");
            // 按真实设备 key 选定移动设备，而不是依赖数组下标。
            let key_hex = snap.get("deviceKey").and_then(Value::as_str).expect("snap.deviceKey");
            let key = parse_key(key_hex);
            let idx = groups
                .iter()
                .position(|group| group.device_id == key)
                .unwrap_or_else(|| panic!("{name}: moving device key {key_hex} not in devices"));
            let cur = snap.get("current").and_then(Value::as_array).expect("snap.current");
            let tgt = snap.get("target").and_then(Value::as_array).expect("snap.target");
            current = (cur[0].as_i64().expect("current.x") as i32, cur[1].as_i64().expect("current.y") as i32);
            target = (tgt[0].as_i64().expect("target.x") as i32, tgt[1].as_i64().expect("target.y") as i32);
            placed_xy[idx] = (v_i32(expected, "x"), v_i32(expected, "y"));
            // 保留 idx 供后续按位置筛选 others。
            moving_idx = Some(idx);
            moving_key = Some(key);
            expected_snap = Some(expected);
        }
        let placed: Vec<PlacedGroup<'_>> =
            groups.iter().zip(&placed_xy).map(|(group, &(x, y))| PlacedGroup::new(group, x, y)).collect();
        let edges = compute_shared_edges(&placed, &config);
        assert_edges_match(&edges, scenario.get("expectedSharedEdges").expect("expectedSharedEdges"), name);

        let (Some(moving_idx), Some(expected), Some(key)) = (moving_idx, expected_snap, moving_key) else {
            continue;
        };
        let others: Vec<PlacedGroup<'_>> =
            placed.iter().enumerate().filter(|(idx, _)| *idx != moving_idx).map(|(_, p)| *p).collect();

        let res = snap_and_resolve(&groups[moving_idx], current, target, &others, &config);
        assert_eq!(res.x, v_i32(expected, "x"), "{name}: snap x");
        assert_eq!(res.y, v_i32(expected, "y"), "{name}: snap y");
        assert_eq!(
            snap_kind_label(res.snapped),
            expected.get("snapped").cloned().expect("expectedSnap.snapped"),
            "{name}: snapped kind"
        );
        assert_eq!(
            res.detached,
            expected.get("detached").and_then(Value::as_bool).expect("expectedSnap.detached"),
            "{name}: detached"
        );
        assert_eq!(
            res.rejected,
            expected.get("rejected").and_then(Value::as_bool).expect("expectedSnap.rejected"),
            "{name}: rejected"
        );
        assert_eq!(
            res.resolved,
            expected.get("resolved").and_then(Value::as_bool).expect("expectedSnap.resolved"),
            "{name}: resolved"
        );
        // 移动设备共享边单独断言，避免仅比对整个工作区共享边时掩盖归属错误。
        assert_edges_match(
            &res.shared_edges,
            scenario.get("expectedMovingSharedEdges").expect("expectedMovingSharedEdges"),
            &format!("{name} (moving)"),
        );
        // 该结果必须与按 expectedSnap 位置重算的工作区共享边一致。
        assert_eq!(res.shared_edges.iter().filter(|e| e.involves(&key)).count(), res.shared_edge_count);
    }
}
