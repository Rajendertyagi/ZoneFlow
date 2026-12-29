//! Coordinated multi-dock relayout and atomic reservation replacement (WP-3).
//!
//! Enforces the un-clamped three-source combined work-area envelope
//! (`committed + in_flight + quarantined_exclusions`): never silently clamps
//! away occupied space, defers affected tiling when a transition temporarily
//! leaves `< MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`, preserves `quarantined_exclusions`
//! across layout generations, and atomically replaces committed reservations
//! only when all participating slot moves verify cleanly.

use super::coordinator::enqueue_slot_move;
use super::{ActiveRelayout, DockRuntime, DockSlotStatus};
use crate::core::dock::{
    combined_work_area, solve_dock_layout, validate_dock_reservation_set, DockLayoutRequest,
    DockReservation, DockReservationError, PendingMove, QuarantinedExclusion, SlotDockReservation,
};
use crate::core::engine_core::Rect;
use std::collections::HashMap;
use std::time::Instant;

/// Result of planning and dispatching a coordinated multi-dock relayout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayoutDispatch {
    pub generation: u64,
    pub dispatched_moves: Vec<PendingMove>,
    pub detached_for_display_shrink: Vec<String>,
    /// `true` when the combined `(committed + in_flight + quarantined)` envelope
    /// temporarily leaves less than `MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`.
    /// Callers MUST defer affected tiling operations until reconciliation instead
    /// of clamping away occupied dock space.
    pub tiling_deferred: bool,
}

/// Outcome of recording one settled move against the active relayout generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayoutCommitOutcome {
    /// Ignored because `generation` is older than the active relayout (or no
    /// relayout is active). The underlying `PendingMove` is already settled.
    StaleOrInactive,
    /// Slot landed and recorded; waiting for remaining slots in this generation.
    InProgress { remaining: usize },
    /// All slots in `generation` settled and validated cleanly; commit `next_reservations`
    /// atomically and apply `effective_work_area`.
    ReadyToCommit {
        generation: u64,
        next_reservations: Vec<DockReservation>,
        effective_work_area: Rect,
    },
    /// Validation failed on landed rects (e.g. app clamped past its strip or
    /// overlapped another dock); keep unresolved geometry protected and roll back.
    RollbackRequired {
        generation: u64,
        error: DockReservationError,
    },
}

/// Plan a coordinated multi-dock layout for `requests`, compute the un-clamped
/// three-source envelope against `committed` and `quarantined_exclusions`, and
/// enqueue serialized [`PendingMove`]s for every attached slot in the solution.
#[allow(clippy::too_many_arguments)]
pub fn plan_and_dispatch_relayout<FObs>(
    runtime: &mut DockRuntime,
    raw_work_area: Rect,
    requests: &[DockLayoutRequest],
    committed: &[DockReservation],
    quarantined_exclusions: &[QuarantinedExclusion],
    in_flight_reservations_out: &mut Vec<DockReservation>,
    tiling_deferred_out: &mut bool,
    mut observe_origin: FObs,
    now: Instant,
) -> Result<RelayoutDispatch, DockReservationError>
where
    FObs: FnMut(isize) -> Rect,
{
    let solution = solve_dock_layout(raw_work_area, requests, quarantined_exclusions)?;
    let generation = runtime.bump_layout_generation();
    runtime.last_requests = requests.to_vec();

    let next_in_flight: Vec<DockReservation> = solution
        .reservations
        .iter()
        .map(SlotDockReservation::as_reservation)
        .collect();

    // Un-clamped three-source combined envelope check: NEVER clamp away occupied
    // space. If `committed + in_flight + quarantined` temporarily exceeds the
    // tiling floor (e.g. wide Left -> Right swap), defer affected tiling until
    // reconciliation completes.
    let tiling_deferred =
        combined_work_area(raw_work_area, committed, Some(&next_in_flight), quarantined_exclusions)
            .is_err();
    *in_flight_reservations_out = next_in_flight;
    *tiling_deferred_out = tiling_deferred;

    let mut pending_hwnds = HashMap::new();
    let mut dispatched_moves = Vec::new();

    for placement in &solution.placements {
        let Some((hwnd, identity_epoch)) = runtime
            .slots
            .get(&placement.slot_id)
            .and_then(|s| s.attached_hwnd().map(|h| (h, s.identity_epoch)))
        else {
            continue;
        };
        let origin = observe_origin(hwnd);
        if let Some(slot) = runtime.slots.get_mut(&placement.slot_id) {
            slot.side = placement.side;
            slot.reserve_space = placement.reserve_space;
            if slot.status != DockSlotStatus::Quarantined {
                slot.status = DockSlotStatus::RelayoutInFlight;
            }
        }
        pending_hwnds.insert(hwnd, placement.slot_id.clone());
        if let Some(mv) = enqueue_slot_move(
            runtime,
            hwnd,
            origin,
            placement.rect,
            placement.rect,
            Some(false),
            Some(false),
            None,
            generation,
            identity_epoch,
            now,
        ) {
            dispatched_moves.push(mv);
        }
    }

    runtime.active_relayout = Some(ActiveRelayout {
        generation,
        planned_placements: solution.placements,
        planned_reservations: solution.reservations,
        pending_hwnds,
        landed_rects: HashMap::new(),
        failed_slots: Vec::new(),
    });

    Ok(RelayoutDispatch {
        generation,
        dispatched_moves,
        detached_for_display_shrink: solution.detached_for_display_shrink,
        tiling_deferred,
    })
}

/// Record a settled move for `(generation, hwnd, landed)` against the active
/// relayout. Rejects stale generations cleanly without mutating the active plan.
pub fn record_relayout_settlement(
    runtime: &mut DockRuntime,
    raw_work_area: Rect,
    quarantined_exclusions: &[QuarantinedExclusion],
    generation: u64,
    hwnd: isize,
    landed: Rect,
) -> RelayoutCommitOutcome {
    let Some(active) = runtime.active_relayout.as_mut() else {
        return RelayoutCommitOutcome::StaleOrInactive;
    };
    if generation != active.generation {
        return RelayoutCommitOutcome::StaleOrInactive;
    }
    if let Some(slot_id) = active.pending_hwnds.remove(&hwnd) {
        active.landed_rects.insert(slot_id, landed);
    }
    if !active.pending_hwnds.is_empty() {
        return RelayoutCommitOutcome::InProgress {
            remaining: active.pending_hwnds.len(),
        };
    }

    // All moves in this generation have settled: validate the full reservation set
    // atomically against the actual landed rects + preserved quarantined exclusions.
    let active = runtime.active_relayout.take().expect("checked Some");
    let mut entries: Vec<(SlotDockReservation, Rect)> = Vec::new();
    for res in &active.planned_reservations {
        let rect = active
            .landed_rects
            .get(&res.slot_id)
            .copied()
            .or_else(|| {
                active
                    .planned_placements
                    .iter()
                    .find(|p| p.slot_id == res.slot_id)
                    .map(|p| p.rect)
            })
            .unwrap_or(Rect {
                x: 0,
                y: 0,
                w: 0,
                h: 0,
            });
        entries.push((res.clone(), rect));
    }

    match validate_dock_reservation_set(raw_work_area, &entries, quarantined_exclusions) {
        Ok(effective_work_area) => {
            let next_reservations = active
                .planned_reservations
                .iter()
                .map(SlotDockReservation::as_reservation)
                .collect();
            RelayoutCommitOutcome::ReadyToCommit {
                generation: active.generation,
                next_reservations,
                effective_work_area,
            }
        }
        Err(error) => RelayoutCommitOutcome::RollbackRequired {
            generation: active.generation,
            error,
        },
    }
}

/// Abort an active relayout on partial failure/rollback while keeping any
/// unresolved geometry protected in `in_flight_reservations` until reconciliation.
pub fn abort_relayout_keeping_unresolved_protected(
    runtime: &mut DockRuntime,
    raw_work_area: Rect,
    committed: &[DockReservation],
    in_flight: &mut Vec<DockReservation>,
    quarantined_exclusions: &[QuarantinedExclusion],
    tiling_deferred: &mut bool,
    failed_slot_id: Option<&str>,
) {
    if let Some(mut active) = runtime.active_relayout.take() {
        if let Some(sid) = failed_slot_id {
            active.failed_slots.push(sid.to_string());
        }
        // Keep the unresolved in-flight reservations active if any slot is still
        // moving or quarantined; only clear once all HWNDs are settled.
        if !runtime.queue.has_any_pending() {
            in_flight.clear();
        }
    }
    let in_flight_opt = (!in_flight.is_empty()).then_some(in_flight.as_slice());
    *tiling_deferred =
        combined_work_area(raw_work_area, committed, in_flight_opt, quarantined_exclusions)
            .is_err();
}
