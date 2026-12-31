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

#[test]
fn dock_producer_enforces_4_fixed_global_credits_and_never_releases_on_state_gen_or_hwnd_churn() {
    use crate::core::contracts::commands::{
        CommandPayload, DockLifecycleEvent, DockReconcileReasons,
    };
    use crate::platform::native::hooks::DockEventProducer;
    use crate::platform::native::queue::{DockNativeSyncSnapshot, DockProducerAcks};
    use std::collections::HashMap;

    let mut producer = DockEventProducer::default();
    let mut snap = DockNativeSyncSnapshot {
        tracked_hwnds: HashMap::from([
            (
                101,
                (1, crate::core::contracts::commands::TrackedRole::Companion),
            ),
            (
                102,
                (2, crate::core::contracts::commands::TrackedRole::Companion),
            ),
        ]),
        hooks_needed: true,
        watching_show: false,
        state_gen: 1,
        acks: DockProducerAcks::default(),
        show_hook_installed_gen: 0,
    };
    producer.apply_sync(&snap);

    producer.record_geometry(101);
    producer.record_lifecycle(DockLifecycleEvent::MoveSizeStart {
        hwnd: 101,
        binding_epoch: 1,
    });
    producer.record_work_area_changed();
    producer.record_reconcile(DockReconcileReasons {
        drag_recovery: true,
        ..Default::default()
    });

    let mut emitted = Vec::new();
    producer.flush(|p| {
        emitted.push(p);
        true
    });
    // Lifecycle-before-geometry gating holds geometry until lifecycle_ack_gen catches up.
    assert_eq!(emitted.len(), 3);
    assert!(emitted
        .iter()
        .any(|p| matches!(p, CommandPayload::DockLifecycleBatch { gen: 1, .. })));
    assert!(emitted
        .iter()
        .any(|p| matches!(p, CommandPayload::DockWorkAreaChanged { gen: 1 })));
    assert!(emitted
        .iter()
        .any(|p| matches!(p, CommandPayload::DockReconcile { gen: 1, .. })));
    assert_eq!(producer.in_flight_credits(), 3);

    // Ack lifecycle gen 1 so geometry is released into the 4th credit.
    snap.acks.lifecycle_ack_gen = 1;
    producer.apply_sync(&snap);
    let mut geom_emitted = Vec::new();
    producer.flush(|p| {
        geom_emitted.push(p);
        true
    });
    assert_eq!(geom_emitted.len(), 1);
    assert!(matches!(
        geom_emitted[0],
        CommandPayload::DockGeometryBatch { gen: 1, .. }
    ));
    // Re-record lifecycle so all 4 global credits are saturated for the churn check below.
    producer.record_lifecycle(DockLifecycleEvent::MoveSizeStart {
        hwnd: 101,
        binding_epoch: 1,
    });
    let mut life2 = Vec::new();
    producer.flush(|p| {
        life2.push(p);
        true
    });
    assert_eq!(life2.len(), 1);
    assert_eq!(producer.in_flight_credits(), 4);

    // Churn state_gen and tracked HWNDs repeatedly without advancing acks:
    // fixed global credits MUST stay at 4 and emit ZERO additional batches.
    for gen in 2..=10 {
        snap.state_gen = gen;
        snap.tracked_hwnds = HashMap::from([(
            200 + gen as isize,
            (
                gen,
                crate::core::contracts::commands::TrackedRole::Companion,
            ),
        )]);
        producer.apply_sync(&snap);
        producer.record_geometry(200 + gen as isize);
        producer.record_lifecycle(DockLifecycleEvent::Destroyed {
            hwnd: 200 + gen as isize,
            binding_epoch: gen,
        });
        producer.record_work_area_changed();
        producer.record_reconcile(DockReconcileReasons {
            startup_hook_ready: true,
            ..Default::default()
        });
    }
    let mut churn_emitted = Vec::new();
    producer.flush(|p| {
        churn_emitted.push(p);
        true
    });
    assert!(
        churn_emitted.is_empty(),
        "state_gen / HWND churn must NEVER release in-flight batch credits"
    );
    assert_eq!(producer.in_flight_credits(), 4);

    // Advancing geometry_ack_gen unlocks the geometry credit, but pending lifecycle still gates it.
    snap.acks.geometry_ack_gen = 1;
    producer.apply_sync(&snap);
    assert_eq!(producer.in_flight_credits(), 3);
    let mut gated = Vec::new();
    producer.flush(|p| {
        gated.push(p);
        true
    });
    assert!(
        gated.is_empty(),
        "geometry must remain gated while lifecycle events are pending"
    );

    // Advancing all remaining acks unlocks lifecycle, work_area, and reconcile first.
    snap.acks = DockProducerAcks {
        geometry_ack_gen: 1,
        lifecycle_ack_gen: 2,
        work_area_ack_gen: 1,
        reconcile_ack_gen: 1,
    };
    producer.apply_sync(&snap);
    assert_eq!(producer.in_flight_credits(), 0);
    let mut next = Vec::new();
    producer.flush(|p| {
        next.push(p);
        true
    });
    assert_eq!(next.len(), 3);
    assert!(next
        .iter()
        .any(|p| matches!(p, CommandPayload::DockLifecycleBatch { gen: 3, .. })));
    assert!(next
        .iter()
        .any(|p| matches!(p, CommandPayload::DockWorkAreaChanged { gen: 2 })));
    assert!(next
        .iter()
        .any(|p| matches!(p, CommandPayload::DockReconcile { gen: 2, .. })));

    // Once lifecycle_ack_gen catches up to 3, geometry dispatches.
    snap.acks.lifecycle_ack_gen = 3;
    producer.apply_sync(&snap);
    let mut after_life = Vec::new();
    producer.flush(|p| {
        after_life.push(p);
        true
    });
    assert_eq!(after_life.len(), 1);
    assert!(matches!(
        after_life[0],
        CommandPayload::DockGeometryBatch { gen: 2, .. }
    ));
}

#[test]
fn dock_producer_caps_overflow_and_latches_dock_reconcile() {
    use crate::core::contracts::commands::{CommandPayload, DockLifecycleEvent};
    use crate::platform::native::hooks::DockEventProducer;
    use crate::platform::native::queue::{DockNativeSyncSnapshot, DockProducerAcks};
    use std::collections::HashMap;

    let mut producer = DockEventProducer::default();
    let tracked: HashMap<isize, (u64, crate::core::contracts::commands::TrackedRole)> = (1..=80)
        .map(|h| {
            (
                h as isize,
                (1, crate::core::contracts::commands::TrackedRole::Companion),
            )
        })
        .collect();
    producer.apply_sync(&DockNativeSyncSnapshot {
        tracked_hwnds: tracked,
        hooks_needed: true,
        watching_show: false,
        state_gen: 1,
        acks: DockProducerAcks::default(),
        show_hook_installed_gen: 0,
    });

    // Overflow geometry (> 64 distinct tracked HWNDs).
    for h in 1..=80 {
        producer.record_geometry(h as isize);
    }
    // Overflow lifecycle (> 512 distinct events) with a Destroyed event that must be prioritized over non-Destroyed eviction.
    producer.record_lifecycle(DockLifecycleEvent::Destroyed {
        hwnd: 1,
        binding_epoch: 1,
    });
    for i in 2..=600 {
        producer.record_lifecycle(DockLifecycleEvent::MinimizeStart {
            hwnd: (i % 70 + 2) as isize,
            binding_epoch: 1,
        });
    }

    let mut emitted = Vec::new();
    producer.flush(|p| {
        emitted.push(p);
        true
    });

    // Geometry is gated behind pending lifecycle batches.
    assert!(
        !emitted
            .iter()
            .any(|p| matches!(p, CommandPayload::DockGeometryBatch { .. })),
        "geometry must wait until lifecycle batches drain and are acked"
    );

    let life = emitted
        .iter()
        .find_map(|p| match p {
            CommandPayload::DockLifecycleBatch { events, .. } => Some(events.clone()),
            _ => None,
        })
        .expect("lifecycle batch emitted");
    assert_eq!(life.len(), 64, "each lifecycle batch must cap at 64 events");
    assert!(
        matches!(
            life[0],
            DockLifecycleEvent::Destroyed {
                hwnd: 1,
                binding_epoch: 1
            }
        ),
        "overflow eviction must prefer evicting non-Destroyed events before Destroyed"
    );

    // Drain and ack remaining lifecycle batches until geometry is released.
    let mut geom_len = None;
    let mut acks = DockProducerAcks::default();
    for p in &emitted {
        if let CommandPayload::DockLifecycleBatch { gen, .. } = p {
            acks.lifecycle_ack_gen = *gen;
        }
        if let CommandPayload::DockReconcile { gen, .. } = p {
            acks.reconcile_ack_gen = *gen;
        }
    }
    let tracked_drain: HashMap<isize, (u64, crate::core::contracts::commands::TrackedRole)> = (1
        ..=80)
        .map(|h| {
            (
                h as isize,
                (1, crate::core::contracts::commands::TrackedRole::Companion),
            )
        })
        .collect();
    for _ in 0..16 {
        producer.apply_sync(&DockNativeSyncSnapshot {
            tracked_hwnds: tracked_drain.clone(),
            hooks_needed: true,
            watching_show: false,
            state_gen: 1,
            acks,
            show_hook_installed_gen: 0,
        });
        let mut batch = Vec::new();
        producer.flush(|p| {
            batch.push(p);
            true
        });
        for p in &batch {
            match p {
                CommandPayload::DockLifecycleBatch { gen, .. } => {
                    acks.lifecycle_ack_gen = *gen;
                }
                CommandPayload::DockGeometryBatch { updates, .. } => {
                    geom_len = Some(updates.len());
                }
                CommandPayload::DockReconcile { gen, .. } => {
                    acks.reconcile_ack_gen = *gen;
                }
                _ => {}
            }
        }
        if geom_len.is_some() {
            break;
        }
    }
    assert_eq!(
        geom_len.expect("geometry batch emitted after lifecycle drain"),
        64,
        "geometry batch must be capped at 64"
    );

    let reconcile = emitted
        .iter()
        .find_map(|p| match p {
            CommandPayload::DockReconcile { reasons, .. } => Some(*reasons),
            _ => None,
        })
        .expect("DockReconcile must be emitted on geometry + lifecycle overflow");
    assert!(reconcile.geometry_overflow);
    assert!(reconcile.lifecycle_overflow);
}

#[test]
fn dock_producer_collapses_consecutive_duplicates_without_reordering() {
    use crate::core::contracts::commands::{CommandPayload, DockLifecycleEvent};
    use crate::platform::native::hooks::DockEventProducer;

    let mut producer = DockEventProducer::default();
    let e_min = DockLifecycleEvent::MinimizeStart {
        hwnd: 55,
        binding_epoch: 3,
    };
    let e_res = DockLifecycleEvent::MinimizeEnd {
        hwnd: 55,
        binding_epoch: 3,
    };
    producer.record_lifecycle(e_min);
    producer.record_lifecycle(e_min); // consecutive duplicate -> collapsed
    producer.record_lifecycle(e_res);
    producer.record_lifecycle(e_res); // consecutive duplicate -> collapsed
    producer.record_lifecycle(e_min); // non-consecutive -> preserved in order!

    let mut emitted = Vec::new();
    producer.flush(|p| {
        emitted.push(p);
        true
    });
    assert_eq!(emitted.len(), 1);
    match &emitted[0] {
        CommandPayload::DockLifecycleBatch { events, .. } => {
            assert_eq!(events, &vec![e_min, e_res, e_min]);
        }
        other => panic!("unexpected payload: {other:?}"),
    }
}

#[test]
fn dock_show_candidate_eligibility_preserves_auto_snap_parity() {
    let base = eligible_facts();
    assert!(dock_show_candidate_eligible(&base));

    // Tool windows and owned popups can still be matched by Dock if explicitly
    // configured (Auto-Snap filters them out, while Dock only rejects shell,
    // invisible, minimized, child, cloaked, own-PID, and already-docked windows).
    let mut small = base.clone();
    small.width = 100;
    small.height = 100;
    assert!(!auto_snap_eligible(&small));
    assert!(dock_show_candidate_eligible(&small));

    // Own PID, invisible, minimized, cloaked, child, dock-protected, or excluded
    // shell classes must be rejected.
    let mut own = base.clone();
    own.pid = own.own_pid;
    assert!(!dock_show_candidate_eligible(&own));

    let mut cloaked = base.clone();
    cloaked.cloaked = true;
    assert!(!dock_show_candidate_eligible(&cloaked));

    let mut child = base.clone();
    child.child = true;
    assert!(!dock_show_candidate_eligible(&child));

    let mut protected = base.clone();
    protected.in_dock_protected = true;
    assert!(!dock_show_candidate_eligible(&protected));

    let mut tooltip = base;
    tooltip.class = "tooltips_class32".into();
    assert!(!dock_show_candidate_eligible(&tooltip));
}

#[test]
fn m2a_power_session_events_survive_overflow_and_pause_geometry_within_4_credits() {
    use crate::core::contracts::commands::{CommandPayload, DockLifecycleEvent, TrackedRole};
    use crate::platform::native::hooks::DockEventProducer;
    use crate::platform::native::queue::{DockNativeSyncSnapshot, DockProducerAcks};
    use std::collections::HashMap;

    let mut producer = DockEventProducer::default();
    let tracked: HashMap<isize, (u64, TrackedRole)> = (1..=10)
        .map(|h| (h as isize, (1, TrackedRole::Companion)))
        .collect();
    producer.apply_sync(&DockNativeSyncSnapshot {
        tracked_hwnds: tracked,
        hooks_needed: true,
        watching_show: false,
        state_gen: 1,
        acks: DockProducerAcks::default(),
        show_hook_installed_gen: 0,
    });

    // Flood 600 non-critical lifecycle events, then inject PowerSuspend + SessionLock,
    // then flood another 200 non-critical events AND record geometry updates.
    for i in 0..600 {
        producer.record_lifecycle(DockLifecycleEvent::MinimizeStart {
            hwnd: (i % 10 + 1) as isize,
            binding_epoch: 1,
        });
    }
    producer.record_lifecycle(DockLifecycleEvent::PowerSuspend);
    producer.record_lifecycle(DockLifecycleEvent::SessionLock);
    for i in 0..200 {
        producer.record_lifecycle(DockLifecycleEvent::MinimizeEnd {
            hwnd: (i % 10 + 1) as isize,
            binding_epoch: 1,
        });
    }
    producer.record_geometry(1);
    producer.record_geometry(2);

    assert!(
        producer.is_paused(),
        "producer must be paused after PowerSuspend + SessionLock"
    );

    let mut emitted = Vec::new();
    producer.flush(|p| {
        emitted.push(p);
        true
    });

    // Strictly within 4-credit budget, and ZERO DockGeometryBatch emitted while paused.
    assert!(producer.in_flight_credits() <= 4);
    assert!(
        !emitted
            .iter()
            .any(|p| matches!(p, CommandPayload::DockGeometryBatch { .. })),
        "DockGeometryBatch must be suppressed while paused by PowerSuspend/SessionLock"
    );
    // Lifecycle batch MUST be emitted first and MUST preserve PowerSuspend & SessionLock.
    assert!(
        matches!(
            emitted.first(),
            Some(CommandPayload::DockLifecycleBatch { .. })
        ),
        "lifecycle batch must flush before work-area/reconcile/geometry"
    );
    let mut all_lifecycle = Vec::new();
    let mut acks = DockProducerAcks::default();
    for p in &emitted {
        if let CommandPayload::DockLifecycleBatch { gen, events } = p {
            all_lifecycle.extend(events.iter().copied());
            acks.lifecycle_ack_gen = *gen;
        }
        if let CommandPayload::DockReconcile { gen, .. } = p {
            acks.reconcile_ack_gen = *gen;
        }
    }
    // Drain remaining lifecycle batches until empty to verify PowerSuspend & SessionLock survived.
    for _ in 0..16 {
        producer.apply_sync(&DockNativeSyncSnapshot {
            tracked_hwnds: HashMap::from([(1, (1, TrackedRole::Companion))]),
            hooks_needed: true,
            watching_show: false,
            state_gen: 1,
            acks,
            show_hook_installed_gen: 0,
        });
        let mut next = Vec::new();
        producer.flush(|p| {
            next.push(p);
            true
        });
        assert!(
            !next
                .iter()
                .any(|p| matches!(p, CommandPayload::DockGeometryBatch { .. })),
            "geometry must stay suppressed while still paused"
        );
        if next.is_empty() {
            break;
        }
        for p in &next {
            if let CommandPayload::DockLifecycleBatch { gen, events } = p {
                all_lifecycle.extend(events.iter().copied());
                acks.lifecycle_ack_gen = *gen;
            }
            if let CommandPayload::DockReconcile { gen, .. } = p {
                acks.reconcile_ack_gen = *gen;
            }
        }
    }
    assert!(
        all_lifecycle.contains(&DockLifecycleEvent::PowerSuspend),
        "PowerSuspend must survive 512+ lifecycle overflow"
    );
    assert!(
        all_lifecycle.contains(&DockLifecycleEvent::SessionLock),
        "SessionLock must survive 512+ lifecycle overflow"
    );

    // PowerResumeAutomatic must clear power_suspended ONLY — session_locked remains true,
    // so geometry MUST remain paused until SessionUnlock.
    producer.record_lifecycle(DockLifecycleEvent::PowerResumeAutomatic);
    assert!(
        producer.is_paused(),
        "PowerResumeAutomatic must NEVER clear session_locked"
    );
    producer.record_geometry(1);
    let mut after_auto = Vec::new();
    producer.flush(|p| {
        after_auto.push(p);
        true
    });
    assert!(
        !after_auto
            .iter()
            .any(|p| matches!(p, CommandPayload::DockGeometryBatch { .. })),
        "geometry must stay suppressed after PowerResumeAutomatic while session is still locked"
    );

    // Acknowledge lifecycle and send SessionUnlock -> now geometry unpauses and dispatches.
    for p in &after_auto {
        if let CommandPayload::DockLifecycleBatch { gen, .. } = p {
            acks.lifecycle_ack_gen = *gen;
        }
    }
    producer.apply_sync(&DockNativeSyncSnapshot {
        tracked_hwnds: HashMap::from([(1, (1, TrackedRole::Companion))]),
        hooks_needed: true,
        watching_show: false,
        state_gen: 1,
        acks,
        show_hook_installed_gen: 0,
    });
    producer.record_lifecycle(DockLifecycleEvent::SessionUnlock);
    assert!(!producer.is_paused());
    // Stale geometry recorded while paused was discarded; fresh post-unlock geometry waits for SessionUnlock ack.
    producer.record_geometry(1);
    let mut unlock_batch = Vec::new();
    producer.flush(|p| {
        unlock_batch.push(p);
        true
    });
    assert!(
        !unlock_batch
            .iter()
            .any(|p| matches!(p, CommandPayload::DockGeometryBatch { .. })),
        "geometry must not overtake the pending SessionUnlock lifecycle batch"
    );
    for p in &unlock_batch {
        if let CommandPayload::DockLifecycleBatch { gen, .. } = p {
            acks.lifecycle_ack_gen = *gen;
        }
    }
    producer.apply_sync(&DockNativeSyncSnapshot {
        tracked_hwnds: HashMap::from([(1, (1, TrackedRole::Companion))]),
        hooks_needed: true,
        watching_show: false,
        state_gen: 1,
        acks,
        show_hook_installed_gen: 0,
    });
    let mut after_unlock = Vec::new();
    producer.flush(|p| {
        after_unlock.push(p);
        true
    });
    assert!(
        after_unlock
            .iter()
            .any(|p| matches!(p, CommandPayload::DockGeometryBatch { .. })),
        "fresh geometry must resume once SessionUnlock is acked"
    );
}

#[test]
fn m2a_classify_power_and_session_messages_covers_all_required_codes() {
    use crate::core::contracts::commands::DockLifecycleEvent;
    use crate::platform::native::overlay::classify_power_or_session_message;
    use windows::Win32::UI::WindowsAndMessaging::{
        PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, WM_POWERBROADCAST,
        WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
    };

    assert_eq!(
        classify_power_or_session_message(WM_POWERBROADCAST, PBT_APMSUSPEND as usize),
        Some(DockLifecycleEvent::PowerSuspend)
    );
    assert_eq!(
        classify_power_or_session_message(WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC as usize),
        Some(DockLifecycleEvent::PowerResumeAutomatic)
    );
    assert_eq!(
        classify_power_or_session_message(WM_POWERBROADCAST, PBT_APMRESUMESUSPEND as usize),
        Some(DockLifecycleEvent::PowerResumeSuspend)
    );
    assert_eq!(
        classify_power_or_session_message(WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK as usize),
        Some(DockLifecycleEvent::SessionLock)
    );
    assert_eq!(
        classify_power_or_session_message(WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK as usize),
        Some(DockLifecycleEvent::SessionUnlock)
    );
    assert_eq!(classify_power_or_session_message(0, 0), None);
}

#[test]
fn m2_self_audit_cross_domain_session_lock_survives_512_power_events() {
    use crate::core::contracts::commands::{CommandPayload, DockLifecycleEvent};
    use crate::platform::native::hooks::DockEventProducer;
    use crate::platform::native::queue::{DockNativeSyncSnapshot, DockProducerAcks};
    use std::collections::HashMap;

    let mut producer = DockEventProducer::default();
    let mut acks = DockProducerAcks::default();
    producer.apply_sync(&DockNativeSyncSnapshot {
        tracked_hwnds: HashMap::new(),
        hooks_needed: true,
        watching_show: false,
        state_gen: 1,
        acks,
        show_hook_installed_gen: 0,
    });

    // Saturate the 512-entry lifecycle queue with alternating power events.
    for i in 0..512 {
        let ev = if i % 2 == 0 {
            DockLifecycleEvent::PowerSuspend
        } else {
            DockLifecycleEvent::PowerResumeAutomatic
        };
        producer.record_lifecycle(ev);
    }

    // Now push the first SessionLock: it must NEVER be dropped.
    let evicted = producer.record_lifecycle(DockLifecycleEvent::SessionLock);
    assert!(
        !matches!(evicted, Some(DockLifecycleEvent::SessionLock)),
        "first cross-domain SessionLock must never be dropped on power-event saturation"
    );
    assert!(producer.is_paused());

    // Drain all lifecycle batches and verify SessionLock reaches the worker.
    let mut saw_session_lock = false;
    for _ in 0..16 {
        let mut emitted = Vec::new();
        producer.flush(|p| {
            emitted.push(p);
            true
        });
        if emitted.is_empty() {
            break;
        }
        for p in &emitted {
            match p {
                CommandPayload::DockLifecycleBatch { gen, events } => {
                    if events.contains(&DockLifecycleEvent::SessionLock) {
                        saw_session_lock = true;
                    }
                    acks.lifecycle_ack_gen = *gen;
                }
                CommandPayload::DockReconcile { gen, .. } => {
                    acks.reconcile_ack_gen = *gen;
                }
                _ => {}
            }
        }
        producer.apply_sync(&DockNativeSyncSnapshot {
            tracked_hwnds: HashMap::new(),
            hooks_needed: true,
            watching_show: false,
            state_gen: 1,
            acks,
            show_hook_installed_gen: 0,
        });
    }
    assert!(
        saw_session_lock,
        "SessionLock must be delivered to the worker even after 512 power events"
    );
}
