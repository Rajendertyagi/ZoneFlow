use super::*;
use crate::api::commands::auto_snap::{
    assist_candidates, assist_shell_class_excluded, assist_zone_occupied, auto_snap_zone_for_path,
    compute_assist_payload, empty_assist_zones, intersecting_zone_ids, union_rect_matches_zones,
    zones_bbox, AssistWindowFact,
};

fn worker_window_rect(hwnd: windows::Win32::Foundation::HWND) -> (i32, i32, i32, i32) {
    let mut r = windows::Win32::Foundation::RECT::default();
    // SAFETY: `hwnd` is a live test window; `r` is a local out-param.
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut r)
            .expect("GetWindowRect on test window");
    }
    (r.left, r.top, r.right - r.left, r.bottom - r.top)
}

#[test]
fn move_window_records_original_rect_once_and_restore_unsnap_restores_it() {
    let _guard = crate::platform::win32::REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_two_zones(&mut inner);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let hwnd_h = create_worker_test_window(200, 200, 420, 320);
    let hwnd = hwnd_h.0 as isize;
    let (ox, oy, ow, oh) = worker_window_rect(hwnd_h);

    // Snap to zone A, then zone B: the cache must keep the ORIGINAL
    // rect (first-seen only), not the zone-A rect.
    handle(
        CommandPayload::MoveWindow {
            hwnd,
            zone_id: 1,
            from_assist: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    pump_worker_test_messages();
    assert!(inner.unsnap_cache.contains(hwnd));
    handle(
        CommandPayload::MoveWindow {
            hwnd,
            zone_id: 2,
            from_assist: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    pump_worker_test_messages();
    let cached = inner.unsnap_cache.map[&hwnd];
    assert_eq!(
        (
            cached.left,
            cached.top,
            cached.right - cached.left,
            cached.bottom - cached.top
        ),
        (ox, oy, ow, oh),
        "second snap must not overwrite the original rect"
    );
    assert!(
        crate::platform::win32::wait_until(std::time::Duration::from_secs(5), || {
            let (_, _, bw, bh) = worker_window_rect(hwnd_h);
            (bw - ow).abs() > 40 || (bh - oh).abs() > 40
        }),
        "window must actually be snapped away from its original size"
    );

    // Drop-outside restore: size back to the original, entry cleared,
    // top-left kept from the snapped position.
    let (bx, by, _, _) = worker_window_rect(hwnd_h);
    handle(CommandPayload::RestoreUnsnap { hwnd }, &mut inner, &mut ctx).unwrap();
    pump_worker_test_messages();
    assert!(!inner.unsnap_cache.contains(hwnd), "entry consumed");
    assert!(
        crate::platform::win32::wait_until(std::time::Duration::from_secs(5), || {
            let (_, _, rw, rh) = worker_window_rect(hwnd_h);
            (rw - ow).abs() <= 4 && (rh - oh).abs() <= 4
        }),
        "restored size must match original {ow}x{oh}"
    );
    let (rx, ry, rw, rh) = worker_window_rect(hwnd_h);
    assert!(
        crate::platform::win32::wait_until(std::time::Duration::from_secs(5), || {
            let (rx, ry, _, _) = worker_window_rect(hwnd_h);
            (rx - bx).abs() <= 4 && (ry - by).abs() <= 4
        }),
        "top-left must be kept: snapped ({bx},{by}), restored ({rx},{ry})"
    );

    // Second restore with no entry: no-op, window unchanged.
    handle(CommandPayload::RestoreUnsnap { hwnd }, &mut inner, &mut ctx).unwrap();
    pump_worker_test_messages();
    assert_eq!(worker_window_rect(hwnd_h), (rx, ry, rw, rh));
    destroy_worker_test_window(hwnd_h);
}

#[test]
fn restore_unsnap_setting_off_is_noop_and_keeps_entry() {
    let _guard = crate::platform::win32::REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_two_zones(&mut inner);
    inner.draft.settings.restore_unsnap_size = false;
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let hwnd_h = create_worker_test_window(200, 200, 420, 320);
    let hwnd = hwnd_h.0 as isize;
    handle(
        CommandPayload::MoveWindow {
            hwnd,
            zone_id: 1,
            from_assist: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    pump_worker_test_messages();
    let before = worker_window_rect(hwnd_h);
    handle(CommandPayload::RestoreUnsnap { hwnd }, &mut inner, &mut ctx).unwrap();
    pump_worker_test_messages();
    assert_eq!(
        worker_window_rect(hwnd_h),
        before,
        "setting off must not move the window"
    );
    assert!(
        inner.unsnap_cache.contains(hwnd),
        "setting off must not consult/consume the entry"
    );
    destroy_worker_test_window(hwnd_h);
}

#[test]
fn unsnap_consumed_drops_worker_entry_idempotently() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    inner.unsnap_cache.map.insert(
        4242,
        windows::Win32::Foundation::RECT {
            left: 10,
            top: 20,
            right: 410,
            bottom: 320,
        },
    );
    assert!(inner.unsnap_cache.contains(4242));
    handle(
        CommandPayload::UnsnapConsumed { hwnd: 4242 },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(
        !inner.unsnap_cache.contains(4242),
        "stale entry must be dropped from the worker cache"
    );
    // Second consume (already gone): still ok, no panic.
    handle(
        CommandPayload::UnsnapConsumed { hwnd: 4242 },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(!inner.unsnap_cache.contains(4242));
}

/* ---------------- F7: auto-snap (Pass 3) ---------------- */

/// Seed one zone (left half) with the given assignment on the active
/// profile and make it the history baseline.
fn seed_auto_snap_zone(inner: &mut Inner, exe: &str, path: &str) {
    let mut zone = Zone::new(1, "A", exe, 0.0, 0.0, 50.0, 100.0);
    zone.path = path.to_string();
    inner.draft.active_mut().zones.push(zone);
    inner.push_history();
}

fn drain_auto_snap_result(queue: &NativeQueue) -> Option<(isize, bool)> {
    queue.drain().iter().find_map(|m| match m {
        NativeMessage::AutoSnapResult { hwnd, snapped } => Some((*hwnd, *snapped)),
        _ => None,
    })
}

#[test]
fn auto_snap_zone_for_path_matches_path_and_exe_assignments() {
    use crate::core::engine_core::Rect;
    let mut cfg = default_config();
    let mut z1 = Zone::new(1, "PathZone", "a.exe", 0.0, 0.0, 50.0, 100.0);
    z1.path = r"C:\Apps\a.exe".into();
    let z2 = Zone::new(2, "ExeZone", "b.exe", 50.0, 0.0, 50.0, 100.0);
    let z3 = Zone::new(3, "ExeZoneDup", "b.exe", 50.0, 0.0, 50.0, 100.0);
    cfg.active_mut().zones = vec![z1, z2, z3];
    let area = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    // Path-assigned zone matches its exact path (case/slash-insensitive).
    let (label, _, zone_id) = auto_snap_zone_for_path(&cfg, r"c:/apps/A.EXE", area).unwrap();
    assert_eq!(label, "PathZone");
    assert_eq!(zone_id, 1);
    // Exe-only zone matches by basename; first matching zone wins.
    let (label, _, zone_id) = auto_snap_zone_for_path(&cfg, r"D:\Other\b.exe", area).unwrap();
    assert_eq!(zone_id, 2);
    assert_eq!(label, "ExeZone");
    // Path-assigned zone does NOT match a different path with the same
    // basename, and an unassigned exe matches nothing.
    assert!(auto_snap_zone_for_path(&cfg, r"C:\Elsewhere\a.exe", area).is_none());
    assert!(auto_snap_zone_for_path(&cfg, r"C:\Apps\c.exe", area).is_none());
}

#[test]
fn auto_snap_window_snaps_matching_window_and_records_unsnap() {
    let _guard = crate::platform::win32::REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let exe_path = test_exe_path();
    seed_auto_snap_zone(&mut inner, "ignored.exe", &exe_path);
    inner.draft.settings.auto_snap_new_windows = true;
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let hwnd_h = create_worker_test_window(200, 200, 420, 320);
    let hwnd = hwnd_h.0 as isize;

    handle(
        CommandPayload::AutoSnapWindow { hwnd },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    pump_worker_test_messages();

    assert_eq!(
        drain_auto_snap_result(&queue),
        Some((hwnd, true)),
        "matching window must report snapped=true"
    );
    assert!(
        inner.unsnap_cache.contains(hwnd),
        "pre-snap rect must be recorded (F4)"
    );
    // Window now sits in zone A (left half of the work area).
    let area = crate::platform::win32::work_area();
    let zone_rect = crate::core::engine_core::zone_pixels(&inner.draft.active().zones[0], area);
    // Outer width includes the invisible DWM frame borders the move
    // compensates for, so allow border-scale slack (but far less than
    // the original 420px width).
    assert!(
        crate::platform::win32::wait_until(std::time::Duration::from_secs(5), || {
            let (x, _y, w, _h) = worker_window_rect(hwnd_h);
            (x - zone_rect.x).abs() <= 8 && (w - zone_rect.w).abs() <= 24
        }),
        "window must land in zone A: x must match zone x {} and w must match zone w {}",
        zone_rect.x,
        zone_rect.w
    );
    destroy_worker_test_window(hwnd_h);
}

#[test]
fn auto_snap_window_no_match_reports_false_and_does_not_move() {
    let _guard = crate::platform::win32::REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_auto_snap_zone(&mut inner, "zoneflow-no-such-app-xyz.exe", "");
    inner.draft.settings.auto_snap_new_windows = true;
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let hwnd_h = create_worker_test_window(200, 200, 420, 320);
    let hwnd = hwnd_h.0 as isize;
    let before = worker_window_rect(hwnd_h);

    handle(
        CommandPayload::AutoSnapWindow { hwnd },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    pump_worker_test_messages();

    assert_eq!(drain_auto_snap_result(&queue), Some((hwnd, false)));
    assert_eq!(
        worker_window_rect(hwnd_h),
        before,
        "unmatched window must not move"
    );
    assert!(!inner.unsnap_cache.contains(hwnd));
    destroy_worker_test_window(hwnd_h);
}

#[test]
fn auto_snap_window_disabled_or_setting_off_reports_false() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let exe_path = test_exe_path();
    seed_auto_snap_zone(&mut inner, "ignored.exe", &exe_path);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);

    // Setting off (default): false even for a matching assignment.
    handle(
        CommandPayload::AutoSnapWindow { hwnd: 424242 },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(drain_auto_snap_result(&queue), Some((424242, false)));

    // Setting on but layout disabled: false.
    inner.draft.settings.auto_snap_new_windows = true;
    inner.layout_enabled = false;
    handle(
        CommandPayload::AutoSnapWindow { hwnd: 424242 },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(drain_auto_snap_result(&queue), Some((424242, false)));
}

#[test]
fn auto_snap_window_elevation_blocked_reports_false() {
    // An invalid hwnd has no resolvable owner pid, which the elevation
    // probe treats conservatively as elevated (blocked when we are
    // not); either way the outcome must be snapped=false.
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.draft.settings.auto_snap_new_windows = true;
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::AutoSnapWindow { hwnd: 0x7fff_ffff },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(
        drain_auto_snap_result(&queue),
        Some((0x7fff_ffff, false)),
        "elevation-blocked/unknown window must report snapped=false"
    );
}

/// Create a fixed-style silent test window WITHOUT WS_SIZEBOX (F7 move-only).
fn create_fixed_test_window(x: i32, y: i32, w: i32, h: i32) -> windows::Win32::Foundation::HWND {
    crate::platform::win32::tests::create_silent_fixed_test_window(x, y, w, h)
}

#[test]
fn auto_snap_window_move_only_for_non_sizebox_window() {
    let _guard = crate::platform::win32::REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let exe_path = test_exe_path();
    seed_auto_snap_zone(&mut inner, "ignored.exe", &exe_path);
    inner.draft.settings.auto_snap_new_windows = true;
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let hwnd_h = create_fixed_test_window(200, 200, 420, 320);
    let hwnd = hwnd_h.0 as isize;
    let (_, _, ow, oh) = worker_window_rect(hwnd_h);

    handle(
        CommandPayload::AutoSnapWindow { hwnd },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    pump_worker_test_messages();

    assert_eq!(drain_auto_snap_result(&queue), Some((hwnd, true)));
    let area = crate::platform::win32::work_area();
    let zone_rect = crate::core::engine_core::zone_pixels(&inner.draft.active().zones[0], area);
    assert!(
        crate::platform::win32::wait_until(std::time::Duration::from_secs(5), || {
            let (x, y, w, h) = worker_window_rect(hwnd_h);
            (x - zone_rect.x).abs() <= 8
                && (y - zone_rect.y).abs() <= 8
                && (w - ow).abs() <= 4
                && (h - oh).abs() <= 4
        }),
        "move-only must land at the zone top-left ({zone_rect:?}) keeping size {ow}x{oh}"
    );
    destroy_worker_test_window(hwnd_h);
}

#[test]
fn worker_restore_action_unsnaps_snapped_window() {
    // Win+Down on a snapped, non-maximized window with a cache entry
    // restores the pre-snap size (worker-level F4 matrix row).
    let _guard = crate::platform::win32::REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_two_zones(&mut inner);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let hwnd_h = create_worker_test_window(200, 200, 420, 320);
    let hwnd = hwnd_h.0 as isize;
    let (_, _, ow, oh) = worker_window_rect(hwnd_h);
    handle(
        CommandPayload::MoveWindow {
            hwnd,
            zone_id: 1,
            from_assist: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    pump_worker_test_messages();
    crate::platform::win32::focus_window_attached(hwnd_h);
    pump_worker_test_messages();
    assert!(
        crate::platform::win32::wait_until(std::time::Duration::from_secs(5), || {
            // SAFETY: GetForegroundWindow takes no arguments and reads no
            // caller memory.
            let fg = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
            fg == hwnd_h
        }),
        "test window must be foreground for Action::Restore"
    );
    handle(
        CommandPayload::Action(Action::Restore),
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    pump_worker_test_messages();
    assert!(!inner.unsnap_cache.contains(hwnd), "entry consumed");
    assert!(
        crate::platform::win32::wait_until(std::time::Duration::from_secs(5), || {
            let (_, _, rw, rh) = worker_window_rect(hwnd_h);
            (rw - ow).abs() <= 4 && (rh - oh).abs() <= 4
        }),
        "Win+Down must restore original size {ow}x{oh}"
    );
    destroy_worker_test_window(hwnd_h);
}

#[test]
fn union_rect_matches_zones_accepts_bbox_and_rejects_others() {
    use crate::core::engine_core::Rect;
    use crate::platform::native::OverlayZone;
    let zones = vec![
        OverlayZone {
            id: 1,
            rect: Rect {
                x: 0,
                y: 0,
                w: 100,
                h: 100,
            },
            label: "A".into(),
        },
        OverlayZone {
            id: 2,
            rect: Rect {
                x: 100,
                y: 0,
                w: 100,
                h: 100,
            },
            label: "B".into(),
        },
        OverlayZone {
            id: 3,
            rect: Rect {
                x: 0,
                y: 100,
                w: 200,
                h: 100,
            },
            label: "C".into(),
        },
    ];
    // Exact bbox of A+B.
    assert!(union_rect_matches_zones(
        Rect {
            x: 0,
            y: 0,
            w: 200,
            h: 100
        },
        &zones
    ));
    // Within ±2px tolerance per edge (right/bottom edges exact here so
    // the rect does not spill into zone C below).
    assert!(union_rect_matches_zones(
        Rect {
            x: 1,
            y: -1,
            w: 199,
            h: 101
        },
        &zones
    ));
    // Single zone is its own bbox.
    assert!(union_rect_matches_zones(
        Rect {
            x: 100,
            y: 0,
            w: 100,
            h: 100
        },
        &zones
    ));
    // Half a zone, shifted bbox, and empty space all reject.
    assert!(!union_rect_matches_zones(
        Rect {
            x: 0,
            y: 0,
            w: 150,
            h: 100
        },
        &zones
    ));
    assert!(!union_rect_matches_zones(
        Rect {
            x: 10,
            y: 0,
            w: 200,
            h: 100
        },
        &zones
    ));
    assert!(!union_rect_matches_zones(
        Rect {
            x: 500,
            y: 500,
            w: 50,
            h: 50
        },
        &zones
    ));
}

#[test]
fn move_window_union_accepts_bbox_and_rejects_bogus_rect() {
    let _guard = crate::platform::win32::REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_two_zones(&mut inner);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let hwnd_h = create_worker_test_window(200, 200, 420, 320);
    let hwnd = hwnd_h.0 as isize;
    let original = worker_window_rect(hwnd_h);

    let zones = inner.drag_zones();
    let union = crate::core::engine_core::zones_span_union(zones[0].rect, zones[1].rect);

    // Reject: a rect that is not the zones' bounding box (shifted).
    let bogus = RectDto {
        x: union.x + 120,
        y: union.y,
        w: union.w,
        h: union.h,
    };
    handle(
        CommandPayload::MoveWindowUnion { hwnd, rect: bogus },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    pump_worker_test_messages();
    assert_eq!(
        worker_window_rect(hwnd_h),
        original,
        "rejected span must not move the window"
    );
    assert!(
        !inner.unsnap_cache.contains(hwnd),
        "rejected span must not record an unsnap rect"
    );

    // Accept: the exact bounding box moves the window onto the union
    // and records the original rect.
    handle(
        CommandPayload::MoveWindowUnion {
            hwnd,
            rect: RectDto {
                x: union.x,
                y: union.y,
                w: union.w,
                h: union.h,
            },
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    pump_worker_test_messages();
    assert!(inner.unsnap_cache.contains(hwnd));
    assert!(
        crate::platform::win32::wait_until(std::time::Duration::from_secs(5), || {
            let (x, y, w, h) = worker_window_rect(hwnd_h);
            (w - union.w).abs() <= 24
                && (h - union.h).abs() <= 24
                && (x - union.x).abs() <= 24
                && (y - union.y).abs() <= 24
        }),
        "window must land on the union origin and size: union {union:?}"
    );
    destroy_worker_test_window(hwnd_h);
}

/* ---------------- last-known-zone memory + snap assist ---------------- */

fn drain_snap_assist(
    queue: &NativeQueue,
) -> Option<(
    i32,
    crate::core::engine_core::Rect,
    Vec<crate::platform::native::AssistCandidate>,
)> {
    queue.drain().iter().find_map(|m| match m {
        NativeMessage::ShowSnapAssist {
            target_zone,
            target_rect,
            candidates,
            ..
        } => Some((*target_zone, *target_rect, candidates.clone())),
        _ => None,
    })
}

#[test]
fn intersecting_zone_ids_and_zones_bbox() {
    use crate::core::engine_core::Rect;
    use crate::platform::native::OverlayZone;
    let zones = vec![
        OverlayZone {
            id: 1,
            rect: Rect {
                x: 0,
                y: 0,
                w: 100,
                h: 100,
            },
            label: "A".into(),
        },
        OverlayZone {
            id: 2,
            rect: Rect {
                x: 100,
                y: 0,
                w: 100,
                h: 100,
            },
            label: "B".into(),
        },
        OverlayZone {
            id: 3,
            rect: Rect {
                x: 0,
                y: 100,
                w: 200,
                h: 100,
            },
            label: "C".into(),
        },
    ];
    let span = Rect {
        x: 0,
        y: 0,
        w: 200,
        h: 100,
    };
    assert_eq!(intersecting_zone_ids(span, &zones), vec![1, 2]);
    assert_eq!(zones_bbox(&zones, &[1, 2]), Some(span));
    assert_eq!(
        intersecting_zone_ids(
            Rect {
                x: 500,
                y: 500,
                w: 10,
                h: 10
            },
            &zones
        ),
        Vec::<i32>::new()
    );
    assert_eq!(zones_bbox(&zones, &[99]), None);
    assert_eq!(zones_bbox(&zones, &[]), None);
    // Edge-touching does not intersect (strict overlap).
    assert_eq!(
        intersecting_zone_ids(
            Rect {
                x: 200,
                y: 0,
                w: 50,
                h: 50
            },
            &zones
        ),
        Vec::<i32>::new()
    );
}

fn assist_fact(
    hwnd: isize,
    pid: u32,
    rect: crate::core::engine_core::Rect,
    cloaked: bool,
    iconic: bool,
    elevation_blocked: bool,
) -> AssistWindowFact {
    AssistWindowFact {
        hwnd,
        pid,
        rect,
        title: format!("title-{hwnd}"),
        exe_name: format!("app{hwnd}.exe"),
        cloaked,
        iconic,
        elevation_blocked,
    }
}

fn assist_test_zones() -> Vec<crate::platform::native::OverlayZone> {
    use crate::core::engine_core::Rect;
    use crate::platform::native::OverlayZone;
    vec![
        OverlayZone {
            id: 1,
            rect: Rect {
                x: 0,
                y: 0,
                w: 100,
                h: 100,
            },
            label: "A".into(),
        },
        OverlayZone {
            id: 2,
            rect: Rect {
                x: 100,
                y: 0,
                w: 100,
                h: 100,
            },
            label: "B".into(),
        },
        OverlayZone {
            id: 3,
            rect: Rect {
                x: 0,
                y: 100,
                w: 200,
                h: 100,
            },
            label: "C".into(),
        },
    ]
}

#[test]
fn assist_candidates_filter_and_cap() {
    use crate::core::engine_core::Rect;
    let own = 999u32;
    let r = Rect {
        x: 0,
        y: 0,
        w: 50,
        h: 50,
    };
    let mut facts = vec![
        assist_fact(1, 50, r, false, false, false), // just-snapped below
        assist_fact(2, 50, r, true, false, false),  // cloaked
        assist_fact(3, 50, r, false, true, false),  // iconic
        assist_fact(4, 50, r, false, false, true),  // elevation-blocked
        assist_fact(5, own, r, false, false, false), // own pid
        assist_fact(6, 0, r, false, false, false),  // unknown pid
    ];
    for hwnd in 10..18 {
        facts.push(assist_fact(hwnd, 50, r, false, false, false));
    }
    let no_dock = std::collections::HashSet::new();
    let candidates = assist_candidates(&facts, 1, own, &no_dock);
    let hwnds: Vec<isize> = candidates.iter().map(|c| c.hwnd).collect();
    assert_eq!(hwnds, vec![10, 11, 12, 13, 14, 15], "cap 6, Z-order kept");
    assert_eq!(candidates[0].exe_name, "app10.exe");
    assert_eq!(candidates[0].title, "title-10");
}

#[test]
fn assist_occupancy_matrix() {
    use crate::core::engine_core::Rect;
    let own = 999u32;
    let zones = assist_test_zones();
    let z1 = zones[0].rect;
    let plain =
        |hwnd: isize, pid: u32, rect: Rect| assist_fact(hwnd, pid, rect, false, false, false);
    // Centre inside -> occupied.
    let facts = vec![plain(
        1,
        50,
        Rect {
            x: 10,
            y: 10,
            w: 20,
            h: 20,
        },
    )];
    let no_dock = std::collections::HashSet::new();
    assert!(assist_zone_occupied(z1, &facts, -1, own, &no_dock));
    // >50% of the ZONE area without centre inside (centre on the
    // far corner, half-open outside) -> occupied via intersection.
    let facts = vec![plain(
        1,
        50,
        Rect {
            x: -10,
            y: -10,
            w: 220,
            h: 220,
        },
    )];
    assert!(assist_zone_occupied(z1, &facts, -1, own, &no_dock));
    // Straddle <50% of zone area, centre outside -> not occupied.
    let facts = vec![plain(
        1,
        50,
        Rect {
            x: 60,
            y: 0,
            w: 100,
            h: 100,
        },
    )];
    assert!(!assist_zone_occupied(z1, &facts, -1, own, &no_dock));
    // Cloaked / iconic windows never occupy, even fully covering.
    let cover = Rect {
        x: 0,
        y: 0,
        w: 100,
        h: 100,
    };
    let facts = vec![assist_fact(1, 50, cover, true, false, false)];
    assert!(!assist_zone_occupied(z1, &facts, -1, own, &no_dock));
    let facts = vec![assist_fact(1, 50, cover, false, true, false)];
    assert!(!assist_zone_occupied(z1, &facts, -1, own, &no_dock));
    // Elevated windows DO occupy (they cover space).
    let facts = vec![assist_fact(1, 50, cover, false, false, true)];
    assert!(assist_zone_occupied(z1, &facts, -1, own, &no_dock));
    // Own-pid and just-snapped windows do not occupy.
    let facts = vec![plain(1, own, cover)];
    assert!(!assist_zone_occupied(z1, &facts, -1, own, &no_dock));
    let facts = vec![plain(7, 50, cover)];
    assert!(!assist_zone_occupied(z1, &facts, 7, own, &no_dock));
    // Dock-protected windows do not occupy tiling zones or appear as candidates.
    let mut dock_set = std::collections::HashSet::new();
    dock_set.insert(7);
    assert!(!assist_zone_occupied(z1, &facts, -1, own, &dock_set));
    assert!(assist_candidates(&facts, -1, own, &dock_set).is_empty());
    // Degenerate zone (area 0): intersection test skipped, centre
    // test cannot hit -> never occupied.
    let degenerate = Rect {
        x: 0,
        y: 0,
        w: 0,
        h: 100,
    };
    let facts = vec![plain(1, 50, cover)];
    assert!(!assist_zone_occupied(degenerate, &facts, -1, own, &no_dock));
    // Pre-existing span window blocks both spanned zones.
    let facts = vec![plain(
        1,
        50,
        Rect {
            x: 0,
            y: 0,
            w: 200,
            h: 100,
        },
    )];
    assert!(assist_zone_occupied(
        zones[0].rect,
        &facts,
        -1,
        own,
        &no_dock
    ));
    assert!(assist_zone_occupied(
        zones[1].rect,
        &facts,
        -1,
        own,
        &no_dock
    ));
    assert!(!assist_zone_occupied(
        zones[2].rect,
        &facts,
        -1,
        own,
        &no_dock
    ));
}

#[test]
fn assist_shell_classes_are_excluded() {
    // The desktop shell covers the whole screen; counting it would
    // mark every zone occupied and the assist could never show.
    assert!(assist_shell_class_excluded("Progman"));
    assert!(assist_shell_class_excluded("WorkerW"));
    assert!(assist_shell_class_excluded("shell_traywnd"));
    assert!(!assist_shell_class_excluded("Notepad"));
    assert!(!assist_shell_class_excluded("Chrome_WidgetWin_1"));
}

#[test]
fn assist_payload_decision_matrix() {
    use crate::core::engine_core::Rect;
    let own = 999u32;
    let zones = assist_test_zones();
    let candidate = assist_fact(
        10,
        50,
        Rect {
            x: 500,
            y: 500,
            w: 50,
            h: 50,
        },
        false,
        false,
        false,
    );
    let facts = vec![candidate];
    let no_dock = std::collections::HashSet::new();
    // Success: first empty zone (zone 2 excluded as just-snapped
    // target; zone 1 is first empty by zone order).
    let payload = compute_assist_payload(true, true, &zones, &facts, 99, own, &[2], &no_dock);
    let (zone_id, rect, candidates) = payload.expect("payload expected");
    assert_eq!(zone_id, 1);
    assert_eq!(rect, zones[0].rect);
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].hwnd, 10);
    // Setting off / layout disabled -> none.
    assert!(compute_assist_payload(false, true, &zones, &facts, 99, own, &[2], &no_dock).is_none());
    assert!(compute_assist_payload(true, false, &zones, &facts, 99, own, &[2], &no_dock).is_none());
    // No candidates -> none.
    assert!(compute_assist_payload(true, true, &zones, &[], 99, own, &[2], &no_dock).is_none());
    // No empty zones (all excluded) -> none.
    assert!(
        compute_assist_payload(true, true, &zones, &facts, 99, own, &[1, 2, 3], &no_dock).is_none()
    );
    // Dock-protected candidate excluded -> none.
    let mut dock_set = std::collections::HashSet::new();
    dock_set.insert(10);
    assert!(compute_assist_payload(true, true, &zones, &facts, 99, own, &[2], &dock_set).is_none());
    // Just-snapped exclusion: zone 2 excluded even though the
    // just-snapped window itself does not occupy it.
    let empties = empty_assist_zones(&zones, &facts, 99, own, &[2], &no_dock);
    assert_eq!(empties.iter().map(|z| z.id).collect::<Vec<_>>(), vec![1, 3]);
}

#[test]
fn move_window_unknown_zone_records_nothing_and_shows_no_assist() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    reset_last_zones(&mut inner);
    seed_two_zones(&mut inner);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::MoveWindow {
            hwnd: 424242,
            zone_id: 99,
            from_assist: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(
        drain_snap_assist(&queue).is_none(),
        "unknown-zone drop must not show snap assist"
    );
    assert_eq!(inner.last_zones.total_entries(), 0);
}

#[test]
fn move_window_from_assist_pick_does_not_retrigger_assist() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    reset_last_zones(&mut inner);
    seed_two_zones(&mut inner);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::MoveWindow {
            hwnd: 424242,
            zone_id: 1,
            from_assist: true,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(
        drain_snap_assist(&queue).is_none(),
        "assist-originated moves must not re-trigger snap assist"
    );
}

#[test]
fn move_window_union_rejected_shows_no_assist() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    reset_last_zones(&mut inner);
    seed_two_zones(&mut inner);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::MoveWindowUnion {
            hwnd: 424242,
            rect: RectDto {
                x: 12345,
                y: 12345,
                w: 50,
                h: 50,
            },
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(
        drain_snap_assist(&queue).is_none(),
        "rejected union must not show snap assist"
    );
    assert_eq!(inner.last_zones.total_entries(), 0);
}

#[test]
fn move_window_records_last_zone_and_setting_off_shows_no_assist() {
    let _guard = crate::platform::win32::REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    reset_last_zones(&mut inner);
    seed_two_zones(&mut inner);
    inner.draft.settings.snap_assist = false;
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let hwnd_h = create_worker_test_window(200, 200, 420, 320);
    let hwnd = hwnd_h.0 as isize;
    handle(
        CommandPayload::MoveWindow {
            hwnd,
            zone_id: 2,
            from_assist: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    pump_worker_test_messages();
    assert_eq!(
        inner.last_zones.lookup("Website", &test_exe_key()),
        Some(vec![2]),
        "MoveWindow success must record the zone under the selected profile"
    );
    assert!(
        drain_snap_assist(&queue).is_none(),
        "snap_assist setting off must show no assist"
    );
    destroy_worker_test_window(hwnd_h);
}

#[test]
fn move_window_union_records_intersecting_set() {
    let _guard = crate::platform::win32::REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    reset_last_zones(&mut inner);
    seed_two_zones(&mut inner);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let hwnd_h = create_worker_test_window(200, 200, 420, 320);
    let hwnd = hwnd_h.0 as isize;
    let zones = inner.drag_zones();
    let union = crate::core::engine_core::zones_span_union(zones[0].rect, zones[1].rect);
    handle(
        CommandPayload::MoveWindowUnion {
            hwnd,
            rect: RectDto {
                x: union.x,
                y: union.y,
                w: union.w,
                h: union.h,
            },
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    pump_worker_test_messages();
    assert_eq!(
        inner.last_zones.lookup("Website", &test_exe_key()),
        Some(vec![1, 2]),
        "MoveWindowUnion success must record the intersecting zone set"
    );
    destroy_worker_test_window(hwnd_h);
}

#[test]
fn auto_snap_fallback_snaps_into_last_zone() {
    let _guard = crate::platform::win32::REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    reset_last_zones(&mut inner);
    // Zone assigned to a DIFFERENT app: no assignment match for the
    // test window's exe, so only the memory fallback can snap it.
    seed_auto_snap_zone(&mut inner, "zoneflow-no-such-app-xyz.exe", "");
    inner.draft.settings.auto_snap_new_windows = true;
    inner.draft.settings.last_known_zone_snap = true;
    inner.last_zones.record("Website", &test_exe_key(), &[1]);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let hwnd_h = create_worker_test_window(200, 200, 420, 320);
    let hwnd = hwnd_h.0 as isize;
    handle(
        CommandPayload::AutoSnapWindow { hwnd },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    pump_worker_test_messages();
    assert_eq!(
        drain_auto_snap_result(&queue),
        Some((hwnd, true)),
        "memory fallback must snap the unassigned window"
    );
    let area = crate::platform::win32::work_area();
    let zone_rect = crate::core::engine_core::zone_pixels(&inner.draft.active().zones[0], area);
    assert!(
        crate::platform::win32::wait_until(std::time::Duration::from_secs(5), || {
            let (x, _y, _w, _h) = worker_window_rect(hwnd_h);
            (x - zone_rect.x).abs() <= 8
        }),
        "fallback must land in the remembered zone: x must match {}",
        zone_rect.x
    );
    assert_eq!(
        inner.last_zones.lookup("Website", &test_exe_key()),
        Some(vec![1])
    );
    destroy_worker_test_window(hwnd_h);
}

#[test]
fn auto_snap_fallback_setting_off_and_missing_zone_do_not_snap() {
    let _guard = crate::platform::win32::REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    reset_last_zones(&mut inner);
    seed_auto_snap_zone(&mut inner, "zoneflow-no-such-app-xyz.exe", "");
    inner.draft.settings.auto_snap_new_windows = true;
    inner.last_zones.record("Website", &test_exe_key(), &[1]);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let hwnd_h = create_worker_test_window(200, 200, 420, 320);
    let hwnd = hwnd_h.0 as isize;
    let before = worker_window_rect(hwnd_h);

    // Setting off (default): memory is not consulted.
    handle(
        CommandPayload::AutoSnapWindow { hwnd },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    pump_worker_test_messages();
    assert_eq!(drain_auto_snap_result(&queue), Some((hwnd, false)));
    assert_eq!(worker_window_rect(hwnd_h), before);

    // Setting on but the remembered zone no longer exists: skip.
    inner.draft.settings.last_known_zone_snap = true;
    inner.last_zones.record("Website", &test_exe_key(), &[99]);
    handle(
        CommandPayload::AutoSnapWindow { hwnd },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    pump_worker_test_messages();
    assert_eq!(drain_auto_snap_result(&queue), Some((hwnd, false)));
    assert_eq!(worker_window_rect(hwnd_h), before);
    destroy_worker_test_window(hwnd_h);
}

#[test]
fn auto_snap_assignment_beats_memory() {
    let _guard = crate::platform::win32::REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    reset_last_zones(&mut inner);
    let exe_path = test_exe_path();
    // Zone 1 assigned to the test exe; zone 2 unassigned. Memory
    // points at zone 2, but the assignment must win.
    seed_auto_snap_zone(&mut inner, "ignored.exe", &exe_path);
    inner
        .draft
        .active_mut()
        .zones
        .push(Zone::new(2, "B", "b.exe", 50.0, 0.0, 50.0, 100.0));
    inner.draft.settings.auto_snap_new_windows = true;
    inner.draft.settings.last_known_zone_snap = true;
    inner.last_zones.record("Website", &test_exe_key(), &[2]);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let hwnd_h = create_worker_test_window(200, 200, 420, 320);
    let hwnd = hwnd_h.0 as isize;
    handle(
        CommandPayload::AutoSnapWindow { hwnd },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    pump_worker_test_messages();
    assert_eq!(drain_auto_snap_result(&queue), Some((hwnd, true)));
    let area = crate::platform::win32::work_area();
    let zone1 = crate::core::engine_core::zone_pixels(&inner.draft.active().zones[0], area);
    assert!(
        crate::platform::win32::wait_until(std::time::Duration::from_secs(5), || {
            let (x, _y, _w, _h) = worker_window_rect(hwnd_h);
            (x - zone1.x).abs() <= 8
        }),
        "assignment zone must win over memory: x must match {}",
        zone1.x
    );
    assert_eq!(
        inner.last_zones.lookup("Website", &test_exe_key()),
        Some(vec![1]),
        "assignment success re-records the assigned zone"
    );
    destroy_worker_test_window(hwnd_h);
}

#[test]
fn dock_protected_window_is_skipped_by_auto_snap_move_and_restore_unsnap() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    reset_last_zones(&mut inner);
    seed_two_zones(&mut inner);
    inner.draft.settings.auto_snap_new_windows = true;
    inner.draft.settings.restore_unsnap_size = true;
    let hwnd = 555_123isize;
    inner
        .dock_ownership
        .claim_tentative(hwnd, "slot-1", false)
        .unwrap();
    inner.unsnap_cache.insert_first_seen(
        hwnd,
        windows::Win32::Foundation::RECT {
            left: 10,
            top: 10,
            right: 410,
            bottom: 310,
        },
    );
    let mut ctx = test_context(&queue, &shutdown, &mut cache);

    // AutoSnapWindow must report false for a dock-protected window.
    handle(
        CommandPayload::AutoSnapWindow { hwnd },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(drain_auto_snap_result(&queue), Some((hwnd, false)));

    // RestoreUnsnap must be a no-op and must not consume the cache entry.
    handle(CommandPayload::RestoreUnsnap { hwnd }, &mut inner, &mut ctx).unwrap();
    assert!(inner.unsnap_cache.contains(hwnd));

    // MoveWindow and MoveWindowUnion must not record last-zone or trigger assist.
    handle(
        CommandPayload::MoveWindow {
            hwnd,
            zone_id: 1,
            from_assist: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    let zones = inner.drag_zones();
    let z = zones[0].rect;
    handle(
        CommandPayload::MoveWindowUnion {
            hwnd,
            rect: RectDto {
                x: z.x,
                y: z.y,
                w: z.w,
                h: z.h,
            },
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.last_zones.total_entries(), 0);
}

// Fix 4 (deferred last-zone persistence): rename/delete mutate the
// in-memory sidecar immediately but must NOT touch disk until the
// next successful full Save. The tests below seed memory directly
// (existing pattern: a non-empty memory is preserved by
// `ensure_last_zones_loaded`) and write that seed to the seam
// sidecar explicitly, so "disk unchanged" assertions are meaningful.

#[test]
fn wp3a_web_panel_excluded_from_auto_snap_last_zones_and_desktop_matchers() {
    use crate::api::commands::{app_anchor_matches_window, dock_slot_matches_window};
    use crate::core::config::{AppAnchorConfig, DockSlotConfig};
    use crate::core::web_panel::WEB_PANEL_HOST_CLASS;

    let _guard = crate::platform::win32::REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());

    let exe_path = std::env::current_exe()
        .expect("current_exe")
        .to_string_lossy()
        .to_string();
    let exe_norm = crate::api::commands::settings::normalize_path_key(&exe_path);

    let mut slot = DockSlotConfig {
        id: "slot-1".into(),
        ..Default::default()
    };
    slot.target.exe_path = exe_path.clone();

    let mut anchor = AppAnchorConfig {
        id: "anc-1".into(),
        ..Default::default()
    };
    anchor.matcher.exe_path = exe_path.clone();

    assert!(
        !dock_slot_matches_window(
            &slot,
            &exe_norm,
            "screenlayout.exe",
            "Panel Alpha",
            WEB_PANEL_HOST_CLASS,
        ),
        "DesktopApp DockSlotConfig must never match ZoneFlowWebPanelHost even with matching exe_path"
    );
    assert!(
        !app_anchor_matches_window(
            &anchor,
            &exe_norm,
            "screenlayout.exe",
            "Panel Alpha",
            WEB_PANEL_HOST_CLASS,
        ),
        "AppAnchorConfig must never match ZoneFlowWebPanelHost even with matching exe_path"
    );

    // Verify auto_snap_window + record_last_zone skip any HWND owned by the active Web panel child PID.
    let (mut inner, queue, shutdown, mut cache) = setup();
    reset_last_zones(&mut inner);
    seed_auto_snap_zone(&mut inner, "zoneflow-no-such-app-xyz.exe", "");
    inner.draft.settings.auto_snap_new_windows = true;
    inner.draft.settings.last_known_zone_snap = true;
    inner.last_zones.record("Website", &test_exe_key(), &[1]);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);

    struct ActivePidGuard(u32);
    impl Drop for ActivePidGuard {
        fn drop(&mut self) {
            crate::platform::web_panel::clear_active_web_panel_child_pid(self.0);
        }
    }

    let hwnd_h = create_worker_test_window(200, 200, 420, 320);
    let hwnd = hwnd_h.0 as isize;
    let current_pid = std::process::id();
    crate::platform::web_panel::set_active_web_panel_child_pid(current_pid);
    let _pid_guard = ActivePidGuard(current_pid);

    handle(
        CommandPayload::AutoSnapWindow { hwnd },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(
        drain_auto_snap_result(&queue),
        Some((hwnd, false)),
        "auto_snap_window must skip any HWND owned by active web-panel-host PID even with last_zones seeded"
    );

    // Clear last_zones and verify MoveWindow never records an active web-panel-host HWND in last_zones.
    reset_last_zones(&mut inner);
    let before = inner.last_zones.total_entries();
    let _ = handle(
        CommandPayload::MoveWindow {
            hwnd,
            zone_id: 1,
            from_assist: false,
        },
        &mut inner,
        &mut ctx,
    );
    assert_eq!(
        inner.last_zones.total_entries(),
        before,
        "Snapping a Web panel HWND must never record screenlayout.exe in last_zones"
    );

    drop(_pid_guard);
    destroy_worker_test_window(hwnd_h);
}
