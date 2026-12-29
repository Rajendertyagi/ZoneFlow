//! Dock transaction coordinator (WP-2): PendingMoveQueue-serialized Retry,
//! Detach, and Disable, quarantine reconciliation, three-way identity handling,
//! and stale-generation transaction settlement.

use super::{DockRuntime, DockSlotStatus, OriginalWindowState, QUARANTINE_RECONCILE_INTERVAL};
use crate::core::dock::{
    DockOwnershipRegistry, MoveCompletion, ObservedWindowState, PendingMove, PendingMoveOutcome,
    QuarantinedExclusion, DEFAULT_MOVE_MAX_ATTEMPTS, DEFAULT_VERIFY_INTERVAL_MS,
};
use crate::core::engine_core::Rect;
use crate::platform::win32::IdentityVerification;
use std::time::{Duration, Instant};

/// Action emitted by [`step_verifications`] for the caller (worker / Win32 adapter)
/// to execute asynchronously.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DockDispatchAction {
    /// Post an async Win32 placement for `mv` (initial or promoted from queue).
    DispatchMove(PendingMove),
    /// Post a corrective async Win32 placement for `tx_id` on `hwnd` at `next_outer`.
    RetryMove {
        tx_id: u64,
        hwnd: isize,
        next_outer: Rect,
    },
    /// A move settled (`Verified` or `ClampedByApp`) with its final landed rect.
    /// `stale_generation` is `true` when `layout_generation < active_layout_generation`:
    /// the transaction IS settled, but stale layout reservations MUST NOT be committed.
    MoveSettled {
        slot_id: Option<String>,
        tx_id: u64,
        hwnd: isize,
        layout_generation: u64,
        landed: Rect,
        clamped: bool,
        stale_generation: bool,
    },
    /// A move timed out and entered quarantine; its conservative exclusion must
    /// remain active across layout generations until reconciled or confirmed gone.
    MoveQuarantined {
        slot_id: Option<String>,
        tx_id: u64,
        hwnd: isize,
        exclusion: QuarantinedExclusion,
    },
    /// A quarantined window reconciled to its full expected state; remove its exclusion.
    QuarantineReconciled {
        slot_id: Option<String>,
        tx_id: u64,
        hwnd: isize,
    },
}

/// Summary returned by one [`step_verifications`] tick.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerificationStepResult {
    pub actions: Vec<DockDispatchAction>,
    pub state_changed: bool,
}

/// Enqueue a dock placement or restore move through [`PendingMoveQueue`].
///
/// Never bypasses an active move or quarantine: if `hwnd` is already active or
/// quarantined, the move is stored in `queued` and `None` is returned so the
/// caller does NOT issue a concurrent Win32 placement.
#[allow(clippy::too_many_arguments)]
pub fn enqueue_slot_move(
    runtime: &mut DockRuntime,
    hwnd: isize,
    origin_visible: Rect,
    desired_visible: Rect,
    initial_outer: Rect,
    expected_zoomed: Option<bool>,
    expected_iconic: Option<bool>,
    expected_topmost: Option<bool>,
    layout_generation: u64,
    identity_epoch: u64,
    now: Instant,
) -> Option<PendingMove> {
    let tx_id = runtime.next_tx_id();
    let pm = PendingMove::new(
        tx_id,
        hwnd,
        origin_visible,
        desired_visible,
        initial_outer,
        now,
        DEFAULT_MOVE_MAX_ATTEMPTS,
    )
    .with_expected_state(expected_zoomed, expected_iconic, expected_topmost)
    .with_layout_generation(layout_generation)
    .with_identity_epoch(identity_epoch);
    runtime.queue.enqueue(pm).cloned()
}

/// Serialized Retry for a slot: always routes through [`PendingMoveQueue`] so
/// a quarantined or in-flight window never receives a concurrent Win32 move.
pub fn retry_slot(
    runtime: &mut DockRuntime,
    slot_id: &str,
    origin_visible: Rect,
    desired_visible: Rect,
    initial_outer: Rect,
    expected_topmost: Option<bool>,
    now: Instant,
) -> Result<Option<PendingMove>, String> {
    if runtime.is_shutting_down() {
        return Err("shutdown_in_progress".into());
    }
    let (hwnd, identity_epoch) = {
        let slot = runtime
            .slots
            .get(slot_id)
            .ok_or_else(|| format!("unknown dock slot: {slot_id}"))?;
        let hwnd = slot
            .attached_hwnd()
            .ok_or_else(|| format!("dock slot {slot_id} has no attached window"))?;
        (hwnd, slot.identity_epoch)
    };
    let generation = runtime.layout_generation();
    let dispatched = enqueue_slot_move(
        runtime,
        hwnd,
        origin_visible,
        desired_visible,
        initial_outer,
        Some(false),
        Some(false),
        expected_topmost,
        generation,
        identity_epoch,
        now,
    );
    Ok(dispatched)
}

/// Serialized Detach for a slot: restores the window to its preserved
/// [`OriginalWindowState`] via [`PendingMoveQueue`]. Never bypasses quarantine
/// and never "force unmanages" a quarantined window.
pub fn detach_slot(
    runtime: &mut DockRuntime,
    slot_id: &str,
    current_visible: Rect,
    now: Instant,
) -> Result<Option<PendingMove>, String> {
    let (hwnd, identity_epoch, orig) = {
        let slot = runtime
            .slots
            .get(slot_id)
            .ok_or_else(|| format!("unknown dock slot: {slot_id}"))?;
        let hwnd = slot
            .attached_hwnd()
            .ok_or_else(|| format!("dock slot {slot_id} has no attached window"))?;
        let orig = runtime
            .original_state(hwnd)
            .cloned()
            .unwrap_or(OriginalWindowState {
                hwnd,
                visible_rect: current_visible,
                was_zoomed: false,
                was_iconic: false,
                was_topmost: false,
            });
        (hwnd, slot.identity_epoch, orig)
    };
    // Detach uses layout_generation 0 (single-window restore).
    let dispatched = enqueue_slot_move(
        runtime,
        hwnd,
        current_visible,
        orig.visible_rect,
        orig.visible_rect,
        Some(orig.was_zoomed),
        Some(orig.was_iconic),
        Some(orig.was_topmost),
        0,
        identity_epoch,
        now,
    );
    Ok(dispatched)
}

/// Serialized Disable for all attached dock slots: enqueues a restore move for
/// every attached slot through [`PendingMoveQueue`] (zero quarantine bypasses).
pub fn disable_all_slots(
    runtime: &mut DockRuntime,
    observe_visible: impl Fn(isize) -> Option<Rect>,
    now: Instant,
) -> Vec<PendingMove> {
    let slot_ids: Vec<String> = runtime
        .slots
        .iter()
        .filter(|(_, s)| s.attached_hwnd().is_some())
        .map(|(id, _)| id.clone())
        .collect();
    let mut immediate = Vec::new();
    for slot_id in slot_ids {
        let hwnd = match runtime.slots.get(&slot_id).and_then(|s| s.attached_hwnd()) {
            Some(h) => h,
            None => continue,
        };
        let current = observe_visible(hwnd)
            .or_else(|| runtime.slots.get(&slot_id).and_then(|s| s.last_landed_rect))
            .unwrap_or(Rect {
                x: 0,
                y: 0,
                w: 800,
                h: 600,
            });
        if let Ok(Some(mv)) = detach_slot(runtime, &slot_id, current, now) {
            immediate.push(mv);
        }
    }
    immediate
}

/// Handle a three-way [`IdentityVerification`] result for `(hwnd, identity_epoch)`.
///
/// - `Match`: no-op (`false`).
/// - `QueryFailure`: **fail closed** — never clear quarantine, never drop
///   ownership, never release reservations; marks matching slot `Degraded` if not
///   already `Quarantined` and returns `false`.
/// - `ConfirmedGoneOrReplaced`: clears ONLY queue entries matching `identity_epoch`
///   (preserving any newer attachment on a recycled HWND), releases ownership and
///   original state if the slot still holds that epoch, and removes any
///   [`QuarantinedExclusion`] for that slot. Returns `true` when state changed.
pub fn handle_identity_verification(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    quarantined_exclusions: &mut Vec<QuarantinedExclusion>,
    hwnd: isize,
    identity_epoch: u64,
    result: IdentityVerification,
) -> bool {
    match result {
        IdentityVerification::Match => false,
        IdentityVerification::QueryFailure => {
            // Fail closed: preserve quarantine, ownership, and reservations.
            for slot in runtime.slots.values_mut() {
                if slot.attached_hwnd() == Some(hwnd)
                    && slot.identity_epoch == identity_epoch
                    && slot.status != DockSlotStatus::Quarantined
                {
                    slot.status = DockSlotStatus::Degraded;
                    slot.last_error = Some("identity_query_failed".into());
                }
            }
            false
        }
        IdentityVerification::ConfirmedGoneOrReplaced => {
            let matching_tx = runtime
                .queue
                .active(hwnd)
                .filter(|m| m.identity_epoch == identity_epoch)
                .map(|m| m.tx_id)
                .or_else(|| {
                    runtime
                        .queue
                        .quarantine(hwnd)
                        .filter(|q| q.identity_epoch == identity_epoch)
                        .map(|q| q.tx_id)
                })
                .or_else(|| {
                    runtime
                        .queue
                        .queued(hwnd)
                        .filter(|m| m.identity_epoch == identity_epoch)
                        .map(|m| m.tx_id)
                });
            let queue_cleared = matching_tx
                .map(|tx_id| {
                    runtime.queue.clear_if_identity_gone_scoped(
                        hwnd,
                        tx_id,
                        identity_epoch,
                        false,
                    )
                })
                .unwrap_or(false);
            let mut slot_cleared = false;
            let mut cleared_slot_ids = Vec::new();
            for slot in runtime.slots.values_mut() {
                if slot.attached_hwnd() == Some(hwnd) && slot.identity_epoch == identity_epoch {
                    slot.attached_identity = None;
                    slot.last_landed_rect = None;
                    slot.status = DockSlotStatus::Watching;
                    slot.last_error = None;
                    cleared_slot_ids.push(slot.slot_id.clone());
                    slot_cleared = true;
                }
            }
            if slot_cleared {
                ownership.release_hwnd(hwnd);
                runtime.take_original_state(hwnd);
                quarantined_exclusions.retain(|ex| !cleared_slot_ids.contains(&ex.slot_id));
            }
            runtime.clear_quarantine_check_if_empty();
            queue_cleared || slot_cleared
        }
    }
}

/// Evaluate one non-blocking verification tick for all active moves and
/// quarantined HWNDs using the injected `observe` and `verify_identity` closures.
///
/// Designed to run headlessly in unit tests and against live Win32 queries in
/// the worker thread.
pub fn step_verifications<FObs, FId>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    quarantined_exclusions: &mut Vec<QuarantinedExclusion>,
    now: Instant,
    mut observe: FObs,
    mut verify_identity: FId,
) -> VerificationStepResult
where
    FObs: FnMut(isize) -> Option<ObservedWindowState>,
    FId: FnMut(&crate::platform::win32::WindowIdentity) -> IdentityVerification,
{
    let mut out = VerificationStepResult::default();
    let verify_interval = Duration::from_millis(DEFAULT_VERIFY_INTERVAL_MS);
    let current_gen = runtime.layout_generation();

    // 1. Evaluate active moves.
    let active_hwnds = runtime.queue.active_hwnds();
    for hwnd in active_hwnds {
        let Some(active_snapshot) = runtime.queue.active(hwnd).cloned() else {
            continue;
        };
        if now < active_snapshot.next_verify_at && now < active_snapshot.deadline {
            continue;
        }

        // Check identity first if a slot holds this HWND + epoch.
        let slot_meta = find_slot_for_hwnd_epoch(runtime, hwnd, active_snapshot.identity_epoch);
        if let Some((_, Some(identity))) = slot_meta.as_ref() {
            let id_res = verify_identity(identity);
            if id_res != IdentityVerification::Match {
                if handle_identity_verification(
                    runtime,
                    ownership,
                    quarantined_exclusions,
                    hwnd,
                    active_snapshot.identity_epoch,
                    id_res,
                ) {
                    out.state_changed = true;
                }
                continue;
            }
        }

        let Some(observed) = observe(hwnd) else {
            // Transient observation failure: fail closed and retry on next tick
            // until deadline or ConfirmedGoneOrReplaced.
            if let Some(m) = runtime.queue.active_mut(hwnd) {
                if now >= m.deadline {
                    let origin = match m.phase {
                        crate::core::dock::MoveAttemptPhase::PendingApply { origin_visible } => {
                            origin_visible
                        }
                        crate::core::dock::MoveAttemptPhase::Settling { last_landed } => {
                            last_landed
                        }
                    };
                    let tx_id = m.tx_id;
                    let desired = m.desired_visible;
                    let _ = runtime.queue.finish_active(
                        hwnd,
                        tx_id,
                        MoveCompletion::TimedOut,
                        origin,
                        now,
                    );
                    record_quarantine_from_timeout(
                        runtime,
                        quarantined_exclusions,
                        &slot_meta,
                        tx_id,
                        hwnd,
                        origin,
                        desired,
                        now,
                        &mut out,
                    );
                } else {
                    m.next_verify_at = now + verify_interval;
                }
            }
            continue;
        };

        let outcome = {
            let Some(m) = runtime.queue.active_mut(hwnd) else {
                continue;
            };
            m.evaluate_verify(active_snapshot.tx_id, now, observed, verify_interval)
        };

        match outcome {
            PendingMoveOutcome::Stale | PendingMoveOutcome::Wait => {}
            PendingMoveOutcome::Retry { next_outer } => {
                out.actions.push(DockDispatchAction::RetryMove {
                    tx_id: active_snapshot.tx_id,
                    hwnd,
                    next_outer,
                });
            }
            PendingMoveOutcome::Verified | PendingMoveOutcome::ClampedByApp { .. } => {
                let (landed, clamped) = match outcome {
                    PendingMoveOutcome::ClampedByApp { landed } => (landed, true),
                    _ => (observed.visible, false),
                };
                // Always settle the underlying PendingMove — even if its
                // layout_generation is stale — so the queue never gets stuck.
                let promoted = runtime.queue.finish_active(
                    hwnd,
                    active_snapshot.tx_id,
                    MoveCompletion::Settled,
                    landed,
                    now,
                );
                let stale_generation = active_snapshot.layout_generation > 0
                    && active_snapshot.layout_generation < current_gen;
                let slot_id = slot_meta.as_ref().map(|(id, _)| id.clone());
                if let Some(ref sid) = slot_id {
                    if let Some(slot) = runtime.slots.get_mut(sid) {
                        slot.last_landed_rect = Some(landed);
                        if !stale_generation && slot.status != DockSlotStatus::Quarantined {
                            slot.status = if clamped {
                                DockSlotStatus::Degraded
                            } else {
                                DockSlotStatus::Attached
                            };
                        }
                    }
                }
                out.actions.push(DockDispatchAction::MoveSettled {
                    slot_id,
                    tx_id: active_snapshot.tx_id,
                    hwnd,
                    layout_generation: active_snapshot.layout_generation,
                    landed,
                    clamped,
                    stale_generation,
                });
                if let Some(next_mv) = promoted {
                    out.actions.push(DockDispatchAction::DispatchMove(next_mv.clone()));
                }
                out.state_changed = true;
            }
            PendingMoveOutcome::TimedOut { landed } => {
                let tx_id = active_snapshot.tx_id;
                let desired = active_snapshot.desired_visible;
                let _ = runtime.queue.finish_active(
                    hwnd,
                    tx_id,
                    MoveCompletion::TimedOut,
                    landed,
                    now,
                );
                record_quarantine_from_timeout(
                    runtime,
                    quarantined_exclusions,
                    &slot_meta,
                    tx_id,
                    hwnd,
                    landed,
                    desired,
                    now,
                    &mut out,
                );
            }
        }
    }

    // 2. Reconcile quarantined HWNDs (using full expected window state).
    let quarantined_hwnds = runtime.queue.quarantined_hwnds();
    if !quarantined_hwnds.is_empty() {
        for hwnd in quarantined_hwnds {
            let Some(quar) = runtime.queue.quarantine(hwnd) else {
                continue;
            };
            let slot_meta = find_slot_for_hwnd_epoch(runtime, hwnd, quar.identity_epoch);
            if let Some((_, Some(identity))) = slot_meta.as_ref() {
                let id_res = verify_identity(identity);
                if id_res != IdentityVerification::Match {
                    if handle_identity_verification(
                        runtime,
                        ownership,
                        quarantined_exclusions,
                        hwnd,
                        quar.identity_epoch,
                        id_res,
                    ) {
                        out.state_changed = true;
                    }
                    continue;
                }
            }
            let Some(observed) = observe(hwnd) else {
                continue;
            };
            if quar.observed_state_matches(observed) {
                let promoted =
                    runtime
                        .queue
                        .reconcile_quarantined_observed(hwnd, quar.tx_id, observed, now);
                let slot_id = slot_meta.as_ref().map(|(id, _)| id.clone());
                if let Some(ref sid) = slot_id {
                    quarantined_exclusions.retain(|ex| ex.slot_id != *sid);
                    if let Some(slot) = runtime.slots.get_mut(sid) {
                        slot.status = DockSlotStatus::Attached;
                        slot.last_landed_rect = Some(observed.visible);
                        slot.last_error = None;
                    }
                }
                out.actions.push(DockDispatchAction::QuarantineReconciled {
                    slot_id,
                    tx_id: quar.tx_id,
                    hwnd,
                });
                if let Some(next_mv) = promoted {
                    out.actions.push(DockDispatchAction::DispatchMove(next_mv.clone()));
                }
                out.state_changed = true;
            }
        }
        if runtime.queue.quarantined_hwnds().is_empty() {
            runtime.clear_quarantine_check_if_empty();
        } else {
            runtime.schedule_quarantine_check(now + QUARANTINE_RECONCILE_INTERVAL);
        }
    }

    out
}

fn find_slot_for_hwnd_epoch(
    runtime: &DockRuntime,
    hwnd: isize,
    identity_epoch: u64,
) -> Option<(String, Option<crate::platform::win32::WindowIdentity>)> {
    runtime
        .slots
        .values()
        .find(|s| s.attached_hwnd() == Some(hwnd) && s.identity_epoch == identity_epoch)
        .map(|s| (s.slot_id.clone(), s.attached_identity.clone()))
}

#[allow(clippy::too_many_arguments)]
fn record_quarantine_from_timeout(
    runtime: &mut DockRuntime,
    quarantined_exclusions: &mut Vec<QuarantinedExclusion>,
    slot_meta: &Option<(String, Option<crate::platform::win32::WindowIdentity>)>,
    tx_id: u64,
    hwnd: isize,
    landed: Rect,
    desired: Rect,
    now: Instant,
    out: &mut VerificationStepResult,
) {
    let slot_id = slot_meta.as_ref().map(|(id, _)| id.clone());
    let side = slot_id
        .as_deref()
        .and_then(|sid| runtime.slots.get(sid))
        .map(|s| s.side)
        .unwrap_or(crate::core::dock::DockSide::Right);
    let sid_label = slot_id
        .clone()
        .unwrap_or_else(|| format!("hwnd-{hwnd}"));
    let exclusion = DockRuntime::exclusion_for_timeout(sid_label.clone(), side, landed, desired);
    quarantined_exclusions.retain(|ex| ex.slot_id != sid_label);
    quarantined_exclusions.push(exclusion.clone());
    if let Some(ref sid) = slot_id {
        if let Some(slot) = runtime.slots.get_mut(sid) {
            slot.status = DockSlotStatus::Quarantined;
            slot.last_error = Some("move_timed_out".into());
        }
    }
    runtime.schedule_quarantine_check(now + QUARANTINE_RECONCILE_INTERVAL);
    out.actions.push(DockDispatchAction::MoveQuarantined {
        slot_id,
        tx_id,
        hwnd,
        exclusion,
    });
    out.state_changed = true;
}
