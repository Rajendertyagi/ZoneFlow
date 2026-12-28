use super::super::hooks::*;
use super::super::*;
use crate::core::contracts::dto::RectDto;
use std::time::Duration;

/* --------------------- F7: pure filter matrix --------------------- */

fn eligible_facts() -> AutoSnapFacts {
    AutoSnapFacts {
        visible: true,
        minimized: false,
        owned_visible: false,
        class: "Notepad".into(),
        tool_window: false,
        child: false,
        cloaked: false,
        width: 800,
        height: 600,
        pid: 4242,
        own_pid: 9999,
        elevation_blocked: false,
        in_attempted: false,
        in_snapped: false,
        in_dock_protected: false,
        min_window_px: 150,
    }
}

#[test]
#[allow(clippy::type_complexity)]
fn f7_filter_matrix() {
    let base = eligible_facts();
    assert!(auto_snap_eligible(&base), "normal window is eligible");

    let cases: Vec<(&str, fn(&mut AutoSnapFacts))> = vec![
        ("invisible", |f| f.visible = false),
        ("minimized", |f| f.minimized = true),
        ("owned-visible", |f| f.owned_visible = true),
        ("dialog-class", |f| f.class = "#32770".into()),
        ("menu-class", |f| f.class = "#32768".into()),
        ("tooltip-class", |f| f.class = "tooltips_class32".into()),
        ("tray-class", |f| f.class = "Shell_TrayWnd".into()),
        ("progman-class", |f| f.class = "Progman".into()),
        ("workerw-class", |f| f.class = "WorkerW".into()),
        ("toolwindow", |f| f.tool_window = true),
        ("child", |f| f.child = true),
        ("cloaked", |f| f.cloaked = true),
        ("tiny-width", |f| f.width = 149),
        ("tiny-height", |f| f.height = 149),
        ("zero-width", |f| f.width = 0),
        ("zero-height", |f| f.height = 0),
        ("own-pid", |f| f.pid = f.own_pid),
        ("elevated", |f| f.elevation_blocked = true),
        ("in-attempted", |f| f.in_attempted = true),
        ("in-snapped", |f| f.in_snapped = true),
        ("in-dock-protected", |f| f.in_dock_protected = true),
    ];
    for (name, mutate) in cases {
        let mut f = base.clone();
        mutate(&mut f);
        assert!(!auto_snap_eligible(&f), "{name} must be ineligible");
    }
    // Boundary: exactly min_window_px on both axes is eligible.
    let mut f = base.clone();
    f.width = 150;
    f.height = 150;
    assert!(auto_snap_eligible(&f), "size == min_window_px is eligible");
    // Class exclusion is case-insensitive.
    let mut f = base.clone();
    f.class = "workerw".into();
    assert!(!auto_snap_eligible(&f));
}

/* --------------------- F7: debounce state machine --------------------- */

#[test]
fn f7_debounce_first_seen_settle_and_dedupe() {
    let t0 = Instant::now();
    let mut d = ShowDebounce::default();
    d.observe(10, t0);
    // Not ready before the settle window elapses.
    assert!(d.ready(t0 + SHOW_SETTLE / 2, SHOW_SETTLE).is_empty());
    // Re-observing does NOT reset the first-seen time.
    d.observe(10, t0 + SHOW_SETTLE / 2);
    assert!(d
        .ready(t0 + SHOW_SETTLE - Duration::from_millis(1), SHOW_SETTLE)
        .is_empty());
    // Ready exactly at settle; drained (dedupe: second call empty).
    assert_eq!(d.ready(t0 + SHOW_SETTLE, SHOW_SETTLE), vec![10]);
    assert!(d.ready(t0 + SHOW_SETTLE * 2, SHOW_SETTLE).is_empty());
    // Independent hwnds settle independently.
    d.observe(20, t0);
    d.observe(30, t0 + SHOW_SETTLE);
    assert_eq!(d.ready(t0 + SHOW_SETTLE, SHOW_SETTLE), vec![20]);
    assert_eq!(d.ready(t0 + SHOW_SETTLE * 2, SHOW_SETTLE), vec![30]);
    assert!(d.is_empty());
}

#[test]
fn f7_auto_snap_result_transitions() {
    let mut attempted: HashMap<isize, Instant> = HashMap::new();
    let mut snapped: HashSet<isize> = HashSet::new();
    let now = Instant::now();
    attempted.insert(1, now);
    attempted.insert(2, now);
    // snapped=true: attempted -> snapped.
    apply_auto_snap_result(&mut attempted, &mut snapped, 1, true);
    assert!(!attempted.contains_key(&1));
    assert!(snapped.contains(&1));
    // snapped=false: dropped from attempted, not in snapped.
    apply_auto_snap_result(&mut attempted, &mut snapped, 2, false);
    assert!(!attempted.contains_key(&2));
    assert!(!snapped.contains(&2));
    // Unknown hwnd: no panic, no spurious snapped entry on false.
    apply_auto_snap_result(&mut attempted, &mut snapped, 99, false);
    assert!(!snapped.contains(&99));
}

/* --------------------- F4: mirror + drag-start gate --------------------- */

#[test]
fn f4_mirror_replace_is_wholesale() {
    let first = mirror_from_entries(vec![(
        1,
        RectDto {
            x: 10,
            y: 20,
            w: 300,
            h: 200,
        },
    )]);
    assert_eq!(first.len(), 1);
    let r = first[&1];
    assert_eq!((r.left, r.top, r.right, r.bottom), (10, 20, 310, 220));
    // A later full-state payload replaces wholesale: hwnd 1 is gone.
    let second = mirror_from_entries(vec![(
        2,
        RectDto {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        },
    )]);
    assert!(!second.contains_key(&1), "stale entries must not survive");
    assert!(second.contains_key(&2));
    assert!(mirror_from_entries(vec![]).is_empty());
}

#[test]
fn f4_drag_start_restore_gate_matrix() {
    use windows::Win32::Foundation::RECT;
    let rect = RECT {
        left: 5,
        top: 6,
        right: 505,
        bottom: 406,
    };
    // Zone the window is snapped to, and a current rect matching it.
    let zones: Vec<(i32, Rect)> = vec![(
        1,
        Rect {
            x: 0,
            y: 0,
            w: 960,
            h: 1040,
        },
    )];
    let no_applied: Vec<(i32, Rect)> = Vec::new();
    let snapped = Rect {
        x: 8,
        y: 8,
        w: 960,
        h: 1040,
    };
    // A manually resized window: size matches no zone.
    let unsnapped = Rect {
        x: 100,
        y: 100,
        w: 500,
        h: 400,
    };
    let mut mirror: HashMap<isize, RECT> = HashMap::new();
    mirror.insert(42, rect);
    // Setting off: no action, entry kept.
    assert_eq!(
        drag_start_action(&mut mirror, 42, false, false, snapped, &zones, &no_applied),
        DragStartAction::None
    );
    assert!(mirror.contains_key(&42));
    // Resize cursor: no action, entry kept.
    assert_eq!(
        drag_start_action(&mut mirror, 42, true, true, snapped, &zones, &no_applied),
        DragStartAction::None
    );
    assert!(mirror.contains_key(&42));
    // Unknown hwnd: no action.
    assert_eq!(
        drag_start_action(&mut mirror, 7, true, false, snapped, &zones, &no_applied),
        DragStartAction::None
    );
    // Still snapped: Restore with the mirrored rect, entry consumed
    // (no double-restore on a second MOVESIZESTART).
    assert_eq!(
        drag_start_action(&mut mirror, 42, true, false, snapped, &zones, &no_applied),
        DragStartAction::Restore(rect)
    );
    assert!(!mirror.contains_key(&42));
    assert_eq!(
        drag_start_action(&mut mirror, 42, true, false, snapped, &zones, &no_applied),
        DragStartAction::None
    );
    // No longer snapped: Stale, entry consumed locally (the caller
    // forwards UnsnapConsumed so the worker drops its entry too).
    mirror.insert(42, rect);
    assert_eq!(
        drag_start_action(&mut mirror, 42, true, false, unsnapped, &zones, &no_applied),
        DragStartAction::Stale
    );
    assert!(!mirror.contains_key(&42));
    assert_eq!(
        drag_start_action(&mut mirror, 42, true, false, unsnapped, &zones, &no_applied),
        DragStartAction::None
    );
    // N1: window snapped into the APPLIED profile's zone but not the
    // selected profile's (Home-select without Apply): still Restore,
    // never Stale. Selected zones here are the 960-wide left half;
    // the applied zone is a different 500x400 rect at (100,100) --
    // exactly the manually-resized-looking `unsnapped` rect above.
    let applied_zones: Vec<(i32, Rect)> = vec![(9, unsnapped)];
    mirror.insert(42, rect);
    assert_eq!(
        drag_start_action(
            &mut mirror,
            42,
            true,
            false,
            unsnapped,
            &zones,
            &applied_zones
        ),
        DragStartAction::Restore(rect),
        "applied-profile match must restore, not drop as stale (N1)"
    );
    assert!(!mirror.contains_key(&42));
    // And a window matching NEITHER selected nor applied is still Stale.
    mirror.insert(42, rect);
    assert_eq!(
        drag_start_action(
            &mut mirror,
            42,
            true,
            false,
            snapped,
            &no_applied,
            &applied_zones
        ),
        DragStartAction::Stale
    );
}

#[test]
fn f7_notifier_syncs() {
    let queue = Arc::new(NativeQueue::new());
    let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
    // sync_auto_snap derives from Settings.
    let mut settings = crate::core::config::default_config().settings;
    settings.auto_snap_new_windows = true;
    notifier.sync_auto_snap(&settings);
    let drained = queue.drain();
    assert_eq!(drained.len(), 1);
    match &drained[0] {
        NativeMessage::SetAutoSnap { enabled } => assert!(*enabled),
        other => panic!("unexpected message: {other:?}"),
    }
    // auto_snap_result pushes the per-hwnd outcome.
    notifier.auto_snap_result(55, true);
    let drained = queue.drain();
    match &drained[0] {
        NativeMessage::AutoSnapResult { hwnd, snapped } => {
            assert_eq!(*hwnd, 55);
            assert!(*snapped);
        }
        other => panic!("unexpected message: {other:?}"),
    }
    // sync_unsnap_mirror converts the whole cache.
    let mut cache = crate::platform::win32::UnsnapCache::default();
    cache.map.insert(
        77,
        windows::Win32::Foundation::RECT {
            left: 1,
            top: 2,
            right: 301,
            bottom: 202,
        },
    );
    notifier.sync_unsnap_mirror(
        &cache,
        vec![RectDto {
            x: 10,
            y: 20,
            w: 960,
            h: 1040,
        }],
    );
    let drained = queue.drain();
    match &drained[0] {
        NativeMessage::UnsnapMirror {
            entries,
            applied_zones,
        } => {
            // N1: applied zones ride along in the same payload.
            assert_eq!(applied_zones.len(), 1);
            assert_eq!(
                (
                    applied_zones[0].x,
                    applied_zones[0].y,
                    applied_zones[0].w,
                    applied_zones[0].h
                ),
                (10, 20, 960, 1040)
            );
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].0, 77);
            assert_eq!(
                (
                    entries[0].1.x,
                    entries[0].1.y,
                    entries[0].1.w,
                    entries[0].1.h
                ),
                (1, 2, 300, 200)
            );
        }
        other => panic!("unexpected message: {other:?}"),
    }
}
