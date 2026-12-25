#![allow(dead_code)]

use kvm_layout::{DisplayGroup, LayoutConfig, PlacedGroup, Screen, SharedEdge};
use kvm_proto::{DeviceId, EdgeSide, ScreenId, ScreenKind};

pub fn dev(n: u8) -> DeviceId {
    DeviceId([n; 32])
}

pub fn screen(id: &str, x: i32, y: i32, w: i32, h: i32) -> Screen {
    Screen { id: ScreenId::from(id), x, y, w, h, scale_milli: 1000, kind: ScreenKind::Single }
}

pub fn screen_typed(id: &str, x: i32, y: i32, w: i32, h: i32, scale_milli: u32, kind: ScreenKind) -> Screen {
    Screen { id: ScreenId::from(id), x, y, w, h, scale_milli, kind }
}

pub fn group(n: u8, screens: Vec<Screen>) -> DisplayGroup {
    let primary = screens.first().map(|s| s.id.clone()).unwrap_or_default();
    DisplayGroup::new(dev(n), primary, screens)
}

pub fn group_online(n: u8, online: bool, screens: Vec<Screen>) -> DisplayGroup {
    let mut g = group(n, screens);
    g.online = online;
    g
}

pub fn placed<'a>(g: &'a DisplayGroup, x: i32, y: i32) -> PlacedGroup<'a> {
    PlacedGroup::new(g, x, y)
}

pub fn cfg() -> LayoutConfig {
    LayoutConfig::default()
}

pub fn edge_between(edges: &[SharedEdge], a: DeviceId, b: DeviceId) -> Option<&SharedEdge> {
    edges.iter().find(|e| (e.a.device_id == a && e.b.device_id == b) || (e.a.device_id == b && e.b.device_id == a))
}

pub fn side_between(edge: &SharedEdge, device: DeviceId) -> EdgeSide {
    if edge.a.device_id == device { edge.a.side } else { edge.b.side }
}
