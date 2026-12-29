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
