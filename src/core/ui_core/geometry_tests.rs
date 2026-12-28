use super::*;

fn z(id: i32, x: f32, y: f32, w: f32, h: f32) -> ZoneRect {
    ZoneRect::new(id, x, y, w, h, 0)
}

#[test]
fn snap_percent_snaps_within_tolerance() {
    let points = [25.0, 50.0, 75.0];
    assert_eq!(snap_percent(24.2, &points, 1.5), 25.0);
    assert_eq!(snap_percent(51.0, &points, 1.5), 50.0);
    assert_eq!(snap_percent(74.0, &points, 1.5), 75.0);
    assert_eq!(snap_percent(40.0, &points, 1.5), 40.0);
    assert_eq!(snap_percent(50.0, &points, 0.0), 50.0);
}

#[test]
fn shared_boundaries_detect_vertical_divider() {
    let zones = [z(1, 0.0, 0.0, 50.0, 100.0), z(2, 50.0, 0.0, 50.0, 100.0)];
    let boundaries = find_shared_boundaries(&zones, 1.5);
    assert_eq!(
        boundaries,
        vec![SharedBoundary::Vertical {
            at: 50.0,
            start: 0.0,
            end: 100.0
        }]
    );
}

#[test]
fn shared_boundaries_detect_2x2_grid() {
    let zones = [
        z(1, 0.0, 0.0, 50.0, 50.0),
        z(2, 50.0, 0.0, 50.0, 50.0),
        z(3, 0.0, 50.0, 50.0, 50.0),
        z(4, 50.0, 50.0, 50.0, 50.0),
    ];
    let boundaries = find_shared_boundaries(&zones, 1.5);
    assert!(boundaries.contains(&SharedBoundary::Vertical {
        at: 50.0,
        start: 0.0,
        end: 100.0
    }));
    assert!(boundaries.contains(&SharedBoundary::Horizontal {
        at: 50.0,
        start: 0.0,
        end: 100.0
    }));
}

#[test]
fn shared_boundaries_tolerate_small_gap() {
    let zones = [z(1, 0.0, 0.0, 49.5, 100.0), z(2, 50.0, 0.0, 50.0, 100.0)];
    let boundaries = find_shared_boundaries(&zones, 1.5);
    assert_eq!(boundaries.len(), 1);
    assert_eq!(boundaries[0].position(), 49.5);
}

#[test]
fn shared_boundaries_ignore_outer_edges() {
    let zones = [z(1, 0.0, 0.0, 100.0, 100.0)];
    assert!(find_shared_boundaries(&zones, 1.5).is_empty());
}

#[test]
fn resize_boundary_moves_both_sides() {
    let zones = [z(1, 0.0, 0.0, 50.0, 100.0), z(2, 50.0, 0.0, 50.0, 100.0)];
    let boundary = SharedBoundary::Vertical {
        at: 50.0,
        start: 0.0,
        end: 100.0,
    };
    let result = resize_boundary(&zones, &boundary, 60.0, 15.0, 1.5).expect("result");
    assert_eq!(result.at, 60.0);
    let change = |id: i32| {
        result
            .changes
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, r)| *r)
    };
    assert_eq!(
        change(1),
        Some(RectPct {
            x: 0.0,
            y: 0.0,
            w: 60.0,
            h: 100.0
        })
    );
    assert_eq!(
        change(2),
        Some(RectPct {
            x: 60.0,
            y: 0.0,
            w: 40.0,
            h: 100.0
        })
    );
}

#[test]
fn resize_boundary_clamps_to_min_pct() {
    let zones = [z(1, 0.0, 0.0, 50.0, 100.0), z(2, 50.0, 0.0, 50.0, 100.0)];
    let boundary = SharedBoundary::Vertical {
        at: 50.0,
        start: 0.0,
        end: 100.0,
    };
    let high = resize_boundary(&zones, &boundary, 95.0, 15.0, 1.5).expect("result");
    assert_eq!(high.at, 85.0);
    let low = resize_boundary(&zones, &boundary, 5.0, 15.0, 1.5).expect("result");
    assert_eq!(low.at, 15.0);
}

#[test]
fn lone_zone_gets_four_outer_handles() {
    let zones = [z(1, 0.0, 0.0, 100.0, 100.0)];
    let boundaries = find_shared_boundaries(&zones, 1.5);
    let handles = zone_edge_handles(&zones, &boundaries, 1.5);
    assert_eq!(handles.len(), 4);
    let mut kinds: Vec<String> = handles
        .iter()
        .map(|h| {
            format!(
                "{}:{}",
                match h.axis {
                    Axis2::V => "v",
                    Axis2::H => "h",
                },
                match h.edge {
                    Edge::Low => "low",
                    Edge::High => "high",
                }
            )
        })
        .collect();
    kinds.sort();
    assert_eq!(kinds, vec!["h:high", "h:low", "v:high", "v:low"]);
    assert!(handles.iter().all(|h| h.zone_id == 1));
}

#[test]
fn shared_edges_excluded_from_outer_handles() {
    let zones = [z(1, 0.0, 0.0, 50.0, 100.0), z(2, 50.0, 0.0, 50.0, 100.0)];
    let boundaries = find_shared_boundaries(&zones, 1.5);
    let handles = zone_edge_handles(&zones, &boundaries, 1.5);
    assert_eq!(handles.len(), 6);
    assert!(!handles
        .iter()
        .any(|h| h.zone_id == 1 && h.axis == Axis2::V && h.at == 50.0));
    assert!(!handles
        .iter()
        .any(|h| h.zone_id == 2 && h.axis == Axis2::V && h.at == 50.0));
    assert!(handles
        .iter()
        .any(|h| h.zone_id == 1 && h.axis == Axis2::V && h.at == 0.0));
    assert!(handles
        .iter()
        .any(|h| h.zone_id == 2 && h.axis == Axis2::V && h.at == 100.0));
}

#[test]
fn resize_zone_edge_cases() {
    let single = z(1, 0.0, 0.0, 100.0, 100.0);
    assert_eq!(
        resize_zone_edge(&single, Axis2::V, Edge::High, 60.0, 15.0, &[], 1.5),
        Some(RectPct {
            x: 0.0,
            y: 0.0,
            w: 60.0,
            h: 100.0
        })
    );
    assert_eq!(
        resize_zone_edge(&single, Axis2::V, Edge::High, 140.0, 15.0, &[], 1.5).map(|r| r.w),
        Some(100.0)
    );
    assert_eq!(
        resize_zone_edge(&single, Axis2::V, Edge::Low, 40.0, 15.0, &[], 1.5),
        Some(RectPct {
            x: 40.0,
            y: 0.0,
            w: 60.0,
            h: 100.0
        })
    );
    // min_pct on every edge
    assert_eq!(
        resize_zone_edge(&single, Axis2::V, Edge::High, 5.0, 15.0, &[], 1.5).map(|r| r.w),
        Some(15.0)
    );
    assert_eq!(
        resize_zone_edge(&single, Axis2::V, Edge::Low, 95.0, 15.0, &[], 1.5).map(|r| (r.x, r.w)),
        Some((85.0, 15.0))
    );
    assert_eq!(
        resize_zone_edge(&single, Axis2::H, Edge::High, 5.0, 15.0, &[], 1.5).map(|r| r.h),
        Some(15.0)
    );
    assert_eq!(
        resize_zone_edge(&single, Axis2::H, Edge::Low, 95.0, 15.0, &[], 1.5).map(|r| (r.y, r.h)),
        Some((85.0, 15.0))
    );
    // snapping
    assert_eq!(
        resize_zone_edge(
            &single,
            Axis2::V,
            Edge::High,
            74.0,
            15.0,
            &[25.0, 50.0, 75.0],
            1.5
        )
        .map(|r| r.w),
        Some(75.0)
    );
}

#[test]
fn move_zone_clamps_to_work_area() {
    let zone = RectPct {
        x: 40.0,
        y: 40.0,
        w: 50.0,
        h: 50.0,
    };
    assert_eq!(
        move_zone(&zone, 30.0, 30.0),
        RectPct {
            x: 50.0,
            y: 50.0,
            w: 50.0,
            h: 50.0
        }
    );
    assert_eq!(
        move_zone(
            &RectPct {
                x: 10.0,
                y: 10.0,
                w: 50.0,
                h: 50.0
            },
            -30.0,
            -30.0
        ),
        RectPct {
            x: 0.0,
            y: 0.0,
            w: 50.0,
            h: 50.0
        }
    );
}

#[test]
fn snap_rect_to_grid_enforces_minimum() {
    let rect = rect_from_points((9.0, 9.0), (20.0, 20.0));
    let snapped = snap_rect_to_grid(&rect, 12, 8, 15.0);
    assert!((snapped.x - 100.0 / 12.0).abs() < 1e-4);
    assert!((snapped.y - 12.5).abs() < 1e-4);
    assert!(snapped.w >= 15.0);
    assert!(snapped.h >= 15.0);
}

#[test]
fn clamp_split_ratio_cases() {
    let zone = RectPct {
        x: 0.0,
        y: 0.0,
        w: 40.0,
        h: 40.0,
    };
    assert!((clamp_split_ratio(&zone, SplitAxis::X, 0.5, 15.0) - 0.5).abs() < 1e-5);
    assert!((clamp_split_ratio(&zone, SplitAxis::X, 0.01, 15.0) - 0.375).abs() < 1e-5);
    assert!((clamp_split_ratio(&zone, SplitAxis::X, 0.99, 15.0) - 0.625).abs() < 1e-5);

    let wide = RectPct {
        x: 0.0,
        y: 0.0,
        w: 100.0,
        h: 100.0,
    };
    assert_eq!(clamp_split_ratio(&wide, SplitAxis::X, 0.01, 15.0), 0.15);
    assert_eq!(clamp_split_ratio(&wide, SplitAxis::X, 0.99, 15.0), 0.85);
}

#[test]
fn first_free_cell_finds_open_cell() {
    let cell = first_free_cell(&[z(1, 0.0, 0.0, 50.0, 100.0)], 12, 8, 15.0);
    assert!(cell.x >= 50.0);
    assert!(cell.x + cell.w <= 100.0);
}

#[test]
fn blank_zone_matches_backend_defaults() {
    let zone = blank_zone(
        RectPct {
            x: 10.0,
            y: 20.0,
            w: 30.0,
            h: 40.0,
        },
        "New zone",
    );
    assert_eq!(zone.id, 0);
    assert_eq!(zone.label, "New zone");
    assert_eq!((zone.x, zone.y, zone.w, zone.h), (10.0, 20.0, 30.0, 40.0));
    // `Zone::default().key_delay` must round-trip through the DTO default.
    assert_eq!(
        zone.key_delay,
        ZoneDto::from(&crate::core::config::Zone::default()).key_delay
    );
    assert!(zone.launcher_show_console);
}

#[test]
fn stage_fit_letterboxes_and_roundtrips() {
    // 16:9 stage inside a square container: width-limited? No: height is
    // the constraint for a wide stage in a square box.
    let stage = StageGeometry::fit(1000.0, 1000.0, 1920, 1080);
    assert!((stage.width - 1000.0).abs() < 1e-3);
    assert!((stage.height - 562.5).abs() < 1e-3);
    assert!((stage.origin_y - (1000.0 - 562.5) / 2.0).abs() < 1e-3);

    let (px, py) = stage.pct_to_px(50.0, 50.0);
    assert!((px - 500.0).abs() < 1e-3);
    assert!((py - 500.0).abs() < 1e-3);
    let (x, y) = stage.px_to_pct(px, py);
    assert!((x - 50.0).abs() < 1e-4);
    assert!((y - 50.0).abs() < 1e-4);

    // Outside the stage clamps to the work area.
    let (cx, cy) = stage.px_to_pct(-50.0, 100000.0);
    assert_eq!((cx, cy), (0.0, 100.0));
}

#[test]
fn zone_rect_from_dto_copies_gap() {
    let dto = ZoneDto {
        id: 5,
        gap: 13,
        x: 10.0,
        ..Default::default()
    };
    let rect = ZoneRect::from(&dto);
    assert_eq!(rect.gap, 13);
    assert_eq!(rect.id, 5);
    assert_eq!(rect.x, 10.0);
    // blank_zone (wizard/canvas-created zones) defaults gap to 0.
    let blank = blank_zone(
        RectPct {
            x: 0.0,
            y: 0.0,
            w: 50.0,
            h: 100.0,
        },
        "New",
    );
    assert_eq!(blank.gap, 0);
}

/// Task 3.2 regression (#30): gap preview insets must be the real
/// pixel gap converted per-axis (gap 8px on 1920x1080 → x inset
/// 4/1920*100 ≈ 0.2083%, y inset 4/1080*100 ≈ 0.3704%), not the old
/// percent-space `gap/2` (4% on both axes). Work-area edges inset by
/// the full gap, mirroring `engine_core::zone_pixels`.
#[test]
fn gap_inset_rect_converts_pixels_per_axis_and_matches_worker_edges() {
    let approx = |a: f32, b: f32| (a - b).abs() < 1e-4;

    // Interior zone: half-gap (4px) per side, per-axis percent.
    let interior = ZoneRect::new(1, 25.0, 25.0, 50.0, 50.0, 8);
    let r = gap_inset_rect(&interior, 8, 1920, 1080);
    assert!(approx(r.x, 25.0 + 4.0 / 1920.0 * 100.0), "x={}", r.x);
    assert!(approx(r.y, 25.0 + 4.0 / 1080.0 * 100.0), "y={}", r.y);
    assert!(approx(r.w, 50.0 - 8.0 / 1920.0 * 100.0), "w={}", r.w);
    assert!(approx(r.h, 50.0 - 8.0 / 1080.0 * 100.0), "h={}", r.h);
    // Non-square work area: axes differ (old formula gave 4% both).
    assert!((r.x - 25.0 - (r.y - 25.0)).abs() > 0.1);

    // Left-edge zone: full 8px on the left, half (4px) on the right;
    // top/bottom interior here.
    let edge = ZoneRect::new(2, 0.0, 25.0, 50.0, 50.0, 8);
    let r = gap_inset_rect(&edge, 8, 1920, 1080);
    assert!(approx(r.x, 8.0 / 1920.0 * 100.0), "x={}", r.x);
    assert!(approx(r.w, 50.0 - 12.0 / 1920.0 * 100.0), "w={}", r.w);
    assert!(approx(r.y, 25.0 + 4.0 / 1080.0 * 100.0), "y={}", r.y);

    // Gap 0 → rect unchanged.
    let r = gap_inset_rect(&interior, 0, 1920, 1080);
    assert_eq!(
        r,
        RectPct {
            x: 25.0,
            y: 25.0,
            w: 50.0,
            h: 50.0
        }
    );

    // Large gap on a tiny zone/work area clamps at 0, never inverts.
    let tiny = ZoneRect::new(3, 40.0, 40.0, 10.0, 10.0, 20);
    let r = gap_inset_rect(&tiny, 20, 100, 100);
    assert_eq!(r.w, 0.0);
    assert_eq!(r.h, 0.0);
}

/// Task 3.3: keyboard nudge/resize math — stage clamps and minimum
/// zone size are honoured on every edge.
#[test]
fn nudged_and_resized_rects_clamp_to_stage_and_min_size() {
    let r = RectPct {
        x: 10.0,
        y: 10.0,
        w: 20.0,
        h: 20.0,
    };
    // Nudge: plain move, then clamped at the stage edges.
    assert_eq!(
        nudged_rect(r, KEYBOARD_STEP_PCT, 0.0),
        RectPct { x: 11.0, ..r }
    );
    assert_eq!(nudged_rect(r, -100.0, 0.0).x, 0.0);
    assert_eq!(nudged_rect(r, 0.0, 100.0).y, 80.0, "y clamps to 100-h");

    // ResizeLeft shrinks from the left edge; ResizeRight grows right.
    assert_eq!(
        resized_rect(r, ResizeEdge::Left, 1.0, 5.0, 5.0),
        RectPct {
            x: 11.0,
            w: 19.0,
            ..r
        }
    );
    assert_eq!(
        resized_rect(r, ResizeEdge::Right, 1.0, 5.0, 5.0),
        RectPct { w: 21.0, ..r }
    );
    // ResizeTop shrinks from the top; ResizeBottom grows downward.
    assert_eq!(
        resized_rect(r, ResizeEdge::Top, 1.0, 5.0, 5.0),
        RectPct {
            y: 11.0,
            h: 19.0,
            ..r
        }
    );
    assert_eq!(
        resized_rect(r, ResizeEdge::Bottom, 1.0, 5.0, 5.0),
        RectPct { h: 21.0, ..r }
    );

    // Minimum size: shrinking stops at min_w/min_h.
    let small = RectPct {
        x: 10.0,
        y: 10.0,
        w: 6.0,
        h: 6.0,
    };
    assert_eq!(resized_rect(small, ResizeEdge::Left, 5.0, 5.0, 5.0).w, 5.0);
    assert_eq!(resized_rect(small, ResizeEdge::Top, 5.0, 5.0, 5.0).h, 5.0);

    // Stage edge: growing stops at 100.
    let at_edge = RectPct {
        x: 90.0,
        y: 90.0,
        w: 10.0,
        h: 10.0,
    };
    assert_eq!(
        resized_rect(at_edge, ResizeEdge::Right, 5.0, 5.0, 5.0).w,
        10.0
    );
    assert_eq!(
        resized_rect(at_edge, ResizeEdge::Bottom, 5.0, 5.0, 5.0).h,
        10.0
    );
}

#[test]
fn stage_fit_preserves_aspect_at_common_resolutions() {
    // 4K, QHD, FHD and a small laptop panel, with the real work area.
    for (w, h) in [
        (3840.0, 2160.0),
        (2560.0, 1440.0),
        (1920.0, 1080.0),
        (1366.0, 768.0),
    ] {
        let stage = StageGeometry::fit(w, h, 1920, 1032);
        let aspect = stage.width / stage.height;
        let expected = 1920.0 / 1032.0;
        assert!(
            (aspect - expected).abs() < 1e-3,
            "{w}x{h}: aspect {aspect} != {expected}"
        );
        assert!(stage.width <= w + 1e-3 && stage.height <= h + 1e-3);
        // The stage's top-left maps back to (0, 0) percent.
        let (x, y) = stage.px_to_pct(stage.origin_x, stage.origin_y);
        assert!(x.abs() < 1e-4 && y.abs() < 1e-4);
        // Pointer outside the stage clamps to the work area.
        let (cx, cy) = stage.px_to_pct(-10.0, h + 10.0);
        assert_eq!(cx, 0.0);
        assert!((cy - 100.0).abs() < 1e-3);
    }
}

#[test]
fn hit_test_priority_handles_before_bodies() {
    let zones = [z(1, 0.0, 0.0, 50.0, 100.0), z(2, 50.0, 0.0, 50.0, 100.0)];
    let shared = find_shared_boundaries(&zones, 1.5);
    let outer = zone_edge_handles(&zones, &shared, 1.5);

    // On the shared divider: shared wins over both bodies.
    assert!(matches!(
        hit_test((50.0, 50.0), &zones, &shared, &outer, 1.0, 1.0),
        HitTarget::SharedDivider(_)
    ));
    // On the perimeter outer edge: outer wins over body.
    assert!(matches!(
        hit_test((0.5, 50.0), &zones, &shared, &outer, 1.0, 1.0),
        HitTarget::OuterEdge(_)
    ));
    // Inside zone 1 away from edges: body.
    assert_eq!(
        hit_test((25.0, 50.0), &zones, &shared, &outer, 1.0, 1.0),
        HitTarget::ZoneBody(1)
    );
    // No zones: background.
    assert_eq!(
        hit_test((50.0, 50.0), &[], &[], &[], 1.0, 1.0),
        HitTarget::Background
    );
}
