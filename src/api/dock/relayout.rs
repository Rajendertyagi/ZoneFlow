//! Coordinated multi-dock relayout, atomic reservation replacement, and G -> G+1
//! partial-failure recovery (WP-3).
//!
//! Enforces the un-clamped three-source combined work-area envelope
//! (`committed + all unresolved in_flight_by_gen + quarantined_exclusions`):
//! never silently clamps away occupied space, never commits phantom reservations
//! from planned rectangles, defers affected tiling when a transition temporarily
//! leaves `< MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`, preserves `quarantined_exclusions`
//! and unresolved in-flight geometry across layout generations, and atomically
//! replaces committed reservations only when all participating slot moves verify cleanly.

use super::coordinator::{detach_slot, detach_slot_with_kind, enqueue_slot_move_with_epoch};
use super::{ActiveRelayout, DockRuntime, DockSlotStatus};
use crate::core::dock::{
    solve_dock_layout, validate_dock_reservation_set, DockLayoutRequest, DockReservationError,
    DockSide, MoveKind, PendingMove, SlotDockReservation,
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
    /// `true` when the combined `(committed + all in_flight + quarantined)` envelope
    /// temporarily leaves less than `MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`.
    /// Callers MUST defer affected tiling operations until reconciliation instead
    /// of clamping away occupied dock space.
    pub tiling_deferred: bool,
}

/// Outcome of recording one settled or failed move against the active relayout generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayoutCommitOutcome {
    /// Ignored because `generation` is older than the active relayout (or no
    /// relayout is active). The underlying `PendingMove` is already settled.
    StaleOrInactive,
    /// Slot event recorded; waiting for remaining slots in this generation.
    InProgress { remaining: usize },
    /// All slots in `generation` settled and validated cleanly against their actual
    /// landed visible rects; commit `entries` atomically and apply `effective_work_area`.
    ReadyToCommit {
        generation: u64,
        entries: Vec<(SlotDockReservation, Rect)>,
        effective_work_area: Rect,
    },
    /// Partial failure (timeout, destroyed window, min-size clamp) drained generation `G`:
    /// roll back live failed slots and re-solve generation `G+1` for remaining healthy slots.
    ReplanRequired {
        generation: u64,
        failed_slots: Vec<String>,
        expanded_requests: HashMap<String, i32>,
    },
    /// Atomic set validation failed on landed rects (e.g., app clamped past its strip or
    /// overlapped another dock); roll back affected slots and re-solve `G+1`.
    RollbackRequired {
        generation: u64,
        error: DockReservationError,
        failed_slots: Vec<String>,
    },
}

/// Plan a coordinated multi-dock layout for `requests`, preserve unresolved
/// cross-generation in-flight reservations, validate the un-clamped combined
/// envelope, enqueue serialized `DetachRestore` moves for any display-shrink
/// detachments, and enqueue serialized `AttachOrRelayout` moves for every
/// attached slot in the solution.
pub fn plan_and_dispatch_relayout<FObs>(
    runtime: &mut DockRuntime,
    raw_work_area: Rect,
    requests: &[DockLayoutRequest],
    mut observe_origin: FObs,
    now: Instant,
) -> Result<RelayoutDispatch, DockReservationError>
where
    FObs: FnMut(isize) -> Rect,
{
    // Only plan for slots that currently have an attached live window and are not
    // quarantined, restoring, or holding an unresolved occupied exclusion, so every
    // planned reservation corresponds 1:1 to a real HWND that must land and verify.
    let attached_requests: Vec<DockLayoutRequest> = requests
        .iter()
        .filter(|r| {
            runtime.slots.get(&r.slot_id).is_some_and(|s| {
                s.attached_hwnd().is_some_and(|h| {
                    !runtime.is_hwnd_restoring(h) && runtime.queue.quarantine(h).is_none()
                }) && s.is_relayout_eligible()
            }) && !runtime.occupied_exclusions.contains_key(&r.slot_id)
        })
        .cloned()
        .collect();

    let active_exclusions = runtime.active_exclusions_vec();
    let solution = solve_dock_layout(raw_work_area, &attached_requests, &active_exclusions)?;
    let generation = runtime.bump_layout_generation();
    runtime.last_requests = requests.to_vec();

    // Preserve any unresolved in-flight reservations from earlier generations;
    // record this generation's planned reservations under its own generation key.
    if !solution.reservations.is_empty() {
        runtime
            .in_flight_by_gen
            .insert(generation, solution.reservations.clone());
    }

    let mut pending_hwnds = HashMap::new();
    let mut dispatched_moves = Vec::new();

    // Cleanly detach lowest-priority slots shed for display shrink via PendingMoveQueue.
    for shrink_slot_id in &solution.detached_for_display_shrink {
        let Some(hwnd) = runtime
            .slots
            .get(shrink_slot_id)
            .and_then(|s| s.attached_hwnd())
        else {
            continue;
        };
        let origin = observe_origin(hwnd);
        if let Some(slot) = runtime.slots.get_mut(shrink_slot_id) {
            slot.last_error = Some("detached_display_too_small".into());
        }
        if let Ok(Some(mv)) = detach_slot(runtime, shrink_slot_id, raw_work_area, origin, now) {
            dispatched_moves.push(mv);
        }
    }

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
            slot.last_programmatic_move_at = Some(now);
            if slot.status != DockSlotStatus::Quarantined {
                slot.status = DockSlotStatus::RelayoutInFlight;
            }
        }
        pending_hwnds.insert(hwnd, placement.slot_id.clone());
        let apply_epoch = runtime
            .pending_apply_slots
            .get(&placement.slot_id)
            .filter(|e| e.apply_epoch > 0 && e.apply_epoch == runtime.apply_epoch())
            .map(|e| e.apply_epoch)
            .unwrap_or(0);
        let expected_topmost = runtime
            .pending_apply_slots
            .get(&placement.slot_id)
            .filter(|e| e.apply_epoch > 0 && e.apply_epoch == runtime.apply_epoch())
            .map(|e| e.config.always_on_top)
            .or_else(|| {
                runtime
                    .applied_dock_slots
                    .get(&placement.slot_id)
                    .map(|c| c.always_on_top)
            });
        let dispatched_mv = enqueue_slot_move_with_epoch(
            runtime,
            hwnd,
            origin,
            placement.rect,
            placement.rect,
            Some(false),
            Some(false),
            expected_topmost,
            generation,
            identity_epoch,
            apply_epoch,
            MoveKind::AttachOrRelayout,
            now,
        );
        if apply_epoch > 0 {
            let tx_id = dispatched_mv
                .as_ref()
                .map(|m| m.tx_id)
                .or_else(|| runtime.queue.queued(hwnd).map(|m| m.tx_id));
            if let Some(tx_id) = tx_id {
                runtime.update_pending_apply_tx_for_epoch(&placement.slot_id, apply_epoch, tx_id);
            }
        }
        if let Some(mv) = dispatched_mv {
            dispatched_moves.push(mv);
        }
    }

    if pending_hwnds.is_empty() {
        runtime.active_relayout = None;
        runtime.in_flight_by_gen.remove(&generation);
        let _ = runtime.replace_committed_reservations(raw_work_area, generation, Vec::new());
    } else {
        runtime.active_relayout = Some(ActiveRelayout {
            generation,
            planned_placements: solution.placements,
            planned_reservations: solution.reservations,
            pending_hwnds,
            landed_rects: HashMap::new(),
            failed_slots: Vec::new(),
            expanded_requests: HashMap::new(),
            settled_apply_txs: HashMap::new(),
        });
        // Prune any earlier in-flight generation whose queued moves were overwritten by
        // this newer generation so superseded generations never leak reservations or memory.
        runtime.prune_superseded_in_flight();
        runtime.refresh_tiling_deferred(raw_work_area);
    }
    runtime.mark_native_sync_dirty();

    let tiling_deferred = runtime.is_tiling_deferred(raw_work_area);
    Ok(RelayoutDispatch {
        generation,
        dispatched_moves,
        detached_for_display_shrink: solution.detached_for_display_shrink,
        tiling_deferred,
    })
}

/// Record a settled move for `(generation, hwnd, landed, clamped)` against the
/// active relayout. Rejects stale generations cleanly without mutating the active plan.
///
/// Never falls back to planned rectangles: every committed reservation is validated
/// strictly against its actual observed `landed` rect.
pub fn record_relayout_settlement(
    runtime: &mut DockRuntime,
    raw_work_area: Rect,
    generation: u64,
    hwnd: isize,
    landed: Rect,
    clamped: bool,
) -> RelayoutCommitOutcome {
    let mut landed_extent_update: Option<(String, i32)> = None;
    let mut settled_slot_id: Option<String> = None;
    let remaining = {
        let Some(active) = runtime.active_relayout.as_mut() else {
            return RelayoutCommitOutcome::StaleOrInactive;
        };
        if generation != active.generation {
            return RelayoutCommitOutcome::StaleOrInactive;
        }
        if let Some(slot_id) = active.pending_hwnds.remove(&hwnd) {
            active.landed_rects.insert(slot_id.clone(), landed);
            settled_slot_id = Some(slot_id.clone());

            if let Some(planned_res) = active
                .planned_reservations
                .iter()
                .find(|r| r.slot_id == slot_id)
            {
                let landed_thickness = match planned_res.side {
                    DockSide::Left | DockSide::Right => landed.w,
                    DockSide::Top | DockSide::Bottom => landed.h,
                };
                if landed_thickness > planned_res.extent_px {
                    landed_extent_update = Some((slot_id.clone(), landed_thickness));
                }
                if clamped && landed_thickness > planned_res.extent_px + 1 {
                    let req = runtime.last_requests.iter().find(|r| r.slot_id == slot_id);
                    let can_expand = req.is_some_and(|r| {
                        r.allow_min_size_expand && landed_thickness <= r.max_px.max(r.min_px)
                    });
                    if can_expand {
                        active
                            .expanded_requests
                            .insert(slot_id.clone(), landed_thickness);
                    } else {
                        if !active.failed_slots.contains(&slot_id) {
                            active.failed_slots.push(slot_id.clone());
                        }
                        if let Some(slot) = runtime.slots.get_mut(&slot_id) {
                            slot.last_error = Some("blocked_min_size".into());
                        }
                    }
                }
            }
        }
        active.pending_hwnds.len()
    };

    if let Some(ref sid) = settled_slot_id {
        if let Some(slot) = runtime.slots.get_mut(sid) {
            slot.last_landed_rect = Some(landed);
            slot.last_landed_generation = Some(generation);
        }
    }
    if let Some((sid, extent_px)) = landed_extent_update {
        runtime.update_in_flight_extent(generation, &sid, extent_px);
    }
    if settled_slot_id.is_some() {
        runtime.prune_superseded_in_flight();
        runtime.refresh_tiling_deferred(raw_work_area);
    }

    if remaining > 0 {
        return RelayoutCommitOutcome::InProgress { remaining };
    }

    let active = runtime.active_relayout.take().expect("checked Some");
    finalize_drained_relayout(runtime, raw_work_area, active)
}

/// Record that a slot in the active relayout failed due to timeout (quarantine)
/// or confirmed window destruction (`IdentityGone`), preventing the relayout
/// generation from staying permanently pending.
pub fn record_relayout_slot_failed(
    runtime: &mut DockRuntime,
    raw_work_area: Rect,
    generation: u64,
    hwnd: isize,
    slot_id: Option<&str>,
) -> RelayoutCommitOutcome {
    let matches_active = runtime.active_relayout.as_ref().is_some_and(|a| {
        let gen_ok = if generation == 0 {
            // Quarantine-originated IdentityGone (generation == 0) only fails an
            // active relayout if the slot is actually detached or quarantined —
            // never when a newer identity epoch on a recycled HWND is actively moving.
            slot_id.is_none_or(|sid| {
                runtime.slots.get(sid).is_none_or(|s| {
                    s.attached_hwnd().is_none() || s.status == DockSlotStatus::Quarantined
                })
            })
        } else {
            a.generation == generation
        };
        gen_ok
            && (a.pending_hwnds.contains_key(&hwnd)
                || slot_id.is_some_and(|sid| a.planned_placements.iter().any(|p| p.slot_id == sid)))
    });
    if !matches_active {
        if generation > 0 {
            if let Some(sid) = slot_id {
                runtime.prune_in_flight_slot(generation, sid);
                runtime.refresh_tiling_deferred(raw_work_area);
            }
        }
        return RelayoutCommitOutcome::StaleOrInactive;
    }

    let active_gen = runtime.active_relayout.as_ref().unwrap().generation;
    let removed_sid = runtime
        .active_relayout
        .as_mut()
        .unwrap()
        .pending_hwnds
        .remove(&hwnd);
    let failed_sid = removed_sid.or_else(|| slot_id.map(str::to_string));

    if let Some(ref sid) = failed_sid {
        runtime.prune_in_flight_slot(active_gen, sid);
        if let Some(active) = runtime.active_relayout.as_mut() {
            if !active.failed_slots.contains(sid) {
                active.failed_slots.push(sid.clone());
            }
        }
    }
    runtime.refresh_tiling_deferred(raw_work_area);

    let remaining = runtime
        .active_relayout
        .as_ref()
        .map_or(0, |a| a.pending_hwnds.len());
    if remaining > 0 {
        return RelayoutCommitOutcome::InProgress { remaining };
    }

    let active = runtime.active_relayout.take().expect("checked Some");
    finalize_drained_relayout(runtime, raw_work_area, active)
}

/// Execute genuine `G -> G+1` recovery after partial failure or min-size expansion:
///
/// 1. Rolls back any live, non-quarantined failed slots via serialized
///    `MoveKind::RollbackRestore` through `PendingMoveQueue`.
/// 2. Re-solves remaining healthy attached slots (respecting preserved
///    `quarantined_exclusions` and any still-unresolved prior `in_flight_by_gen`)
///    into generation `G+1` so dependent slots reclaim corners cleanly.
/// 3. If zero healthy slots remain, atomically clears committed reservations while
///    preserving `quarantined_exclusions` and refreshing `tiling_deferred_for_relayout`.
pub fn replan_after_partial_failure<FObs>(
    runtime: &mut DockRuntime,
    raw_work_area: Rect,
    failed_generation: u64,
    failed_slots: &[String],
    expanded_requests: &HashMap<String, i32>,
    mut observe_origin: FObs,
    now: Instant,
) -> Vec<PendingMove>
where
    FObs: FnMut(isize) -> Rect,
{
    let mut dispatched = Vec::new();

    // 1. Roll back any live, non-quarantined failed slots through PendingMoveQueue.
    //    `detach_slot_with_kind` records each `reserve_space` slot's actual occupied
    //    edge strip in `occupied_exclusions` BEFORE `failed_generation` is pruned or
    //    `committed_reservations` is replaced, preserving protection until
    //    restoration verifies, enters quarantine, or is confirmed gone.
    for sid in failed_slots {
        let skip_rollback = runtime.slots.get(sid).is_some_and(|s| {
            s.status == DockSlotStatus::Quarantined
                || s.last_error.as_deref() == Some("identity_query_failed")
                || s.attached_hwnd()
                    .is_some_and(|h| runtime.queue.quarantine(h).is_some())
        });
        if !skip_rollback {
            if let Some(hwnd) = runtime.slots.get(sid).and_then(|s| s.attached_hwnd()) {
                let origin = observe_origin(hwnd);
                if let Ok(Some(mv)) = detach_slot_with_kind(
                    runtime,
                    sid,
                    raw_work_area,
                    origin,
                    MoveKind::RollbackRestore,
                    now,
                ) {
                    dispatched.push(mv);
                }
            }
        }
        if let Some(entry) = runtime.pending_apply_slots.get(sid).cloned() {
            if entry.apply_epoch == runtime.apply_epoch() {
                runtime.fail_pending_apply_slot(sid, entry.apply_epoch, entry.originating_tx_id);
            }
        }
        runtime.prune_in_flight_slot(failed_generation, sid);
    }

    // 2. Build G+1 requests for remaining healthy attached slots.
    let next_requests: Vec<DockLayoutRequest> = runtime
        .last_requests
        .iter()
        .filter(|r| {
            !failed_slots.contains(&r.slot_id)
                && !runtime.occupied_exclusions.contains_key(&r.slot_id)
                && runtime.slots.get(&r.slot_id).is_some_and(|s| {
                    s.attached_hwnd().is_some_and(|h| {
                        !runtime.is_hwnd_restoring(h) && runtime.queue.quarantine(h).is_none()
                    }) && s.status != DockSlotStatus::Quarantined
                })
        })
        .cloned()
        .map(|mut r| {
            if let Some(&expanded_px) = expanded_requests.get(&r.slot_id) {
                r.requested_px = expanded_px.clamp(r.min_px.max(1), r.max_px.max(r.min_px.max(1)));
            }
            r
        })
        .collect();

    if next_requests.is_empty() {
        runtime.in_flight_by_gen.remove(&failed_generation);
        runtime.prune_superseded_in_flight();
        let g_next = runtime.bump_layout_generation();
        let _ = runtime.replace_committed_reservations(raw_work_area, g_next, Vec::new());
        runtime.refresh_tiling_deferred(raw_work_area);
        return dispatched;
    }

    match plan_and_dispatch_relayout(runtime, raw_work_area, &next_requests, observe_origin, now) {
        Ok(dispatch) => {
            runtime.prune_superseded_in_flight();
            dispatched.extend(dispatch.dispatched_moves);
        }
        Err(_) => {
            // Active exclusions alone exceed the tiling floor: preserve remaining
            // healthy slots' `in_flight_by_gen[failed_generation]` entries and keep
            // tiling cleanly deferred until rollback/quarantine clears and triggers
            // the follow-up relayout.
            runtime.refresh_tiling_deferred(raw_work_area);
        }
    }

    dispatched
}

fn finalize_drained_relayout(
    runtime: &mut DockRuntime,
    raw_work_area: Rect,
    active: ActiveRelayout,
) -> RelayoutCommitOutcome {
    if !active.failed_slots.is_empty() || !active.expanded_requests.is_empty() {
        return RelayoutCommitOutcome::ReplanRequired {
            generation: active.generation,
            failed_slots: active.failed_slots,
            expanded_requests: active.expanded_requests,
        };
    }

    // Strict no-phantom-reservation invariant: every planned reservation MUST have
    // a real observed landed rect from this generation. Never substitute planned rects.
    let mut entries: Vec<(SlotDockReservation, Rect)> =
        Vec::with_capacity(active.planned_reservations.len());
    let mut missing_slots = Vec::new();
    for res in &active.planned_reservations {
        if let Some(&landed) = active.landed_rects.get(&res.slot_id) {
            entries.push((res.clone(), landed));
        } else {
            missing_slots.push(res.slot_id.clone());
        }
    }
    if !missing_slots.is_empty() {
        return RelayoutCommitOutcome::ReplanRequired {
            generation: active.generation,
            failed_slots: missing_slots,
            expanded_requests: HashMap::new(),
        };
    }

    let active_exclusions = runtime.active_exclusions_vec();
    match validate_dock_reservation_set(raw_work_area, &entries, &active_exclusions) {
        Ok(effective_work_area) => {
            if !active.settled_apply_txs.is_empty() {
                runtime
                    .ready_apply_txs
                    .insert(active.generation, active.settled_apply_txs);
            }
            RelayoutCommitOutcome::ReadyToCommit {
                generation: active.generation,
                entries,
                effective_work_area,
            }
        }
        Err(error) => {
            let failed_slots: Vec<String> =
                entries.iter().map(|(r, _)| r.slot_id.clone()).collect();
            RelayoutCommitOutcome::RollbackRequired {
                generation: active.generation,
                error,
                failed_slots,
            }
        }
    }
}
