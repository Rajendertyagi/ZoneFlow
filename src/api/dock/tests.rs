//! Headless WP-2 & WP-3 unit tests for `crate::api::dock`.

use super::coordinator::{
    attach_slot, detach_slot, disable_all_slots, enqueue_slot_move, handle_identity_verification,
    retry_slot, step_verifications, DockDispatchAction,
};
use super::relayout::{
    plan_and_dispatch_relayout, record_relayout_settlement, record_relayout_slot_failed,
    replan_after_partial_failure, RelayoutCommitOutcome,
};
use super::{
    DockRuntime, DockSlotStatus, ManagedSlotRuntime, OriginalWindowState,
    QUARANTINE_RECONCILE_INTERVAL,
};
use crate::core::dock::{
    DockLayoutRequest, DockOwnershipRegistry, DockSide, MoveKind, ObservedWindowState,
    QuarantinedExclusion, SlotDockReservation,
};
use crate::core::engine_core::Rect;
use crate::platform::win32::{IdentityVerification, WindowIdentity};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const RAW_1080P: Rect = Rect {
    x: 0,
    y: 0,
    w: 1920,
    h: 1040,
};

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
    runtime.capture_original_state_once(
        hwnd,
        epoch,
        OriginalWindowState::from_visible_rect(origin, false, false, false),
    );
    ownership.claim_tentative(hwnd, slot_id, false).unwrap();
    epoch
}

#[test]
fn stale_layout_generation_settles_transaction_without_committing_old_reservations() {
    let t0 = Instant::now();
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
    let epoch = attach_test_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        101,
        DockSide::Left,
        origin,
    );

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
        MoveKind::AttachOrRelayout,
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
        MoveKind::AttachOrRelayout,
        t0,
    )
    .is_none());

    let obs = ObservedWindowState::rect_only(target_g1);
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(40),
        |_| Some(obs),
        |_| IdentityVerification::Match,
    );
    let step2 = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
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
    assert_eq!(
        record_relayout_settlement(&mut runtime, RAW_1080P, g1, 101, target_g1, false),
        RelayoutCommitOutcome::StaleOrInactive
    );
}

#[test]
fn quarantine_blocks_concurrent_retry_detach_and_disable_until_reconciled() {
    let t0 = Instant::now();
    // Stranded window physically occupying the right 300px edge strip (1620..1920).
    let stranded_right = Rect {
        x: 1620,
        y: 0,
        w: 300,
        h: 1040,
    };
    let target = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    let epoch = attach_test_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        202,
        DockSide::Right,
        stranded_right,
    );

    let mv = enqueue_slot_move(
        &mut runtime,
        202,
        stranded_right,
        target,
        target,
        Some(false),
        Some(false),
        Some(true),
        1,
        epoch,
        MoveKind::AttachOrRelayout,
        t0,
    )
    .expect("dispatched");

    // Time out move -> enters quarantine + records exact occupied edge exclusion (300px).
    let t_timeout = t0 + Duration::from_millis(700);
    let res = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t_timeout,
        |_| {
            Some(ObservedWindowState::new(
                stranded_right,
                false,
                false,
                false,
            ))
        },
        |_| IdentityVerification::Match,
    );
    assert!(res.actions.iter().any(|a| matches!(
        a,
        DockDispatchAction::MoveQuarantined { tx_id, exclusion: Some(ex), .. }
            if *tx_id == mv.tx_id && ex.extent_px == 300 && ex.side == DockSide::Right
    )));
    assert!(runtime.queue.is_quarantined(202));
    assert_eq!(runtime.occupied_exclusions.len(), 1);
    assert_eq!(runtime.occupied_exclusions["s1"].extent_px, 300);

    // Retry, Detach, and Disable while quarantined MUST ALL queue (never dispatch concurrently).
    assert!(retry_slot(
        &mut runtime,
        "s1",
        stranded_right,
        target,
        target,
        Some(true),
        t_timeout
    )
    .unwrap()
    .is_none());
    assert!(
        detach_slot(&mut runtime, "s1", RAW_1080P, stranded_right, t_timeout)
            .unwrap()
            .is_none()
    );
    assert!(
        disable_all_slots(&mut runtime, RAW_1080P, |_| Some(stranded_right), t_timeout).is_empty()
    );
    assert!(runtime.queue.is_quarantined(202));

    // Before quarantine check interval elapses, quarantine polling MUST NOT run.
    let mut polled_early = false;
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t_timeout + Duration::from_millis(20),
        |_| {
            polled_early = true;
            Some(ObservedWindowState::new(target, false, false, true))
        },
        |_| IdentityVerification::Match,
    );
    assert!(
        !polled_early,
        "quarantine polling must respect QUARANTINE_RECONCILE_INTERVAL"
    );

    // Partial match (geometry ok, topmost false) MUST NOT reconcile quarantine.
    let t_rec = t_timeout + QUARANTINE_RECONCILE_INTERVAL + Duration::from_millis(10);
    let partial = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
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
        RAW_1080P,
        t_rec + QUARANTINE_RECONCILE_INTERVAL + Duration::from_millis(10),
        |_| Some(ObservedWindowState::new(target, false, false, true)),
        |_| IdentityVerification::Match,
    );
    assert!(!runtime.queue.is_quarantined(202));
    assert!(runtime.occupied_exclusions.is_empty());
    assert!(reconciled
        .actions
        .iter()
        .any(|a| matches!(a, DockDispatchAction::QuarantineReconciled { .. })));
    assert!(reconciled
        .actions
        .iter()
        .any(|a| matches!(a, DockDispatchAction::DispatchMove(next) if next.kind.is_restore())));
}

#[test]
fn floating_timed_out_window_produces_zero_phantom_quarantine_exclusion() {
    let t0 = Instant::now();
    // Window stays floating in center (500..900), completely disjoint from right strip (1520..1920).
    let floating = Rect {
        x: 500,
        y: 200,
        w: 400,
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
    let epoch = attach_test_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        205,
        DockSide::Right,
        floating,
    );
    let _ = enqueue_slot_move(
        &mut runtime,
        205,
        floating,
        target,
        target,
        Some(false),
        Some(false),
        None,
        1,
        epoch,
        MoveKind::AttachOrRelayout,
        t0,
    )
    .expect("dispatched");

    let res = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(700),
        |_| Some(ObservedWindowState::new(floating, false, false, false)),
        |_| IdentityVerification::Match,
    );
    assert!(res.actions.iter().any(|a| matches!(
        a,
        DockDispatchAction::MoveQuarantined {
            exclusion: None,
            ..
        }
    )));
    assert!(runtime.occupied_exclusions.is_empty());
}

#[test]
fn three_way_identity_query_failure_fails_closed_and_advances_timer_while_confirmed_gone_clears_scoped_epoch(
) {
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
    runtime.occupied_exclusions.insert(
        "s1".into(),
        QuarantinedExclusion {
            slot_id: "s1".into(),
            side: DockSide::Left,
            extent_px: 400,
        },
    );
    let epoch1 = attach_test_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        303,
        DockSide::Left,
        origin,
    );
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
        MoveKind::AttachOrRelayout,
        t0,
    )
    .is_some());

    // QueryFailure in step_verifications MUST fail closed AND advance next_verify_at past `now`.
    let t1 = t0 + Duration::from_millis(40);
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t1,
        |_| Some(ObservedWindowState::rect_only(origin)),
        |_| IdentityVerification::QueryFailure,
    );
    assert!(ownership.is_dock_protected(303));
    assert!(runtime.queue.is_in_flight(303));
    assert_eq!(runtime.occupied_exclusions.len(), 1);
    assert_eq!(runtime.slots["s1"].status, DockSlotStatus::Degraded);
    assert!(
        runtime.next_verify_at().unwrap() > t1,
        "QueryFailure must advance next_verify_at past now to prevent busy loops"
    );

    // ConfirmedGoneOrReplaced with wrong epoch (epoch1 + 1) does NOT clear epoch1.
    assert!(!handle_identity_verification(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        303,
        epoch1 + 1,
        IdentityVerification::ConfirmedGoneOrReplaced,
    ));
    assert!(ownership.is_dock_protected(303));

    // ConfirmedGoneOrReplaced with matching epoch1 clears queue, ownership, original state & exclusion.
    assert!(handle_identity_verification(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        303,
        epoch1,
        IdentityVerification::ConfirmedGoneOrReplaced,
    ));
    assert!(!ownership.is_dock_protected(303));
    assert!(!runtime.queue.is_in_flight(303));
    assert!(runtime.original_state(303, epoch1).is_none());
    assert!(runtime.occupied_exclusions.is_empty());
}

#[test]
fn original_window_state_preserved_across_rapid_relayout_and_reattach() {
    let t0 = Instant::now();
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    runtime.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Right, true),
    );

    let initial_rect = Rect {
        x: 120,
        y: 80,
        w: 900,
        h: 700,
    };
    let dock_rect = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };
    let initial = OriginalWindowState::from_visible_rect(initial_rect, true, false, false);
    let _ = attach_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        test_identity(404, 42),
        initial,
        dock_rect,
        dock_rect,
        Some(true),
        t0,
    )
    .unwrap()
    .expect("initial attach dispatched");

    // Rapid detach while attach is still active queues detach; then rapid re-attach
    // replaces queued detach — OriginalWindowState must remain `initial`.
    assert!(detach_slot(
        &mut runtime,
        "s1",
        RAW_1080P,
        dock_rect,
        t0 + Duration::from_millis(10)
    )
    .unwrap()
    .is_none());
    let overwritten_attempt = OriginalWindowState::from_visible_rect(dock_rect, false, false, true);
    assert!(attach_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        test_identity(404, 42),
        overwritten_attempt,
        dock_rect,
        dock_rect,
        Some(true),
        t0 + Duration::from_millis(20),
    )
    .unwrap()
    .is_none());

    let epoch = runtime.slots["s1"].identity_epoch;
    assert_eq!(runtime.original_state(404, epoch), Some(&initial));
}

#[test]
fn wide_left_to_right_relayout_defers_tiling_until_settlement_and_commits_atomically() {
    let t0 = Instant::now();
    let old_rect = Rect {
        x: 0,
        y: 0,
        w: 800,
        h: 1040,
    };
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    attach_test_slot(
        &mut runtime,
        &mut ownership,
        "wide",
        505,
        DockSide::Left,
        old_rect,
    );
    runtime.committed_reservations.push(SlotDockReservation {
        slot_id: "wide".into(),
        side: DockSide::Left,
        extent_px: 800,
        gap_px: 0,
    });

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
        allow_min_size_expand: false,
    }];
    let dispatch = plan_and_dispatch_relayout(&mut runtime, RAW_1080P, &reqs, |_| old_rect, t0)
        .expect("plan relayout");

    assert!(dispatch.tiling_deferred);
    assert!(runtime.is_tiling_deferred(RAW_1080P));
    assert_eq!(dispatch.dispatched_moves.len(), 1);

    let landed = Rect {
        x: 1120,
        y: 0,
        w: 800,
        h: 1040,
    };
    match record_relayout_settlement(
        &mut runtime,
        RAW_1080P,
        dispatch.generation,
        505,
        landed,
        false,
    ) {
        RelayoutCommitOutcome::ReadyToCommit {
            generation,
            entries,
            effective_work_area,
        } => {
            assert_eq!(generation, dispatch.generation);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].0.side, DockSide::Right);
            assert_eq!(entries[0].0.extent_px, 800);
            assert_eq!(
                effective_work_area,
                Rect {
                    x: 0,
                    y: 0,
                    w: 1120,
                    h: 1040,
                }
            );
            let committed_area = runtime
                .replace_committed_reservations(RAW_1080P, generation, entries)
                .expect("atomic commit");
            assert_eq!(committed_area, effective_work_area);
            assert!(!runtime.is_tiling_deferred(RAW_1080P));
        }
        other => panic!("expected ReadyToCommit, got {other:?}"),
    }
}

#[test]
fn cross_generation_in_flight_reservations_preserved_without_overwrite() {
    let t0 = Instant::now();
    let origin = Rect {
        x: 400,
        y: 200,
        w: 600,
        h: 600,
    };
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    attach_test_slot(
        &mut runtime,
        &mut ownership,
        "wide",
        606,
        DockSide::Left,
        origin,
    );

    // Generation 1: Left 800px.
    let req_g1 = vec![DockLayoutRequest {
        slot_id: "wide".into(),
        side: DockSide::Left,
        requested_px: 800,
        min_px: 300,
        max_px: 900,
        gap_px: 0,
        reserve_space: true,
        is_percent: false,
        allow_min_size_expand: false,
    }];
    let d1 = plan_and_dispatch_relayout(&mut runtime, RAW_1080P, &req_g1, |_| origin, t0)
        .expect("g1 plan");
    assert!(!d1.tiling_deferred);

    // Before G1 settles, Generation 2 requests Right 800px: G1's Left 800px MUST NOT be
    // overwritten, so combined (G1 Left 800 + G2 Right 800 = 1600 -> 320px < 480) defers tiling.
    let req_g2 = vec![DockLayoutRequest {
        slot_id: "wide".into(),
        side: DockSide::Right,
        requested_px: 800,
        min_px: 300,
        max_px: 900,
        gap_px: 0,
        reserve_space: true,
        is_percent: false,
        allow_min_size_expand: false,
    }];
    let d2 = plan_and_dispatch_relayout(
        &mut runtime,
        RAW_1080P,
        &req_g2,
        |_| origin,
        t0 + Duration::from_millis(10),
    )
    .expect("g2 plan");

    assert!(runtime.in_flight_by_gen.contains_key(&d1.generation));
    assert!(runtime.in_flight_by_gen.contains_key(&d2.generation));
    assert!(d2.tiling_deferred);
    assert!(runtime.is_tiling_deferred(RAW_1080P));
}

#[test]
fn partial_failure_triggers_g_plus_1_corner_reclaim_for_healthy_slot() {
    let t0 = Instant::now();
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    let origin_left = Rect {
        x: 100,
        y: 100,
        w: 400,
        h: 400,
    };
    let origin_bottom = Rect {
        x: 500,
        y: 500,
        w: 600,
        h: 300,
    };
    attach_test_slot(
        &mut runtime,
        &mut ownership,
        "left",
        701,
        DockSide::Left,
        origin_left,
    );
    attach_test_slot(
        &mut runtime,
        &mut ownership,
        "bottom",
        702,
        DockSide::Bottom,
        origin_bottom,
    );

    let reqs = vec![
        DockLayoutRequest {
            slot_id: "left".into(),
            side: DockSide::Left,
            requested_px: 400,
            min_px: 200,
            max_px: 600,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "bottom".into(),
            side: DockSide::Bottom,
            requested_px: 240,
            min_px: 150,
            max_px: 400,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        },
    ];
    let d1 = plan_and_dispatch_relayout(&mut runtime, RAW_1080P, &reqs, |_| origin_left, t0)
        .expect("g1 plan");
    // In G1, Left yields the bottom corner to Bottom (y = 0, h = 800).
    let g1_left = d1
        .dispatched_moves
        .iter()
        .find(|m| m.hwnd == 701)
        .expect("left dispatched");
    assert_eq!(g1_left.desired_visible.y, 0);
    assert_eq!(g1_left.desired_visible.h, 800);

    // Left settles at its G1 rect, then Bottom is confirmed destroyed -> G1 drains with ReplanRequired.
    assert_eq!(
        record_relayout_settlement(
            &mut runtime,
            RAW_1080P,
            d1.generation,
            701,
            g1_left.desired_visible,
            false,
        ),
        RelayoutCommitOutcome::InProgress { remaining: 1 }
    );
    let _ = runtime.queue.finish_active(
        701,
        g1_left.tx_id,
        crate::core::dock::MoveCompletion::Settled,
        g1_left.desired_visible,
        t0 + Duration::from_millis(80),
    );
    let epoch_bottom = runtime.slots["bottom"].identity_epoch;
    assert!(handle_identity_verification(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        702,
        epoch_bottom,
        IdentityVerification::ConfirmedGoneOrReplaced,
    ));

    let outcome =
        record_relayout_slot_failed(&mut runtime, RAW_1080P, d1.generation, 702, Some("bottom"));
    match outcome {
        RelayoutCommitOutcome::ReplanRequired {
            generation,
            failed_slots,
            expanded_requests,
        } => {
            assert_eq!(generation, d1.generation);
            assert_eq!(failed_slots, vec!["bottom".to_string()]);
            let g2_moves = replan_after_partial_failure(
                &mut runtime,
                RAW_1080P,
                generation,
                &failed_slots,
                &expanded_requests,
                |_| g1_left.desired_visible,
                t0 + Duration::from_millis(90),
            );
            // In G+1, Left reclaims the full 1040px height (y = 0, h = 1040)!
            let g2_left = g2_moves
                .iter()
                .find(|m| m.hwnd == 701)
                .expect("left re-dispatched in G+1");
            assert_eq!(g2_left.desired_visible.y, 0);
            assert_eq!(g2_left.desired_visible.h, 1040);
        }
        other => panic!("expected ReplanRequired, got {other:?}"),
    }
}

#[test]
fn min_size_clamp_expands_when_allowed_and_rolls_back_when_disallowed() {
    let t0 = Instant::now();
    let origin = Rect {
        x: 200,
        y: 200,
        w: 500,
        h: 500,
    };

    // Case 1: allow_min_size_expand = false -> ReplanRequired with failed_slots -> RollbackRestore.
    let mut rt_block = DockRuntime::new();
    let mut own_block = DockOwnershipRegistry::default();
    attach_test_slot(
        &mut rt_block,
        &mut own_block,
        "s1",
        801,
        DockSide::Right,
        origin,
    );
    let req_block = vec![DockLayoutRequest {
        slot_id: "s1".into(),
        side: DockSide::Right,
        requested_px: 300,
        min_px: 200,
        max_px: 600,
        gap_px: 0,
        reserve_space: true,
        is_percent: false,
        allow_min_size_expand: false,
    }];
    let d_block = plan_and_dispatch_relayout(&mut rt_block, RAW_1080P, &req_block, |_| origin, t0)
        .expect("plan block");
    let clamped_rect = Rect {
        x: 1420,
        y: 0,
        w: 500,
        h: 1040,
    };
    let out_block = record_relayout_settlement(
        &mut rt_block,
        RAW_1080P,
        d_block.generation,
        801,
        clamped_rect,
        true,
    );
    assert!(matches!(
        out_block,
        RelayoutCommitOutcome::ReplanRequired { ref failed_slots, .. } if failed_slots == &vec!["s1".to_string()]
    ));
    assert_eq!(
        rt_block.slots["s1"].last_error.as_deref(),
        Some("blocked_min_size")
    );

    // Case 2: allow_min_size_expand = true -> ReplanRequired with expanded_requests["s1"] == 500.
    let mut rt_exp = DockRuntime::new();
    let mut own_exp = DockOwnershipRegistry::default();
    attach_test_slot(
        &mut rt_exp,
        &mut own_exp,
        "s1",
        802,
        DockSide::Right,
        origin,
    );
    let req_exp = vec![DockLayoutRequest {
        slot_id: "s1".into(),
        side: DockSide::Right,
        requested_px: 300,
        min_px: 200,
        max_px: 600,
        gap_px: 0,
        reserve_space: true,
        is_percent: false,
        allow_min_size_expand: true,
    }];
    let d_exp =
        plan_and_dispatch_relayout(&mut rt_exp, RAW_1080P, &req_exp, |_| origin, t0).expect("plan");
    let out_exp = record_relayout_settlement(
        &mut rt_exp,
        RAW_1080P,
        d_exp.generation,
        802,
        clamped_rect,
        true,
    );
    match out_exp {
        RelayoutCommitOutcome::ReplanRequired {
            failed_slots,
            expanded_requests,
            ..
        } => {
            assert!(failed_slots.is_empty());
            assert_eq!(expanded_requests.get("s1"), Some(&500));
            let _ = rt_exp.queue.finish_active(
                802,
                d_exp.dispatched_moves[0].tx_id,
                crate::core::dock::MoveCompletion::Settled,
                clamped_rect,
                t0 + Duration::from_millis(80),
            );
            let moves = replan_after_partial_failure(
                &mut rt_exp,
                RAW_1080P,
                d_exp.generation,
                &failed_slots,
                &expanded_requests,
                |_| clamped_rect,
                t0 + Duration::from_millis(90),
            );
            assert_eq!(moves.len(), 1);
            assert_eq!(moves[0].desired_visible.w, 500);
        }
        other => panic!("expected ReplanRequired with expansion, got {other:?}"),
    }
}

#[test]
fn display_shrink_enqueues_serialized_detach_restore_for_shed_slot() {
    let t0 = Instant::now();
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    let origin1 = Rect {
        x: 50,
        y: 50,
        w: 400,
        h: 400,
    };
    let origin2 = Rect {
        x: 600,
        y: 50,
        w: 400,
        h: 400,
    };
    attach_test_slot(
        &mut runtime,
        &mut ownership,
        "primary",
        901,
        DockSide::Left,
        origin1,
    );
    attach_test_slot(
        &mut runtime,
        &mut ownership,
        "secondary",
        902,
        DockSide::Right,
        origin2,
    );

    // Shrink display to 900px wide: 480px tiling floor leaves only 420px for docks,
    // so secondary (lowest priority, min 300px) must be cleanly detached via DetachRestore.
    let small_raw = Rect {
        x: 0,
        y: 0,
        w: 900,
        h: 720,
    };
    let reqs = vec![
        DockLayoutRequest {
            slot_id: "primary".into(),
            side: DockSide::Left,
            requested_px: 300,
            min_px: 260,
            max_px: 400,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "secondary".into(),
            side: DockSide::Right,
            requested_px: 300,
            min_px: 260,
            max_px: 400,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        },
    ];
    let dispatch = plan_and_dispatch_relayout(&mut runtime, small_raw, &reqs, |_| origin1, t0)
        .expect("shrink plan");

    assert_eq!(
        dispatch.detached_for_display_shrink,
        vec!["secondary".to_string()]
    );
    assert!(dispatch
        .dispatched_moves
        .iter()
        .any(|m| m.hwnd == 902 && m.kind == MoveKind::DetachRestore));
    assert!(dispatch
        .dispatched_moves
        .iter()
        .any(|m| m.hwnd == 901 && m.kind == MoveKind::AttachOrRelayout));
    assert_eq!(
        runtime.slots["secondary"].last_error.as_deref(),
        Some("detached_display_too_small")
    );
    let _ = HashMap::<String, i32>::new();
}

#[test]
fn superseded_generations_are_pruned_from_in_flight_reservations_without_leaking() {
    let t0 = Instant::now();
    let origin = Rect {
        x: 400,
        y: 200,
        w: 600,
        h: 600,
    };
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    attach_test_slot(
        &mut runtime,
        &mut ownership,
        "wide",
        610,
        DockSide::Left,
        origin,
    );

    // Gen 1: Left 400px (becomes active).
    let req_left_400 = vec![DockLayoutRequest {
        slot_id: "wide".into(),
        side: DockSide::Left,
        requested_px: 400,
        min_px: 200,
        max_px: 900,
        gap_px: 0,
        reserve_space: true,
        is_percent: false,
        allow_min_size_expand: false,
    }];
    let d1 = plan_and_dispatch_relayout(&mut runtime, RAW_1080P, &req_left_400, |_| origin, t0)
        .expect("g1 plan");

    // Gen 2: Right 800px (queued while Gen 1 is active).
    let req_right_800 = vec![DockLayoutRequest {
        slot_id: "wide".into(),
        side: DockSide::Right,
        requested_px: 800,
        min_px: 200,
        max_px: 900,
        gap_px: 0,
        reserve_space: true,
        is_percent: false,
        allow_min_size_expand: false,
    }];
    let d2 = plan_and_dispatch_relayout(
        &mut runtime,
        RAW_1080P,
        &req_right_800,
        |_| origin,
        t0 + Duration::from_millis(5),
    )
    .expect("g2 plan");
    assert!(runtime.in_flight_by_gen.contains_key(&d1.generation));
    assert!(runtime.in_flight_by_gen.contains_key(&d2.generation));

    // Gen 3: Left 350px (overwrites Gen 2 in PendingMoveQueue.queued).
    // Gen 2's Right 800px reservation MUST be pruned immediately so it never leaks.
    let req_left_350 = vec![DockLayoutRequest {
        slot_id: "wide".into(),
        side: DockSide::Left,
        requested_px: 350,
        min_px: 200,
        max_px: 900,
        gap_px: 0,
        reserve_space: true,
        is_percent: false,
        allow_min_size_expand: false,
    }];
    let d3 = plan_and_dispatch_relayout(
        &mut runtime,
        RAW_1080P,
        &req_left_350,
        |_| origin,
        t0 + Duration::from_millis(10),
    )
    .expect("g3 plan");

    assert!(runtime.in_flight_by_gen.contains_key(&d1.generation));
    assert!(
        !runtime.in_flight_by_gen.contains_key(&d2.generation),
        "superseded Gen 2 must be pruned from in_flight_by_gen"
    );
    assert!(runtime.in_flight_by_gen.contains_key(&d3.generation));
    assert_eq!(
        runtime.effective_work_area_checked(RAW_1080P).unwrap().w,
        1920 - 400,
        "superseded Right 800px must not reduce effective work area"
    );

    // Rapid burst of 20 replans must keep in_flight_by_gen bounded (at most active + queued = 2).
    for i in 0..20 {
        let req = vec![DockLayoutRequest {
            slot_id: "wide".into(),
            side: DockSide::Left,
            requested_px: 300 + (i % 5) * 10,
            min_px: 200,
            max_px: 900,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        }];
        let _ = plan_and_dispatch_relayout(
            &mut runtime,
            RAW_1080P,
            &req,
            |_| origin,
            t0 + Duration::from_millis(20 + i as u64),
        )
        .expect("burst replan");
        assert!(
            runtime.in_flight_by_gen.len() <= 2,
            "in_flight_by_gen must stay bounded across rapid replans"
        );
    }
}

#[test]
fn rollback_restore_retains_occupied_geometry_protection_until_verified() {
    let t0 = Instant::now();
    let original_floating = Rect {
        x: 100,
        y: 100,
        w: 500,
        h: 500,
    };
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    attach_test_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        811,
        DockSide::Right,
        original_floating,
    );

    let req = vec![DockLayoutRequest {
        slot_id: "s1".into(),
        side: DockSide::Right,
        requested_px: 300,
        min_px: 200,
        max_px: 600,
        gap_px: 0,
        reserve_space: true,
        is_percent: false,
        allow_min_size_expand: false,
    }];
    let d1 = plan_and_dispatch_relayout(&mut runtime, RAW_1080P, &req, |_| original_floating, t0)
        .expect("plan");
    let clamped_rect = Rect {
        x: 1420,
        y: 0,
        w: 500,
        h: 1040,
    };
    let _ = runtime.queue.finish_active(
        811,
        d1.dispatched_moves[0].tx_id,
        crate::core::dock::MoveCompletion::Settled,
        clamped_rect,
        t0 + Duration::from_millis(80),
    );
    let outcome = record_relayout_settlement(
        &mut runtime,
        RAW_1080P,
        d1.generation,
        811,
        clamped_rect,
        true,
    );
    let (failed_slots, expanded) = match outcome {
        RelayoutCommitOutcome::ReplanRequired {
            failed_slots,
            expanded_requests,
            ..
        } => (failed_slots, expanded_requests),
        other => panic!("expected ReplanRequired, got {other:?}"),
    };

    // Roll back while window is still physically occupying Right 500px (1420..1920).
    let t_rb = t0 + Duration::from_millis(90);
    let rb_moves = replan_after_partial_failure(
        &mut runtime,
        RAW_1080P,
        d1.generation,
        &failed_slots,
        &expanded,
        |_| clamped_rect,
        t_rb,
    );
    assert_eq!(rb_moves.len(), 1);
    assert_eq!(rb_moves[0].kind, MoveKind::RollbackRestore);

    // BEFORE restoration is verified, occupied Right 500px MUST remain protected!
    assert!(runtime.occupied_exclusions.contains_key("s1"));
    assert_eq!(
        runtime.effective_work_area_checked(RAW_1080P).unwrap().w,
        1920 - 500,
        "occupied edge must remain protected while RollbackRestore is unverified"
    );

    // Once RollbackRestore verifies at original floating rect, protection releases cleanly.
    let restored_obs = ObservedWindowState::new(original_floating, false, false, false);
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t_rb + Duration::from_millis(40),
        |_| Some(restored_obs),
        |_| IdentityVerification::Match,
    );
    let step2 = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t_rb + Duration::from_millis(80),
        |_| Some(restored_obs),
        |_| IdentityVerification::Match,
    );
    assert!(step2.actions.iter().any(|a| matches!(
        a,
        DockDispatchAction::DetachCompleted {
            kind: MoveKind::RollbackRestore,
            ..
        }
    )));
    assert!(runtime.occupied_exclusions.is_empty());
    assert!(!ownership.is_dock_protected(811));
    assert_eq!(
        runtime.effective_work_area_checked(RAW_1080P).unwrap().w,
        1920
    );
}

#[test]
fn quarantine_reconciliation_commits_verified_reservation_for_attached_slot() {
    let t0 = Instant::now();
    let stranded_right = Rect {
        x: 1620,
        y: 0,
        w: 300,
        h: 1040,
    };
    let target = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    let epoch = attach_test_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        822,
        DockSide::Right,
        stranded_right,
    );
    let _ = enqueue_slot_move(
        &mut runtime,
        822,
        stranded_right,
        target,
        target,
        Some(false),
        Some(false),
        Some(true),
        1,
        epoch,
        MoveKind::AttachOrRelayout,
        t0,
    )
    .expect("dispatched");

    // Timeout enters quarantine with 300px exclusion and zero committed reservations.
    let t_timeout = t0 + Duration::from_millis(700);
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t_timeout,
        |_| {
            Some(ObservedWindowState::new(
                stranded_right,
                false,
                false,
                false,
            ))
        },
        |_| IdentityVerification::Match,
    );
    assert!(runtime.queue.is_quarantined(822));
    assert!(runtime.committed_reservations.is_empty());
    assert_eq!(runtime.occupied_exclusions["s1"].extent_px, 300);

    // Reconcile quarantine at full target rect with no queued follow-up move.
    let t_rec = t_timeout + QUARANTINE_RECONCILE_INTERVAL + Duration::from_millis(10);
    let res = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t_rec,
        |_| Some(ObservedWindowState::new(target, false, false, true)),
        |_| IdentityVerification::Match,
    );
    assert!(res
        .actions
        .iter()
        .any(|a| matches!(a, DockDispatchAction::QuarantineReconciled { .. })));
    assert!(runtime.occupied_exclusions.is_empty());
    assert_eq!(runtime.slots["s1"].status, DockSlotStatus::Attached);
    assert_eq!(
        runtime.committed_reservations.len(),
        1,
        "reconciled reserve_space dock MUST commit its verified reservation"
    );
    assert_eq!(runtime.committed_reservations[0].extent_px, 400);
    assert_eq!(
        runtime.effective_work_area_checked(RAW_1080P).unwrap().w,
        1920 - 400
    );
}

#[test]
fn rapid_reattachment_preserves_identity_verification_for_active_transaction() {
    let t0 = Instant::now();
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    runtime.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Right, true),
    );

    let orig = OriginalWindowState::from_visible_rect(
        Rect {
            x: 100,
            y: 100,
            w: 500,
            h: 500,
        },
        false,
        false,
        false,
    );
    let target = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };

    // 1. Attach identity A (pid 42).
    let id_a = test_identity(410, 42);
    let mv1 = attach_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        id_a.clone(),
        orig,
        target,
        target,
        None,
        t0,
    )
    .unwrap()
    .expect("first attach dispatched");
    let epoch_a = runtime.slots["s1"].identity_epoch;
    assert_eq!(mv1.identity_epoch, epoch_a);

    // 2. Rapid re-attach of the EXACT same identity A while active MUST preserve epoch_a.
    assert!(attach_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        id_a.clone(),
        orig,
        target,
        target,
        None,
        t0 + Duration::from_millis(5),
    )
    .unwrap()
    .is_none());
    assert_eq!(runtime.slots["s1"].identity_epoch, epoch_a);

    // 3. Rapid re-attach of a DIFFERENT identity B on the same HWND (recycled handle)
    //    bumps slot.identity_epoch to epoch_b while epoch_a is STILL active in the queue.
    let id_b = test_identity(410, 99);
    assert!(attach_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        id_b.clone(),
        orig,
        target,
        target,
        None,
        t0 + Duration::from_millis(10),
    )
    .unwrap()
    .is_none());
    let epoch_b = runtime.slots["s1"].identity_epoch;
    assert_ne!(epoch_b, epoch_a);

    // 4. Verification tick MUST still look up identity_a for the active epoch_a move,
    //    confirm it gone, clear ONLY epoch_a's queue entry, and preserve epoch_b's slot attachment.
    let mut verified_pids = Vec::new();
    let res = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(40),
        |_| Some(ObservedWindowState::rect_only(target)),
        |id| {
            verified_pids.push(id.pid);
            if id.pid == 42 {
                IdentityVerification::ConfirmedGoneOrReplaced
            } else {
                IdentityVerification::Match
            }
        },
    );
    assert_eq!(
        verified_pids,
        vec![42, 99],
        "both active prior transaction (42) and promoted newer transaction (99) must undergo identity verification"
    );
    assert!(res
        .actions
        .iter()
        .any(|a| matches!(a, DockDispatchAction::IdentityGone { hwnd: 410, .. })));
    assert_eq!(runtime.slots["s1"].identity_epoch, epoch_b);
    assert_eq!(runtime.slots["s1"].attached_identity, Some(id_b));
    assert!(ownership.is_dock_protected(410));
}

#[test]
fn multi_window_relayout_preserves_settled_slot_geometry_during_intermediate_state() {
    let t0 = Instant::now();
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    let orig_a = Rect {
        x: 50,
        y: 50,
        w: 400,
        h: 400,
    };
    let orig_b = Rect {
        x: 600,
        y: 50,
        w: 400,
        h: 400,
    };
    attach_test_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        901,
        DockSide::Left,
        orig_a,
    );
    attach_test_slot(
        &mut runtime,
        &mut ownership,
        "s2",
        902,
        DockSide::Top,
        orig_b,
    );

    let reqs = vec![
        DockLayoutRequest {
            slot_id: "s1".into(),
            side: DockSide::Left,
            requested_px: 300,
            min_px: 200,
            max_px: 500,
            gap_px: 0,
            is_percent: false,
            reserve_space: true,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "s2".into(),
            side: DockSide::Top,
            requested_px: 200,
            min_px: 150,
            max_px: 400,
            gap_px: 0,
            is_percent: false,
            reserve_space: true,
            allow_min_size_expand: false,
        },
    ];

    let dispatch = plan_and_dispatch_relayout(
        &mut runtime,
        RAW_1080P,
        &reqs,
        |h| if h == 901 { orig_a } else { orig_b },
        t0,
    )
    .unwrap();
    assert_eq!(dispatch.dispatched_moves.len(), 2);
    let target_s1 = dispatch
        .dispatched_moves
        .iter()
        .find(|m| m.hwnd == 901)
        .unwrap()
        .desired_visible;
    let target_s2 = dispatch
        .dispatched_moves
        .iter()
        .find(|m| m.hwnd == 902)
        .unwrap()
        .desired_visible;

    // Intermediate state: s1 settles FIRST while s2 has not moved yet!
    let obs_s1_settled = ObservedWindowState::new(target_s1, false, false, false);
    let obs_s2_pending = ObservedWindowState::new(orig_b, false, false, false);
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(40),
        |h| {
            Some(if h == 901 {
                obs_s1_settled
            } else {
                obs_s2_pending
            })
        },
        |_| IdentityVerification::Match,
    );
    let step2 = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(80),
        |h| {
            Some(if h == 901 {
                obs_s1_settled
            } else {
                obs_s2_pending
            })
        },
        |_| IdentityVerification::Match,
    );
    let settled_s1 = step2
        .actions
        .iter()
        .find_map(|a| match a {
            DockDispatchAction::MoveSettled {
                hwnd: 901,
                layout_generation,
                landed,
                clamped,
                ..
            } => Some((*layout_generation, *landed, *clamped)),
            _ => None,
        })
        .expect("s1 must settle first");

    // Even AFTER s1 left queue.active and BEFORE record_relayout_settlement / s2 settling,
    // s1's occupied Left 300px MUST remain protected in in_flight_by_gen!
    assert!(runtime.queue.active(901).is_none());
    assert!(runtime.committed_reservations.is_empty());
    let mid_area_before_record = runtime.effective_work_area_checked(RAW_1080P).unwrap();
    assert_eq!(mid_area_before_record.x, 300);
    assert_eq!(mid_area_before_record.w, 1920 - 300);
    assert_eq!(mid_area_before_record.y, 200);
    assert_eq!(mid_area_before_record.h, 1040 - 200);

    let outcome1 = record_relayout_settlement(
        &mut runtime,
        RAW_1080P,
        settled_s1.0,
        901,
        settled_s1.1,
        settled_s1.2,
    );
    assert_eq!(outcome1, RelayoutCommitOutcome::InProgress { remaining: 1 });

    // Triggering prune_superseded_in_flight() in the intermediate state MUST NOT drop s1!
    runtime.prune_superseded_in_flight();
    let mid_area_after_prune = runtime.effective_work_area_checked(RAW_1080P).unwrap();
    assert_eq!(mid_area_after_prune.x, 300);
    assert_eq!(mid_area_after_prune.w, 1920 - 300);
    assert_eq!(mid_area_after_prune.y, 200);
    assert_eq!(mid_area_after_prune.h, 1040 - 200);

    // Now s2 settles -> atomic commitment replaces committed_reservations and clears in_flight_by_gen.
    let obs_s2_settled = ObservedWindowState::new(target_s2, false, false, false);
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(120),
        |_| Some(obs_s2_settled),
        |_| IdentityVerification::Match,
    );
    let step4 = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(160),
        |_| Some(obs_s2_settled),
        |_| IdentityVerification::Match,
    );
    let settled_s2 = step4
        .actions
        .iter()
        .find_map(|a| match a {
            DockDispatchAction::MoveSettled {
                hwnd: 902,
                layout_generation,
                landed,
                clamped,
                ..
            } => Some((*layout_generation, *landed, *clamped)),
            _ => None,
        })
        .expect("s2 must settle");

    match record_relayout_settlement(
        &mut runtime,
        RAW_1080P,
        settled_s2.0,
        902,
        settled_s2.1,
        settled_s2.2,
    ) {
        RelayoutCommitOutcome::ReadyToCommit {
            generation,
            entries,
            ..
        } => {
            let final_area = runtime
                .replace_committed_reservations(RAW_1080P, generation, entries)
                .unwrap();
            assert_eq!(final_area.x, 300);
            assert_eq!(final_area.y, 200);
            assert_eq!(final_area.w, 1920 - 300);
            assert_eq!(final_area.h, 1040 - 200);
        }
        other => panic!("expected ReadyToCommit, got {other:?}"),
    }
    assert!(runtime.in_flight_by_gen.is_empty());
    assert_eq!(runtime.committed_reservations.len(), 2);
}

#[test]
fn recycled_hwnd_restarts_newer_transaction_with_own_captured_original_state() {
    let t0 = Instant::now();
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    runtime.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Right, true),
    );

    let orig_a = OriginalWindowState::from_visible_rect(
        Rect {
            x: 100,
            y: 100,
            w: 500,
            h: 500,
        },
        true,
        false,
        false,
    );
    let orig_b = OriginalWindowState::from_visible_rect(
        Rect {
            x: 320,
            y: 180,
            w: 720,
            h: 640,
        },
        false,
        false,
        true,
    );
    let target = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };

    // 1. Attach Window A (pid 42) on HWND 411.
    let id_a = test_identity(411, 42);
    let mv_a = attach_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        id_a,
        orig_a,
        target,
        target,
        None,
        t0,
    )
    .unwrap()
    .expect("A dispatched");
    let epoch_a = mv_a.identity_epoch;

    // 2. While A is still active, Window B (pid 99) recycles HWND 411 with distinct OriginalWindowState.
    let id_b = test_identity(411, 99);
    assert!(attach_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        id_b.clone(),
        orig_b,
        target,
        target,
        None,
        t0 + Duration::from_millis(10),
    )
    .unwrap()
    .is_none());
    let epoch_b = runtime.slots["s1"].identity_epoch;
    assert_ne!(epoch_a, epoch_b);

    // Both epochs preserve their own distinct OriginalWindowState!
    assert_eq!(runtime.original_state(411, epoch_a), Some(&orig_a));
    assert_eq!(runtime.original_state(411, epoch_b), Some(&orig_b));

    // 3. Identity verification confirms Window A gone: MUST clear epoch_a AND
    //    immediately promote + emit DispatchMove for Window B's queued transaction!
    let res = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(40),
        |_| {
            Some(ObservedWindowState::new(
                orig_b.visible_rect,
                false,
                false,
                true,
            ))
        },
        |id| {
            if id.pid == 42 {
                IdentityVerification::ConfirmedGoneOrReplaced
            } else {
                IdentityVerification::Match
            }
        },
    );
    assert!(res
        .actions
        .iter()
        .any(|a| matches!(a, DockDispatchAction::IdentityGone { hwnd: 411, .. })));
    let promoted = res
        .actions
        .iter()
        .find_map(|a| match a {
            DockDispatchAction::DispatchMove(mv) if mv.hwnd == 411 => Some(mv.clone()),
            _ => None,
        })
        .expect("newer epoch_b transaction MUST be promoted and dispatched");
    assert_eq!(promoted.identity_epoch, epoch_b);
    assert!(runtime
        .queue
        .active(411)
        .is_some_and(|m| m.identity_epoch == epoch_b));
    assert!(runtime.queue.queued(411).is_none());
    assert!(runtime.original_state(411, epoch_a).is_none());
    assert_eq!(runtime.original_state(411, epoch_b), Some(&orig_b));

    // 4. Settle Window B at target, then detach Window B -> MUST restore to orig_b, not orig_a!
    let obs_target = ObservedWindowState::new(target, false, false, false);
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(80),
        |_| Some(obs_target),
        |_| IdentityVerification::Match,
    );
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(120),
        |_| Some(obs_target),
        |_| IdentityVerification::Match,
    );
    let detach_mv = detach_slot(
        &mut runtime,
        "s1",
        RAW_1080P,
        target,
        t0 + Duration::from_millis(140),
    )
    .unwrap()
    .expect("detach dispatched");
    assert_eq!(detach_mv.desired_visible, orig_b.visible_rect);
    assert_eq!(detach_mv.expected_zoomed, Some(orig_b.was_zoomed));
    assert_eq!(detach_mv.expected_topmost, Some(orig_b.was_topmost));
}

#[test]
fn superseding_partially_landed_generation_retains_physically_occupied_reservation() {
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();

    let s1_orig = Rect {
        x: 500,
        y: 200,
        w: 600,
        h: 500,
    };
    let s2_orig = Rect {
        x: 600,
        y: 250,
        w: 600,
        h: 400,
    };
    attach_test_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        501,
        DockSide::Right,
        s1_orig,
    );
    attach_test_slot(
        &mut runtime,
        &mut ownership,
        "s2",
        502,
        DockSide::Bottom,
        s2_orig,
    );

    // Gen 1: s1 on Right (300px), s2 on Bottom (200px).
    let reqs_g1 = vec![
        DockLayoutRequest {
            slot_id: "s1".into(),
            side: DockSide::Right,
            requested_px: 300,
            min_px: 150,
            max_px: 500,
            gap_px: 0,
            is_percent: false,
            reserve_space: true,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "s2".into(),
            side: DockSide::Bottom,
            requested_px: 200,
            min_px: 100,
            max_px: 400,
            gap_px: 0,
            is_percent: false,
            reserve_space: true,
            allow_min_size_expand: false,
        },
    ];
    let d1 = plan_and_dispatch_relayout(
        &mut runtime,
        RAW_1080P,
        &reqs_g1,
        |h| if h == 501 { s1_orig } else { s2_orig },
        t0,
    )
    .unwrap();
    let s1_g1_rect = d1
        .dispatched_moves
        .iter()
        .find(|m| m.hwnd == 501)
        .unwrap()
        .desired_visible;

    // Physically land s1 in Gen 1 while s2 remains in-flight (not landed yet).
    let obs_s1_g1 = ObservedWindowState::new(s1_g1_rect, false, false, false);
    let obs_s2_stuck = ObservedWindowState::new(s2_orig, false, false, false);
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(40),
        |h| Some(if h == 501 { obs_s1_g1 } else { obs_s2_stuck }),
        |_| IdentityVerification::Match,
    );
    let step2 = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(80),
        |h| Some(if h == 501 { obs_s1_g1 } else { obs_s2_stuck }),
        |_| IdentityVerification::Match,
    );
    assert!(step2.actions.iter().any(|a| matches!(
        a,
        DockDispatchAction::MoveSettled {
            hwnd: 501,
            clamped: false,
            ..
        }
    )));
    let out1 = record_relayout_settlement(
        &mut runtime,
        RAW_1080P,
        d1.generation,
        501,
        s1_g1_rect,
        false,
    );
    assert!(matches!(
        out1,
        RelayoutCommitOutcome::InProgress { remaining: 1 }
    ));
    assert!(runtime.committed_reservations.is_empty());

    // Now Gen 2 supersedes Gen 1: s1 moves from Right (300px) to Left (300px), s2 stays Bottom (200px).
    let reqs_g2 = vec![
        DockLayoutRequest {
            slot_id: "s1".into(),
            side: DockSide::Left,
            requested_px: 300,
            min_px: 150,
            max_px: 500,
            gap_px: 0,
            is_percent: false,
            reserve_space: true,
            allow_min_size_expand: false,
        },
        reqs_g1[1].clone(),
    ];
    let d2 = plan_and_dispatch_relayout(
        &mut runtime,
        RAW_1080P,
        &reqs_g2,
        |h| if h == 501 { s1_g1_rect } else { s2_orig },
        t0 + Duration::from_millis(90),
    )
    .unwrap();
    let s1_g2_rect = d2
        .dispatched_moves
        .iter()
        .find(|m| m.hwnd == 501)
        .unwrap()
        .desired_visible;

    // CRITICAL: s1 is STILL physically sitting on the Right (300px) from Gen 1 while Gen 2
    // is moving it to the Left (300px). Both Right 300px AND Left 300px MUST be protected!
    let eff_mid = runtime
        .effective_work_area_checked(RAW_1080P)
        .expect("effective area valid");
    assert_eq!(eff_mid.x, 300, "Gen 2 Left 300px must be protected");
    assert_eq!(
        eff_mid.w,
        1920 - 300 - 300,
        "Gen 1 physically occupied Right 300px must remain protected until Gen 2 lands"
    );

    // Once s1 physically lands in Gen 2 (Left 300px), Gen 1's Right 300px reservation MUST be pruned!
    let obs_s1_g2 = ObservedWindowState::new(s1_g2_rect, false, false, false);
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(130),
        |h| Some(if h == 501 { obs_s1_g2 } else { obs_s2_stuck }),
        |_| IdentityVerification::Match,
    );
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(170),
        |h| Some(if h == 501 { obs_s1_g2 } else { obs_s2_stuck }),
        |_| IdentityVerification::Match,
    );
    let _ = record_relayout_settlement(
        &mut runtime,
        RAW_1080P,
        d2.generation,
        501,
        s1_g2_rect,
        false,
    );
    let eff_after_s1_g2 = runtime
        .effective_work_area_checked(RAW_1080P)
        .expect("effective area valid");
    assert_eq!(eff_after_s1_g2.x, 300);
    assert_eq!(
        eff_after_s1_g2.w,
        1920 - 300,
        "Gen 1 Right 300px must be released once s1 has verified landing in Gen 2"
    );
}

#[test]
fn promoted_recycled_hwnd_verifies_newer_identity_before_dispatch() {
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();
    let orig_a = OriginalWindowState::from_visible_rect(
        Rect {
            x: 100,
            y: 100,
            w: 500,
            h: 500,
        },
        false,
        false,
        false,
    );
    let orig_b = OriginalWindowState::from_visible_rect(
        Rect {
            x: 300,
            y: 200,
            w: 600,
            h: 500,
        },
        false,
        false,
        false,
    );
    let target = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };

    // Case 1: Window A (pid 42) active on HWND 511, Window B (pid 99) queued on recycled HWND 511,
    // and BOTH A and B are ConfirmedGoneOrReplaced before promotion.
    runtime.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Right, true),
    );
    runtime.slots.insert(
        "s2".into(),
        ManagedSlotRuntime::new("s2", DockSide::Right, true),
    );
    let id_a = test_identity(511, 42);
    let id_b = test_identity(511, 99);
    let _ = attach_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        id_a,
        orig_a,
        target,
        target,
        None,
        t0,
    )
    .unwrap()
    .expect("A dispatched");
    assert!(attach_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        id_b,
        orig_b,
        target,
        target,
        None,
        t0 + Duration::from_millis(10),
    )
    .unwrap()
    .is_none());

    let res = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(40),
        |_| {
            Some(ObservedWindowState::new(
                orig_b.visible_rect,
                false,
                false,
                false,
            ))
        },
        |_| IdentityVerification::ConfirmedGoneOrReplaced,
    );
    assert!(
        !res.actions
            .iter()
            .any(|a| matches!(a, DockDispatchAction::DispatchMove(mv) if mv.hwnd == 511)),
        "must NOT dispatch promoted move when newer recycled-HWND identity is ConfirmedGoneOrReplaced"
    );
    assert!(runtime.queue.active(511).is_none());
    assert!(runtime.queue.queued(511).is_none());
    assert!(!ownership.is_dock_protected(511));

    // Case 2: Window A2 (pid 43) on HWND 512 is ConfirmedGoneOrReplaced, while queued Window B2
    // (pid 100) fails identity verification with QueryFailure -> MUST fail closed without dispatch!
    let id_a2 = test_identity(512, 43);
    let id_b2 = test_identity(512, 100);
    let _ = attach_slot(
        &mut runtime,
        &mut ownership,
        "s2",
        id_a2,
        orig_a,
        target,
        target,
        None,
        t0,
    )
    .unwrap()
    .expect("A2 dispatched");
    assert!(attach_slot(
        &mut runtime,
        &mut ownership,
        "s2",
        id_b2,
        orig_b,
        target,
        target,
        None,
        t0 + Duration::from_millis(10),
    )
    .unwrap()
    .is_none());

    let res2 = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(40),
        |_| {
            Some(ObservedWindowState::new(
                orig_b.visible_rect,
                false,
                false,
                false,
            ))
        },
        |id| {
            if id.pid == 43 {
                IdentityVerification::ConfirmedGoneOrReplaced
            } else {
                IdentityVerification::QueryFailure
            }
        },
    );
    assert!(
        !res2
            .actions
            .iter()
            .any(|a| matches!(a, DockDispatchAction::DispatchMove(mv) if mv.hwnd == 512)),
        "must NOT dispatch promoted move on QueryFailure"
    );
    assert!(ownership.is_dock_protected(512));
    assert_eq!(runtime.slots["s2"].status, DockSlotStatus::Degraded);
}

#[test]
fn clamped_restore_retains_ownership_and_occupied_protection() {
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();

    let orig = OriginalWindowState::from_visible_rect(
        Rect {
            x: 100,
            y: 100,
            w: 800,
            h: 600,
        },
        false,
        false,
        false,
    );
    let docked_rect = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };

    // Attach s1 (Right 400px, HWND 521) and settle it at docked_rect.
    runtime.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Right, true),
    );
    let mv = attach_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        test_identity(521, 5210),
        orig,
        docked_rect,
        docked_rect,
        None,
        t0,
    )
    .unwrap()
    .expect("attach dispatched");
    let epoch = mv.identity_epoch;
    let obs_docked = ObservedWindowState::new(docked_rect, false, false, false);
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(40),
        |_| Some(obs_docked),
        |_| IdentityVerification::Match,
    );
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(80),
        |_| Some(obs_docked),
        |_| IdentityVerification::Match,
    );
    runtime.committed_reservations.push(SlotDockReservation {
        slot_id: "s1".into(),
        side: DockSide::Right,
        extent_px: 400,
        gap_px: 0,
    });

    // Initiate DetachRestore to orig (100, 100, 800, 600).
    let t1 = t0 + Duration::from_millis(100);
    let _detach_mv = detach_slot(&mut runtime, "s1", RAW_1080P, docked_rect, t1)
        .unwrap()
        .expect("detach dispatched");

    // Simulate app clamping/refusing the restore: on each retry attempt the app shifts slightly
    // (still occupying the Right dock strip!) and settles clamped until ClampedByApp fires.
    let mut actions = Vec::new();
    for step in 1..=20u64 {
        let attempt = runtime
            .queue
            .active(521)
            .map(|m| m.attempt as i32)
            .unwrap_or(3);
        let clamped_rect = Rect {
            x: 1480 - (attempt - 1) * 4,
            y: 0,
            w: 440 + (attempt - 1) * 4,
            h: 1040,
        };
        let obs_clamped = ObservedWindowState::new(clamped_rect, false, false, false);
        let res = step_verifications(
            &mut runtime,
            &mut ownership,
            RAW_1080P,
            t1 + Duration::from_millis(40 * step),
            |_| Some(obs_clamped),
            |_| IdentityVerification::Match,
        );
        actions.extend(res.actions);
        if runtime.queue.active(521).is_none() {
            break;
        }
    }

    assert!(
        runtime.queue.active(521).is_none(),
        "restore move must finish settling after ClampedByApp"
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, DockDispatchAction::DetachCompleted { hwnd: 521, .. })),
        "ClampedByApp restore MUST NOT emit DetachCompleted"
    );
    assert!(
        ownership.is_dock_protected(521),
        "ownership MUST NOT be released when restoration was clamped by app"
    );
    assert_eq!(
        runtime.original_state(521, epoch),
        Some(&orig),
        "preserved OriginalWindowState must remain intact after clamped restore"
    );
    assert!(
        runtime.occupied_exclusions.contains_key("s1"),
        "occupied geometry protection must remain active while clamped window still overlaps dock strip"
    );
    let eff = runtime
        .effective_work_area_checked(RAW_1080P)
        .expect("effective area valid");
    assert!(
        eff.w <= 1920 - 440,
        "clamped window's actual right strip must remain protected, got eff.w={}",
        eff.w
    );
    assert_eq!(runtime.slots["s1"].status, DockSlotStatus::Degraded);
}

#[test]
fn switching_to_non_reserved_mode_retains_occupied_geometry_until_settlement() {
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();
    let orig_s1 = Rect {
        x: 100,
        y: 100,
        w: 600,
        h: 500,
    };
    let orig_s2 = Rect {
        x: 750,
        y: 100,
        w: 500,
        h: 500,
    };
    attach_test_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        601,
        DockSide::Right,
        orig_s1,
    );
    attach_test_slot(
        &mut runtime,
        &mut ownership,
        "s2",
        602,
        DockSide::Left,
        orig_s2,
    );

    // Gen 1: both slots reserve space. Land s1 (Right 400px) while s2 stays in-flight.
    let gen1_reqs = vec![
        DockLayoutRequest {
            slot_id: "s1".into(),
            side: DockSide::Right,
            requested_px: 400,
            min_px: 200,
            max_px: 600,
            gap_px: 0,
            is_percent: false,
            reserve_space: true,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "s2".into(),
            side: DockSide::Left,
            requested_px: 300,
            min_px: 200,
            max_px: 600,
            gap_px: 0,
            is_percent: false,
            reserve_space: true,
            allow_min_size_expand: false,
        },
    ];
    let d1 = plan_and_dispatch_relayout(
        &mut runtime,
        RAW_1080P,
        &gen1_reqs,
        |h| if h == 601 { orig_s1 } else { orig_s2 },
        t0 + Duration::from_millis(10),
    )
    .unwrap();
    let s1_g1_rect = d1
        .dispatched_moves
        .iter()
        .find(|m| m.hwnd == 601)
        .unwrap()
        .desired_visible;
    let s2_g1_rect = d1
        .dispatched_moves
        .iter()
        .find(|m| m.hwnd == 602)
        .unwrap()
        .desired_visible;
    // Settle s1 only (two ticks) while s2 has not landed yet.
    for tick in 1..=2u64 {
        let _ = step_verifications(
            &mut runtime,
            &mut ownership,
            RAW_1080P,
            t0 + Duration::from_millis(10 + tick * 40),
            |h| {
                if h == 601 {
                    Some(ObservedWindowState::new(s1_g1_rect, false, false, false))
                } else {
                    Some(ObservedWindowState::new(orig_s2, false, false, false))
                }
            },
            |_| IdentityVerification::Match,
        );
    }
    assert_eq!(runtime.slots["s1"].last_landed_generation, Some(1));

    // Gen 2: supersede Gen 1 and switch s1 to non-reserved mode (`reserve_space = false`).
    let gen2_reqs = vec![
        DockLayoutRequest {
            slot_id: "s1".into(),
            side: DockSide::Right,
            requested_px: 400,
            min_px: 200,
            max_px: 600,
            gap_px: 0,
            is_percent: false,
            reserve_space: false,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "s2".into(),
            side: DockSide::Left,
            requested_px: 300,
            min_px: 200,
            max_px: 600,
            gap_px: 0,
            is_percent: false,
            reserve_space: true,
            allow_min_size_expand: false,
        },
    ];
    let t2 = t0 + Duration::from_millis(120);
    let d2 = plan_and_dispatch_relayout(
        &mut runtime,
        RAW_1080P,
        &gen2_reqs,
        |h| if h == 601 { s1_g1_rect } else { orig_s2 },
        t2,
    )
    .unwrap();
    assert!(!runtime.slots["s1"].reserve_space);

    // BEFORE Gen 2 settles: s1 still physically occupies its Gen 1 right strip (400px),
    // so Gen 1's reservation MUST be retained and excluded from the effective work area.
    assert!(
        runtime.in_flight_by_gen.contains_key(&1),
        "Gen 1 occupied reservation must be retained while non-reserved Gen 2 is still in-flight"
    );
    let eff_before = runtime
        .effective_work_area_checked(RAW_1080P)
        .expect("effective area valid");
    assert_eq!(
        eff_before.x + eff_before.w,
        1920 - 400,
        "physically occupied Right 400px strip must remain protected until Gen 2 settles"
    );

    // Now settle both s1 and s2 in Gen 2.
    let s1_g2_rect = d2
        .dispatched_moves
        .iter()
        .find(|m| m.hwnd == 601)
        .unwrap()
        .desired_visible;
    let s2_g2_rect = d2
        .dispatched_moves
        .iter()
        .find(|m| m.hwnd == 602)
        .map(|m| m.desired_visible)
        .unwrap_or(s2_g1_rect);
    for tick in 1..=6u64 {
        let res = step_verifications(
            &mut runtime,
            &mut ownership,
            RAW_1080P,
            t2 + Duration::from_millis(tick * 40),
            |h| match h {
                601 => Some(ObservedWindowState::new(s1_g2_rect, false, false, false)),
                602 => Some(ObservedWindowState::new(s2_g2_rect, false, false, false)),
                _ => None,
            },
            |_| IdentityVerification::Match,
        );
        for action in res.actions {
            if let DockDispatchAction::MoveSettled {
                hwnd,
                layout_generation,
                landed,
                clamped,
                ..
            } = action
            {
                if layout_generation == 2 {
                    let _ = record_relayout_settlement(
                        &mut runtime,
                        RAW_1080P,
                        2,
                        hwnd,
                        landed,
                        clamped,
                    );
                }
            }
        }
    }
    assert!(runtime.active_relayout.is_none());
    assert!(
        !runtime.in_flight_by_gen.contains_key(&1),
        "Gen 1 reservation must be pruned once Gen 2 verifies settlement and commits"
    );
    let eff_after = runtime
        .effective_work_area_checked(RAW_1080P)
        .expect("effective area valid");
    assert_eq!(
        eff_after,
        Rect {
            x: 300,
            y: 0,
            w: 1920 - 300,
            h: 1040,
        },
        "only s2's Left 300px reservation should remain after non-reserved s1 settles"
    );
}

#[test]
fn query_failure_cancelled_promoted_transaction_resolves_pending_relayout() {
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();
    runtime.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Right, true),
    );
    runtime.slots.insert(
        "s2".into(),
        ManagedSlotRuntime::new("s2", DockSide::Left, true),
    );

    let orig_s1 = Rect {
        x: 100,
        y: 100,
        w: 600,
        h: 500,
    };
    let orig_s2 = Rect {
        x: 750,
        y: 100,
        w: 500,
        h: 500,
    };
    // Attach old epoch on hwnd 611 (s1) and healthy hwnd 612 (s2).
    let old_id = test_identity(611, 5101);
    let s2_id = test_identity(612, 5102);
    let s1_rect = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };
    let s2_init_rect = Rect {
        x: 0,
        y: 0,
        w: 300,
        h: 1040,
    };
    let _ = attach_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        old_id,
        OriginalWindowState::from_visible_rect(orig_s1, false, false, false),
        s1_rect,
        s1_rect,
        None,
        t0,
    )
    .unwrap();
    let _ = attach_slot(
        &mut runtime,
        &mut ownership,
        "s2",
        s2_id,
        OriginalWindowState::from_visible_rect(orig_s2, false, false, false),
        s2_init_rect,
        s2_init_rect,
        None,
        t0,
    )
    .unwrap();

    // Re-attach recycled hwnd 611 (new PID 5109) while old epoch move is still active,
    // then plan coordinated relayout Gen 1 containing both recycled s1 and healthy s2.
    let new_id = test_identity(611, 5109);
    let _ = attach_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        new_id,
        OriginalWindowState::from_visible_rect(orig_s1, false, false, false),
        s1_rect,
        s1_rect,
        None,
        t0 + Duration::from_millis(10),
    )
    .unwrap();
    let reqs = vec![
        DockLayoutRequest {
            slot_id: "s1".into(),
            side: DockSide::Right,
            requested_px: 400,
            min_px: 200,
            max_px: 600,
            gap_px: 0,
            is_percent: false,
            reserve_space: true,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "s2".into(),
            side: DockSide::Left,
            requested_px: 300,
            min_px: 200,
            max_px: 600,
            gap_px: 0,
            is_percent: false,
            reserve_space: true,
            allow_min_size_expand: false,
        },
    ];
    let _ = plan_and_dispatch_relayout(
        &mut runtime,
        RAW_1080P,
        &reqs,
        |h| if h == 611 { orig_s1 } else { orig_s2 },
        t0 + Duration::from_millis(20),
    )
    .unwrap();
    let relayout_gen = runtime
        .active_relayout
        .as_ref()
        .expect("active relayout pending")
        .generation;

    // Tick verification: old epoch (PID 5101) is ConfirmedGoneOrReplaced, and verifying the
    // queued recycled epoch (PID 5109) returns QueryFailure.
    let s2_rect = Rect {
        x: 0,
        y: 0,
        w: 300,
        h: 1040,
    };
    let res = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(60),
        |h| match h {
            612 => Some(ObservedWindowState::new(s2_rect, false, false, false)),
            _ => None,
        },
        |id| {
            if id.hwnd == 611 && id.pid == 5101 {
                IdentityVerification::ConfirmedGoneOrReplaced
            } else if id.hwnd == 611 && id.pid == 5109 {
                IdentityVerification::QueryFailure
            } else {
                IdentityVerification::Match
            }
        },
    );

    assert!(
        !res.actions
            .iter()
            .any(|a| matches!(a, DockDispatchAction::DispatchMove(m) if m.hwnd == 611)),
        "QueryFailure must fail closed without dispatching unverified move for hwnd 611"
    );
    let cancelled = res.actions.iter().find_map(|a| match a {
        DockDispatchAction::MoveCancelled {
            slot_id,
            hwnd,
            layout_generation,
            ..
        } if *hwnd == 611 => Some((slot_id.clone(), *layout_generation)),
        _ => None,
    });
    assert_eq!(
        cancelled,
        Some((Some("s1".to_string()), relayout_gen)),
        "cancelled queued transaction must emit MoveCancelled with its relayout generation"
    );
    assert_eq!(
        runtime.slots["s1"].last_error.as_deref(),
        Some("identity_query_failed")
    );

    // Settle healthy s2 (first finishes its initial attach move, promotes Gen 1, then settles Gen 1)
    // and feed MoveCancelled into record_relayout_slot_failed.
    let mut s2_settled_gen = false;
    for tick in 2..=6u64 {
        let res_tick = step_verifications(
            &mut runtime,
            &mut ownership,
            RAW_1080P,
            t0 + Duration::from_millis(20 + tick * 40),
            |h| match h {
                612 => Some(ObservedWindowState::new(s2_rect, false, false, false)),
                _ => None,
            },
            |_| IdentityVerification::Match,
        );
        if res_tick.actions.iter().any(|a| {
            matches!(
                a,
                DockDispatchAction::MoveSettled {
                    hwnd: 612,
                    layout_generation,
                    ..
                } if *layout_generation == relayout_gen
            )
        }) {
            s2_settled_gen = true;
            break;
        }
    }
    assert!(
        s2_settled_gen,
        "healthy sibling s2 must settle in relayout_gen"
    );

    let outcome_s1 =
        record_relayout_slot_failed(&mut runtime, RAW_1080P, relayout_gen, 611, Some("s1"));
    assert_eq!(
        outcome_s1,
        RelayoutCommitOutcome::InProgress { remaining: 1 }
    );
    let outcome_s2 =
        record_relayout_settlement(&mut runtime, RAW_1080P, relayout_gen, 612, s2_rect, false);
    assert_eq!(
        outcome_s2,
        RelayoutCommitOutcome::ReplanRequired {
            generation: relayout_gen,
            failed_slots: vec!["s1".into()],
            expanded_requests: HashMap::new(),
        }
    );
    assert!(
        runtime.active_relayout.is_none(),
        "pending relayout must be resolved once cancelled slot and sibling finish"
    );

    // Replan after partial failure: must NOT dispatch an unverified RollbackRestore for hwnd 611,
    // and must replan healthy sibling s2 into the next generation.
    let replan_moves = replan_after_partial_failure(
        &mut runtime,
        RAW_1080P,
        relayout_gen,
        &["s1".to_string()],
        &HashMap::new(),
        |_| orig_s2,
        t0 + Duration::from_millis(110),
    );
    assert!(
        !replan_moves.iter().any(|m| m.hwnd == 611),
        "identity_query_failed slot must not receive an unverified RollbackRestore move"
    );
    assert!(
        replan_moves.iter().any(|m| m.hwnd == 612),
        "healthy sibling s2 must be replanned cleanly"
    );
}

#[test]
fn clamped_restore_with_queued_reattachment_retains_geometry_protection_until_settled() {
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();
    runtime.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Right, true),
    );

    let id = test_identity(621, 5201);
    let orig = OriginalWindowState::from_visible_rect(
        Rect {
            x: 100,
            y: 100,
            w: 800,
            h: 600,
        },
        false,
        false,
        false,
    );
    let docked_rect = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };
    let _ = attach_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        id.clone(),
        orig,
        docked_rect,
        docked_rect,
        None,
        t0,
    )
    .unwrap();
    for tick in 1..=2u64 {
        let _ = step_verifications(
            &mut runtime,
            &mut ownership,
            RAW_1080P,
            t0 + Duration::from_millis(tick * 40),
            |_| Some(ObservedWindowState::new(docked_rect, false, false, false)),
            |_| IdentityVerification::Match,
        );
    }
    runtime.committed_reservations.push(SlotDockReservation {
        slot_id: "s1".into(),
        side: DockSide::Right,
        extent_px: 400,
        gap_px: 0,
    });

    // 1. Start DetachRestore while window occupies Right 400px.
    let t1 = t0 + Duration::from_millis(100);
    let _ = detach_slot(&mut runtime, "s1", RAW_1080P, docked_rect, t1)
        .unwrap()
        .expect("detach dispatched");

    // 2. While DetachRestore is in-flight, queue a reattachment move in a coordinated relayout
    //    (Right 320px) on the same hwnd 621.
    let t2 = t1 + Duration::from_millis(10);
    let reattach_rect = Rect {
        x: 1600,
        y: 0,
        w: 320,
        h: 1040,
    };
    let _ = attach_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        id,
        orig,
        reattach_rect,
        reattach_rect,
        None,
        t2,
    )
    .unwrap();
    let reqs = vec![DockLayoutRequest {
        slot_id: "s1".into(),
        side: DockSide::Right,
        requested_px: 320,
        min_px: 200,
        max_px: 600,
        gap_px: 0,
        is_percent: false,
        reserve_space: true,
        allow_min_size_expand: false,
    }];
    let _ = plan_and_dispatch_relayout(
        &mut runtime,
        RAW_1080P,
        &reqs,
        |_| docked_rect,
        t2 + Duration::from_millis(5),
    )
    .unwrap();
    assert!(runtime.queue.active(621).unwrap().kind.is_restore());
    assert!(runtime.queue.queued(621).is_some());

    // 3. Drive DetachRestore to ClampedByApp while window remains stuck at Right 440px (x=1480).
    let mut promoted_move = None;
    let mut t_cur = t2 + Duration::from_millis(20);
    for _ in 0..20 {
        let attempt = runtime
            .queue
            .active(621)
            .map(|m| m.attempt as i32)
            .unwrap_or(3);
        let clamped_rect = Rect {
            x: 1480 - (attempt - 1) * 4,
            y: 0,
            w: 440 + (attempt - 1) * 4,
            h: 1040,
        };
        t_cur += Duration::from_millis(40);
        let res = step_verifications(
            &mut runtime,
            &mut ownership,
            RAW_1080P,
            t_cur,
            |_| Some(ObservedWindowState::new(clamped_rect, false, false, false)),
            |_| IdentityVerification::Match,
        );
        if let Some(mv) = res.actions.into_iter().find_map(|a| match a {
            DockDispatchAction::DispatchMove(mv) if !mv.kind.is_restore() => Some(mv),
            _ => None,
        }) {
            promoted_move = Some(mv);
            break;
        }
    }
    let promoted_mv =
        promoted_move.expect("queued reattachment must be promoted after clamped restore");
    assert_eq!(promoted_mv.desired_visible.w, 320);

    // 4. CRITICAL: While the promoted reattachment move is still in-flight (not yet verified),
    //    occupied geometry protection MUST remain active at the clamped window's strip (>= 440px)!
    assert!(
        runtime.occupied_exclusions.contains_key("s1"),
        "occupied_exclusions must remain active after ClampedByApp restore with queued reattachment"
    );
    let eff_mid = runtime
        .effective_work_area_checked(RAW_1080P)
        .expect("effective area valid");
    assert!(
        eff_mid.w <= 1920 - 440,
        "clamped window's right strip (>=440px) must stay protected until promoted reattachment settles, got eff.w={}",
        eff_mid.w
    );

    // 5. Once the promoted reattachment verifies settlement at Right 320px, the clamped-restore
    //    `occupied_exclusions` entry clears (unblocking coordinated relayout while committed
    //    reservation protection remains intact until the next relayout commits).
    for _ in 0..2 {
        t_cur += Duration::from_millis(40);
        let _ = step_verifications(
            &mut runtime,
            &mut ownership,
            RAW_1080P,
            t_cur,
            |_| {
                Some(ObservedWindowState::new(
                    promoted_mv.desired_visible,
                    false,
                    false,
                    false,
                ))
            },
            |_| IdentityVerification::Match,
        );
    }
    assert!(
        !runtime.occupied_exclusions.contains_key("s1"),
        "clamped-restore occupied_exclusions must clear once promoted reattachment verifies settlement"
    );

    // 6. A subsequent coordinated relayout commits cleanly and clears occupied_exclusions
    //    once its coordinated move verifies settlement.
    t_cur += Duration::from_millis(20);
    let _ = plan_and_dispatch_relayout(
        &mut runtime,
        RAW_1080P,
        &reqs,
        |_| promoted_mv.desired_visible,
        t_cur,
    )
    .unwrap();
    for _ in 0..2 {
        t_cur += Duration::from_millis(40);
        let res = step_verifications(
            &mut runtime,
            &mut ownership,
            RAW_1080P,
            t_cur,
            |_| {
                Some(ObservedWindowState::new(
                    promoted_mv.desired_visible,
                    false,
                    false,
                    false,
                ))
            },
            |_| IdentityVerification::Match,
        );
        for action in res.actions {
            if let DockDispatchAction::MoveSettled {
                hwnd,
                layout_generation,
                landed,
                clamped,
                ..
            } = action
            {
                let _ = record_relayout_settlement(
                    &mut runtime,
                    RAW_1080P,
                    layout_generation,
                    hwnd,
                    landed,
                    clamped,
                );
            }
        }
    }
    assert!(
        !runtime.occupied_exclusions.contains_key("s1"),
        "occupied_exclusions must clear once coordinated relayout verifies settlement"
    );
    assert!(runtime.active_relayout.is_none());
    let eff_final = runtime
        .effective_work_area_checked(RAW_1080P)
        .expect("effective area valid");
    assert_eq!(eff_final.w, 1920 - 320);
}

/* ------------------ Milestone 2 (WP-4 + WP-5) regression tests ------------------ */

#[test]
fn stale_binding_epoch_events_are_ignored_after_reattach() {
    use super::events::{handle_dock_geometry_batch, handle_dock_lifecycle_batch};
    use crate::core::config::DockConfig;
    use crate::core::contracts::commands::DockLifecycleEvent;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let dock_cfg = DockConfig::default();

    let mut slot = ManagedSlotRuntime::new("s1", DockSide::Right, true);
    slot.status = DockSlotStatus::Attached;
    slot.identity_epoch = 2; // current binding epoch
    slot.attached_identity = Some(test_identity(101, 500));
    let docked_rect = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };
    slot.last_landed_rect = Some(docked_rect);
    runtime.slots.insert("s1".into(), slot);
    ownership.claim_tentative(101, "s1", false).unwrap();

    let now = Instant::now();
    // Stale binding_epoch=1 geometry & lifecycle events must be ignored completely.
    let (drifted, g_changed) = handle_dock_geometry_batch(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        &[(101, 1)],
        now,
        |_| {
            Some(ObservedWindowState::new(
                Rect {
                    x: 100,
                    y: 100,
                    w: 400,
                    h: 400,
                },
                true,
                false,
                false,
            ))
        },
    );
    assert!(drifted.is_empty());
    assert!(!g_changed);
    assert_eq!(runtime.slots["s1"].status, DockSlotStatus::Attached);

    let (outcomes, _shown, relayout, l_changed) = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        &[
            DockLifecycleEvent::MoveSizeStart {
                hwnd: 101,
                binding_epoch: 1,
            },
            DockLifecycleEvent::MinimizeStart {
                hwnd: 101,
                binding_epoch: 1,
            },
            DockLifecycleEvent::Destroyed {
                hwnd: 101,
                binding_epoch: 1,
            },
        ],
        now,
        |_| Some(ObservedWindowState::new(docked_rect, false, false, false)),
        |_| IdentityVerification::ConfirmedGoneOrReplaced,
    );
    assert!(outcomes.is_empty());
    assert!(!relayout);
    assert!(!l_changed);
    assert_eq!(runtime.slots["s1"].status, DockSlotStatus::Attached);
    assert!(!runtime.slots["s1"].in_user_movesize);
    assert!(ownership.is_dock_protected(101));
}

#[test]
fn self_move_suppression_150ms_and_2px_tolerance_filter_echoes() {
    use super::events::handle_dock_geometry_batch;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();
    let docked_rect = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };

    let mut slot = ManagedSlotRuntime::new("s1", DockSide::Right, true);
    slot.status = DockSlotStatus::Attached;
    slot.identity_epoch = 1;
    slot.attached_identity = Some(test_identity(101, 500));
    slot.last_landed_rect = Some(docked_rect);
    slot.last_programmatic_move_at = Some(t0);
    runtime.slots.insert("s1".into(), slot);

    // Within 150 ms suppression window -> ignored even if moved far away.
    let (d1, _) = handle_dock_geometry_batch(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        &[(101, 1)],
        t0 + Duration::from_millis(100),
        |_| {
            Some(ObservedWindowState::new(
                Rect {
                    x: 1200,
                    y: 0,
                    w: 720,
                    h: 1040,
                },
                false,
                false,
                false,
            ))
        },
    );
    assert!(d1.is_empty());

    // After 150 ms, within +-2 px tolerance -> suppressed.
    let (d2, _) = handle_dock_geometry_batch(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        &[(101, 1)],
        t0 + Duration::from_millis(200),
        |_| {
            Some(ObservedWindowState::new(
                Rect {
                    x: 1522,
                    y: 0,
                    w: 398,
                    h: 1040,
                },
                false,
                false,
                false,
            ))
        },
    );
    assert!(d2.is_empty());

    // After 150 ms, beyond +-2 px -> flagged as drifted.
    let (d3, _) = handle_dock_geometry_batch(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        &[(101, 1)],
        t0 + Duration::from_millis(200),
        |_| {
            Some(ObservedWindowState::new(
                Rect {
                    x: 1480,
                    y: 0,
                    w: 440,
                    h: 1040,
                },
                false,
                false,
                false,
            ))
        },
    );
    assert_eq!(d3, vec!["s1".to_string()]);
}

#[test]
fn missed_movesize_end_recovers_via_two_inactive_probes_and_uipi_static_fallback() {
    use super::events::{
        handle_dock_lifecycle_batch, step_drag_recovery_probes, UserMoveSizeOutcome,
    };
    use crate::core::config::{DockConfig, DockSlotConfig};
    use crate::core::contracts::commands::DockLifecycleEvent;
    use crate::platform::win32::MoveSizeProbe;

    let mut dock_cfg = DockConfig {
        enabled: true,
        ..Default::default()
    };
    dock_cfg.slots.push(DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Right,
        size_value: 400.0,
        ..Default::default()
    });

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let mut slot = ManagedSlotRuntime::new("s1", DockSide::Right, true);
    slot.status = DockSlotStatus::Attached;
    slot.identity_epoch = 1;
    slot.attached_identity = Some(test_identity(201, 600));
    slot.last_landed_rect = Some(Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    });
    runtime.slots.insert("s1".into(), slot);
    ownership.claim_tentative(201, "s1", false).unwrap();

    let t0 = Instant::now();
    let resized_rect = Rect {
        x: 1420,
        y: 0,
        w: 500,
        h: 1040,
    };

    // Case A: MoveSizeStart with missed MoveSizeEnd -> recovers on 2 consecutive Inactive probes.
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MoveSizeStart {
            hwnd: 201,
            binding_epoch: 1,
        }],
        t0,
        |_| Some(ObservedWindowState::new(resized_rect, false, false, false)),
        |_| IdentityVerification::Match,
    );
    assert!(runtime.slots["s1"].in_user_movesize);

    // Probe 1: Active -> stays in movesize.
    let (o1, _) = step_drag_recovery_probes(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        t0 + Duration::from_millis(260),
        |_| MoveSizeProbe::Active,
        |_| Some(ObservedWindowState::new(resized_rect, false, false, false)),
        || false,
    );
    assert!(o1.is_empty());
    assert!(runtime.slots["s1"].in_user_movesize);

    // Probe 2: first Inactive -> streak=1, does NOT finalize yet.
    let (o2, _) = step_drag_recovery_probes(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        t0 + Duration::from_millis(520),
        |_| MoveSizeProbe::Inactive,
        |_| Some(ObservedWindowState::new(resized_rect, false, false, false)),
        || false,
    );
    assert!(o2.is_empty());
    assert_eq!(runtime.slots["s1"].movesize_inactive_streak, 1);

    // Probe 3: second consecutive Inactive -> finalizes Resized(500 px)!
    let (o3, changed) = step_drag_recovery_probes(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        t0 + Duration::from_millis(780),
        |_| MoveSizeProbe::Inactive,
        |_| Some(ObservedWindowState::new(resized_rect, false, false, false)),
        || false,
    );
    assert!(changed);
    assert!(!runtime.slots["s1"].in_user_movesize);
    assert_eq!(
        o3,
        vec![UserMoveSizeOutcome::Resized {
            slot_id: "s1".into(),
            landed_px: 500,
            axis_extent_px: 1920,
        }]
    );

    // Case B: UIPI Unavailable fallback -> waits >= 1,500 ms static frame AND !lbutton_down.
    let t1 = t0 + Duration::from_secs(2);
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MoveSizeStart {
            hwnd: 201,
            binding_epoch: 1,
        }],
        t1,
        |_| Some(ObservedWindowState::new(resized_rect, false, false, false)),
        |_| IdentityVerification::Match,
    );
    // First Unavailable probe seeds static frame.
    let (u1, _) = step_drag_recovery_probes(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        t1 + Duration::from_millis(260),
        |_| MoveSizeProbe::Unavailable,
        |_| Some(ObservedWindowState::new(resized_rect, false, false, false)),
        || true,
    );
    assert!(u1.is_empty());

    // After 1,600 ms static frame, lbutton is STILL down -> must NOT finalize!
    let (u2, _) = step_drag_recovery_probes(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        t1 + Duration::from_millis(1900),
        |_| MoveSizeProbe::Unavailable,
        |_| Some(ObservedWindowState::new(resized_rect, false, false, false)),
        || true,
    );
    assert!(u2.is_empty());
    assert!(runtime.slots["s1"].in_user_movesize);

    // Now lbutton releases -> finalizes cleanly!
    let (u3, _) = step_drag_recovery_probes(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        t1 + Duration::from_millis(2200),
        |_| MoveSizeProbe::Unavailable,
        |_| Some(ObservedWindowState::new(resized_rect, false, false, false)),
        || false,
    );
    assert_eq!(u3.len(), 1);
    assert!(!runtime.slots["s1"].in_user_movesize);
}

#[test]
fn drag_to_undock_releases_ownership_and_latches_auto_reattach_suppressed() {
    use super::events::{
        evaluate_window_shown_for_dock, finalize_user_movesize, UserMoveSizeOutcome,
        WindowShownDecision,
    };
    use crate::core::config::{DockConfig, DockSlotConfig};

    let mut dock_cfg = DockConfig {
        enabled: true,
        drag_undock_threshold_px: 48,
        ..Default::default()
    };
    dock_cfg.slots.push(DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Right,
        drag_to_undock: true,
        auto_reattach: true,
        ..Default::default()
    });

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let mut slot = ManagedSlotRuntime::new("s1", DockSide::Right, true);
    slot.status = DockSlotStatus::Attached;
    slot.identity_epoch = 1;
    slot.attached_identity = Some(test_identity(301, 700));
    runtime.slots.insert("s1".into(), slot);
    ownership.claim_tentative(301, "s1", false).unwrap();

    // Dragged 300 px away from right edge (> 48 px threshold).
    let pulled_away = Rect {
        x: 1220,
        y: 100,
        w: 400,
        h: 800,
    };
    let outcome = finalize_user_movesize(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        "s1",
        pulled_away,
    );
    assert_eq!(
        outcome,
        Some(UserMoveSizeOutcome::Undocked {
            slot_id: "s1".into(),
            floating_rect: pulled_away,
        })
    );
    assert!(!ownership.is_dock_protected(301));
    assert!(runtime.slots["s1"].auto_reattach_suppressed);
    assert_eq!(runtime.slots["s1"].status, DockSlotStatus::Watching);

    // While auto_reattach_suppressed is latched, newly shown matching windows must NOT auto-reattach.
    let decision =
        evaluate_window_shown_for_dock(&mut runtime, &ownership, &dock_cfg, 302, true, |_| true);
    assert_eq!(decision, WindowShownDecision::RunAutoSnap);
}

#[test]
fn delayed_minimize_and_restore_poll_40ms_deadline_600ms_last_event_wins_zero_leak() {
    use super::events::{handle_dock_lifecycle_batch, step_visibility_transitions};
    use crate::core::config::DockConfig;
    use crate::core::contracts::commands::DockLifecycleEvent;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let dock_cfg = DockConfig::default();

    let mut slot = ManagedSlotRuntime::new("s1", DockSide::Right, true);
    slot.status = DockSlotStatus::Attached;
    slot.identity_epoch = 1;
    slot.attached_identity = Some(test_identity(401, 800));
    runtime.slots.insert("s1".into(), slot);
    ownership.claim_tentative(401, "s1", false).unwrap();

    let t0 = Instant::now();
    // MinimizeStart arms PendingVisibilityTransition (40 ms poll, 600 ms deadline).
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MinimizeStart {
            hwnd: 401,
            binding_epoch: 1,
        }],
        t0,
        |_| None,
        |_| IdentityVerification::Match,
    );
    assert!(runtime.slots["s1"].pending_visibility.is_some());
    assert!(runtime.next_verify_at().is_some());

    // Poll at +40 ms: still not iconic -> reschedules.
    let (rel1, ch1) = step_visibility_transitions(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(40),
        |_| (true, true, false),
        |_| IdentityVerification::Match,
    );
    assert!(!rel1 && !ch1);
    assert!(runtime.slots["s1"].pending_visibility.is_some());

    // Poll at +80 ms: now iconic -> transitions to Minimized and clears timer (zero wakeup leak).
    let (rel2, ch2) = step_visibility_transitions(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(80),
        |_| (true, true, true),
        |_| IdentityVerification::Match,
    );
    assert!(rel2 && ch2);
    assert_eq!(runtime.slots["s1"].status, DockSlotStatus::Minimized);
    assert!(runtime.slots["s1"].pending_visibility.is_none());
    assert!(runtime.next_verify_at().is_none());

    // Rapid MinimizeStart then MinimizeEnd -> last-event-wins (expected_iconic = false).
    let t1 = t0 + Duration::from_secs(1);
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        &[
            DockLifecycleEvent::MinimizeStart {
                hwnd: 401,
                binding_epoch: 1,
            },
            DockLifecycleEvent::MinimizeEnd {
                hwnd: 401,
                binding_epoch: 1,
            },
        ],
        t1,
        |_| None,
        |_| IdentityVerification::Match,
    );
    assert!(
        !runtime.slots["s1"]
            .pending_visibility
            .unwrap()
            .expected_iconic
    );
    // At 600 ms deadline, even if still iconic, clears poll cleanly (zero wakeup leak).
    let (_, _) = step_visibility_transitions(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t1 + Duration::from_millis(600),
        |_| (true, true, true),
        |_| IdentityVerification::Match,
    );
    assert!(runtime.slots["s1"].pending_visibility.is_none());
    assert!(runtime.next_verify_at().is_none());
}

#[test]
fn dock_reconcile_handles_lifecycle_overflow_and_geometry_overflow() {
    use super::events::handle_dock_reconcile;
    use crate::core::config::DockConfig;
    use crate::core::contracts::commands::DockReconcileReasons;
    use crate::platform::win32::MoveSizeProbe;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let dock_cfg = DockConfig::default();

    let mut s1 = ManagedSlotRuntime::new("s1", DockSide::Right, true);
    s1.status = DockSlotStatus::Attached;
    s1.identity_epoch = 1;
    s1.attached_identity = Some(test_identity(501, 901));
    s1.last_landed_rect = Some(Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    });
    runtime.slots.insert("s1".into(), s1);
    ownership.claim_tentative(501, "s1", false).unwrap();

    let mut s2 = ManagedSlotRuntime::new("s2", DockSide::Left, true);
    s2.status = DockSlotStatus::Attached;
    s2.identity_epoch = 2;
    s2.attached_identity = Some(test_identity(502, 902));
    s2.last_landed_rect = Some(Rect {
        x: 0,
        y: 0,
        w: 300,
        h: 1040,
    });
    runtime.slots.insert("s2".into(), s2);
    ownership.claim_tentative(502, "s2", false).unwrap();

    let (drifted, needs_scan, relayout, changed) = handle_dock_reconcile(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        DockReconcileReasons {
            lifecycle_overflow: true,
            geometry_overflow: true,
            ..Default::default()
        },
        Instant::now(),
        |h| {
            if h == 502 {
                Some(ObservedWindowState::new(
                    Rect {
                        x: 50,
                        y: 0,
                        w: 300,
                        h: 1040,
                    },
                    false,
                    false,
                    false,
                ))
            } else {
                None
            }
        },
        |id| {
            if id.hwnd == 501 {
                IdentityVerification::ConfirmedGoneOrReplaced
            } else {
                IdentityVerification::Match
            }
        },
        |_| MoveSizeProbe::Inactive,
    );
    assert!(needs_scan);
    assert!(relayout);
    assert!(changed);
    assert_eq!(runtime.slots["s1"].status, DockSlotStatus::Watching);
    assert!(!ownership.is_dock_protected(501));
    assert_eq!(drifted, vec!["s2".to_string()]);
}

#[test]
fn window_shown_dock_before_auto_snap_and_competing_slots() {
    use super::events::{evaluate_window_shown_for_dock, WindowShownDecision};
    use crate::core::config::{DockConfig, DockSlotConfig};

    let mut dock_cfg = DockConfig {
        enabled: true,
        ..Default::default()
    };
    dock_cfg.slots.push(DockSlotConfig {
        id: "s1".into(),
        auto_reattach: true,
        ..Default::default()
    });
    dock_cfg.slots.push(DockSlotConfig {
        id: "s2".into(),
        auto_reattach: true,
        ..Default::default()
    });
    let mut runtime = DockRuntime::new();
    let ownership = DockOwnershipRegistry::new();
    runtime.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Right, true),
    );
    runtime.slots.insert(
        "s2".into(),
        ManagedSlotRuntime::new("s2", DockSide::Left, true),
    );

    // Single match -> ClaimSlot wins BEFORE Auto-Snap.
    let d1 =
        evaluate_window_shown_for_dock(&mut runtime, &ownership, &dock_cfg, 601, true, |cfg| {
            cfg.id == "s1"
        });
    assert_eq!(
        d1,
        WindowShownDecision::ClaimSlot {
            slot_id: "s1".into()
        }
    );

    // Two matches -> CompetingSlots marks both slots and suppresses Auto-Snap.
    let d2 =
        evaluate_window_shown_for_dock(&mut runtime, &ownership, &dock_cfg, 602, true, |_| true);
    assert_eq!(
        d2,
        WindowShownDecision::CompetingSlots {
            slot_ids: vec!["s1".into(), "s2".into()]
        }
    );
    assert_eq!(runtime.slots["s1"].status, DockSlotStatus::CompetingSlots);
    assert_eq!(runtime.slots["s2"].status, DockSlotStatus::CompetingSlots);

    // Zero matches -> falls through to Auto-Snap iff auto_snap_eligible.
    assert_eq!(
        evaluate_window_shown_for_dock(&mut runtime, &ownership, &dock_cfg, 603, true, |_| false),
        WindowShownDecision::RunAutoSnap
    );
    assert_eq!(
        evaluate_window_shown_for_dock(&mut runtime, &ownership, &dock_cfg, 604, false, |_| false),
        WindowShownDecision::NoOp
    );
}

#[test]
fn pending_busy_claim_bounded_retries_and_budget_exhaustion() {
    use super::events::{queue_busy_claim_retry, step_busy_claims};
    use crate::core::config::{DockConfig, DockSlotConfig};

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let slot_cfg = DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Right,
        enabled: true,
        size_value: 400.0,
        ..DockSlotConfig::default()
    };
    let dock_cfg = DockConfig {
        enabled: true,
        slots: vec![slot_cfg],
        ..DockConfig::default()
    };
    runtime.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Right, true),
    );

    let t0 = Instant::now();
    let rect = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };
    let orig = OriginalWindowState::from_visible_rect(rect, false, false, false);
    queue_busy_claim_retry(
        &mut runtime,
        "s1".into(),
        dock_cfg.slots[0].target.clone(),
        test_identity(701, 1001),
        t0,
    );
    assert_eq!(runtime.busy_claims.len(), 1);
    assert!(runtime.next_verify_at().is_some());

    // Exhaust 3 attempts while native lock stays busy -> drops cleanly with zero leaked timers.
    for step in 1..=3 {
        let moves = step_busy_claims(
            &mut runtime,
            &mut ownership,
            &dock_cfg,
            RAW_1080P,
            t0 + Duration::from_millis(50 * step),
            |_| IdentityVerification::Match,
            |_| Some(orig),
            |_, _, _| Err("native_mutation_in_progress".into()),
            |own, h| own.release_hwnd(h),
            |_| rect,
        );
        assert!(moves.is_empty());
    }
    assert!(runtime.busy_claims.is_empty());
    assert!(runtime.next_verify_at().is_none());

    // Re-queue and let attempt 2 succeed once native lock clears -> dispatches attach move!
    queue_busy_claim_retry(
        &mut runtime,
        "s1".into(),
        dock_cfg.slots[0].target.clone(),
        test_identity(702, 1002),
        t0,
    );
    let m1 = step_busy_claims(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        t0 + Duration::from_millis(50),
        |_| IdentityVerification::Match,
        |_| Some(orig),
        |_, _, _| Err("native_mutation_in_progress".into()),
        |own, h| own.release_hwnd(h),
        |_| rect,
    );
    assert!(m1.is_empty());
    let m2 = step_busy_claims(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        t0 + Duration::from_millis(100),
        |_| IdentityVerification::Match,
        |_| Some(orig),
        |own, h, sid| own.claim_tentative(h, sid, false),
        |own, h| own.release_hwnd(h),
        |_| rect,
    );
    assert_eq!(m2.len(), 1);
    assert_eq!(m2[0].hwnd, 702);
    assert!(runtime.busy_claims.is_empty());
}

#[test]
fn startup_deadline_10s_runs_pre_timeout_scan_then_marks_launch_timed_out() {
    use super::events::step_startup_deadlines;

    let mut runtime = DockRuntime::new();
    let t0 = Instant::now();
    let mut slot = ManagedSlotRuntime::new("s1", DockSide::Right, true);
    slot.startup_match_deadline = Some(t0 + Duration::from_secs(10));
    runtime.slots.insert("s1".into(), slot);

    // Before deadline: no-op.
    let mut scans = 0usize;
    assert!(!step_startup_deadlines(
        &mut runtime,
        t0 + Duration::from_secs(9),
        |_, _| {
            scans += 1;
            false
        }
    ));
    assert_eq!(scans, 0);

    // At deadline: runs pre_timeout_scan once; false -> LaunchTimedOut and clears deadline.
    assert!(step_startup_deadlines(
        &mut runtime,
        t0 + Duration::from_secs(10),
        |_, sid| {
            assert_eq!(sid, "s1");
            scans += 1;
            false
        }
    ));
    assert_eq!(scans, 1);
    assert_eq!(runtime.slots["s1"].status, DockSlotStatus::LaunchTimedOut);
    assert!(runtime.slots["s1"].startup_match_deadline.is_none());
}

#[test]
fn apply_epoch_survives_automatic_g_to_g_plus_1_relayout_and_blocks_older_epoch_promotion() {
    use super::relayout::{
        plan_and_dispatch_relayout, record_relayout_settlement, record_relayout_slot_failed,
        replan_after_partial_failure, RelayoutCommitOutcome,
    };
    use crate::core::config::DockSlotConfig;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let mut s1 = ManagedSlotRuntime::new("s1", DockSide::Top, true);
    s1.status = DockSlotStatus::Attached;
    s1.identity_epoch = runtime.next_identity_epoch();
    s1.attached_identity = Some(test_identity(801, 1101));
    runtime.slots.insert("s1".into(), s1);
    ownership.claim_tentative(801, "s1", false).unwrap();

    let mut s2 = ManagedSlotRuntime::new("s2", DockSide::Left, true);
    s2.status = DockSlotStatus::Attached;
    s2.identity_epoch = runtime.next_identity_epoch();
    s2.attached_identity = Some(test_identity(802, 1102));
    runtime.slots.insert("s2".into(), s2);
    ownership.claim_tentative(802, "s2", false).unwrap();

    // Seed prior applied snapshots (epoch 0).
    let old_s1 = DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Top,
        size_value: 120.0,
        ..Default::default()
    };
    let old_s2 = DockSlotConfig {
        id: "s2".into(),
        side: DockSide::Left,
        size_value: 200.0,
        ..Default::default()
    };
    runtime
        .applied_dock_slots
        .insert("s1".into(), old_s1.clone());
    runtime.applied_dock_slots.insert("s2".into(), old_s2);

    // Begin Apply epoch 1 updating s1 -> 160px and s2 -> 280px.
    let epoch1 = runtime.bump_apply_epoch();
    let new_s1 = DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Top,
        size_value: 160.0,
        ..Default::default()
    };
    let new_s2 = DockSlotConfig {
        id: "s2".into(),
        side: DockSide::Left,
        size_value: 280.0,
        ..Default::default()
    };
    runtime.pending_apply_slots.insert(
        "s1".into(),
        super::PendingApplySlot {
            apply_epoch: epoch1,
            originating_tx_id: 0,
            config: new_s1,
        },
    );
    runtime.pending_apply_slots.insert(
        "s2".into(),
        super::PendingApplySlot {
            apply_epoch: epoch1,
            originating_tx_id: 0,
            config: new_s2.clone(),
        },
    );

    let reqs = vec![
        DockLayoutRequest {
            slot_id: "s1".into(),
            side: DockSide::Top,
            requested_px: 160,
            min_px: 120,
            max_px: 240,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "s2".into(),
            side: DockSide::Left,
            requested_px: 280,
            min_px: 200,
            max_px: 400,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        },
    ];
    let t0 = Instant::now();
    let d1 = plan_and_dispatch_relayout(&mut runtime, RAW_1080P, &reqs, |_| RAW_1080P, t0).unwrap();
    let s2_g1_mv = d1.dispatched_moves.iter().find(|m| m.hwnd == 802).unwrap();
    assert_eq!(s2_g1_mv.apply_epoch, epoch1);
    assert_eq!(
        runtime.pending_apply_slots["s2"].originating_tx_id,
        s2_g1_mv.tx_id
    );

    // Gen 1: s1 fails, s2 lands -> ReplanRequired automatically advances s2 to Gen 2 while preserving epoch1!
    let _ = record_relayout_slot_failed(&mut runtime, RAW_1080P, d1.generation, 801, Some("s1"));
    let _ = runtime.queue.finish_active(
        802,
        s2_g1_mv.tx_id,
        crate::core::dock::MoveCompletion::Settled,
        s2_g1_mv.desired_visible,
        t0 + Duration::from_millis(30),
    );
    let out1 = record_relayout_settlement(
        &mut runtime,
        RAW_1080P,
        d1.generation,
        802,
        s2_g1_mv.desired_visible,
        false,
    );
    let failed_slots = match out1 {
        RelayoutCommitOutcome::ReplanRequired { failed_slots, .. } => failed_slots,
        other => panic!("expected ReplanRequired, got {other:?}"),
    };
    let g2_moves = replan_after_partial_failure(
        &mut runtime,
        RAW_1080P,
        d1.generation,
        &failed_slots,
        &std::collections::HashMap::new(),
        |_| Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 160,
        },
        t0 + Duration::from_millis(40),
    );
    assert!(!runtime.pending_apply_slots.contains_key("s1"));
    assert_eq!(
        runtime.applied_dock_slots["s1"].size_value,
        old_s1.size_value
    );

    // Gen 2 commits s2 -> preserves epoch1 and rebinds originating_tx_id to s2_g2_mv.tx_id!
    let s2_g2_mv = g2_moves.iter().find(|m| m.hwnd == 802).unwrap();
    assert_eq!(s2_g2_mv.apply_epoch, epoch1);
    assert_eq!(
        runtime.pending_apply_slots["s2"].originating_tx_id,
        s2_g2_mv.tx_id
    );
    let g2_gen = s2_g2_mv.layout_generation;
    let out2 = record_relayout_settlement(
        &mut runtime,
        RAW_1080P,
        g2_gen,
        802,
        s2_g2_mv.desired_visible,
        false,
    );
    assert!(runtime.settle_pending_apply_slot("s2", s2_g2_mv.apply_epoch, s2_g2_mv.tx_id));
    match out2 {
        RelayoutCommitOutcome::ReadyToCommit {
            generation,
            entries,
            ..
        } => {
            runtime
                .replace_committed_reservations(RAW_1080P, generation, entries)
                .unwrap();
        }
        other => panic!("expected ReadyToCommit, got {other:?}"),
    }
    assert_eq!(
        runtime.applied_dock_slots["s2"].size_value,
        new_s2.size_value
    );

    // Older epoch/tx settlement must NEVER overwrite a newer Apply epoch 2 snapshot.
    let epoch2 = runtime.bump_apply_epoch();
    let newer_s2 = DockSlotConfig {
        id: "s2".into(),
        side: DockSide::Left,
        size_value: 350.0,
        ..Default::default()
    };
    runtime.pending_apply_slots.insert(
        "s2".into(),
        super::PendingApplySlot {
            apply_epoch: epoch2,
            originating_tx_id: 9999,
            config: newer_s2,
        },
    );
    // Attempting to settle with stale epoch1 or wrong tx_id must NOT promote.
    assert!(!runtime.settle_pending_apply_slot("s2", epoch1, 9999));
    assert!(!runtime.settle_pending_apply_slot("s2", epoch2, 1234));
    assert_eq!(runtime.applied_dock_slots["s2"].size_value, 280.0);
}

#[test]
fn save_dock_geometry_only_preserves_px_and_percent_units_and_isolates_draft() {
    use crate::api::state::{DockGeometrySaveOutcome, Inner};
    use crate::core::config::{
        default_config, save_config_to, AppConfig, DockSizeUnit, DockSlotConfig,
    };

    let tmp_dir =
        std::env::temp_dir().join(format!("zoneflow_dock_geom_test_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let cfg_path = tmp_dir.join("config.json");

    let mut cfg = default_config();
    cfg.dock.enabled = true;
    cfg.dock.slots.push(DockSlotConfig {
        id: "px_slot".into(),
        side: DockSide::Right,
        size_unit: DockSizeUnit::Px,
        size_value: 360.0,
        min_size_px: 200,
        max_size_px: 800,
        ..Default::default()
    });
    cfg.dock.slots.push(DockSlotConfig {
        id: "pct_slot".into(),
        side: DockSide::Left,
        size_unit: DockSizeUnit::Percent,
        size_value: 20.0,
        min_size_px: 200,
        max_size_px: 800,
        ..Default::default()
    });
    save_config_to(&cfg_path, &cfg).unwrap();

    let mut inner = Inner::new(cfg);
    inner.save_path = Some(cfg_path.clone());
    // Make an unrelated unsaved draft edit (global gap) + add an unsaved draft-only dock slot.
    inner.draft.settings.grid_cols = 19;
    inner.draft.dock.slots.push(DockSlotConfig {
        id: "unsaved_slot".into(),
        side: DockSide::Bottom,
        ..Default::default()
    });
    assert!(inner.is_dirty());

    // 1. Px slot drag-resize to 440 px -> updates Draft, Applied, and Saved in Px without persisting gap=19.
    assert_eq!(
        inner.save_dock_geometry_only("px_slot", 440, 1920).unwrap(),
        DockGeometrySaveOutcome::Saved
    );
    assert_eq!(
        inner
            .draft
            .dock
            .slots
            .iter()
            .find(|s| s.id == "px_slot")
            .unwrap()
            .size_value,
        440.0
    );
    assert_eq!(
        inner.dock_runtime.applied_dock_slots["px_slot"].size_value,
        440.0
    );

    // 2. Percent slot drag-resize to 480 px on 1920 px axis -> 25.0% preserved across Draft, Applied, Saved!
    assert_eq!(
        inner
            .save_dock_geometry_only("pct_slot", 480, 1920)
            .unwrap(),
        DockGeometrySaveOutcome::Saved
    );
    let pct_draft = inner
        .draft
        .dock
        .slots
        .iter()
        .find(|s| s.id == "pct_slot")
        .unwrap();
    assert_eq!(pct_draft.size_unit, DockSizeUnit::Percent);
    assert!((pct_draft.size_value - 25.0).abs() < 0.01);
    assert!((inner.dock_runtime.applied_dock_slots["pct_slot"].size_value - 25.0).abs() < 0.01);

    // Verify disk file has updated dock geometries while unrelated unsaved draft edit (gap=19) was NOT persisted.
    let on_disk: AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_ne!(
        on_disk.settings.grid_cols, 19,
        "unrelated unsaved draft edits must stay isolated"
    );
    assert!(
        inner.is_dirty(),
        "unrelated unsaved draft edits must remain dirty"
    );
    let disk_px = on_disk
        .dock
        .slots
        .iter()
        .find(|s| s.id == "px_slot")
        .unwrap();
    assert_eq!(disk_px.size_unit, DockSizeUnit::Px);
    assert_eq!(disk_px.size_value, 440.0);
    let disk_pct = on_disk
        .dock
        .slots
        .iter()
        .find(|s| s.id == "pct_slot")
        .unwrap();
    assert_eq!(disk_pct.size_unit, DockSizeUnit::Percent);
    assert!((disk_pct.size_value - 25.0).abs() < 0.01);

    // 3. Unsaved draft-only slot -> SkippedUnsavedSlot without corrupting Saved.
    assert_eq!(
        inner
            .save_dock_geometry_only("unsaved_slot", 300, 1080)
            .unwrap(),
        DockGeometrySaveOutcome::SkippedUnsavedSlot
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn shutdown_dock_release_clears_queued_first_respects_caps_and_skips_quarantined() {
    use super::shutdown::{run_shutdown_dock_release_with, ShutdownRestoreOps};
    use crate::core::dock::PendingMove;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let orig_rect = Rect {
        x: 200,
        y: 120,
        w: 600,
        h: 500,
    };
    let dock_rect = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };
    let orig = OriginalWindowState::from_visible_rect(orig_rect, false, false, false);

    // s_ok (901): healthy attached slot -> restores cleanly.
    let e1 = runtime.next_identity_epoch();
    let mut s_ok = ManagedSlotRuntime::new("s_ok", DockSide::Right, true);
    s_ok.status = DockSlotStatus::Attached;
    s_ok.identity_epoch = e1;
    s_ok.attached_identity = Some(test_identity(901, 2001));
    runtime.slots.insert("s_ok".into(), s_ok);
    runtime.capture_original_state_once(901, e1, orig);
    ownership.claim_tentative(901, "s_ok", false).unwrap();

    // s_slow (902): unresponsive window -> hits 250 ms per-window cap without hanging.
    let e2 = runtime.next_identity_epoch();
    let mut s_slow = ManagedSlotRuntime::new("s_slow", DockSide::Left, true);
    s_slow.status = DockSlotStatus::Attached;
    s_slow.identity_epoch = e2;
    s_slow.attached_identity = Some(test_identity(902, 2002));
    runtime.slots.insert("s_slow".into(), s_slow);
    runtime.capture_original_state_once(902, e2, orig);
    ownership.claim_tentative(902, "s_slow", false).unwrap();

    // s_q (903): quarantined slot -> skipped without restoring.
    let e3 = runtime.next_identity_epoch();
    let mut s_q = ManagedSlotRuntime::new("s_q", DockSide::Top, true);
    s_q.status = DockSlotStatus::Quarantined;
    s_q.identity_epoch = e3;
    s_q.attached_identity = Some(test_identity(903, 2003));
    runtime.slots.insert("s_q".into(), s_q);
    ownership.claim_tentative(903, "s_q", false).unwrap();
    let t0 = Instant::now();
    let mv_q =
        PendingMove::new(1, 903, dock_rect, dock_rect, dock_rect, t0, 1).with_identity_epoch(e3);
    runtime.queue.enqueue(mv_q);
    runtime.queue.finish_active(
        903,
        1,
        crate::core::dock::MoveCompletion::TimedOut,
        dock_rect,
        t0,
    );

    // s_qf (904): QueryFailure -> skipped safely.
    let e4 = runtime.next_identity_epoch();
    let mut s_qf = ManagedSlotRuntime::new("s_qf", DockSide::Bottom, true);
    s_qf.status = DockSlotStatus::Attached;
    s_qf.identity_epoch = e4;
    s_qf.attached_identity = Some(test_identity(904, 2004));
    runtime.slots.insert("s_qf".into(), s_qf);
    ownership.claim_tentative(904, "s_qf", false).unwrap();

    // Enqueue a queued intent on 901 that MUST be dropped by clear_all_queued() first!
    let mv_a =
        PendingMove::new(2, 901, dock_rect, dock_rect, dock_rect, t0, 1).with_identity_epoch(e1);
    let mv_b =
        PendingMove::new(3, 901, dock_rect, dock_rect, dock_rect, t0, 1).with_identity_epoch(e1);
    runtime.queue.enqueue(mv_a);
    runtime.queue.enqueue(mv_b);
    assert!(runtime.queue.queued(901).is_some());

    struct VirtualClockShutdownOps {
        now: Instant,
        orig_rect: Rect,
        dock_rect: Rect,
        restored_hwnds: Vec<isize>,
    }
    impl ShutdownRestoreOps for VirtualClockShutdownOps {
        fn now(&self) -> Instant {
            self.now
        }
        fn sleep(&mut self, dur: Duration) {
            self.now += dur;
        }
        fn observe(&self, hwnd: isize) -> Option<ObservedWindowState> {
            if hwnd == 901 {
                Some(ObservedWindowState::new(
                    self.orig_rect,
                    false,
                    false,
                    false,
                ))
            } else if hwnd == 902 {
                // Unresponsive window: readback unavailable until per-window 250 ms cap expires.
                None
            } else if hwnd == 903 {
                // Stranded quarantined window: does NOT match desired dock_rect so it stays quarantined.
                Some(ObservedWindowState::new(
                    Rect {
                        x: 100,
                        y: 100,
                        w: 300,
                        h: 300,
                    },
                    false,
                    false,
                    false,
                ))
            } else {
                Some(ObservedWindowState::new(
                    self.dock_rect,
                    false,
                    false,
                    false,
                ))
            }
        }
        fn verify_identity(&self, id: &WindowIdentity) -> IdentityVerification {
            if id.hwnd == 904 {
                IdentityVerification::QueryFailure
            } else {
                IdentityVerification::Match
            }
        }
        fn dispatch_restore(
            &mut self,
            hwnd: isize,
            _original: Option<&OriginalWindowState>,
            _target: Rect,
        ) {
            self.restored_hwnds.push(hwnd);
        }
    }

    let mut ops = VirtualClockShutdownOps {
        now: t0,
        orig_rect,
        dock_rect,
        restored_hwnds: Vec::new(),
    };
    let summary = run_shutdown_dock_release_with(&mut runtime, &mut ownership, RAW_1080P, &mut ops);
    assert!(runtime.is_shutting_down());
    assert!(runtime.queue.queued(901).is_none());
    assert_eq!(summary.restored, 1);
    assert_eq!(summary.timed_out, 1);
    assert_eq!(summary.skipped, 2);
    assert!(!ownership.is_dock_protected(901));
    assert!(!ops.restored_hwnds.contains(&903));
    assert!(!ops.restored_hwnds.contains(&904));
    assert!(ops.now.saturating_duration_since(t0) <= Duration::from_millis(1_500));
}

#[test]
fn relayout_excludes_minimized_and_in_user_movesize_slots() {
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    let t0 = Instant::now();

    for (sid, side, hwnd) in [
        ("left", DockSide::Left, 1001),
        ("right", DockSide::Right, 1002),
        ("top", DockSide::Top, 1003),
    ] {
        let mut slot = ManagedSlotRuntime::new(sid, side, true);
        slot.status = DockSlotStatus::Attached;
        slot.identity_epoch = runtime.next_identity_epoch();
        slot.attached_identity = Some(test_identity(hwnd, 10 + hwnd as u32));
        runtime.slots.insert(sid.into(), slot);
        ownership.claim_tentative(hwnd, sid, false).unwrap();
    }

    // Mark "left" Minimized and "top" in_user_movesize.
    runtime.slots.get_mut("left").unwrap().status = DockSlotStatus::Minimized;
    runtime.slots.get_mut("top").unwrap().in_user_movesize = true;

    let reqs = vec![
        DockLayoutRequest {
            slot_id: "left".into(),
            side: DockSide::Left,
            requested_px: 300,
            min_px: 200,
            max_px: 700,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: true,
        },
        DockLayoutRequest {
            slot_id: "right".into(),
            side: DockSide::Right,
            requested_px: 320,
            min_px: 200,
            max_px: 700,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: true,
        },
        DockLayoutRequest {
            slot_id: "top".into(),
            side: DockSide::Top,
            requested_px: 200,
            min_px: 120,
            max_px: 500,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: true,
        },
    ];

    let dispatch = plan_and_dispatch_relayout(&mut runtime, RAW_1080P, &reqs, |_| RAW_1080P, t0)
        .expect("relayout must succeed for remaining healthy slot");

    assert_eq!(
        dispatch.dispatched_moves.len(),
        1,
        "only the healthy non-minimized, non-dragged slot may be dispatched"
    );
    assert_eq!(dispatch.dispatched_moves[0].hwnd, 1002);
    assert_eq!(
        runtime.slots["left"].status,
        DockSlotStatus::Minimized,
        "relayout must never flip a Minimized slot back to RelayoutInFlight"
    );
    assert!(
        runtime.slots["top"].in_user_movesize,
        "relayout must never disturb a slot actively in user movesize"
    );
}

#[test]
fn ensure_slot_and_request_computes_strip_rect_never_full_work_area() {
    use crate::core::config::{DockSizeUnit, DockSlotConfig};

    let mut runtime = DockRuntime::new();
    let cfg = DockSlotConfig {
        id: "s-right".into(),
        side: DockSide::Right,
        size_unit: DockSizeUnit::Px,
        size_value: 360.0,
        min_size_px: 200,
        max_size_px: 800,
        ..DockSlotConfig::default()
    };

    let strip = runtime.ensure_slot_and_request(&cfg, RAW_1080P);
    assert_eq!(strip.w, 360);
    assert_eq!(strip.h, RAW_1080P.h);
    assert_eq!(strip.x, RAW_1080P.x + RAW_1080P.w - 360);
    assert_ne!(strip, RAW_1080P);
    assert!(runtime.slots.contains_key("s-right"));
    assert_eq!(runtime.last_requests.len(), 1);
    assert_eq!(runtime.last_requests[0].requested_px, 360);
}

#[test]
fn applied_dock_config_stays_isolated_from_unsaved_draft_edits() {
    use crate::core::config::DockSlotConfig;

    let mut cfg = crate::core::config::default_config();
    cfg.dock.enabled = true;
    cfg.dock.drag_undock_threshold_px = 80;
    cfg.dock.slots.push(DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Right,
        size_value: 320.0,
        ..DockSlotConfig::default()
    });

    let mut inner = crate::api::state::Inner::new(cfg);

    // Mutate Draft without clicking Apply.
    inner.draft.dock.enabled = false;
    inner.draft.dock.drag_undock_threshold_px = 240;
    inner.draft.dock.slots[0].size_value = 500.0;

    let applied = inner.applied_dock_config();
    assert!(
        applied.enabled,
        "unsaved Draft disable must not leak into Applied runtime config"
    );
    assert_eq!(applied.drag_undock_threshold_px, 80);
    assert_eq!(applied.slots.len(), 1);
    assert!((applied.slots[0].size_value - 320.0).abs() < 0.01);
}

#[test]
fn initial_attach_validation_rejects_oversized_or_conflicting_slot_before_claim() {
    use crate::api::commands::validate_candidate_dock_slot_attach;
    use crate::core::config::{DockSizeUnit, DockSlotConfig};

    let mut runtime = DockRuntime::new();
    // Pre-seed a 900px left slot, then try to attach an 800px right slot on 1920px raw work area
    // -> only 220px usable left (< 500px floor), so coordinated validation must reject before claim.
    let existing_left = DockSlotConfig {
        id: "existing-left".into(),
        side: DockSide::Left,
        size_unit: DockSizeUnit::Px,
        size_value: 900.0,
        min_size_px: 900,
        max_size_px: 1000,
        reserve_space: true,
        ..DockSlotConfig::default()
    };
    let _ = runtime.ensure_slot_and_request(&existing_left, RAW_1080P);
    if let Some(slot) = runtime.slots.get_mut("existing-left") {
        slot.attached_identity = Some(test_identity(9001, 6001));
        slot.identity_epoch = 1;
        slot.status = DockSlotStatus::Attached;
    }
    let conflicting_right = DockSlotConfig {
        id: "conflicting-right".into(),
        side: DockSide::Right,
        size_unit: DockSizeUnit::Px,
        size_value: 800.0,
        min_size_px: 800,
        max_size_px: 900,
        reserve_space: true,
        ..DockSlotConfig::default()
    };
    let rejected = validate_candidate_dock_slot_attach(&runtime, &conflicting_right, RAW_1080P);
    assert!(
        rejected.is_err(),
        "slot whose min reservation crushes usable work area below floor must be rejected before claim"
    );
    let mut runtime = DockRuntime::new();

    // Valid right slot on clean runtime succeeds and returns coordinated right strip.
    let valid_right = DockSlotConfig {
        id: "s-right".into(),
        side: DockSide::Right,
        size_unit: DockSizeUnit::Px,
        size_value: 320.0,
        min_size_px: 200,
        max_size_px: 600,
        gap_px: 0,
        reserve_space: true,
        ..DockSlotConfig::default()
    };
    let rect = validate_candidate_dock_slot_attach(&runtime, &valid_right, RAW_1080P)
        .expect("valid right dock slot should pass coordinated validation");
    assert_eq!(rect.w, 320);
    assert_eq!(rect.x, RAW_1080P.x + RAW_1080P.w - 320);

    // Adding an existing top slot request means a new left slot gets coordinated corner rect (Top owns corners).
    let top_slot = DockSlotConfig {
        id: "s-top".into(),
        side: DockSide::Top,
        size_unit: DockSizeUnit::Px,
        size_value: 200.0,
        min_size_px: 150,
        max_size_px: 400,
        gap_px: 0,
        reserve_space: true,
        ..DockSlotConfig::default()
    };
    let _ = runtime.ensure_slot_and_request(&top_slot, RAW_1080P);
    if let Some(slot) = runtime.slots.get_mut("s-top") {
        slot.attached_identity = Some(test_identity(9002, 6002));
        slot.identity_epoch = 1;
        slot.status = DockSlotStatus::Attached;
    }
    let valid_left = DockSlotConfig {
        id: "s-left".into(),
        side: DockSide::Left,
        size_unit: DockSizeUnit::Px,
        size_value: 300.0,
        min_size_px: 200,
        max_size_px: 600,
        gap_px: 0,
        reserve_space: true,
        ..DockSlotConfig::default()
    };
    let left_rect = validate_candidate_dock_slot_attach(&runtime, &valid_left, RAW_1080P)
        .expect("left slot alongside top slot should pass");
    assert_eq!(left_rect.w, 300);
    assert_eq!(left_rect.y, RAW_1080P.y + 200);
    assert_eq!(left_rect.h, RAW_1080P.h - 200);
}

#[test]
fn dock_window_matching_enforces_title_class_and_rejects_ambiguous_multi_window() {
    use crate::api::commands::{dock_slot_matches_window, select_unambiguous_dock_matches};
    use crate::core::config::{DockConfig, DockSlotConfig, DockTargetSpec};
    use crate::core::engine_core::CandidateWindow;

    let mut slot = DockSlotConfig {
        id: "s-chat".into(),
        enabled: true,
        auto_attach_on_startup: true,
        target: DockTargetSpec {
            exe_path: "C:\\Apps\\Chat.exe".into(),
            title_contains: Some("Slack".into()),
            class_name: Some("Chrome_WidgetWin_1".into()),
            ..DockTargetSpec::default()
        },
        ..DockSlotConfig::default()
    };

    let norm_chat = "c:\\apps\\chat.exe";
    assert!(dock_slot_matches_window(
        &slot,
        norm_chat,
        "chat.exe",
        "Team Slack - General",
        "chrome_widgetwin_1",
    ));
    assert!(!dock_slot_matches_window(
        &slot,
        norm_chat,
        "chat.exe",
        "Other App",
        "Chrome_WidgetWin_1",
    ));
    assert!(!dock_slot_matches_window(
        &slot,
        norm_chat,
        "chat.exe",
        "Team Slack - General",
        "WrongClass",
    ));

    // Two windows matching the same slot -> Ambiguous, 0 selected.
    let mut dock_cfg = DockConfig {
        enabled: true,
        slots: vec![slot.clone()],
        ..DockConfig::default()
    };
    let mut runtime = DockRuntime::new();
    let _ = runtime.ensure_slot_and_request(&slot, RAW_1080P);
    let ownership = DockOwnershipRegistry::default();

    let two_matching = vec![
        CandidateWindow {
            hwnd: 1001,
            pid: 10,
            class: "Chrome_WidgetWin_1".into(),
            process_path: "C:\\Apps\\Chat.exe".into(),
            title: "Slack - Workspace A".into(),
            rect: RAW_1080P,
        },
        CandidateWindow {
            hwnd: 1002,
            pid: 11,
            class: "Chrome_WidgetWin_1".into(),
            process_path: "C:\\Apps\\Chat.exe".into(),
            title: "Slack - Workspace B".into(),
            rect: RAW_1080P,
        },
    ];
    let picked = select_unambiguous_dock_matches(
        &dock_cfg,
        &mut runtime,
        &ownership,
        &two_matching,
        None,
        true,
    );
    assert!(
        picked.is_empty(),
        "ambiguous multi-window match must never pick first window"
    );
    assert_eq!(runtime.slots["s-chat"].status, DockSlotStatus::Ambiguous);
    assert_eq!(
        runtime.slots["s-chat"].last_error.as_deref(),
        Some("ambiguous_window")
    );

    // Narrow title filter -> unique 1-to-1 match succeeds.
    slot.target.title_contains = Some("Workspace B".into());
    dock_cfg.slots[0] = slot.clone();
    let picked_unique = select_unambiguous_dock_matches(
        &dock_cfg,
        &mut runtime,
        &ownership,
        &two_matching,
        None,
        true,
    );
    assert_eq!(picked_unique, vec![("s-chat".to_string(), 1002)]);
}

#[test]
fn shutdown_preserves_active_transaction_serialization_and_respects_restore_on_exit_false() {
    use crate::api::dock::shutdown::{run_shutdown_dock_release_with, ShutdownRestoreOps};

    struct MockShutdownOps {
        now: Instant,
        strip_rect: Rect,
        orig_rect: Rect,
        restore_dispatches: Vec<(isize, Rect)>,
    }
    impl ShutdownRestoreOps for MockShutdownOps {
        fn now(&self) -> Instant {
            self.now
        }
        fn sleep(&mut self, dur: Duration) {
            self.now += dur;
        }
        fn observe(&self, _hwnd: isize) -> Option<ObservedWindowState> {
            let rect = if self.restore_dispatches.is_empty() {
                self.strip_rect
            } else {
                self.orig_rect
            };
            Some(ObservedWindowState {
                visible: rect,
                is_zoomed: false,
                is_iconic: false,
                is_topmost: false,
                is_visible: true,
            })
        }
        fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
            IdentityVerification::Match
        }
        fn dispatch_restore(
            &mut self,
            hwnd: isize,
            original: Option<&OriginalWindowState>,
            target: Rect,
        ) {
            let r = original.map(|o| o.visible_rect).unwrap_or(target);
            self.restore_dispatches.push((hwnd, r));
        }
    }

    // Part 1: Active AttachOrRelayout move on hwnd 701 must settle BEFORE DetachRestore dispatches.
    let t0 = Instant::now();
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::default();
    runtime.applied_dock_global.restore_on_exit = true;
    runtime.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Left, true),
    );

    let orig_rect = Rect {
        x: 300,
        y: 120,
        w: 900,
        h: 700,
    };
    let strip_rect = Rect {
        x: 0,
        y: 0,
        w: 320,
        h: 1040,
    };
    let id = test_identity(701, 70);
    let orig = OriginalWindowState::from_visible_rect(orig_rect, false, false, false);
    let _ = attach_slot(
        &mut runtime,
        &mut ownership,
        "s1",
        id,
        orig,
        strip_rect,
        strip_rect,
        None,
        t0,
    )
    .expect("attach active");
    assert!(
        runtime.queue.active(701).is_some(),
        "precondition: active attach move in flight"
    );

    let mut ops1 = MockShutdownOps {
        now: t0,
        strip_rect,
        orig_rect,
        restore_dispatches: Vec::new(),
    };
    let summary =
        run_shutdown_dock_release_with(&mut runtime, &mut ownership, RAW_1080P, &mut ops1);
    assert_eq!(
        ops1.restore_dispatches.len(),
        1,
        "DetachRestore must dispatch only after the active move settles (never overlapping)"
    );
    assert_eq!(summary.restored, 1);
    assert!(!ownership.is_dock_protected(701));

    // Part 2: restore_on_exit == false releases ownership without dispatching any restore move.
    let mut rt2 = DockRuntime::new();
    let mut own2 = DockOwnershipRegistry::default();
    rt2.applied_dock_global.restore_on_exit = false;
    rt2.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Left, true),
    );
    own2.claim_tentative(702, "s1", false).expect("claim");
    super::coordinator::bind_slot_window(
        &mut rt2,
        &mut own2,
        "s1",
        test_identity(702, 71),
        orig,
        t0,
    )
    .expect("bind");
    rt2.slots.get_mut("s1").unwrap().status = DockSlotStatus::Attached;
    let mut ops2 = MockShutdownOps {
        now: t0,
        strip_rect,
        orig_rect,
        restore_dispatches: Vec::new(),
    };
    let summary2 = run_shutdown_dock_release_with(&mut rt2, &mut own2, RAW_1080P, &mut ops2);
    assert!(ops2.restore_dispatches.is_empty());
    assert_eq!(summary2.restored, 0);
    assert!(!own2.is_dock_protected(702));
    assert!(rt2.slots["s1"].attached_hwnd().is_none());
}

#[test]
fn visibility_transition_handles_hidden_to_tray_and_recycled_hwnd_identity_gone() {
    use crate::api::dock::events::{handle_dock_lifecycle_batch, step_visibility_transitions};
    use crate::core::config::{DockConfig, DockSlotConfig};
    use crate::core::contracts::commands::DockLifecycleEvent;

    let t0 = Instant::now();
    let dock_cfg = DockConfig {
        enabled: true,
        slots: vec![DockSlotConfig {
            id: "s1".into(),
            side: DockSide::Left,
            ..DockSlotConfig::default()
        }],
        ..DockConfig::default()
    };

    // Case 1: Hidden to tray (!is_visible && !is_iconic) transitions to Minimized and releases reservation.
    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::default();
    rt.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Left, true),
    );
    let strip = Rect {
        x: 0,
        y: 0,
        w: 320,
        h: 1040,
    };
    own.claim_tentative(801, "s1", false).expect("claim");
    super::coordinator::bind_slot_window(
        &mut rt,
        &mut own,
        "s1",
        test_identity(801, 80),
        OriginalWindowState::from_visible_rect(strip, false, false, false),
        t0,
    )
    .expect("bind");
    rt.slots.get_mut("s1").unwrap().status = DockSlotStatus::Attached;
    rt.committed_reservations.push(SlotDockReservation {
        slot_id: "s1".into(),
        side: DockSide::Left,
        extent_px: 320,
        gap_px: 0,
    });

    let _ = handle_dock_lifecycle_batch(
        &mut rt,
        &mut own,
        &dock_cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MinimizeStart {
            hwnd: 801,
            binding_epoch: 1,
        }],
        t0,
        |_| None,
        |_| IdentityVerification::Match,
    );
    let (relayout, changed) = step_visibility_transitions(
        &mut rt,
        &mut own,
        RAW_1080P,
        t0 + Duration::from_millis(60),
        |_| (true, false, false), // alive, NOT visible, NOT iconic (hidden to tray)
        |_| IdentityVerification::Match,
    );
    assert!(relayout && changed);
    assert_eq!(rt.slots["s1"].status, DockSlotStatus::Minimized);
    assert!(rt.committed_reservations.is_empty());

    // Case 2: Recycled HWND (ConfirmedGoneOrReplaced) cleans up attachment instead of false restore.
    let _ = handle_dock_lifecycle_batch(
        &mut rt,
        &mut own,
        &dock_cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MinimizeEnd {
            hwnd: 801,
            binding_epoch: 1,
        }],
        t0 + Duration::from_secs(1),
        |_| None,
        |_| IdentityVerification::Match,
    );
    let (rel2, ch2) = step_visibility_transitions(
        &mut rt,
        &mut own,
        RAW_1080P,
        t0 + Duration::from_secs(1) + Duration::from_millis(60),
        |_| (true, true, false),
        |_| IdentityVerification::ConfirmedGoneOrReplaced,
    );
    assert!(rel2 && ch2);
    assert!(
        rt.slots["s1"].attached_hwnd().is_none(),
        "recycled HWND must clean up stale attachment"
    );
    assert!(!own.is_dock_protected(801));
}

#[test]
fn config_options_always_on_top_drag_to_undock_false_and_floating_rect_persistence() {
    use crate::api::dock::events::finalize_user_movesize;
    use crate::core::config::{DockConfig, DockSlotConfig};

    let t0 = Instant::now();
    let mut cfg = crate::core::config::default_config();
    cfg.dock = DockConfig {
        enabled: true,
        drag_undock_threshold_px: 40,
        slots: vec![DockSlotConfig {
            id: "s1".into(),
            side: DockSide::Right,
            size_value: 320.0,
            always_on_top: true,
            drag_to_undock: false,
            remember_floating_rect: true,
            ..DockSlotConfig::default()
        }],
        ..DockConfig::default()
    };

    let mut inner = crate::api::state::Inner::new(cfg);
    // 1. always_on_top propagates into coordinated relayout PendingMove::expected_topmost.
    let strip = inner
        .dock_runtime
        .ensure_slot_and_request(&inner.applied_dock_config().slots[0], RAW_1080P);
    let _ = crate::api::dock::coordinator::bind_slot_window(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        "s1",
        test_identity(901, 90),
        OriginalWindowState::from_visible_rect(strip, false, false, false),
        t0,
    )
    .expect("bind");
    let reqs = inner.dock_runtime.last_requests.clone();
    let dispatch =
        plan_and_dispatch_relayout(&mut inner.dock_runtime, RAW_1080P, &reqs, |_| strip, t0)
            .expect("relayout");
    assert_eq!(dispatch.dispatched_moves.len(), 1);
    assert_eq!(
        dispatch.dispatched_moves[0].expected_topmost,
        Some(true),
        "always_on_top=true must propagate to expected_topmost"
    );

    // 2. drag_to_undock == false snaps back even when dragged far from edge.
    let applied_cfg = inner.applied_dock_config();
    let far_rect = Rect {
        x: 500,
        y: 200,
        w: 600,
        h: 500,
    };
    let outcome = finalize_user_movesize(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        &applied_cfg,
        RAW_1080P,
        "s1",
        far_rect,
    );
    assert!(
        matches!(
            outcome,
            Some(crate::api::dock::events::UserMoveSizeOutcome::SnapBack { .. })
        ),
        "drag_to_undock=false must SnapBack instead of undocking"
    );

    // 3. save_dock_floating_rect_only updates Applied/Saved/Draft without persisting unrelated dirty edits.
    inner.draft.settings.grid_cols = 19;
    assert!(inner.is_dirty());
    let saved_path = std::env::temp_dir().join(format!(
        "zoneflow_floating_rect_{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&saved_path);
    inner.save_path = Some(saved_path.clone());
    inner
        .save_dock_floating_rect_only("s1", far_rect)
        .expect("save floating rect");
    assert!(
        inner.is_dirty(),
        "unrelated dirty draft edit (settings.grid_cols) must remain dirty"
    );
    assert_eq!(
        inner.applied_dock_config().slots[0].saved_floating_rect,
        Some(crate::core::contracts::dto::RectDto::from(&far_rect))
    );
    let _ = std::fs::remove_file(&saved_path);
}

#[test]
fn reaudit_p1_apply_cancellation_detaches_unsettled_disabled_and_deleted_slots() {
    use super::events::queue_busy_claim_retry;
    use crate::api::commands::reconcile_live_docks_for_config;
    use crate::api::state::Inner;
    use crate::core::config::{AppConfig, DockConfig, DockSlotConfig};
    use crate::platform::native::{
        HwndSend, NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle,
    };
    use std::sync::{Arc, OnceLock};

    let mut inner = Inner::new(AppConfig::default());
    let queue = Arc::new(NativeQueue::new());
    let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
    let (sse_stop_tx, _sse_stop_rx) = tokio::sync::watch::channel(false);
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        Arc::new(OnceLock::<HwndSend>::new()),
        sse_stop_tx,
    );
    let t0 = Instant::now();

    // Apply #1 stages s1 (attached in runtime.slots, NOT YET promoted into applied_dock_slots)
    // and s2 (queued in busy_claims).
    let s1 = DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Left,
        enabled: true,
        size_value: 360.0,
        ..DockSlotConfig::default()
    };
    let s2 = DockSlotConfig {
        id: "s2".into(),
        side: DockSide::Right,
        enabled: true,
        size_value: 360.0,
        ..DockSlotConfig::default()
    };
    let cfg1 = DockConfig {
        enabled: true,
        slots: vec![s1, s2.clone()],
        ..DockConfig::default()
    };
    let _epoch1 = inner.begin_dock_apply_epoch(&cfg1);
    assert!(
        inner.dock_runtime.applied_dock_slots.is_empty(),
        "s1 must still be unsettled (not yet in applied_dock_slots)"
    );
    let _ = inner
        .dock_runtime
        .ensure_slot_and_request(&cfg1.slots[0], RAW_1080P);
    let id1 = test_identity(9101, 2001);
    let orig1 = OriginalWindowState::from_visible_rect(
        Rect {
            x: 0,
            y: 0,
            w: 360,
            h: 1040,
        },
        false,
        false,
        false,
    );
    inner
        .dock_ownership
        .claim_tentative(9101, "s1", false)
        .unwrap();
    super::coordinator::bind_slot_window(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        "s1",
        id1,
        orig1,
        t0,
    )
    .unwrap();
    queue_busy_claim_retry(
        &mut inner.dock_runtime,
        "s2".into(),
        s2.target.clone(),
        test_identity(9102, 2002),
        t0,
    );
    // Apply #2 deletes s1 and disables s2 BEFORE Apply #1 settles.
    let mut s2_disabled = s2;
    s2_disabled.enabled = false;
    let cfg2 = DockConfig {
        enabled: true,
        slots: vec![s2_disabled],
        ..DockConfig::default()
    };
    reconcile_live_docks_for_config(&mut inner, &notifier, &shutdown, &cfg2, false, t0, true);

    assert!(
        inner.dock_runtime.pending_apply_removals.contains_key("s1"),
        "Apply cancellation must queue PendingApplyRemoval for unsettled attached slot s1"
    );
    assert!(
        inner.dock_runtime.queue.active_hwnds().contains(&9101),
        "reconcile_live_docks_for_config must dispatch DetachRestore for unsettled deleted slot s1"
    );
    assert!(
        inner.dock_runtime.busy_claims.is_empty(),
        "Apply cancellation must purge stale busy_claims for disabled/deleted slots"
    );
}

#[test]
fn reaudit_p1_busy_claim_retry_revalidates_identity_geometry_and_fresh_original_state() {
    use super::events::{queue_busy_claim_retry, step_busy_claims};
    use crate::core::config::{DockConfig, DockSlotConfig};

    let t0 = Instant::now();
    let slot_cfg = DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Right,
        enabled: true,
        size_value: 400.0,
        ..DockSlotConfig::default()
    };
    let dock_cfg = DockConfig {
        enabled: true,
        slots: vec![slot_cfg],
        ..DockConfig::default()
    };
    let strip = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };

    // Case A: Identity confirmed gone on retry -> rejected without claiming ownership.
    {
        let mut runtime = DockRuntime::new();
        let mut ownership = DockOwnershipRegistry::new();
        runtime.slots.insert(
            "s1".into(),
            ManagedSlotRuntime::new("s1", DockSide::Right, true),
        );
        queue_busy_claim_retry(
            &mut runtime,
            "s1".into(),
            dock_cfg.slots[0].target.clone(),
            test_identity(9201, 3001),
            t0,
        );
        let moves = step_busy_claims(
            &mut runtime,
            &mut ownership,
            &dock_cfg,
            RAW_1080P,
            t0 + Duration::from_millis(60),
            |_| IdentityVerification::ConfirmedGoneOrReplaced,
            |_| {
                Some(OriginalWindowState::from_visible_rect(
                    strip, false, false, false,
                ))
            },
            |own, h, sid| own.claim_tentative(h, sid, false),
            |own, h| own.release_hwnd(h),
            |_| strip,
        );
        assert!(moves.is_empty());
        assert!(!ownership.is_dock_protected(9201));
        assert!(runtime.busy_claims.is_empty());
    }

    // Case B: Display shrank so solver sheds s1 -> rejected BEFORE claiming ownership, marked Degraded.
    {
        let mut runtime = DockRuntime::new();
        let mut ownership = DockOwnershipRegistry::new();
        runtime.slots.insert(
            "s1".into(),
            ManagedSlotRuntime::new("s1", DockSide::Right, true),
        );
        queue_busy_claim_retry(
            &mut runtime,
            "s1".into(),
            dock_cfg.slots[0].target.clone(),
            test_identity(9202, 3002),
            t0,
        );
        let tiny_raw = Rect {
            x: 0,
            y: 0,
            w: 500,
            h: 400,
        };
        let moves = step_busy_claims(
            &mut runtime,
            &mut ownership,
            &dock_cfg,
            tiny_raw,
            t0 + Duration::from_millis(60),
            |_| IdentityVerification::Match,
            |_| {
                Some(OriginalWindowState::from_visible_rect(
                    strip, false, false, false,
                ))
            },
            |own, h, sid| own.claim_tentative(h, sid, false),
            |own, h| own.release_hwnd(h),
            |_| strip,
        );
        assert!(moves.is_empty());
        assert!(!ownership.is_dock_protected(9202));
        assert_eq!(runtime.slots["s1"].status, DockSlotStatus::Degraded);
    }

    // Case C: Valid identity + geometry -> captures fresh OriginalWindowState and dispatches relayout.
    {
        let mut runtime = DockRuntime::new();
        let mut ownership = DockOwnershipRegistry::new();
        runtime.slots.insert(
            "s1".into(),
            ManagedSlotRuntime::new("s1", DockSide::Right, true),
        );
        queue_busy_claim_retry(
            &mut runtime,
            "s1".into(),
            dock_cfg.slots[0].target.clone(),
            test_identity(9203, 3003),
            t0,
        );
        let fresh_rect = Rect {
            x: 120,
            y: 80,
            w: 900,
            h: 700,
        };
        let fresh_orig = OriginalWindowState::from_visible_rect(fresh_rect, false, false, false);
        let moves = step_busy_claims(
            &mut runtime,
            &mut ownership,
            &dock_cfg,
            RAW_1080P,
            t0 + Duration::from_millis(60),
            |_| IdentityVerification::Match,
            |_| Some(fresh_orig),
            |own, h, sid| own.claim_tentative(h, sid, false),
            |own, h| own.release_hwnd(h),
            |_| fresh_rect,
        );
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].hwnd, 9203);
        let epoch = runtime.slots["s1"].identity_epoch;
        assert_eq!(
            runtime.original_state(9203, epoch).map(|o| o.visible_rect),
            Some(fresh_rect),
            "busy-claim retry must capture fresh OriginalWindowState instead of stale state"
        );
    }
}

#[test]
fn reaudit_p1_startup_target_slot_and_window_shown_reject_ambiguous_and_competing() {
    use crate::api::commands::{
        select_unambiguous_dock_matches, verify_window_shown_unambiguous_in_candidates,
    };
    use crate::core::config::{DockConfig, DockSlotConfig};
    use crate::core::engine_core::CandidateWindow;

    // Part 1: Targeted startup scan (`target_slot_id: Some("s1")`) must still detect CompetingSlots.
    let mut s1 = DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Left,
        enabled: true,
        auto_attach_on_startup: true,
        ..DockSlotConfig::default()
    };
    s1.target.exe_path = "app.exe".into();
    let mut s2 = DockSlotConfig {
        id: "s2".into(),
        side: DockSide::Right,
        enabled: true,
        auto_attach_on_startup: true,
        ..DockSlotConfig::default()
    };
    s2.target.exe_path = "app.exe".into();
    let competing_cfg = DockConfig {
        enabled: true,
        slots: vec![s1.clone(), s2],
        ..DockConfig::default()
    };
    let mut runtime = DockRuntime::new();
    runtime.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Left, true),
    );
    runtime.slots.insert(
        "s2".into(),
        ManagedSlotRuntime::new("s2", DockSide::Right, true),
    );
    let ownership = DockOwnershipRegistry::new();
    let cand1 = CandidateWindow {
        hwnd: 9301,
        pid: 4001,
        class: "AppClass".into(),
        process_path: "C:\\Apps\\app.exe".into(),
        title: "App 1".into(),
        rect: Rect::default(),
    };
    let selected = select_unambiguous_dock_matches(
        &competing_cfg,
        &mut runtime,
        &ownership,
        std::slice::from_ref(&cand1),
        Some("s1"),
        true,
    );
    assert!(
        selected.is_empty(),
        "targeted startup scan must not claim a window that also matches competing slot s2"
    );
    assert_eq!(runtime.slots["s1"].status, DockSlotStatus::CompetingSlots);
    assert_eq!(runtime.slots["s2"].status, DockSlotStatus::CompetingSlots);

    // Part 2: WindowShown with another matching visible window must be rejected as Ambiguous.
    let mut s1_reattach = s1;
    s1_reattach.auto_reattach = true;
    let single_cfg = DockConfig {
        enabled: true,
        slots: vec![s1_reattach],
        ..DockConfig::default()
    };
    let mut rt2 = DockRuntime::new();
    rt2.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Left, true),
    );
    let cand2 = CandidateWindow {
        hwnd: 9302,
        pid: 4002,
        class: "AppClass".into(),
        process_path: "C:\\Apps\\app.exe".into(),
        title: "App 2".into(),
        rect: Rect::default(),
    };
    assert!(
        !verify_window_shown_unambiguous_in_candidates(
            &single_cfg,
            &mut rt2,
            &ownership,
            "s1",
            cand2.clone(),
            &[cand1],
        ),
        "WindowShown must reject when another live window also matches the slot"
    );
    assert_eq!(rt2.slots["s1"].status, DockSlotStatus::Ambiguous);

    // Part 3: Unambiguous WindowShown succeeds when it is the sole matching window.
    let mut rt3 = DockRuntime::new();
    rt3.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Left, true),
    );
    assert!(verify_window_shown_unambiguous_in_candidates(
        &single_cfg,
        &mut rt3,
        &ownership,
        "s1",
        cand2,
        &[],
    ));
}

#[test]
fn reaudit_p1_shutdown_preserves_unresolved_ownership_and_drains_active_restores() {
    use super::shutdown::{run_shutdown_dock_release_with, ShutdownRestoreOps};

    let t0 = Instant::now();
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    runtime.applied_dock_global.restore_on_exit = false;

    let rect_restoring = Rect {
        x: 320,
        y: 0,
        w: 320,
        h: 1040,
    };
    let orig_restoring = OriginalWindowState::from_visible_rect(
        Rect {
            x: 200,
            y: 120,
            w: 800,
            h: 600,
        },
        false,
        false,
        false,
    );

    // 1. Quarantined slot s_quar (9401): must retain ownership + occupied_exclusions when !restore_on_exit.
    let mut s_quar = ManagedSlotRuntime::new("s_quar", DockSide::Left, true);
    s_quar.status = DockSlotStatus::Quarantined;
    s_quar.attached_identity = Some(test_identity(9401, 5001));
    s_quar.identity_epoch = 1;
    runtime.slots.insert("s_quar".into(), s_quar);
    runtime.occupied_exclusions.insert(
        "s_quar".into(),
        QuarantinedExclusion {
            slot_id: "s_quar".into(),
            side: DockSide::Left,
            extent_px: 320,
        },
    );
    ownership.claim_tentative(9401, "s_quar", false).unwrap();

    // 2. Idle attached slot s_idle (9402): safe to release when !restore_on_exit.
    let mut s_idle = ManagedSlotRuntime::new("s_idle", DockSide::Right, true);
    s_idle.status = DockSlotStatus::Attached;
    s_idle.attached_identity = Some(test_identity(9402, 5002));
    s_idle.identity_epoch = 2;
    runtime.slots.insert("s_idle".into(), s_idle);
    ownership.claim_tentative(9402, "s_idle", false).unwrap();

    // 3. Already-active DetachRestore on s_restoring (9403): must be drained even when !restore_on_exit.
    let mut s_rest = ManagedSlotRuntime::new("s_rest", DockSide::Left, true);
    s_rest.status = DockSlotStatus::Attached;
    s_rest.attached_identity = Some(test_identity(9403, 5003));
    s_rest.identity_epoch = 3;
    runtime.slots.insert("s_rest".into(), s_rest);
    runtime.original_states.insert((9403, 3), orig_restoring);
    ownership.claim_tentative(9403, "s_rest", false).unwrap();
    let _ = super::coordinator::detach_slot_with_kind(
        &mut runtime,
        "s_rest",
        RAW_1080P,
        rect_restoring,
        MoveKind::DetachRestore,
        t0,
    )
    .unwrap();

    struct DrainOps {
        now: Instant,
        orig_rect: Rect,
    }
    impl ShutdownRestoreOps for DrainOps {
        fn now(&self) -> Instant {
            self.now
        }
        fn sleep(&mut self, dur: Duration) {
            self.now += dur;
        }
        fn observe(&self, _hwnd: isize) -> Option<ObservedWindowState> {
            Some(ObservedWindowState::rect_only(self.orig_rect))
        }
        fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
            IdentityVerification::Match
        }
        fn dispatch_restore(
            &mut self,
            _hwnd: isize,
            _original: Option<&OriginalWindowState>,
            _target: Rect,
        ) {
        }
    }

    let mut ops = DrainOps {
        now: t0,
        orig_rect: orig_restoring.visible_rect,
    };
    let summary = run_shutdown_dock_release_with(&mut runtime, &mut ownership, RAW_1080P, &mut ops);

    assert!(
        ownership.is_dock_protected(9401),
        "quarantined HWND must keep ownership during !restore_on_exit shutdown"
    );
    assert!(
        runtime.occupied_exclusions.contains_key("s_quar"),
        "quarantined slot must retain occupied_exclusions during !restore_on_exit shutdown"
    );
    assert!(
        !ownership.is_dock_protected(9402),
        "idle attached HWND must be released during !restore_on_exit shutdown"
    );
    assert!(
        !ownership.is_dock_protected(9403),
        "already-active restore HWND must be verified and released during !restore_on_exit shutdown"
    );
    assert_eq!(summary.restored, 1);
    assert!(summary.skipped >= 1);
}

#[test]
fn reaudit_p1_visibility_and_reconcile_preserve_quarantined_exclusions() {
    use super::events::{handle_dock_reconcile, step_visibility_transitions};
    use super::PendingVisibilityTransition;
    use crate::core::config::DockConfig;
    use crate::core::contracts::commands::DockReconcileReasons;
    use crate::platform::win32::MoveSizeProbe;

    let t0 = Instant::now();
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let dock_cfg = DockConfig {
        enabled: true,
        ..DockConfig::default()
    };
    let q_rect = Rect {
        x: 0,
        y: 0,
        w: 360,
        h: 1040,
    };

    let mut slot = ManagedSlotRuntime::new("s1", DockSide::Left, true);
    slot.status = DockSlotStatus::Quarantined;
    slot.attached_identity = Some(test_identity(9501, 6001));
    slot.identity_epoch = 1;
    slot.pending_visibility = Some(PendingVisibilityTransition {
        expected_iconic: true,
        next_poll_at: t0,
        deadline: t0 + Duration::from_millis(600),
    });
    runtime.slots.insert("s1".into(), slot);
    runtime.occupied_exclusions.insert(
        "s1".into(),
        QuarantinedExclusion {
            slot_id: "s1".into(),
            side: DockSide::Left,
            extent_px: 360,
        },
    );
    ownership.claim_tentative(9501, "s1", false).unwrap();

    // 1. Visibility transition reporting iconic=true must NOT overwrite Quarantined or remove exclusion.
    let (_relayout, _changed) = step_visibility_transitions(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(50),
        |_| (true, false, true),
        |_| IdentityVerification::Match,
    );
    assert_eq!(runtime.slots["s1"].status, DockSlotStatus::Quarantined);
    assert!(
        runtime.occupied_exclusions.contains_key("s1"),
        "visibility transition must not remove quarantined exclusion"
    );

    // 2. Overflow recovery / reconcile reporting iconic=true must NOT overwrite Quarantined or remove exclusion.
    let (_drifted, _scan, _relayout, _changed) = handle_dock_reconcile(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        DockReconcileReasons {
            lifecycle_overflow: true,
            ..DockReconcileReasons::default()
        },
        t0 + Duration::from_millis(100),
        |_| Some(ObservedWindowState::new(q_rect, false, true, false)),
        |_| IdentityVerification::Match,
        |_| MoveSizeProbe::Unavailable,
    );
    assert_eq!(runtime.slots["s1"].status, DockSlotStatus::Quarantined);
    assert!(
        runtime.occupied_exclusions.contains_key("s1"),
        "reconcile/overflow recovery must not remove quarantined exclusion"
    );
}

#[test]
fn self_audit_p1_candidate_attach_filters_inactive_slots_and_rolls_back_on_failure() {
    use super::events::{attach_validated_dock_window, AttachAttemptOutcome};
    use crate::core::config::{DockConfig, DockSlotConfig};

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let now = Instant::now();

    // Seed last_requests with:
    // - s_watch: unattached Watching slot (600px Left)
    // - s_min: Minimized attached slot (600px Right)
    // - s_quar: Quarantined slot (300px Left) that ALSO has an occupied_exclusion
    // Without relayout-eligible filtering, 600 + 600 + 300 + 300 (exclusion) + 300 (candidate)
    // would exceed the 1920px display and falsely reject the candidate attach!
    let make_slot = |id: &str, side: DockSide, px: i32| DockSlotConfig {
        id: id.into(),
        enabled: true,
        side,
        size_value: px as f32,
        min_size_px: 120,
        max_size_px: 800,
        reserve_space: true,
        ..DockSlotConfig::default()
    };
    let s_watch = make_slot("s_watch", DockSide::Left, 600);
    let s_min = make_slot("s_min", DockSide::Right, 600);
    let s_quar = make_slot("s_quar", DockSide::Left, 300);
    let s_cand = make_slot("s_cand", DockSide::Right, 300);

    runtime.ensure_slot_and_request(&s_watch, RAW_1080P);
    runtime.ensure_slot_and_request(&s_min, RAW_1080P);
    runtime.ensure_slot_and_request(&s_quar, RAW_1080P);

    if let Some(s) = runtime.slots.get_mut("s_min") {
        s.attached_identity = Some(test_identity(9601, 7001));
        s.identity_epoch = 1;
        s.status = DockSlotStatus::Minimized;
    }
    if let Some(s) = runtime.slots.get_mut("s_quar") {
        s.attached_identity = Some(test_identity(9602, 7002));
        s.identity_epoch = 2;
        s.status = DockSlotStatus::Quarantined;
    }
    runtime.occupied_exclusions.insert(
        "s_quar".into(),
        QuarantinedExclusion {
            slot_id: "s_quar".into(),
            side: DockSide::Left,
            extent_px: 300,
        },
    );

    // Candidate s_cand (300px Right) + 300px Left exclusion leaves 1320px >= MIN_EFFECTIVE_W:
    // MUST succeed despite large unattached/minimized/quarantined entries in last_requests.
    let rect = runtime
        .validate_candidate_slot_attach(&s_cand, RAW_1080P)
        .expect("candidate attach must ignore unattached/minimized/quarantined last_requests");
    assert_eq!(rect.w, 300);
    assert_eq!(rect.x, RAW_1080P.x + RAW_1080P.w - 300);

    // Attaching into the quarantined/excluded slot itself must be rejected.
    assert!(runtime
        .validate_candidate_slot_attach(&s_quar, RAW_1080P)
        .is_err());

    // Rollback check: if bind_slot_window fails after ensure_slot_and_request
    // (e.g. tentative claim did not register ownership), last_requests and
    // transaction_identities must be cleanly rolled back.
    let dock_cfg = DockConfig {
        enabled: true,
        slots: vec![s_watch, s_min, s_quar, s_cand],
        ..DockConfig::default()
    };
    let outcome = attach_validated_dock_window(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        "s_cand",
        test_identity(9609, 7009),
        RAW_1080P,
        now,
        |_| IdentityVerification::Match,
        |_| {
            Some(OriginalWindowState::from_visible_rect(
                RAW_1080P, false, false, false,
            ))
        },
        |own, h, _sid| {
            // Simulate conflicting claim on another slot so `bind_slot_window` fails
            // after `ensure_slot_and_request` has mutated `last_requests`.
            let _ = own.claim_tentative(h, "s_watch", false);
            Ok(())
        },
        |own, h| own.release_hwnd(h),
        |_| RAW_1080P,
    );
    assert!(matches!(outcome, AttachAttemptOutcome::Rejected));
    assert!(
        !runtime.last_requests.iter().any(|r| r.slot_id == "s_cand"),
        "failed attach must roll back newly inserted last_requests entry"
    );
    assert!(
        !runtime
            .transaction_identities
            .values()
            .any(|(sid, _)| sid == "s_cand"),
        "failed attach must not leak transaction_identities"
    );
}

#[test]
fn self_audit_p1_p2_immediate_undock_guards_quarantine_prunes_maps_and_clears_topmost() {
    use super::events::{finalize_user_movesize, handle_dock_geometry_batch, UserMoveSizeOutcome};
    use crate::core::config::{DockConfig, DockSlotConfig};

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let now = Instant::now();

    let s1_cfg = DockSlotConfig {
        id: "s1".into(),
        enabled: true,
        side: DockSide::Left,
        size_value: 320.0,
        always_on_top: true,
        drag_to_undock: true,
        remember_floating_rect: true,
        ..DockSlotConfig::default()
    };
    let dock_cfg = DockConfig {
        enabled: true,
        slots: vec![s1_cfg.clone()],
        drag_undock_threshold_px: 48,
        ..DockConfig::default()
    };

    // Part 1: Quarantined slot must NOT be undocked or have its exclusion removed by finalize_user_movesize.
    let mut slot = ManagedSlotRuntime::new("s1", DockSide::Left, true);
    slot.status = DockSlotStatus::Quarantined;
    slot.attached_identity = Some(test_identity(9701, 7101));
    slot.identity_epoch = 1;
    slot.in_user_movesize = true;
    runtime.slots.insert("s1".into(), slot);
    runtime.occupied_exclusions.insert(
        "s1".into(),
        QuarantinedExclusion {
            slot_id: "s1".into(),
            side: DockSide::Left,
            extent_px: 320,
        },
    );
    ownership.claim_tentative(9701, "s1", false).unwrap();

    let far_rect = Rect {
        x: 600,
        y: 120,
        w: 400,
        h: 600,
    };
    assert!(finalize_user_movesize(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        "s1",
        far_rect,
    )
    .is_none());
    assert_eq!(runtime.slots["s1"].status, DockSlotStatus::Quarantined);
    assert!(runtime.occupied_exclusions.contains_key("s1"));
    assert!(ownership.is_dock_protected(9701));
    assert!(!runtime.slots["s1"].in_user_movesize);

    // Part 2: Idle attached slot with always_on_top=true and original was_topmost=false
    // -> drag-to-undock prunes in_flight_by_gen / transaction_identities / original_states
    //    AND queues HWND_NOTOPMOST clear.
    runtime.occupied_exclusions.remove("s1");
    runtime.applied_dock_slots.insert("s1".into(), s1_cfg);
    runtime.slots.get_mut("s1").unwrap().status = DockSlotStatus::Attached;
    runtime.capture_original_state_once(
        9701,
        1,
        OriginalWindowState::from_visible_rect(far_rect, false, false, false),
    );
    runtime.record_transaction_identity(9701, 1, "s1".into(), test_identity(9701, 7101));
    runtime.in_flight_by_gen.insert(
        1,
        vec![SlotDockReservation {
            slot_id: "s1".into(),
            side: DockSide::Left,
            extent_px: 320,
            gap_px: 0,
        }],
    );

    let outcome = finalize_user_movesize(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        "s1",
        far_rect,
    );
    assert!(matches!(
        outcome,
        Some(UserMoveSizeOutcome::Undocked { .. })
    ));
    assert!(!ownership.is_dock_protected(9701));
    assert!(runtime.in_flight_by_gen.is_empty());
    assert!(runtime.transaction_identities.is_empty());
    assert!(runtime.original_state(9701, 1).is_none());
    assert_eq!(
        runtime
            .take_pending_topmost_clears()
            .into_iter()
            .map(|c| c.identity.hwnd)
            .collect::<Vec<_>>(),
        vec![9701]
    );

    // Part 3: External maximize on an always_on_top slot (was_topmost=false) also prunes maps
    // and queues HWND_NOTOPMOST clear.
    let s2 = runtime.slots.get_mut("s1").unwrap();
    s2.attached_identity = Some(test_identity(9702, 7102));
    s2.identity_epoch = 2;
    s2.status = DockSlotStatus::Attached;
    s2.last_landed_rect = Some(Rect {
        x: 0,
        y: 0,
        w: 320,
        h: 1040,
    });
    runtime.capture_original_state_once(
        9702,
        2,
        OriginalWindowState::from_visible_rect(far_rect, false, false, false),
    );
    runtime.record_transaction_identity(9702, 2, "s1".into(), test_identity(9702, 7102));
    ownership.claim_tentative(9702, "s1", false).unwrap();

    let (_snap, changed) = handle_dock_geometry_batch(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        &[(9702, 2)],
        now,
        |_| Some(ObservedWindowState::new(RAW_1080P, true, false, true)),
    );
    assert!(changed);
    assert!(!ownership.is_dock_protected(9702));
    assert!(runtime.transaction_identities.is_empty());
    assert!(runtime.original_state(9702, 2).is_none());
    assert_eq!(
        runtime
            .take_pending_topmost_clears()
            .into_iter()
            .map(|c| c.identity.hwnd)
            .collect::<Vec<_>>(),
        vec![9702]
    );
}

#[test]
fn self_audit_p1_reconcile_live_docks_handles_target_change_busy_claim_and_minimized_apply() {
    use crate::api::commands::reconcile_live_docks_for_config;
    use crate::api::dock::coordinator::step_verifications;
    use crate::api::dock::events::{queue_busy_claim_retry, step_busy_claims};
    use crate::api::state::Inner;
    use crate::core::config::{default_config, DockConfig, DockSlotConfig};
    use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
    use std::sync::{Arc, OnceLock};

    let mut inner = Inner::new(default_config());
    let queue = Arc::new(NativeQueue::new());
    let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
    let (sse_stop_tx, _sse_stop_rx) = tokio::sync::watch::channel(false);
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        Arc::new(OnceLock::new()),
        sse_stop_tx,
    );
    let t0 = Instant::now();

    // Slot s1: attached to notepad.exe; Apply will change target to calc.exe.
    let mut s1_old = DockSlotConfig {
        id: "s1".into(),
        enabled: true,
        side: DockSide::Left,
        size_value: 300.0,
        ..DockSlotConfig::default()
    };
    s1_old.target.exe_path = "C:\\Windows\\notepad.exe".into();
    let mut s1_new = s1_old.clone();
    s1_new.target.exe_path = "C:\\Windows\\calc.exe".into();

    // Slot s2: unattached with a PendingBusyClaim during Apply.
    let mut s2_cfg = DockSlotConfig {
        id: "s2".into(),
        enabled: true,
        side: DockSide::Right,
        size_value: 280.0,
        ..DockSlotConfig::default()
    };
    s2_cfg.target.exe_path = "C:\\Tools\\slack.exe".into();

    // Slot s3: attached & Minimized; Apply updates its size_value to 360.0.
    let mut s3_old = DockSlotConfig {
        id: "s3".into(),
        enabled: true,
        side: DockSide::Right,
        size_value: 260.0,
        ..DockSlotConfig::default()
    };
    s3_old.target.exe_path = "C:\\Tools\\music.exe".into();
    let s3_new = DockSlotConfig {
        size_value: 360.0,
        ..s3_old.clone()
    };

    inner.dock_runtime.applied_dock_global = DockConfig {
        enabled: true,
        slots: vec![s1_old.clone(), s3_old.clone()],
        ..DockConfig::default()
    };
    inner
        .dock_runtime
        .applied_dock_slots
        .insert("s1".into(), s1_old.clone());
    inner
        .dock_runtime
        .applied_dock_slots
        .insert("s3".into(), s3_old.clone());

    let orig_s1 = Rect {
        x: 200,
        y: 120,
        w: 640,
        h: 480,
    };
    let mut rt_s1 = ManagedSlotRuntime::new("s1", DockSide::Left, true);
    rt_s1.attached_identity = Some(test_identity(9801, 7201));
    rt_s1.identity_epoch = 1;
    rt_s1.status = DockSlotStatus::Attached;
    rt_s1.last_landed_rect = Some(Rect {
        x: 0,
        y: 0,
        w: 300,
        h: 1040,
    });
    inner.dock_runtime.slots.insert("s1".into(), rt_s1);
    inner.dock_runtime.capture_original_state_once(
        9801,
        1,
        OriginalWindowState::from_visible_rect(orig_s1, false, false, false),
    );
    inner
        .dock_runtime
        .record_transaction_identity(9801, 1, "s1".into(), test_identity(9801, 7201));
    inner
        .dock_ownership
        .claim_tentative(9801, "s1", false)
        .unwrap();

    let mut rt_s3 = ManagedSlotRuntime::new("s3", DockSide::Right, true);
    rt_s3.attached_identity = Some(test_identity(9803, 7203));
    rt_s3.identity_epoch = 3;
    rt_s3.status = DockSlotStatus::Minimized;
    inner.dock_runtime.slots.insert("s3".into(), rt_s3);
    inner
        .dock_ownership
        .claim_tentative(9803, "s3", false)
        .unwrap();

    // Queue a PendingBusyClaim for s2 before Apply reconcile.
    queue_busy_claim_retry(
        &mut inner.dock_runtime,
        "s2".into(),
        s2_cfg.target.clone(),
        test_identity(9802, 7202),
        t0,
    );
    let next_dock = DockConfig {
        enabled: true,
        slots: vec![s1_new.clone(), s2_cfg.clone(), s3_new.clone()],
        ..DockConfig::default()
    };
    reconcile_live_docks_for_config(
        &mut inner, &notifier, &shutdown, &next_dock, false, t0, true,
    );

    // 1. Target change on s1 must enqueue DetachRestore and NOT promote calc.exe yet.
    assert!(
        inner.dock_runtime.is_hwnd_restoring(9801),
        "target change must enqueue DetachRestore for old window"
    );
    assert_eq!(
        inner.dock_runtime.applied_dock_slots["s1"].target.exe_path, s1_old.target.exe_path,
        "new target must not promote until old window restore settles"
    );

    // When the restore settles, applied_dock_slots["s1"] promotes to calc.exe and status becomes Watching.
    let settle_obs = ObservedWindowState::new(orig_s1, false, false, false);
    for step_idx in 1..=3 {
        let _ = step_verifications(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            RAW_1080P,
            t0 + Duration::from_millis(50 * step_idx),
            |_| Some(settle_obs),
            |_| IdentityVerification::Match,
        );
    }
    assert_eq!(
        inner.dock_runtime.applied_dock_slots["s1"].target.exe_path,
        s1_new.target.exe_path
    );
    assert_eq!(
        inner.dock_runtime.slots["s1"].status,
        DockSlotStatus::Watching
    );
    assert!(!inner.dock_ownership.is_dock_protected(9801));

    // 2. s2 with PendingBusyClaim must NOT be prematurely promoted into applied_dock_slots,
    //    and step_busy_claims must find s2 via pending_apply_slots.
    assert!(
        !inner.dock_runtime.applied_dock_slots.contains_key("s2"),
        "slot with PendingBusyClaim must not prematurely settle during Apply"
    );
    let match_cfg = inner.matching_dock_config();
    let busy_moves = step_busy_claims(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        &match_cfg,
        RAW_1080P,
        t0 + Duration::from_millis(120),
        |_| IdentityVerification::Match,
        |_| {
            Some(OriginalWindowState::from_visible_rect(
                orig_s1, false, false, false,
            ))
        },
        |own, h, sid| own.claim_tentative(h, sid, false),
        |own, h| own.release_hwnd(h),
        |_| orig_s1,
    );
    assert_eq!(
        busy_moves.len(),
        1,
        "step_busy_claims must attach newly staged pending_apply_slots entry"
    );

    // 3. Minimized slot s3 must settle into applied_dock_slots with its updated size_value.
    assert_eq!(
        inner.dock_runtime.applied_dock_slots["s3"].size_value,
        360.0
    );
    assert!(!inner.dock_runtime.pending_apply_slots.contains_key("s3"));
}

#[test]
fn self_audit_p1_handle_dock_reconcile_preserves_hidden_to_tray_minimized_slot() {
    use super::events::handle_dock_reconcile;
    use crate::core::config::DockConfig;
    use crate::core::contracts::commands::DockReconcileReasons;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let now = Instant::now();

    let mut slot = ManagedSlotRuntime::new("s1", DockSide::Left, true);
    slot.attached_identity = Some(test_identity(9901, 7301));
    slot.identity_epoch = 1;
    slot.status = DockSlotStatus::Minimized;
    runtime.slots.insert("s1".into(), slot);
    ownership.claim_tentative(9901, "s1", false).unwrap();

    // Window is hidden to tray: is_iconic == false, is_visible == false.
    let tray_hidden = ObservedWindowState::new(
        Rect {
            x: 0,
            y: 0,
            w: 320,
            h: 1040,
        },
        false,
        false,
        false,
    )
    .with_visibility(false);

    let (_drifted, _scan, relayout, changed) = handle_dock_reconcile(
        &mut runtime,
        &mut ownership,
        &DockConfig::default(),
        RAW_1080P,
        DockReconcileReasons {
            lifecycle_overflow: true,
            ..DockReconcileReasons::default()
        },
        now,
        |_| Some(tray_hidden),
        |_| IdentityVerification::Match,
        |_| crate::platform::win32::MoveSizeProbe::Inactive,
    );
    assert_eq!(
        runtime.slots["s1"].status,
        DockSlotStatus::Minimized,
        "hide-to-tray window must remain Minimized on reconcile"
    );
    assert!(!relayout);
    assert!(!changed);
}

#[test]
fn self_audit_p1_shutdown_dispatches_non_restore_retry_and_exits_fast_on_clamped_restore() {
    use super::coordinator::{bind_slot_window, enqueue_slot_move_with_epoch};
    use super::shutdown::{run_shutdown_dock_release_with, ShutdownRestoreOps};
    use std::cell::Cell;

    struct RetryAndClampShutdownOps {
        now: Cell<Instant>,
        retry_dispatches: usize,
        restore_dispatches: usize,
        clamped_mode: bool,
        orig_rect: Rect,
        dock_rect: Rect,
        clamped_rect: Rect,
    }

    impl ShutdownRestoreOps for RetryAndClampShutdownOps {
        fn now(&self) -> Instant {
            self.now.get()
        }
        fn sleep(&mut self, dur: Duration) {
            self.now.set(self.now.get() + dur);
        }
        fn observe(&self, _hwnd: isize) -> Option<ObservedWindowState> {
            if self.clamped_mode {
                let rect = if self.restore_dispatches > 0 {
                    self.clamped_rect
                } else {
                    self.dock_rect
                };
                return Some(ObservedWindowState::new(rect, false, false, false));
            }
            if self.restore_dispatches > 0 {
                Some(ObservedWindowState::new(
                    self.orig_rect,
                    false,
                    false,
                    false,
                ))
            } else if self.retry_dispatches > 0 {
                Some(ObservedWindowState::new(
                    self.dock_rect,
                    false,
                    false,
                    false,
                ))
            } else {
                // Non-restore move never settles on its own; shutdown must NEVER retry it.
                Some(ObservedWindowState::new(
                    Rect {
                        x: self.dock_rect.x + 20,
                        y: self.dock_rect.y,
                        w: self.dock_rect.w,
                        h: self.dock_rect.h,
                    },
                    false,
                    false,
                    false,
                ))
            }
        }
        fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
            IdentityVerification::Match
        }
        fn dispatch_restore(
            &mut self,
            _hwnd: isize,
            _original: Option<&OriginalWindowState>,
            _target: Rect,
        ) {
            self.restore_dispatches += 1;
        }
    }

    // Part 1: Active non-restore AttachOrRelayout is NEVER retried during shutdown;
    // shutdown waits within the bounded per-window budget and never dispatches a
    // non-restore move.
    let t0 = Instant::now();
    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::new();
    let orig_rect = Rect {
        x: 300,
        y: 120,
        w: 600,
        h: 500,
    };
    let dock_rect = Rect {
        x: 0,
        y: 0,
        w: 320,
        h: 1040,
    };
    rt.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Left, true),
    );
    own.claim_tentative(9951, "s1", false).unwrap();
    bind_slot_window(
        &mut rt,
        &mut own,
        "s1",
        test_identity(9951, 7401),
        OriginalWindowState::from_visible_rect(orig_rect, false, false, false),
        t0,
    )
    .unwrap();
    let epoch = rt.slots["s1"].identity_epoch;
    let _ = enqueue_slot_move_with_epoch(
        &mut rt,
        9951,
        orig_rect,
        dock_rect,
        dock_rect,
        Some(false),
        Some(false),
        Some(false),
        1,
        epoch,
        0,
        MoveKind::AttachOrRelayout,
        t0,
    );

    let mut ops = RetryAndClampShutdownOps {
        now: Cell::new(t0 + Duration::from_millis(45)),
        retry_dispatches: 0,
        restore_dispatches: 0,
        clamped_mode: false,
        orig_rect,
        dock_rect,
        clamped_rect: Rect::default(),
    };
    let summary = run_shutdown_dock_release_with(&mut rt, &mut own, RAW_1080P, &mut ops);
    assert_eq!(
        ops.retry_dispatches, 0,
        "shutdown must NEVER retry non-restore moves"
    );
    assert_eq!(summary.timed_out, 1);

    // Part 2: Clamped DetachRestore exits promptly as skipped (NOT timed_out).
    let mut rt2 = DockRuntime::new();
    let mut own2 = DockOwnershipRegistry::new();
    rt2.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Left, true),
    );
    own2.claim_tentative(9952, "s1", false).unwrap();
    bind_slot_window(
        &mut rt2,
        &mut own2,
        "s1",
        test_identity(9952, 7402),
        OriginalWindowState::from_visible_rect(orig_rect, false, false, false),
        t0,
    )
    .unwrap();
    let epoch2 = rt2.slots["s1"].identity_epoch;
    let _ = enqueue_slot_move_with_epoch(
        &mut rt2,
        9952,
        dock_rect,
        orig_rect,
        orig_rect,
        Some(false),
        Some(false),
        Some(false),
        0,
        epoch2,
        0,
        MoveKind::DetachRestore,
        t0,
    );
    // Simulate restore already on its final attempt so clamping resolves within 80ms
    // (well inside SHUTDOWN_PER_WINDOW_BUDGET) and proves shutdown exits promptly
    // on `MoveSettled { clamped: true }` instead of spinning until timeout.
    if let Some(active) = rt2.queue.active_mut(9952) {
        active.attempt = active.max_attempts;
    }
    let mut ops2 = RetryAndClampShutdownOps {
        now: Cell::new(t0),
        retry_dispatches: 0,
        restore_dispatches: 1,
        clamped_mode: true,
        orig_rect,
        dock_rect,
        clamped_rect: Rect {
            x: 300,
            y: 120,
            w: 750,
            h: 500,
        },
    };
    let summary2 = run_shutdown_dock_release_with(&mut rt2, &mut own2, RAW_1080P, &mut ops2);
    assert_eq!(summary2.skipped, 1);
    assert_eq!(summary2.timed_out, 0);
}

#[test]
fn self_audit_p2_auto_retile_respects_pending_queue_deferred_and_preserves_baseline() {
    use crate::api::commands::reconcile_auto_retile_if_settled;
    use crate::api::dock::DeferredTilingOp;
    use crate::api::state::Inner;
    use crate::core::config::{default_config, DockConfig};

    let mut inner = Inner::new(default_config());
    inner.layout_enabled = false;
    inner.dock_runtime.applied_dock_global = DockConfig {
        enabled: true,
        auto_retile_on_dock_change: true,
        ..DockConfig::default()
    };
    inner
        .dock_runtime
        .committed_reservations
        .push(SlotDockReservation {
            slot_id: "s1".into(),
            side: DockSide::Left,
            extent_px: 300,
            gap_px: 0,
        });

    let raw = inner.raw_work_area();
    // 1. While layout_enabled == false, must NOT consume last_retiled_effective_area.
    assert!(!reconcile_auto_retile_if_settled(&mut inner, raw));
    assert!(inner.dock_runtime.last_retiled_effective_area.is_none());

    // 2. While tiling is deferred, must NOT consume last_retiled_effective_area.
    inner.layout_enabled = true;
    inner.dock_runtime.tiling_deferred_for_relayout = true;
    assert!(!reconcile_auto_retile_if_settled(&mut inner, raw));
    assert!(inner.dock_runtime.last_retiled_effective_area.is_none());

    // 3. While ApplyProfile is queued, must NOT consume last_retiled_effective_area.
    inner.dock_runtime.tiling_deferred_for_relayout = false;
    inner.dock_runtime.deferred_tiling_op = Some(DeferredTilingOp::ApplyProfile {
        name: "default".into(),
        launch: false,
    });
    assert!(!reconcile_auto_retile_if_settled(&mut inner, raw));
    assert!(inner.dock_runtime.last_retiled_effective_area.is_none());

    // 4. Once settled and idle, queues Retile and records the new effective work area baseline.
    inner.dock_runtime.deferred_tiling_op = None;
    assert!(reconcile_auto_retile_if_settled(&mut inner, raw));
    assert_eq!(
        inner.dock_runtime.deferred_tiling_op,
        Some(DeferredTilingOp::Retile)
    );
    assert_eq!(
        inner.dock_runtime.last_retiled_effective_area,
        Some(Rect {
            x: raw.x + 300,
            y: raw.y,
            w: raw.w - 300,
            h: raw.h,
        })
    );
}

#[test]
fn reaudit9b_p1_target_change_during_unfinished_apply_purges_busy_claim_and_detaches_old_window() {
    use crate::api::commands::reconcile_live_docks_for_config;
    use crate::api::dock::coordinator::bind_slot_window;
    use crate::api::dock::events::{queue_busy_claim_retry, step_busy_claims};
    use crate::api::state::Inner;
    use crate::core::config::{default_config, DockConfig, DockSlotConfig, DockTargetSpec};
    use crate::platform::native::{
        HwndSend, NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle,
    };
    use std::sync::{Arc, OnceLock};

    let t0 = Instant::now();
    let mut inner = Inner::new(default_config());
    let queue = Arc::new(NativeQueue::new());
    let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
    let (sse_stop_tx, _sse_stop_rx) = tokio::sync::watch::channel(false);
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        Arc::new(OnceLock::<HwndSend>::new()),
        sse_stop_tx,
    );

    let s1_a = DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Left,
        enabled: true,
        size_value: 320.0,
        target: DockTargetSpec {
            exe_path: "notepad.exe".into(),
            ..DockTargetSpec::default()
        },
        ..DockSlotConfig::default()
    };
    let s2_a = DockSlotConfig {
        id: "s2".into(),
        side: DockSide::Right,
        enabled: true,
        size_value: 320.0,
        target: DockTargetSpec {
            exe_path: "alpha.exe".into(),
            ..DockTargetSpec::default()
        },
        ..DockSlotConfig::default()
    };
    let cfg_a = DockConfig {
        enabled: true,
        slots: vec![s1_a.clone(), s2_a.clone()],
        ..DockConfig::default()
    };
    // Apply #1 begins (unsettled: applied_dock_slots is STILL empty).
    let _ep1 = inner.begin_dock_apply_epoch(&cfg_a);
    let raw = inner.raw_work_area();
    let _ = inner.dock_runtime.ensure_slot_and_request(&s1_a, raw);
    let _ = inner.dock_runtime.ensure_slot_and_request(&s2_a, raw);

    // s1 binds notepad.exe under Apply #1 (before Apply #1 settles into applied_dock_slots).
    inner
        .dock_ownership
        .claim_tentative(9961, "s1", false)
        .unwrap();
    bind_slot_window(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        "s1",
        test_identity(9961, 7501),
        OriginalWindowState::from_visible_rect(raw, false, false, false),
        t0,
    )
    .unwrap();
    inner.dock_runtime.slots.get_mut("s1").unwrap().bound_target = Some(s1_a.target.clone());

    // s2 queues a PendingBusyClaim for alpha.exe under Apply #1.
    queue_busy_claim_retry(
        &mut inner.dock_runtime,
        "s2".into(),
        s2_a.target.clone(),
        test_identity(9962, 7502),
        t0,
    );
    assert_eq!(inner.dock_runtime.busy_claims.len(), 1);

    // Apply #2 changes BOTH s1 (notepad -> calc) and s2 (alpha -> beta) BEFORE Apply #1 settles.
    let mut s1_b = s1_a.clone();
    s1_b.target.exe_path = "calc.exe".into();
    let mut s2_b = s2_a.clone();
    s2_b.target.exe_path = "beta.exe".into();
    let cfg_b = DockConfig {
        enabled: true,
        slots: vec![s1_b.clone(), s2_b.clone()],
        ..DockConfig::default()
    };
    reconcile_live_docks_for_config(&mut inner, &notifier, &shutdown, &cfg_b, false, t0, true);

    assert!(
        inner.dock_runtime.busy_claims.is_empty(),
        "Apply #2 target change must purge stale PendingBusyClaim for s2 (alpha.exe)"
    );
    assert!(
        inner.dock_runtime.is_hwnd_restoring(9961),
        "Apply #2 target change during unfinished Apply #1 must detach old bound notepad window"
    );

    // Defense-in-depth: even if a stale-target PendingBusyClaim reaches step_busy_claims,
    // it is dropped without ever attaching the wrong window.
    queue_busy_claim_retry(
        &mut inner.dock_runtime,
        "s2".into(),
        s2_a.target.clone(),
        test_identity(9963, 7503),
        t0,
    );
    let moves = step_busy_claims(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        &cfg_b,
        raw,
        t0 + Duration::from_millis(60),
        |_| IdentityVerification::Match,
        |_| {
            Some(OriginalWindowState::from_visible_rect(
                raw, false, false, false,
            ))
        },
        |own, h, sid| own.claim_tentative(h, sid, false),
        |own, h| own.release_hwnd(h),
        |_| raw,
    );
    assert!(moves.is_empty());
    assert!(!inner.dock_ownership.is_dock_protected(9963));
    assert!(inner.dock_runtime.busy_claims.is_empty());
}

#[test]
fn reaudit9b_p1_attach_claims_exclusive_ownership_before_capturing_original_state() {
    use super::events::{attach_validated_dock_window, AttachAttemptOutcome};
    use crate::core::config::{DockConfig, DockSlotConfig};
    use std::cell::{Cell, RefCell};

    let t0 = Instant::now();
    let slot_cfg = DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Right,
        enabled: true,
        size_value: 360.0,
        ..DockSlotConfig::default()
    };
    let dock_cfg = DockConfig {
        enabled: true,
        slots: vec![slot_cfg],
        ..DockConfig::default()
    };
    let orig_rect = Rect {
        x: 200,
        y: 120,
        w: 800,
        h: 600,
    };

    // Case 1: Successful attach must claim exclusive ownership BEFORE capturing OriginalWindowState.
    let order = RefCell::new(Vec::<&'static str>::new());
    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::new();
    rt.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Right, true),
    );
    let outcome = attach_validated_dock_window(
        &mut rt,
        &mut own,
        &dock_cfg,
        "s1",
        test_identity(9971, 7601),
        RAW_1080P,
        t0,
        |_| {
            order.borrow_mut().push("verify");
            IdentityVerification::Match
        },
        |_| {
            order.borrow_mut().push("capture");
            Some(OriginalWindowState::from_visible_rect(
                orig_rect, false, false, false,
            ))
        },
        |o, h, sid| {
            order.borrow_mut().push("claim");
            o.claim_tentative(h, sid, false)
        },
        |o, h| o.release_hwnd(h),
        |_| orig_rect,
    );
    assert!(matches!(outcome, AttachAttemptOutcome::Attached(_)));
    assert_eq!(
        *order.borrow(),
        vec!["verify", "claim", "verify", "capture"],
        "must verify -> claim exclusive ownership -> post-claim verify -> capture OriginalWindowState"
    );

    // Case 2: Busy claim must NEVER call capture_original.
    let capture_called = Cell::new(false);
    let mut rt2 = DockRuntime::new();
    let mut own2 = DockOwnershipRegistry::new();
    rt2.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Right, true),
    );
    let outcome2 = attach_validated_dock_window(
        &mut rt2,
        &mut own2,
        &dock_cfg,
        "s1",
        test_identity(9972, 7602),
        RAW_1080P,
        t0,
        |_| IdentityVerification::Match,
        |_| {
            capture_called.set(true);
            Some(OriginalWindowState::from_visible_rect(
                orig_rect, false, false, false,
            ))
        },
        |_, _, _| Err("native_mutation_in_progress".into()),
        |o, h| o.release_hwnd(h),
        |_| orig_rect,
    );
    assert_eq!(outcome2, AttachAttemptOutcome::BusyRetry);
    assert!(!capture_called.get());

    // Case 3: Capture failure under ownership must release ownership and reject (no fabricated rect).
    let mut rt3 = DockRuntime::new();
    let mut own3 = DockOwnershipRegistry::new();
    rt3.slots.insert(
        "s1".into(),
        ManagedSlotRuntime::new("s1", DockSide::Right, true),
    );
    let outcome3 = attach_validated_dock_window(
        &mut rt3,
        &mut own3,
        &dock_cfg,
        "s1",
        test_identity(9973, 7603),
        RAW_1080P,
        t0,
        |_| IdentityVerification::Match,
        |_| None,
        |o, h, sid| o.claim_tentative(h, sid, false),
        |o, h| o.release_hwnd(h),
        |_| orig_rect,
    );
    assert_eq!(outcome3, AttachAttemptOutcome::Rejected);
    assert!(!own3.is_dock_protected(9973));
}

#[test]
fn reaudit9b_p1_overflow_recovery_fails_closed_on_identity_query_failure() {
    use super::events::handle_dock_reconcile;
    use crate::core::config::{DockConfig, DockSlotConfig};
    use crate::core::contracts::commands::DockReconcileReasons;
    use crate::platform::win32::MoveSizeProbe;

    let t0 = Instant::now();
    let dock_rect = Rect {
        x: 0,
        y: 0,
        w: 320,
        h: 1040,
    };
    let drifted_rect = Rect {
        x: 120,
        y: 40,
        w: 320,
        h: 1040,
    };
    let dock_cfg = DockConfig {
        enabled: true,
        slots: vec![DockSlotConfig {
            id: "s1".into(),
            side: DockSide::Left,
            enabled: true,
            size_value: 320.0,
            ..DockSlotConfig::default()
        }],
        ..DockConfig::default()
    };

    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::new();
    let mut slot = ManagedSlotRuntime::new("s1", DockSide::Left, true);
    slot.attached_identity = Some(test_identity(9981, 7701));
    slot.identity_epoch = 1;
    slot.status = DockSlotStatus::Attached;
    slot.last_landed_rect = Some(dock_rect);
    slot.in_user_movesize = true;
    rt.slots.insert("s1".into(), slot);
    rt.committed_reservations.push(SlotDockReservation {
        slot_id: "s1".into(),
        side: DockSide::Left,
        extent_px: 320,
        gap_px: 0,
    });
    own.claim_tentative(9981, "s1", false).unwrap();

    // 1. lifecycle_overflow + drag_recovery with QueryFailure must NOT mutate visibility or movesize.
    let (drifted, _scan, relayout, changed) = handle_dock_reconcile(
        &mut rt,
        &mut own,
        &dock_cfg,
        RAW_1080P,
        DockReconcileReasons {
            lifecycle_overflow: true,
            drag_recovery: true,
            geometry_overflow: false,
            startup_hook_ready: false,
        },
        t0,
        |_| Some(ObservedWindowState::new(drifted_rect, true, false, false)),
        |_| IdentityVerification::QueryFailure,
        |_| MoveSizeProbe::Inactive,
    );
    assert!(drifted.is_empty());
    assert!(!relayout);
    assert!(!changed);
    assert_eq!(rt.slots["s1"].status, DockSlotStatus::Attached);
    assert!(rt.slots["s1"].in_user_movesize);
    assert_eq!(rt.committed_reservations.len(), 1);

    // 2. geometry_overflow with QueryFailure must NOT flag drift or mutate slot state.
    rt.slots.get_mut("s1").unwrap().in_user_movesize = false;
    let (drifted2, _scan2, relayout2, changed2) = handle_dock_reconcile(
        &mut rt,
        &mut own,
        &dock_cfg,
        RAW_1080P,
        DockReconcileReasons {
            lifecycle_overflow: false,
            drag_recovery: false,
            geometry_overflow: true,
            startup_hook_ready: false,
        },
        t0,
        |_| Some(ObservedWindowState::new(drifted_rect, false, false, false)),
        |_| IdentityVerification::QueryFailure,
        |_| MoveSizeProbe::Inactive,
    );
    assert!(drifted2.is_empty());
    assert!(!relayout2);
    assert!(!changed2);
    assert_eq!(rt.slots["s1"].status, DockSlotStatus::Attached);
}

#[test]
fn reaudit9b_p1_shutdown_reconciles_quarantine_before_releasing() {
    use super::coordinator::{bind_slot_window, enqueue_slot_move_with_epoch};
    use super::shutdown::{run_shutdown_dock_release_with, ShutdownRestoreOps};
    use std::cell::Cell;

    struct QuarantineShutdownOps {
        now: Cell<Instant>,
        id_result: IdentityVerification,
        observed_before_restore: Rect,
        orig_rect: Rect,
        restore_dispatches: usize,
    }

    impl ShutdownRestoreOps for QuarantineShutdownOps {
        fn now(&self) -> Instant {
            self.now.get()
        }
        fn sleep(&mut self, dur: Duration) {
            self.now.set(self.now.get() + dur);
        }
        fn observe(&self, _hwnd: isize) -> Option<ObservedWindowState> {
            let rect = if self.restore_dispatches > 0 {
                self.orig_rect
            } else {
                self.observed_before_restore
            };
            Some(ObservedWindowState::new(rect, false, false, false))
        }
        fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
            self.id_result
        }
        fn dispatch_restore(
            &mut self,
            _hwnd: isize,
            _original: Option<&OriginalWindowState>,
            _target: Rect,
        ) {
            self.restore_dispatches += 1;
        }
    }

    let t0 = Instant::now();
    let orig_rect = Rect {
        x: 200,
        y: 120,
        w: 600,
        h: 500,
    };
    let dock_rect = Rect {
        x: 0,
        y: 0,
        w: 320,
        h: 1040,
    };
    let diverged_rect = Rect {
        x: 60,
        y: 60,
        w: 320,
        h: 1040,
    };

    let make_quarantined = |hwnd: isize, pid: u32| {
        let mut rt = DockRuntime::new();
        let mut own = DockOwnershipRegistry::new();
        rt.slots.insert(
            "s1".into(),
            ManagedSlotRuntime::new("s1", DockSide::Left, true),
        );
        own.claim_tentative(hwnd, "s1", false).unwrap();
        bind_slot_window(
            &mut rt,
            &mut own,
            "s1",
            test_identity(hwnd, pid),
            OriginalWindowState::from_visible_rect(orig_rect, false, false, false),
            t0,
        )
        .unwrap();
        let epoch = rt.slots["s1"].identity_epoch;
        let _ = enqueue_slot_move_with_epoch(
            &mut rt,
            hwnd,
            orig_rect,
            dock_rect,
            dock_rect,
            Some(false),
            Some(false),
            Some(false),
            1,
            epoch,
            0,
            MoveKind::AttachOrRelayout,
            t0,
        );
        // Drive active move past timeout into Quarantine, with next check scheduled in the future.
        let _ = step_verifications(
            &mut rt,
            &mut own,
            RAW_1080P,
            t0 + Duration::from_millis(700),
            |_| Some(ObservedWindowState::new(orig_rect, false, false, false)),
            |_| IdentityVerification::Match,
        );
        assert!(rt.queue.is_quarantined(hwnd));
        rt.schedule_quarantine_check(t0 + Duration::from_secs(60));
        (rt, own)
    };

    // Case A: Quarantined window settled at dock_rect -> shutdown reconciles quarantine,
    // unquarantines it, and restores it cleanly!
    {
        let (mut rt, mut own) = make_quarantined(9991, 7801);
        let mut ops = QuarantineShutdownOps {
            now: Cell::new(t0 + Duration::from_millis(710)),
            id_result: IdentityVerification::Match,
            observed_before_restore: dock_rect,
            orig_rect,
            restore_dispatches: 0,
        };
        let summary = run_shutdown_dock_release_with(&mut rt, &mut own, RAW_1080P, &mut ops);
        assert_eq!(summary.restored, 1);
        assert_eq!(summary.skipped, 0);
        assert!(!own.is_dock_protected(9991));
    }

    // Case B: Quarantined window disappeared -> shutdown reconciliation cleans it up!
    {
        let (mut rt, mut own) = make_quarantined(9992, 7802);
        let mut ops = QuarantineShutdownOps {
            now: Cell::new(t0 + Duration::from_millis(710)),
            id_result: IdentityVerification::ConfirmedGoneOrReplaced,
            observed_before_restore: diverged_rect,
            orig_rect,
            restore_dispatches: 0,
        };
        let summary = run_shutdown_dock_release_with(&mut rt, &mut own, RAW_1080P, &mut ops);
        assert_eq!(summary.confirmed_gone, 1);
        assert_eq!(summary.skipped, 0);
        assert!(!own.is_dock_protected(9992));
    }

    // Case C: Quarantined window remains diverged -> stays protected & skipped!
    {
        let (mut rt, mut own) = make_quarantined(9993, 7803);
        let mut ops = QuarantineShutdownOps {
            now: Cell::new(t0 + Duration::from_millis(710)),
            id_result: IdentityVerification::Match,
            observed_before_restore: diverged_rect,
            orig_rect,
            restore_dispatches: 0,
        };
        let summary = run_shutdown_dock_release_with(&mut rt, &mut own, RAW_1080P, &mut ops);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.restored, 0);
        assert!(own.is_dock_protected(9993));
    }
}

#[test]
fn reaudit9b_work_area_change_preserves_pending_apply_slot_config_and_removals() {
    use crate::api::state::Inner;
    use crate::core::config::{default_config, DockConfig, DockSizeUnit, DockSlotConfig};

    let mut inner = Inner::new(default_config());
    let s1_settled = DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Left,
        enabled: true,
        size_unit: DockSizeUnit::Percent,
        size_value: 20.0,
        min_size_px: 200,
        max_size_px: 1200,
        ..DockSlotConfig::default()
    };
    let s2_settled = DockSlotConfig {
        id: "s2".into(),
        side: DockSide::Right,
        enabled: true,
        size_unit: DockSizeUnit::Px,
        size_value: 300.0,
        ..DockSlotConfig::default()
    };
    let settled_cfg = DockConfig {
        enabled: true,
        slots: vec![s1_settled.clone(), s2_settled.clone()],
        ..DockConfig::default()
    };
    inner.dock_runtime.applied_dock_global = settled_cfg.clone();
    inner
        .dock_runtime
        .applied_dock_slots
        .insert("s1".into(), s1_settled.clone());
    inner
        .dock_runtime
        .applied_dock_slots
        .insert("s2".into(), s2_settled.clone());
    let _ = inner
        .dock_runtime
        .ensure_slot_and_request(&s1_settled, RAW_1080P);
    let _ = inner
        .dock_runtime
        .ensure_slot_and_request(&s2_settled, RAW_1080P);

    // Stage an unsettled Apply epoch: s1 changes 20% -> 30%, s2 is removed.
    let mut s1_pending = s1_settled;
    s1_pending.size_value = 30.0;
    let next_cfg = DockConfig {
        enabled: true,
        slots: vec![s1_pending],
        ..DockConfig::default()
    };
    let _epoch = inner.begin_dock_apply_epoch(&next_cfg);
    inner
        .dock_runtime
        .last_requests
        .retain(|r| r.slot_id != "s2");

    // Work-area resize arrives while Apply epoch is still unsettled.
    let raw_1440p = Rect {
        x: 0,
        y: 0,
        w: 2560,
        h: 1400,
    };
    let applied_cfg = inner.applied_dock_config();
    inner
        .dock_runtime
        .refresh_slot_requests_for_work_area(&applied_cfg, raw_1440p);

    let req_s1 = inner
        .dock_runtime
        .last_requests
        .iter()
        .find(|r| r.slot_id == "s1")
        .expect("s1 request preserved");
    assert_eq!(
        req_s1.requested_px, 768,
        "work-area refresh must preserve pending Apply 30% of 2560 (768px), not stale settled 20% (512px)"
    );
    assert!(
        !inner
            .dock_runtime
            .last_requests
            .iter()
            .any(|r| r.slot_id == "s2"),
        "work-area refresh must not re-add slot pending Apply removal"
    );
}

#[test]
fn reaudit0e_p1_failed_attachment_and_launch_never_promote_rejected_apply_config() {
    use crate::api::commands::{
        finalize_unattached_apply_slot_outcome, reconcile_live_docks_for_config,
    };
    use crate::api::state::Inner;
    use crate::core::config::{default_config, DockConfig, DockSlotConfig, DockTargetSpec};
    use crate::platform::native::{
        HwndSend, NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle,
    };
    use std::sync::Arc;

    let t0 = Instant::now();
    let mut cfg = default_config();
    let mut s1_old = DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Left,
        enabled: true,
        size_value: 20.0,
        auto_launch_on_startup: true,
        ..DockSlotConfig::default()
    };
    s1_old.target = DockTargetSpec {
        exe_path: "old_app.exe".into(),
        ..DockTargetSpec::default()
    };
    cfg.dock = DockConfig {
        enabled: true,
        slots: vec![s1_old.clone()],
        ..DockConfig::default()
    };

    let mut inner = Inner::new(cfg);
    let raw = inner.raw_work_area();
    inner
        .dock_runtime
        .applied_dock_slots
        .insert("s1".into(), s1_old.clone());
    let _ = inner.dock_runtime.ensure_slot_and_request(&s1_old, raw);

    // Part 1: Failed attachment (`ExistingBlocked`) during Apply must NOT promote candidate config.
    let mut s1_bad_attach = s1_old.clone();
    s1_bad_attach.size_value = 40.0;
    s1_bad_attach.target.exe_path = "blocked_app.exe".into();
    let cfg_bad_attach = DockConfig {
        enabled: true,
        slots: vec![s1_bad_attach.clone()],
        ..DockConfig::default()
    };
    let epoch1 = inner.begin_dock_apply_epoch(&cfg_bad_attach);
    let _ = inner
        .dock_runtime
        .ensure_slot_and_request(&s1_bad_attach, raw);
    finalize_unattached_apply_slot_outcome(&mut inner.dock_runtime, "s1", raw, epoch1, true);
    assert_eq!(
        inner.dock_runtime.applied_dock_slots["s1"].target.exe_path, "old_app.exe",
        "rejected attachment must retain prior applied_dock_slots entry"
    );
    assert!(
        !inner.dock_runtime.pending_apply_slots.contains_key("s1"),
        "failed Apply slot must be cleared from pending_apply_slots"
    );

    // Part 2: Failed launch in `reconcile_live_docks_for_config` must NOT promote candidate config.
    let mut s1_bad_launch = s1_old;
    s1_bad_launch.size_value = 35.0;
    s1_bad_launch.target.exe_path = "Z:\\__zoneflow_nonexistent_dir__\\missing_app.exe".into();
    let cfg_bad_launch = DockConfig {
        enabled: true,
        slots: vec![s1_bad_launch],
        ..DockConfig::default()
    };
    let queue = Arc::new(NativeQueue::new());
    let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
    let (sse_stop_tx, _sse_stop_rx) = tokio::sync::watch::channel(false);
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        Arc::new(std::sync::OnceLock::<HwndSend>::new()),
        sse_stop_tx,
    );
    reconcile_live_docks_for_config(
        &mut inner,
        &notifier,
        &shutdown,
        &cfg_bad_launch,
        true,
        t0,
        true,
    );
    assert_eq!(
        inner.dock_runtime.applied_dock_slots["s1"].target.exe_path, "old_app.exe",
        "failed launch during Apply must NOT promote rejected config"
    );
    assert!(
        inner.dock_runtime.slots["s1"].last_error.is_some(),
        "failed launch must record last_error"
    );
}

#[test]
fn reaudit0e_p1_minimize_during_active_transaction_is_preserved_and_applied_on_settle() {
    use super::coordinator::step_verifications;
    use super::events::{handle_dock_lifecycle_batch, step_visibility_transitions};
    use crate::core::config::DockConfig;
    use crate::core::contracts::commands::DockLifecycleEvent;
    use crate::core::dock::PendingMove;

    let t0 = Instant::now();
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let dock_cfg = DockConfig {
        enabled: true,
        ..DockConfig::default()
    };
    let id = test_identity(9501, 6101);
    let epoch = runtime.next_identity_epoch();
    let target_rect = Rect {
        x: 0,
        y: 0,
        w: 320,
        h: 1040,
    };

    let mut slot = ManagedSlotRuntime::new("s1", DockSide::Left, true);
    slot.status = DockSlotStatus::RelayoutInFlight;
    slot.attached_identity = Some(id.clone());
    slot.identity_epoch = epoch;
    runtime.slots.insert("s1".into(), slot);
    runtime
        .transaction_identities
        .insert((9501, epoch), ("s1".into(), id.clone()));
    runtime.committed_reservations.push(SlotDockReservation {
        slot_id: "s1".into(),
        side: DockSide::Left,
        extent_px: 320,
        gap_px: 0,
    });
    ownership.claim_tentative(9501, "s1", false).unwrap();

    let tx_id = runtime.next_tx_id();
    let mut mv = PendingMove::new(tx_id, 9501, target_rect, target_rect, target_rect, t0, 3);
    mv.identity_epoch = epoch;
    mv.layout_generation = 1;
    mv.deadline = t0 + Duration::from_secs(2);
    let _ = runtime.queue.enqueue(mv);

    // MinimizeStart arrives while the AttachOrRelayout transaction is still active.
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MinimizeStart {
            hwnd: 9501,
            binding_epoch: epoch,
        }],
        t0 + Duration::from_millis(10),
        |_| Some(ObservedWindowState::rect_only(target_rect)),
        |_| IdentityVerification::Match,
    );
    assert!(runtime.slots["s1"].pending_visibility.is_some());

    // Visibility poll fires while transaction is active (even past the original 600 ms deadline):
    // must NOT clear pending_visibility and must NOT mutate slot status while active.
    let (rel1, ch1) = step_visibility_transitions(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(700),
        |_| (true, true, true),
        |_| IdentityVerification::Match,
    );
    assert!(!rel1 && !ch1);
    assert!(
        runtime.slots["s1"].pending_visibility.is_some(),
        "minimize event must NOT be discarded while an active transaction is in flight"
    );
    assert_ne!(runtime.slots["s1"].status, DockSlotStatus::Minimized);

    // Now the active transaction lands (2 stable reads) and settles.
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(710),
        |_| Some(ObservedWindowState::rect_only(target_rect)),
        |_| IdentityVerification::Match,
    );
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(740),
        |_| Some(ObservedWindowState::rect_only(target_rect)),
        |_| IdentityVerification::Match,
    );
    assert!(runtime.queue.active(9501).is_none());

    // Next visibility poll applies the preserved minimize transition cleanly.
    let (rel2, ch2) = step_visibility_transitions(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_millis(780),
        |_| (true, true, true),
        |_| IdentityVerification::Match,
    );
    assert!(rel2 && ch2);
    assert_eq!(runtime.slots["s1"].status, DockSlotStatus::Minimized);
    assert!(runtime.slots["s1"].pending_visibility.is_none());
    assert!(runtime.committed_reservations.is_empty());
}

#[test]
fn reaudit0e_p1_shutdown_never_dispatches_or_retries_restore_when_restore_on_exit_false() {
    use super::shutdown::{run_shutdown_dock_release_with, ShutdownRestoreOps};

    let t0 = Instant::now();
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    runtime.applied_dock_global.restore_on_exit = false;

    let docked_rect = Rect {
        x: 0,
        y: 0,
        w: 320,
        h: 1040,
    };
    let orig_state = OriginalWindowState::from_visible_rect(
        Rect {
            x: 200,
            y: 120,
            w: 800,
            h: 600,
        },
        false,
        false,
        false,
    );

    let mut slot = ManagedSlotRuntime::new("s_rest", DockSide::Left, true);
    slot.status = DockSlotStatus::Attached;
    slot.attached_identity = Some(test_identity(9601, 6201));
    slot.identity_epoch = 1;
    runtime.slots.insert("s_rest".into(), slot);
    runtime.original_states.insert((9601, 1), orig_state);
    ownership.claim_tentative(9601, "s_rest", false).unwrap();

    // Enqueue an active DetachRestore whose observed rect moved away from docked_rect
    // to a wrong rect (not orig_state.visible_rect -> step_verifications emits RetryMove).
    let wrong_landed_rect = Rect {
        x: 120,
        y: 80,
        w: 800,
        h: 600,
    };
    let _ = super::coordinator::detach_slot_with_kind(
        &mut runtime,
        "s_rest",
        RAW_1080P,
        docked_rect,
        MoveKind::DetachRestore,
        t0,
    )
    .unwrap();

    struct NoRetryOps {
        now: Instant,
        observed_rect: Rect,
        dispatch_restore_calls: usize,
    }
    impl ShutdownRestoreOps for NoRetryOps {
        fn now(&self) -> Instant {
            self.now
        }
        fn sleep(&mut self, dur: Duration) {
            self.now += dur;
        }
        fn observe(&self, _hwnd: isize) -> Option<ObservedWindowState> {
            Some(ObservedWindowState::rect_only(self.observed_rect))
        }
        fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
            IdentityVerification::Match
        }
        fn dispatch_restore(
            &mut self,
            _hwnd: isize,
            _original: Option<&OriginalWindowState>,
            _target: Rect,
        ) {
            self.dispatch_restore_calls += 1;
        }
    }

    let mut ops = NoRetryOps {
        now: t0,
        observed_rect: wrong_landed_rect,
        dispatch_restore_calls: 0,
    };
    let summary = run_shutdown_dock_release_with(&mut runtime, &mut ownership, RAW_1080P, &mut ops);

    assert_eq!(
        ops.dispatch_restore_calls, 0,
        "shutdown MUST NEVER dispatch or retry restores when restore_on_exit == false"
    );
    assert!(summary.skipped >= 1);
    assert!(
        ownership.is_dock_protected(9601),
        "unresolved active restore must preserve ownership rather than dropping serialization"
    );
}

#[test]
fn reaudit0e_p2_startup_only_slot_ineligible_after_startup_and_watching_show_clears() {
    use super::events::{evaluate_window_shown_for_dock, WindowShownDecision};
    use crate::api::commands::select_unambiguous_dock_matches;
    use crate::core::config::{DockConfig, DockSlotConfig, DockTargetSpec};
    use crate::core::engine_core::CandidateWindow;

    let slot_cfg = DockSlotConfig {
        id: "s_startup_only".into(),
        side: DockSide::Left,
        enabled: true,
        auto_attach_on_startup: true,
        auto_launch_on_startup: false,
        auto_reattach: false,
        target: DockTargetSpec {
            exe_path: "startup_app.exe".into(),
            ..DockTargetSpec::default()
        },
        ..DockSlotConfig::default()
    };
    let dock_cfg = DockConfig {
        enabled: true,
        slots: vec![slot_cfg],
        ..DockConfig::default()
    };
    let mut runtime = DockRuntime::new();
    runtime.slots.insert(
        "s_startup_only".into(),
        ManagedSlotRuntime::new("s_startup_only", DockSide::Left, true),
    );
    let ownership = DockOwnershipRegistry::new();
    let cand = CandidateWindow {
        hwnd: 9701,
        pid: 6301,
        class: "StartupClass".into(),
        process_path: "C:\\Apps\\startup_app.exe".into(),
        title: "Startup App".into(),
        rect: RAW_1080P,
    };

    // During startup scan (`include_startup_only = true`), startup-only slot IS eligible.
    let during_startup = select_unambiguous_dock_matches(
        &dock_cfg,
        &mut runtime,
        &ownership,
        std::slice::from_ref(&cand),
        None,
        true,
    );
    assert_eq!(during_startup, vec![("s_startup_only".into(), 9701)]);

    // After startup completes (`include_startup_only = false`, no startup_match_deadline):
    // startup-only slot is NOT eligible for scans, WindowShown, or watching_show.
    let post_startup = select_unambiguous_dock_matches(
        &dock_cfg,
        &mut runtime,
        &ownership,
        std::slice::from_ref(&cand),
        None,
        false,
    );
    assert!(post_startup.is_empty());
    assert_eq!(
        evaluate_window_shown_for_dock(&mut runtime, &ownership, &dock_cfg, 9701, true, |_| true),
        WindowShownDecision::RunAutoSnap,
        "startup-only slot must NOT match WindowShown after startup"
    );
    runtime.mark_native_sync_dirty();
    let (sync_after, _) = runtime.build_native_sync_snapshot(&dock_cfg);
    assert!(
        !sync_after.expect("sync snapshot").2,
        "watching_show must be false after startup for startup-only slots"
    );

    // While `startup_match_deadline` is armed (e.g. post-launch wait), WindowShown & watching_show ARE active.
    runtime
        .slots
        .get_mut("s_startup_only")
        .unwrap()
        .startup_match_deadline = Some(Instant::now() + Duration::from_secs(5));
    assert_eq!(
        evaluate_window_shown_for_dock(&mut runtime, &ownership, &dock_cfg, 9701, true, |_| true),
        WindowShownDecision::ClaimSlot {
            slot_id: "s_startup_only".into()
        }
    );
    runtime.mark_native_sync_dirty();
    let (sync_armed, _) = runtime.build_native_sync_snapshot(&dock_cfg);
    assert!(
        sync_armed.expect("sync snapshot").2,
        "watching_show must remain true while startup_match_deadline is armed"
    );
}

#[test]
fn reaudit41c_p1_apply_launched_slot_does_not_promote_before_attach_and_timeout_preserves_prior_applied(
) {
    use super::events::{queue_busy_claim_retry, step_startup_deadlines};
    use crate::api::state::Inner;
    use crate::core::config::{default_config, DockConfig, DockSlotConfig, DockTargetSpec};
    use crate::platform::win32::WindowIdentity;

    let old_slot = DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Left,
        enabled: true,
        auto_attach_on_startup: true,
        auto_launch_on_startup: true,
        target: DockTargetSpec {
            exe_path: "old_app.exe".into(),
            ..DockTargetSpec::default()
        },
        ..DockSlotConfig::default()
    };
    let mut cfg = default_config();
    cfg.dock = DockConfig {
        enabled: true,
        slots: vec![old_slot],
        ..DockConfig::default()
    };
    let mut inner = Inner::new(cfg);
    let raw = inner.raw_work_area();

    // Begin a new Apply epoch switching s1 from old_app.exe -> new_app.exe and arm
    // startup_match_deadline (matching reconcile_live_docks_for_config after launch returns Ok
    // and immediate post-launch scan returns NoMatch).
    let new_slot = DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Left,
        enabled: true,
        auto_attach_on_startup: true,
        auto_launch_on_startup: true,
        target: DockTargetSpec {
            exe_path: "new_app.exe".into(),
            ..DockTargetSpec::default()
        },
        ..DockSlotConfig::default()
    };
    let next_dock = DockConfig {
        enabled: true,
        slots: vec![new_slot.clone()],
        ..DockConfig::default()
    };
    let _epoch = inner.begin_dock_apply_epoch(&next_dock);
    let _ = inner.dock_runtime.ensure_slot_and_request(&new_slot, raw);
    let t0 = Instant::now();
    inner
        .dock_runtime
        .slots
        .get_mut("s1")
        .unwrap()
        .startup_match_deadline = Some(t0 + Duration::from_secs(10));

    // Before the launched window attaches, applied_dock_config() MUST still report old_app.exe
    // while matching_dock_config() exposes new_app.exe so WindowShown / pre-timeout scans can match it.
    assert_eq!(
        inner.applied_dock_config().slots[0].target.exe_path,
        "old_app.exe",
        "launched Apply slot must NOT promote into applied_dock_slots before window attaches"
    );
    assert_eq!(
        inner.matching_dock_config().slots[0].target.exe_path,
        "new_app.exe",
        "matching_dock_config must overlay pending launched slot while startup_match_deadline is armed"
    );
    inner.dock_runtime.mark_native_sync_dirty();
    let match_cfg = inner.matching_dock_config();
    let (sync_waiting, _) = inner.dock_runtime.build_native_sync_snapshot(&match_cfg);
    assert!(
        sync_waiting.expect("sync snapshot").2,
        "watching_show must be true while awaiting a launched Apply slot"
    );

    // When the launch times out with no matching window, step_startup_deadlines must fail
    // the pending Apply entry and preserve the prior applied config (old_app.exe).
    assert!(step_startup_deadlines(
        &mut inner.dock_runtime,
        t0 + Duration::from_secs(10),
        |_, _| false,
    ));
    assert_eq!(
        inner.dock_runtime.slots["s1"].status,
        DockSlotStatus::LaunchTimedOut
    );
    assert!(inner.dock_runtime.slots["s1"]
        .startup_match_deadline
        .is_none());
    assert!(
        inner.dock_runtime.pending_apply_slots.is_empty(),
        "LaunchTimedOut must fail the pending Apply entry"
    );
    assert_eq!(
        inner.applied_dock_config().slots[0].target.exe_path,
        "old_app.exe",
        "LaunchTimedOut must preserve prior applied_dock_slots"
    );
    assert_eq!(
        inner.matching_dock_config().slots[0].target.exe_path,
        "old_app.exe",
        "matching_dock_config must revert to prior applied config after LaunchTimedOut"
    );

    // Also verify queue_busy_claim_retry preserves attempts and deadline for an identical pending claim.
    let id = WindowIdentity {
        hwnd: 9901,
        pid: 8801,
        process_creation_time: 54321,
        class_name: "TestClass".into(),
        exe_path_normalized: "c:\\apps\\new_app.exe".into(),
    };
    queue_busy_claim_retry(
        &mut inner.dock_runtime,
        "s1".to_string(),
        new_slot.target.clone(),
        id.clone(),
        t0,
    );
    inner.dock_runtime.busy_claims[0].attempts = 2;
    let saved_deadline = inner.dock_runtime.busy_claims[0].deadline;
    let saved_next_retry = inner.dock_runtime.busy_claims[0].next_retry_at;
    queue_busy_claim_retry(
        &mut inner.dock_runtime,
        "s1".to_string(),
        new_slot.target,
        id,
        t0 + Duration::from_secs(2),
    );
    assert_eq!(inner.dock_runtime.busy_claims.len(), 1);
    assert_eq!(inner.dock_runtime.busy_claims[0].attempts, 2);
    assert_eq!(inner.dock_runtime.busy_claims[0].deadline, saved_deadline);
    assert_eq!(
        inner.dock_runtime.busy_claims[0].next_retry_at,
        saved_next_retry
    );
}

#[test]
fn reaudit2d_p1_overflow_recovery_uses_authoritative_matching_config_and_rejects_stale_target_attach(
) {
    use super::events::{
        attach_validated_dock_window, handle_dock_reconcile, AttachAttemptOutcome,
    };
    use crate::api::commands::select_unambiguous_dock_matches;
    use crate::api::state::Inner;
    use crate::core::config::{default_config, DockConfig, DockSlotConfig, DockTargetSpec};
    use crate::core::contracts::commands::DockReconcileReasons;
    use crate::core::engine_core::CandidateWindow;

    let old_slot = DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Left,
        enabled: true,
        auto_reattach: true,
        target: DockTargetSpec {
            exe_path: "old_app.exe".into(),
            ..DockTargetSpec::default()
        },
        ..DockSlotConfig::default()
    };
    let mut cfg = default_config();
    cfg.dock = DockConfig {
        enabled: true,
        slots: vec![old_slot],
        ..DockConfig::default()
    };
    let mut inner = Inner::new(cfg);
    let raw = inner.raw_work_area();
    let t0 = Instant::now();

    // Stage an unfinished Apply epoch changing s1 from old_app.exe -> new_app.exe.
    let new_slot = DockSlotConfig {
        id: "s1".into(),
        side: DockSide::Left,
        enabled: true,
        auto_reattach: true,
        auto_launch_on_startup: true,
        target: DockTargetSpec {
            exe_path: "new_app.exe".into(),
            ..DockTargetSpec::default()
        },
        ..DockSlotConfig::default()
    };
    let next_dock = DockConfig {
        enabled: true,
        slots: vec![new_slot.clone()],
        ..DockConfig::default()
    };
    let _epoch = inner.begin_dock_apply_epoch(&next_dock);
    let _ = inner.dock_runtime.ensure_slot_and_request(&new_slot, raw);
    inner
        .dock_runtime
        .slots
        .get_mut("s1")
        .unwrap()
        .startup_match_deadline = Some(t0 + Duration::from_secs(10));

    // Overflow recovery triggers a rescan.
    let applied_cfg = inner.applied_dock_config();
    let (_, needs_scan, _, _) = handle_dock_reconcile(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        &applied_cfg,
        raw,
        DockReconcileReasons {
            lifecycle_overflow: true,
            ..DockReconcileReasons::default()
        },
        t0,
        |_| None,
        |_| IdentityVerification::Match,
        |_| crate::platform::win32::MoveSizeProbe::Inactive,
    );
    assert!(needs_scan);

    // Overflow recovery's scan uses inner.matching_dock_config() — when both old_app.exe and
    // new_app.exe are open, ONLY new_app.exe may match s1.
    let match_cfg = inner.matching_dock_config();
    let candidates = vec![
        CandidateWindow {
            hwnd: 9951,
            pid: 7951,
            class: "OldClass".into(),
            process_path: "C:\\Apps\\old_app.exe".into(),
            title: "Old App".into(),
            rect: raw,
        },
        CandidateWindow {
            hwnd: 9952,
            pid: 7952,
            class: "NewClass".into(),
            process_path: "C:\\Apps\\new_app.exe".into(),
            title: "New App".into(),
            rect: raw,
        },
    ];
    let matches = select_unambiguous_dock_matches(
        &match_cfg,
        &mut inner.dock_runtime,
        &inner.dock_ownership,
        &candidates,
        None,
        false,
    );
    assert_eq!(
        matches,
        vec![("s1".into(), 9952)],
        "overflow recovery must match pending target new_app.exe, never stale old_app.exe"
    );

    // Defense in depth: attach_validated_dock_window MUST reject a stale applied_dock_config()
    // whose target disagrees with pending_apply_slots rather than docking the wrong app.
    let orig_rect = Rect {
        x: 200,
        y: 120,
        w: 800,
        h: 600,
    };
    let stale_outcome = attach_validated_dock_window(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        &applied_cfg,
        "s1",
        test_identity(9951, 7951),
        raw,
        t0,
        |_| IdentityVerification::Match,
        |_| {
            Some(OriginalWindowState::from_visible_rect(
                orig_rect, false, false, false,
            ))
        },
        |o, h, sid| o.claim_tentative(h, sid, false),
        |o, h| o.release_hwnd(h),
        |_| orig_rect,
    );
    assert_eq!(
        stale_outcome,
        AttachAttemptOutcome::Rejected,
        "attach must reject when caller dock_cfg target disagrees with pending_apply_slots"
    );
    assert!(!inner.dock_ownership.is_dock_protected(9951));

    // Using the authoritative matching_dock_config() attaches new_app.exe cleanly.
    let ok_outcome = attach_validated_dock_window(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        &match_cfg,
        "s1",
        test_identity(9952, 7952),
        raw,
        t0,
        |_| IdentityVerification::Match,
        |_| {
            Some(OriginalWindowState::from_visible_rect(
                orig_rect, false, false, false,
            ))
        },
        |o, h, sid| o.claim_tentative(h, sid, false),
        |o, h| o.release_hwnd(h),
        |_| orig_rect,
    );
    assert!(matches!(ok_outcome, AttachAttemptOutcome::Attached(_)));
    assert!(inner.dock_ownership.is_dock_protected(9952));

    // When a slot is in pending_apply_removals, matching_dock_config() excludes it.
    let empty_dock = DockConfig {
        enabled: true,
        slots: vec![],
        ..DockConfig::default()
    };
    let _epoch2 = inner.begin_dock_apply_epoch(&empty_dock);
    assert!(
        inner.matching_dock_config().slots.is_empty(),
        "pending_apply_removals must be excluded from matching_dock_config"
    );
}

fn wp6_test_notifier_and_shutdown() -> (
    std::sync::Arc<crate::platform::native::NativeNotifier>,
    crate::platform::native::ShutdownHandle,
) {
    use crate::platform::native::{
        HwndSend, NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle,
    };
    use std::sync::{Arc, OnceLock};

    let queue = Arc::new(NativeQueue::new());
    let notifier = Arc::new(NativeNotifier::new(
        queue.clone(),
        Arc::new(OnceLock::new()),
    ));
    let (sse_stop_tx, _sse_stop_rx) = tokio::sync::watch::channel(false);
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        Arc::new(OnceLock::<HwndSend>::new()),
        sse_stop_tx,
    );
    (notifier, shutdown)
}

#[test]
fn wp6_draft_saved_applied_isolation_and_stale_rev_guard() {
    use crate::api::commands::{handle, CommandContext};
    use crate::api::state::Inner;
    use crate::core::config::{AppConfig, DockSizeUnit, DockSlotConfig, DockTargetSpec};
    use crate::core::contracts::commands::CommandPayload;
    use crate::core::contracts::dto::{DockSlotPatchDto, DockTargetPatchDto};
    use crate::core::dock::DockSide;
    use crate::platform::system::HotkeyFailures;

    let tmp = std::env::temp_dir().join(format!("zoneflow_wp6_draft_iso_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp);
    let cfg_path = tmp.join("config.json");
    let _ = std::fs::remove_file(&cfg_path);

    let mut inner = Inner::new(AppConfig::default());
    inner.save_path = Some(cfg_path.clone());
    let (notifier, shutdown) = wp6_test_notifier_and_shutdown();
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    let rev0 = inner.draft_rev();
    assert!(!inner.dock_runtime.applied_dock_global.enabled);
    assert!(inner.dock_runtime.applied_dock_slots.is_empty());

    // 1. Add a slot in Draft -> bumps draft_rev, does NOT touch Applied or Saved.
    let new_slot = DockSlotConfig {
        id: "slot-a".into(),
        name: "Notes".into(),
        side: DockSide::Left,
        enabled: true,
        target: DockTargetSpec {
            exe_path: "notepad.exe".into(),
            ..DockTargetSpec::default()
        },
        ..DockSlotConfig::default()
    };
    let add_res = handle(
        CommandPayload::DockSlotCreate {
            slot: Box::new(new_slot.clone()),
        },
        &mut inner,
        &mut ctx,
    );
    assert!(add_res.is_ok(), "DockSlotCreate failed: {add_res:?}");
    let rev1 = inner.draft_rev();
    assert!(rev1 > rev0);
    assert!(inner.is_dirty());
    assert!(inner.dock_runtime.applied_dock_slots.is_empty());
    assert!(inner.saved_dock_slot_ids().is_empty());

    // 2. Stale expected_draft_rev on a geometry-sensitive field must be rejected without mutating Draft.
    let stale_res = handle(
        CommandPayload::DockSlotPatch {
            id: "slot-a".into(),
            expected_draft_rev: Some(rev0),
            patch: Box::new(DockSlotPatchDto {
                size_value: Some(500.0),
                ..DockSlotPatchDto::default()
            }),
        },
        &mut inner,
        &mut ctx,
    );
    assert!(
        stale_res.is_err(),
        "stale expected_draft_rev must fail on geometry patch"
    );
    assert_eq!(inner.draft.dock.slots[0].size_value, new_slot.size_value);

    // 3. Field-specific patch with current draft_rev updates only patched fields
    //    and preserves untouched fields (like exe_path and size_value).
    let patch_res = handle(
        CommandPayload::DockSlotPatch {
            id: "slot-a".into(),
            expected_draft_rev: Some(rev1),
            patch: Box::new(DockSlotPatchDto {
                name: Some("Scratchpad".into()),
                size_unit: Some(DockSizeUnit::Percent),
                target: Some(DockTargetPatchDto {
                    title_contains: Some(Some("Untitled".into())),
                    ..DockTargetPatchDto::default()
                }),
                ..DockSlotPatchDto::default()
            }),
        },
        &mut inner,
        &mut ctx,
    );
    assert!(patch_res.is_ok(), "DockSlotPatch failed: {patch_res:?}");
    assert_eq!(inner.draft.dock.slots[0].name, "Scratchpad");
    assert_eq!(inner.draft.dock.slots[0].size_unit, DockSizeUnit::Percent);
    assert_eq!(inner.draft.dock.slots[0].target.exe_path, "notepad.exe");
    assert_eq!(
        inner.draft.dock.slots[0].target.title_contains.as_deref(),
        Some("Untitled")
    );
    assert!(inner.dock_runtime.applied_dock_slots.is_empty());

    let _ = std::fs::remove_file(&cfg_path);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn wp6_runtime_toggles_preserve_applied_config_and_isolate_matching_and_tray() {
    use crate::api::commands::{handle, CommandContext};
    use crate::api::state::Inner;
    use crate::core::config::{AppConfig, DockConfig, DockSlotConfig, DockTargetSpec};
    use crate::core::contracts::commands::CommandPayload;
    use crate::core::dock::DockSide;
    use crate::platform::system::HotkeyFailures;

    let tmp = std::env::temp_dir().join(format!("zoneflow_wp6_rt_toggle_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp);
    let cfg_path = tmp.join("config.json");
    let _ = std::fs::remove_file(&cfg_path);

    let s1 = DockSlotConfig {
        id: "s1".into(),
        name: "Left Dock".into(),
        side: DockSide::Left,
        enabled: true,
        target: DockTargetSpec {
            exe_path: "notepad.exe".into(),
            ..DockTargetSpec::default()
        },
        ..DockSlotConfig::default()
    };
    let applied_cfg = DockConfig {
        enabled: true,
        slots: vec![s1.clone()],
        ..DockConfig::default()
    };
    let mut cfg = AppConfig::default();
    cfg.dock = applied_cfg.clone();

    let mut inner = Inner::new(cfg);
    inner.save_path = Some(cfg_path.clone());
    let (notifier, shutdown) = wp6_test_notifier_and_shutdown();
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    let epoch_before = inner.dock_runtime.apply_epoch;

    // 1. Toggle slot s1 off at runtime -> Applied config and apply_epoch unchanged,
    //    effective_runtime_dock_config & matching_dock_config reflect disabled s1.
    let res = handle(
        CommandPayload::DockToggleSlot {
            slot_id: "s1".into(),
        },
        &mut inner,
        &mut ctx,
    );
    assert!(res.is_ok(), "DockToggleSlot failed: {res:?}");
    assert_eq!(inner.dock_runtime.apply_epoch, epoch_before);
    assert!(inner.dock_runtime.applied_dock_slots["s1"].enabled);
    assert!(inner.draft.dock.slots[0].enabled);
    assert!(
        !inner.effective_runtime_dock_config().slots[0].enabled,
        "effective runtime config must reflect slot runtime override"
    );
    assert!(
        inner
            .matching_dock_config()
            .slots
            .iter()
            .all(|s| !s.enabled),
        "matching_dock_config must mark runtime-disabled slot disabled"
    );
    let tray = inner.tray_menu_state();
    assert!(tray.dock_enabled);
    assert_eq!(tray.dock_slots.len(), 1);
    assert!(!tray.dock_slots[0].enabled);

    // 2. Toggle all docks off at runtime -> Applied global still enabled, epoch unchanged,
    //    effective_runtime_dock_config.enabled == false and matching_dock_config.enabled == false.
    let res_all = handle(CommandPayload::DockToggleAll, &mut inner, &mut ctx);
    assert!(res_all.is_ok(), "DockToggleAll failed: {res_all:?}");
    assert_eq!(inner.dock_runtime.apply_epoch, epoch_before);
    assert!(inner.dock_runtime.applied_dock_global.enabled);
    assert!(!inner.effective_runtime_dock_config().enabled);
    assert!(!inner.matching_dock_config().enabled);
    assert!(!inner.tray_menu_state().dock_enabled);

    let _ = std::fs::remove_file(&cfg_path);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn wp6_hotkeys_anchor_to_saved_or_applied_slots_not_unsaved_draft() {
    use crate::api::commands::{handle, CommandContext};
    use crate::api::state::Inner;
    use crate::core::config::{AppConfig, DockSlotConfig};
    use crate::core::contracts::commands::CommandPayload;
    use crate::core::dock::DockSide;
    use crate::platform::system::HotkeyFailures;

    let tmp = std::env::temp_dir().join(format!("zoneflow_wp6_hotkeys_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp);
    let cfg_path = tmp.join("config.json");
    let _ = std::fs::remove_file(&cfg_path);

    let mut inner = Inner::new(AppConfig::default());
    inner.save_path = Some(cfg_path.clone());
    let (notifier, shutdown) = wp6_test_notifier_and_shutdown();
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    // Add an unsaved Draft slot.
    let draft_slot = DockSlotConfig {
        id: "draft-only".into(),
        name: "Unsaved".into(),
        side: DockSide::Right,
        enabled: true,
        ..DockSlotConfig::default()
    };
    handle(
        CommandPayload::DockSlotCreate {
            slot: Box::new(draft_slot.clone()),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();

    // Binding a hotkey to an unsaved Draft-only slot must fail.
    let res = handle(
        CommandPayload::SetDockSlotHotkey {
            slot_id: "draft-only".into(),
            binding: "Ctrl+Alt+D".into(),
        },
        &mut inner,
        &mut ctx,
    );
    assert!(
        res.is_err(),
        "SetDockSlotHotkey must reject unsaved Draft-only slot IDs"
    );
    assert!(
        !inner
            .live_hotkey_bindings()
            .contains_key("dock_toggle:draft-only"),
        "live_hotkey_bindings must not include unsaved Draft-only slots"
    );

    // Once saved, binding a hotkey succeeds and persists without clobbering subsequent Draft edits.
    inner.save().unwrap();
    // Make an unrelated Draft edit AFTER saving.
    inner.draft.dock.enabled = true;

    let res_ok = handle(
        CommandPayload::SetDockSlotHotkey {
            slot_id: "draft-only".into(),
            binding: "Ctrl+Alt+D".into(),
        },
        &mut inner,
        &mut ctx,
    );
    assert!(
        res_ok.is_ok(),
        "SetDockSlotHotkey on saved slot failed: {res_ok:?}"
    );
    assert_eq!(
        inner
            .live_hotkey_bindings()
            .get("dock_toggle:draft-only")
            .map(String::as_str),
        Some("Ctrl+Alt+D")
    );
    // Unrelated Draft edit (dock.enabled = true) must NOT have been flushed to disk.
    let on_disk: AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert!(
        !on_disk.dock.enabled,
        "SetDockSlotHotkey must not persist unrelated unsaved Draft dock changes"
    );

    let _ = std::fs::remove_file(&cfg_path);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn wp6_self_audit_max_slots_quarantine_retry_and_toggle_effective_enabled() {
    use crate::api::commands::{handle, CommandContext};
    use crate::api::state::Inner;
    use crate::core::config::{default_config, DockSlotConfig, MAX_DOCK_SLOTS};
    use crate::core::contracts::commands::CommandPayload;
    use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
    use crate::platform::system::HotkeyFailures;
    use std::sync::{Arc, OnceLock};

    let mut cfg = default_config();
    cfg.dock.enabled = true;
    let mut inner = Inner::new(cfg);
    let queue = Arc::new(NativeQueue::new());
    let hwnd_lock = Arc::new(OnceLock::new());
    let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        hwnd_lock,
        tokio::sync::watch::Sender::new(false),
    );
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    // 1. MAX_DOCK_SLOTS cap enforced cleanly on DockSlotCreate.
    for i in 0..MAX_DOCK_SLOTS {
        let s = DockSlotConfig {
            id: format!("s{i}"),
            enabled: true,
            ..DockSlotConfig::default()
        };
        handle(
            CommandPayload::DockSlotCreate { slot: Box::new(s) },
            &mut inner,
            &mut ctx,
        )
        .expect("slot within cap");
    }
    let overflow = handle(
        CommandPayload::DockSlotCreate {
            slot: Box::new(DockSlotConfig::default()),
        },
        &mut inner,
        &mut ctx,
    );
    assert!(
        overflow.is_err(),
        "DockSlotCreate beyond MAX_DOCK_SLOTS must be rejected"
    );

    // 2. Quarantined slot rejects DockRetrySlot without launching or mutating status.
    let mut s0 = inner.draft.dock.slots[0].clone();
    s0.auto_launch_on_startup = true;
    inner.dock_runtime.applied_dock_global.enabled = true;
    inner
        .dock_runtime
        .applied_dock_slots
        .insert(s0.id.clone(), s0.clone());
    let rt0 = inner
        .dock_runtime
        .slots
        .entry(s0.id.clone())
        .or_insert_with(|| ManagedSlotRuntime::new(s0.id.clone(), s0.side, s0.reserve_space));
    rt0.status = DockSlotStatus::Quarantined;
    rt0.last_error = Some("hung_window".into());

    let retry_q = handle(
        CommandPayload::DockRetrySlot {
            slot_id: s0.id.clone(),
        },
        &mut inner,
        &mut ctx,
    );
    assert!(
        retry_q.is_err(),
        "DockRetrySlot must reject a Quarantined slot"
    );
    assert_eq!(
        inner.dock_runtime.slots[&s0.id].status,
        DockSlotStatus::Quarantined
    );
    assert_eq!(
        inner.dock_runtime.slots[&s0.id].last_error.as_deref(),
        Some("hung_window")
    );

    // 3. DockToggleSlot reports effective_enabled=false when global docking is toggled off.
    handle(CommandPayload::DockToggleAll, &mut inner, &mut ctx).unwrap();
    assert_eq!(inner.dock_runtime.runtime_enabled_override, Some(false));
    let toggle_res = handle(
        CommandPayload::DockToggleSlot {
            slot_id: s0.id.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(toggle_res["effective_enabled"], serde_json::json!(false));
    let toggle_back = handle(
        CommandPayload::DockToggleSlot {
            slot_id: s0.id.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(
        toggle_back["effective_enabled"],
        serde_json::json!(false),
        "Slot toggle while global docking is off must report effective_enabled=false"
    );
}

/// Audit Finding 1 regression: runtime toggles (per-slot and global) must cancel
/// conflicting `pending_apply_slots`, `pending_apply_removals`, `startup_match_deadline`,
/// `busy_claims`, and ambiguity state without mutating `applied_dock_slots` or creating
/// a new Apply epoch.
#[test]
fn audit_m3_runtime_toggle_cancels_pending_apply_and_startup_deadline() {
    use crate::api::commands::{handle, CommandContext};
    use crate::api::dock::{PendingApplyRemoval, PendingApplySlot, PendingBusyClaim};
    use crate::api::state::Inner;
    use crate::core::config::{default_config, DockSlotConfig, DockTargetSpec};
    use crate::core::contracts::commands::CommandPayload;
    use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
    use crate::platform::system::HotkeyFailures;
    use std::sync::{Arc, OnceLock};

    let mut cfg = default_config();
    cfg.dock.enabled = true;
    let mut inner = Inner::new(cfg);
    inner.dock_runtime.applied_dock_global.enabled = true;
    inner.dock_runtime.apply_epoch = 3;

    let queue = Arc::new(NativeQueue::new());
    let hwnd_lock = Arc::new(OnceLock::new());
    let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        hwnd_lock,
        tokio::sync::watch::Sender::new(false),
    );
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    let s1 = DockSlotConfig {
        id: "slot-pending".into(),
        name: "Pending".into(),
        side: DockSide::Right,
        enabled: true,
        target: DockTargetSpec {
            exe_path: r"C:\Apps\Pending.exe".into(),
            ..Default::default()
        },
        ..DockSlotConfig::default()
    };
    let s2 = DockSlotConfig {
        id: "slot-global".into(),
        name: "GlobalPending".into(),
        side: DockSide::Left,
        enabled: true,
        target: DockTargetSpec {
            exe_path: r"C:\Apps\Global.exe".into(),
            ..Default::default()
        },
        ..DockSlotConfig::default()
    };

    // Stage s1 as a pending Apply slot with active startup deadline, busy claim, and ambiguity.
    let now = Instant::now();
    inner.dock_runtime.pending_apply_slots.insert(
        s1.id.clone(),
        PendingApplySlot {
            apply_epoch: 3,
            originating_tx_id: 0,
            config: s1.clone(),
        },
    );
    let mut rt1 = ManagedSlotRuntime::new(s1.id.clone(), s1.side, s1.reserve_space);
    rt1.startup_match_deadline = Some(now + Duration::from_secs(10));
    rt1.ambiguous_slot_config = Some(s1.clone());
    inner.dock_runtime.slots.insert(s1.id.clone(), rt1);
    inner.dock_runtime.busy_claims.push(PendingBusyClaim {
        slot_id: s1.id.clone(),
        target: s1.target.clone(),
        identity: WindowIdentity {
            hwnd: 0x1111,
            pid: 100,
            process_creation_time: 100,
            exe_path_normalized: r"c:\apps\pending.exe".into(),
            class_name: "TestClass".into(),
        },
        next_retry_at: now + Duration::from_millis(50),
        deadline: now + Duration::from_secs(1),
        attempts: 1,
    });

    // Per-slot runtime toggle OFF must cancel pending apply + startup deadline + busy claim
    // without touching applied_dock_slots or bumping apply_epoch.
    handle(
        CommandPayload::DockToggleSlot {
            slot_id: s1.id.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("toggle pending slot off");
    assert_eq!(
        inner.dock_runtime.apply_epoch, 3,
        "must not bump apply_epoch"
    );
    assert!(inner.dock_runtime.applied_dock_slots.is_empty());
    assert!(
        !inner.dock_runtime.pending_apply_slots.contains_key(&s1.id),
        "per-slot toggle off must cancel pending_apply_slots"
    );
    assert!(
        inner.dock_runtime.busy_claims.is_empty(),
        "per-slot toggle off must drop busy_claims"
    );
    assert!(
        inner.dock_runtime.slots[&s1.id]
            .startup_match_deadline
            .is_none(),
        "per-slot toggle off must clear startup_match_deadline"
    );
    assert!(
        inner.dock_runtime.slots[&s1.id]
            .ambiguous_slot_config
            .is_none(),
        "per-slot toggle off must clear ambiguous_slot_config"
    );

    // Stage s2 as a pending Apply slot and toggle ALL docks OFF.
    inner.dock_runtime.pending_apply_slots.insert(
        s2.id.clone(),
        PendingApplySlot {
            apply_epoch: 3,
            originating_tx_id: 0,
            config: s2.clone(),
        },
    );
    let mut rt2 = ManagedSlotRuntime::new(s2.id.clone(), s2.side, s2.reserve_space);
    rt2.startup_match_deadline = Some(now + Duration::from_secs(10));
    inner.dock_runtime.slots.insert(s2.id.clone(), rt2);

    handle(CommandPayload::DockToggleAll, &mut inner, &mut ctx).expect("toggle all off");
    assert_eq!(
        inner.dock_runtime.apply_epoch, 3,
        "must not bump apply_epoch"
    );
    assert!(
        inner.dock_runtime.pending_apply_slots.is_empty(),
        "global toggle off must cancel all pending_apply_slots"
    );
    assert!(
        inner.dock_runtime.slots[&s2.id]
            .startup_match_deadline
            .is_none(),
        "global toggle off must clear startup_match_deadline"
    );

    // Toggle ALL docks back ON while an applied slot has a conflicting pending removal.
    inner
        .dock_runtime
        .applied_dock_slots
        .insert(s2.id.clone(), s2.clone());
    inner.dock_runtime.pending_apply_removals.insert(
        s2.id.clone(),
        PendingApplyRemoval {
            apply_epoch: 3,
            originating_tx_id: 0,
        },
    );
    handle(CommandPayload::DockToggleAll, &mut inner, &mut ctx).expect("toggle all on");
    assert_eq!(
        inner.dock_runtime.apply_epoch, 3,
        "must not bump apply_epoch"
    );
    assert!(
        !inner
            .dock_runtime
            .pending_apply_removals
            .contains_key(&s2.id),
        "global toggle on must cancel conflicting pending_apply_removals"
    );
}

/// Audit Finding 2 regression: ambiguity resolution for a newly created slot without a
/// previously applied configuration must preserve `ambiguous_slot_config` and allow
/// `DockAttachWindow` to resolve the slot instead of failing with `enabled_dock_slot not found`.
#[test]
fn audit_m3_ambiguity_resolution_works_for_newly_created_unapplied_slot() {
    use crate::api::commands::{
        finalize_unattached_apply_slot_outcome, handle, select_dock_matches_with_status,
        CommandContext,
    };
    use crate::api::dock::PendingApplySlot;
    use crate::api::state::Inner;
    use crate::core::config::{default_config, DockSlotConfig, DockTargetSpec};
    use crate::core::contracts::commands::CommandPayload;
    use crate::core::contracts::dto::WindowIdentityDto;
    use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
    use crate::platform::system::HotkeyFailures;
    use std::sync::{Arc, OnceLock};

    let mut cfg = default_config();
    cfg.dock.enabled = true;
    let mut inner = Inner::new(cfg);
    inner.dock_runtime.applied_dock_global.enabled = true;
    inner.dock_runtime.apply_epoch = 1;

    let new_slot = DockSlotConfig {
        id: "brand-new-slot".into(),
        name: "Brand New".into(),
        side: DockSide::Right,
        enabled: true,
        auto_attach_on_startup: true,
        target: DockTargetSpec {
            exe_path: r"C:\Apps\DupApp.exe".into(),
            ..Default::default()
        },
        ..DockSlotConfig::default()
    };

    // Stage brand-new slot in pending_apply_slots (NOT in applied_dock_slots).
    inner.dock_runtime.pending_apply_slots.insert(
        new_slot.id.clone(),
        PendingApplySlot {
            apply_epoch: 1,
            originating_tx_id: 0,
            config: new_slot.clone(),
        },
    );
    let mut next_dock = inner.matching_dock_config();
    assert!(
        next_dock.slots.iter().any(|s| s.id == new_slot.id),
        "staged new slot should be in matching_dock_config during Apply"
    );

    // Two candidate windows match -> Ambiguous with preserved ambiguous_slot_config.
    let raw_area = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1080,
    };
    let _ = inner
        .dock_runtime
        .ensure_slot_and_request(&new_slot, raw_area);
    let candidates = vec![
        crate::core::engine_core::CandidateWindow {
            hwnd: 0xA001,
            pid: 501,
            process_path: r"C:\Apps\DupApp.exe".to_string(),
            class: "TestClass".to_string(),
            title: "Win 1".to_string(),
            rect: Rect {
                x: 100,
                y: 100,
                w: 800,
                h: 600,
            },
        },
        crate::core::engine_core::CandidateWindow {
            hwnd: 0xA002,
            pid: 502,
            process_path: r"C:\Apps\DupApp.exe".to_string(),
            class: "TestClass".to_string(),
            title: "Win 2".to_string(),
            rect: Rect {
                x: 200,
                y: 100,
                w: 800,
                h: 600,
            },
        },
    ];
    let _ = select_dock_matches_with_status(
        &next_dock,
        &mut inner.dock_runtime,
        &inner.dock_ownership,
        &candidates,
        None,
        true,
    );
    let rt = inner
        .dock_runtime
        .slots
        .get(&new_slot.id)
        .expect("runtime slot created");
    assert_eq!(rt.status, DockSlotStatus::Ambiguous);
    assert_eq!(rt.ambiguous_slot_config.as_ref(), Some(&new_slot));

    // Apply finalization removes the unattached ambiguous slot from pending_apply_slots
    // so it does NOT falsely promote into applied_dock_slots.
    finalize_unattached_apply_slot_outcome(
        &mut inner.dock_runtime,
        &new_slot.id,
        raw_area,
        1,
        true,
    );
    assert!(inner.dock_runtime.applied_dock_slots.is_empty());
    assert!(inner.dock_runtime.pending_apply_slots.is_empty());
    next_dock = inner.matching_dock_config();
    assert!(
        !next_dock.slots.iter().any(|s| s.id == new_slot.id),
        "unapplied ambiguous slot is absent from matching_dock_config before resolution"
    );

    // DockAttachWindow must still locate the slot via ambiguous_slot_config (reaching
    // identity verification instead of failing with `enabled_dock_slot not found`).
    let queue = Arc::new(NativeQueue::new());
    let hwnd_lock = Arc::new(OnceLock::new());
    let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        hwnd_lock,
        tokio::sync::watch::Sender::new(false),
    );
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };
    let res = handle(
        CommandPayload::DockAttachWindow {
            slot_id: new_slot.id.clone(),
            identity: WindowIdentityDto {
                hwnd: 0xA001,
                pid: 501,
                process_creation_time: 100,
                exe_path_normalized: r"c:\apps\dupapp.exe".into(),
                class_name: "TestClass".into(),
            },
        },
        &mut inner,
        &mut ctx,
    );
    let err = res.expect_err("synthetic hwnd must fail live identity verification");
    let msg = format!("{err:?}");
    assert!(
        !msg.contains("enabled_dock_slot"),
        "newly created ambiguous slot must not fail with not_found(enabled_dock_slot): {msg}"
    );
    assert!(
        inner.dock_runtime.applied_dock_slots.is_empty(),
        "failed verification must not promote applied_dock_slots"
    );
    assert_eq!(
        inner.dock_runtime.slots[&new_slot.id]
            .ambiguous_slot_config
            .as_ref(),
        Some(&new_slot),
        "failed verification must preserve ambiguous_slot_config for retry"
    );
}

/// Audit Finding 3 regression: dock hotkey registration (`live_hotkey_bindings`),
/// `SetDockSlotHotkey`, and persistence (`save_hotkey_bindings_only`) must all use
/// Saved configuration as their single authoritative source.
#[test]
fn audit_m3_hotkey_registration_and_persistence_use_single_saved_source() {
    use crate::api::commands::{handle, CommandContext};
    use crate::api::state::Inner;
    use crate::core::config::{default_config, AppConfig, DockSlotConfig};
    use crate::core::contracts::commands::CommandPayload;
    use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
    use crate::platform::system::HotkeyFailures;
    use std::sync::{Arc, OnceLock};

    let tmp = std::env::temp_dir().join(format!("zoneflow-audit-m3-hk-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp);
    let cfg_path = tmp.join("config.json");

    let cfg = default_config();
    crate::core::config::save_config_to(&cfg_path, &cfg).unwrap();
    let mut inner = Inner::with_config_path(cfg, cfg_path.clone());

    let queue = Arc::new(NativeQueue::new());
    let hwnd_lock = Arc::new(OnceLock::new());
    let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        hwnd_lock,
        tokio::sync::watch::Sender::new(false),
    );
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    // 1. Create a slot in Draft AND mark it in applied_dock_slots WITHOUT saving to disk.
    let unsaved_slot = DockSlotConfig {
        id: "applied-unsaved".into(),
        name: "AppliedUnsaved".into(),
        side: DockSide::Right,
        enabled: true,
        ..DockSlotConfig::default()
    };
    handle(
        CommandPayload::DockSlotCreate {
            slot: Box::new(unsaved_slot.clone()),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    inner
        .dock_runtime
        .applied_dock_slots
        .insert(unsaved_slot.id.clone(), unsaved_slot.clone());

    // Even when applied, an unsaved slot must be rejected by SetDockSlotHotkey and excluded
    // from live_hotkey_bindings() so registration and persistence never diverge.
    let res = handle(
        CommandPayload::SetDockSlotHotkey {
            slot_id: unsaved_slot.id.clone(),
            binding: "Ctrl+Alt+9".into(),
        },
        &mut inner,
        &mut ctx,
    );
    assert!(
        res.is_err(),
        "SetDockSlotHotkey must reject applied-but-unsaved slot"
    );
    inner
        .draft
        .hotkeys
        .insert("dock_toggle:applied-unsaved".into(), "Ctrl+Alt+9".into());
    assert!(
        !inner
            .live_hotkey_bindings()
            .contains_key("dock_toggle:applied-unsaved"),
        "live_hotkey_bindings must not register unsaved dock slot hotkeys"
    );
    inner.draft.hotkeys.remove("dock_toggle:applied-unsaved");

    // 2. Save the slot, then bind its hotkey: both live_hotkey_bindings() and disk match.
    inner.save().unwrap();
    handle(
        CommandPayload::SetDockSlotHotkey {
            slot_id: unsaved_slot.id.clone(),
            binding: "Ctrl+Alt+9".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("SetDockSlotHotkey on saved slot");
    assert_eq!(
        inner
            .live_hotkey_bindings()
            .get("dock_toggle:applied-unsaved")
            .map(String::as_str),
        Some("Ctrl+Alt+9")
    );

    // 3. Delete the slot in Draft ONLY (unsaved) and persist an unrelated hotkey change:
    //    the Saved slot's hotkey must remain both registered and persisted until full Save.
    handle(
        CommandPayload::DockSlotDelete {
            id: unsaved_slot.id.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(
        inner
            .live_hotkey_bindings()
            .get("dock_toggle:applied-unsaved")
            .map(String::as_str),
        Some("Ctrl+Alt+9"),
        "unsaved Draft deletion must not unregister Saved dock hotkey"
    );
    inner.save_hotkey_bindings_only().unwrap();
    let on_disk: AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(
        on_disk
            .hotkeys
            .get("dock_toggle:applied-unsaved")
            .map(String::as_str),
        Some("Ctrl+Alt+9"),
        "save_hotkey_bindings_only must preserve Saved dock hotkey across unsaved Draft delete"
    );

    let _ = std::fs::remove_file(&cfg_path);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Re-audit P1 #1 regression: toggling one dock slot off/on via `DockToggleSlot`
/// must NEVER cancel unrelated slots' `pending_apply_slots`, `startup_match_deadline`,
/// `busy_claims`, or `pending_apply_removals`.
#[test]
fn reaudit_m3_runtime_toggle_preserves_unrelated_slots_pending_apply_and_deadlines() {
    use crate::api::commands::{handle, CommandContext};
    use crate::api::dock::{PendingApplyRemoval, PendingApplySlot, PendingBusyClaim};
    use crate::api::state::Inner;
    use crate::core::config::{default_config, DockSlotConfig, DockTargetSpec};
    use crate::core::contracts::commands::CommandPayload;
    use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
    use crate::platform::system::HotkeyFailures;
    use std::sync::{Arc, OnceLock};
    use std::time::Duration;

    let mut cfg = default_config();
    cfg.dock.enabled = true;
    let mut inner = Inner::new(cfg);
    inner.dock_runtime.applied_dock_global.enabled = true;
    inner.dock_runtime.apply_epoch = 3;

    let s1 = DockSlotConfig {
        id: "slot-s1".into(),
        name: "S1".into(),
        side: DockSide::Left,
        enabled: true,
        target: DockTargetSpec {
            exe_path: r"C:\Apps\S1.exe".into(),
            ..Default::default()
        },
        ..DockSlotConfig::default()
    };
    let s2 = DockSlotConfig {
        id: "slot-s2".into(),
        name: "S2".into(),
        side: DockSide::Right,
        enabled: true,
        target: DockTargetSpec {
            exe_path: r"C:\Apps\S2.exe".into(),
            ..Default::default()
        },
        ..DockSlotConfig::default()
    };
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1080,
    };

    // s1 is already applied; s2 has an in-flight pending Apply + startup deadline + busy claim;
    // s3 has an in-flight pending Apply removal.
    inner
        .dock_runtime
        .applied_dock_slots
        .insert(s1.id.clone(), s1.clone());
    let _ = inner.dock_runtime.ensure_slot_and_request(&s1, raw);

    inner.dock_runtime.pending_apply_slots.insert(
        s2.id.clone(),
        PendingApplySlot {
            apply_epoch: 3,
            originating_tx_id: 42,
            config: s2.clone(),
        },
    );
    let _ = inner.dock_runtime.ensure_slot_and_request(&s2, raw);
    let now = Instant::now();
    let deadline = now + Duration::from_secs(10);
    inner
        .dock_runtime
        .slots
        .get_mut(&s2.id)
        .unwrap()
        .startup_match_deadline = Some(deadline);
    inner.dock_runtime.busy_claims.push(PendingBusyClaim {
        slot_id: s2.id.clone(),
        target: s2.target.clone(),
        identity: WindowIdentity {
            hwnd: 0xBEEF,
            pid: 999,
            process_creation_time: 100,
            exe_path_normalized: r"c:\apps\s2.exe".into(),
            class_name: "TestClass".into(),
        },
        attempts: 1,
        next_retry_at: now + Duration::from_millis(50),
        deadline: now + Duration::from_millis(300),
    });
    inner.dock_runtime.pending_apply_removals.insert(
        "slot-s3".into(),
        PendingApplyRemoval {
            apply_epoch: 3,
            originating_tx_id: 43,
        },
    );

    let queue = Arc::new(NativeQueue::new());
    let hwnd_lock = Arc::new(OnceLock::new());
    let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        hwnd_lock,
        tokio::sync::watch::Sender::new(false),
    );
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    // Toggle s1 OFF: s1 is disabled, while unrelated s2 & s3 pending Apply state is untouched.
    handle(
        CommandPayload::DockToggleSlot {
            slot_id: s1.id.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("toggle s1 off");

    assert_eq!(
        inner
            .dock_runtime
            .runtime_slot_enabled_overrides
            .get(&s1.id),
        Some(&false)
    );
    assert!(
        inner.dock_runtime.pending_apply_slots.contains_key(&s2.id),
        "toggling s1 off must NOT cancel unrelated s2 pending_apply_slots"
    );
    assert_eq!(
        inner.dock_runtime.slots[&s2.id].startup_match_deadline,
        Some(deadline),
        "toggling s1 off must NOT clear unrelated s2 startup_match_deadline"
    );
    assert!(
        inner
            .dock_runtime
            .busy_claims
            .iter()
            .any(|b| b.slot_id == s2.id),
        "toggling s1 off must NOT drop unrelated s2 busy_claims"
    );
    assert!(
        inner
            .dock_runtime
            .pending_apply_removals
            .contains_key("slot-s3"),
        "toggling s1 off must NOT drop unrelated s3 pending_apply_removals"
    );

    // Toggle s1 back ON: unrelated s2 & s3 pending Apply state still untouched.
    handle(
        CommandPayload::DockToggleSlot {
            slot_id: s1.id.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("toggle s1 on");

    assert!(
        inner.dock_runtime.pending_apply_slots.contains_key(&s2.id),
        "toggling s1 on must NOT cancel unrelated s2 pending_apply_slots"
    );
    assert_eq!(
        inner.dock_runtime.slots[&s2.id].startup_match_deadline,
        Some(deadline),
        "toggling s1 on must NOT clear unrelated s2 startup_match_deadline"
    );
    assert!(
        inner
            .dock_runtime
            .busy_claims
            .iter()
            .any(|b| b.slot_id == s2.id),
        "toggling s1 on must NOT drop unrelated s2 busy_claims"
    );
    assert!(
        inner
            .dock_runtime
            .pending_apply_removals
            .contains_key("slot-s3"),
        "toggling s1 on must NOT drop unrelated s3 pending_apply_removals"
    );
}

/// Re-audit P1 #2 regression: ambiguity resolution on a retargeted slot that already has
/// an older `applied_dock_slots` entry must prioritize `ambiguous_slot_config` over the
/// stale applied target (both in `DockAttachWindow` and `DockListWindows`).
#[test]
fn reaudit_m3_ambiguity_resolution_prioritizes_new_ambiguous_target_over_stale_applied() {
    use crate::api::commands::{
        finalize_unattached_apply_slot_outcome, handle, select_dock_matches_with_status,
        CommandContext,
    };
    use crate::api::dock::PendingApplySlot;
    use crate::api::state::Inner;
    use crate::core::config::{default_config, DockSlotConfig, DockTargetSpec};
    use crate::core::contracts::commands::CommandPayload;
    use crate::core::contracts::dto::WindowIdentityDto;
    use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
    use crate::platform::system::HotkeyFailures;
    use std::sync::{Arc, OnceLock};

    let mut cfg = default_config();
    cfg.dock.enabled = true;
    let mut inner = Inner::new(cfg);
    inner.dock_runtime.applied_dock_global.enabled = true;
    inner.dock_runtime.apply_epoch = 2;

    let old_slot = DockSlotConfig {
        id: "retarget-slot".into(),
        name: "Retarget".into(),
        side: DockSide::Right,
        enabled: true,
        auto_attach_on_startup: true,
        target: DockTargetSpec {
            exe_path: r"C:\Apps\OldAppliedApp.exe".into(),
            ..Default::default()
        },
        ..DockSlotConfig::default()
    };

    // If a live window exists on this desktop, target it with `new_slot` so we can verify
    // target-agreement passes against `new_slot` instead of failing against `old_slot`.
    let min_px = inner.draft.settings.min_window_px.max(1);
    let live_win = crate::platform::win32::enumerate_live_dock_candidates(min_px)
        .into_iter()
        .next();
    let new_exe = live_win
        .as_ref()
        .map(|w| w.identity.exe_path_normalized.clone())
        .unwrap_or_else(|| r"C:\Apps\NewAmbiguousApp.exe".into());
    let new_class = live_win
        .as_ref()
        .map(|w| w.identity.class_name.clone())
        .unwrap_or_else(|| "NewClass".into());

    let new_slot = DockSlotConfig {
        target: DockTargetSpec {
            exe_path: new_exe.clone(),
            ..Default::default()
        },
        ..old_slot.clone()
    };

    // Prior applied config is `old_slot`; new Apply epoch stages `new_slot`.
    inner
        .dock_runtime
        .applied_dock_slots
        .insert(old_slot.id.clone(), old_slot.clone());
    inner.dock_runtime.pending_apply_slots.insert(
        new_slot.id.clone(),
        PendingApplySlot {
            apply_epoch: 2,
            originating_tx_id: 0,
            config: new_slot.clone(),
        },
    );

    let raw = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1080,
    };
    let _ = inner.dock_runtime.ensure_slot_and_request(&new_slot, raw);
    let next_dock = inner.matching_dock_config();
    let candidates = vec![
        crate::core::engine_core::CandidateWindow {
            hwnd: 0xB001,
            pid: 601,
            process_path: new_exe.clone(),
            class: new_class.clone(),
            title: "New 1".into(),
            rect: Rect {
                x: 100,
                y: 100,
                w: 800,
                h: 600,
            },
        },
        crate::core::engine_core::CandidateWindow {
            hwnd: 0xB002,
            pid: 602,
            process_path: new_exe.clone(),
            class: new_class.clone(),
            title: "New 2".into(),
            rect: Rect {
                x: 200,
                y: 100,
                w: 800,
                h: 600,
            },
        },
    ];
    let _ = select_dock_matches_with_status(
        &next_dock,
        &mut inner.dock_runtime,
        &inner.dock_ownership,
        &candidates,
        None,
        true,
    );
    assert_eq!(
        inner.dock_runtime.slots[&new_slot.id].status,
        DockSlotStatus::Ambiguous
    );
    assert_eq!(
        inner.dock_runtime.slots[&new_slot.id]
            .ambiguous_slot_config
            .as_ref(),
        Some(&new_slot)
    );

    // Finalize the ambiguous Apply: pending_apply_slots is cleared, so matching_dock_config()
    // falls back to stale `old_slot`, while `ambiguous_slot_config` retains `new_slot`.
    finalize_unattached_apply_slot_outcome(&mut inner.dock_runtime, &new_slot.id, raw, 2, true);
    assert!(inner.dock_runtime.pending_apply_slots.is_empty());
    assert_eq!(
        inner.matching_dock_config().slots[0].target.exe_path,
        old_slot.target.exe_path
    );

    let queue = Arc::new(NativeQueue::new());
    let hwnd_lock = Arc::new(OnceLock::new());
    let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        hwnd_lock,
        tokio::sync::watch::Sender::new(false),
    );
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    if let Some(lw) = live_win {
        // DockListWindows (with empty draft) must match `lw` against `new_slot`, NOT stale `old_slot`.
        let list_val = handle(
            CommandPayload::DockListWindows {
                slot_id: Some(new_slot.id.clone()),
                anchor_id: None,
            },
            &mut inner,
            &mut ctx,
        )
        .expect("DockListWindows");
        let matched = list_val
            .as_array()
            .and_then(|arr| {
                arr.iter()
                    .find(|w| w["identity"]["hwnd"].as_i64() == Some(lw.identity.hwnd as i64))
            })
            .and_then(|w| w["matches_slot_target"].as_bool());
        assert_eq!(
            matched,
            Some(true),
            "DockListWindows must evaluate matches_slot_target against ambiguous_slot_config"
        );

        // Pre-claim lw.identity.hwnd as already owned so claim_and_attach_dock_identity fails
        // cleanly AFTER passing 5-field identity verification AND target agreement — without
        // actually moving any desktop window during unit tests.
        let _ = inner
            .dock_ownership
            .claim_tentative(lw.identity.hwnd, "other-slot", false);
        let res = handle(
            CommandPayload::DockAttachWindow {
                slot_id: new_slot.id.clone(),
                identity: WindowIdentityDto {
                    hwnd: lw.identity.hwnd,
                    pid: lw.identity.pid,
                    process_creation_time: lw.identity.process_creation_time,
                    exe_path_normalized: lw.identity.exe_path_normalized.clone(),
                    class_name: lw.identity.class_name.clone(),
                },
            },
            &mut inner,
            &mut ctx,
        );
        let err = res.expect_err("already-owned window must fail claim without moving window");
        let msg = format!("{err:?}");
        assert!(
            !msg.contains("does not match"),
            "DockAttachWindow must validate against new ambiguous_slot_config, not stale old_slot: {msg}"
        );
        assert!(
            inner.dock_runtime.pending_apply_slots.is_empty(),
            "failed ambiguity attach must roll back staged pending_apply_slots"
        );
        assert_eq!(
            inner.dock_runtime.applied_dock_slots[&new_slot.id]
                .target
                .exe_path,
            old_slot.target.exe_path,
            "failed ambiguity attach must preserve prior applied_dock_slots"
        );
        inner.dock_ownership.release_hwnd(lw.identity.hwnd);
    } else {
        // Headless fallback: verify ambiguous_slot_config is preserved on identity verification failure.
        let res = handle(
            CommandPayload::DockAttachWindow {
                slot_id: new_slot.id.clone(),
                identity: WindowIdentityDto {
                    hwnd: 0xB001,
                    pid: 601,
                    process_creation_time: 100,
                    exe_path_normalized: new_exe.to_lowercase(),
                    class_name: new_class,
                },
            },
            &mut inner,
            &mut ctx,
        );
        assert!(res.is_err());
        assert_eq!(
            inner.dock_runtime.slots[&new_slot.id]
                .ambiguous_slot_config
                .as_ref(),
            Some(&new_slot)
        );
    }
}

/// Re-audit `17e0335` P1 #2 regression: `DockListWindows` must evaluate `matches_slot_target`
/// strictly against the authoritative runtime target (matching `DockAttachWindow`), never
/// unsaved Draft edits or Draft-only unapplied slots.
#[test]
fn reaudit17e_dock_list_windows_uses_authoritative_runtime_target_not_unsaved_draft() {
    use crate::api::commands::{handle, CommandContext};
    use crate::api::state::Inner;
    use crate::core::config::{default_config, DockSlotConfig, DockTargetSpec};
    use crate::core::contracts::commands::CommandPayload;
    use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
    use crate::platform::system::HotkeyFailures;
    use std::sync::{Arc, OnceLock};

    let mut cfg = default_config();
    cfg.dock.enabled = true;
    let mut inner = Inner::new(cfg);
    inner.dock_runtime.applied_dock_global.enabled = true;

    let min_px = inner.draft.settings.min_window_px.max(1);
    let Some(lw) = crate::platform::win32::enumerate_live_dock_candidates(min_px)
        .into_iter()
        .next()
    else {
        // Headless CI with no visible desktop windows: nothing to enumerate.
        return;
    };

    let applied_slot = DockSlotConfig {
        id: "slot-rt".into(),
        name: "RuntimeSlot".into(),
        side: DockSide::Right,
        enabled: true,
        target: DockTargetSpec {
            exe_path: r"C:\Apps\AuthoritativeAppliedApp.exe".into(),
            ..Default::default()
        },
        ..DockSlotConfig::default()
    };
    let draft_edited_slot = DockSlotConfig {
        target: DockTargetSpec {
            exe_path: lw.identity.exe_path_normalized.clone(),
            ..Default::default()
        },
        ..applied_slot.clone()
    };
    let draft_only_slot = DockSlotConfig {
        id: "slot-draft-only".into(),
        name: "DraftOnly".into(),
        side: DockSide::Left,
        enabled: true,
        target: DockTargetSpec {
            exe_path: lw.identity.exe_path_normalized.clone(),
            ..Default::default()
        },
        ..DockSlotConfig::default()
    };

    // Applied slot targets AuthoritativeAppliedApp.exe, while unsaved Draft targets `lw`.
    inner
        .dock_runtime
        .applied_dock_slots
        .insert(applied_slot.id.clone(), applied_slot.clone());
    inner.draft.dock.slots.push(draft_edited_slot);
    inner.draft.dock.slots.push(draft_only_slot.clone());

    let queue = Arc::new(NativeQueue::new());
    let hwnd_lock = Arc::new(OnceLock::new());
    let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        hwnd_lock,
        tokio::sync::watch::Sender::new(false),
    );
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    // 1. For `slot-rt`, unsaved Draft matches `lw` but authoritative Applied target does NOT.
    //    `matches_slot_target` MUST be false so picker runs "Update Target & Apply" instead of
    //    failing direct `DockAttachWindow`.
    let list_rt = handle(
        CommandPayload::DockListWindows {
            slot_id: Some(applied_slot.id.clone()),
            anchor_id: None,
        },
        &mut inner,
        &mut ctx,
    )
    .expect("DockListWindows for applied slot");
    let matched_rt = list_rt
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|w| w["identity"]["hwnd"].as_i64() == Some(lw.identity.hwnd as i64))
        })
        .and_then(|w| w["matches_slot_target"].as_bool());
    assert_eq!(
        matched_rt,
        Some(false),
        "DockListWindows must NOT use unsaved Draft target over authoritative applied target"
    );

    // 2. For `slot-draft-only` (never applied), `matches_slot_target` MUST be false so picker
    //    runs "Update Target & Apply" instead of failing direct `DockAttachWindow`.
    let list_draft_only = handle(
        CommandPayload::DockListWindows {
            slot_id: Some(draft_only_slot.id.clone()),
            anchor_id: None,
        },
        &mut inner,
        &mut ctx,
    )
    .expect("DockListWindows for draft-only slot");
    let matched_draft_only = list_draft_only
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|w| w["identity"]["hwnd"].as_i64() == Some(lw.identity.hwnd as i64))
        })
        .and_then(|w| w["matches_slot_target"].as_bool());
    assert_eq!(
        matched_draft_only,
        Some(false),
        "DockListWindows must return matches_slot_target=false for unapplied Draft-only slots"
    );

    // 3. Flip: Applied slot matches `lw`, while unsaved Draft was edited to UnappliedOther.exe.
    //    `matches_slot_target` MUST be true (authoritative runtime target wins over Draft).
    let applied_matching = DockSlotConfig {
        target: DockTargetSpec {
            exe_path: lw.identity.exe_path_normalized.clone(),
            ..Default::default()
        },
        ..applied_slot.clone()
    };
    inner
        .dock_runtime
        .applied_dock_slots
        .insert(applied_slot.id.clone(), applied_matching);
    inner.draft.dock.slots[0].target.exe_path = r"C:\Apps\UnsavedDraftOther.exe".into();

    let list_flipped = handle(
        CommandPayload::DockListWindows {
            slot_id: Some(applied_slot.id.clone()),
            anchor_id: None,
        },
        &mut inner,
        &mut ctx,
    )
    .expect("DockListWindows flipped");
    let matched_flipped = list_flipped
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|w| w["identity"]["hwnd"].as_i64() == Some(lw.identity.hwnd as i64))
        })
        .and_then(|w| w["matches_slot_target"].as_bool());
    assert_eq!(
        matched_flipped,
        Some(true),
        "DockListWindows must match authoritative applied target even when unsaved Draft differs"
    );
}

#[test]
fn m2b_shutdown_restores_zoneflow_minimized_even_when_restore_on_exit_false() {
    use super::shutdown::{run_shutdown_dock_release_with, ShutdownRestoreOps};
    use crate::api::dock::group_tx::visibility::{VisibilityFollowState, VisibilityFollowToken};

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    runtime.applied_dock_global.restore_on_exit = false;

    let t0 = Instant::now();
    let orig = OriginalWindowState::from_visible_rect(
        Rect {
            x: 100,
            y: 100,
            w: 500,
            h: 400,
        },
        false,
        false,
        false,
    );

    // s_zf (7001): MinimizedByZoneFlow -> MUST be restored even when restore_on_exit = false.
    let e1 = runtime.next_identity_epoch();
    let mut s_zf = ManagedSlotRuntime::new("s_zf", DockSide::Right, true);
    s_zf.status = DockSlotStatus::Minimized;
    s_zf.identity_epoch = e1;
    s_zf.attached_identity = Some(test_identity(7001, 3001));
    runtime.slots.insert("s_zf".into(), s_zf);
    runtime.capture_original_state_once(7001, e1, orig);
    ownership.claim_tentative(7001, "s_zf", false).unwrap();
    runtime.visibility_tokens.insert(
        "s_zf".into(),
        VisibilityFollowToken {
            hwnd: 7001,
            identity_epoch: e1,
            anchor_id: "anchor-1".into(),
            anchor_visibility_gen: 1,
            follow_tx_id: 1,
            state: VisibilityFollowState::MinimizedByZoneFlow,
        },
    );

    // s_user (7002): user-minimized (no ZoneFlow token) -> MUST NOT be restored.
    let e2 = runtime.next_identity_epoch();
    let mut s_user = ManagedSlotRuntime::new("s_user", DockSide::Left, true);
    s_user.status = DockSlotStatus::Minimized;
    s_user.identity_epoch = e2;
    s_user.attached_identity = Some(test_identity(7002, 3002));
    runtime.slots.insert("s_user".into(), s_user);
    runtime.capture_original_state_once(7002, e2, orig);
    ownership.claim_tentative(7002, "s_user", false).unwrap();

    // Idle relative binding (7003) -> MUST be released when restore_on_exit = false.
    let e3 = runtime.next_identity_epoch();
    ownership.claim_tentative(7003, "rel_slot", false).unwrap();
    runtime.relative_bindings.insert(
        "rel_slot".into(),
        crate::api::dock::RelativeBinding {
            owner_key: crate::core::dock::DockOwnerKey::Slot("rel_slot".into()),
            hwnd: 7003,
            identity_epoch: e3,
            identity: test_identity(7003, 3003),
        },
    );

    struct Ops {
        now: Instant,
        restored_minimized: Vec<isize>,
        restored_rects: Vec<isize>,
    }
    impl ShutdownRestoreOps for Ops {
        fn now(&self) -> Instant {
            self.now
        }
        fn sleep(&mut self, dur: Duration) {
            self.now += dur;
        }
        fn observe(&self, hwnd: isize) -> Option<ObservedWindowState> {
            let is_iconic = !self.restored_minimized.contains(&hwnd);
            Some(ObservedWindowState::new(
                Rect {
                    x: 0,
                    y: 0,
                    w: 400,
                    h: 300,
                },
                false,
                is_iconic,
                false,
            ))
        }
        fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
            IdentityVerification::Match
        }
        fn dispatch_restore(
            &mut self,
            hwnd: isize,
            _original: Option<&OriginalWindowState>,
            _target: Rect,
        ) {
            self.restored_rects.push(hwnd);
        }
        fn dispatch_restore_minimized(&mut self, hwnd: isize) {
            self.restored_minimized.push(hwnd);
        }
    }

    let mut ops = Ops {
        now: t0,
        restored_minimized: Vec::new(),
        restored_rects: Vec::new(),
    };
    let _summary =
        run_shutdown_dock_release_with(&mut runtime, &mut ownership, RAW_1080P, &mut ops);
    assert_eq!(ops.restored_minimized, vec![7001]);
    assert!(!runtime.visibility_tokens.contains_key("s_zf"));
    assert!(ops.restored_rects.is_empty());
    assert!(!ownership.is_dock_protected(7003));
    assert!(!runtime.relative_bindings.contains_key("rel_slot"));
}

#[test]
fn m2b_resolve_tracked_target_ref_covers_screen_edge_and_relative_binding() {
    use super::events::{resolve_tracked_target_ref, TrackedTargetRef};

    let mut runtime = DockRuntime::new();
    let e_edge = runtime.next_identity_epoch();
    let mut s = ManagedSlotRuntime::new("edge-1", DockSide::Left, true);
    s.identity_epoch = e_edge;
    s.attached_identity = Some(test_identity(8101, 4101));
    runtime.slots.insert("edge-1".into(), s);

    let e_rel = runtime.next_identity_epoch();
    let owner_key = crate::core::dock::DockOwnerKey::Slot("rel-1".into());
    runtime.relative_bindings.insert(
        "rel-1".into(),
        crate::api::dock::RelativeBinding {
            owner_key: owner_key.clone(),
            hwnd: 8102,
            identity_epoch: e_rel,
            identity: test_identity(8102, 4102),
        },
    );

    assert_eq!(
        resolve_tracked_target_ref(&runtime, 8101, e_edge),
        Some(TrackedTargetRef::ScreenEdge("edge-1".into()))
    );
    assert_eq!(
        resolve_tracked_target_ref(&runtime, 8102, e_rel),
        Some(TrackedTargetRef::RelativeBinding {
            key: "rel-1".into(),
            owner_key,
        })
    );
    assert_eq!(resolve_tracked_target_ref(&runtime, 8102, e_edge), None);
}

#[test]
fn m2c_anchor_crud_and_atomic_delete_reassignment() {
    use crate::api::commands::{handle, CommandContext};
    use crate::core::config::{
        AppAnchorConfig, DockAnchorRef, DockLength, DockOffset, DockPlacement, DockSlotConfig,
        EdgeAlignment, EdgeRelation, EdgeSpan, RelativeDestination, RelativeGeometry,
    };
    use crate::core::contracts::commands::CommandPayload;
    use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
    use crate::platform::system::HotkeyFailures;
    use std::sync::{Arc, OnceLock};

    let cfg = crate::core::config::default_config();
    let mut inner = crate::api::state::Inner::new(cfg);
    let queue = Arc::new(NativeQueue::new());
    let hwnd_lock = Arc::new(OnceLock::new());
    let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        hwnd_lock,
        tokio::sync::watch::Sender::new(false),
    );
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    // Create two anchors.
    let a1 = AppAnchorConfig {
        id: "anchor-a".into(),
        name: "Anchor A".into(),
        ..AppAnchorConfig::default()
    };
    let a2 = AppAnchorConfig {
        id: "anchor-b".into(),
        name: "Anchor B".into(),
        ..AppAnchorConfig::default()
    };
    handle(
        CommandPayload::DockAnchorCreate {
            anchor: Box::new(a1.clone()),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("create anchor-a");
    handle(
        CommandPayload::DockAnchorCreate {
            anchor: Box::new(a2),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("create anchor-b");

    // Duplicate ID rejected.
    assert!(handle(
        CommandPayload::DockAnchorCreate {
            anchor: Box::new(a1.clone()),
        },
        &mut inner,
        &mut ctx,
    )
    .is_err());

    // Update anchor-a name.
    let mut a1_upd = a1;
    a1_upd.name = "Anchor A Updated".into();
    handle(
        CommandPayload::DockAnchorUpdate {
            anchor: Box::new(a1_upd),
            expected_draft_rev: None,
        },
        &mut inner,
        &mut ctx,
    )
    .expect("update anchor-a");
    assert_eq!(inner.draft.dock.app_anchors[0].name, "Anchor A Updated");

    // Attach a relative slot referencing anchor-a.
    inner.draft.dock.slots.push(DockSlotConfig {
        id: "rel-slot-1".into(),
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "anchor-a".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Outside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: false,
            on_anchor_maximize: crate::core::config::AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    });

    // Deleting referenced anchor without reassignment MUST fail.
    assert!(handle(
        CommandPayload::DockAnchorDelete {
            anchor_id: "anchor-a".into(),
            reassign_to_anchor_id: None,
            expected_draft_rev: None,
        },
        &mut inner,
        &mut ctx,
    )
    .is_err());
    assert_eq!(inner.draft.dock.app_anchors.len(), 2);

    // Deleting referenced anchor WITH reassign_to_anchor_id atomically reassigns slot and deletes anchor.
    handle(
        CommandPayload::DockAnchorDelete {
            anchor_id: "anchor-a".into(),
            reassign_to_anchor_id: Some("anchor-b".into()),
            expected_draft_rev: None,
        },
        &mut inner,
        &mut ctx,
    )
    .expect("delete with reassign");
    assert_eq!(inner.draft.dock.app_anchors.len(), 1);
    assert_eq!(inner.draft.dock.app_anchors[0].id, "anchor-b");
    match &inner.draft.dock.slots[0].placement {
        DockPlacement::Relative {
            anchor: DockAnchorRef::App { anchor_id },
            ..
        } => assert_eq!(anchor_id, "anchor-b"),
        other => panic!("unexpected placement: {other:?}"),
    }
}

#[test]
fn m2c_save_relative_geometry_only_preserves_dirty_draft_and_skips_unsaved() {
    use crate::api::state::DockGeometrySaveOutcome;
    use crate::core::config::{
        DockAnchorRef, DockLength, DockOffset, DockPlacement, DockSlotConfig, EdgeAlignment,
        EdgeRelation, EdgeSpan, MonitorSelector, RelativeDestination, RelativeGeometry,
    };

    let tmp_dir = std::env::temp_dir().join(format!(
        "zoneflow_m2c_rel_save_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::create_dir_all(&tmp_dir);
    let cfg_path = tmp_dir.join("config.json");

    let initial_geom = RelativeGeometry::Edge {
        side: DockSide::Right,
        relation: EdgeRelation::Inside,
        thickness: DockLength::Px(320),
        span: EdgeSpan::Stretch,
        alignment: EdgeAlignment::Center,
        along_offset: DockOffset::Px(0),
        gap: DockLength::Px(0),
    };
    let learned_geom = RelativeGeometry::Edge {
        side: DockSide::Right,
        relation: EdgeRelation::Inside,
        thickness: DockLength::Px(420),
        span: EdgeSpan::Stretch,
        alignment: EdgeAlignment::Center,
        along_offset: DockOffset::Px(0),
        gap: DockLength::Px(0),
    };
    let slot = DockSlotConfig {
        id: "rel-saved".into(),
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::Monitor {
                selector: MonitorSelector::Primary,
            },
            geometry: initial_geom,
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: false,
            on_anchor_maximize: crate::core::config::AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    };

    let mut cfg = crate::core::config::default_config();
    cfg.dock.slots.push(slot);
    std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

    let mut inner = crate::api::state::Inner::new(cfg.clone());
    inner.save_path = Some(cfg_path.clone());
    inner.last_saved_json = serde_json::to_string(&cfg).unwrap();

    // Unrelated dirty draft edit must NOT be saved by save_relative_geometry_only.
    inner.draft.dock.enabled = !cfg.dock.enabled;
    assert_eq!(
        inner
            .save_relative_geometry_only("rel-saved", learned_geom)
            .unwrap(),
        DockGeometrySaveOutcome::Saved
    );
    let on_disk: crate::core::config::AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(on_disk.dock.enabled, cfg.dock.enabled);
    match &on_disk.dock.slots[0].placement {
        DockPlacement::Relative { geometry, .. } => assert_eq!(*geometry, learned_geom),
        other => panic!("unexpected placement: {other:?}"),
    }

    // Unsaved slot returns SkippedUnsavedSlot.
    assert_eq!(
        inner
            .save_relative_geometry_only("does-not-exist", learned_geom)
            .unwrap(),
        DockGeometrySaveOutcome::SkippedUnsavedSlot
    );
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn m2c_command_emits_state_change_flags() {
    use crate::core::contracts::commands::CommandPayload;
    use crate::core::contracts::dto::WindowIdentityDto;

    assert!(!CommandPayload::MonitorsList { force: false }.emits_state_change());
    assert!(!CommandPayload::MonitorsList { force: true }.emits_state_change());
    assert!(CommandPayload::DockAnchorCreate {
        anchor: Box::default()
    }
    .emits_state_change());
    assert!(CommandPayload::DockAnchorUpdate {
        anchor: Box::default(),
        expected_draft_rev: None,
    }
    .emits_state_change());
    assert!(CommandPayload::DockAnchorDelete {
        anchor_id: "a".into(),
        reassign_to_anchor_id: None,
        expected_draft_rev: None,
    }
    .emits_state_change());
    assert!(CommandPayload::DockCaptureCurrentPosition {
        slot_id: "s".into(),
        expected_draft_rev: None,
        identity: WindowIdentityDto {
            hwnd: 1,
            pid: 1,
            process_creation_time: 1,
            exe_path_normalized: String::new(),
            class_name: String::new(),
        },
    }
    .emits_state_change());
}

#[test]
fn m3b_anchor_update_and_delete_reject_stale_draft_rev() {
    use crate::api::commands::{handle, CommandContext};
    use crate::core::config::{AppAnchorConfig, AppAnchorMode};
    use crate::core::contracts::commands::CommandPayload;
    use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
    use crate::platform::system::HotkeyFailures;
    use std::sync::{Arc, OnceLock};

    let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
    let queue = Arc::new(NativeQueue::new());
    let hwnd_lock = Arc::new(OnceLock::new());
    let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        hwnd_lock,
        tokio::sync::watch::Sender::new(false),
    );
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    let a1 = AppAnchorConfig {
        id: "anchor-rev-1".into(),
        name: "Anchor Rev".into(),
        mode: AppAnchorMode::Observe,
        ..AppAnchorConfig::default()
    };
    handle(
        CommandPayload::DockAnchorCreate {
            anchor: Box::new(a1.clone()),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("create anchor");
    let current_rev = inner.draft_rev();

    // Stale expected_draft_rev on DockAnchorUpdate must fail with stale_draft_rev.
    let mut a1_upd = a1.clone();
    a1_upd.name = "Updated Name".into();
    let err = handle(
        CommandPayload::DockAnchorUpdate {
            anchor: Box::new(a1_upd.clone()),
            expected_draft_rev: Some(current_rev + 99),
        },
        &mut inner,
        &mut ctx,
    )
    .expect_err("stale update must fail");
    assert!(
        err.to_string().contains("stale_draft_rev"),
        "unexpected error: {err}"
    );
    assert_eq!(inner.draft.dock.app_anchors[0].name, "Anchor Rev");

    // Matching expected_draft_rev on DockAnchorUpdate succeeds and bumps draft_rev.
    handle(
        CommandPayload::DockAnchorUpdate {
            anchor: Box::new(a1_upd),
            expected_draft_rev: Some(current_rev),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("matching rev update succeeds");
    assert_eq!(inner.draft.dock.app_anchors[0].name, "Updated Name");
    assert!(inner.draft_rev() > current_rev);

    // Stale expected_draft_rev on DockAnchorDelete must fail with stale_draft_rev.
    let err = handle(
        CommandPayload::DockAnchorDelete {
            anchor_id: "anchor-rev-1".into(),
            reassign_to_anchor_id: None,
            expected_draft_rev: Some(current_rev),
        },
        &mut inner,
        &mut ctx,
    )
    .expect_err("stale delete must fail");
    assert!(
        err.to_string().contains("stale_draft_rev"),
        "unexpected error: {err}"
    );
    assert_eq!(inner.draft.dock.app_anchors.len(), 1);

    // Matching expected_draft_rev on DockAnchorDelete succeeds.
    let latest_rev = inner.draft_rev();
    handle(
        CommandPayload::DockAnchorDelete {
            anchor_id: "anchor-rev-1".into(),
            reassign_to_anchor_id: None,
            expected_draft_rev: Some(latest_rev),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("matching rev delete succeeds");
    assert!(inner.draft.dock.app_anchors.is_empty());
}

#[test]
fn m3b_monitors_list_caches_by_topology_gen_and_includes_friendly_name_field() {
    use crate::api::commands::{handle, CommandContext};
    use crate::core::contracts::commands::CommandPayload;
    use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
    use crate::platform::system::HotkeyFailures;
    use std::sync::{Arc, OnceLock};

    let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
    let queue = Arc::new(NativeQueue::new());
    let hwnd_lock = Arc::new(OnceLock::new());
    let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        hwnd_lock,
        tokio::sync::watch::Sender::new(false),
    );
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    // Seed cache for current topology_gen and verify MonitorsList serves cached payload.
    let current_gen = inner.dock_runtime.topology_gen;
    let cached_payload = serde_json::json!({
        "topology_gen": current_gen,
        "monitors": [{
            "display_name": "\\\\.\\DISPLAY1",
            "friendly_name": "Dell U2723QE",
            "is_primary": true,
            "work_area": { "x": 0, "y": 0, "w": 2560, "h": 1400 },
            "bounds": { "x": 0, "y": 0, "w": 2560, "h": 1440 }
        }]
    });
    inner.monitors_cache = Some((current_gen, cached_payload.clone()));

    let res = handle(
        CommandPayload::MonitorsList { force: false },
        &mut inner,
        &mut ctx,
    )
    .expect("cached monitors");
    assert_eq!(res, cached_payload);

    // Explicit force=true bypasses the same-generation cache and refreshes live monitors.
    let forced = handle(
        CommandPayload::MonitorsList { force: true },
        &mut inner,
        &mut ctx,
    )
    .expect("forced monitors");
    assert_ne!(forced, cached_payload);
    assert_eq!(
        forced.get("topology_gen").and_then(|v| v.as_u64()),
        Some(current_gen)
    );
    assert_eq!(
        inner.monitors_cache.as_ref().map(|(g, _)| *g),
        Some(current_gen)
    );

    // Bumping topology_gen invalidates cache and refreshes with new topology_gen.
    inner.dock_runtime.topology_gen = current_gen + 1;
    let refreshed = handle(
        CommandPayload::MonitorsList { force: false },
        &mut inner,
        &mut ctx,
    )
    .expect("refreshed monitors");
    assert_eq!(
        refreshed.get("topology_gen").and_then(|v| v.as_u64()),
        Some(current_gen + 1)
    );
    assert!(refreshed
        .get("monitors")
        .and_then(|v| v.as_array())
        .is_some());
    assert_eq!(
        inner.monitors_cache.as_ref().map(|(g, _)| *g),
        Some(current_gen + 1)
    );
}

#[test]
fn m2_reaudit_shutdown_restore_on_exit_restores_relative_binding() {
    use crate::api::dock::shutdown::{run_shutdown_dock_release_with, ShutdownRestoreOps};
    use crate::api::dock::RelativeBinding;
    use crate::core::dock::DockOwnerKey;
    use crate::platform::win32::OriginalWindowState;

    let mut rt = DockRuntime::new();
    rt.applied_dock_global.restore_on_exit = true;
    let mut own = DockOwnershipRegistry::default();
    let hwnd: isize = 0x7711;
    let id = WindowIdentity {
        hwnd,
        pid: 901,
        process_creation_time: 500,
        exe_path_normalized: "c:\\app\\comp.exe".into(),
        class_name: "CompWnd".into(),
    };
    let orig_rect = Rect {
        x: 100,
        y: 100,
        w: 400,
        h: 300,
    };
    let orig = OriginalWindowState {
        placement: Default::default(),
        visible_rect: orig_rect,
        was_topmost: false,
        was_zoomed: false,
        was_iconic: false,
    };
    let epoch = 1u64;
    rt.capture_original_state_once(hwnd, epoch, orig);
    let owner_key = DockOwnerKey::Slot("rel-comp".into());
    let _ = own.claim_tentative_owner(hwnd, owner_key.clone());
    rt.relative_bindings.insert(
        "rel-comp".into(),
        RelativeBinding {
            owner_key,
            hwnd,
            identity_epoch: epoch,
            identity: id,
        },
    );

    struct MockRestoreOps {
        restored: Vec<isize>,
        orig_rect: Rect,
    }
    impl ShutdownRestoreOps for MockRestoreOps {
        fn observe(&self, hwnd: isize) -> Option<ObservedWindowState> {
            let is_restored = self.restored.contains(&hwnd);
            let rect = if is_restored {
                self.orig_rect
            } else {
                Rect {
                    x: 1500,
                    y: 0,
                    w: 320,
                    h: 1040,
                }
            };
            Some(ObservedWindowState {
                visible: rect,
                is_visible: true,
                is_iconic: false,
                is_zoomed: false,
                is_topmost: false,
            })
        }
        fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
            IdentityVerification::Match
        }
        fn dispatch_restore(
            &mut self,
            hwnd: isize,
            _original: Option<&OriginalWindowState>,
            _target: Rect,
        ) {
            self.restored.push(hwnd);
        }
        fn sleep(&mut self, _dur: Duration) {}
    }

    let mut ops = MockRestoreOps {
        restored: Vec::new(),
        orig_rect,
    };
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    let summary = run_shutdown_dock_release_with(&mut rt, &mut own, raw, &mut ops);
    assert_eq!(summary.restored, 1);
    assert_eq!(ops.restored.as_slice(), &[hwnd]);
    assert!(
        !rt.relative_bindings.contains_key("rel-comp"),
        "relative binding must be cleared after restore_on_exit"
    );
    assert!(
        !own.is_dock_protected(hwnd),
        "ownership must be released after relative binding restore_on_exit"
    );
}

#[test]
fn m2_reaudit_lifecycle_events_route_relative_binding_destroy_and_minimize() {
    use crate::api::dock::events::handle_dock_lifecycle_batch;
    use crate::api::dock::RelativeBinding;
    use crate::core::contracts::commands::DockLifecycleEvent;
    use crate::core::dock::DockOwnerKey;

    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::default();
    let cfg = crate::core::config::DockConfig {
        enabled: true,
        ..Default::default()
    };
    let hwnd: isize = 0x7722;
    let id = WindowIdentity {
        hwnd,
        pid: 902,
        process_creation_time: 600,
        exe_path_normalized: "c:\\app\\comp.exe".into(),
        class_name: "CompWnd".into(),
    };
    let owner_key = DockOwnerKey::Slot("rel-1".into());
    let _ = own.claim_tentative_owner(hwnd, owner_key.clone());
    rt.relative_bindings.insert(
        "rel-1".into(),
        RelativeBinding {
            owner_key,
            hwnd,
            identity_epoch: 1,
            identity: id,
        },
    );

    let now = Instant::now();
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };

    // MinimizeStart on a relative binding must not panic and should cleanly resolve.
    let (_ms, _shown, _relayout, _changed) = handle_dock_lifecycle_batch(
        &mut rt,
        &mut own,
        &cfg,
        raw,
        &[DockLifecycleEvent::MinimizeStart {
            hwnd,
            binding_epoch: 1,
        }],
        now,
        |_| None,
        |_| IdentityVerification::Match,
    );

    // Destroyed on a relative binding with ConfirmedGoneOrReplaced must release it.
    let (_ms, _shown, relayout, changed) = handle_dock_lifecycle_batch(
        &mut rt,
        &mut own,
        &cfg,
        raw,
        &[DockLifecycleEvent::Destroyed {
            hwnd,
            binding_epoch: 1,
        }],
        now,
        |_| None,
        |_| IdentityVerification::ConfirmedGoneOrReplaced,
    );
    assert!(changed);
    assert!(relayout);
    assert!(
        !rt.relative_bindings.contains_key("rel-1"),
        "Destroyed relative binding must be cleaned up"
    );
    assert!(
        !own.is_dock_protected(hwnd),
        "Destroyed relative binding must release ownership"
    );
}

#[test]
fn m2_reaudit_slot_patch_placement_and_dock_state_dto_fields() {
    use crate::api::commands::{handle, CommandContext};
    use crate::core::config::{
        AppAnchorConfig, AppAnchorMode, DockAnchorRef, DockLength, DockOffset, DockPlacement,
        DockSlotConfig, EdgeAlignment, EdgeRelation, EdgeSpan, MonitorSelector,
        RelativeDestination, RelativeGeometry,
    };
    use crate::core::contracts::commands::CommandPayload;
    use crate::core::contracts::dto::DockSlotPatchDto;
    use crate::core::dock::DockSide;
    use crate::platform::system::HotkeyFailures;

    let mut cfg = crate::core::config::default_config();
    cfg.dock.slots.push(DockSlotConfig {
        id: "slot-p".into(),
        ..DockSlotConfig::default()
    });
    cfg.dock.app_anchors.push(AppAnchorConfig {
        id: "ide".into(),
        mode: AppAnchorMode::MakeRoom,
        ..AppAnchorConfig::default()
    });
    let mut inner = crate::api::state::Inner::new(cfg);
    inner.dock_runtime.on_wts_registration_failed();

    let dto = inner.dock_state_dto();
    assert!(dto.applied_anchors.contains_key("ide"));
    assert!(dto.dpi_awareness_verified);
    assert!(dto.wts_registration_degraded);

    let new_placement = DockPlacement::Relative {
        anchor: DockAnchorRef::Monitor {
            selector: MonitorSelector::Primary,
        },
        geometry: RelativeGeometry::Edge {
            side: DockSide::Right,
            relation: EdgeRelation::Inside,
            thickness: DockLength::Px(300),
            span: EdgeSpan::Stretch,
            alignment: EdgeAlignment::Center,
            along_offset: DockOffset::Px(0),
            gap: DockLength::Px(0),
        },
        destination: RelativeDestination::AnchorMonitor,
        min_width_px: 160,
        min_height_px: 160,
        hide_with_target: false,
        on_anchor_maximize: crate::core::config::AnchorMaximizePolicy::YieldWhileMaximized,
    };
    let patch = DockSlotPatchDto {
        placement: Some(new_placement.clone()),
        ..DockSlotPatchDto::default()
    };
    assert!(
        patch.touches_geometry(),
        "placement patch must trigger touches_geometry() stale_draft_rev guard"
    );

    let (notifier, shutdown) = wp6_test_notifier_and_shutdown();
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    // Stale draft_rev must be rejected.
    let stale_err = handle(
        CommandPayload::DockSlotPatch {
            id: "slot-p".into(),
            expected_draft_rev: Some(inner.draft_rev() + 99),
            patch: Box::new(patch.clone()),
        },
        &mut inner,
        &mut ctx,
    );
    assert!(stale_err.is_err());

    // Matching draft_rev succeeds and updates placement.
    let ok = handle(
        CommandPayload::DockSlotPatch {
            id: "slot-p".into(),
            expected_draft_rev: Some(inner.draft_rev()),
            patch: Box::new(patch),
        },
        &mut inner,
        &mut ctx,
    );
    assert!(ok.is_ok(), "placement patch should succeed: {ok:?}");
    assert_eq!(inner.draft.dock.slots[0].placement, new_placement);
}

#[test]
fn m2_reaudit_work_area_changed_paused_arms_topology_settle_without_dispatch() {
    use crate::api::commands::{handle, CommandContext};
    use crate::core::contracts::commands::CommandPayload;
    use crate::platform::system::HotkeyFailures;

    let cfg = crate::core::config::default_config();
    let mut inner = crate::api::state::Inner::new(cfg);
    inner.dock_runtime.session_locked = true;
    assert!(inner.dock_runtime.topology_settling.is_none());

    let (notifier, shutdown) = wp6_test_notifier_and_shutdown();
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    let res = handle(
        CommandPayload::DockWorkAreaChanged { gen: 1 },
        &mut inner,
        &mut ctx,
    );
    assert!(res.is_ok());
    assert!(
        inner.dock_runtime.topology_settling.is_some(),
        "DockWorkAreaChanged while paused must arm topology_settling instead of dispatching"
    );
    assert!(
        !inner.dock_runtime.queue.has_any_pending(),
        "must not enqueue any moves while session_locked"
    );
}

#[test]
fn m2_audit_shutdown_timeout_retains_visibility_token_and_increments_timed_out() {
    use super::shutdown::{run_shutdown_dock_release_with, ShutdownRestoreOps};
    use crate::api::dock::group_tx::visibility::{VisibilityFollowState, VisibilityFollowToken};
    use std::time::{Duration, Instant};

    let t0 = Instant::now();
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    runtime.applied_dock_global.restore_on_exit = false;

    let e1 = runtime.next_identity_epoch();
    let mut s_zf = ManagedSlotRuntime::new("s_zf", DockSide::Right, true);
    s_zf.status = DockSlotStatus::Minimized;
    s_zf.identity_epoch = e1;
    s_zf.attached_identity = Some(test_identity(7101, 3101));
    runtime.slots.insert("s_zf".into(), s_zf);
    ownership.claim_tentative(7101, "s_zf", false).unwrap();
    runtime.visibility_tokens.insert(
        "s_zf".into(),
        VisibilityFollowToken {
            hwnd: 7101,
            identity_epoch: e1,
            anchor_id: "anchor-1".into(),
            anchor_visibility_gen: 1,
            follow_tx_id: 1,
            state: VisibilityFollowState::MinimizedByZoneFlow,
        },
    );

    struct StuckIconicOps {
        now: Instant,
        restored_minimized: Vec<isize>,
    }
    impl ShutdownRestoreOps for StuckIconicOps {
        fn now(&self) -> Instant {
            self.now
        }
        fn sleep(&mut self, dur: Duration) {
            self.now += dur;
        }
        fn observe(&self, _hwnd: isize) -> Option<ObservedWindowState> {
            Some(ObservedWindowState::new(
                Rect {
                    x: 0,
                    y: 0,
                    w: 400,
                    h: 300,
                },
                false,
                true,
                false,
            ))
        }
        fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
            IdentityVerification::Match
        }
        fn dispatch_restore(
            &mut self,
            _hwnd: isize,
            _original: Option<&OriginalWindowState>,
            _target: Rect,
        ) {
        }
        fn dispatch_restore_minimized(&mut self, hwnd: isize) {
            self.restored_minimized.push(hwnd);
        }
    }

    let mut ops = StuckIconicOps {
        now: t0,
        restored_minimized: Vec::new(),
    };
    let summary = run_shutdown_dock_release_with(&mut runtime, &mut ownership, RAW_1080P, &mut ops);
    assert_eq!(ops.restored_minimized, vec![7101]);
    assert!(
        summary.timed_out >= 1,
        "unsettled minimize restore must increment summary.timed_out"
    );
    assert!(
        runtime.visibility_tokens.contains_key("s_zf"),
        "visibility token must be retained when shutdown restore does not settle"
    );
}

#[test]
fn m2_audit_observe_anchor_skipped_on_restore_on_exit_true() {
    use super::shutdown::{run_shutdown_dock_release_with, ShutdownRestoreOps};
    use std::time::{Duration, Instant};

    let t0 = Instant::now();
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    runtime.applied_dock_global.restore_on_exit = true;

    let e_obs = runtime.next_identity_epoch();
    // Observe anchor is registered in relative_bindings WITHOUT claiming ownership.
    runtime.relative_bindings.insert(
        "obs-1".into(),
        crate::api::dock::RelativeBinding {
            owner_key: crate::core::dock::DockOwnerKey::AnchorGroup("obs-1".into()),
            hwnd: 8201,
            identity_epoch: e_obs,
            identity: test_identity(8201, 4201),
        },
    );

    struct RecordingOps {
        now: Instant,
        restored_rects: Vec<isize>,
    }
    impl ShutdownRestoreOps for RecordingOps {
        fn now(&self) -> Instant {
            self.now
        }
        fn sleep(&mut self, dur: Duration) {
            self.now += dur;
        }
        fn observe(&self, _hwnd: isize) -> Option<ObservedWindowState> {
            None
        }
        fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
            IdentityVerification::Match
        }
        fn dispatch_restore(
            &mut self,
            hwnd: isize,
            _original: Option<&OriginalWindowState>,
            _target: Rect,
        ) {
            self.restored_rects.push(hwnd);
        }
        fn dispatch_restore_minimized(&mut self, _hwnd: isize) {}
    }

    let mut ops = RecordingOps {
        now: t0,
        restored_rects: Vec::new(),
    };
    let _summary =
        run_shutdown_dock_release_with(&mut runtime, &mut ownership, RAW_1080P, &mut ops);
    assert!(
        ops.restored_rects.is_empty(),
        "unowned Observe anchor must NEVER be moved during shutdown restore"
    );
    assert!(
        !runtime.relative_bindings.contains_key("obs-1"),
        "Observe anchor binding should be removed cleanly on shutdown"
    );
}

#[test]
fn m2_audit_anchor_minimize_start_and_end_drive_visibility_follow_lifecycle() {
    use super::events::handle_dock_lifecycle_batch;
    use crate::core::config::{
        DockAnchorRef, DockConfig, DockLength, DockOffset, DockPlacement, DockSlotConfig,
        EdgeAlignment, EdgeRelation, EdgeSpan, RelativeDestination, RelativeGeometry,
    };
    use crate::core::contracts::commands::DockLifecycleEvent;
    use std::time::Instant;

    let now = Instant::now();
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();

    let e_anc = runtime.next_identity_epoch();
    let e_comp = runtime.next_identity_epoch();
    runtime.relative_bindings.insert(
        "anc-1".into(),
        crate::api::dock::RelativeBinding {
            owner_key: crate::core::dock::DockOwnerKey::AnchorGroup("anc-1".into()),
            hwnd: 9101,
            identity_epoch: e_anc,
            identity: test_identity(9101, 5101),
        },
    );
    runtime.relative_bindings.insert(
        "comp-1".into(),
        crate::api::dock::RelativeBinding {
            owner_key: crate::core::dock::DockOwnerKey::Slot("comp-1".into()),
            hwnd: 9102,
            identity_epoch: e_comp,
            identity: test_identity(9102, 5102),
        },
    );

    let mut dock_cfg = DockConfig::default();
    dock_cfg.slots.push(DockSlotConfig {
        id: "comp-1".into(),
        name: "Companion".into(),
        enabled: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "anc-1".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Outside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: true,
            on_anchor_maximize: crate::core::config::AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    });

    let observe_open = |_hwnd: isize| {
        Some(ObservedWindowState::new(
            Rect {
                x: 100,
                y: 100,
                w: 300,
                h: 400,
            },
            false,
            false,
            false,
        ))
    };

    let _out1 = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MinimizeStart {
            hwnd: 9101,
            binding_epoch: e_anc,
        }],
        now,
        observe_open,
        |_| IdentityVerification::Match,
    );
    assert_eq!(
        runtime.anchor_visibility_gens.get("anc-1").copied(),
        Some(1),
        "anchor MinimizeStart must bump anchor_visibility_gens"
    );
    assert!(
        runtime.visibility_tokens.contains_key("comp-1"),
        "anchor MinimizeStart must plan visibility follow token for hide_with_target companion"
    );

    let _out2 = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MinimizeEnd {
            hwnd: 9101,
            binding_epoch: e_anc,
        }],
        now,
        observe_open,
        |_| IdentityVerification::Match,
    );
    assert_eq!(
        runtime.anchor_visibility_gens.get("anc-1").copied(),
        Some(2),
        "anchor MinimizeEnd must bump anchor_visibility_gens"
    );
}

#[test]
fn m2_self_audit_visibility_follow_dispatches_and_settles_through_coordinator() {
    use super::coordinator::step_verifications;
    use super::events::handle_dock_lifecycle_batch;
    use crate::api::dock::group_tx::visibility::VisibilityFollowState;
    use crate::core::config::{
        DockAnchorRef, DockConfig, DockLength, DockOffset, DockPlacement, DockSlotConfig,
        EdgeAlignment, EdgeRelation, EdgeSpan, RelativeDestination, RelativeGeometry,
    };
    use crate::core::contracts::commands::DockLifecycleEvent;
    use crate::core::dock::MoveKind;
    use std::time::{Duration, Instant};

    let t0 = Instant::now();
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();

    let e_anc = runtime.next_identity_epoch();
    let e_comp = runtime.next_identity_epoch();
    runtime.relative_bindings.insert(
        "anc-1".into(),
        crate::api::dock::RelativeBinding {
            owner_key: crate::core::dock::DockOwnerKey::AnchorGroup("anc-1".into()),
            hwnd: 9201,
            identity_epoch: e_anc,
            identity: test_identity(9201, 5201),
        },
    );
    runtime.relative_bindings.insert(
        "comp-1".into(),
        crate::api::dock::RelativeBinding {
            owner_key: crate::core::dock::DockOwnerKey::Slot("comp-1".into()),
            hwnd: 9202,
            identity_epoch: e_comp,
            identity: test_identity(9202, 5202),
        },
    );

    let mut dock_cfg = DockConfig::default();
    dock_cfg.slots.push(DockSlotConfig {
        id: "comp-1".into(),
        name: "Companion".into(),
        enabled: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "anc-1".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Outside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: true,
            on_anchor_maximize: crate::core::config::AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    });

    let comp_rect = Rect {
        x: 100,
        y: 100,
        w: 300,
        h: 400,
    };
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MinimizeStart {
            hwnd: 9201,
            binding_epoch: e_anc,
        }],
        t0,
        |_| Some(ObservedWindowState::new(comp_rect, false, false, false)),
        |_| IdentityVerification::Match,
    );
    assert_eq!(runtime.pending_visibility_dispatches.len(), 1);
    assert_eq!(
        runtime.pending_visibility_dispatches[0].kind,
        MoveKind::MinimizeFollow
    );
    runtime.pending_visibility_dispatches.clear();

    // Two stable iconic observations settle MinimizeFollow -> MinimizedByZoneFlow.
    let mut t = t0;
    for _ in 0..4 {
        t += Duration::from_millis(60);
        let _ = step_verifications(
            &mut runtime,
            &mut ownership,
            RAW_1080P,
            t,
            |_| Some(ObservedWindowState::new(comp_rect, false, true, false)),
            |_| IdentityVerification::Match,
        );
    }
    assert_eq!(
        runtime.visibility_tokens.get("comp-1").map(|tok| tok.state),
        Some(VisibilityFollowState::MinimizedByZoneFlow),
        "MinimizeFollow settlement must promote token to MinimizedByZoneFlow"
    );

    // Anchor MinimizeEnd enqueues RestoreFollow for immediate dispatch.
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MinimizeEnd {
            hwnd: 9201,
            binding_epoch: e_anc,
        }],
        t,
        |_| Some(ObservedWindowState::new(comp_rect, false, true, false)),
        |_| IdentityVerification::Match,
    );
    assert_eq!(runtime.pending_visibility_dispatches.len(), 1);
    assert_eq!(
        runtime.pending_visibility_dispatches[0].kind,
        MoveKind::RestoreFollow
    );
    runtime.pending_visibility_dispatches.clear();

    // Two stable non-iconic observations settle RestoreFollow and clear the token.
    for _ in 0..4 {
        t += Duration::from_millis(60);
        let _ = step_verifications(
            &mut runtime,
            &mut ownership,
            RAW_1080P,
            t,
            |_| Some(ObservedWindowState::new(comp_rect, false, false, false)),
            |_| IdentityVerification::Match,
        );
    }
    assert!(
        !runtime.visibility_tokens.contains_key("comp-1"),
        "RestoreFollow settlement must clear visibility token"
    );
}

#[test]
fn m2_self_audit_bound_relative_slot_skipped_by_window_shown() {
    use super::events::{evaluate_window_shown_for_dock, WindowShownDecision};
    use crate::core::config::{
        DockAnchorRef, DockConfig, DockLength, DockOffset, DockPlacement, DockSlotConfig,
        EdgeAlignment, EdgeRelation, EdgeSpan, RelativeDestination, RelativeGeometry,
    };

    let mut runtime = DockRuntime::new();
    let ownership = DockOwnershipRegistry::new();
    let e = runtime.next_identity_epoch();
    runtime.relative_bindings.insert(
        "rel-bound".into(),
        crate::api::dock::RelativeBinding {
            owner_key: crate::core::dock::DockOwnerKey::Slot("rel-bound".into()),
            hwnd: 9301,
            identity_epoch: e,
            identity: test_identity(9301, 5301),
        },
    );

    let mut dock_cfg = DockConfig {
        enabled: true,
        ..DockConfig::default()
    };
    dock_cfg.slots.push(DockSlotConfig {
        id: "rel-bound".into(),
        name: "Bound Relative".into(),
        enabled: true,
        auto_reattach: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "anc-1".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Outside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: false,
            on_anchor_maximize: crate::core::config::AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    });

    let dec =
        evaluate_window_shown_for_dock(&mut runtime, &ownership, &dock_cfg, 9302, false, |_| true);
    assert_eq!(
        dec,
        WindowShownDecision::NoOp,
        "already-bound Relative slot must not match a second window"
    );
}

#[test]
fn m2_self_audit_shutdown_skips_quarantined_visibility_token_without_bypass() {
    use super::coordinator::step_verifications;
    use super::shutdown::{run_shutdown_dock_release_with, ShutdownRestoreOps};
    use crate::api::dock::group_tx::visibility::{VisibilityFollowState, VisibilityFollowToken};
    use crate::core::dock::PendingMove;
    use std::time::{Duration, Instant};

    let t0 = Instant::now();
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    runtime.applied_dock_global.restore_on_exit = false;

    let e1 = runtime.next_identity_epoch();
    let rect = Rect {
        x: 0,
        y: 0,
        w: 400,
        h: 300,
    };
    let target = Rect {
        x: 500,
        y: 0,
        w: 400,
        h: 300,
    };
    let mut s_zf = ManagedSlotRuntime::new("s_q", DockSide::Right, true);
    s_zf.status = DockSlotStatus::Quarantined;
    s_zf.identity_epoch = e1;
    s_zf.attached_identity = Some(test_identity(7401, 3401));
    runtime.slots.insert("s_q".into(), s_zf);
    ownership.claim_tentative(7401, "s_q", false).unwrap();
    runtime.visibility_tokens.insert(
        "s_q".into(),
        VisibilityFollowToken {
            hwnd: 7401,
            identity_epoch: e1,
            anchor_id: "anchor-1".into(),
            anchor_visibility_gen: 1,
            follow_tx_id: 1,
            state: VisibilityFollowState::MinimizedByZoneFlow,
        },
    );

    // Put HWND 7401 into Quarantine in PendingMoveQueue via timeout in step_verifications.
    let tx_id = runtime.next_tx_id();
    let mv = PendingMove::new(tx_id, 7401, rect, target, target, t0, 1).with_identity_epoch(e1);
    runtime.queue.enqueue(mv);
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t0 + Duration::from_secs(2),
        |_| Some(ObservedWindowState::new(rect, false, true, false)),
        |_| IdentityVerification::Match,
    );
    assert!(runtime.queue.is_quarantined(7401));

    struct QuarantinedOps {
        now: Instant,
        restored_minimized: Vec<isize>,
    }
    impl ShutdownRestoreOps for QuarantinedOps {
        fn now(&self) -> Instant {
            self.now
        }
        fn sleep(&mut self, dur: Duration) {
            self.now += dur;
        }
        fn observe(&self, _hwnd: isize) -> Option<ObservedWindowState> {
            Some(ObservedWindowState::new(
                Rect {
                    x: 0,
                    y: 0,
                    w: 400,
                    h: 300,
                },
                false,
                true,
                false,
            ))
        }
        fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
            IdentityVerification::Match
        }
        fn dispatch_restore(
            &mut self,
            _hwnd: isize,
            _original: Option<&OriginalWindowState>,
            _target: Rect,
        ) {
        }
        fn dispatch_restore_minimized(&mut self, hwnd: isize) {
            self.restored_minimized.push(hwnd);
        }
    }

    let mut ops = QuarantinedOps {
        now: t0 + Duration::from_secs(3),
        restored_minimized: Vec::new(),
    };
    let summary = run_shutdown_dock_release_with(&mut runtime, &mut ownership, RAW_1080P, &mut ops);
    assert!(
        ops.restored_minimized.is_empty(),
        "quarantined HWND must never receive out-of-band dispatch_restore_minimized"
    );
    assert!(
        runtime.visibility_tokens.contains_key("s_q"),
        "visibility token must be retained when HWND is quarantined"
    );
    assert!(summary.skipped >= 1);
}

#[test]
fn m2_reaudit_p1_observe_anchor_removal_never_dispatches_move() {
    use super::coordinator::detach_relative_binding;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();

    // Observe-mode anchor: tracked in relative_bindings as AnchorGroup, NOT owned by
    // DockOwnershipRegistry, and has NO captured OriginalWindowState (read-only).
    let e_obs = runtime.next_identity_epoch();
    let obs_key = "anc-obs".to_string();
    runtime.relative_bindings.insert(
        obs_key.clone(),
        crate::api::dock::RelativeBinding {
            owner_key: crate::core::dock::DockOwnerKey::AnchorGroup("anc-obs".into()),
            hwnd: 9501,
            identity_epoch: e_obs,
            identity: test_identity(9501, 5501),
        },
    );
    assert!(!ownership.is_dock_protected(9501));

    let dispatched = detach_relative_binding(
        &mut runtime,
        &mut ownership,
        &obs_key,
        RAW_1080P,
        0,
        |_| IdentityVerification::Match,
        t0,
    );
    assert!(
        dispatched.is_none(),
        "read-only Observe anchor removal must never dispatch a DetachRestore move"
    );
    assert!(!runtime.relative_bindings.contains_key(&obs_key));
    assert!(runtime.queue.active_hwnds().is_empty());
}

#[test]
fn m2_reaudit_p1_visibility_follow_respects_pause_and_fresh_identity() {
    use super::events::handle_dock_lifecycle_batch;
    use crate::core::config::{
        DockAnchorRef, DockConfig, DockLength, DockOffset, DockPlacement, DockSlotConfig,
        EdgeAlignment, EdgeRelation, EdgeSpan, RelativeDestination, RelativeGeometry,
    };
    use crate::core::contracts::commands::DockLifecycleEvent;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();

    let e_anc = runtime.next_identity_epoch();
    let e_comp = runtime.next_identity_epoch();
    runtime.relative_bindings.insert(
        "anc-gate".into(),
        crate::api::dock::RelativeBinding {
            owner_key: crate::core::dock::DockOwnerKey::AnchorGroup("anc-gate".into()),
            hwnd: 9601,
            identity_epoch: e_anc,
            identity: test_identity(9601, 5601),
        },
    );
    runtime.relative_bindings.insert(
        "comp-gate".into(),
        crate::api::dock::RelativeBinding {
            owner_key: crate::core::dock::DockOwnerKey::Slot("comp-gate".into()),
            hwnd: 9602,
            identity_epoch: e_comp,
            identity: test_identity(9602, 5602),
        },
    );

    let mut dock_cfg = DockConfig::default();
    dock_cfg.slots.push(DockSlotConfig {
        id: "comp-gate".into(),
        name: "Companion".into(),
        enabled: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "anc-gate".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Outside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: true,
            on_anchor_maximize: crate::core::config::AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    });

    let comp_rect = Rect {
        x: 100,
        y: 100,
        w: 300,
        h: 400,
    };

    // 1. Paused dispatch (session lock) must block visibility-follow planning/dispatch.
    runtime.on_session_lock();
    assert!(runtime.is_dispatch_paused());
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MinimizeStart {
            hwnd: 9601,
            binding_epoch: e_anc,
        }],
        t0,
        |_| Some(ObservedWindowState::new(comp_rect, false, false, false)),
        |_| IdentityVerification::Match,
    );
    assert!(runtime.pending_visibility_dispatches.is_empty());
    assert!(runtime.visibility_tokens.is_empty());

    // 2. Resume after settle debounce, then fail fresh identity verification (QueryFailure) -> blocked.
    runtime.on_session_unlock(t0 + Duration::from_secs(1));
    let _ = runtime.poll_topology_settle(t0 + Duration::from_secs(3));
    assert!(!runtime.is_dispatch_paused());
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MinimizeStart {
            hwnd: 9601,
            binding_epoch: e_anc,
        }],
        t0 + Duration::from_secs(4),
        |_| Some(ObservedWindowState::new(comp_rect, false, false, false)),
        |_| IdentityVerification::QueryFailure,
    );
    assert!(runtime.pending_visibility_dispatches.is_empty());
    assert!(runtime.visibility_tokens.is_empty());

    // 3. Companion ConfirmedGoneOrReplaced -> blocked and no token created.
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MinimizeStart {
            hwnd: 9601,
            binding_epoch: e_anc,
        }],
        t0 + Duration::from_secs(5),
        |_| Some(ObservedWindowState::new(comp_rect, false, false, false)),
        |id| {
            if id.hwnd == 9602 {
                IdentityVerification::ConfirmedGoneOrReplaced
            } else {
                IdentityVerification::Match
            }
        },
    );
    assert!(runtime.pending_visibility_dispatches.is_empty());
    assert!(runtime.visibility_tokens.is_empty());
}

#[test]
fn m2_reaudit_p1_hidden_and_shown_anchor_drive_visibility_follow_and_arm_show_hook() {
    use super::events::handle_dock_lifecycle_batch;
    use crate::api::dock::VisibilityFollowState;
    use crate::core::config::{
        DockAnchorRef, DockConfig, DockLength, DockOffset, DockPlacement, DockSlotConfig,
        EdgeAlignment, EdgeRelation, EdgeSpan, RelativeDestination, RelativeGeometry,
    };
    use crate::core::contracts::commands::DockLifecycleEvent;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();

    let e_anc = runtime.next_identity_epoch();
    let e_comp = runtime.next_identity_epoch();
    runtime.relative_bindings.insert(
        "anc-hide".into(),
        crate::api::dock::RelativeBinding {
            owner_key: crate::core::dock::DockOwnerKey::AnchorGroup("anc-hide".into()),
            hwnd: 9701,
            identity_epoch: e_anc,
            identity: test_identity(9701, 5701),
        },
    );
    runtime.relative_bindings.insert(
        "comp-hide".into(),
        crate::api::dock::RelativeBinding {
            owner_key: crate::core::dock::DockOwnerKey::Slot("comp-hide".into()),
            hwnd: 9702,
            identity_epoch: e_comp,
            identity: test_identity(9702, 5702),
        },
    );

    let mut dock_cfg = DockConfig {
        enabled: true,
        ..Default::default()
    };
    dock_cfg.slots.push(DockSlotConfig {
        id: "comp-hide".into(),
        name: "Companion".into(),
        enabled: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "anc-hide".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Outside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: true,
            on_anchor_maximize: crate::core::config::AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    });

    let comp_rect = Rect {
        x: 100,
        y: 100,
        w: 300,
        h: 400,
    };

    // Anchor hides to tray (EVENT_OBJECT_HIDE -> Hidden while identity still matches).
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        &[DockLifecycleEvent::Hidden {
            hwnd: 9701,
            binding_epoch: e_anc,
        }],
        t0,
        |_| Some(ObservedWindowState::new(comp_rect, false, false, false)),
        |_| IdentityVerification::Match,
    );
    assert_eq!(runtime.pending_visibility_dispatches.len(), 1);
    assert_eq!(
        runtime.pending_visibility_dispatches[0].kind,
        MoveKind::MinimizeFollow
    );
    runtime.pending_visibility_dispatches.clear();

    // Settle MinimizeFollow -> MinimizedByZoneFlow.
    let mut t = t0;
    for _ in 0..4 {
        t += Duration::from_millis(60);
        let _ = step_verifications(
            &mut runtime,
            &mut ownership,
            RAW_1080P,
            t,
            |_| Some(ObservedWindowState::new(comp_rect, false, true, false)),
            |_| IdentityVerification::Match,
        );
    }
    assert_eq!(
        runtime
            .visibility_tokens
            .get("comp-hide")
            .map(|tok| tok.state),
        Some(VisibilityFollowState::MinimizedByZoneFlow)
    );

    // Even though all slots are bound, `watching_show` MUST stay armed while visibility tokens exist!
    runtime.mark_native_sync_dirty();
    let (sync_state, _) = runtime.build_native_sync_snapshot(&dock_cfg);
    assert!(
        sync_state.expect("dirty native sync").2,
        "EVENT_OBJECT_SHOW must stay armed so hidden anchors returning from tray restore companions"
    );

    // Anchor returns from tray (EVENT_OBJECT_SHOW -> WindowShown).
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        &[DockLifecycleEvent::WindowShown {
            hwnd: 9701,
            auto_snap_eligible: false,
        }],
        t + Duration::from_millis(20),
        |_| Some(ObservedWindowState::new(comp_rect, false, true, false)),
        |_| IdentityVerification::Match,
    );
    assert_eq!(runtime.pending_visibility_dispatches.len(), 1);
    assert_eq!(
        runtime.pending_visibility_dispatches[0].kind,
        MoveKind::RestoreFollow
    );
}

#[test]
fn m2_reaudit_p1_relative_drag_and_makeroom_envelope_commit_only_on_group_verified() {
    use super::coordinator::DockDispatchAction;
    use super::group_tx::{
        advance_active_group_tx_on_failed, advance_active_group_tx_on_settled,
        reconcile_relative_groups_for_config_with_native_gate, PreTxWindowState,
        ResolvedRelativeWindow,
    };
    use crate::core::config::{
        AppAnchorConfig, AppAnchorMode, DockAnchorRef, DockConfig, DockLength, DockOffset,
        DockPlacement, DockSlotConfig, EdgeAlignment, EdgeRelation, EdgeSpan, RelativeDestination,
        RelativeGeometry,
    };
    use crate::core::dock::MonitorInfo;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();

    let monitors = vec![MonitorInfo {
        display_name: "DISPLAY1".into(),
        monitor_rect: RAW_1080P,
        work_area: RAW_1080P,
        is_primary: true,
    }];
    let mut dock_cfg = DockConfig {
        enabled: true,
        ..Default::default()
    };
    dock_cfg.app_anchors.push(AppAnchorConfig {
        id: "anc-mr".into(),
        name: "MakeRoom Anchor".into(),
        mode: AppAnchorMode::MakeRoom,
        ..AppAnchorConfig::default()
    });
    let base_geom = RelativeGeometry::Edge {
        side: DockSide::Right,
        relation: EdgeRelation::Inside,
        thickness: DockLength::Px(300),
        span: EdgeSpan::Stretch,
        alignment: EdgeAlignment::Center,
        along_offset: DockOffset::Px(0),
        gap: DockLength::Px(0),
    };
    dock_cfg.slots.push(DockSlotConfig {
        id: "comp-mr".into(),
        name: "Companion".into(),
        enabled: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "anc-mr".into(),
            },
            geometry: base_geom,
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: false,
            on_anchor_maximize: crate::core::config::AnchorMaximizePolicy::YieldWhileMaximized,
        },
        auto_reattach: true,
        ..DockSlotConfig::default()
    });

    let proposed_geom = RelativeGeometry::Edge {
        side: DockSide::Right,
        relation: EdgeRelation::Inside,
        thickness: DockLength::Px(360),
        span: EdgeSpan::Stretch,
        alignment: EdgeAlignment::Center,
        along_offset: DockOffset::Px(0),
        gap: DockLength::Px(0),
    };
    let proposed_envelope = Rect {
        x: 100,
        y: 80,
        w: 1200,
        h: 800,
    };
    let anc_orig = Rect {
        x: 100,
        y: 80,
        w: 900,
        h: 800,
    };
    let comp_orig = Rect {
        x: 1000,
        y: 80,
        w: 300,
        h: 800,
    };

    let make_resolved = |hwnd: isize, pid: u32, epoch: u64, rect: Rect| ResolvedRelativeWindow {
        identity: test_identity(hwnd, pid),
        identity_epoch: epoch,
        current_rect: rect,
        pre_tx_state: PreTxWindowState::default(),
        original_state: Some(OriginalWindowState::from_visible_rect(
            rect, false, false, false,
        )),
        origin_monitor: Some("DISPLAY1".into()),
    };

    // 1. Stage proposed drag geometry + MakeRoom envelope, start group tx, then force rollback.
    runtime
        .pending_relative_geometry_saves
        .insert("comp-mr".into(), proposed_geom);
    runtime
        .pending_make_room_envelopes
        .insert("anc-mr".into(), proposed_envelope);

    let e_anc1 = runtime.next_identity_epoch();
    let e_comp1 = runtime.next_identity_epoch();
    let moves = reconcile_relative_groups_for_config_with_native_gate(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        0,
        &monitors,
        Some(RAW_1080P),
        |_| Some(make_resolved(9801, 5801, e_anc1, anc_orig)),
        |_| Some(make_resolved(9802, 5802, e_comp1, comp_orig)),
        |_| IdentityVerification::Match,
        |_| true,
        t0,
    );
    assert!(!moves.is_empty());

    // Force timeout rollback by returning unchanged rects past deadline, feeding
    // MoveFailed/MoveSettled into the production group-tx advance helpers just like worker.rs.
    let mut t = t0;
    for _ in 0..8 {
        t += Duration::from_secs(1);
        let step = step_verifications(
            &mut runtime,
            &mut ownership,
            RAW_1080P,
            t,
            |h| {
                let r = if h == 9801 { anc_orig } else { comp_orig };
                Some(ObservedWindowState::new(r, false, false, false))
            },
            |_| IdentityVerification::Match,
        );
        for action in step.actions {
            match action {
                DockDispatchAction::MoveQuarantined { hwnd, tx_id, .. } => {
                    let _ = advance_active_group_tx_on_failed(
                        &mut runtime,
                        &mut ownership,
                        hwnd,
                        tx_id,
                        false,
                        true,
                        |_| IdentityVerification::Match,
                        |h| Some(if h == 9801 { anc_orig } else { comp_orig }),
                        t,
                    );
                }
                DockDispatchAction::MoveSettled {
                    hwnd,
                    tx_id,
                    landed,
                    clamped,
                    ..
                } => {
                    let _ = advance_active_group_tx_on_settled(
                        &mut runtime,
                        &mut ownership,
                        hwnd,
                        tx_id,
                        landed,
                        clamped,
                        |_| IdentityVerification::Match,
                        |h| Some(if h == 9801 { anc_orig } else { comp_orig }),
                        t,
                    );
                }
                _ => {}
            }
        }
    }
    assert!(
        runtime.committed_relative_geometry_saves.is_empty(),
        "rolled-back drag must NEVER commit pending relative geometry"
    );
    assert!(
        runtime.pending_relative_geometry_saves.is_empty(),
        "rolled-back drag must clear staged pending relative geometry"
    );
    assert!(
        !runtime.make_room_accepted_envelopes.contains_key("anc-mr"),
        "rolled-back MakeRoom anchor drag must NOT update make_room_accepted_envelopes"
    );

    // 2. Use fresh HWNDs (not quarantined), re-stage proposed geometry + envelope, and verify commit on success.
    runtime
        .pending_relative_geometry_saves
        .insert("comp-mr".into(), proposed_geom);
    runtime
        .pending_make_room_envelopes
        .insert("anc-mr".into(), proposed_envelope);

    let e_anc2 = runtime.next_identity_epoch();
    let e_comp2 = runtime.next_identity_epoch();
    let moves2 = reconcile_relative_groups_for_config_with_native_gate(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        0,
        &monitors,
        Some(RAW_1080P),
        |_| Some(make_resolved(9811, 5811, e_anc2, anc_orig)),
        |_| Some(make_resolved(9812, 5812, e_comp2, comp_orig)),
        |_| IdentityVerification::Match,
        |_| true,
        t,
    );
    assert!(!moves2.is_empty());

    // Land each wave at its exact desired_visible so the group transaction commits.
    for _ in 0..16 {
        t += Duration::from_millis(60);
        let desired_map: std::collections::HashMap<isize, Rect> = runtime
            .queue
            .active_hwnds()
            .into_iter()
            .filter_map(|h| runtime.queue.active(h).map(|m| (h, m.desired_visible)))
            .collect();
        let step = step_verifications(
            &mut runtime,
            &mut ownership,
            RAW_1080P,
            t,
            |h| {
                let r = desired_map.get(&h).copied().unwrap_or(if h == 9811 {
                    anc_orig
                } else {
                    comp_orig
                });
                Some(ObservedWindowState::new(r, false, false, false))
            },
            |_| IdentityVerification::Match,
        );
        for action in step.actions {
            if let DockDispatchAction::MoveSettled {
                hwnd,
                tx_id,
                landed,
                clamped,
                ..
            } = action
            {
                let _ = advance_active_group_tx_on_settled(
                    &mut runtime,
                    &mut ownership,
                    hwnd,
                    tx_id,
                    landed,
                    clamped,
                    |_| IdentityVerification::Match,
                    |h| {
                        Some(desired_map.get(&h).copied().unwrap_or(if h == 9811 {
                            anc_orig
                        } else {
                            comp_orig
                        }))
                    },
                    t,
                );
            }
        }
    }
    assert!(
        runtime
            .committed_relative_geometry_saves
            .iter()
            .any(|(sid, g)| sid == "comp-mr" && g == &proposed_geom),
        "verified group commit must promote staged relative geometry for persistence"
    );
    assert_eq!(
        runtime.make_room_accepted_envelopes.get("anc-mr"),
        Some(&proposed_envelope),
        "verified MakeRoom commit must learn the proposed outer envelope"
    );
}

#[test]
fn m2_reaudit_p1_anchor_launched_after_companion_triggers_reconcile_anchor() {
    use super::events::{evaluate_window_shown_for_dock_with_anchors, WindowShownDecision};
    use crate::core::config::{
        AppAnchorConfig, AppAnchorMode, DockAnchorRef, DockConfig, DockLength, DockOffset,
        DockPlacement, DockSlotConfig, EdgeAlignment, EdgeRelation, EdgeSpan, RelativeDestination,
        RelativeGeometry,
    };

    let mut runtime = DockRuntime::new();
    let ownership = DockOwnershipRegistry::new();
    let mut dock_cfg = DockConfig {
        enabled: true,
        ..Default::default()
    };
    dock_cfg.app_anchors.push(AppAnchorConfig {
        id: "anc-late".into(),
        name: "Late Anchor".into(),
        mode: AppAnchorMode::Observe,
        ..AppAnchorConfig::default()
    });
    dock_cfg.slots.push(DockSlotConfig {
        id: "comp-waiting".into(),
        name: "Waiting Companion".into(),
        enabled: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "anc-late".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Outside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: false,
            on_anchor_maximize: crate::core::config::AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    });

    let decision = evaluate_window_shown_for_dock_with_anchors(
        &mut runtime,
        &ownership,
        &dock_cfg,
        9901,
        true,
        |_| false,
        |anc| anc.id == "anc-late",
    );
    assert_eq!(
        decision,
        WindowShownDecision::ReconcileAnchor {
            anchor_id: "anc-late".into()
        }
    );
}

#[test]
fn m2_reaudit_p1_shutdown_serializes_active_minimize_follow_through_queue() {
    use super::shutdown::{run_shutdown_dock_release_with, ShutdownRestoreOps};
    use crate::api::dock::{VisibilityFollowState, VisibilityFollowToken};
    use crate::core::dock::PendingMove;
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    runtime.applied_dock_global.restore_on_exit = false;
    let t0 = Instant::now();

    let e1 = runtime.next_identity_epoch();
    let rect = Rect {
        x: 200,
        y: 120,
        w: 400,
        h: 300,
    };
    let mut s = ManagedSlotRuntime::new("s_inflight", DockSide::Right, true);
    s.status = DockSlotStatus::Attached;
    s.identity_epoch = e1;
    s.attached_identity = Some(test_identity(9951, 5951));
    runtime.slots.insert("s_inflight".into(), s);
    ownership
        .claim_tentative(9951, "s_inflight", false)
        .unwrap();

    // Enqueue an in-flight MinimizeFollow in PendingMoveQueue with token in Minimizing.
    let min_tx = runtime.next_tx_id();
    let min_mv = PendingMove::new(min_tx, 9951, rect, rect, rect, t0, 3)
        .with_kind(MoveKind::MinimizeFollow)
        .with_expected_state(None, Some(true), None)
        .with_identity_epoch(e1);
    runtime.queue.enqueue(min_mv);
    runtime.record_transaction_identity(9951, e1, "s_inflight".into(), test_identity(9951, 5951));
    runtime.visibility_tokens.insert(
        "s_inflight".into(),
        VisibilityFollowToken {
            hwnd: 9951,
            identity_epoch: e1,
            anchor_id: "anc-1".into(),
            anchor_visibility_gen: 1,
            follow_tx_id: min_tx,
            state: VisibilityFollowState::Minimizing,
        },
    );

    struct SerializedOps {
        now: Instant,
        restored_minimized: Vec<isize>,
    }
    impl ShutdownRestoreOps for SerializedOps {
        fn now(&self) -> Instant {
            self.now
        }
        fn sleep(&mut self, dur: Duration) {
            self.now += dur;
        }
        fn observe(&self, hwnd: isize) -> Option<ObservedWindowState> {
            // Delayed OS minimize lands first (is_iconic = true) until RestoreFollow dispatches.
            let is_iconic = !self.restored_minimized.contains(&hwnd);
            Some(ObservedWindowState::new(
                Rect {
                    x: 200,
                    y: 120,
                    w: 400,
                    h: 300,
                },
                false,
                is_iconic,
                false,
            ))
        }
        fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
            IdentityVerification::Match
        }
        fn dispatch_restore(
            &mut self,
            _hwnd: isize,
            _original: Option<&OriginalWindowState>,
            _target: Rect,
        ) {
        }
        fn dispatch_restore_minimized(&mut self, hwnd: isize) {
            self.restored_minimized.push(hwnd);
        }
    }

    let mut ops = SerializedOps {
        now: t0,
        restored_minimized: Vec::new(),
    };
    let _ = run_shutdown_dock_release_with(&mut runtime, &mut ownership, RAW_1080P, &mut ops);
    assert_eq!(
        ops.restored_minimized,
        vec![9951],
        "in-flight MinimizeFollow must settle via CancellingMinimize and issue one serialized RestoreFollow"
    );
    assert!(
        !runtime.visibility_tokens.contains_key("s_inflight"),
        "visibility token must be cleared only after serialized RestoreFollow verification"
    );
    assert!(runtime.queue.active_hwnds().is_empty());
}

#[test]
fn m2_reaudit2_p1_visibility_intent_preserved_across_pause_and_reconciled_on_resume() {
    use super::events::{handle_dock_lifecycle_batch, reconcile_deferred_anchor_visibility};
    use crate::api::dock::DeferredAnchorVisibility;
    use crate::core::config::{
        DockAnchorRef, DockConfig, DockLength, DockOffset, DockPlacement, DockSlotConfig,
        EdgeAlignment, EdgeRelation, EdgeSpan, RelativeDestination, RelativeGeometry,
    };
    use crate::core::contracts::commands::DockLifecycleEvent;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();

    let e_anc = runtime.next_identity_epoch();
    let e_comp = runtime.next_identity_epoch();
    runtime.relative_bindings.insert(
        "anc-pause".into(),
        crate::api::dock::RelativeBinding {
            owner_key: crate::core::dock::DockOwnerKey::AnchorGroup("anc-pause".into()),
            hwnd: 9801,
            identity_epoch: e_anc,
            identity: test_identity(9801, 5801),
        },
    );
    runtime.relative_bindings.insert(
        "comp-pause".into(),
        crate::api::dock::RelativeBinding {
            owner_key: crate::core::dock::DockOwnerKey::Slot("comp-pause".into()),
            hwnd: 9802,
            identity_epoch: e_comp,
            identity: test_identity(9802, 5802),
        },
    );

    let mut dock_cfg = DockConfig {
        enabled: true,
        ..Default::default()
    };
    dock_cfg.slots.push(DockSlotConfig {
        id: "comp-pause".into(),
        name: "Companion".into(),
        enabled: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "anc-pause".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Outside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: true,
            on_anchor_maximize: crate::core::config::AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    });

    let rect = Rect {
        x: 100,
        y: 100,
        w: 300,
        h: 400,
    };

    // 1. Anchor minimizes during session lock: no immediate dispatch, but intent is preserved.
    runtime.on_session_lock();
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MinimizeStart {
            hwnd: 9801,
            binding_epoch: e_anc,
        }],
        t0,
        |_| Some(ObservedWindowState::new(rect, false, false, false)),
        |_| IdentityVerification::Match,
    );
    assert!(runtime.pending_visibility_dispatches.is_empty());
    assert_eq!(
        runtime.deferred_anchor_visibility.get("anc-pause"),
        Some(&DeferredAnchorVisibility::Hidden)
    );

    // 2. Resume after settle debounce -> deferred intent reconciles against live anchor state.
    runtime.on_session_unlock(t0 + Duration::from_secs(1));
    let _ = runtime.poll_topology_settle(t0 + Duration::from_secs(3));
    assert!(!runtime.is_dispatch_paused());
    let dispatched = reconcile_deferred_anchor_visibility(
        &mut runtime,
        &mut ownership,
        &dock_cfg,
        RAW_1080P,
        t0 + Duration::from_secs(4),
        |h| {
            // Anchor (9801) is still iconic post-resume; companion (9802) is visible.
            Some(ObservedWindowState::new(rect, false, h == 9801, false))
        },
        |_| IdentityVerification::Match,
    );
    assert!(runtime.deferred_anchor_visibility.is_empty());
    assert_eq!(dispatched.len(), 1);
    assert_eq!(dispatched[0].hwnd, 9802);
    assert_eq!(dispatched[0].kind, MoveKind::MinimizeFollow);
}

#[test]
fn m2_reaudit2_p1_duplicate_visibility_events_are_idempotent_and_preserve_active_token() {
    use super::group_tx::visibility::{
        on_anchor_visible_return, plan_minimize_follow, VisibilityFollowAction,
        VisibilityFollowState,
    };

    let mut runtime = DockRuntime::new();
    let t0 = Instant::now();
    let e_comp = runtime.next_identity_epoch();
    let rect = Rect {
        x: 200,
        y: 100,
        w: 300,
        h: 400,
    };

    let a1 = plan_minimize_follow(
        &mut runtime,
        "comp-idem",
        "anc-idem",
        1,
        9811,
        e_comp,
        rect,
        false,
        true,
        t0,
    );
    let tx1 = match a1 {
        VisibilityFollowAction::DispatchMinimize(mv) => mv.tx_id,
        other => panic!("expected DispatchMinimize, got {other:?}"),
    };

    // Duplicate anchor hide while MinimizeFollow is still in flight (observed_is_iconic still false).
    let a2 = plan_minimize_follow(
        &mut runtime,
        "comp-idem",
        "anc-idem",
        2,
        9811,
        e_comp,
        rect,
        false,
        true,
        t0 + Duration::from_millis(10),
    );
    assert_eq!(a2, VisibilityFollowAction::Ignored);
    let tok = runtime.visibility_tokens.get("comp-idem").unwrap();
    assert_eq!(tok.follow_tx_id, tx1);
    assert_eq!(tok.state, VisibilityFollowState::Minimizing);

    // Anchor returns -> CancellingMinimize { cancelled_tx_id: tx1 }, then hides again -> re-arms tx1.
    let a3 = on_anchor_visible_return(
        &mut runtime,
        "comp-idem",
        3,
        9811,
        e_comp,
        rect,
        rect,
        false,
        None,
        t0 + Duration::from_millis(20),
    );
    assert_eq!(
        a3,
        VisibilityFollowAction::StateUpdated(VisibilityFollowState::CancellingMinimize {
            cancelled_tx_id: tx1,
        })
    );
    let a4 = plan_minimize_follow(
        &mut runtime,
        "comp-idem",
        "anc-idem",
        4,
        9811,
        e_comp,
        rect,
        false,
        true,
        t0 + Duration::from_millis(30),
    );
    assert_eq!(
        a4,
        VisibilityFollowAction::StateUpdated(VisibilityFollowState::Minimizing)
    );
    let tok2 = runtime.visibility_tokens.get("comp-idem").unwrap();
    assert_eq!(tok2.follow_tx_id, tx1);
}

#[test]
fn m2_reaudit2_p1_learned_geometry_bound_to_exact_group_transaction() {
    use super::group_tx::{
        reconcile_relative_groups_for_config_with_native_gate, PreTxWindowState,
        ResolvedRelativeWindow,
    };
    use crate::core::config::{
        DockAnchorRef, DockConfig, DockLength, DockOffset, DockPlacement, DockSlotConfig,
        EdgeAlignment, EdgeRelation, EdgeSpan, MonitorSelector, RelativeDestination,
        RelativeGeometry,
    };
    use crate::core::dock::MonitorInfo;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();
    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        is_primary: true,
        work_area: RAW_1080P,
        monitor_rect: RAW_1080P,
    }];

    let geom_initial = RelativeGeometry::Edge {
        side: DockSide::Right,
        relation: EdgeRelation::Inside,
        thickness: DockLength::Px(300),
        span: EdgeSpan::Stretch,
        alignment: EdgeAlignment::Center,
        along_offset: DockOffset::Px(0),
        gap: DockLength::Px(0),
    };
    let geom_tx_a = RelativeGeometry::Edge {
        side: DockSide::Right,
        relation: EdgeRelation::Inside,
        thickness: DockLength::Px(380),
        span: EdgeSpan::Stretch,
        alignment: EdgeAlignment::Center,
        along_offset: DockOffset::Px(0),
        gap: DockLength::Px(0),
    };
    let geom_newer_unverified = RelativeGeometry::Edge {
        side: DockSide::Right,
        relation: EdgeRelation::Inside,
        thickness: DockLength::Px(460),
        span: EdgeSpan::Stretch,
        alignment: EdgeAlignment::Center,
        along_offset: DockOffset::Px(0),
        gap: DockLength::Px(0),
    };

    let mut cfg = DockConfig {
        enabled: true,
        ..Default::default()
    };
    cfg.slots.push(DockSlotConfig {
        id: "mon-tx-bind".into(),
        name: "Monitor Relative".into(),
        enabled: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::Monitor {
                selector: MonitorSelector::Primary,
            },
            geometry: geom_initial,
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: false,
            on_anchor_maximize: crate::core::config::AnchorMaximizePolicy::YieldWhileMaximized,
        },
        auto_reattach: true,
        ..DockSlotConfig::default()
    });

    // Stage geom_tx_a and start Tx A.
    runtime
        .pending_relative_geometry_saves
        .insert("mon-tx-bind".into(), geom_tx_a);
    let moves = reconcile_relative_groups_for_config_with_native_gate(
        &mut runtime,
        &mut ownership,
        &cfg,
        0,
        &monitors,
        Some(RAW_1080P),
        |_| None,
        |_| {
            Some(ResolvedRelativeWindow {
                identity: test_identity(9821, 5821),
                identity_epoch: 0,
                current_rect: Rect {
                    x: 100,
                    y: 100,
                    w: 300,
                    h: 400,
                },
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
            })
        },
        |_| IdentityVerification::Match,
        |_| true,
        t0,
    );
    assert_eq!(moves.len(), 1);
    assert!(
        !runtime
            .pending_relative_geometry_saves
            .contains_key("mon-tx-bind"),
        "Tx A must claim its staged geometry at start time"
    );

    // While Tx A is still in-flight, a newer drag stages geom_newer_unverified.
    runtime
        .pending_relative_geometry_saves
        .insert("mon-tx-bind".into(), geom_newer_unverified);

    // Settle Tx A through production advance_active_group_tx_on_settled -> MUST commit geom_tx_a
    // and leave geom_newer_unverified untouched!
    let _ = super::group_tx::advance_active_group_tx_on_settled(
        &mut runtime,
        &mut ownership,
        9821,
        moves[0].tx_id,
        moves[0].desired_visible,
        false,
        |_| IdentityVerification::Match,
        |_| None,
        t0 + Duration::from_millis(20),
    );
    assert_eq!(
        runtime.committed_relative_geometry_saves,
        vec![("mon-tx-bind".to_string(), geom_tx_a)]
    );
    assert_eq!(
        runtime.pending_relative_geometry_saves.get("mon-tx-bind"),
        Some(&geom_newer_unverified),
        "older transaction commit must never consume or commit newer unverified geometry"
    );
}

#[test]
fn m2_reaudit2_p1_relative_movesize_start_suspends_relayout_until_end() {
    use super::events::handle_dock_lifecycle_batch;
    use super::group_tx::{
        reconcile_relative_groups_for_config_with_native_gate, PreTxWindowState,
        ResolvedRelativeWindow,
    };
    use crate::core::config::{
        DockAnchorRef, DockConfig, DockLength, DockOffset, DockPlacement, DockSlotConfig,
        EdgeAlignment, EdgeRelation, EdgeSpan, MonitorSelector, RelativeDestination,
        RelativeGeometry,
    };
    use crate::core::contracts::commands::DockLifecycleEvent;
    use crate::core::dock::MonitorInfo;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();
    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        is_primary: true,
        work_area: RAW_1080P,
        monitor_rect: RAW_1080P,
    }];
    let e_comp = runtime.next_identity_epoch();
    runtime.relative_bindings.insert(
        "mon-drag".into(),
        crate::api::dock::RelativeBinding {
            owner_key: crate::core::dock::DockOwnerKey::Slot("mon-drag".into()),
            hwnd: 9831,
            identity_epoch: e_comp,
            identity: test_identity(9831, 5831),
        },
    );
    let mut cfg = DockConfig {
        enabled: true,
        ..Default::default()
    };
    cfg.slots.push(DockSlotConfig {
        id: "mon-drag".into(),
        name: "Monitor Drag".into(),
        enabled: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::Monitor {
                selector: MonitorSelector::Primary,
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Inside,
                thickness: DockLength::Px(320),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: false,
            on_anchor_maximize: crate::core::config::AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    });

    // MoveSizeStart suspends relative reconciliation.
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MoveSizeStart {
            hwnd: 9831,
            binding_epoch: e_comp,
        }],
        t0,
        |_| None,
        |_| IdentityVerification::Match,
    );
    assert!(runtime.active_relative_movesize_hwnds.contains_key(&9831));

    let mid_drag_moves = reconcile_relative_groups_for_config_with_native_gate(
        &mut runtime,
        &mut ownership,
        &cfg,
        0,
        &monitors,
        Some(RAW_1080P),
        |_| None,
        |_| {
            Some(ResolvedRelativeWindow {
                identity: test_identity(9831, 5831),
                identity_epoch: e_comp,
                current_rect: Rect {
                    x: 400,
                    y: 200,
                    w: 320,
                    h: 500,
                },
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
            })
        },
        |_| IdentityVerification::Match,
        |_| true,
        t0 + Duration::from_millis(10),
    );
    assert!(
        mid_drag_moves.is_empty(),
        "automatic relative relayout must be suspended while MoveSizeStart is active"
    );

    // MoveSizeEnd clears active_relative_movesize_hwnds and re-enables reconciliation.
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MoveSizeEnd {
            hwnd: 9831,
            binding_epoch: e_comp,
        }],
        t0 + Duration::from_millis(20),
        |_| None,
        |_| IdentityVerification::Match,
    );
    assert!(!runtime.active_relative_movesize_hwnds.contains_key(&9831));
    let post_drag_moves = reconcile_relative_groups_for_config_with_native_gate(
        &mut runtime,
        &mut ownership,
        &cfg,
        0,
        &monitors,
        Some(RAW_1080P),
        |_| None,
        |_| {
            Some(ResolvedRelativeWindow {
                identity: test_identity(9831, 5831),
                identity_epoch: e_comp,
                current_rect: Rect {
                    x: 400,
                    y: 200,
                    w: 320,
                    h: 500,
                },
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
            })
        },
        |_| IdentityVerification::Match,
        |_| true,
        t0 + Duration::from_millis(30),
    );
    assert_eq!(post_drag_moves.len(), 1);
}

#[test]
fn m2_reaudit2_p1_anchor_maximize_policy_yields_when_maximized() {
    use super::group_tx::{
        reconcile_relative_groups_for_config_with_native_gate, PreTxWindowState,
        ResolvedRelativeWindow,
    };
    use crate::core::config::{
        AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, DockAnchorRef, DockConfig,
        DockLength, DockOffset, DockPlacement, DockSlotConfig, EdgeAlignment, EdgeRelation,
        EdgeSpan, RelativeDestination, RelativeGeometry,
    };
    use crate::core::dock::MonitorInfo;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();
    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        is_primary: true,
        work_area: RAW_1080P,
        monitor_rect: RAW_1080P,
    }];

    let mut cfg = DockConfig {
        enabled: true,
        ..Default::default()
    };
    cfg.app_anchors.push(AppAnchorConfig {
        id: "anc-max".into(),
        name: "Anchor".into(),
        mode: AppAnchorMode::MakeRoom,
        split_precedence: Default::default(),
        min_target_width_px: 320,
        min_target_height_px: 240,
        matcher: Default::default(),
    });
    cfg.slots.push(DockSlotConfig {
        id: "comp-max".into(),
        name: "Companion".into(),
        enabled: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "anc-max".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Inside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: false,
            on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    });

    // Anchor is maximized (`is_zoomed == true`) -> YieldWhileMaximized must not dispatch moves.
    let moves = reconcile_relative_groups_for_config_with_native_gate(
        &mut runtime,
        &mut ownership,
        &cfg,
        0,
        &monitors,
        Some(RAW_1080P),
        |_| {
            Some(ResolvedRelativeWindow {
                identity: test_identity(9841, 5841),
                identity_epoch: 0,
                current_rect: RAW_1080P,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
                pre_tx_state: PreTxWindowState {
                    is_zoomed: true,
                    is_iconic: false,
                    is_topmost: false,
                },
                original_state: None,
            })
        },
        |_| {
            Some(ResolvedRelativeWindow {
                identity: test_identity(9842, 5842),
                identity_epoch: 0,
                current_rect: Rect {
                    x: 1500,
                    y: 0,
                    w: 300,
                    h: 900,
                },
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
            })
        },
        |_| IdentityVerification::Match,
        |_| true,
        t0,
    );
    assert!(
        moves.is_empty(),
        "MakeRoom group with YieldWhileMaximized must yield while anchor is maximized"
    );
}

#[test]
fn m2_reaudit3_p1_mixed_pause_batch_preserves_visibility_dispatch_intent() {
    use crate::api::dock::events::{
        handle_dock_lifecycle_batch, reconcile_deferred_anchor_visibility,
    };
    use crate::api::dock::group_tx::visibility::{VisibilityFollowState, VisibilityFollowToken};
    use crate::api::dock::{DeferredAnchorVisibility, RelativeBinding};
    use crate::core::config::{
        AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, DockAnchorRef, DockConfig,
        DockLength, DockOffset, DockPlacement, DockSlotConfig, EdgeAlignment, EdgeRelation,
        EdgeSpan, RelativeDestination, RelativeGeometry,
    };
    use crate::core::contracts::commands::DockLifecycleEvent;
    use crate::core::dock::{DockOwnerKey, MoveKind};

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();

    let cfg = DockConfig {
        enabled: true,
        restore_on_exit: true,
        app_anchors: vec![AppAnchorConfig {
            id: "anc-mix".into(),
            mode: AppAnchorMode::Observe,
            ..Default::default()
        }],
        slots: vec![DockSlotConfig {
            id: "comp-mix".into(),
            enabled: true,
            placement: DockPlacement::Relative {
                anchor: DockAnchorRef::App {
                    anchor_id: "anc-mix".into(),
                },
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Right,
                    relation: EdgeRelation::Outside,
                    thickness: DockLength::Px(300),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Center,
                    along_offset: DockOffset::Px(0),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 120,
                min_height_px: 120,
                hide_with_target: true,
                on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
            },
            ..Default::default()
        }],
        ..Default::default()
    };

    let e_anc = runtime.next_identity_epoch();
    let e_comp = runtime.next_identity_epoch();
    runtime.relative_bindings.insert(
        "anc-mix".into(),
        RelativeBinding {
            owner_key: DockOwnerKey::AnchorGroup("anc-mix".into()),
            hwnd: 9910,
            identity_epoch: e_anc,
            identity: test_identity(9910, 5910),
        },
    );
    runtime.relative_bindings.insert(
        "comp-mix".into(),
        RelativeBinding {
            owner_key: DockOwnerKey::Slot("comp-mix".into()),
            hwnd: 9911,
            identity_epoch: e_comp,
            identity: test_identity(9911, 5911),
        },
    );

    // Case 1: Mixed batch `[Anchor MinimizeStart, SessionLock]`.
    // The minimize move queued before SessionLock must NOT be dropped silently or left
    // stranded in PendingMoveQueue; it must be reverted and preserved in deferred_anchor_visibility.
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &cfg,
        RAW_1080P,
        &[
            DockLifecycleEvent::MinimizeStart {
                hwnd: 9910,
                binding_epoch: e_anc,
            },
            DockLifecycleEvent::SessionLock,
        ],
        t0,
        |h| {
            Some(ObservedWindowState {
                visible: Rect {
                    x: if h == 9910 { 0 } else { 1000 },
                    y: 0,
                    w: if h == 9910 { 1000 } else { 300 },
                    h: 900,
                },
                is_visible: true,
                is_iconic: false,
                is_zoomed: false,
                is_topmost: false,
            })
        },
        |_| IdentityVerification::Match,
    );

    assert!(runtime.is_dispatch_paused());
    assert!(
        runtime.pending_visibility_dispatches.is_empty(),
        "undispatched visibility moves must be deferred when SessionLock arrives in the same batch"
    );
    assert!(
        runtime.queue.active(9911).is_none(),
        "undispatched MinimizeFollow must not remain stranded in PendingMoveQueue across pause"
    );
    assert!(
        !runtime.visibility_tokens.contains_key("comp-mix"),
        "undispatched Minimizing token must be reverted cleanly on pause"
    );
    assert_eq!(
        runtime.deferred_anchor_visibility.get("anc-mix").copied(),
        Some(DeferredAnchorVisibility::Hidden)
    );

    // Unlock + settle -> deferred Hidden intent reconciles cleanly and dispatches MinimizeFollow!
    runtime.on_session_unlock(t0 + Duration::from_millis(10));
    assert!(runtime
        .poll_topology_settle(t0 + Duration::from_millis(400))
        .is_some());
    let resumed_min = reconcile_deferred_anchor_visibility(
        &mut runtime,
        &mut ownership,
        &cfg,
        RAW_1080P,
        t0 + Duration::from_millis(400),
        |h| {
            Some(ObservedWindowState {
                visible: Rect {
                    x: if h == 9910 { 0 } else { 1000 },
                    y: 0,
                    w: if h == 9910 { 1000 } else { 300 },
                    h: 900,
                },
                is_visible: true,
                is_iconic: h == 9910,
                is_zoomed: false,
                is_topmost: false,
            })
        },
        |_| IdentityVerification::Match,
    );
    assert_eq!(resumed_min.len(), 1);
    assert_eq!(resumed_min[0].kind, MoveKind::MinimizeFollow);

    // Case 2: Settle companion as MinimizedByZoneFlow, then mixed batch `[Anchor MinimizeEnd, PowerSuspend]`.
    runtime.queue.clear_for_tx(9911, resumed_min[0].tx_id);
    runtime.visibility_tokens.insert(
        "comp-mix".into(),
        VisibilityFollowToken {
            hwnd: 9911,
            identity_epoch: e_comp,
            anchor_id: "anc-mix".into(),
            anchor_visibility_gen: 2,
            follow_tx_id: resumed_min[0].tx_id,
            state: VisibilityFollowState::MinimizedByZoneFlow,
        },
    );

    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &cfg,
        RAW_1080P,
        &[
            DockLifecycleEvent::MinimizeEnd {
                hwnd: 9910,
                binding_epoch: e_anc,
            },
            DockLifecycleEvent::PowerSuspend,
        ],
        t0 + Duration::from_millis(500),
        |h| {
            Some(ObservedWindowState {
                visible: Rect {
                    x: if h == 9910 { 0 } else { 1000 },
                    y: 0,
                    w: if h == 9910 { 1000 } else { 300 },
                    h: 900,
                },
                is_visible: true,
                is_iconic: h == 9911,
                is_zoomed: false,
                is_topmost: false,
            })
        },
        |_| IdentityVerification::Match,
    );

    assert!(runtime.pending_visibility_dispatches.is_empty());
    assert!(runtime.queue.active(9911).is_none());
    assert_eq!(
        runtime.visibility_tokens.get("comp-mix").map(|t| t.state),
        Some(VisibilityFollowState::MinimizedByZoneFlow),
        "undispatched RestoreFollow must revert token back to MinimizedByZoneFlow on pause"
    );
    assert_eq!(
        runtime.deferred_anchor_visibility.get("anc-mix").copied(),
        Some(DeferredAnchorVisibility::Shown)
    );

    // Resume + settle -> deferred Shown intent dispatches RestoreFollow!
    runtime.on_power_resume_automatic(t0 + Duration::from_millis(600));
    assert!(runtime
        .poll_topology_settle(t0 + Duration::from_millis(1000))
        .is_some());
    let resumed_rest = reconcile_deferred_anchor_visibility(
        &mut runtime,
        &mut ownership,
        &cfg,
        RAW_1080P,
        t0 + Duration::from_millis(1000),
        |h| {
            Some(ObservedWindowState {
                visible: Rect {
                    x: if h == 9910 { 0 } else { 1000 },
                    y: 0,
                    w: if h == 9910 { 1000 } else { 300 },
                    h: 900,
                },
                is_visible: true,
                is_iconic: h == 9911,
                is_zoomed: false,
                is_topmost: false,
            })
        },
        |_| IdentityVerification::Match,
    );
    assert_eq!(resumed_rest.len(), 1);
    assert_eq!(resumed_rest[0].kind, MoveKind::RestoreFollow);
}

#[test]
fn m2_reaudit3_p1_rapid_hide_show_hide_during_restoring_compensates_once() {
    use crate::api::dock::group_tx::visibility::{
        on_anchor_visible_return, on_visibility_move_settled, plan_minimize_follow,
        VisibilityFollowAction, VisibilityFollowState,
    };
    use crate::core::dock::MoveKind;

    let mut runtime = DockRuntime::new();
    let t0 = Instant::now();
    let rect = Rect {
        x: 1000,
        y: 0,
        w: 300,
        h: 900,
    };
    let ep = runtime.next_identity_epoch();

    // 1. Hide -> MinimizeFollow -> settle to MinimizedByZoneFlow.
    let min_mv = match plan_minimize_follow(
        &mut runtime,
        "comp-rev",
        "anc-rev",
        1,
        9921,
        ep,
        rect,
        false,
        true,
        t0,
    ) {
        VisibilityFollowAction::DispatchMinimize(mv) => mv,
        other => panic!("expected DispatchMinimize, got {other:?}"),
    };
    runtime.queue.clear_for_tx(9921, min_mv.tx_id);
    let _ = on_visibility_move_settled(
        &mut runtime,
        "comp-rev",
        9921,
        ep,
        min_mv.tx_id,
        ObservedWindowState {
            visible: rect,
            is_visible: true,
            is_iconic: true,
            is_zoomed: false,
            is_topmost: false,
        },
        rect,
        None,
        t0 + Duration::from_millis(50),
    );
    assert_eq!(
        runtime.visibility_tokens.get("comp-rev").map(|t| t.state),
        Some(VisibilityFollowState::MinimizedByZoneFlow)
    );

    // 2. Show -> RestoreFollow in flight (`Restoring`).
    let rest_mv = match on_anchor_visible_return(
        &mut runtime,
        "comp-rev",
        2,
        9921,
        ep,
        rect,
        rect,
        true,
        None,
        t0 + Duration::from_millis(100),
    ) {
        VisibilityFollowAction::DispatchRestore(mv) => mv,
        other => panic!("expected DispatchRestore, got {other:?}"),
    };
    assert_eq!(
        runtime.visibility_tokens.get("comp-rev").map(|t| t.state),
        Some(VisibilityFollowState::Restoring)
    );

    // 3. Rapid second hide BEFORE RestoreFollow settles (even while companion is still iconic!).
    let cancel_act = plan_minimize_follow(
        &mut runtime,
        "comp-rev",
        "anc-rev",
        3,
        9921,
        ep,
        rect,
        true, // companion still iconic because ShowWindowAsync hasn't completed yet
        true,
        t0 + Duration::from_millis(120),
    );
    assert_eq!(
        cancel_act,
        VisibilityFollowAction::StateUpdated(VisibilityFollowState::CancellingRestore {
            cancelled_tx_id: rest_mv.tx_id,
        }),
        "hide during Restoring must transition to CancellingRestore even while companion is still iconic"
    );

    // Duplicate hide while already CancellingRestore is idempotent (Ignored).
    assert_eq!(
        plan_minimize_follow(
            &mut runtime,
            "comp-rev",
            "anc-rev",
            4,
            9921,
            ep,
            rect,
            false,
            true,
            t0 + Duration::from_millis(130),
        ),
        VisibilityFollowAction::Ignored
    );

    // 4. Delayed RestoreFollow lands (`!observed.is_iconic`) -> MUST issue ONE bounded
    // compensating MinimizeFollow so companion is never left visible while anchor is hidden!
    runtime.queue.clear_for_tx(9921, rest_mv.tx_id);
    let comp_act = on_visibility_move_settled(
        &mut runtime,
        "comp-rev",
        9921,
        ep,
        rest_mv.tx_id,
        ObservedWindowState {
            visible: rect,
            is_visible: true,
            is_iconic: false,
            is_zoomed: false,
            is_topmost: false,
        },
        rect,
        None,
        t0 + Duration::from_millis(160),
    );
    let comp_mv = match comp_act {
        VisibilityFollowAction::DispatchMinimize(mv) => mv,
        other => panic!("expected compensating DispatchMinimize, got {other:?}"),
    };
    assert_eq!(comp_mv.kind, MoveKind::MinimizeFollow);
    assert_eq!(
        runtime.visibility_tokens.get("comp-rev").map(|t| t.state),
        Some(VisibilityFollowState::Minimizing)
    );

    // 5. Compensating MinimizeFollow settles -> MinimizedByZoneFlow.
    runtime.queue.clear_for_tx(9921, comp_mv.tx_id);
    let final_act = on_visibility_move_settled(
        &mut runtime,
        "comp-rev",
        9921,
        ep,
        comp_mv.tx_id,
        ObservedWindowState {
            visible: rect,
            is_visible: true,
            is_iconic: true,
            is_zoomed: false,
            is_topmost: false,
        },
        rect,
        None,
        t0 + Duration::from_millis(220),
    );
    assert_eq!(
        final_act,
        VisibilityFollowAction::StateUpdated(VisibilityFollowState::MinimizedByZoneFlow)
    );
}

#[test]
fn m2_reaudit3_p1_missed_relative_drag_end_recovers_via_bounded_probe_and_destruction() {
    use crate::api::dock::coordinator::handle_identity_verification;
    use crate::api::dock::events::{handle_dock_lifecycle_batch, step_drag_recovery_probes};
    use crate::api::dock::group_tx::{
        reconcile_relative_groups_for_config_with_native_gate, PreTxWindowState,
        ResolvedRelativeWindow,
    };
    use crate::api::dock::{RelativeBinding, DRAG_PROBE_INTERVAL, UIPI_STATIC_FALLBACK_WINDOW};
    use crate::core::config::{
        AnchorMaximizePolicy, DockAnchorRef, DockConfig, DockLength, DockOffset, DockPlacement,
        DockSlotConfig, EdgeAlignment, EdgeRelation, EdgeSpan, MonitorSelector,
        RelativeDestination, RelativeGeometry,
    };
    use crate::core::contracts::commands::DockLifecycleEvent;
    use crate::core::dock::{DockOwnerKey, MonitorInfo};
    use crate::platform::win32::MoveSizeProbe;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();

    let cfg = DockConfig {
        enabled: true,
        restore_on_exit: true,
        slots: vec![DockSlotConfig {
            id: "rel-rec".into(),
            enabled: true,
            placement: DockPlacement::Relative {
                anchor: DockAnchorRef::Monitor {
                    selector: MonitorSelector::Primary,
                },
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Right,
                    relation: EdgeRelation::Inside,
                    thickness: DockLength::Px(320),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Center,
                    along_offset: DockOffset::Px(0),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 120,
                min_height_px: 120,
                hide_with_target: false,
                on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
            },
            ..Default::default()
        }],
        ..Default::default()
    };
    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        is_primary: true,
        work_area: RAW_1080P,
        monitor_rect: RAW_1080P,
    }];

    let ep = runtime.next_identity_epoch();
    runtime.relative_bindings.insert(
        "rel-rec".into(),
        RelativeBinding {
            owner_key: DockOwnerKey::Slot("rel-rec".into()),
            hwnd: 9931,
            identity_epoch: ep,
            identity: test_identity(9931, 5931),
        },
    );

    // 1. MoveSizeStart enters drag suspension AND schedules bounded drag-recovery probe.
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MoveSizeStart {
            hwnd: 9931,
            binding_epoch: ep,
        }],
        t0,
        |_| {
            Some(ObservedWindowState {
                visible: Rect {
                    x: 400,
                    y: 200,
                    w: 320,
                    h: 500,
                },
                is_visible: true,
                is_iconic: false,
                is_zoomed: false,
                is_topmost: false,
            })
        },
        |_| IdentityVerification::Match,
    );
    assert!(runtime.active_relative_movesize_hwnds.contains_key(&9931));
    assert_eq!(
        runtime.next_verify_at(),
        Some(t0 + DRAG_PROBE_INTERVAL),
        "bounded drag-recovery probe must be scheduled while relative MoveSize is active"
    );

    // 2. Missed MoveSizeEnd: 1st Inactive probe arms 2nd probe; 2nd Inactive clears drag hold!
    let (_, ch1) = step_drag_recovery_probes(
        &mut runtime,
        &mut ownership,
        &cfg,
        RAW_1080P,
        t0 + DRAG_PROBE_INTERVAL,
        |_| MoveSizeProbe::Inactive,
        |_| None,
        || false,
    );
    assert!(!ch1);
    assert!(runtime.active_relative_movesize_hwnds.contains_key(&9931));

    let (_, ch2) = step_drag_recovery_probes(
        &mut runtime,
        &mut ownership,
        &cfg,
        RAW_1080P,
        t0 + DRAG_PROBE_INTERVAL * 2,
        |_| MoveSizeProbe::Inactive,
        |_| None,
        || false,
    );
    assert!(ch2);
    assert!(!runtime.active_relative_movesize_hwnds.contains_key(&9931));
    assert_eq!(
        runtime.next_verify_at(),
        None,
        "zero idle polling once relative drag recovers"
    );

    // Relative reconciliation is re-enabled immediately after recovery!
    let moves = reconcile_relative_groups_for_config_with_native_gate(
        &mut runtime,
        &mut ownership,
        &cfg,
        0,
        &monitors,
        Some(RAW_1080P),
        |_| None,
        |_| {
            Some(ResolvedRelativeWindow {
                identity: test_identity(9931, 5931),
                identity_epoch: ep,
                current_rect: Rect {
                    x: 400,
                    y: 200,
                    w: 320,
                    h: 500,
                },
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
            })
        },
        |_| IdentityVerification::Match,
        |_| true,
        t0 + DRAG_PROBE_INTERVAL * 3,
    );
    assert_eq!(moves.len(), 1);
    runtime.queue.clear_for_tx(9931, moves[0].tx_id);

    // 3. UIPI fallback: MoveSizeProbe::Unavailable recovers after UIPI_STATIC_FALLBACK_WINDOW + LButton up.
    let t_uipi = t0 + Duration::from_secs(5);
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MoveSizeStart {
            hwnd: 9931,
            binding_epoch: ep,
        }],
        t_uipi,
        |_| {
            Some(ObservedWindowState {
                visible: Rect {
                    x: 500,
                    y: 100,
                    w: 320,
                    h: 500,
                },
                is_visible: true,
                is_iconic: false,
                is_zoomed: false,
                is_topmost: false,
            })
        },
        |_| IdentityVerification::Match,
    );
    assert!(runtime.active_relative_movesize_hwnds.contains_key(&9931));
    let (_, ch_uipi) = step_drag_recovery_probes(
        &mut runtime,
        &mut ownership,
        &cfg,
        RAW_1080P,
        t_uipi + UIPI_STATIC_FALLBACK_WINDOW,
        |_| MoveSizeProbe::Unavailable,
        |_| {
            Some(ObservedWindowState {
                visible: Rect {
                    x: 500,
                    y: 100,
                    w: 320,
                    h: 500,
                },
                is_visible: true,
                is_iconic: false,
                is_zoomed: false,
                is_topmost: false,
            })
        },
        || false,
    );
    assert!(ch_uipi);
    assert!(!runtime.active_relative_movesize_hwnds.contains_key(&9931));

    // 4. Window destruction (`ConfirmedGoneOrReplaced`) clears active_relative_movesize_hwnds immediately!
    let t_dest = t0 + Duration::from_secs(10);
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MoveSizeStart {
            hwnd: 9931,
            binding_epoch: ep,
        }],
        t_dest,
        |_| None,
        |_| IdentityVerification::Match,
    );
    assert!(runtime.active_relative_movesize_hwnds.contains_key(&9931));
    let cleared = handle_identity_verification(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        9931,
        ep,
        IdentityVerification::ConfirmedGoneOrReplaced,
    );
    assert!(cleared);
    assert!(
        !runtime.active_relative_movesize_hwnds.contains_key(&9931),
        "window destruction must immediately clear relative drag suspension"
    );
    assert_eq!(runtime.next_verify_at(), None);
}

#[test]
fn m2_reaudit3_p1_recovered_relative_drag_end_stages_and_commits_learned_geometry() {
    use crate::api::dock::events::{
        handle_dock_lifecycle_batch, stage_relative_drag_completion, step_drag_recovery_probes,
        UserMoveSizeOutcome,
    };
    use crate::api::dock::group_tx::{
        reconcile_relative_groups_for_config_with_native_gate, PreTxWindowState,
        ResolvedRelativeWindow,
    };
    use crate::api::dock::{RelativeBinding, DRAG_PROBE_INTERVAL};
    use crate::core::config::{
        AnchorMaximizePolicy, DockAnchorRef, DockConfig, DockLength, DockOffset, DockPlacement,
        DockSlotConfig, EdgeAlignment, EdgeRelation, EdgeSpan, MonitorSelector,
        RelativeDestination, RelativeGeometry,
    };
    use crate::core::contracts::commands::DockLifecycleEvent;
    use crate::core::dock::{DockOwnerKey, MonitorInfo};
    use crate::platform::win32::MoveSizeProbe;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();

    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        is_primary: true,
        work_area: RAW_1080P,
        monitor_rect: RAW_1080P,
    }];
    let cfg = DockConfig {
        enabled: true,
        restore_on_exit: true,
        slots: vec![DockSlotConfig {
            id: "rel-learn".into(),
            enabled: true,
            learn_size_on_drag: true,
            placement: DockPlacement::Relative {
                anchor: DockAnchorRef::Monitor {
                    selector: MonitorSelector::Primary,
                },
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Right,
                    relation: EdgeRelation::Inside,
                    thickness: DockLength::Px(320),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Center,
                    along_offset: DockOffset::Px(0),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 120,
                min_height_px: 120,
                hide_with_target: false,
                on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
            },
            ..Default::default()
        }],
        ..Default::default()
    };

    let ep = runtime.next_identity_epoch();
    runtime.relative_bindings.insert(
        "rel-learn".into(),
        RelativeBinding {
            owner_key: DockOwnerKey::Slot("rel-learn".into()),
            hwnd: 9941,
            identity_epoch: ep,
            identity: test_identity(9941, 5941),
        },
    );

    let resized_rect = Rect {
        x: RAW_1080P.x + RAW_1080P.w - 440,
        y: RAW_1080P.y,
        w: 440,
        h: RAW_1080P.h,
    };
    let obs_resized = ObservedWindowState {
        visible: resized_rect,
        is_visible: true,
        is_iconic: false,
        is_zoomed: false,
        is_topmost: false,
    };

    // 1. User starts dragging/resizing; MoveSizeEnd is missed.
    let _ = handle_dock_lifecycle_batch(
        &mut runtime,
        &mut ownership,
        &cfg,
        RAW_1080P,
        &[DockLifecycleEvent::MoveSizeStart {
            hwnd: 9941,
            binding_epoch: ep,
        }],
        t0,
        |_| Some(obs_resized),
        |_| IdentityVerification::Match,
    );
    assert!(runtime.active_relative_movesize_hwnds.contains_key(&9941));

    // 2. Bounded drag-end probe recovers after 2 Inactive reads and emits RelativeCompleted.
    let (o1, _) = step_drag_recovery_probes(
        &mut runtime,
        &mut ownership,
        &cfg,
        RAW_1080P,
        t0 + DRAG_PROBE_INTERVAL,
        |_| MoveSizeProbe::Inactive,
        |_| Some(obs_resized),
        || false,
    );
    assert!(o1.is_empty());

    let (o2, ch2) = step_drag_recovery_probes(
        &mut runtime,
        &mut ownership,
        &cfg,
        RAW_1080P,
        t0 + DRAG_PROBE_INTERVAL * 2,
        |_| MoveSizeProbe::Inactive,
        |_| Some(obs_resized),
        || false,
    );
    assert!(ch2);
    assert_eq!(
        o2,
        vec![UserMoveSizeOutcome::RelativeCompleted {
            hwnd: 9941,
            binding_epoch: ep,
        }]
    );

    // 3. Shared relative drag-completion helper stages learned 440px thickness identically to normal MoveSizeEnd.
    let staged = stage_relative_drag_completion(
        &mut runtime,
        &cfg,
        RAW_1080P,
        9941,
        ep,
        |_| Some(obs_resized),
        |_| IdentityVerification::Match,
        || monitors.clone(),
        |_| Some(r"\\.\DISPLAY1".into()),
    );
    assert!(staged);
    match runtime.pending_relative_geometry_saves.get("rel-learn") {
        Some(RelativeGeometry::Edge {
            thickness: DockLength::Px(px),
            ..
        }) => assert_eq!(*px, 440),
        other => panic!("expected staged 440px learned geometry, got {other:?}"),
    }

    // 4. Reconciling and committing the verifying group transaction promotes the learned geometry.
    let moves = reconcile_relative_groups_for_config_with_native_gate(
        &mut runtime,
        &mut ownership,
        &cfg,
        0,
        &monitors,
        Some(RAW_1080P),
        |_| None,
        |_| {
            Some(ResolvedRelativeWindow {
                identity: test_identity(9941, 5941),
                identity_epoch: ep,
                current_rect: resized_rect,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
            })
        },
        |_| IdentityVerification::Match,
        |_| true,
        t0 + DRAG_PROBE_INTERVAL * 3,
    );
    assert_eq!(moves.len(), 1);
    let mv = &moves[0];
    let _ = super::group_tx::advance_active_group_tx_on_settled(
        &mut runtime,
        &mut ownership,
        mv.hwnd,
        mv.tx_id,
        mv.desired_visible,
        false,
        |_| IdentityVerification::Match,
        |_| None,
        t0 + DRAG_PROBE_INTERVAL * 4,
    );
    assert_eq!(runtime.committed_relative_geometry_saves.len(), 1);
    assert_eq!(runtime.committed_relative_geometry_saves[0].0, "rel-learn");
    match runtime.committed_relative_geometry_saves[0].1 {
        RelativeGeometry::Edge {
            thickness: DockLength::Px(px),
            ..
        } => assert_eq!(px, 440),
        other => panic!("expected committed 440px learned geometry, got {other:?}"),
    }
}

// =========================================================================
// Stage 2 M3-A: Backend, Runtime Parity & Contract Readiness Regressions
// =========================================================================

#[test]
fn m3a_manual_identity_retention_survives_ambiguity_and_temporary_query_failure() {
    use crate::api::commands::{
        resolve_relative_window_with_manual_retention, RelativeWindowResolution,
    };
    use crate::api::dock::group_tx::{PreTxWindowState, ResolvedRelativeWindow};
    use crate::core::config::{
        AppAnchorConfig, DockAnchorTargetSpec, DockConfig, DockSlotConfig, DockTargetSpec,
    };
    use crate::core::engine_core::CandidateWindow;
    use crate::platform::win32::IdentityVerification;

    let cand1 = CandidateWindow {
        hwnd: 0x3101,
        pid: 3101,
        title: "Companion One".into(),
        class: "CompWnd".into(),
        process_path: r"C:\Apps\Companion.exe".into(),
        rect: Rect {
            x: 100,
            y: 100,
            w: 300,
            h: 600,
        },
    };
    let cand2 = CandidateWindow {
        hwnd: 0x3102,
        pid: 3102,
        title: "Companion Two".into(),
        class: "CompWnd".into(),
        process_path: r"C:\Apps\Companion.exe".into(),
        rect: Rect {
            x: 420,
            y: 100,
            w: 300,
            h: 600,
        },
    };
    let id1 = WindowIdentity {
        hwnd: 0x3101,
        pid: 3101,
        process_creation_time: 1001,
        exe_path_normalized: r"c:\apps\companion.exe".into(),
        class_name: "CompWnd".into(),
    };
    let id2 = WindowIdentity {
        hwnd: 0x3102,
        pid: 3102,
        process_creation_time: 1002,
        exe_path_normalized: r"c:\apps\companion.exe".into(),
        class_name: "CompWnd".into(),
    };
    let candidates = vec![cand1.clone(), cand2.clone()];

    let build_resolved = |c: &CandidateWindow| {
        let identity = if c.hwnd == 0x3101 {
            id1.clone()
        } else {
            id2.clone()
        };
        Some(ResolvedRelativeWindow {
            identity,
            identity_epoch: 0,
            current_rect: c.rect,
            origin_monitor: Some(r"\\.\DISPLAY1".into()),
            pre_tx_state: PreTxWindowState::default(),
            original_state: None,
        })
    };
    let build_ambig = |c: &CandidateWindow| {
        Some(if c.hwnd == 0x3101 {
            id1.clone()
        } else {
            id2.clone()
        })
    };

    // 1. No retained manual identity + 2 live matches -> Ambiguous with both candidates.
    let mut manual: Option<WindowIdentity> = None;
    let res1 = resolve_relative_window_with_manual_retention(
        &candidates,
        &mut manual,
        r"C:\Apps\Companion.exe",
        None,
        None,
        |_| IdentityVerification::Match,
        build_resolved,
        build_ambig,
    );
    match res1 {
        RelativeWindowResolution::Ambiguous(list) => assert_eq!(list.len(), 2),
        other => panic!("expected Ambiguous with 2 candidates, got {other:?}"),
    }

    // 2. Retained manual identity selecting cand2 -> Resolved(cand2) despite 2 live matches.
    let mut manual = Some(id2.clone());
    let res2 = resolve_relative_window_with_manual_retention(
        &candidates,
        &mut manual,
        r"C:\Apps\Companion.exe",
        None,
        None,
        |_| IdentityVerification::Match,
        build_resolved,
        build_ambig,
    );
    match res2 {
        RelativeWindowResolution::Resolved(win) => assert_eq!(win.identity, id2),
        other => panic!("expected Resolved(cand2), got {other:?}"),
    }
    assert_eq!(manual.as_ref(), Some(&id2));

    // 3. Temporary QueryFailure MUST retain manual identity (never evict on transient error).
    let res3 = resolve_relative_window_with_manual_retention(
        &candidates,
        &mut manual,
        r"C:\Apps\Companion.exe",
        None,
        None,
        |_| IdentityVerification::QueryFailure,
        build_resolved,
        build_ambig,
    );
    assert!(
        matches!(res3, RelativeWindowResolution::NotReady),
        "QueryFailure must pause resolution cleanly without falling back to Ambiguous"
    );
    assert_eq!(
        manual.as_ref(),
        Some(&id2),
        "manual identity MUST be retained across temporary QueryFailure"
    );

    // 4. ConfirmedGoneOrReplaced clears manual identity and falls back to normal matching.
    let res4 = resolve_relative_window_with_manual_retention(
        &candidates,
        &mut manual,
        r"C:\Apps\Companion.exe",
        None,
        None,
        |_| IdentityVerification::ConfirmedGoneOrReplaced,
        build_resolved,
        build_ambig,
    );
    assert!(
        manual.is_none(),
        "ConfirmedGoneOrReplaced must clear stale manual identity"
    );
    assert!(matches!(res4, RelativeWindowResolution::Ambiguous(ref l) if l.len() == 2));

    // 5. prune_manual_identities_for_config clears entries whose matcher changed or was removed,
    //    while preserving entries whose matcher is unchanged.
    let mut runtime = DockRuntime::default();
    let slot_target_a = DockTargetSpec {
        exe_path: r"C:\Apps\Companion.exe".into(),
        ..Default::default()
    };
    let anchor_target_a = DockAnchorTargetSpec {
        exe_path: r"C:\Apps\Host.exe".into(),
        ..Default::default()
    };
    runtime
        .manual_relative_companion_identities
        .insert("slot-keep".into(), (slot_target_a.clone(), id1.clone()));
    runtime
        .manual_relative_companion_identities
        .insert("slot-changed".into(), (slot_target_a.clone(), id2.clone()));
    runtime
        .manual_anchor_identities
        .insert("anchor-keep".into(), (anchor_target_a.clone(), id1.clone()));
    runtime.manual_anchor_identities.insert(
        "anchor-removed".into(),
        (anchor_target_a.clone(), id2.clone()),
    );

    let next_cfg = DockConfig {
        enabled: true,
        app_anchors: vec![AppAnchorConfig {
            id: "anchor-keep".into(),
            matcher: anchor_target_a,
            ..Default::default()
        }],
        slots: vec![
            DockSlotConfig {
                id: "slot-keep".into(),
                target: slot_target_a,
                placement: crate::core::config::DockPlacement::Relative {
                    anchor: crate::core::config::DockAnchorRef::App {
                        anchor_id: "anchor-keep".into(),
                    },
                    geometry: crate::core::config::RelativeGeometry::Edge {
                        side: DockSide::Right,
                        relation: crate::core::config::EdgeRelation::Outside,
                        thickness: crate::core::config::DockLength::Px(300),
                        span: crate::core::config::EdgeSpan::Stretch,
                        alignment: crate::core::config::EdgeAlignment::Start,
                        along_offset: crate::core::config::DockOffset::Px(0),
                        gap: crate::core::config::DockLength::Px(0),
                    },
                    destination: crate::core::config::RelativeDestination::AnchorMonitor,
                    hide_with_target: false,
                    on_anchor_maximize: crate::core::config::AnchorMaximizePolicy::KeepDocked,
                    min_width_px: 120,
                    min_height_px: 120,
                },
                ..Default::default()
            },
            DockSlotConfig {
                id: "slot-changed".into(),
                target: DockTargetSpec {
                    exe_path: r"C:\Apps\Other.exe".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    runtime.prune_manual_identities_for_config(&next_cfg);
    assert!(runtime
        .manual_relative_companion_identities
        .contains_key("slot-keep"));
    assert!(!runtime
        .manual_relative_companion_identities
        .contains_key("slot-changed"));
    assert!(runtime.manual_anchor_identities.contains_key("anchor-keep"));
    assert!(!runtime
        .manual_anchor_identities
        .contains_key("anchor-removed"));
}

#[test]
fn m3a_dock_state_dto_projects_anchors_unified_relative_slots_and_runtime_flags() {
    use crate::api::dock::group_tx::{
        PendingApplyAnchor, RelativeOccupancyEntry, TopologySettleReason, TopologySettleState,
    };
    use crate::api::state::Inner;
    use crate::core::config::{
        default_config, AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, DockAnchorRef,
        DockAnchorTargetSpec, DockLength, DockOffset, DockPlacement, DockSlotConfig,
        DockTargetSpec, EdgeAlignment, EdgeRelation, EdgeSpan, RelativeDestination,
        RelativeGeometry,
    };
    use crate::core::contracts::dto::{DockAnchorStatusDto, DockSlotStatusDto};
    use crate::core::dock::DockOwnerKey;

    let mut cfg = default_config();
    cfg.dock.enabled = true;
    let anchor = AppAnchorConfig {
        id: "anchor-1".into(),
        name: "Browser".into(),
        mode: AppAnchorMode::MakeRoom,
        matcher: DockAnchorTargetSpec {
            exe_path: r"C:\Apps\Browser.exe".into(),
            ..Default::default()
        },
        ..Default::default()
    };
    let rel_slot = DockSlotConfig {
        id: "rel-1".into(),
        name: "Notes".into(),
        enabled: true,
        target: DockTargetSpec {
            exe_path: r"C:\Apps\Notes.exe".into(),
            ..Default::default()
        },
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "anchor-1".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Outside,
                thickness: DockLength::Px(320),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Start,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            hide_with_target: true,
            on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
            min_width_px: 200,
            min_height_px: 120,
        },
        ..Default::default()
    };
    cfg.dock.app_anchors.push(anchor.clone());
    cfg.dock.slots.push(rel_slot.clone());

    let mut inner = Inner::new(cfg.clone());
    inner.dock_runtime.applied_dock_global.enabled = true;
    inner
        .dock_runtime
        .applied_dock_anchors
        .insert(anchor.id.clone(), anchor.clone());
    inner
        .dock_runtime
        .applied_dock_slots
        .insert(rel_slot.id.clone(), rel_slot.clone());

    let anchor_id = test_identity(0x4101, 4101);
    let comp_id = test_identity(0x4102, 4102);
    inner.dock_runtime.relative_bindings.insert(
        "anchor-1".into(),
        super::RelativeBinding {
            owner_key: DockOwnerKey::AnchorGroup("anchor-1".into()),
            hwnd: anchor_id.hwnd,
            identity: anchor_id.clone(),
            identity_epoch: 11,
        },
    );
    inner.dock_runtime.relative_bindings.insert(
        "rel-1".into(),
        super::RelativeBinding {
            owner_key: DockOwnerKey::Slot("rel-1".into()),
            hwnd: comp_id.hwnd,
            identity: comp_id.clone(),
            identity_epoch: 12,
        },
    );
    inner.dock_runtime.anchor_observed_rects.insert(
        "anchor-1".into(),
        Rect {
            x: 0,
            y: 0,
            w: 1200,
            h: 900,
        },
    );
    inner
        .dock_runtime
        .anchor_resolved_monitors
        .insert("anchor-1".into(), r"\\.\DISPLAY1".into());
    inner
        .dock_runtime
        .relative_slot_resolved_monitors
        .insert("rel-1".into(), r"\\.\DISPLAY1".into());
    inner.dock_runtime.relative_occupancy.insert(
        "rel-1".into(),
        RelativeOccupancyEntry::committed(
            "rel-1",
            Rect {
                x: 1200,
                y: 0,
                w: 320,
                h: 900,
            },
            false,
            true,
        ),
    );
    inner.dock_runtime.topology_gen = 7;
    inner.dock_runtime.system_suspended = true;
    inner.dock_runtime.session_locked = true;
    inner.dock_runtime.topology_settling = Some(TopologySettleState::arm(
        Instant::now(),
        TopologySettleReason::DisplayChange,
    ));
    let ep = inner.dock_runtime.bump_apply_epoch();
    inner.dock_runtime.pending_apply_anchors.insert(
        "anchor-1".into(),
        PendingApplyAnchor {
            apply_epoch: ep,
            originating_tx_id: 99,
            config: anchor.clone(),
        },
    );
    inner.draft.future_schema_readonly = true;

    let dto = inner.dock_state_dto();
    assert_eq!(dto.topology_gen, 7);
    assert!(dto.future_schema_readonly);
    assert!(dto.system_suspended);
    assert!(dto.session_locked);
    assert!(dto.topology_settling);
    assert_eq!(dto.pending_apply_epoch, Some(ep));

    assert_eq!(dto.anchors.len(), 1);
    let a_dto = &dto.anchors[0];
    assert_eq!(a_dto.anchor_id, "anchor-1");
    assert_eq!(a_dto.status, DockAnchorStatusDto::Bound);
    assert_eq!(a_dto.bound_hwnd, Some(anchor_id.hwnd));
    assert_eq!(
        a_dto.bound_identity.as_ref().map(|i| i.hwnd),
        Some(anchor_id.hwnd)
    );
    assert_eq!(a_dto.resolved_monitor.as_deref(), Some(r"\\.\DISPLAY1"));
    assert_eq!(a_dto.observed_rect.map(|r| r.w), Some(1200));
    assert!(a_dto.has_pending_apply);

    assert_eq!(dto.slots.len(), 1);
    let s_dto = &dto.slots[0];
    assert_eq!(s_dto.slot_id, "rel-1");
    assert_eq!(s_dto.status, DockSlotStatusDto::Attached);
    assert_eq!(s_dto.attached_hwnd, Some(comp_id.hwnd));
    assert_eq!(
        s_dto.attached_identity.as_ref().map(|i| i.pid),
        Some(comp_id.pid)
    );
    assert_eq!(s_dto.resolved_monitor.as_deref(), Some(r"\\.\DISPLAY1"));
    assert_eq!(s_dto.last_landed_rect.map(|r| r.w), Some(320));

    // Tray menu state reflects live Relative binding.
    let tray = inner.tray_menu_state();
    assert_eq!(tray.dock_slots.len(), 1);
    assert!(tray.dock_slots[0].active);
    assert_eq!(tray.dock_slots[0].status_label, "Docked");
}

#[test]
fn m3a_relative_drag_to_undock_and_single_edge_resize_parity() {
    use crate::api::dock::events::{
        stage_relative_drag_completion_with_undock, RelativeDragOutcome,
    };
    use crate::api::dock::group_tx::RelativeOccupancyEntry;
    use crate::core::config::{
        AnchorMaximizePolicy, DockAnchorRef, DockConfig, DockLength, DockOffset, DockPlacement,
        DockSlotConfig, DockTargetSpec, EdgeAlignment, EdgeRelation, EdgeSpan, MonitorSelector,
        RelativeDestination, RelativeGeometry,
    };
    use crate::core::dock::{DockOwnerKey, MonitorInfo, ObservedWindowState};

    let mut runtime = DockRuntime::default();
    let mut ownership = DockOwnershipRegistry::new();
    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        is_primary: true,
        work_area: RAW_1080P,
        monitor_rect: RAW_1080P,
    }];

    let mut slot = DockSlotConfig {
        id: "rel-drag".into(),
        enabled: true,
        drag_to_undock: true,
        always_on_top: true,
        remember_floating_rect: true,
        target: DockTargetSpec {
            exe_path: r"C:\Apps\Notes.exe".into(),
            ..Default::default()
        },
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::Monitor {
                selector: MonitorSelector::Primary,
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Inside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Start,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            hide_with_target: false,
            on_anchor_maximize: AnchorMaximizePolicy::KeepDocked,
            min_width_px: 200,
            min_height_px: 120,
        },
        ..Default::default()
    };
    let mut cfg = DockConfig {
        enabled: true,
        drag_undock_threshold_px: 40,
        slots: vec![slot.clone()],
        ..Default::default()
    };

    let hwnd = 0x5201;
    let id = test_identity(hwnd, 5201);
    let ep = runtime.next_identity_epoch();
    let committed = Rect {
        x: 1620,
        y: 0,
        w: 300,
        h: 1040,
    };
    let _ = ownership.claim_tentative(hwnd, "rel-drag", false);
    runtime.relative_bindings.insert(
        "rel-drag".into(),
        super::RelativeBinding {
            owner_key: DockOwnerKey::Slot("rel-drag".into()),
            hwnd,
            identity: id.clone(),
            identity_epoch: ep,
        },
    );
    runtime.relative_occupancy.insert(
        "rel-drag".into(),
        RelativeOccupancyEntry::committed("rel-drag", committed, false, true),
    );
    runtime
        .manual_relative_companion_identities
        .insert("rel-drag".into(), (slot.target.clone(), id.clone()));

    // 1. Single-edge resize (left edge moves by 80px, right edge stays at 1920) -> NOT undocked.
    let resized = Rect {
        x: 1540,
        y: 0,
        w: 380,
        h: 1040,
    };
    let out_resize = stage_relative_drag_completion_with_undock(
        &mut runtime,
        Some(&mut ownership),
        &cfg,
        RAW_1080P,
        hwnd,
        ep,
        |_| {
            Some(ObservedWindowState {
                visible: resized,
                is_iconic: false,
                is_visible: true,
                is_zoomed: false,
                is_topmost: true,
            })
        },
        |_| IdentityVerification::Match,
        || monitors.clone(),
        |_| Some(r"\\.\DISPLAY1".into()),
    );
    assert_eq!(out_resize, RelativeDragOutcome::Relayout);
    assert!(runtime.relative_bindings.contains_key("rel-drag"));

    // 2. Drag-away with drag_to_undock=false -> Relayout (snaps back, stays bound).
    slot.drag_to_undock = false;
    cfg.slots[0] = slot.clone();
    let dragged = Rect {
        x: 700,
        y: 200,
        w: 300,
        h: 700,
    };
    let out_no_undock = stage_relative_drag_completion_with_undock(
        &mut runtime,
        Some(&mut ownership),
        &cfg,
        RAW_1080P,
        hwnd,
        ep,
        |_| {
            Some(ObservedWindowState {
                visible: dragged,
                is_iconic: false,
                is_visible: true,
                is_zoomed: false,
                is_topmost: true,
            })
        },
        |_| IdentityVerification::Match,
        || monitors.clone(),
        |_| Some(r"\\.\DISPLAY1".into()),
    );
    assert_eq!(out_no_undock, RelativeDragOutcome::Relayout);
    assert!(runtime.relative_bindings.contains_key("rel-drag"));

    // 3. Drag-away with drag_to_undock=true -> Undocked, topmost clear queued, ownership released,
    //    auto_reattach_suppressed latched, manual identity cleared, save_floating_rect=true.
    slot.drag_to_undock = true;
    cfg.slots[0] = slot;
    let out_undock = stage_relative_drag_completion_with_undock(
        &mut runtime,
        Some(&mut ownership),
        &cfg,
        RAW_1080P,
        hwnd,
        ep,
        |_| {
            Some(ObservedWindowState {
                visible: dragged,
                is_iconic: false,
                is_visible: true,
                is_zoomed: false,
                is_topmost: true,
            })
        },
        |_| IdentityVerification::Match,
        || monitors.clone(),
        |_| Some(r"\\.\DISPLAY1".into()),
    );
    assert_eq!(
        out_undock,
        RelativeDragOutcome::Undocked {
            slot_id: "rel-drag".into(),
            floating_rect: dragged,
            save_floating_rect: true,
        }
    );
    assert!(!runtime.relative_bindings.contains_key("rel-drag"));
    assert!(runtime
        .pending_topmost_clears
        .iter()
        .any(|c| c.identity.hwnd == hwnd));
    assert!(runtime.slots["rel-drag"].auto_reattach_suppressed);
    assert!(!runtime
        .manual_relative_companion_identities
        .contains_key("rel-drag"));
    assert!(!ownership.is_dock_protected(hwnd));
}

#[test]
fn m3a_detach_relative_binding_honors_saved_floating_rect_and_clears_manual_identity() {
    use crate::api::dock::coordinator::detach_relative_binding_with_restore_rect;
    use crate::core::config::DockTargetSpec;
    use crate::core::dock::DockOwnerKey;

    let mut runtime = DockRuntime::default();
    let mut ownership = DockOwnershipRegistry::new();
    let now = Instant::now();

    let hwnd = 0x5301;
    let id = test_identity(hwnd, 5301);
    let ep = runtime.next_identity_epoch();
    let orig_rect = Rect {
        x: 50,
        y: 50,
        w: 400,
        h: 400,
    };
    let current_docked = Rect {
        x: 1620,
        y: 0,
        w: 300,
        h: 1040,
    };
    let saved_floating = Rect {
        x: 600,
        y: 250,
        w: 500,
        h: 600,
    };
    runtime.capture_original_state_once(
        hwnd,
        ep,
        crate::platform::win32::OriginalWindowState {
            placement: Default::default(),
            visible_rect: orig_rect,
            was_zoomed: false,
            was_iconic: false,
            was_topmost: false,
        },
    );
    let _ = ownership.claim_tentative(hwnd, "rel-float", false);
    runtime.relative_bindings.insert(
        "rel-float".into(),
        super::RelativeBinding {
            owner_key: DockOwnerKey::Slot("rel-float".into()),
            hwnd,
            identity: id.clone(),
            identity_epoch: ep,
        },
    );
    runtime
        .manual_relative_companion_identities
        .insert("rel-float".into(), (DockTargetSpec::default(), id.clone()));

    let mv = detach_relative_binding_with_restore_rect(
        &mut runtime,
        &mut ownership,
        "rel-float",
        current_docked,
        Some(saved_floating),
        1,
        |_| IdentityVerification::Match,
        now,
    )
    .expect("expected restore move");
    assert_eq!(mv.hwnd, hwnd);
    assert_eq!(
        mv.desired_visible, saved_floating,
        "saved_floating_rect override must take precedence over original_state.visible_rect"
    );
    // Relative binding stays live until the DetachRestore move settles (ownership safety).
    assert!(runtime.relative_bindings.contains_key("rel-float"));

    // GoneOrReplaced path removes both relative_bindings and manual_relative_companion_identities.
    let mut rt_gone = DockRuntime::default();
    let mut own_gone = DockOwnershipRegistry::new();
    let ep_gone = rt_gone.next_identity_epoch();
    let _ = own_gone.claim_tentative(hwnd, "rel-gone", false);
    rt_gone.relative_bindings.insert(
        "rel-gone".into(),
        super::RelativeBinding {
            owner_key: DockOwnerKey::Slot("rel-gone".into()),
            hwnd,
            identity: id.clone(),
            identity_epoch: ep_gone,
        },
    );
    rt_gone
        .manual_relative_companion_identities
        .insert("rel-gone".into(), (DockTargetSpec::default(), id));
    let mv_gone = detach_relative_binding_with_restore_rect(
        &mut rt_gone,
        &mut own_gone,
        "rel-gone",
        current_docked,
        Some(saved_floating),
        1,
        |_| IdentityVerification::ConfirmedGoneOrReplaced,
        now,
    );
    assert!(mv_gone.is_none());
    assert!(!rt_gone.relative_bindings.contains_key("rel-gone"));
    assert!(!rt_gone
        .manual_relative_companion_identities
        .contains_key("rel-gone"));
}

#[test]
fn m3a_allow_min_size_expand_bounded_and_non_overlapping_acceptance() {
    use crate::api::dock::group_tx::{
        ActiveGroupTransaction, GroupParticipantRole, GroupParticipantSpec, GroupTxKey,
        GroupTxStepOutcome, PreTxWindowState,
    };
    use crate::core::dock::MoveCompletion;

    let now = Instant::now();
    let work_area = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    let p_target = GroupParticipantSpec {
        id: "s1".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "s1".into(),
            allow_overlap: false,
        },
        hwnd: 0x6101,
        identity: test_identity(0x6101, 6101),
        identity_epoch: 1,
        pre_tx_rect: Rect {
            x: 800,
            y: 100,
            w: 300,
            h: 600,
        },
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: Rect {
            x: 1620,
            y: 0,
            w: 300,
            h: 1040,
        },
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };
    let p_sibling = GroupParticipantSpec {
        id: "s2".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "s2".into(),
            allow_overlap: false,
        },
        hwnd: 0x6102,
        identity: test_identity(0x6102, 6102),
        identity_epoch: 2,
        pre_tx_rect: Rect {
            x: 400,
            y: 100,
            w: 300,
            h: 600,
        },
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: Rect {
            x: 0,
            y: 0,
            w: 300,
            h: 1040,
        },
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };

    // 1. Bounded non-overlapping expansion (300px -> 360px within 1920px monitor) -> accepted.
    let mut rt_ok = DockRuntime::default();
    let mut own_ok = DockOwnershipRegistry::new();
    let key_ok = GroupTxKey {
        group_id: "grp-ok".into(),
        layout_generation: 0,
        topology_gen: 0,
        apply_epoch: 0,
    };
    let (tx_ok, moves_ok) = ActiveGroupTransaction::start(
        &mut rt_ok,
        &mut own_ok,
        key_ok,
        vec![p_target.clone(), p_sibling.clone()],
        &[],
        &[],
        None,
        None,
        |_| IdentityVerification::Match,
        now,
    )
    .expect("start tx_ok");
    let mut bounds = HashMap::new();
    bounds.insert("s1".into(), work_area);
    let mut tx_ok = tx_ok.with_allow_min_size_expand(bounds.clone(), Vec::new());
    let mv_s1 = moves_ok.iter().find(|m| m.hwnd == 0x6101).unwrap();
    let expanded = Rect {
        x: 1560,
        y: 0,
        w: 360,
        h: 1040,
    };
    let _ = rt_ok.queue.finish_active(
        mv_s1.hwnd,
        mv_s1.tx_id,
        MoveCompletion::Settled,
        expanded,
        now,
    );
    let out_ok = tx_ok.record_settled(
        &mut rt_ok,
        &mut own_ok,
        mv_s1.hwnd,
        mv_s1.tx_id,
        expanded,
        true,
        |_| IdentityVerification::Match,
        |_| None,
        now,
    );
    assert!(matches!(
        out_ok,
        GroupTxStepOutcome::InProgress {
            remaining_in_wave: 1
        }
    ));
    assert_eq!(tx_ok.participants[0].target_rect, expanded);

    // 2. Out-of-bounds clamped expansion (exceeds monitor right edge 1920) -> Draining/Rollback.
    let mut rt_oob = DockRuntime::default();
    let mut own_oob = DockOwnershipRegistry::new();
    let key_oob = GroupTxKey {
        group_id: "grp-oob".into(),
        layout_generation: 0,
        topology_gen: 0,
        apply_epoch: 0,
    };
    let (tx_oob, moves_oob) = ActiveGroupTransaction::start(
        &mut rt_oob,
        &mut own_oob,
        key_oob,
        vec![p_target, p_sibling],
        &[],
        &[],
        None,
        None,
        |_| IdentityVerification::Match,
        now,
    )
    .expect("start tx_oob");
    let mut tx_oob = tx_oob.with_allow_min_size_expand(bounds, Vec::new());
    let mv_s1_oob = moves_oob.iter().find(|m| m.hwnd == 0x6101).unwrap();
    let oob_rect = Rect {
        x: 1620,
        y: 0,
        w: 400,
        h: 1040,
    };
    let _ = rt_oob.queue.finish_active(
        mv_s1_oob.hwnd,
        mv_s1_oob.tx_id,
        MoveCompletion::Settled,
        oob_rect,
        now,
    );
    let out_oob = tx_oob.record_settled(
        &mut rt_oob,
        &mut own_oob,
        mv_s1_oob.hwnd,
        mv_s1_oob.tx_id,
        oob_rect,
        true,
        |_| IdentityVerification::Match,
        |_| None,
        now,
    );
    assert!(
        matches!(
            out_oob,
            GroupTxStepOutcome::DrainingForRollback { .. }
                | GroupTxStepOutcome::RollbackDispatched { .. }
                | GroupTxStepOutcome::RolledBack { .. }
        ),
        "out-of-bounds clamped expansion must trigger rollback, got {out_oob:?}"
    );
}

#[test]
fn m3a_slot_reorder_expected_draft_rev_and_toggle_all_clears_anchor_removals() {
    use crate::api::commands::{handle, CommandContext};
    use crate::api::dock::group_tx::PendingApplyAnchorRemoval;
    use crate::api::state::Inner;
    use crate::core::config::{default_config, DockSlotConfig};
    use crate::core::contracts::commands::CommandPayload;
    use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
    use crate::platform::system::HotkeyFailures;
    use std::sync::{Arc, OnceLock};

    let mut cfg = default_config();
    cfg.dock.enabled = false;
    cfg.dock.slots.push(DockSlotConfig {
        id: "s1".into(),
        ..Default::default()
    });
    cfg.dock.slots.push(DockSlotConfig {
        id: "s2".into(),
        ..Default::default()
    });
    let mut inner = Inner::new(cfg);

    let queue = Arc::new(NativeQueue::new());
    let hwnd_lock = Arc::new(OnceLock::new());
    let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        hwnd_lock,
        tokio::sync::watch::Sender::new(false),
    );
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    // 1. Stale expected_draft_rev is rejected without mutating order.
    let stale_err = handle(
        CommandPayload::DockSlotReorder {
            ordered_ids: vec!["s2".into(), "s1".into()],
            expected_draft_rev: Some(inner.draft_rev() + 99),
        },
        &mut inner,
        &mut ctx,
    );
    assert!(stale_err.is_err());
    assert_eq!(inner.draft.dock.slots[0].id, "s1");

    // 2. Matching expected_draft_rev succeeds.
    let current_rev = inner.draft_rev();
    handle(
        CommandPayload::DockSlotReorder {
            ordered_ids: vec!["s2".into(), "s1".into()],
            expected_draft_rev: Some(current_rev),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("matching expected_draft_rev should succeed");
    assert_eq!(inner.draft.dock.slots[0].id, "s2");
    assert_eq!(inner.draft.dock.slots[1].id, "s1");

    // 3. DockToggleAll toggling on clears pending_apply_anchor_removals.
    inner.dock_runtime.pending_apply_anchor_removals.insert(
        "anchor-old".into(),
        PendingApplyAnchorRemoval {
            apply_epoch: 2,
            originating_tx_id: 42,
        },
    );
    inner.dock_runtime.applied_dock_global.enabled = false;
    handle(CommandPayload::DockToggleAll, &mut inner, &mut ctx).expect("DockToggleAll on");
    assert_eq!(inner.dock_runtime.runtime_enabled_override, Some(true));
    assert!(
        inner.dock_runtime.pending_apply_anchor_removals.is_empty(),
        "toggling docks on must clear stale pending_apply_anchor_removals"
    );
}

#[test]
fn m3a_audit_relative_retry_rejects_quarantined_binding() {
    use crate::api::commands::{handle, CommandContext};
    use crate::api::state::Inner;
    use crate::core::config::{
        default_config, DockAnchorRef, DockLength, DockPlacement, DockSlotConfig, EdgeAlignment,
        EdgeRelation, EdgeSpan, MonitorSelector, RelativeDestination, RelativeGeometry,
    };
    use crate::core::contracts::commands::CommandPayload;
    use crate::core::dock::{DockOwnerKey, DockSide, MoveCompletion, PendingMove};
    use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
    use crate::platform::system::HotkeyFailures;
    use std::sync::{Arc, OnceLock};

    let mut cfg = default_config();
    cfg.dock.enabled = true;
    let rel_slot = DockSlotConfig {
        id: "rel-q".into(),
        enabled: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::Monitor {
                selector: MonitorSelector::Primary,
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Inside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Start,
                along_offset: Default::default(),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::default(),
            on_anchor_maximize: Default::default(),
            hide_with_target: Default::default(),
            min_width_px: 100,
            min_height_px: 100,
        },
        ..Default::default()
    };
    cfg.dock.slots.push(rel_slot.clone());
    let mut inner = Inner::new(cfg);
    inner.dock_runtime.applied_dock_global.enabled = true;
    inner
        .dock_runtime
        .applied_dock_slots
        .insert("rel-q".into(), rel_slot);

    let now = Instant::now();
    let hwnd = 9901isize;
    let id = WindowIdentity {
        hwnd,
        pid: 9901,
        process_creation_time: 100,
        exe_path_normalized: "c:\\app\\tool.exe".into(),
        class_name: "ToolWnd".into(),
    };
    inner.dock_runtime.relative_bindings.insert(
        "rel-q".into(),
        super::RelativeBinding {
            owner_key: DockOwnerKey::Slot("rel-q".into()),
            hwnd,
            identity: id,
            identity_epoch: 7,
        },
    );
    // Quarantine the bound HWND in PendingMoveQueue.
    let target_rect = Rect {
        x: 0,
        y: 0,
        w: 300,
        h: 400,
    };
    let mv = PendingMove::new(1, hwnd, target_rect, target_rect, target_rect, now, 7);
    let _ = inner.dock_runtime.queue.enqueue(mv);
    let _ =
        inner
            .dock_runtime
            .queue
            .finish_active(hwnd, 1, MoveCompletion::TimedOut, target_rect, now);
    assert!(inner.dock_runtime.queue.is_quarantined(hwnd));

    let queue = Arc::new(NativeQueue::new());
    let hwnd_lock = Arc::new(OnceLock::new());
    let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        hwnd_lock,
        tokio::sync::watch::Sender::new(false),
    );
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    let err = handle(
        CommandPayload::DockRetrySlot {
            slot_id: "rel-q".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .expect_err("DockRetrySlot must reject quarantined Relative binding");
    assert!(
        err.to_string().contains("quarantined"),
        "expected quarantine error, got: {err}"
    );
}

#[test]
fn m3a_ind_audit_p1_released_companion_never_reattaches_after_apply() {
    use crate::api::dock::group_tx::{
        reconcile_relative_groups_for_config, PreTxWindowState, ResolvedRelativeWindow,
    };
    use crate::core::config::{
        DockAnchorRef, DockConfig, DockLength, DockPlacement, DockSlotConfig, EdgeAlignment,
        EdgeRelation, EdgeSpan, MonitorSelector, RelativeDestination, RelativeGeometry,
    };
    use crate::core::dock::MonitorInfo;

    let mut rt = DockRuntime::default();
    let mut own = DockOwnershipRegistry::new();
    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        monitor_rect: RAW_1080P,
        work_area: RAW_1080P,
        is_primary: true,
    }];
    let slot = DockSlotConfig {
        id: "rel-released".into(),
        enabled: true,
        auto_reattach: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::Monitor {
                selector: MonitorSelector::Primary,
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Inside,
                thickness: DockLength::Px(320),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Start,
                along_offset: Default::default(),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::default(),
            on_anchor_maximize: Default::default(),
            hide_with_target: Default::default(),
            min_width_px: 120,
            min_height_px: 120,
        },
        ..DockSlotConfig::default()
    };
    let mut cfg = DockConfig {
        enabled: true,
        ..Default::default()
    };
    cfg.slots.push(slot.clone());

    // Simulate a user-released / dragged-away companion with auto_reattach_suppressed = true.
    let mut slot_rt = ManagedSlotRuntime::new(slot.id.clone(), slot.side, slot.reserve_space);
    slot_rt.auto_reattach_suppressed = true;
    rt.slots.insert(slot.id.clone(), slot_rt);
    rt.apply_epoch = 3;

    let t0 = Instant::now();
    let moves = reconcile_relative_groups_for_config(
        &mut rt,
        &mut own,
        &cfg,
        3,
        &monitors,
        Some(RAW_1080P),
        |_| None,
        |_| {
            Some(ResolvedRelativeWindow {
                identity: test_identity(9401, 5401),
                identity_epoch: 0,
                current_rect: Rect {
                    x: 100,
                    y: 100,
                    w: 400,
                    h: 500,
                },
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| IdentityVerification::Match,
        t0,
    );
    assert!(
        moves.is_empty(),
        "released/dragged-away companion must not auto-reattach even with non-zero apply_epoch"
    );
    assert!(!rt.relative_bindings.contains_key("rel-released"));
}

#[test]
fn m3a_ind_audit_p1_releasing_last_makeroom_companion_restores_anchor() {
    use crate::api::dock::group_tx::{
        reconcile_relative_groups_for_config, GroupTxStepOutcome, PreTxWindowState,
        ResolvedRelativeWindow,
    };
    use crate::core::config::{
        AppAnchorConfig, AppAnchorMode, DockAnchorRef, DockConfig, DockLength, DockPlacement,
        DockSlotConfig, EdgeAlignment, EdgeRelation, EdgeSpan, MakeRoomSplitPrecedence,
        RelativeDestination, RelativeGeometry,
    };
    use crate::core::dock::{MonitorInfo, MoveCompletion};

    let mut rt = DockRuntime::default();
    let mut own = DockOwnershipRegistry::new();
    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        monitor_rect: RAW_1080P,
        work_area: RAW_1080P,
        is_primary: true,
    }];
    let mut cfg = DockConfig {
        enabled: true,
        ..Default::default()
    };
    cfg.app_anchors.push(AppAnchorConfig {
        id: "ide".into(),
        mode: AppAnchorMode::MakeRoom,
        split_precedence: MakeRoomSplitPrecedence::TopBottomFirst,
        min_target_width_px: 400,
        min_target_height_px: 300,
        ..Default::default()
    });
    let comp_slot = DockSlotConfig {
        id: "term".into(),
        enabled: true,
        auto_reattach: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "ide".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Inside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Start,
                along_offset: Default::default(),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            on_anchor_maximize: Default::default(),
            hide_with_target: false,
            min_width_px: 120,
            min_height_px: 120,
        },
        ..DockSlotConfig::default()
    };
    cfg.slots.push(comp_slot.clone());

    let outer_envelope = Rect {
        x: 100,
        y: 100,
        w: 1000,
        h: 800,
    };
    let shrunk_anchor = Rect {
        x: 100,
        y: 100,
        w: 700,
        h: 800,
    };
    let t0 = Instant::now();

    // 1. Bind and commit MakeRoom group (Wave 0 anchor shrink -> Wave 1 companion).
    let w0 = reconcile_relative_groups_for_config(
        &mut rt,
        &mut own,
        &cfg,
        0,
        &monitors,
        Some(RAW_1080P),
        |_| {
            Some(ResolvedRelativeWindow {
                identity: test_identity(9501, 5501),
                identity_epoch: 0,
                current_rect: outer_envelope,
                pre_tx_state: PreTxWindowState::default(),
                original_state: Some(OriginalWindowState::from_visible_rect(
                    outer_envelope,
                    false,
                    false,
                    false,
                )),
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| {
            Some(ResolvedRelativeWindow {
                identity: test_identity(9502, 5502),
                identity_epoch: 0,
                current_rect: Rect {
                    x: 1200,
                    y: 100,
                    w: 300,
                    h: 800,
                },
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| IdentityVerification::Match,
        t0,
    );
    assert_eq!(w0.len(), 1);
    assert_eq!(w0[0].hwnd, 9501);
    let _ = rt.queue.finish_active(
        9501,
        w0[0].tx_id,
        MoveCompletion::Settled,
        shrunk_anchor,
        t0,
    );
    let mut tx = rt
        .active_group_transactions
        .remove("ide")
        .expect("active tx");
    let w1 = match tx.record_settled(
        &mut rt,
        &mut own,
        9501,
        w0[0].tx_id,
        shrunk_anchor,
        false,
        |_| IdentityVerification::Match,
        |_| None,
        t0,
    ) {
        GroupTxStepOutcome::DispatchedNextWave { moves, .. } => moves,
        other => panic!("expected DispatchedNextWave, got {other:?}"),
    };
    assert_eq!(w1.len(), 1);
    let comp_target = w1[0].desired_visible;
    let _ = rt
        .queue
        .finish_active(9502, w1[0].tx_id, MoveCompletion::Settled, comp_target, t0);
    let outcome = tx.record_settled(
        &mut rt,
        &mut own,
        9502,
        w1[0].tx_id,
        comp_target,
        false,
        |_| IdentityVerification::Match,
        |_| None,
        t0,
    );
    assert!(matches!(outcome, GroupTxStepOutcome::Committed { .. }));
    assert!(rt.relative_bindings.contains_key("ide"));
    assert_eq!(
        rt.make_room_accepted_envelopes.get("ide").copied(),
        Some(outer_envelope)
    );

    // 2. Release/suppress the last companion and reconcile: anchor must be restored to outer_envelope.
    rt.relative_bindings.remove("term");
    let mut comp_rt =
        ManagedSlotRuntime::new(comp_slot.id, comp_slot.side, comp_slot.reserve_space);
    comp_rt.auto_reattach_suppressed = true;
    rt.slots.insert("term".into(), comp_rt);

    let restore_moves = reconcile_relative_groups_for_config(
        &mut rt,
        &mut own,
        &cfg,
        0,
        &monitors,
        Some(RAW_1080P),
        |_| {
            Some(ResolvedRelativeWindow {
                identity: test_identity(9501, 5501),
                identity_epoch: 1,
                current_rect: shrunk_anchor,
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| None,
        |_| IdentityVerification::Match,
        t0 + Duration::from_secs(1),
    );
    assert_eq!(
        restore_moves.len(),
        1,
        "releasing the last MakeRoom companion must dispatch a restore move for the anchor"
    );
    assert_eq!(restore_moves[0].hwnd, 9501);
    assert_eq!(restore_moves[0].desired_visible, outer_envelope);
    assert!(restore_moves[0].kind.is_restore());
    assert!(rt.queue.active(9501).is_some_and(|m| m.kind.is_restore()));
}

#[test]
fn m3a_ind_audit_p1_min_size_expand_rejects_screen_edge_and_asymmetric_overlap() {
    use crate::api::dock::group_tx::{
        ActiveGroupTransaction, GroupParticipantRole, GroupParticipantSpec, GroupTxKey,
        GroupTxStepOutcome, PreTxWindowState, RelativeOccupancyEntry,
    };
    use crate::core::dock::{MoveCompletion, OccupiedRegion};

    let now = Instant::now();
    let work_area = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    let target_rect = Rect {
        x: 1300,
        y: 0,
        w: 300,
        h: 1040,
    };
    let expanded_rect = Rect {
        x: 1300,
        y: 0,
        w: 360,
        h: 1040,
    };
    let make_spec = |id: &str, hwnd: isize, allow_overlap: bool| GroupParticipantSpec {
        id: id.into(),
        role: GroupParticipantRole::Companion {
            slot_id: id.into(),
            allow_overlap,
        },
        hwnd,
        identity: test_identity(hwnd, hwnd as u32),
        identity_epoch: 1,
        pre_tx_rect: Rect {
            x: 100,
            y: 100,
            w: 300,
            h: 600,
        },
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect,
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };
    let mut bounds = HashMap::new();
    bounds.insert("s1".into(), work_area);

    // Case A: Clamped expansion invades a ScreenEdge reservation at x=1600..1920 -> rejected.
    let screen_edge_occ = vec![OccupiedRegion {
        owner_id: "edge-right".into(),
        rect: Rect {
            x: 1600,
            y: 0,
            w: 320,
            h: 1040,
        },
        allow_overlap: false,
    }];
    let mut rt_a = DockRuntime::default();
    let mut own_a = DockOwnershipRegistry::new();
    let (tx_a, moves_a) = ActiveGroupTransaction::start(
        &mut rt_a,
        &mut own_a,
        GroupTxKey {
            group_id: "grp-se".into(),
            layout_generation: 0,
            topology_gen: 0,
            apply_epoch: 0,
        },
        vec![make_spec("s1", 0x6201, true)],
        &screen_edge_occ,
        &[],
        None,
        None,
        |_| IdentityVerification::Match,
        now,
    )
    .expect("start tx_a");
    let mut tx_a = tx_a.with_allow_min_size_expand(bounds.clone(), screen_edge_occ);
    let mv_a = &moves_a[0];
    let _ = rt_a.queue.finish_active(
        mv_a.hwnd,
        mv_a.tx_id,
        MoveCompletion::Settled,
        expanded_rect,
        now,
    );
    let out_a = tx_a.record_settled(
        &mut rt_a,
        &mut own_a,
        mv_a.hwnd,
        mv_a.tx_id,
        expanded_rect,
        true,
        |_| IdentityVerification::Match,
        |_| None,
        now,
    );
    assert!(
        !matches!(out_a, GroupTxStepOutcome::Committed { .. }),
        "min-size expand overlapping ScreenEdge reservation must be rejected, got {out_a:?}"
    );

    // Case B: Asymmetric overlap (self allows overlap, committed relative neighbor forbids it) -> rejected.
    let mut rt_b = DockRuntime::default();
    let mut own_b = DockOwnershipRegistry::new();
    rt_b.relative_occupancy.insert(
        "other-slot".into(),
        RelativeOccupancyEntry::committed(
            "other-slot",
            Rect {
                x: 1620,
                y: 0,
                w: 300,
                h: 1040,
            },
            false,
            true,
        ),
    );
    let (tx_b, moves_b) = ActiveGroupTransaction::start(
        &mut rt_b,
        &mut own_b,
        GroupTxKey {
            group_id: "grp-asym".into(),
            layout_generation: 0,
            topology_gen: 0,
            apply_epoch: 0,
        },
        vec![make_spec("s1", 0x6202, true)],
        &[],
        &[],
        None,
        None,
        |_| IdentityVerification::Match,
        now,
    )
    .expect("start tx_b");
    let mut tx_b = tx_b.with_allow_min_size_expand(bounds.clone(), Vec::new());
    let mv_b = &moves_b[0];
    let _ = rt_b.queue.finish_active(
        mv_b.hwnd,
        mv_b.tx_id,
        MoveCompletion::Settled,
        expanded_rect,
        now,
    );
    let out_b = tx_b.record_settled(
        &mut rt_b,
        &mut own_b,
        mv_b.hwnd,
        mv_b.tx_id,
        expanded_rect,
        true,
        |_| IdentityVerification::Match,
        |_| None,
        now,
    );
    assert!(
        !matches!(out_b, GroupTxStepOutcome::Committed { .. }),
        "min-size expand violating mutual overlap (other allow_overlap=false) must be rejected, got {out_b:?}"
    );

    // Case C: Mutual overlap (both self and committed neighbor allow_overlap=true) -> accepted.
    let mut rt_c = DockRuntime::default();
    let mut own_c = DockOwnershipRegistry::new();
    rt_c.relative_occupancy.insert(
        "other-slot".into(),
        RelativeOccupancyEntry::committed(
            "other-slot",
            Rect {
                x: 1620,
                y: 0,
                w: 300,
                h: 1040,
            },
            true,
            true,
        ),
    );
    let (tx_c, moves_c) = ActiveGroupTransaction::start(
        &mut rt_c,
        &mut own_c,
        GroupTxKey {
            group_id: "grp-mutual".into(),
            layout_generation: 0,
            topology_gen: 0,
            apply_epoch: 0,
        },
        vec![make_spec("s1", 0x6203, true)],
        &[],
        &[],
        None,
        None,
        |_| IdentityVerification::Match,
        now,
    )
    .expect("start tx_c");
    let mut tx_c = tx_c.with_allow_min_size_expand(bounds, Vec::new());
    let mv_c = &moves_c[0];
    let _ = rt_c.queue.finish_active(
        mv_c.hwnd,
        mv_c.tx_id,
        MoveCompletion::Settled,
        expanded_rect,
        now,
    );
    let out_c = tx_c.record_settled(
        &mut rt_c,
        &mut own_c,
        mv_c.hwnd,
        mv_c.tx_id,
        expanded_rect,
        true,
        |_| IdentityVerification::Match,
        |_| None,
        now,
    );
    assert!(
        matches!(out_c, GroupTxStepOutcome::Committed { .. }),
        "mutual allow_overlap=true without ScreenEdge invasion should commit, got {out_c:?}"
    );
}

#[test]
fn m3a_ind_audit_p1_makeroom_capture_verifies_roundtrip_rect() {
    use crate::core::config::{
        DockLength, EdgeAlignment, EdgeRelation, EdgeSpan, MakeRoomSplitPrecedence,
        RelativeDestination, RelativeGeometry,
    };
    use crate::core::dock::{
        invert_make_room_thickness, rect_within_tolerance, solve_make_room_group,
        MakeRoomCompanionInput, MakeRoomGroupInput, MonitorInfo, RelativeSolveEnv,
    };

    let envelope = Rect {
        x: 100,
        y: 100,
        w: 1000,
        h: 800,
    };
    let env = RelativeSolveEnv {
        monitors: vec![MonitorInfo {
            display_name: r"\\.\DISPLAY1".into(),
            monitor_rect: RAW_1080P,
            work_area: RAW_1080P,
            is_primary: true,
        }],
        primary_effective_work_area: Some(RAW_1080P),
        occupied_regions: Vec::new(),
    };

    // 1. Exact right-edge strip (300px wide, full 800px height at x=800) roundtrips within 1px.
    let valid_observed = Rect {
        x: 800,
        y: 100,
        w: 300,
        h: 800,
    };
    let thick_ok = invert_make_room_thickness(
        valid_observed,
        envelope,
        DockSide::Right,
        DockLength::Px(250),
    )
    .expect("valid width");
    let sol_ok = solve_make_room_group(
        &MakeRoomGroupInput {
            anchor_id: "ide".into(),
            accepted_envelope: envelope,
            split_precedence: MakeRoomSplitPrecedence::TopBottomFirst,
            min_target_width_px: 400,
            min_target_height_px: 300,
            companions: vec![MakeRoomCompanionInput {
                slot_id: "term".into(),
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Right,
                    relation: EdgeRelation::Inside,
                    thickness: thick_ok,
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Start,
                    along_offset: Default::default(),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 120,
                min_height_px: 120,
            }],
        },
        &env,
    )
    .expect("valid solve");
    assert!(rect_within_tolerance(
        sol_ok.companions[0].rect,
        valid_observed,
        1
    ));

    // 2. Displaced/floating rect with the same 300px width (wrong x, y, h) passes thickness
    //    inversion alone, but MUST fail the solved-rect roundtrip check!
    let displaced_observed = Rect {
        x: 250,
        y: 200,
        w: 300,
        h: 400,
    };
    let thick_disp = invert_make_room_thickness(
        displaced_observed,
        envelope,
        DockSide::Right,
        DockLength::Px(250),
    )
    .expect("thickness alone succeeds");
    assert_eq!(thick_disp, DockLength::Px(300));
    assert!(
        !rect_within_tolerance(sol_ok.companions[0].rect, displaced_observed, 1),
        "displaced window must fail MakeRoom solved-rect roundtrip"
    );
}

#[test]
fn m3a_ind_audit_p1_manual_attach_propagates_pending_apply_epoch() {
    use crate::api::dock::group_tx::{
        reconcile_relative_groups_for_config, GroupTxStepOutcome, PreTxWindowState,
        ResolvedRelativeWindow,
    };
    use crate::api::dock::PendingApplySlot;
    use crate::core::config::{
        DockAnchorRef, DockConfig, DockLength, DockPlacement, DockSlotConfig, EdgeAlignment,
        EdgeRelation, EdgeSpan, MonitorSelector, RelativeDestination, RelativeGeometry,
    };
    use crate::core::dock::{MonitorInfo, MoveCompletion};

    let mut rt = DockRuntime::default();
    let mut own = DockOwnershipRegistry::new();
    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        monitor_rect: RAW_1080P,
        work_area: RAW_1080P,
        is_primary: true,
    }];
    let slot = DockSlotConfig {
        id: "rel-epoch".into(),
        enabled: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::Monitor {
                selector: MonitorSelector::Primary,
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Inside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Start,
                along_offset: Default::default(),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::default(),
            on_anchor_maximize: Default::default(),
            hide_with_target: Default::default(),
            min_width_px: 120,
            min_height_px: 120,
        },
        ..DockSlotConfig::default()
    };
    let mut cfg = DockConfig {
        enabled: true,
        ..Default::default()
    };
    cfg.slots.push(slot.clone());

    let epoch = 4;
    rt.apply_epoch = epoch;
    rt.pending_apply_slots.insert(
        "rel-epoch".into(),
        PendingApplySlot {
            apply_epoch: epoch,
            originating_tx_id: 0,
            config: slot.clone(),
        },
    );

    let t0 = Instant::now();
    let moves = reconcile_relative_groups_for_config(
        &mut rt,
        &mut own,
        &cfg,
        epoch,
        &monitors,
        Some(RAW_1080P),
        |_| None,
        |_| {
            Some(ResolvedRelativeWindow {
                identity: test_identity(9601, 5601),
                identity_epoch: 0,
                current_rect: Rect {
                    x: 100,
                    y: 100,
                    w: 300,
                    h: 500,
                },
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| IdentityVerification::Match,
        t0,
    );
    assert_eq!(moves.len(), 1);
    let tx_key = rt
        .active_group_transactions
        .values()
        .next()
        .expect("active group tx")
        .key
        .clone();
    assert_eq!(
        tx_key.apply_epoch, epoch,
        "group transaction started during pending Apply must carry the pending apply_epoch"
    );
    let target = moves[0].desired_visible;
    let _ = rt
        .queue
        .finish_active(9601, moves[0].tx_id, MoveCompletion::Settled, target, t0);
    let mut tx = rt
        .active_group_transactions
        .remove(&tx_key.group_id)
        .unwrap();
    let out = tx.record_settled(
        &mut rt,
        &mut own,
        9601,
        moves[0].tx_id,
        target,
        true,
        |_| IdentityVerification::Match,
        |_| None,
        t0,
    );
    assert!(matches!(out, GroupTxStepOutcome::Committed { .. }));
    assert!(
        rt.applied_dock_slots.contains_key("rel-epoch"),
        "verified settlement with propagated apply_epoch must promote applied_dock_slots"
    );
}

#[test]
fn m3a_ind_audit_p2_capture_anchor_retains_manual_identity_on_query_failure() {
    use crate::api::commands::{
        resolve_relative_window_with_manual_retention, RelativeWindowResolution,
    };
    use crate::core::engine_core::CandidateWindow;

    let manual_id = test_identity(9701, 5701);
    let other_win = CandidateWindow {
        hwnd: 9702,
        pid: 5702,
        process_path: r"C:\Apps\ide.exe".into(),
        class: "IdeWnd".into(),
        title: "Workspace B".into(),
        rect: Rect {
            x: 0,
            y: 0,
            w: 1200,
            h: 800,
        },
    };
    let mut retained = Some(manual_id.clone());
    let res = resolve_relative_window_with_manual_retention(
        &[other_win],
        &mut retained,
        r"C:\Apps\ide.exe",
        None,
        None,
        |_| IdentityVerification::QueryFailure,
        |_| panic!("must not build fallback window on temporary QueryFailure"),
        |w| Some(test_identity(w.hwnd, w.pid)),
    );
    assert!(
        matches!(res, RelativeWindowResolution::NotReady),
        "temporary QueryFailure on manual anchor must return NotReady, never fall back to another window"
    );
    assert_eq!(
        retained,
        Some(manual_id),
        "temporary QueryFailure must retain the manually selected anchor identity"
    );
}

#[test]
fn m3a_full_audit_p1_protected_window_marks_existing_blocked_not_no_match() {
    use crate::api::commands::select_dock_matches_with_status;
    use crate::core::config::{DockConfig, DockSlotConfig, DockTargetSpec};
    use crate::core::engine_core::CandidateWindow;

    let mut cfg = DockConfig {
        enabled: true,
        ..DockConfig::default()
    };
    cfg.slots.push(DockSlotConfig {
        id: "slot-new".into(),
        enabled: true,
        auto_launch_on_startup: true,
        target: DockTargetSpec {
            exe_path: r"C:\Apps\tool.exe".into(),
            ..DockTargetSpec::default()
        },
        ..DockSlotConfig::default()
    });

    let mut runtime = DockRuntime::default();
    let mut ownership = DockOwnershipRegistry::new();
    // Window 9801 is already dock-protected by another dock slot/anchor.
    ownership
        .claim_tentative(9801, "other-slot", false)
        .expect("claim");

    let cand = CandidateWindow {
        hwnd: 9801,
        pid: 5801,
        process_path: r"C:\Apps\tool.exe".into(),
        class: "ToolWnd".into(),
        title: "Tool".into(),
        rect: Rect {
            x: 0,
            y: 0,
            w: 600,
            h: 400,
        },
    };

    let (assignments, matched_slots) = select_dock_matches_with_status(
        &cfg,
        &mut runtime,
        &ownership,
        &[cand],
        Some("slot-new"),
        true,
    );
    assert!(
        assignments.is_empty(),
        "protected window must never be stolen by another slot"
    );
    assert!(
        matched_slots.contains("slot-new"),
        "protected matching window must be recorded in matched_slots so startup sees ExistingBlocked, not NoMatch"
    );
    assert!(
        !runtime.slots.get("slot-new").is_some_and(|s| matches!(
            s.status,
            DockSlotStatus::Ambiguous | DockSlotStatus::CompetingSlots
        )),
        "protected window must not mark slot Ambiguous or CompetingSlots"
    );
}

#[test]
fn m3a_full_audit_p1_topmost_clear_verifies_identity_and_settles_via_queue() {
    use crate::api::dock::coordinator::{
        flush_pending_topmost_clears, step_verifications, DockDispatchAction,
    };
    use crate::api::dock::PendingTopmostClear;
    use crate::core::dock::MoveKind;

    let t0 = Instant::now();
    let mut runtime = DockRuntime::default();
    let mut ownership = DockOwnershipRegistry::new();

    // 1. ConfirmedGoneOrReplaced must be dropped without enqueuing or dispatching.
    runtime.push_pending_topmost_clear(PendingTopmostClear {
        slot_id: "s-gone".into(),
        identity: test_identity(9811, 5811),
        identity_epoch: 1,
    });
    // 2. QueryFailure must enqueue for deferred verification without immediate dispatch.
    runtime.push_pending_topmost_clear(PendingTopmostClear {
        slot_id: "s-defer".into(),
        identity: test_identity(9812, 5812),
        identity_epoch: 2,
    });
    // 3. Match must enqueue MoveKind::ClearTopmost and return it for immediate async dispatch.
    runtime.push_pending_topmost_clear(PendingTopmostClear {
        slot_id: "s-ok".into(),
        identity: test_identity(9813, 5813),
        identity_epoch: 3,
    });

    let dispatched = flush_pending_topmost_clears(
        &mut runtime,
        |id| match id.hwnd {
            9811 => IdentityVerification::ConfirmedGoneOrReplaced,
            9812 => IdentityVerification::QueryFailure,
            9813 => IdentityVerification::Match,
            _ => unreachable!(),
        },
        t0,
    );
    assert_eq!(dispatched.len(), 1);
    assert_eq!(dispatched[0].hwnd, 9813);
    assert_eq!(dispatched[0].kind, MoveKind::ClearTopmost);
    assert_eq!(dispatched[0].expected_topmost, Some(false));
    assert!(
        runtime.queue.active(9811).is_none(),
        "recycled/gone HWND must never be enqueued for HWND_NOTOPMOST"
    );
    assert!(
        runtime.queue.active(9812).is_some(),
        "QueryFailure HWND must stay queued for deferred verification"
    );
    assert!(runtime.queue.active(9813).is_some());

    // Settle 9813 via 2 consecutive stable is_topmost=false observations (ignoring geometry).
    // Meanwhile, 9812 (deferred on QueryFailure) still has is_topmost=true and must dispatch
    // ClearTopmost via RetryMove on its first verified tick.
    let t1 = t0 + Duration::from_millis(60);
    let step1 = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t1,
        |h| {
            Some(ObservedWindowState::new(
                Rect {
                    x: 420,
                    y: 220,
                    w: 640,
                    h: 480,
                },
                false,
                false,
                h == 9812, // 9812 still topmost; 9813 cleared
            ))
        },
        |_| IdentityVerification::Match,
    );
    assert!(
        runtime.queue.active(9813).is_some(),
        "single observation must not settle ClearTopmost yet"
    );
    assert!(
        step1
            .actions
            .iter()
            .any(|a| matches!(a, DockDispatchAction::RetryMove { hwnd: 9812, .. })),
        "deferred QueryFailure HWND must dispatch ClearTopmost on verified retry"
    );

    let t2 = t1 + Duration::from_millis(60);
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t2,
        |_| {
            Some(ObservedWindowState::new(
                Rect {
                    x: 420,
                    y: 220,
                    w: 640,
                    h: 480,
                },
                false,
                false,
                false, // both 9812 and 9813 now non-topmost
            ))
        },
        |_| IdentityVerification::Match,
    );
    assert!(
        runtime.queue.active(9813).is_none(),
        "two consecutive is_topmost=false reads must settle ClearTopmost"
    );
    assert!(
        runtime.queue.active(9812).is_some(),
        "9812 has only 1 non-topmost read so far and must require 2 stable reads"
    );

    let t3 = t2 + Duration::from_millis(60);
    let _ = step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t3,
        |_| {
            Some(ObservedWindowState::new(
                Rect {
                    x: 420,
                    y: 220,
                    w: 640,
                    h: 480,
                },
                false,
                false,
                false,
            ))
        },
        |_| IdentityVerification::Match,
    );
    assert!(
        runtime.queue.active(9812).is_none(),
        "9812 must settle cleanly after 2 consecutive is_topmost=false reads"
    );
}

#[test]
fn m3a_full_audit_p1_ambiguous_makeroom_anchor_restores_after_last_companion_released() {
    use crate::api::dock::group_tx::reconcile_relative_groups_for_config;
    use crate::api::dock::RelativeBinding;
    use crate::core::config::{
        AppAnchorConfig, AppAnchorMode, DockAnchorRef, DockAnchorTargetSpec, DockConfig,
        DockLength, DockPlacement, DockSlotConfig, DockTargetSpec, EdgeAlignment, EdgeRelation,
        EdgeSpan, RelativeDestination, RelativeGeometry,
    };
    use crate::core::dock::{DockOwnerKey, DockSide, MonitorInfo};

    let t0 = Instant::now();
    let mut cfg = DockConfig {
        enabled: true,
        ..DockConfig::default()
    };
    cfg.app_anchors.push(AppAnchorConfig {
        id: "anchor-ambig".into(),
        name: "IDE".into(),
        mode: AppAnchorMode::MakeRoom,
        matcher: DockAnchorTargetSpec {
            exe_path: r"C:\Apps\ide.exe".into(),
            ..DockAnchorTargetSpec::default()
        },
        ..AppAnchorConfig::default()
    });
    cfg.slots.push(DockSlotConfig {
        id: "comp-1".into(),
        enabled: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "anchor-ambig".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Inside,
                thickness: DockLength::Px(320),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Start,
                along_offset: Default::default(),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::default(),
            on_anchor_maximize: Default::default(),
            hide_with_target: Default::default(),
            min_width_px: 120,
            min_height_px: 120,
        },
        target: DockTargetSpec {
            exe_path: r"C:\Apps\notes.exe".into(),
            ..DockTargetSpec::default()
        },
        ..DockSlotConfig::default()
    });

    let mut runtime = DockRuntime::default();
    let mut ownership = DockOwnershipRegistry::new();
    let anchor_hwnd = 9821;
    let anchor_id = test_identity(anchor_hwnd, 5821);
    let orig_envelope = Rect {
        x: 100,
        y: 100,
        w: 1200,
        h: 800,
    };

    runtime.relative_bindings.insert(
        "anchor-ambig".into(),
        RelativeBinding {
            hwnd: anchor_hwnd,
            identity: anchor_id.clone(),
            identity_epoch: 1,
            owner_key: DockOwnerKey::AnchorGroup("anchor-ambig".into()),
        },
    );
    runtime
        .make_room_accepted_envelopes
        .insert("anchor-ambig".into(), orig_envelope);
    runtime.capture_original_state_once(
        anchor_hwnd,
        1,
        OriginalWindowState::from_visible_rect(orig_envelope, false, false, false),
    );
    ownership
        .claim_tentative_owner(
            anchor_hwnd,
            DockOwnerKey::AnchorGroup("anchor-ambig".into()),
        )
        .expect("claim anchor");

    // Last companion is already released (not in relative_bindings), and anchor auto-matching
    // returns None (e.g. became ambiguous due to a second IDE window opening).
    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        monitor_rect: RAW_1080P,
        work_area: RAW_1080P,
        is_primary: true,
    }];
    let moves = reconcile_relative_groups_for_config(
        &mut runtime,
        &mut ownership,
        &cfg,
        0,
        &monitors,
        Some(RAW_1080P),
        |_anchor| None,
        |_slot| None,
        |id| {
            if id.hwnd == anchor_hwnd {
                IdentityVerification::Match
            } else {
                IdentityVerification::ConfirmedGoneOrReplaced
            }
        },
        t0,
    );

    assert_eq!(
        moves.len(),
        1,
        "bound MakeRoom anchor must still enqueue restore when auto-matching is ambiguous"
    );
    assert_eq!(moves[0].hwnd, anchor_hwnd);
    assert_eq!(moves[0].desired_visible, orig_envelope);

    // Settle the restore move via 2 stable observations and verify relative_bindings cleanup.
    let t1 = t0 + Duration::from_millis(60);
    let _ = crate::api::dock::coordinator::step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t1,
        |_| Some(ObservedWindowState::new(orig_envelope, false, false, false)),
        |_| IdentityVerification::Match,
    );
    let t2 = t1 + Duration::from_millis(60);
    let _ = crate::api::dock::coordinator::step_verifications(
        &mut runtime,
        &mut ownership,
        RAW_1080P,
        t2,
        |_| Some(ObservedWindowState::new(orig_envelope, false, false, false)),
        |_| IdentityVerification::Match,
    );
    assert!(
        !runtime.relative_bindings.contains_key("anchor-ambig"),
        "restored MakeRoom anchor must be detached from relative_bindings once restore settles"
    );
}

#[test]
fn m3a_full_audit_p2_pending_apply_slot_dto_preserves_ambiguous_and_relayout_in_flight() {
    use crate::api::dock::group_tx::{
        reconcile_relative_groups_for_config, PreTxWindowState, ResolvedRelativeWindow,
    };
    use crate::api::dock::PendingApplySlot;
    use crate::api::dto::DockSlotStatusDto;
    use crate::api::state::Inner;
    use crate::core::config::{
        default_config, DockAnchorRef, DockLength, DockPlacement, DockSlotConfig, DockTargetSpec,
        EdgeAlignment, EdgeRelation, EdgeSpan, MonitorSelector, RelativeDestination,
        RelativeGeometry,
    };
    use crate::core::dock::{DockSide, MonitorInfo};

    let cfg = default_config();
    let mut inner = Inner::new(cfg);
    let epoch = 3;
    inner.dock_runtime.apply_epoch = epoch;

    let s_ambig = DockSlotConfig {
        id: "pending-ambig".into(),
        enabled: true,
        target: DockTargetSpec {
            exe_path: r"C:\Apps\a.exe".into(),
            ..DockTargetSpec::default()
        },
        ..DockSlotConfig::default()
    };
    let s_tx = DockSlotConfig {
        id: "pending-tx".into(),
        enabled: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::Monitor {
                selector: MonitorSelector::Primary,
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Inside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Start,
                along_offset: Default::default(),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::default(),
            on_anchor_maximize: Default::default(),
            hide_with_target: Default::default(),
            min_width_px: 120,
            min_height_px: 120,
        },
        target: DockTargetSpec {
            exe_path: r"C:\Apps\b.exe".into(),
            ..DockTargetSpec::default()
        },
        ..DockSlotConfig::default()
    };
    inner.draft.dock.enabled = true;
    inner.draft.dock.slots.push(s_ambig.clone());
    inner.draft.dock.slots.push(s_tx.clone());

    // Neither slot is in applied_dock_slots yet (still pending Apply at cur_epoch).
    inner.dock_runtime.pending_apply_slots.insert(
        "pending-ambig".into(),
        PendingApplySlot {
            apply_epoch: epoch,
            originating_tx_id: 0,
            config: s_ambig,
        },
    );
    inner.dock_runtime.pending_apply_slots.insert(
        "pending-tx".into(),
        PendingApplySlot {
            apply_epoch: epoch,
            originating_tx_id: 0,
            config: s_tx,
        },
    );

    let mut ambig_rt = ManagedSlotRuntime::new("pending-ambig", DockSide::Right, false);
    ambig_rt.status = DockSlotStatus::Ambiguous;
    inner
        .dock_runtime
        .slots
        .insert("pending-ambig".into(), ambig_rt);

    // Start a real in-flight group transaction for pending-tx via production reconciliation.
    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        monitor_rect: RAW_1080P,
        work_area: RAW_1080P,
        is_primary: true,
    }];
    let dock_cfg = inner.draft.dock.clone();
    let moves = reconcile_relative_groups_for_config(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        &dock_cfg,
        epoch,
        &monitors,
        Some(RAW_1080P),
        |_| None,
        |slot| {
            if slot.id == "pending-tx" {
                Some(ResolvedRelativeWindow {
                    identity: test_identity(9831, 5831),
                    identity_epoch: 0,
                    current_rect: Rect {
                        x: 100,
                        y: 100,
                        w: 500,
                        h: 500,
                    },
                    pre_tx_state: PreTxWindowState::default(),
                    original_state: None,
                    origin_monitor: Some(r"\\.\DISPLAY1".into()),
                })
            } else {
                None
            }
        },
        |_| IdentityVerification::Match,
        Instant::now(),
    );
    assert_eq!(moves.len(), 1);

    let dto = inner.dock_state_dto_with_notifier(None);
    let ambig_dto = dto
        .slots
        .iter()
        .find(|s| s.slot_id == "pending-ambig")
        .expect("pending-ambig dto");
    let tx_dto = dto
        .slots
        .iter()
        .find(|s| s.slot_id == "pending-tx")
        .expect("pending-tx dto");

    assert_eq!(
        ambig_dto.status,
        DockSlotStatusDto::Ambiguous,
        "pending Apply slot in Ambiguous state must not collapse to Disabled"
    );
    assert_eq!(
        tx_dto.status,
        DockSlotStatusDto::RelayoutInFlight,
        "pending Apply slot in active group transaction must report RelayoutInFlight, not Disabled"
    );
}

#[test]
fn dock_anchor_create_does_not_reuse_applied_or_pending_anchor_ids() {
    use crate::api::commands::{handle, CommandContext};
    use crate::api::dock::{PendingApplyAnchor, PendingApplyAnchorRemoval};
    use crate::core::config::AppAnchorConfig;
    use crate::core::contracts::commands::CommandPayload;
    use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
    use crate::platform::system::HotkeyFailures;
    use std::sync::{Arc, OnceLock};

    let cfg = crate::core::config::default_config();
    let mut inner = crate::api::state::Inner::new(cfg);
    let queue = Arc::new(NativeQueue::new());
    let hwnd_lock = Arc::new(OnceLock::new());
    let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        hwnd_lock,
        tokio::sync::watch::Sender::new(false),
    );
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    // 1. Create anchor-1 in Draft, apply it into applied_dock_anchors, then delete from Draft.
    let res = handle(
        CommandPayload::DockAnchorCreate {
            anchor: Box::new(AppAnchorConfig {
                id: String::new(),
                name: "Applied Anchor".into(),
                ..AppAnchorConfig::default()
            }),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("create anchor-1");
    let first_id = res["anchor"]["id"].as_str().expect("first id").to_string();
    assert_eq!(first_id, "anchor-1");

    let applied_cfg = inner.draft.dock.app_anchors[0].clone();
    inner
        .dock_runtime
        .applied_dock_anchors
        .insert(first_id.clone(), applied_cfg);
    inner.draft.dock.app_anchors.clear();

    // Auto-generated ID must skip applied anchor-1.
    let res2 = handle(
        CommandPayload::DockAnchorCreate {
            anchor: Box::new(AppAnchorConfig {
                id: String::new(),
                name: "Second Anchor".into(),
                ..AppAnchorConfig::default()
            }),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("create second anchor");
    assert_eq!(res2["anchor"]["id"].as_str(), Some("anchor-2"));

    // Caller-supplied ID colliding with applied anchor-1 must be rejected.
    let err = handle(
        CommandPayload::DockAnchorCreate {
            anchor: Box::new(AppAnchorConfig {
                id: "anchor-1".into(),
                name: "Colliding Applied".into(),
                ..AppAnchorConfig::default()
            }),
        },
        &mut inner,
        &mut ctx,
    )
    .expect_err("must reject caller-supplied ID still present in applied_dock_anchors");
    let err_str = format!("{err:?}");
    assert!(
        err_str.contains("already exists"),
        "unexpected error: {err_str}"
    );

    // 2. Pending apply and pending removal IDs must also be protected from both auto and explicit reuse.
    inner.dock_runtime.pending_apply_anchors.insert(
        "anchor-3".into(),
        PendingApplyAnchor {
            apply_epoch: 1,
            originating_tx_id: 1,
            config: AppAnchorConfig {
                id: "anchor-3".into(),
                ..AppAnchorConfig::default()
            },
        },
    );
    inner.dock_runtime.pending_apply_anchor_removals.insert(
        "anchor-4".into(),
        PendingApplyAnchorRemoval {
            apply_epoch: 1,
            originating_tx_id: 1,
        },
    );

    let res3 = handle(
        CommandPayload::DockAnchorCreate {
            anchor: Box::new(AppAnchorConfig {
                id: String::new(),
                name: "After Pending".into(),
                ..AppAnchorConfig::default()
            }),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("create after pending");
    assert_eq!(res3["anchor"]["id"].as_str(), Some("anchor-5"));

    for blocked in ["anchor-3", "anchor-4"] {
        let err = handle(
            CommandPayload::DockAnchorCreate {
                anchor: Box::new(AppAnchorConfig {
                    id: blocked.into(),
                    name: "Blocked".into(),
                    ..AppAnchorConfig::default()
                }),
            },
            &mut inner,
            &mut ctx,
        )
        .expect_err("must reject pending anchor id");
        assert!(format!("{err:?}").contains("already exists"));
    }
}

#[test]
fn m3b_round3_cross_kind_slot_anchor_id_collision_rejected() {
    use crate::api::commands::{handle, CommandContext};
    use crate::api::state::Inner;
    use crate::core::config::{AppAnchorConfig, DockConfig, DockSlotConfig};
    use crate::core::contracts::commands::CommandPayload;
    use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
    use crate::platform::system::HotkeyFailures;
    use std::collections::BTreeMap;
    use std::sync::{Arc, OnceLock};

    // 1. validate_strict rejects cross-kind anchor/slot ID collision.
    let bad_dock = DockConfig {
        slots: vec![DockSlotConfig {
            id: "shared-id".into(),
            ..DockSlotConfig::default()
        }],
        app_anchors: vec![AppAnchorConfig {
            id: "shared-id".into(),
            ..AppAnchorConfig::default()
        }],
        ..DockConfig::default()
    };
    let err = bad_dock
        .validate_strict()
        .expect_err("validate_strict must reject slot/anchor ID collision");
    assert!(err.message.contains("collides with an app anchor id"));

    // 2. validate() deduplicates an anchor whose ID collides with a slot ID.
    let mut norm_dock = bad_dock.clone();
    norm_dock.validate();
    assert_ne!(norm_dock.slots[0].id, norm_dock.app_anchors[0].id);

    // 3. Runtime command paths reject cross-kind collisions in both directions
    // and auto-generated IDs skip colliding IDs from the other kind.
    let mut inner = Inner::new(crate::core::config::default_config());
    let queue = Arc::new(NativeQueue::new());
    let hwnd_lock = Arc::new(OnceLock::new());
    let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
    let shutdown = ShutdownHandle::new(
        queue,
        SharedEvent::new_test(),
        hwnd_lock,
        tokio::sync::watch::Sender::new(false),
    );
    let mut running_cache = None;
    let mut ctx = CommandContext {
        notifier,
        shutdown,
        running_cache: &mut running_cache,
        hotkey_failures: HotkeyFailures::default(),
    };

    // Create a slot with ID "anchor-1".
    handle(
        CommandPayload::DockSlotCreate {
            slot: Box::new(DockSlotConfig {
                id: "anchor-1".into(),
                ..DockSlotConfig::default()
            }),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("create slot anchor-1");

    // Explicit anchor creation with "anchor-1" must be rejected.
    let anchor_err = handle(
        CommandPayload::DockAnchorCreate {
            anchor: Box::new(AppAnchorConfig {
                id: "anchor-1".into(),
                ..AppAnchorConfig::default()
            }),
        },
        &mut inner,
        &mut ctx,
    )
    .expect_err("must reject anchor colliding with slot id");
    assert!(format!("{anchor_err:?}").contains("already exists"));

    // Auto-generated anchor ID must skip "anchor-1" and pick "anchor-2".
    let auto_anchor = handle(
        CommandPayload::DockAnchorCreate {
            anchor: Box::new(AppAnchorConfig {
                id: String::new(),
                ..AppAnchorConfig::default()
            }),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("auto anchor create");
    assert_eq!(auto_anchor["anchor"]["id"].as_str(), Some("anchor-2"));

    // Create an anchor with ID "slot-1" and verify slot creation rejects & skips it.
    handle(
        CommandPayload::DockAnchorCreate {
            anchor: Box::new(AppAnchorConfig {
                id: "slot-1".into(),
                ..AppAnchorConfig::default()
            }),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("create anchor slot-1");

    let slot_err = handle(
        CommandPayload::DockSlotCreate {
            slot: Box::new(DockSlotConfig {
                id: "slot-1".into(),
                ..DockSlotConfig::default()
            }),
        },
        &mut inner,
        &mut ctx,
    )
    .expect_err("must reject slot colliding with anchor id");
    assert!(format!("{slot_err:?}").contains("already exists"));

    let auto_slot = handle(
        CommandPayload::DockSlotCreate {
            slot: Box::new(DockSlotConfig {
                id: String::new(),
                ..DockSlotConfig::default()
            }),
        },
        &mut inner,
        &mut ctx,
    )
    .expect("auto slot create");
    assert_eq!(auto_slot["slot"]["id"].as_str(), Some("slot-2"));

    // Also verify applied anchor ID blocks DockSlotCreate even if removed from Draft.
    inner.dock_runtime.applied_dock_anchors = BTreeMap::from([(
        "applied-anchor".to_string(),
        AppAnchorConfig {
            id: "applied-anchor".into(),
            ..AppAnchorConfig::default()
        },
    )]);
    let applied_slot_err = handle(
        CommandPayload::DockSlotCreate {
            slot: Box::new(DockSlotConfig {
                id: "applied-anchor".into(),
                ..DockSlotConfig::default()
            }),
        },
        &mut inner,
        &mut ctx,
    )
    .expect_err("must reject slot colliding with applied anchor id");
    assert!(format!("{applied_slot_err:?}").contains("already exists"));

    // Pending-apply slot and pending-apply removal IDs must also block cross-kind creation.
    inner.dock_runtime.pending_apply_slots.insert(
        "pending-slot".into(),
        crate::api::dock::PendingApplySlot {
            apply_epoch: 1,
            originating_tx_id: 0,
            config: DockSlotConfig {
                id: "pending-slot".into(),
                ..DockSlotConfig::default()
            },
        },
    );
    inner.dock_runtime.pending_apply_removals.insert(
        "removing-slot".into(),
        crate::api::dock::PendingApplyRemoval {
            apply_epoch: 1,
            originating_tx_id: 0,
        },
    );
    let pending_anchor_err = handle(
        CommandPayload::DockAnchorCreate {
            anchor: Box::new(AppAnchorConfig {
                id: "pending-slot".into(),
                ..AppAnchorConfig::default()
            }),
        },
        &mut inner,
        &mut ctx,
    )
    .expect_err("must reject anchor colliding with pending_apply_slots id");
    assert!(format!("{pending_anchor_err:?}").contains("already exists"));

    let removing_anchor_err = handle(
        CommandPayload::DockAnchorCreate {
            anchor: Box::new(AppAnchorConfig {
                id: "removing-slot".into(),
                ..AppAnchorConfig::default()
            }),
        },
        &mut inner,
        &mut ctx,
    )
    .expect_err("must reject anchor colliding with pending_apply_removals id");
    assert!(format!("{removing_anchor_err:?}").contains("already exists"));
}

#[test]
fn wp3a_shutdown_skips_floating_rect_restore_for_web_panel_hwnd_and_restores_sibling() {
    use super::shutdown::{run_shutdown_dock_release_with, ShutdownRestoreOps};
    use crate::core::web_panel::WEB_PANEL_HOST_CLASS;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();

    let web_hwnd: isize = 88001;
    let app_hwnd: isize = 88002;
    let web_id = WindowIdentity {
        hwnd: web_hwnd,
        pid: 42001,
        process_creation_time: 1001,
        class_name: WEB_PANEL_HOST_CLASS.to_string(),
        exe_path_normalized: r"c:\apps\zoneflow\screenlayout.exe".to_string(),
    };
    let app_id = WindowIdentity {
        hwnd: app_hwnd,
        pid: 42002,
        process_creation_time: 1002,
        class_name: "Notepad".to_string(),
        exe_path_normalized: r"c:\windows\system32\notepad.exe".to_string(),
    };
    let web_orig_rect = Rect {
        x: 100,
        y: 100,
        w: 500,
        h: 500,
    };
    let app_orig_rect = Rect {
        x: 300,
        y: 120,
        w: 640,
        h: 480,
    };

    let e1 = runtime.next_identity_epoch();
    let mut web_slot = ManagedSlotRuntime::new("web_slot", DockSide::Left, true);
    web_slot.status = DockSlotStatus::Attached;
    web_slot.identity_epoch = e1;
    web_slot.attached_identity = Some(web_id);
    runtime.slots.insert("web_slot".into(), web_slot);
    runtime.capture_original_state_once(
        web_hwnd,
        e1,
        OriginalWindowState::from_visible_rect(web_orig_rect, false, false, false),
    );
    ownership
        .claim_tentative(web_hwnd, "web_slot", false)
        .unwrap();

    let e2 = runtime.next_identity_epoch();
    let mut app_slot = ManagedSlotRuntime::new("app_slot", DockSide::Right, true);
    app_slot.status = DockSlotStatus::Attached;
    app_slot.identity_epoch = e2;
    app_slot.attached_identity = Some(app_id);
    runtime.slots.insert("app_slot".into(), app_slot);
    runtime.capture_original_state_once(
        app_hwnd,
        e2,
        OriginalWindowState::from_visible_rect(app_orig_rect, false, false, false),
    );
    ownership
        .claim_tentative(app_hwnd, "app_slot", false)
        .unwrap();

    struct TrackingOps {
        now: Instant,
        dispatched: Vec<isize>,
        app_orig: Rect,
    }
    impl ShutdownRestoreOps for TrackingOps {
        fn now(&self) -> Instant {
            self.now
        }
        fn sleep(&mut self, dur: Duration) {
            self.now += dur;
        }
        fn observe(&self, hwnd: isize) -> Option<ObservedWindowState> {
            let rect = if self.dispatched.contains(&hwnd) {
                self.app_orig
            } else {
                Rect {
                    x: 1520,
                    y: 0,
                    w: 400,
                    h: 1040,
                }
            };
            Some(ObservedWindowState::new(rect, false, false, false))
        }
        fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
            IdentityVerification::Match
        }
        fn dispatch_restore(
            &mut self,
            hwnd: isize,
            _original: Option<&OriginalWindowState>,
            _target: Rect,
        ) {
            self.dispatched.push(hwnd);
        }
    }

    let mut ops = TrackingOps {
        now: t0,
        dispatched: Vec::new(),
        app_orig: app_orig_rect,
    };
    let summary = run_shutdown_dock_release_with(&mut runtime, &mut ownership, RAW_1080P, &mut ops);

    assert_eq!(
        ops.dispatched,
        vec![app_hwnd],
        "ZoneFlow-owned Web panel HWND must skip floating-rect restore on shutdown while sibling desktop app restores"
    );
    assert!(
        !ownership.is_dock_protected(web_hwnd),
        "Web panel dock ownership must be released cleanly on shutdown"
    );
    assert!(
        !ownership.is_dock_protected(app_hwnd),
        "Restored desktop app dock ownership must be released cleanly on shutdown"
    );
    assert_eq!(summary.restored, 1);
    assert_eq!(summary.skipped, 1);
}
