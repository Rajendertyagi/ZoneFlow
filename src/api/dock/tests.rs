//! Headless WP-2 & WP-3 unit tests for `crate::api::dock`.

use super::coordinator::{
    detach_slot, disable_all_slots, enqueue_slot_move, handle_identity_verification, retry_slot,
    step_verifications, DockDispatchAction,
};
use super::relayout::{
    abort_relayout_keeping_unresolved_protected, plan_and_dispatch_relayout,
    record_relayout_settlement, RelayoutCommitOutcome,
};
use super::{DockRuntime, DockSlotStatus, ManagedSlotRuntime, OriginalWindowState};
use crate::core::dock::{
    combined_work_area, DockLayoutRequest, DockOwnershipRegistry, DockReservation, DockSide,
    ObservedWindowState, QuarantinedExclusion,
};
use crate::core::engine_core::Rect;
use crate::platform::win32::{IdentityVerification, WindowIdentity};
use std::time::{Duration, Instant};

fn test_identity(hwnd: isize, pid: u32) -> WindowIdentity {
    WindowIdentity {
        hwnd,
        pid,
        process_creation_time: 1000 + pid as u64,
        exe_path_normalized: "c:\\apps\\tool.exe".into(),
        class_name: "ToolWnd".into(),
    }
}

fn attach_test_slot(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    slot_id: &str,
    hwnd: isize,
    side: DockSide,
    origin: Rect,
) -> u64 {
    let epoch = runtime.next_identity_epoch();
    let mut slot = ManagedSlotRuntime::new(slot_id, side, true);
    slot.status = DockSlotStatus::Attached;
    slot.attached_identity = Some(test_identity(hwnd, 42));
    slot.identity_epoch = epoch;
    slot.last_landed_rect = Some(origin);
    runtime.slots.insert(slot_id.into(), slot);
    runtime.capture_original_state_once(OriginalWindowState {
        hwnd,
        visible_rect: origin,
        was_zoomed: false,
        was_iconic: false,
        was_topmost: false,
    });
    ownership.claim_tentative(hwnd, slot_id, false).unwrap();
    epoch
}

#[test]
fn stale_layout_generation_settles_transaction_without_committing_old_reservations() {
    let t0 = Instant::now();
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    let origin = Rect {
        x: 100,
        y: 100,
        w: 500,
        h: 500,
    };
    let target_g1 = Rect {
        x: 0,
        y: 0,
        w: 400,
        h: 1040,
    };
    let target_g2 = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    let mut quar_ex = Vec::new();
    let epoch = attach_test_slot(&mut runtime, &mut ownership, "s1", 101, DockSide::Left, origin);

    // Gen 1 active move, then Gen 2 supersedes it while Gen 1 is still active.
    let g1 = runtime.bump_layout_generation();
    let mv1 = enqueue_slot_move(
        &mut runtime,
        101,
        origin,
        target_g1,
        target_g1,
        None,
        None,
        None,
        g1,
        epoch,
        t0,
    )
    .expect("g1 dispatched");
    let g2 = runtime.bump_layout_generation();
    assert!(enqueue_slot_move(
        &mut runtime,
        101,
        target_g1,
        target_g2,
        target_g2,
        None,
        None,
        None,
        g2,
        epoch,
        t0,
    )
    .is_none());

    // Two stable reads at target_g1 verify mv1 -> MUST settle mv1, flag stale_generation=true,
    // and promote g2 immediately so the queue never stalls.
    let obs = ObservedWindowState::rect_only(target_g1);
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        &mut quar_ex,
        t0 + Duration::from_millis(40),
        |_| Some(obs),
        |_| IdentityVerification::Match,
    );
    let step2 = step_verifications(
        &mut runtime,
        &mut ownership,
        &mut quar_ex,
        t0 + Duration::from_millis(80),
        |_| Some(obs),
        |_| IdentityVerification::Match,
    );

    assert!(step2.actions.iter().any(|a| matches!(
        a,
        DockDispatchAction::MoveSettled {
            tx_id,
            stale_generation: true,
            ..
        } if *tx_id == mv1.tx_id
    )));
    assert!(step2.actions.iter().any(|a| matches!(
        a,
        DockDispatchAction::DispatchMove(next) if next.layout_generation == g2
    )));
    // Stale generation commit attempt is rejected cleanly.
    assert_eq!(
        record_relayout_settlement(&mut runtime, raw, &quar_ex, g1, 101, target_g1),
        RelayoutCommitOutcome::StaleOrInactive
    );
}

#[test]
fn quarantine_blocks_concurrent_retry_detach_and_disable_until_reconciled() {
    let t0 = Instant::now();
    let origin = Rect {
        x: 100,
        y: 100,
        w: 600,
        h: 500,
    };
    let target = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    let mut quar_ex = Vec::new();
    let epoch = attach_test_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        202,
        DockSide::Right,
        origin,
    );

    let mv = enqueue_slot_move(
        &mut runtime,
        202,
        origin,
        target,
        target,
        Some(false),
        Some(false),
        Some(true),
        1,
        epoch,
        t0,
    )
    .expect("dispatched");

    // Time out move -> enters quarantine + records conservative exclusion.
    let t_timeout = t0 + Duration::from_millis(700);
    let res = step_verifications(
        &mut runtime,
        &mut ownership,
        &mut quar_ex,
        t_timeout,
        |_| Some(ObservedWindowState::new(origin, false, false, false)),
        |_| IdentityVerification::Match,
    );
    assert!(res.actions.iter().any(|a| matches!(
        a,
        DockDispatchAction::MoveQuarantined { tx_id, .. } if *tx_id == mv.tx_id
    )));
    assert!(runtime.queue.is_quarantined(202));
    assert_eq!(quar_ex.len(), 1);

    // Retry, Detach, and Disable while quarantined MUST ALL queue (never dispatch concurrently).
    assert!(retry_slot(&mut runtime, "s1", origin, target, target, Some(true), t_timeout)
        .unwrap()
        .is_none());
    assert!(detach_slot(&mut runtime, "s1", origin, t_timeout)
        .unwrap()
        .is_none());
    assert!(disable_all_slots(&mut runtime, |_| Some(origin), t_timeout).is_empty());
    assert!(runtime.queue.is_quarantined(202));

    // Partial match (geometry ok, topmost false) MUST NOT reconcile quarantine.
    let t_rec = t_timeout + Duration::from_millis(150);
    let partial = step_verifications(
        &mut runtime,
        &mut ownership,
        &mut quar_ex,
        t_rec,
        |_| Some(ObservedWindowState::new(target, false, false, false)),
        |_| IdentityVerification::Match,
    );
    assert!(partial.actions.is_empty());
    assert!(runtime.queue.is_quarantined(202));

    // Full match reconciles quarantine, removes exclusion, and promotes queued disable/detach.
    let reconciled = step_verifications(
        &mut runtime,
        &mut ownership,
        &mut quar_ex,
        t_rec + Duration::from_millis(150),
        |_| Some(ObservedWindowState::new(target, false, false, true)),
        |_| IdentityVerification::Match,
    );
    assert!(!runtime.queue.is_quarantined(202));
    assert!(quar_ex.is_empty());
    assert!(reconciled
        .actions
        .iter()
        .any(|a| matches!(a, DockDispatchAction::QuarantineReconciled { .. })));
    assert!(reconciled
        .actions
        .iter()
        .any(|a| matches!(a, DockDispatchAction::DispatchMove(_))));
}

#[test]
fn three_way_identity_query_failure_fails_closed_while_confirmed_gone_clears_scoped_epoch() {
    let t0 = Instant::now();
    let origin = Rect {
        x: 50,
        y: 50,
        w: 500,
        h: 500,
    };
    let target = Rect {
        x: 0,
        y: 0,
        w: 400,
        h: 1040,
    };

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    let mut quar_ex = vec![QuarantinedExclusion {
        slot_id: "s1".into(),
        side: DockSide::Left,
        extent_px: 400,
    }];
    let epoch1 = attach_test_slot(&mut runtime, &mut ownership, "s1", 303, DockSide::Left, origin);
    assert!(enqueue_slot_move(
        &mut runtime,
        303,
        origin,
        target,
        target,
        None,
        None,
        None,
        1,
        epoch1,
        t0,
    )
    .is_some());

    // QueryFailure MUST fail closed: keep ownership, keep queue, keep quarantined exclusion.
    assert!(!handle_identity_verification(
        &mut runtime,
        &mut ownership,
        &mut quar_ex,
        303,
        epoch1,
        IdentityVerification::QueryFailure,
    ));
    assert!(ownership.is_dock_protected(303));
    assert!(runtime.queue.is_in_flight(303));
    assert_eq!(quar_ex.len(), 1);
    assert_eq!(runtime.slots["s1"].status, DockSlotStatus::Degraded);

    // ConfirmedGoneOrReplaced with wrong epoch (epoch1 + 1) does NOT clear epoch1.
    assert!(!handle_identity_verification(
        &mut runtime,
        &mut ownership,
        &mut quar_ex,
        303,
        epoch1 + 1,
        IdentityVerification::ConfirmedGoneOrReplaced,
    ));
    assert!(ownership.is_dock_protected(303));

    // ConfirmedGoneOrReplaced with matching epoch1 clears queue, ownership, original state & exclusion.
    assert!(handle_identity_verification(
        &mut runtime,
        &mut ownership,
        &mut quar_ex,
        303,
        epoch1,
        IdentityVerification::ConfirmedGoneOrReplaced,
    ));
    assert!(!ownership.is_dock_protected(303));
    assert!(!runtime.queue.is_in_flight(303));
    assert!(runtime.original_state(303).is_none());
    assert!(quar_ex.is_empty());
}

#[test]
fn original_window_state_preserved_across_rapid_relayout_and_retry() {
    let mut runtime = DockRuntime::new();
    let initial = OriginalWindowState {
        hwnd: 404,
        visible_rect: Rect {
            x: 120,
            y: 80,
            w: 900,
            h: 700,
        },
        was_zoomed: true,
        was_iconic: false,
        was_topmost: false,
    };
    runtime.capture_original_state_once(initial.clone());

    // Subsequent rapid relayout/retry captures for the same HWND must NOT overwrite `initial`.
    runtime.capture_original_state_once(OriginalWindowState {
        hwnd: 404,
        visible_rect: Rect {
            x: 0,
            y: 0,
            w: 400,
            h: 1040,
        },
        was_zoomed: false,
        was_iconic: false,
        was_topmost: true,
    });
    assert_eq!(runtime.original_state(404), Some(&initial));
}

#[test]
fn wide_left_to_right_relayout_defers_tiling_until_settlement_and_commits_atomically() {
    let t0 = Instant::now();
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    let old_rect = Rect {
        x: 0,
        y: 0,
        w: 800,
        h: 1040,
    };
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    let quar_ex = Vec::new();
    attach_test_slot(
        &mut runtime,
        &mut ownership,
        "wide",
        505,
        DockSide::Left,
        old_rect,
    );

    let committed = vec![DockReservation {
        side: DockSide::Left,
        extent_px: 800,
    }];
    let mut in_flight = Vec::new();
    let mut tiling_deferred = false;

    // Move wide 800px dock from Left -> Right: combined envelope leaves 320px (< 480).
    let reqs = vec![DockLayoutRequest {
        slot_id: "wide".into(),
        side: DockSide::Right,
        requested_px: 800,
        min_px: 300,
        max_px: 900,
        gap_px: 0,
        reserve_space: true,
        is_percent: false,
    }];
    let dispatch = plan_and_dispatch_relayout(
        &mut runtime,
        raw,
        &reqs,
        &committed,
        &quar_ex,
        &mut in_flight,
        &mut tiling_deferred,
        |_| old_rect,
        t0,
    )
    .expect("plan relayout");

    assert!(dispatch.tiling_deferred);
    assert!(tiling_deferred);
    assert_eq!(dispatch.dispatched_moves.len(), 1);

    // Once the Right 800px move lands and settles, commit succeeds atomically.
    let landed = Rect {
        x: 1120,
        y: 0,
        w: 800,
        h: 1040,
    };
    match record_relayout_settlement(&mut runtime, raw, &quar_ex, dispatch.generation, 505, landed) {
        RelayoutCommitOutcome::ReadyToCommit {
            generation,
            next_reservations,
            effective_work_area,
        } => {
            assert_eq!(generation, dispatch.generation);
            assert_eq!(
                next_reservations,
                vec![DockReservation {
                    side: DockSide::Right,
                    extent_px: 800
                }]
            );
            assert_eq!(
                effective_work_area,
                Rect {
                    x: 0,
                    y: 0,
                    w: 1120,
                    h: 1040
                }
            );
        }
        other => panic!("expected ReadyToCommit, got {other:?}"),
    }
}

#[test]
fn partial_relayout_rollback_keeps_unresolved_geometry_protected() {
    let t0 = Instant::now();
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    let origin = Rect {
        x: 0,
        y: 0,
        w: 800,
        h: 1040,
    };
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    let quar_ex = Vec::new();
    attach_test_slot(
        &mut runtime,
        &mut ownership,
        "wide",
        606,
        DockSide::Left,
        origin,
    );

    let committed = vec![DockReservation {
        side: DockSide::Left,
        extent_px: 800,
    }];
    let mut in_flight = Vec::new();
    let mut tiling_deferred = false;

    let reqs = vec![DockLayoutRequest {
        slot_id: "wide".into(),
        side: DockSide::Right,
        requested_px: 800,
        min_px: 300,
        max_px: 900,
        gap_px: 0,
        reserve_space: true,
        is_percent: false,
    }];
    let _ = plan_and_dispatch_relayout(
        &mut runtime,
        raw,
        &reqs,
        &committed,
        &quar_ex,
        &mut in_flight,
        &mut tiling_deferred,
        |_| origin,
        t0,
    )
    .expect("plan relayout");

    // Abort while move is still pending: in_flight MUST stay protected and tiling stays deferred.
    abort_relayout_keeping_unresolved_protected(
        &mut runtime,
        raw,
        &committed,
        &mut in_flight,
        &quar_ex,
        &mut tiling_deferred,
        Some("wide"),
    );
    assert!(!in_flight.is_empty());
    assert!(tiling_deferred);
    assert!(combined_work_area(raw, &committed, Some(&in_flight), &quar_ex).is_err());
}
