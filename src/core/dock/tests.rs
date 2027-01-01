use super::*;
use crate::core::engine_core::Rect;
use std::time::{Duration, Instant};

#[test]
fn effective_work_area_no_reservations_is_identity() {
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    assert_eq!(effective_work_area(raw, &[]), raw);
}

#[test]
fn effective_work_area_subtracts_all_four_edges() {
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    let eff = effective_work_area(
        raw,
        &[
            DockReservation {
                side: DockSide::Left,
                extent_px: 300,
            },
            DockReservation {
                side: DockSide::Right,
                extent_px: 400,
            },
            DockReservation {
                side: DockSide::Top,
                extent_px: 100,
            },
            DockReservation {
                side: DockSide::Bottom,
                extent_px: 140,
            },
        ],
    );
    assert_eq!(
        eff,
        Rect {
            x: 300,
            y: 100,
            w: 1220,
            h: 800,
        }
    );
}

#[test]
fn effective_work_area_enforces_minimum_floor() {
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 600,
    };
    let eff = effective_work_area(
        raw,
        &[
            DockReservation {
                side: DockSide::Left,
                extent_px: 700,
            },
            DockReservation {
                side: DockSide::Right,
                extent_px: 400,
            },
            DockReservation {
                side: DockSide::Bottom,
                extent_px: 500,
            },
        ],
    );
    assert_eq!(eff.w, MIN_EFFECTIVE_W);
    assert_eq!(eff.h, MIN_EFFECTIVE_H);
    assert_eq!(eff.x, 520);
    assert_eq!(eff.y, 0);
}

#[test]
fn ownership_registry_protects_docked_and_managed_targets() {
    let mut reg = DockOwnershipRegistry::new();
    assert!(reg.claim_tentative(100, "slot_a", false).is_ok());
    assert!(reg.claim_tentative(200, "slot_a", true).is_ok());

    // Tentative claims already protect both windows from tiling.
    assert!(reg.is_dock_protected(100));
    assert!(reg.is_dock_protected(200));
    let protected = reg.protected_hwnds();
    assert!(protected.contains(&100));
    assert!(protected.contains(&200));

    // Second slot cannot steal either window.
    assert_eq!(
        reg.claim_tentative(100, "slot_b", false),
        Err("slot_a".to_string())
    );
    assert_eq!(
        reg.claim_tentative(200, "slot_b", false),
        Err("slot_a".to_string())
    );

    // Same slot cannot replace role (Docked <-> ManagedTarget) on the same HWND.
    assert_eq!(
        reg.claim_tentative(100, "slot_a", true),
        Err("slot_a:role_conflict".to_string())
    );
    assert_eq!(
        reg.claim_tentative(200, "slot_a", false),
        Err("slot_a:role_conflict".to_string())
    );
    // Dirty flag tracks protected set changes.
    assert!(reg.is_dirty());
    reg.mark_synced();
    assert!(!reg.is_dirty());

    reg.commit_slot("slot_a");
    assert_eq!(
        reg.owner(100),
        WindowOwner::Docked {
            slot_id: "slot_a".to_string(),
            tentative: false,
        }
    );
    // Typed separation: committing Slot("slot_a") does NOT commit AnchorGroup("slot_a").
    assert_eq!(
        reg.owner(200),
        WindowOwner::ManagedTarget {
            anchor_id: "slot_a".to_string(),
            tentative: true,
        }
    );
    reg.commit_anchor("slot_a");
    assert_eq!(
        reg.owner(200),
        WindowOwner::ManagedTarget {
            anchor_id: "slot_a".to_string(),
            tentative: false,
        }
    );

    reg.release_slot("slot_a");
    assert!(!reg.is_dock_protected(100));
    assert!(reg.is_dock_protected(200));
    reg.release_anchor("slot_a");
    assert!(reg.is_empty());
    assert!(reg.is_dirty());
    assert!(!reg.is_dock_protected(100));
    assert!(!reg.is_dock_protected(200));
}

#[test]
fn validate_dock_reservation_rejects_oversized_and_overlapping_geometry() {
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 600,
    };
    // Oversized reservation (would leave w = 300 < MIN_EFFECTIVE_W = 480) must be rejected,
    // never silently clamped.
    let oversized_candidate_rect = Rect {
        x: 0,
        y: 0,
        w: 700,
        h: 600,
    };
    assert_eq!(
        validate_dock_reservation(
            raw,
            &[],
            DockReservation {
                side: DockSide::Left,
                extent_px: 700,
            },
            oversized_candidate_rect,
        ),
        Err(DockReservationError::ExceedsTilingFloor {
            side: DockSide::Left,
            requested_px: 700,
            max_available_px: 520,
        })
    );

    // Reservation fits, but actual landed dock window is wider than reserved (min-width app)
    // and overlaps the resulting effective work area -> rejected.
    let oversized_actual = Rect {
        x: 0,
        y: 0,
        w: 500,
        h: 600,
    };
    let expected_eff = Rect {
        x: 400,
        y: 0,
        w: 600,
        h: 600,
    };
    assert_eq!(
        validate_dock_reservation(
            raw,
            &[],
            DockReservation {
                side: DockSide::Left,
                extent_px: 400,
            },
            oversized_actual,
        ),
        Err(DockReservationError::OverlapsEffectiveWorkArea {
            dock_rect: oversized_actual,
            effective_work_area: expected_eff,
        })
    );

    // Degenerate/zero-sized actual dock rect must be rejected rather than
    // silently passing `rects_overlap` as false.
    let empty_actual = Rect {
        x: 0,
        y: 0,
        w: 0,
        h: 600,
    };
    assert_eq!(
        validate_dock_reservation(
            raw,
            &[],
            DockReservation {
                side: DockSide::Left,
                extent_px: 400,
            },
            empty_actual,
        ),
        Err(DockReservationError::InvalidDockRect {
            dock_rect: empty_actual,
        })
    );

    // Off-screen actual dock rect (disjoint from effective_work_area, but
    // outside the intended monitor edge strip) must be rejected.
    let offscreen_actual = Rect {
        x: -500,
        y: 0,
        w: 400,
        h: 600,
    };
    let expected_left_strip = Rect {
        x: 0,
        y: 0,
        w: 400,
        h: 600,
    };
    assert_eq!(
        validate_dock_reservation(
            raw,
            &[],
            DockReservation {
                side: DockSide::Left,
                extent_px: 400,
            },
            offscreen_actual,
        ),
        Err(DockReservationError::OutsideReservedStrip {
            dock_rect: offscreen_actual,
            reserved_strip: expected_left_strip,
        })
    );

    // Wrong-edge actual dock rect sitting inside an existing Right strip
    // while claiming a Left reservation (disjoint from `next`, but wrong edge)
    // must be rejected as OutsideReservedStrip.
    let existing_right = [DockReservation {
        side: DockSide::Right,
        extent_px: 200,
    }];
    let wrong_edge_actual = Rect {
        x: 800,
        y: 0,
        w: 200,
        h: 600,
    };
    assert_eq!(
        validate_dock_reservation(
            raw,
            &existing_right,
            DockReservation {
                side: DockSide::Left,
                extent_px: 200,
            },
            wrong_edge_actual,
        ),
        Err(DockReservationError::OutsideReservedStrip {
            dock_rect: wrong_edge_actual,
            reserved_strip: Rect {
                x: 0,
                y: 0,
                w: 200,
                h: 600,
            },
        })
    );

    // Clean dock geometry within the intended left strip succeeds and returns
    // the new effective work area.
    let clean_actual = Rect {
        x: 0,
        y: 0,
        w: 400,
        h: 600,
    };
    assert_eq!(
        validate_dock_reservation(
            raw,
            &[],
            DockReservation {
                side: DockSide::Left,
                extent_px: 400,
            },
            clean_actual,
        ),
        Ok(expected_eff)
    );
}

#[test]
fn pending_move_verifies_on_two_stable_reads() {
    let t0 = Instant::now();
    let origin = Rect {
        x: 100,
        y: 100,
        w: 600,
        h: 400,
    };
    let desired = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };
    let mut pm = PendingMove::new(1, 42, origin, desired, desired, t0, 3);
    let interval = Duration::from_millis(30);

    let desired_obs = ObservedWindowState::rect_only(desired);
    // Before settle interval -> Wait
    assert_eq!(
        pm.evaluate_verify(1, t0 + Duration::from_millis(10), desired_obs, interval),
        PendingMoveOutcome::Wait
    );
    // Stale tx_id -> Stale
    assert_eq!(
        pm.evaluate_verify(2, t0 + Duration::from_millis(40), desired_obs, interval),
        PendingMoveOutcome::Stale
    );
    // First exact read -> Wait (requires second confirmation)
    assert_eq!(
        pm.evaluate_verify(1, t0 + Duration::from_millis(35), desired_obs, interval),
        PendingMoveOutcome::Wait
    );
    // Second exact read -> Verified
    assert_eq!(
        pm.evaluate_verify(1, t0 + Duration::from_millis(70), desired_obs, interval),
        PendingMoveOutcome::Verified
    );
}

#[test]
fn pending_move_never_verifies_at_or_after_deadline() {
    let t0 = Instant::now();
    let origin = Rect {
        x: 100,
        y: 100,
        w: 600,
        h: 400,
    };
    let desired = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };
    let mut pm = PendingMove::new(1, 42, origin, desired, desired, t0, 3);
    let interval = Duration::from_millis(30);
    let desired_obs = ObservedWindowState::rect_only(desired);
    // First exact read before deadline succeeds as Wait.
    assert_eq!(
        pm.evaluate_verify(1, t0 + Duration::from_millis(35), desired_obs, interval),
        PendingMoveOutcome::Wait
    );
    // Exact read AT or AFTER deadline must return TimedOut, never Verified.
    assert_eq!(
        pm.evaluate_verify(1, pm.deadline, desired_obs, interval),
        PendingMoveOutcome::TimedOut { landed: desired }
    );
}

#[test]
fn pending_move_never_retries_while_placement_unapplied() {
    let t0 = Instant::now();
    let origin = Rect {
        x: 100,
        y: 100,
        w: 600,
        h: 400,
    };
    let desired = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };
    let mut pm = PendingMove::new(5, 77, origin, desired, desired, t0, 3);
    let interval = Duration::from_millis(30);
    let origin_obs = ObservedWindowState::rect_only(origin);

    // Multiple consecutive reads at `origin` mean the target thread has not
    // yet processed the posted async move: must stay Wait (never Retry or ClampedByApp).
    for step in 1..=6 {
        let now = t0 + Duration::from_millis(step * 35);
        assert_eq!(
            pm.evaluate_verify(5, now, origin_obs, interval),
            PendingMoveOutcome::Wait
        );
        assert!(pm.is_pending_apply());
        assert_eq!(pm.attempt, 1);
    }

    // At deadline, an unapplied move resolves truthfully to TimedOut.
    assert_eq!(
        pm.evaluate_verify(5, pm.deadline, origin_obs, interval),
        PendingMoveOutcome::TimedOut { landed: origin }
    );
}

#[test]
fn pending_move_waits_for_expected_show_state_and_topmost_even_at_exact_rect() {
    let t0 = Instant::now();
    let rect = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };
    // Window is already at `rect`, but a pending unmaximize + topmost
    // mutation has not yet executed on the target thread.
    let mut pm = PendingMove::new(9, 88, rect, rect, rect, t0, 3).with_expected_state(
        Some(false),
        Some(false),
        Some(true),
    );
    let interval = Duration::from_millis(30);

    // Exact rect, but still zoomed and not topmost -> MUST Wait across
    // repeated verify ticks (never premature Verified).
    for step in 1..=4 {
        let now = t0 + Duration::from_millis(step * 35);
        assert_eq!(
            pm.evaluate_verify(
                9,
                now,
                ObservedWindowState::new(rect, true, false, false),
                interval,
            ),
            PendingMoveOutcome::Wait
        );
        assert_eq!(pm.stable_hits, 0);
    }

    // Unmaximized now, but topmost still pending -> still MUST Wait.
    assert_eq!(
        pm.evaluate_verify(
            9,
            t0 + Duration::from_millis(175),
            ObservedWindowState::new(rect, false, false, false),
            interval,
        ),
        PendingMoveOutcome::Wait
    );
    assert_eq!(pm.stable_hits, 0);

    // Once both show-state AND topmost match, require two stable hits -> Verified.
    let full_match = ObservedWindowState::new(rect, false, false, true);
    assert_eq!(
        pm.evaluate_verify(9, t0 + Duration::from_millis(210), full_match, interval),
        PendingMoveOutcome::Wait
    );
    assert_eq!(pm.stable_hits, 1);
    assert_eq!(
        pm.evaluate_verify(9, t0 + Duration::from_millis(245), full_match, interval),
        PendingMoveOutcome::Verified
    );

    // If expected state never arrives before deadline, resolves to TimedOut.
    let mut pm_timeout = PendingMove::new(10, 88, rect, rect, rect, t0, 3).with_expected_state(
        None,
        Some(false),
        Some(true),
    );
    assert_eq!(
        pm_timeout.evaluate_verify(
            10,
            t0 + Duration::from_millis(35),
            ObservedWindowState::new(rect, false, true, false),
            interval,
        ),
        PendingMoveOutcome::Wait
    );
    assert_eq!(
        pm_timeout.evaluate_verify(
            10,
            pm_timeout.deadline,
            ObservedWindowState::new(rect, false, true, false),
            interval,
        ),
        PendingMoveOutcome::TimedOut { landed: rect }
    );
}

#[test]
fn pending_move_waits_for_settle_before_retry_and_clamp() {
    let t0 = Instant::now();
    let origin = Rect {
        x: 100,
        y: 100,
        w: 600,
        h: 400,
    };
    let desired = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };
    let mid_rect = Rect {
        x: 1460,
        y: 0,
        w: 460,
        h: 1040,
    };
    let clamped_rect = Rect {
        x: 1420,
        y: 0,
        w: 500,
        h: 1040,
    };
    let clamped_rect2 = Rect {
        x: 1418,
        y: 0,
        w: 502,
        h: 1040,
    };
    let mut pm = PendingMove::new(7, 99, origin, desired, desired, t0, 2);
    let interval = Duration::from_millis(30);

    // Moving rect (still transitioning): must Wait, never retry prematurely.
    assert_eq!(
        pm.evaluate_verify(
            7,
            t0 + Duration::from_millis(35),
            ObservedWindowState::rect_only(mid_rect),
            interval
        ),
        PendingMoveOutcome::Wait
    );
    assert!(!pm.is_pending_apply());
    // Changed again to clamped_rect: first read at clamped_rect -> Wait.
    assert_eq!(
        pm.evaluate_verify(
            7,
            t0 + Duration::from_millis(70),
            ObservedWindowState::rect_only(clamped_rect),
            interval
        ),
        PendingMoveOutcome::Wait
    );
    // Second consecutive read at clamped_rect -> settled, issue Retry (attempt 1 -> 2).
    let r1 = pm.evaluate_verify(
        7,
        t0 + Duration::from_millis(105),
        ObservedWindowState::rect_only(clamped_rect),
        interval,
    );
    assert!(matches!(r1, PendingMoveOutcome::Retry { .. }));
    assert!(pm.is_pending_apply());

    // Attempt 2: while still at clamped_rect (origin of attempt 2), must Wait.
    assert_eq!(
        pm.evaluate_verify(
            7,
            t0 + Duration::from_millis(140),
            ObservedWindowState::rect_only(clamped_rect),
            interval
        ),
        PendingMoveOutcome::Wait
    );
    // Attempt 2: moves to clamped_rect2 -> first read Wait, second read ClampedByApp.
    assert_eq!(
        pm.evaluate_verify(
            7,
            t0 + Duration::from_millis(175),
            ObservedWindowState::rect_only(clamped_rect2),
            interval
        ),
        PendingMoveOutcome::Wait
    );
    let r2 = pm.evaluate_verify(
        7,
        t0 + Duration::from_millis(210),
        ObservedWindowState::rect_only(clamped_rect2),
        interval,
    );
    assert_eq!(
        r2,
        PendingMoveOutcome::ClampedByApp {
            landed: clamped_rect2
        }
    );
}

#[test]
fn pending_move_queue_serializes_and_coalesces_per_hwnd() {
    let t0 = Instant::now();
    let origin = Rect {
        x: 0,
        y: 0,
        w: 400,
        h: 400,
    };
    let r1 = Rect {
        x: 100,
        y: 0,
        w: 400,
        h: 800,
    };
    let r2 = Rect {
        x: 200,
        y: 0,
        w: 400,
        h: 800,
    };
    let r3 = Rect {
        x: 300,
        y: 0,
        w: 400,
        h: 800,
    };
    let mut q = PendingMoveQueue::new();

    // First move for hwnd 42 dispatches immediately.
    assert_eq!(
        q.enqueue(PendingMove::new(1, 42, origin, r1, r1, t0, 3))
            .map(|m| m.tx_id),
        Some(1)
    );
    assert!(q.is_in_flight(42));

    // Conflicting moves for hwnd 42 while active are queued and coalesced (latest wins).
    assert!(q
        .enqueue(PendingMove::new(2, 42, origin, r2, r2, t0, 3))
        .is_none());
    assert!(q
        .enqueue(PendingMove::new(3, 42, origin, r3, r3, t0, 3))
        .is_none());
    assert_eq!(q.active(42).map(|m| m.tx_id), Some(1));

    // Stale finish_active with wrong tx_id MUST be ignored (cannot remove active tx_id 1).
    let t_dispatch = t0 + Duration::from_millis(500);
    assert!(q
        .finish_active(42, 999, MoveCompletion::Settled, r1, t_dispatch)
        .is_none());
    assert_eq!(q.active(42).map(|m| m.tx_id), Some(1));

    // Settling active move (matching tx_id 1) promotes the latest coalesced move (tx_id 3,
    // skipping 2) and rebases its origin_visible and deadline to the dispatch time.
    let promoted = q
        .finish_active(42, 1, MoveCompletion::Settled, r1, t_dispatch)
        .expect("coalesced move should be promoted after settlement");
    assert_eq!(promoted.tx_id, 3);
    assert_eq!(promoted.desired_visible, r3);
    assert_eq!(
        promoted.phase,
        MoveAttemptPhase::PendingApply { origin_visible: r1 }
    );
    assert_eq!(
        promoted.deadline,
        t_dispatch + Duration::from_millis(DEFAULT_MOVE_DEADLINE_MS)
    );
    assert_eq!(q.active(42).map(|m| m.desired_visible), Some(r3));

    // Queue another move (tx_id 4) while tx_id 3 is active, then time out tx_id 3:
    // timeout MUST NOT promote tx_id 4 while the prior OS request may still be queued.
    assert!(q
        .enqueue(PendingMove::new(4, 42, r1, r2, r2, t_dispatch, 3))
        .is_none());
    let t_timeout = t_dispatch + Duration::from_millis(650);
    assert!(q
        .finish_active(42, 3, MoveCompletion::TimedOut, r1, t_timeout)
        .is_none());
    assert!(q.is_quarantined(42));
    assert_eq!(
        q.quarantine(42),
        Some(QuarantinedMove {
            tx_id: 3,
            desired_visible: r3,
            expected_zoomed: None,
            expected_iconic: None,
            expected_topmost: None,
            identity_epoch: 0,
            kind: MoveKind::AttachOrRelayout,
            degraded: true,
        })
    );
    assert!(q.is_in_flight(42));
    assert!(q.active(42).is_none());

    // New enqueues while quarantined coalesce in `queued` and are NEVER dispatched yet.
    assert!(q
        .enqueue(PendingMove::new(5, 42, r1, origin, origin, t_timeout, 3))
        .is_none());
    assert!(q.active(42).is_none());

    // Stale tx_id reconciliation and unsettled observations fail closed.
    let t_reconciled = t_timeout + Duration::from_millis(200);
    assert!(q
        .reconcile_quarantined(42, 1, true, r3, t_reconciled)
        .is_none());
    assert!(q
        .reconcile_quarantined(42, 3, false, r1, t_reconciled)
        .is_none());
    assert!(q.is_quarantined(42));

    // Matching tx_id with verified full observed state clears quarantine and
    // promotes the latest coalesced move (tx_id 5) with rebased origin + deadline.
    let after_reconcile = q
        .reconcile_quarantined(42, 3, true, r3, t_reconciled)
        .expect("latest coalesced move should promote once observed state reconciles");
    assert_eq!(after_reconcile.tx_id, 5);
    assert_eq!(after_reconcile.desired_visible, origin);
    assert_eq!(
        after_reconcile.phase,
        MoveAttemptPhase::PendingApply { origin_visible: r3 }
    );
    assert_eq!(
        after_reconcile.deadline,
        t_reconciled + Duration::from_millis(DEFAULT_MOVE_DEADLINE_MS)
    );
    assert!(!q.is_quarantined(42));

    // Repeated timeout on the promoted move (tx_id 5) quarantines under tx_id 5;
    // stale tx_id 3 cannot clear it, live identity preserves it, and identity
    // loss clears it cleanly.
    let t_timeout2 = t_reconciled + Duration::from_millis(650);
    assert!(q
        .finish_active(42, 5, MoveCompletion::TimedOut, r3, t_timeout2)
        .is_none());
    assert_eq!(q.quarantine(42).map(|m| m.tx_id), Some(5));
    assert!(q
        .reconcile_quarantined(42, 3, true, origin, t_timeout2)
        .is_none());
    assert!(!q.clear_if_identity_gone(42, 5, true));
    assert!(q.is_quarantined(42));
    // Stale tx_id cleanup MUST NOT clear quarantined tx_id 5 (even if identity_matches is false).
    assert!(!q.clear_if_identity_gone(42, 3, false));
    assert!(!q.clear_for_tx(42, 3));
    assert!(q.is_quarantined(42));
    // Matching tx_id with identity loss clears it cleanly.
    assert!(q.clear_if_identity_gone(42, 5, false));
    assert!(!q.is_quarantined(42));
    assert!(!q.is_in_flight(42));
}

#[test]
fn pending_move_queue_cleanup_never_clears_newer_transactions() {
    let t0 = Instant::now();
    let origin = Rect {
        x: 0,
        y: 0,
        w: 400,
        h: 400,
    };
    let r1 = Rect {
        x: 100,
        y: 0,
        w: 400,
        h: 800,
    };
    let r2 = Rect {
        x: 200,
        y: 0,
        w: 400,
        h: 800,
    };
    let mut q = PendingMoveQueue::new();

    // Active tx_id 10 + queued tx_id 11 on hwnd 77.
    assert!(q
        .enqueue(PendingMove::new(10, 77, origin, r1, r1, t0, 2))
        .is_some());
    assert!(q
        .enqueue(PendingMove::new(11, 77, origin, r2, r2, t0, 2))
        .is_none());

    // Stale cleanup for tx_id 9 cannot touch active tx_id 10 or queued tx_id 11.
    assert!(!q.clear_if_identity_gone(77, 9, false));
    assert!(!q.clear_for_tx(77, 9));
    assert_eq!(q.active(77).map(|m| m.tx_id), Some(10));

    // Cleanup scoped to tx_id 10 removes active tx_id 10 while preserving newer queued tx_id 11.
    assert!(q.clear_if_identity_gone(77, 10, false));
    assert!(q.active(77).is_none());
    assert!(!q.clear_for_tx(77, 10));
    // Scoped cleanup for tx_id 11 clears the remaining queued entry.
    assert!(q.clear_for_tx(77, 11));
    assert!(!q.is_in_flight(77));
}

#[test]
fn quarantine_preserves_full_expected_state_and_reconciles_only_on_full_match() {
    let t0 = Instant::now();
    let origin = Rect {
        x: 0,
        y: 0,
        w: 800,
        h: 600,
    };
    let target = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };
    let follow_up = Rect {
        x: 1420,
        y: 0,
        w: 500,
        h: 1040,
    };

    let mut q = PendingMoveQueue::new();
    let mv1 = PendingMove::new(1, 501, origin, target, target, t0, 2)
        .with_expected_state(Some(false), Some(false), Some(true))
        .with_layout_generation(3)
        .with_identity_epoch(7);
    assert!(q.enqueue(mv1).is_some());

    let mv2 = PendingMove::new(2, 501, target, follow_up, follow_up, t0, 2)
        .with_layout_generation(4)
        .with_identity_epoch(7);
    assert!(q.enqueue(mv2).is_none());

    // Timeout mv1 -> quarantine must retain full expected_zoomed/iconic/topmost + epoch.
    let t_timeout = t0 + Duration::from_millis(700);
    assert!(q
        .finish_active(501, 1, MoveCompletion::TimedOut, origin, t_timeout)
        .is_none());
    let quar = q.quarantine(501).expect("quarantined");
    assert_eq!(quar.tx_id, 1);
    assert_eq!(quar.desired_visible, target);
    assert_eq!(quar.expected_zoomed, Some(false));
    assert_eq!(quar.expected_iconic, Some(false));
    assert_eq!(quar.expected_topmost, Some(true));
    assert_eq!(quar.identity_epoch, 7);

    // Matching geometry with wrong topmost (false instead of true) MUST NOT clear quarantine.
    let t_rec = t_timeout + Duration::from_millis(100);
    let wrong_topmost = ObservedWindowState::new(target, false, false, false);
    assert!(q
        .reconcile_quarantined_observed(501, 1, wrong_topmost, t_rec)
        .is_none());
    assert!(q.is_quarantined(501));

    // Matching geometry with zoomed == true MUST NOT clear quarantine.
    let wrong_zoomed = ObservedWindowState::new(target, true, false, true);
    assert!(q
        .reconcile_quarantined_observed(501, 1, wrong_zoomed, t_rec)
        .is_none());
    assert!(q.is_quarantined(501));

    // Full state match clears quarantine and promotes queued mv2.
    let full_match = ObservedWindowState::new(target, false, false, true);
    let promoted = q
        .reconcile_quarantined_observed(501, 1, full_match, t_rec)
        .expect("mv2 promoted on full expected state match");
    assert_eq!(promoted.tx_id, 2);
    assert!(!q.is_quarantined(501));
}

#[test]
fn clear_if_identity_gone_scoped_never_clears_newer_attachment() {
    let t0 = Instant::now();
    let origin = Rect {
        x: 0,
        y: 0,
        w: 600,
        h: 600,
    };
    let r1 = Rect {
        x: 0,
        y: 0,
        w: 400,
        h: 1040,
    };
    let r2 = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };

    let mut q = PendingMoveQueue::new();
    // Active tx_id 10 at identity_epoch 1 + queued tx_id 11 at identity_epoch 2 (recycled HWND).
    assert!(q
        .enqueue(PendingMove::new(10, 88, origin, r1, r1, t0, 2).with_identity_epoch(1))
        .is_some());
    assert!(q
        .enqueue(PendingMove::new(11, 88, origin, r2, r2, t0, 2).with_identity_epoch(2))
        .is_none());

    // Identity-gone cleanup for epoch 1 clears only epoch 1 and preserves epoch 2.
    assert!(q.clear_if_identity_gone_scoped(88, 10, 1, false));
    assert!(q.active(88).is_none());
    assert_eq!(q.queued(88).map(|m| m.tx_id), Some(11)); // queued epoch 2 is still preserved

    // Repeated epoch 1 cleanup is a no-op; epoch 2 cleanup clears the remaining entry.
    assert!(!q.clear_if_identity_gone_scoped(88, 10, 1, false));
    assert!(q.clear_if_identity_gone_scoped(88, 11, 2, false));
    assert!(!q.has_any_pending());
}

#[test]
fn clear_all_queued_drops_queued_intents_without_touching_active_or_quarantined() {
    let t0 = Instant::now();
    let r1 = Rect {
        x: 0,
        y: 0,
        w: 400,
        h: 1040,
    };
    let r2 = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };

    let mut q = PendingMoveQueue::new();
    // HWND 1: active + queued
    assert!(q
        .enqueue(PendingMove::new(1, 1, r1, r2, r2, t0, 2))
        .is_some());
    assert!(q
        .enqueue(PendingMove::new(2, 1, r2, r1, r1, t0, 2))
        .is_none());
    // HWND 2: quarantined + queued
    assert!(q
        .enqueue(PendingMove::new(3, 2, r1, r2, r2, t0, 2))
        .is_some());
    assert!(q
        .enqueue(PendingMove::new(4, 2, r2, r1, r1, t0, 2))
        .is_none());
    assert!(q
        .finish_active(
            2,
            3,
            MoveCompletion::TimedOut,
            r1,
            t0 + Duration::from_secs(1)
        )
        .is_none());

    q.clear_all_queued();

    // Active tx 1 and quarantined tx 3 remain intact, but finishing them promotes nothing.
    assert_eq!(q.active(1).map(|m| m.tx_id), Some(1));
    assert!(q.is_quarantined(2));
    assert!(q
        .finish_active(
            1,
            1,
            MoveCompletion::Settled,
            r2,
            t0 + Duration::from_secs(1)
        )
        .is_none());
    assert!(q
        .reconcile_quarantined(2, 3, true, r2, t0 + Duration::from_secs(2))
        .is_none());
    assert!(!q.has_any_pending());
}

#[test]
fn combined_work_area_defers_tiling_instead_of_clamping_wide_left_to_right_swap() {
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    // Old committed Left 800px + new in-flight Right 800px leaves only 320px (< MIN_EFFECTIVE_W 480).
    let committed = [DockReservation {
        side: DockSide::Left,
        extent_px: 800,
    }];
    let in_flight = [DockReservation {
        side: DockSide::Right,
        extent_px: 800,
    }];

    // Each set is individually valid (1920 - 800 = 1120 >= 480).
    assert!(combined_work_area(raw, &committed, None, &[]).is_ok());
    assert!(combined_work_area(raw, &in_flight, None, &[]).is_ok());

    // Combined envelope MUST return Err(ExceedsTilingFloor) rather than clamping occupied space.
    assert!(matches!(
        combined_work_area(raw, &committed, Some(&in_flight), &[]),
        Err(DockReservationError::ExceedsTilingFloor {
            requested_px: 1600,
            max_available_px: 1440,
            ..
        })
    ));
}

#[test]
fn combined_work_area_preserves_quarantined_exclusions_across_generations() {
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    let quarantined = [QuarantinedExclusion {
        slot_id: "slot-q".into(),
        side: DockSide::Left,
        extent_px: 400,
    }];
    let gen1 = [DockReservation {
        side: DockSide::Right,
        extent_px: 400,
    }];
    let area_g1 = combined_work_area(raw, &gen1, None, &quarantined).expect("valid gen1");
    assert_eq!(
        area_g1,
        Rect {
            x: 400,
            y: 0,
            w: 1120,
            h: 1040,
        }
    );

    // Next layout generation replaces Right with Top 200px; quarantined Left 400px MUST remain excluded.
    let gen2 = [DockReservation {
        side: DockSide::Top,
        extent_px: 200,
    }];
    let area_g2 = combined_work_area(raw, &gen2, None, &quarantined).expect("valid gen2");
    assert_eq!(
        area_g2,
        Rect {
            x: 400,
            y: 200,
            w: 1520,
            h: 840,
        }
    );
}

#[test]
fn validate_dock_reservation_set_rejects_overlaps_and_accepts_four_edge_layout() {
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    let top_res = SlotDockReservation {
        slot_id: "top".into(),
        side: DockSide::Top,
        extent_px: 120,
        gap_px: 0,
    };
    let left_res = SlotDockReservation {
        slot_id: "left".into(),
        side: DockSide::Left,
        extent_px: 300,
        gap_px: 0,
    };
    // Cross-edge corner overlap: left_rect starts at y=0 instead of y=120.
    let top_rect = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 120,
    };
    let bad_left_rect = Rect {
        x: 0,
        y: 0,
        w: 300,
        h: 1040,
    };
    assert!(matches!(
        validate_dock_reservation_set(
            raw,
            &[
                (top_res.clone(), top_rect),
                (left_res.clone(), bad_left_rect)
            ],
            &[],
        ),
        Err(DockReservationError::OverlappingDocks { .. })
    ));

    // Properly corner-clamped left_rect starting at y=120 succeeds.
    let good_left_rect = Rect {
        x: 0,
        y: 120,
        w: 300,
        h: 920,
    };
    let area =
        validate_dock_reservation_set(raw, &[(top_res, top_rect), (left_res, good_left_rect)], &[])
            .expect("non-overlapping set valid");
    assert_eq!(
        area,
        Rect {
            x: 300,
            y: 120,
            w: 1620,
            h: 920,
        }
    );
}

#[test]
fn solve_dock_layout_places_four_edges_reserved_and_non_reserved_without_overlap() {
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    let reqs = vec![
        DockLayoutRequest {
            slot_id: "top-res".into(),
            side: DockSide::Top,
            requested_px: 100,
            min_px: 80,
            max_px: 300,
            gap_px: 4,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "bot-res".into(),
            side: DockSide::Bottom,
            requested_px: 100,
            min_px: 80,
            max_px: 300,
            gap_px: 4,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "left-res".into(),
            side: DockSide::Left,
            requested_px: 300,
            min_px: 200,
            max_px: 600,
            gap_px: 4,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "right-res".into(),
            side: DockSide::Right,
            requested_px: 320,
            min_px: 200,
            max_px: 600,
            gap_px: 4,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "top-overlay".into(),
            side: DockSide::Top,
            requested_px: 80,
            min_px: 60,
            max_px: 200,
            gap_px: 0,
            reserve_space: false,
            is_percent: false,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "left-overlay".into(),
            side: DockSide::Left,
            requested_px: 220,
            min_px: 150,
            max_px: 400,
            gap_px: 0,
            reserve_space: false,
            is_percent: false,
            allow_min_size_expand: false,
        },
    ];

    let sol = solve_dock_layout(raw, &reqs, &[]).expect("solve 4-edge + overlays");
    assert!(sol.detached_for_display_shrink.is_empty());
    assert_eq!(sol.placements.len(), 6);
    assert_eq!(sol.reservations.len(), 4);

    // Effective work area subtracts only reserved docks (plus their gaps).
    assert_eq!(
        sol.effective_work_area,
        Rect {
            x: 304,
            y: 104,
            w: 1920 - 304 - 324,
            h: 1040 - 104 - 104,
        }
    );

    // Zero dock-on-dock overlap across all 6 placed docks (reserved + non-reserved).
    for i in 0..sol.placements.len() {
        for j in (i + 1)..sol.placements.len() {
            assert!(
                !rects_overlap(sol.placements[i].rect, sol.placements[j].rect),
                "docks {} and {} overlapped: {:?} vs {:?}",
                sol.placements[i].slot_id,
                sol.placements[j].slot_id,
                sol.placements[i].rect,
                sol.placements[j].rect
            );
        }
    }
}

#[test]
fn solve_dock_layout_detaches_lowest_priority_on_display_shrink() {
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1280,
        h: 720,
    };
    // Budget for Left+Right = 1280 - 480 = 800px. Three docks with min_px=350 each (1050 > 800).
    let reqs = vec![
        DockLayoutRequest {
            slot_id: "p0".into(),
            side: DockSide::Left,
            requested_px: 400,
            min_px: 350,
            max_px: 600,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "p1".into(),
            side: DockSide::Right,
            requested_px: 400,
            min_px: 350,
            max_px: 600,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "p2-lowest".into(),
            side: DockSide::Left,
            requested_px: 400,
            min_px: 350,
            max_px: 600,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        },
    ];

    let sol = solve_dock_layout(raw, &reqs, &[]).expect("shrink layout");
    assert_eq!(
        sol.detached_for_display_shrink,
        vec!["p2-lowest".to_string()]
    );
    assert!(sol.effective_work_area.w >= MIN_EFFECTIVE_W);
    assert!(sol.effective_work_area.h >= MIN_EFFECTIVE_H);
}

#[test]
fn solve_dock_layout_non_reserved_overlays_never_crush_reserved_or_overlap_when_saturated() {
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    let reqs = vec![
        DockLayoutRequest {
            slot_id: "left-res".into(),
            side: DockSide::Left,
            requested_px: 300,
            min_px: 200,
            max_px: 600,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "ov-top-huge".into(),
            side: DockSide::Top,
            requested_px: 1040,
            min_px: 100,
            max_px: 1600,
            gap_px: 0,
            reserve_space: false,
            is_percent: false,
            allow_min_size_expand: false,
        },
        DockLayoutRequest {
            slot_id: "ov-bottom-saturated".into(),
            side: DockSide::Bottom,
            requested_px: 200,
            min_px: 100,
            max_px: 400,
            gap_px: 0,
            reserve_space: false,
            is_percent: false,
            allow_min_size_expand: false,
        },
    ];

    let sol = solve_dock_layout(raw, &reqs, &[]).expect("solve with saturated overlays");
    // Reserved Left dock keeps full monitor height (never crushed by non-reserved Top overlay).
    let left = sol
        .placements
        .iter()
        .find(|p| p.slot_id == "left-res")
        .expect("left-res placed");
    assert_eq!(left.rect.h, 1040);

    // Saturated Bottom overlay is omitted instead of forced to h=1 off-screen/overlapping.
    assert!(sol
        .placements
        .iter()
        .all(|p| p.slot_id != "ov-bottom-saturated"));

    // All placed docks stay strictly within `raw` and have zero pairwise overlap.
    for p in &sol.placements {
        assert!(rect_contained_in(p.rect, raw, 0));
    }
    for i in 0..sol.placements.len() {
        for j in (i + 1)..sol.placements.len() {
            assert!(!rects_overlap(
                sol.placements[i].rect,
                sol.placements[j].rect
            ));
        }
    }
}

#[test]
fn quarantined_exclusion_uses_actual_occupied_edge_depth_and_skips_floating() {
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    let right_strip = Rect {
        x: 1520,
        y: 0,
        w: 400,
        h: 1040,
    };

    // Floating window that never entered the right dock strip -> zero phantom exclusion.
    let floating = Rect {
        x: 200,
        y: 120,
        w: 600,
        h: 500,
    };
    assert_eq!(
        quarantined_exclusion_from_observed("s1", DockSide::Right, raw, floating, right_strip),
        None
    );

    // Inset window overlapping the right strip: width is 300, but left edge is at x=1500
    // so occupied depth from raw right edge (1920) is 420px (not bare thickness 300px).
    let inset = Rect {
        x: 1500,
        y: 0,
        w: 300,
        h: 1040,
    };
    let ex = quarantined_exclusion_from_observed("s1", DockSide::Right, raw, inset, right_strip)
        .expect("overlapping inset window must produce occupied-edge exclusion");
    assert_eq!(ex.side, DockSide::Right);
    assert_eq!(ex.extent_px, 420);
}

#[test]
fn combined_work_area_slots_deduplicates_quarantined_and_preserves_cross_gen() {
    let raw = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    // Slot A is committed Left 300 AND quarantined Left 300: must NOT double-count to 600.
    let committed = vec![SlotDockReservation {
        slot_id: "a".into(),
        side: DockSide::Left,
        extent_px: 300,
        gap_px: 0,
    }];
    let gen1 = vec![SlotDockReservation {
        slot_id: "b".into(),
        side: DockSide::Right,
        extent_px: 350,
        gap_px: 0,
    }];
    let gen2 = vec![SlotDockReservation {
        slot_id: "b".into(),
        side: DockSide::Top,
        extent_px: 200,
        gap_px: 0,
    }];
    let quarantined = vec![QuarantinedExclusion {
        slot_id: "a".into(),
        side: DockSide::Left,
        extent_px: 300,
    }];

    // Both gen1 (Right 350) and gen2 (Top 200) remain protected simultaneously while
    // quarantined slot A (Left 300) is counted exactly once.
    let eff = combined_work_area_slots(
        raw,
        &committed,
        &[gen1.as_slice(), gen2.as_slice()],
        &quarantined,
    )
    .expect("valid combined envelope");
    assert_eq!(
        eff,
        Rect {
            x: 300,
            y: 200,
            w: 1920 - 300 - 350,
            h: 1040 - 200,
        }
    );
}

#[test]
fn ownership_registry_typed_owner_keys_and_atomic_group_claim() {
    let mut reg = DockOwnershipRegistry::new();
    // Companion owned by Slot("s1"), target owned by AnchorGroup("g1").
    let group_claims = [
        (100, DockOwnerKey::Slot("s1".into())),
        (200, DockOwnerKey::AnchorGroup("g1".into())),
    ];
    assert!(reg.claim_group_atomic(&group_claims).is_ok());
    assert_eq!(
        reg.owner(100).owner_key(),
        Some(DockOwnerKey::Slot("s1".into()))
    );
    assert_eq!(
        reg.owner(200).owner_key(),
        Some(DockOwnerKey::AnchorGroup("g1".into()))
    );
    assert_eq!(reg.owner(200).anchor_id(), Some("g1"));
    assert!(reg.is_dock_protected(100));
    assert!(reg.is_dock_protected(200));

    // Atomic group claim with a conflict on the second participant rolls back
    // the first participant cleanly and leaves existing owners untouched.
    let conflicting_group = [
        (300, DockOwnerKey::Slot("s2".into())),
        (200, DockOwnerKey::AnchorGroup("g2".into())),
    ];
    assert!(reg.claim_group_atomic(&conflicting_group).is_err());
    assert_eq!(reg.owner(300), WindowOwner::Unmanaged);
    assert!(!reg.is_dock_protected(300));
    assert_eq!(reg.owner(200).anchor_id(), Some("g1"));

    // A window cannot be both a docked companion and an anchor target.
    assert!(reg
        .claim_tentative_owner(100, DockOwnerKey::AnchorGroup("g1".into()))
        .is_err());

    reg.commit_owner(&DockOwnerKey::Slot("s1".into()));
    reg.commit_anchor("g1");
    assert_eq!(
        reg.owner(200),
        WindowOwner::ManagedTarget {
            anchor_id: "g1".into(),
            tentative: false,
        }
    );

    reg.release_anchor("g1");
    assert_eq!(reg.owner(200), WindowOwner::Unmanaged);
    assert_eq!(
        reg.owner(100).owner_key(),
        Some(DockOwnerKey::Slot("s1".into()))
    );
    reg.release_owner(&DockOwnerKey::Slot("s1".into()));
    assert!(reg.is_empty());
}

#[test]
fn minimize_follow_skips_iconic_sentinel_rect_in_pending_and_quarantine() {
    let t0 = Instant::now();
    let origin = Rect {
        x: 100,
        y: 100,
        w: 400,
        h: 400,
    };
    let iconic_sentinel = Rect {
        x: -32000,
        y: -32000,
        w: 160,
        h: 28,
    };
    let mut pm = PendingMove::new(11, 55, origin, origin, origin, t0, 3)
        .with_kind(MoveKind::MinimizeFollow)
        .with_expected_state(None, Some(true), None);
    let interval = Duration::from_millis(30);

    // Still visible (not iconic) -> Wait
    assert_eq!(
        pm.evaluate_verify(
            11,
            t0 + Duration::from_millis(35),
            ObservedWindowState::new(origin, false, false, false),
            interval
        ),
        PendingMoveOutcome::Wait
    );

    // Minimized at iconic sentinel (-32000, -32000): two stable reads -> Verified
    let iconic_obs = ObservedWindowState::new(iconic_sentinel, false, true, false);
    assert_eq!(
        pm.evaluate_verify(11, t0 + Duration::from_millis(70), iconic_obs, interval),
        PendingMoveOutcome::Wait
    );
    assert_eq!(
        pm.evaluate_verify(11, t0 + Duration::from_millis(105), iconic_obs, interval),
        PendingMoveOutcome::Verified
    );

    // Quarantined MinimizeFollow also skips rect_within_tolerance and reconciles on is_iconic == true.
    let mut q = PendingMoveQueue::new();
    let pm2 = PendingMove::new(12, 56, origin, origin, origin, t0, 3)
        .with_kind(MoveKind::MinimizeFollow)
        .with_expected_state(None, Some(true), None);
    assert!(q.enqueue(pm2).is_some());
    assert!(q
        .finish_active(
            56,
            12,
            MoveCompletion::TimedOut,
            origin,
            t0 + Duration::from_millis(700)
        )
        .is_none());
    assert!(q.is_quarantined(56));
    assert!(q
        .quarantine(56)
        .expect("quarantined")
        .observed_state_matches(iconic_obs));
    assert!(!q
        .quarantine(56)
        .expect("quarantined")
        .observed_state_matches(ObservedWindowState::new(origin, false, false, false)));
}

#[test]
fn cross_monitor_move_uses_extended_60ms_initial_settle_within_600ms_budget() {
    let t0 = Instant::now();
    let origin = Rect {
        x: 100,
        y: 100,
        w: 600,
        h: 400,
    };
    let target = Rect {
        x: 2000,
        y: 100,
        w: 600,
        h: 400,
    };
    let mut pm =
        PendingMove::new(20, 90, origin, target, target, t0, 3).with_cross_monitor(true, t0);
    assert_eq!(
        pm.deadline,
        t0 + Duration::from_millis(DEFAULT_MOVE_DEADLINE_MS)
    );
    assert_eq!(pm.max_attempts, 3);
    assert_eq!(
        pm.next_verify_at,
        t0 + Duration::from_millis(CROSS_MONITOR_INITIAL_VERIFY_INTERVAL_MS)
    );

    let interval = Duration::from_millis(30);
    let target_obs = ObservedWindowState::rect_only(target);
    // At 40 ms (< 60 ms extended settle beat): must Wait without counting a hit.
    assert_eq!(
        pm.evaluate_verify(20, t0 + Duration::from_millis(40), target_obs, interval),
        PendingMoveOutcome::Wait
    );
    assert_eq!(pm.stable_hits, 0);
    // At 65 ms (>= 60 ms): first hit.
    assert_eq!(
        pm.evaluate_verify(20, t0 + Duration::from_millis(65), target_obs, interval),
        PendingMoveOutcome::Wait
    );
    assert_eq!(pm.stable_hits, 1);
    // At 100 ms: second hit -> Verified.
    assert_eq!(
        pm.evaluate_verify(20, t0 + Duration::from_millis(100), target_obs, interval),
        PendingMoveOutcome::Verified
    );
}

#[test]
fn suspended_pending_verify_preserves_queue_serialization_until_verified() {
    let t0 = Instant::now();
    let origin = Rect {
        x: 0,
        y: 0,
        w: 400,
        h: 400,
    };
    let r1 = Rect {
        x: 100,
        y: 0,
        w: 400,
        h: 800,
    };
    let r2 = Rect {
        x: 200,
        y: 0,
        w: 400,
        h: 800,
    };
    let mut q = PendingMoveQueue::new();
    assert!(q
        .enqueue(PendingMove::new(1, 42, origin, r1, r1, t0, 3))
        .is_some());
    assert!(q
        .enqueue(PendingMove::new(2, 42, origin, r2, r2, t0, 3))
        .is_none());

    // Deadline expires during suspend/lock -> move to SuspendedPendingVerify, NOT TimedOut.
    assert!(q.suspend_active_for_verify(42, 1));
    assert!(q.is_suspended_pending_verify(42));
    assert!(q.is_in_flight(42));
    assert!(q.active(42).is_none());
    // New enqueue while suspended MUST NOT dispatch over the unresolved async move.
    assert!(q
        .enqueue(PendingMove::new(3, 42, origin, r2, r2, t0, 3))
        .is_none());

    // On resume, if prior move has NOT yet settled -> ExtendedObservation (extends observation window
    // without redispatching tx 3).
    let t_resume = t0 + Duration::from_secs(5);
    let ext = q.resume_suspended_move(42, ObservedWindowState::rect_only(origin), t_resume);
    assert_eq!(
        ext,
        SuspendedResumeOutcome::ExtendedObservation { tx_id: 1 }
    );
    assert!(!q.is_suspended_pending_verify(42));
    assert_eq!(q.active(42).map(|m| m.tx_id), Some(1));
    assert!(q.active(42).unwrap().post_resume_extended);

    // If it suspends again and this time is already settled on resume -> AlreadySettled!
    assert!(q.suspend_active_for_verify(42, 1));
    let settled = q.resume_suspended_move(
        42,
        ObservedWindowState::rect_only(r1),
        t_resume + Duration::from_secs(1),
    );
    match settled {
        SuspendedResumeOutcome::AlreadySettled {
            tx_id: 1,
            promoted: Some(next_mv),
        } => {
            assert_eq!(
                next_mv.tx_id, 3,
                "queued follow-up move must be promoted, not stranded"
            );
            assert_eq!(next_mv.hwnd, 42);
        }
        other => panic!("expected AlreadySettled promoting queued tx 3, got {other:?}"),
    }
    assert!(!q.is_suspended_pending_verify(42));
    assert_eq!(q.active(42).map(|m| m.tx_id), Some(3));
    assert!(q.queued(42).is_none());
}

#[test]
fn clear_suspended_if_gone_rejects_mismatched_identity_epoch() {
    let t0 = Instant::now();
    let r1 = Rect {
        x: 0,
        y: 0,
        w: 400,
        h: 800,
    };
    let r2 = Rect {
        x: 100,
        y: 0,
        w: 400,
        h: 800,
    };
    let mut q = PendingMoveQueue::new();
    let mv = PendingMove::new(1, 55, r1, r2, r2, t0, 3).with_identity_epoch(2);
    assert!(q.enqueue(mv).is_some());
    assert!(q.suspend_active_for_verify(55, 1));

    // Stale epoch 1 MUST NOT remove epoch 2's suspended move!
    assert!(!q.clear_suspended_if_gone(55, 1));
    assert!(q.is_suspended_pending_verify(55));

    // Matching epoch 2 removes it cleanly.
    assert!(q.clear_suspended_if_gone(55, 2));
    assert!(!q.is_suspended_pending_verify(55));
}

#[test]
fn resume_suspended_clear_topmost_settles_even_if_window_moved_while_asleep() {
    let t0 = Instant::now();
    let old_rect = Rect {
        x: 0,
        y: 0,
        w: 400,
        h: 800,
    };
    let moved_rect = Rect {
        x: 640,
        y: 120,
        w: 520,
        h: 700,
    };
    let mut q = PendingMoveQueue::new();
    let mv = PendingMove::new(1, 77, old_rect, old_rect, old_rect, t0, 3)
        .with_kind(MoveKind::ClearTopmost)
        .with_expected_state(None, None, Some(false));
    assert!(q.enqueue(mv).is_some());
    assert!(q.suspend_active_for_verify(77, 1));

    // Still topmost after wake -> must NOT settle yet (extends observation).
    let ext = q.resume_suspended_move(
        77,
        ObservedWindowState::new(moved_rect, false, false, true),
        t0 + Duration::from_secs(1),
    );
    assert_eq!(
        ext,
        SuspendedResumeOutcome::ExtendedObservation { tx_id: 1 }
    );

    // Suspend again; now topmost is cleared even though window moved while asleep -> AlreadySettled.
    assert!(q.suspend_active_for_verify(77, 1));
    let settled = q.resume_suspended_move(
        77,
        ObservedWindowState::new(moved_rect, false, false, false),
        t0 + Duration::from_secs(2),
    );
    assert_eq!(
        settled,
        SuspendedResumeOutcome::AlreadySettled {
            tx_id: 1,
            promoted: None,
        }
    );
    assert!(!q.is_suspended_pending_verify(77));
    assert!(!q.is_quarantined(77));
}

#[test]
fn group_rollback_retries_when_expected_show_state_not_yet_restored() {
    let t0 = Instant::now();
    let rect = Rect {
        x: 100,
        y: 100,
        w: 600,
        h: 400,
    };
    let interval = Duration::from_millis(25);

    // Maximized rollback: attempt 1 did not maximize yet -> Retry.
    let mut max_mv = PendingMove::new(10, 88, rect, rect, rect, t0, 3)
        .with_kind(MoveKind::GroupRollback)
        .with_expected_state(Some(true), Some(false), Some(false));
    let outcome_max = max_mv.evaluate_verify(
        10,
        t0 + Duration::from_millis(50),
        ObservedWindowState::new(rect, false, false, false),
        interval,
    );
    assert_eq!(outcome_max, PendingMoveOutcome::Retry { next_outer: rect });
    assert_eq!(max_mv.attempt, 2);

    // Minimized rollback: attempt 1 did not minimize yet -> Retry.
    let mut min_mv = PendingMove::new(11, 89, rect, rect, rect, t0, 3)
        .with_kind(MoveKind::GroupRollback)
        .with_expected_state(Some(false), Some(true), Some(false));
    let outcome_min = min_mv.evaluate_verify(
        11,
        t0 + Duration::from_millis(50),
        ObservedWindowState::new(rect, false, false, false),
        interval,
    );
    assert_eq!(outcome_min, PendingMoveOutcome::Retry { next_outer: rect });
    assert_eq!(min_mv.attempt, 2);
}

#[test]
fn zero_sized_restore_follow_quarantine_and_resume_enforce_visibility() {
    let t0 = Instant::now();
    let zero = Rect {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    };
    let real_rect = Rect {
        x: 120,
        y: 80,
        w: 900,
        h: 600,
    };
    let interval = Duration::from_millis(25);

    // 1. Quarantine reconciliation succeeds for a visible, non-iconic window at a real non-zero rect.
    let mut q = PendingMoveQueue::new();
    let mv = PendingMove::new(21, 501, zero, zero, zero, t0, 3)
        .with_kind(MoveKind::RestoreFollow)
        .with_expected_state(None, Some(false), None);
    q.enqueue(mv);
    q.finish_active(501, 21, MoveCompletion::TimedOut, real_rect, t0);
    let quar = q.quarantine(501).expect("must be quarantined");

    // Hidden-but-not-iconic must NOT match.
    let hidden_not_iconic =
        ObservedWindowState::new(real_rect, false, false, false).with_visibility(false);
    assert!(!quar.observed_state_matches(hidden_not_iconic));
    assert!(quar.observed_state_matches(ObservedWindowState::new(real_rect, false, false, false)));

    // 2. Suspend/resume settles when visible & non-iconic at a real non-zero rect.
    let mut q2 = PendingMoveQueue::new();
    let mv2 = PendingMove::new(22, 502, zero, zero, zero, t0, 3)
        .with_kind(MoveKind::RestoreFollow)
        .with_expected_state(None, Some(false), None);
    q2.enqueue(mv2);
    assert!(q2.suspend_active_for_verify(502, 22));
    assert_eq!(
        q2.resume_suspended_move(502, hidden_not_iconic, t0 + Duration::from_secs(1)),
        SuspendedResumeOutcome::ExtendedObservation { tx_id: 22 }
    );
    assert!(q2.suspend_active_for_verify(502, 22));
    assert!(matches!(
        q2.resume_suspended_move(
            502,
            ObservedWindowState::new(real_rect, false, false, false),
            t0 + Duration::from_secs(2),
        ),
        SuspendedResumeOutcome::AlreadySettled { tx_id: 22, .. }
    ));

    // 3. evaluate_verify also rejects hidden-but-not-iconic.
    let mut mv3 = PendingMove::new(23, 503, zero, zero, zero, t0, 3)
        .with_kind(MoveKind::RestoreFollow)
        .with_expected_state(None, Some(false), None);
    let o1 = mv3.evaluate_verify(
        23,
        t0 + Duration::from_millis(50),
        hidden_not_iconic,
        interval,
    );
    assert_eq!(o1, PendingMoveOutcome::Wait);
    let o2 = mv3.evaluate_verify(
        23,
        t0 + Duration::from_millis(90),
        hidden_not_iconic,
        interval,
    );
    assert_eq!(o2, PendingMoveOutcome::Wait);
}

#[test]
fn reclaiming_committed_owner_preserves_tentative_false() {
    let mut reg = DockOwnershipRegistry::new();
    let slot_key = DockOwnerKey::Slot("s1".into());
    let anchor_key = DockOwnerKey::AnchorGroup("a1".into());

    reg.claim_tentative_owner(100, slot_key.clone()).unwrap();
    reg.commit_owner(&slot_key);
    reg.claim_tentative_owner(100, slot_key.clone()).unwrap();
    assert_eq!(
        reg.owner(100),
        WindowOwner::Docked {
            slot_id: "s1".into(),
            tentative: false,
        }
    );

    reg.claim_tentative_owner(200, anchor_key.clone()).unwrap();
    reg.commit_owner(&anchor_key);
    reg.claim_tentative_owner(200, anchor_key.clone()).unwrap();
    assert_eq!(
        reg.owner(200),
        WindowOwner::ManagedTarget {
            anchor_id: "a1".into(),
            tentative: false,
        }
    );
}
