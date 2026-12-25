use super::*;
use kvm_layout::outer_contour_segments;

fn screen(id: &str, x: i32, y: i32, w: i32, h: i32, dpi: u32, primary: bool) -> PhysicalScreen {
    PhysicalScreen { id: ScreenId::from(id), x, y, w, h, dpi, primary }
}

#[test]
fn converts_mixed_dpi_screens_to_logical_visual_rects() {
    let main = screen("main", 0, 0, 1920, 1080, 96, true);
    let uhd = screen("uhd", 1920, 0, 3840, 2160, 144, false);
    assert_eq!(main.scale_milli(), 1000);
    assert_eq!(uhd.scale_milli(), 1500);
    assert_eq!(physical_to_logical_rect(&main, &main), Rect::new(0, 0, 1920, 1080));
    assert_eq!(physical_to_logical_rect(&uhd, &main), Rect::new(1920, 0, 2560, 1440));

    // 主屏在右侧 150%，左侧 1080p 100% 时负坐标逻辑原点仍然正确。
    let uhd_primary = screen("uhd", 0, 0, 3840, 2160, 144, true);
    let left = screen("left", -1920, 0, 1920, 1080, 96, false);
    assert_eq!(physical_to_logical_rect(&uhd_primary, &uhd_primary), Rect::new(0, 0, 2560, 1440));
    assert_eq!(physical_to_logical_rect(&left, &uhd_primary), Rect::new(-1920, 0, 1920, 1080));
}

#[test]
fn maps_logical_local_point_to_physical_pixels_with_clamping() {
    let uhd = screen("uhd", 1920, 0, 3840, 2160, 144, false);
    assert_eq!(logical_to_physical_local(&uhd, 0, 0), (0, 0));
    assert_eq!(logical_to_physical_local(&uhd, 1280, 720), (1920, 1080));
    assert_eq!(logical_to_physical_local(&uhd, 2560, 1440), (3839, 2159));
    assert_eq!(logical_to_physical_point(&uhd, 1280, 720), (3840, 1080));
}

#[test]
fn builds_display_group_with_scale_and_primary_kind() {
    let main = screen("main", 0, 0, 1920, 1080, 96, true);
    let uhd = screen("uhd", 1920, 0, 3840, 2160, 144, false);
    let group = build_display_group(DeviceId([5; 32]), &[uhd, main.clone()], 7).unwrap();
    assert_eq!(group.device_id, DeviceId([5; 32]));
    assert_eq!(group.display_rev, 7);
    assert_eq!(group.primary, main.id);
    assert_eq!(group.screens.len(), 2);
    let uhd_logical = group.screen(&ScreenId::from("uhd")).unwrap();
    assert_eq!((uhd_logical.x, uhd_logical.y, uhd_logical.w, uhd_logical.h), (1920, 0, 2560, 1440));
    assert_eq!(uhd_logical.scale_milli, 1500);
    assert_eq!(uhd_logical.kind, ScreenKind::External);
    let main_logical = group.screen(&ScreenId::from("main")).unwrap();
    assert_eq!(main_logical.kind, ScreenKind::Internal);
    assert!(build_display_group(DeviceId::default(), &[], 0).is_none());
}

#[test]
fn single_screen_group_uses_single_kind() {
    let solo = screen("solo", 0, 0, 1920, 1080, 96, true);
    let group = build_display_group(DeviceId([1; 32]), &[solo], 0).unwrap();
    assert_eq!(group.screens[0].kind, ScreenKind::Single);
}

#[test]
fn detects_inverted_t_outer_contour_and_ignores_internal_seam() {
    let top = screen("top", 200, -100, 200, 100, 96, false);
    let bottom = screen("bottom", 0, 0, 600, 200, 96, true);
    let group = build_display_group(DeviceId([3; 32]), &[top, bottom], 1).unwrap();
    let portals: Vec<EdgePortalSegment> = outer_contour_segments(&group)
        .iter()
        .enumerate()
        .map(|(idx, seg)| EdgePortalSegment::from_contour(format!("edge-{idx}"), seg))
        .collect();

    // 倒 T 凹槽左侧暴露的外轮廓横边：x=50 向上穿过 bottom 顶边。
    let hit = detect_outer_contour_edge_crossing(&portals, (50, 5), (50, -5)).unwrap();
    assert_eq!(hit.screen_id, ScreenId::from("bottom"));
    assert_eq!(hit.side, EdgeSide::Top);
    assert_eq!(hit.norm_pos_milli, 250);

    // x=300 处于两块屏幕的内部接缝，外轮廓不包含该段，绝不触发边缘跨屏。
    assert!(detect_outer_contour_edge_crossing(&portals, (300, 5), (300, -5)).is_none());

    // 向外（反向）移动不触发。
    assert!(detect_outer_contour_edge_crossing(&portals, (50, -5), (50, 5)).is_none());
}

#[test]
fn l_shape_right_edge_hit_uses_physical_coordinates() {
    let tall = screen("left", 0, 0, 60, 240, 96, true);
    let wide = screen("bottom", 60, 160, 200, 80, 96, false);
    let group = build_display_group(DeviceId([4; 32]), &[tall, wide], 1).unwrap();
    let portals: Vec<EdgePortalSegment> = outer_contour_segments(&group)
        .iter()
        .enumerate()
        .map(|(idx, seg)| EdgePortalSegment::from_contour(format!("edge-{idx}"), seg))
        .collect();
    let hit = detect_outer_contour_edge_crossing(&portals, (255, 200), (265, 200)).unwrap();
    assert_eq!(hit.screen_id, ScreenId::from("bottom"));
    assert_eq!(hit.side, EdgeSide::Right);
    assert_eq!(hit.norm_pos_milli, 500);
}

#[test]
fn converts_4k_150_percent_logical_portals_to_physical_coordinates() {
    let uhd = screen("uhd", 0, 0, 3840, 2160, 144, true);
    let logical_portals = vec![EdgePortalSegment {
        edge_id: "right-4k".into(),
        screen_id: ScreenId::from("uhd"),
        side: EdgeSide::Right,
        x1: 2560,
        y1: 0,
        x2: 2560,
        y2: 1440,
    }];
    let physical_portals = logical_edge_portals_to_physical(&[uhd], &logical_portals);
    assert_eq!(physical_portals.len(), 1);
    assert_eq!(physical_portals[0].x1, 3839);
    assert_eq!(physical_portals[0].x2, 3839);
    assert_eq!((physical_portals[0].y1, physical_portals[0].y2), (0, 2160));

    // Crossing physical x = 2560 (logical width) MUST NOT trigger on a 3840px wide 4K screen!
    assert!(detect_outer_contour_edge_crossing(&physical_portals, (2555, 1080), (2565, 1080)).is_none());

    // Pushing past the true physical right edge x = 3839 DOES trigger accurately!
    let hit = detect_outer_contour_edge_crossing(&physical_portals, (3839, 1080), (3840, 1080)).unwrap();
    assert_eq!(hit.edge_id, "right-4k");
    assert_eq!(hit.screen_id, ScreenId::from("uhd"));
    assert_eq!(hit.side, EdgeSide::Right);
    assert_eq!(hit.norm_pos_milli, 500);
}

#[test]
fn local_activity_throttle_rate_limits_mouse_move_reclaim() {
    let mut throttle = LocalActivityThrottle::new(Duration::from_millis(100));
    let t0 = Instant::now();
    assert!(throttle.should_emit(t0));
    assert!(!throttle.should_emit(t0 + Duration::from_millis(20)));
    assert!(!throttle.should_emit(t0 + Duration::from_millis(99)));
    assert!(throttle.should_emit(t0 + Duration::from_millis(100)));
    throttle.reset();
    assert!(throttle.should_emit(t0 + Duration::from_millis(105)));
}

#[test]
fn normalizes_negative_virtual_desktop_into_u16_range() {
    let vd = VirtualDesktop { x: -1920, y: -1080, w: 3840, h: 2160 };
    assert_eq!(virtual_desktop_absolute(&vd, -1920, -1080), (0, 0));
    assert_eq!(virtual_desktop_absolute(&vd, 1919, 1079), (65535, 65535));
    assert_eq!(virtual_desktop_absolute(&vd, 0, 0), (32776, 32783));
    assert_eq!(virtual_desktop_absolute(&vd, -960, -540), (16388, 16391));
    assert_eq!(virtual_desktop_absolute(&vd, -5000, 9000), (0, 65535));

    let small = VirtualDesktop { x: -100, y: -100, w: 201, h: 201 };
    assert_eq!(virtual_desktop_absolute(&small, -100, -100), (0, 0));
    assert_eq!(virtual_desktop_absolute(&small, 0, 0), (32768, 32768));
    assert_eq!(virtual_desktop_absolute(&small, 100, 100), (65535, 65535));
}

#[test]
fn offsets_released_cursor_inward_against_bounce() {
    let s = screen("main", 0, 0, 1920, 1080, 96, true);
    assert_eq!(offset_inward_from_edge(&s, EdgeSide::Right, 1919, 500, ANTI_BOUNCE_INWARD_PX), (1918, 500));
    assert_eq!(offset_inward_from_edge(&s, EdgeSide::Left, 0, 500, 0), (1, 500));
    assert_eq!(offset_inward_from_edge(&s, EdgeSide::Top, 500, 0, 2), (500, 2));
    assert_eq!(offset_inward_from_edge(&s, EdgeSide::Bottom, 500, 1079, 2), (500, 1078));
    assert_eq!(offset_inward_from_edge(&s, EdgeSide::Right, 100, 9999, 2), (100, 1079));
}
