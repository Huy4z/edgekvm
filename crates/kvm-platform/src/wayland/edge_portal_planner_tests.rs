use super::*;
use kvm_event::DeviceId;
use kvm_layout::ScreenKind;
use kvm_layout::{Screen, outer_contour_segments};

fn screen(id: &str, x: i32, y: i32, w: i32, h: i32, scale_milli: u32) -> Screen {
    Screen { id: ScreenId::from(id), x, y, w, h, scale_milli, kind: ScreenKind::External }
}

fn group(screens: Vec<Screen>, primary: &str) -> DisplayGroup {
    DisplayGroup::new(DeviceId([1; 32]), ScreenId::from(primary), screens)
}

fn contour_barriers(group: &DisplayGroup) -> Vec<EdgePortalSegment> {
    outer_contour_segments(group)
        .iter()
        .enumerate()
        .map(|(i, seg)| EdgePortalSegment::from_contour(format!("edge-{i}"), seg))
        .collect()
}

fn segment(edge_id: &str, screen_id: &str, side: EdgeSide, x1: i32, y1: i32, x2: i32, y2: i32) -> EdgePortalSegment {
    EdgePortalSegment { edge_id: edge_id.into(), screen_id: ScreenId::from(screen_id), side, x1, y1, x2, y2 }
}

fn has_barrier(barriers: &[PortalEdgeSegment], side: EdgeSide, x1: i32, y1: i32, x2: i32, y2: i32) -> bool {
    barriers.iter().any(|b| b.side == side && (b.x1, b.y1, b.x2, b.y2) == (x1, y1, x2, y2))
}

#[test]
fn inverted_t_outer_contour_never_submits_inner_seam_barrier() {
    // 倒 T：上方外接屏压在底部主屏中间，内接缝 y=120, x∈[74,182)。
    let g = group(vec![screen("top", 74, 0, 108, 120, 1000), screen("bottom", 0, 120, 256, 144, 1000)], "bottom");
    let planned = plan_edge_portals(&g, &contour_barriers(&g));

    // 底部屏幕上缘被外接屏挡住的内接缝必须被拆分为左右两段外露共享边。
    assert!(has_barrier(&planned, EdgeSide::Top, 0, 120, 73, 120));
    assert!(has_barrier(&planned, EdgeSide::Top, 182, 120, 255, 120));
    assert!(!has_barrier(&planned, EdgeSide::Bottom, 74, 120, 181, 120));
    for b in &planned {
        assert!(
            !(b.side == EdgeSide::Top && b.y1 == 120 && b.x1 < 182 && b.x2 >= 74),
            "inner seam leaked into barrier {b:?}"
        );
        assert!(
            !(b.side == EdgeSide::Bottom && b.screen_id == ScreenId::from("top")),
            "top screen bottom edge is entirely an inner seam: {b:?}"
        );
    }
}

#[test]
fn malicious_inner_seam_candidates_are_filtered_and_split() {
    let g = group(vec![screen("top", 74, 0, 108, 120, 1000), screen("bottom", 0, 120, 256, 144, 1000)], "bottom");
    let seams = vec![
        // 精确覆盖底部屏幕内接缝段：必须全部丢弃。
        segment("seam-bottom", "bottom", EdgeSide::Top, 74, 120, 182, 120),
        // 精确覆盖上方屏幕下缘内接缝：必须丢弃。
        segment("seam-top", "top", EdgeSide::Bottom, 74, 120, 182, 120),
        // 整条底边横跨内接缝：必须拆成外露的两段。
        segment("span", "bottom", EdgeSide::Top, 0, 120, 256, 120),
    ];
    let planned = plan_edge_portals(&g, &seams);
    assert_eq!(planned.len(), 2);
    assert_eq!(
        planned.iter().map(|b| (b.x1, b.y1, b.x2, b.y2)).collect::<Vec<_>>(),
        vec![(0, 120, 73, 120), (182, 120, 255, 120)]
    );
    assert!(planned.iter().all(|b| b.edge_id == "span"));
    assert_eq!(planned[0].portal_id, 1);
    assert_eq!(planned[1].portal_id, 2);
}

#[test]
fn l_shape_outer_contour_excludes_vertical_inner_seam() {
    // L 形：左侧竖屏 (0,0,60,240) + 右下横屏 (60,160,200,80)，内接缝 x=60, y∈[160,240)。
    let g = group(vec![screen("left", 0, 0, 60, 240, 1000), screen("bottom", 60, 160, 200, 80, 1000)], "left");
    let planned = plan_edge_portals(&g, &contour_barriers(&g));
    assert!(has_barrier(&planned, EdgeSide::Right, 60, 0, 60, 159));
    assert!(!has_barrier(&planned, EdgeSide::Right, 60, 160, 60, 239));
    assert!(!planned.iter().any(|b| b.side == EdgeSide::Left && b.screen_id == ScreenId::from("bottom")));
    assert!(has_barrier(&planned, EdgeSide::Top, 60, 160, 259, 160));
}

#[test]
fn segments_are_clipped_and_converted_to_inclusive_portal_endpoints() {
    let g = group(vec![screen("main", 0, 0, 1920, 1080, 1000)], "main");
    let candidates = vec![
        segment("right", "main", EdgeSide::Right, 1920, 0, 1920, 2000),
        segment("top", "main", EdgeSide::Top, 0, 0, 1920, 0),
        segment("left-part", "main", EdgeSide::Left, 0, 10, 0, 20),
        // 错误侧坐标与未知屏幕都应被忽略。
        segment("bad-side", "main", EdgeSide::Right, 1919, 0, 1919, 10),
        segment("missing", "ghost", EdgeSide::Top, 0, 0, 10, 0),
    ];
    let planned = plan_edge_portals(&g, &candidates);
    assert_eq!(
        planned.iter().map(|b| (b.edge_id.as_str(), b.x1, b.y1, b.x2, b.y2)).collect::<Vec<_>>(),
        vec![("right", 1920, 0, 1920, 1079), ("top", 0, 0, 1919, 0), ("left-part", 0, 10, 0, 19),]
    );
}

#[test]
fn fractional_scaling_and_portrait_screen_use_logical_coordinates() {
    // 4K@150% 主屏 = 2560x1440；左侧 1080p 竖屏 = 1080x1920。
    let g = group(vec![screen("eDP-1", 0, 0, 2560, 1440, 1500), screen("DP-1", -1080, 0, 1080, 1920, 1000)], "eDP-1");
    let planned = plan_edge_portals(&g, &contour_barriers(&g));
    assert!(has_barrier(&planned, EdgeSide::Right, 2560, 0, 2560, 1439));
    assert!(has_barrier(&planned, EdgeSide::Bottom, 0, 1440, 2559, 1440));
    // 竖屏与横屏之间 x=0, y∈[0,1440) 是内接缝，禁止出现。
    assert!(!has_barrier(&planned, EdgeSide::Right, 0, 0, 0, 1439));
    assert!(!planned.iter().any(|b| b.side == EdgeSide::Left && b.screen_id == ScreenId::from("eDP-1")));
}

#[test]
fn anti_bounce_release_offsets_inward_for_all_four_edges() {
    let scr = screen("main", 100, 50, 1920, 1080, 1000);

    assert_eq!(anti_bounce_release(&scr, EdgeSide::Left, 90.0, 500.0), (102, 500));
    assert_eq!(anti_bounce_release(&scr, EdgeSide::Right, 2025.0, 500.0), (2018, 500));
    assert_eq!(anti_bounce_release(&scr, EdgeSide::Top, 500.0, 40.0), (500, 52));
    assert_eq!(anti_bounce_release(&scr, EdgeSide::Bottom, 500.0, 1135.0), (500, 1128));

    // 另一轴越界也被夹回屏内安全边距。
    assert_eq!(anti_bounce_release(&scr, EdgeSide::Left, -50.0, -100.0), (102, 52));
    assert_eq!(anti_bounce_release(&scr, EdgeSide::Right, 9999.0, 9999.0), (2018, 1128));

    // 偏移至少 2 逻辑像素。
    let (rx, ry) = anti_bounce_release_with_offset(&scr, EdgeSide::Bottom, 500.0, 1130.0, 5);
    assert_eq!((rx, ry), (500, 50 + 1080 - 5));
    assert_eq!(anti_bounce_release_with_offset(&scr, EdgeSide::Left, 100.0, 500.0, 1).0, 101);

    // 屏内中心坐标（如逃生热键/会话重置归还中心）必须原样保留，不得弹回 2px 边缘。
    for side in [EdgeSide::Left, EdgeSide::Right, EdgeSide::Top, EdgeSide::Bottom] {
        assert_eq!(anti_bounce_release(&scr, side, 1060.0, 590.0), (1060, 590));
    }
}

#[test]
fn barrier_zero_and_unknown_id_resolve_to_nearest_segment() {
    let barriers = vec![
        PortalEdgeSegment {
            portal_id: 1,
            edge_id: "right".into(),
            screen_id: ScreenId::from("main"),
            side: EdgeSide::Right,
            x1: 1920,
            y1: 0,
            x2: 1920,
            y2: 1079,
        },
        PortalEdgeSegment {
            portal_id: 2,
            edge_id: "top".into(),
            screen_id: ScreenId::from("main"),
            side: EdgeSide::Top,
            x1: 0,
            y1: 0,
            x2: 1919,
            y2: 0,
        },
    ];
    assert_eq!(resolve_triggered_portal(&barriers, 2, 0.0, 0.0).unwrap().edge_id, "top");
    assert_eq!(resolve_triggered_portal(&barriers, 0, 1925.0, 500.0).unwrap().edge_id, "right");
    assert_eq!(resolve_triggered_portal(&barriers, 99, 300.0, 1.0).unwrap().edge_id, "top");
    assert!(resolve_triggered_portal(&[], 0, 0.0, 0.0).is_none());
}

#[test]
fn activation_norm_pos_is_clamped_to_thousand() {
    let vertical = PortalEdgeSegment {
        portal_id: 1,
        edge_id: "right".into(),
        screen_id: ScreenId::from("main"),
        side: EdgeSide::Right,
        x1: 1920,
        y1: 100,
        x2: 1920,
        y2: 1099,
    };
    assert_eq!(activation_norm_pos_milli(&vertical, 2000.0, 100.0), 0);
    assert_eq!(activation_norm_pos_milli(&vertical, 2000.0, 1099.0), 1000);
    assert_eq!(activation_norm_pos_milli(&vertical, 2000.0, 100.0 + 999.0 / 2.0), 500);
    assert_eq!(activation_norm_pos_milli(&vertical, 2000.0, 500.0), 400);
    assert_eq!(activation_norm_pos_milli(&vertical, 2000.0, 5000.0), 1000);
}

#[test]
fn screen_local_to_desktop_global_applies_secondary_monitor_offset() {
    let g = group(
        vec![
            screen("primary", 0, 0, 1920, 1080, 1000),
            screen("right-high", 1920, -200, 2560, 1440, 1500),
            screen("left-portrait", -1080, 300, 1080, 1920, 1000),
        ],
        "primary",
    );
    assert_eq!(screen_local_to_desktop_global(&g, &ScreenId::from("primary"), 100, 200), (100, 200));
    assert_eq!(screen_local_to_desktop_global(&g, &ScreenId::from("right-high"), 10, 500), (1930, 300));
    assert_eq!(screen_local_to_desktop_global(&g, &ScreenId::from("left-portrait"), 20, 40), (-1060, 340));
    assert_eq!(screen_local_to_desktop_global(&g, &ScreenId::from("unknown"), 55, 66), (55, 66));

    // Release on secondary monitor must offset local coordinates into global space before anti-bounce clamping.
    let (gx, gy) = screen_local_to_desktop_global(&g, &ScreenId::from("right-high"), 2560, 720);
    let released =
        anti_bounce_release(g.screen(&ScreenId::from("right-high")).unwrap(), EdgeSide::Right, gx as f64, gy as f64);
    assert_eq!(released, (1920 + 2560 - 2, -200 + 720));
}
