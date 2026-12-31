//! Dock transaction coordinator (WP-2): PendingMoveQueue-serialized Attach,
//! Retry, Detach, Rollback, and Disable, quarantine reconciliation, three-way
//! identity handling, and stale-generation transaction settlement.

use super::{DockRuntime, DockSlotStatus, OriginalWindowState, QUARANTINE_RECONCILE_INTERVAL};
use crate::core::dock::{
    quarantined_exclusion_from_observed, validate_dock_reservation_set, DockOwnershipRegistry,
    DockSide, MoveCompletion, MoveKind, ObservedWindowState, PendingMove, PendingMoveOutcome,
    QuarantinedExclusion, SlotDockReservation, DEFAULT_MOVE_MAX_ATTEMPTS,
    DEFAULT_VERIFY_INTERVAL_MS,
};
use crate::core::engine_core::Rect;
use crate::platform::win32::{IdentityVerification, WindowIdentity};
use std::time::{Duration, Instant};

/// Action emitted by [`step_verifications`] for the caller (worker / Win32 adapter)
/// to execute asynchronously.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DockDispatchAction {
    /// Post an async Win32 placement or restoration for `mv` (initial or promoted from queue).
    DispatchMove(PendingMove),
    /// Post a corrective async Win32 placement for `tx_id` on `hwnd` at `next_outer`.
    RetryMove {
        tx_id: u64,
        hwnd: isize,
        next_outer: Rect,
    },
    /// An attach/relayout move settled (`Verified` or `ClampedByApp`) with its final landed rect.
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
    /// A detach or rollback restoration move settled and ownership/original state
    /// have been cleanly released.
    DetachCompleted {
        slot_id: Option<String>,
        hwnd: isize,
        kind: MoveKind,
    },
    /// A move timed out and entered quarantine; `exclusion` is `Some` only when
    /// the live window physically occupies its dock edge strip (zero phantom exclusions).
    MoveQuarantined {
        slot_id: Option<String>,
        tx_id: u64,
        hwnd: isize,
        layout_generation: u64,
        exclusion: Option<QuarantinedExclusion>,
    },
    /// A quarantined window reconciled to its full expected state; its exclusion is removed.
    QuarantineReconciled {
        slot_id: Option<String>,
        tx_id: u64,
        hwnd: isize,
    },
    /// A quarantined window reconciled to its expected state, but committing its
    /// reservation directly would conflict with the current committed/exclusion set;
    /// the worker should trigger a coordinated relayout (`plan_and_dispatch_relayout`).
    ReconcileRelayoutNeeded {
        slot_id: Option<String>,
        hwnd: isize,
    },
    /// A managed window was confirmed destroyed or replaced (`ConfirmedGoneOrReplaced`)
    /// and cleaned up.
    IdentityGone {
        slot_id: Option<String>,
        hwnd: isize,
        layout_generation: u64,
    },
    /// A queued move was cancelled before dispatch (e.g. `QueryFailure` or missing
    /// identity on a recycled HWND) so any pending coordinated relayout for
    /// `layout_generation` resolves cleanly instead of staying permanently pending.
    MoveCancelled {
        slot_id: Option<String>,
        tx_id: u64,
        hwnd: isize,
        layout_generation: u64,
    },
}

/// Summary returned by one [`step_verifications`] tick.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerificationStepResult {
    pub actions: Vec<DockDispatchAction>,
    pub state_changed: bool,
}

/// Enqueue a dock placement or restore move through [`PendingMoveQueue`] with an explicit
/// `apply_epoch` binding (`0` for non-Apply automatic/single moves).
#[allow(clippy::too_many_arguments)]
pub fn enqueue_slot_move_with_epoch(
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
    apply_epoch: u64,
    kind: MoveKind,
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
    .with_identity_epoch(identity_epoch)
    .with_apply_epoch(apply_epoch)
    .with_kind(kind);
    runtime.queue.enqueue(pm).cloned()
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
    kind: MoveKind,
    now: Instant,
) -> Option<PendingMove> {
    enqueue_slot_move_with_epoch(
        runtime,
        hwnd,
        origin_visible,
        desired_visible,
        initial_outer,
        expected_zoomed,
        expected_iconic,
        expected_topmost,
        layout_generation,
        identity_epoch,
        0,
        kind,
        now,
    )
}

/// Bind a window identity and capture [`OriginalWindowState`] ONCE for a slot
/// without dispatching a standalone uncoordinated move — callers immediately
/// dispatch coordinated placement through [`super::relayout::plan_and_dispatch_relayout`].
pub fn bind_slot_window(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    slot_id: &str,
    identity: WindowIdentity,
    original_state: OriginalWindowState,
    now: Instant,
) -> Result<u64, String> {
    if runtime.is_shutting_down() {
        return Err("shutdown_in_progress".into());
    }
    if !runtime.slots.contains_key(slot_id) {
        return Err(format!("unknown dock slot: {slot_id}"));
    }
    let hwnd = identity.hwnd;
    ownership.claim_tentative(hwnd, slot_id, false)?;

    let epoch = runtime
        .slots
        .get(slot_id)
        .filter(|s| s.attached_identity.as_ref() == Some(&identity) && s.identity_epoch != 0)
        .map(|s| s.identity_epoch)
        .unwrap_or_else(|| runtime.next_identity_epoch());

    runtime.capture_original_state_once(hwnd, epoch, original_state);
    runtime.record_transaction_identity(hwnd, epoch, slot_id.to_string(), identity.clone());

    if let Some(slot) = runtime.slots.get_mut(slot_id) {
        slot.attached_identity = Some(identity);
        slot.identity_epoch = epoch;
        if slot.status != DockSlotStatus::Quarantined {
            slot.status = DockSlotStatus::RelayoutInFlight;
        }
        slot.last_error = None;
        slot.last_programmatic_move_at = Some(now);
        slot.auto_reattach_suppressed = false;
        slot.startup_match_deadline = None;
    }
    runtime.mark_native_sync_dirty();
    Ok(epoch)
}

/// Serialized Attach for a slot: claims tentative ownership, captures
/// [`OriginalWindowState`] ONCE per managed lifecycle (preserving it across rapid
/// attach -> detach -> attach transitions), and enqueues the placement through
/// [`PendingMoveQueue`].
#[allow(clippy::too_many_arguments)]
pub fn attach_slot(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    slot_id: &str,
    identity: WindowIdentity,
    original_state: OriginalWindowState,
    desired_visible: Rect,
    initial_outer: Rect,
    expected_topmost: Option<bool>,
    now: Instant,
) -> Result<Option<PendingMove>, String> {
    if runtime.is_shutting_down() {
        return Err("shutdown_in_progress".into());
    }
    if !runtime.slots.contains_key(slot_id) {
        return Err(format!("unknown dock slot: {slot_id}"));
    }
    let hwnd = identity.hwnd;
    ownership.claim_tentative(hwnd, slot_id, false)?;

    // Preserve the existing identity epoch if re-attaching the exact same window
    // identity to this slot while prior transactions may still be active; only bump
    // on first attach or when the window identity actually changes (e.g. recycled HWND).
    let epoch = runtime
        .slots
        .get(slot_id)
        .filter(|s| s.attached_identity.as_ref() == Some(&identity) && s.identity_epoch != 0)
        .map(|s| s.identity_epoch)
        .unwrap_or_else(|| runtime.next_identity_epoch());

    runtime.capture_original_state_once(hwnd, epoch, original_state);
    runtime.record_transaction_identity(hwnd, epoch, slot_id.to_string(), identity.clone());

    if let Some(slot) = runtime.slots.get_mut(slot_id) {
        slot.attached_identity = Some(identity);
        slot.identity_epoch = epoch;
        if slot.status != DockSlotStatus::Quarantined {
            slot.status = DockSlotStatus::RelayoutInFlight;
        }
        slot.last_error = None;
        slot.last_programmatic_move_at = Some(now);
        slot.auto_reattach_suppressed = false;
        slot.startup_match_deadline = None;
    }
    runtime.mark_native_sync_dirty();

    let generation = runtime.layout_generation();
    let apply_epoch = runtime
        .pending_apply_slots
        .get(slot_id)
        .filter(|e| e.apply_epoch > 0 && e.apply_epoch == runtime.apply_epoch())
        .map(|e| e.apply_epoch)
        .unwrap_or(0);
    let dispatched = enqueue_slot_move_with_epoch(
        runtime,
        hwnd,
        original_state.visible_rect,
        desired_visible,
        initial_outer,
        Some(false),
        Some(false),
        expected_topmost,
        generation,
        epoch,
        apply_epoch,
        MoveKind::AttachOrRelayout,
        now,
    );
    if apply_epoch > 0 {
        let tx_id = dispatched
            .as_ref()
            .map(|m| m.tx_id)
            .or_else(|| runtime.queue.queued(hwnd).map(|m| m.tx_id));
        if let Some(tx_id) = tx_id {
            runtime.update_pending_apply_tx_for_epoch(slot_id, apply_epoch, tx_id);
        }
    }
    runtime.prune_superseded_in_flight();
    Ok(dispatched)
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
        MoveKind::AttachOrRelayout,
        now,
    );
    Ok(dispatched)
}

/// Serialized Detach or Rollback restoration for a slot: restores the window to
/// its preserved [`OriginalWindowState`] via [`PendingMoveQueue`]. Never bypasses
/// quarantine and never "force unmanages" a quarantined window.
///
/// For `reserve_space` slots, records the window's actual observed occupied edge
/// strip in `pending_restore_exclusions` so its geometry remains protected until
/// restoration verifies, enters quarantine, or is confirmed gone.
pub fn detach_slot_with_kind(
    runtime: &mut DockRuntime,
    slot_id: &str,
    raw_work_area: Rect,
    current_visible: Rect,
    kind: MoveKind,
    now: Instant,
) -> Result<Option<PendingMove>, String> {
    let (hwnd, identity_epoch, identity, side, reserve_space, orig) = {
        let slot = runtime
            .slots
            .get(slot_id)
            .ok_or_else(|| format!("unknown dock slot: {slot_id}"))?;
        let hwnd = slot
            .attached_hwnd()
            .ok_or_else(|| format!("dock slot {slot_id} has no attached window"))?;
        let orig = runtime
            .original_state(hwnd, slot.identity_epoch)
            .copied()
            .unwrap_or_else(|| {
                OriginalWindowState::from_visible_rect(current_visible, false, false, false)
            });
        (
            hwnd,
            slot.identity_epoch,
            slot.attached_identity.clone(),
            slot.side,
            slot.reserve_space,
            orig,
        )
    };
    if let Some(id) = identity {
        runtime.record_transaction_identity(hwnd, identity_epoch, slot_id.to_string(), id);
    }
    if reserve_space {
        let strip = occupied_strip_for_slot(runtime, slot_id, side, raw_work_area, current_visible);
        if let Some(ex) = quarantined_exclusion_from_observed(
            slot_id.to_string(),
            side,
            raw_work_area,
            current_visible,
            strip,
        ) {
            runtime.occupied_exclusions.insert(slot_id.to_string(), ex);
        }
    }
    // Transfer protection cleanly for this slot from `in_flight_by_gen` to
    // `occupied_exclusions` without pruning other slots in an active/draining relayout.
    if let Some(slot) = runtime.slots.get_mut(slot_id) {
        slot.last_landed_generation = None;
    }
    let gens: Vec<u64> = runtime.in_flight_by_gen.keys().copied().collect();
    for g in gens {
        runtime.prune_in_flight_slot(g, slot_id);
    }
    // Detach/rollback uses layout_generation 0 (single-window restore).
    let apply_epoch = runtime
        .pending_apply_removals
        .get(slot_id)
        .filter(|e| e.apply_epoch > 0 && e.apply_epoch == runtime.apply_epoch())
        .map(|e| e.apply_epoch)
        .or_else(|| {
            runtime
                .pending_apply_slots
                .get(slot_id)
                .filter(|e| e.apply_epoch > 0 && e.apply_epoch == runtime.apply_epoch())
                .map(|e| e.apply_epoch)
        })
        .unwrap_or(0);
    let dispatched = enqueue_slot_move_with_epoch(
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
        apply_epoch,
        kind,
        now,
    );
    if apply_epoch > 0 {
        let tx_id = dispatched
            .as_ref()
            .map(|m| m.tx_id)
            .or_else(|| runtime.queue.queued(hwnd).map(|m| m.tx_id));
        if let Some(tx_id) = tx_id {
            runtime.update_pending_apply_tx_for_epoch(slot_id, apply_epoch, tx_id);
        }
    }
    runtime.mark_native_sync_dirty();
    runtime.refresh_tiling_deferred(raw_work_area);
    Ok(dispatched)
}

/// Serialized Detach for a slot (restores preserved [`OriginalWindowState`] via
/// `PendingMoveQueue` and releases ownership once verified).
pub fn detach_slot(
    runtime: &mut DockRuntime,
    slot_id: &str,
    raw_work_area: Rect,
    current_visible: Rect,
    now: Instant,
) -> Result<Option<PendingMove>, String> {
    detach_slot_with_kind(
        runtime,
        slot_id,
        raw_work_area,
        current_visible,
        MoveKind::DetachRestore,
        now,
    )
}

/// Serialized DetachRestore for a committed Stage 2 relative binding (companion slot or
/// `MakeRoomTarget` anchor): verifies full 5-field [`WindowIdentity`] BEFORE dispatching
/// any restore move, then enqueues a verified restore move targeting the window's captured
/// [`OriginalWindowState`] through [`PendingMoveQueue`] without releasing ownership or
/// settling pending Apply removals until restoration verifies or the window is confirmed
/// `ConfirmedGoneOrReplaced`.
///
/// - `Match`: enqueues `MoveKind::DetachRestore` and returns the active move (if promoted
///   immediately) for Win32 dispatch.
/// - `ConfirmedGoneOrReplaced`: never dispatches to a recycled HWND; cleans up the binding,
///   releases ownership (unless held by a newer attachment), and settles any pending Apply
///   removal cleanly.
/// - `QueryFailure`: enqueues `MoveKind::DetachRestore` so `step_verifications` retries
///   identity verification and reaches a valid terminal state, returning `None` so the caller
///   never dispatches a blind Win32 write on an unverified HWND.
pub fn detach_relative_binding<FId>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    binding_id: &str,
    current_visible: Rect,
    apply_epoch: u64,
    verify_identity: FId,
    now: Instant,
) -> Option<PendingMove>
where
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
{
    detach_relative_binding_with_restore_rect(
        runtime,
        ownership,
        binding_id,
        current_visible,
        None,
        apply_epoch,
        verify_identity,
        now,
    )
}

/// Like [`detach_relative_binding`], with an optional `restore_rect_override`
/// (e.g. `saved_floating_rect` when `remember_floating_rect` is enabled on a slot).
#[allow(clippy::too_many_arguments)]
pub fn detach_relative_binding_with_restore_rect<FId>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    binding_id: &str,
    current_visible: Rect,
    restore_rect_override: Option<Rect>,
    apply_epoch: u64,
    mut verify_identity: FId,
    now: Instant,
) -> Option<PendingMove>
where
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
{
    let binding = runtime.relative_bindings.get(binding_id)?.clone();
    runtime.active_relative_movesize_hwnds.remove(&binding.hwnd);
    // Observe-mode anchors are tracked for WinEvent notifications only — they are never
    // owned in `DockOwnershipRegistry` and must NEVER be moved or restored on removal.
    let is_unowned_observe_anchor = binding.owner_key.is_anchor_group()
        && !ownership.is_dock_protected(binding.hwnd)
        && runtime
            .original_state(binding.hwnd, binding.identity_epoch)
            .is_none();
    if is_unowned_observe_anchor {
        runtime.relative_bindings.remove(binding_id);
        runtime.relative_occupancy.remove(binding_id);
        runtime.make_room_accepted_envelopes.remove(binding_id);
        runtime.pending_observe_bindings.remove(binding_id);
        if apply_epoch > 0 {
            if let crate::core::dock::DockOwnerKey::AnchorGroup(ref aid) = binding.owner_key {
                let _ = runtime.settle_pending_apply_anchor_removal(aid, apply_epoch, 0);
            }
        }
        runtime.mark_native_sync_dirty();
        return None;
    }
    if runtime.is_hwnd_restoring(binding.hwnd) {
        return None;
    }

    let id_check = verify_identity(&binding.identity);
    if id_check == IdentityVerification::ConfirmedGoneOrReplaced {
        runtime.relative_bindings.remove(binding_id);
        runtime.relative_occupancy.remove(binding_id);
        runtime.make_room_accepted_envelopes.remove(binding_id);
        if runtime
            .manual_relative_companion_identities
            .get(binding_id)
            .is_some_and(|(_, id)| id == &binding.identity)
        {
            runtime
                .manual_relative_companion_identities
                .remove(binding_id);
        }
        if runtime
            .manual_anchor_identities
            .get(binding_id)
            .is_some_and(|(_, id)| id == &binding.identity)
        {
            runtime.manual_anchor_identities.remove(binding_id);
        }
        runtime.take_original_state(binding.hwnd, binding.identity_epoch);
        let _ = runtime
            .queue
            .clear_suspended_if_gone(binding.hwnd, binding.identity_epoch);
        let held_by_newer = runtime.slots.values().any(|s| {
            s.attached_hwnd() == Some(binding.hwnd) && s.identity_epoch != binding.identity_epoch
        }) || runtime
            .relative_bindings
            .values()
            .any(|b| b.hwnd == binding.hwnd && b.identity_epoch != binding.identity_epoch);
        if !held_by_newer {
            ownership.release_owner(&binding.owner_key);
        }
        if apply_epoch > 0 {
            match &binding.owner_key {
                crate::core::dock::DockOwnerKey::Slot(sid) => {
                    let _ = runtime.settle_pending_apply_removal(sid, apply_epoch, 0);
                }
                crate::core::dock::DockOwnerKey::AnchorGroup(aid) => {
                    let _ = runtime.settle_pending_apply_anchor_removal(aid, apply_epoch, 0);
                }
            }
        }
        runtime.mark_native_sync_dirty();
        return None;
    }

    let orig = runtime
        .original_state(binding.hwnd, binding.identity_epoch)
        .copied();
    let target_rect = restore_rect_override
        .or_else(|| orig.map(|o| o.visible_rect))
        .unwrap_or(current_visible);
    let expected_zoomed = orig.map(|o| o.was_zoomed).or(Some(false));
    let expected_iconic = orig.map(|o| o.was_iconic).or(Some(false));
    let expected_topmost = orig.map(|o| o.was_topmost);
    let tx_id = runtime.next_tx_id();
    let mv = PendingMove::new(
        tx_id,
        binding.hwnd,
        current_visible,
        target_rect,
        target_rect,
        now,
        crate::core::dock::DEFAULT_MOVE_MAX_ATTEMPTS,
    )
    .with_kind(MoveKind::DetachRestore)
    .with_expected_state(expected_zoomed, expected_iconic, expected_topmost)
    .with_layout_generation(0)
    .with_identity_epoch(binding.identity_epoch)
    .with_apply_epoch(apply_epoch);

    runtime.record_transaction_identity(
        binding.hwnd,
        binding.identity_epoch,
        binding_id.to_string(),
        binding.identity.clone(),
    );
    let dispatched = runtime.queue.enqueue(mv).cloned();
    if apply_epoch > 0 {
        let bound_tx_id = dispatched
            .as_ref()
            .map(|m| m.tx_id)
            .or_else(|| runtime.queue.queued(binding.hwnd).map(|m| m.tx_id))
            .unwrap_or(tx_id);
        match &binding.owner_key {
            crate::core::dock::DockOwnerKey::Slot(sid) => {
                runtime.update_pending_apply_tx_for_epoch(sid, apply_epoch, bound_tx_id);
            }
            crate::core::dock::DockOwnerKey::AnchorGroup(aid) => {
                runtime.update_pending_apply_anchor_tx_for_epoch(aid, apply_epoch, bound_tx_id);
            }
        }
    }
    runtime.mark_native_sync_dirty();
    if id_check == IdentityVerification::QueryFailure {
        // Defer Win32 dispatch until `step_verifications` re-verifies 5-field identity.
        return None;
    }
    dispatched
}

/// Drain `runtime.pending_topmost_clears` and route every topmost removal through
/// full 5-field `WindowIdentity` verification and `PendingMoveQueue` transaction
/// settlement (`MoveKind::ClearTopmost`, `expected_topmost: Some(false)`):
/// - `ConfirmedGoneOrReplaced`: dropped safely without touching any recycled HWND.
/// - `QueryFailure`: enqueued into `PendingMoveQueue` with recorded transaction
///   identity, but NOT returned for immediate Win32 dispatch until `step_verifications`
///   re-verifies full 5-field identity.
/// - `Match`: enqueued and returned (when promoted to active) for async dispatch.
pub fn flush_pending_topmost_clears<FId>(
    runtime: &mut DockRuntime,
    mut verify_identity: FId,
    now: Instant,
) -> Vec<PendingMove>
where
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
{
    let mut dispatched = Vec::new();
    for entry in runtime.take_pending_topmost_clears() {
        let id_check = verify_identity(&entry.identity);
        if id_check == IdentityVerification::ConfirmedGoneOrReplaced {
            continue;
        }
        let hwnd = entry.identity.hwnd;
        let tx_id = runtime.next_tx_id();
        let mv = PendingMove::new(
            tx_id,
            hwnd,
            Rect::default(),
            Rect::default(),
            Rect::default(),
            now,
            crate::core::dock::DEFAULT_MOVE_MAX_ATTEMPTS,
        )
        .with_kind(MoveKind::ClearTopmost)
        .with_expected_state(None, None, Some(false))
        .with_layout_generation(0)
        .with_identity_epoch(entry.identity_epoch);
        runtime.record_transaction_identity(
            hwnd,
            entry.identity_epoch,
            entry.slot_id,
            entry.identity,
        );
        let promoted = runtime.queue.enqueue(mv).cloned();
        if id_check == IdentityVerification::Match {
            if let Some(active_mv) = promoted {
                dispatched.push(active_mv);
            }
        }
    }
    dispatched
}

/// Serialized Disable for all attached dock slots: enqueues a restore move for
/// every attached slot through [`PendingMoveQueue`] (zero quarantine bypasses).
pub fn disable_all_slots(
    runtime: &mut DockRuntime,
    raw_work_area: Rect,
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
        if let Ok(Some(mv)) = detach_slot(runtime, &slot_id, raw_work_area, current, now) {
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
///   original state if the slot still holds that epoch, prunes any in-flight/committed
///   reservations and [`QuarantinedExclusion`] for that slot, and refreshes
///   `tiling_deferred_for_relayout`. Returns `true` when state changed.
pub fn handle_identity_verification(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    raw_work_area: Rect,
    hwnd: isize,
    identity_epoch: u64,
    result: IdentityVerification,
) -> bool {
    handle_identity_verification_with_tx_meta(
        runtime,
        ownership,
        raw_work_area,
        hwnd,
        identity_epoch,
        result,
        None,
    )
}

fn handle_identity_verification_with_tx_meta(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    raw_work_area: Rect,
    hwnd: isize,
    identity_epoch: u64,
    result: IdentityVerification,
    fallback_tx_meta: Option<(u64, u64)>,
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
            let queue_tx_meta = runtime
                .queue
                .active(hwnd)
                .filter(|m| m.identity_epoch == identity_epoch)
                .map(|m| (m.tx_id, m.apply_epoch))
                .or_else(|| {
                    runtime
                        .queue
                        .quarantine(hwnd)
                        .filter(|q| q.identity_epoch == identity_epoch)
                        .map(|q| (q.tx_id, runtime.apply_epoch))
                })
                .or_else(|| {
                    runtime
                        .queue
                        .queued(hwnd)
                        .filter(|m| m.identity_epoch == identity_epoch)
                        .map(|m| (m.tx_id, m.apply_epoch))
                });
            let queue_cleared = queue_tx_meta
                .map(|(tx_id, _)| {
                    runtime
                        .queue
                        .clear_if_identity_gone_scoped(hwnd, tx_id, identity_epoch, false)
                })
                .unwrap_or(false);
            let matching_tx_meta = queue_tx_meta.or(fallback_tx_meta);
            let old_tx_slot_id = runtime
                .transaction_identities
                .remove(&(hwnd, identity_epoch))
                .map(|(sid, _)| sid);
            runtime.take_original_state(hwnd, identity_epoch);

            let mut slot_cleared = false;
            let mut cleared_slot_ids = Vec::new();
            for slot in runtime.slots.values_mut() {
                if slot.attached_hwnd() == Some(hwnd) && slot.identity_epoch == identity_epoch {
                    slot.attached_identity = None;
                    slot.bound_target = None;
                    slot.last_landed_rect = None;
                    slot.last_landed_generation = None;
                    slot.status = DockSlotStatus::Watching;
                    slot.last_error = None;
                    slot.clear_movesize_tracking();
                    slot.pending_visibility = None;
                    cleared_slot_ids.push(slot.slot_id.clone());
                    slot_cleared = true;
                }
            }
            let cleared_relative_ids: Vec<String> = runtime
                .relative_bindings
                .iter()
                .filter(|(_, b)| b.hwnd == hwnd && b.identity_epoch == identity_epoch)
                .map(|(id, _)| id.clone())
                .collect();
            let vis_gone_slots: Vec<String> = runtime
                .visibility_tokens
                .iter()
                .filter(|(_, t)| t.hwnd == hwnd && t.identity_epoch == identity_epoch)
                .map(|(sid, _)| sid.clone())
                .collect();
            for sid in vis_gone_slots {
                super::group_tx::visibility::on_visibility_identity_gone(runtime, &sid, hwnd);
            }
            for rid in &cleared_relative_ids {
                runtime.relative_bindings.remove(rid);
                runtime.relative_occupancy.remove(rid);
                runtime.make_room_accepted_envelopes.remove(rid);
                if let Some((tx_id, apply_epoch)) = matching_tx_meta {
                    let _ = runtime.settle_pending_apply_removal(rid, apply_epoch, tx_id);
                    let _ = runtime.settle_pending_apply_anchor_removal(rid, apply_epoch, tx_id);
                }
            }
            if !cleared_relative_ids.is_empty()
                && !runtime.relative_bindings.values().any(|b| b.hwnd == hwnd)
            {
                runtime.active_relative_movesize_hwnds.remove(&hwnd);
            }
            if slot_cleared || !cleared_relative_ids.is_empty() {
                runtime.mark_native_sync_dirty();
                let held_by_newer = runtime
                    .slots
                    .values()
                    .any(|s| s.attached_hwnd() == Some(hwnd))
                    || runtime.relative_bindings.values().any(|b| b.hwnd == hwnd);
                if !held_by_newer {
                    ownership.release_hwnd(hwnd);
                }
                for sid in &cleared_slot_ids {
                    runtime.occupied_exclusions.remove(sid);
                    runtime.committed_reservations.retain(|r| r.slot_id != *sid);
                    let gens: Vec<u64> = runtime.in_flight_by_gen.keys().copied().collect();
                    for g in gens {
                        runtime.prune_in_flight_slot(g, sid);
                    }
                    if let Some((tx_id, apply_epoch)) = matching_tx_meta {
                        let _ = runtime.settle_pending_apply_removal(sid, apply_epoch, tx_id);
                        runtime.fail_pending_apply_slot(sid, apply_epoch, tx_id);
                    }
                }
                runtime.refresh_tiling_deferred(raw_work_area);
            } else if let Some(ref sid) = old_tx_slot_id {
                // The slot already re-attached a newer identity epoch on this
                // recycled HWND: clear any stale exclusion/quarantine status
                // left behind by the destroyed epoch without disturbing the new one.
                if runtime.queue.quarantine(hwnd).is_none() {
                    runtime.occupied_exclusions.remove(sid);
                    if let Some(slot) = runtime.slots.get_mut(sid) {
                        if slot.attached_hwnd() == Some(hwnd)
                            && slot.identity_epoch != identity_epoch
                            && slot.status == DockSlotStatus::Quarantined
                        {
                            slot.status = DockSlotStatus::RelayoutInFlight;
                            slot.last_error = None;
                        }
                    }
                    runtime.refresh_tiling_deferred(raw_work_area);
                }
                let held_by_newer = runtime
                    .slots
                    .values()
                    .any(|s| s.attached_hwnd() == Some(hwnd))
                    || runtime.relative_bindings.values().any(|b| b.hwnd == hwnd)
                    || runtime.queue.active(hwnd).is_some()
                    || runtime.queue.queued(hwnd).is_some()
                    || runtime.queue.quarantine(hwnd).is_some()
                    || runtime.queue.is_suspended_pending_verify(hwnd);
                if !held_by_newer {
                    ownership.release_hwnd(hwnd);
                    runtime.mark_native_sync_dirty();
                }
            }
            runtime.prune_superseded_in_flight();
            runtime.prune_stale_transaction_identities();
            runtime.clear_quarantine_check_if_empty();
            queue_cleared || slot_cleared || !cleared_relative_ids.is_empty()
        }
    }
}

/// Evaluate one non-blocking verification tick for all active moves and
/// due quarantined HWNDs using the injected `observe` and `verify_identity` closures.
///
/// Designed to run headlessly in unit tests and against live Win32 queries in
/// the worker thread. Always advances `next_verify_at` / `next_quarantine_check_at`
/// past `now` on non-terminal paths (including persistent `QueryFailure`) so the
/// worker loop can never spin in a busy loop or starve commands.
pub fn step_verifications<FObs, FId>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    raw_work_area: Rect,
    now: Instant,
    mut observe: FObs,
    mut verify_identity: FId,
) -> VerificationStepResult
where
    FObs: FnMut(isize) -> Option<ObservedWindowState>,
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
{
    let mut out = VerificationStepResult::default();
    let verify_interval = Duration::from_millis(DEFAULT_VERIFY_INTERVAL_MS);

    // 1. Evaluate active moves.
    let active_hwnds = runtime.queue.active_hwnds();
    for hwnd in active_hwnds {
        let Some(active_snapshot) = runtime.queue.active(hwnd).cloned() else {
            continue;
        };
        if now < active_snapshot.next_verify_at && now < active_snapshot.deadline {
            continue;
        }

        let slot_meta = find_slot_for_hwnd_epoch(runtime, hwnd, active_snapshot.identity_epoch);
        let slot_id = slot_meta.as_ref().map(|(id, _)| id.clone());

        // Check identity first if a slot/transaction holds this HWND + epoch.
        if let Some((_, Some(identity))) = slot_meta.as_ref() {
            let id_res = verify_identity(identity);
            match id_res {
                IdentityVerification::Match => {
                    if active_snapshot.awaiting_dispatch {
                        let origin = observe(hwnd)
                            .map(|o| o.visible)
                            .unwrap_or(active_snapshot.desired_visible);
                        if let Some(m) = runtime.queue.active_mut(hwnd) {
                            m.rebase_for_dispatch(origin, now);
                            m.awaiting_dispatch = false;
                            let mv = m.clone();
                            out.actions.push(DockDispatchAction::DispatchMove(mv));
                            out.state_changed = true;
                        }
                        continue;
                    }
                }
                IdentityVerification::ConfirmedGoneOrReplaced => {
                    complete_identity_gone(
                        runtime,
                        ownership,
                        raw_work_area,
                        slot_id,
                        hwnd,
                        active_snapshot.identity_epoch,
                        active_snapshot.layout_generation,
                        Some((active_snapshot.tx_id, active_snapshot.apply_epoch)),
                        &mut observe,
                        &mut verify_identity,
                        now,
                        &mut out,
                    );
                    continue;
                }
                IdentityVerification::QueryFailure => {
                    // Fail closed AND advance timer (or cancel/quarantine at deadline) so
                    // persistent QueryFailure never causes an infinite busy loop.
                    let _ = handle_identity_verification(
                        runtime,
                        ownership,
                        raw_work_area,
                        hwnd,
                        active_snapshot.identity_epoch,
                        id_res,
                    );
                    if now >= active_snapshot.deadline {
                        if active_snapshot.awaiting_dispatch {
                            let _ = runtime.queue.clear_if_identity_gone_scoped(
                                hwnd,
                                active_snapshot.tx_id,
                                active_snapshot.identity_epoch,
                                false,
                            );
                            runtime.prune_superseded_in_flight();
                            runtime.prune_stale_transaction_identities();
                            out.actions.push(DockDispatchAction::MoveCancelled {
                                slot_id,
                                tx_id: active_snapshot.tx_id,
                                hwnd,
                                layout_generation: active_snapshot.layout_generation,
                            });
                            out.state_changed = true;
                        } else {
                            let observed_rect = observe(hwnd).map(|o| o.visible);
                            timeout_active_move(
                                runtime,
                                raw_work_area,
                                &slot_meta,
                                &active_snapshot,
                                observed_rect,
                                now,
                                &mut out,
                            );
                        }
                    } else if let Some(m) = runtime.queue.active_mut(hwnd) {
                        m.next_verify_at = (now + verify_interval).min(m.deadline);
                    }
                    continue;
                }
            }
        } else if active_snapshot.awaiting_dispatch {
            // Never dispatch or evaluate an awaiting_dispatch move without a verifiable identity.
            let _ = runtime.queue.clear_if_identity_gone_scoped(
                hwnd,
                active_snapshot.tx_id,
                active_snapshot.identity_epoch,
                false,
            );
            runtime.prune_superseded_in_flight();
            runtime.prune_stale_transaction_identities();
            out.actions.push(DockDispatchAction::MoveCancelled {
                slot_id,
                tx_id: active_snapshot.tx_id,
                hwnd,
                layout_generation: active_snapshot.layout_generation,
            });
            out.state_changed = true;
            continue;
        }

        let Some(observed) = observe(hwnd) else {
            // Transient observation failure: fail closed and advance timer until
            // deadline or ConfirmedGoneOrReplaced.
            if now >= active_snapshot.deadline {
                timeout_active_move(
                    runtime,
                    raw_work_area,
                    &slot_meta,
                    &active_snapshot,
                    None,
                    now,
                    &mut out,
                );
            } else if let Some(m) = runtime.queue.active_mut(hwnd) {
                m.next_verify_at = (now + verify_interval).min(m.deadline);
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
                if let Some(ref sid) = slot_id {
                    if let Some(slot) = runtime.slots.get_mut(sid) {
                        slot.last_programmatic_move_at = Some(now);
                    }
                }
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
                let promoted = runtime
                    .queue
                    .finish_active(
                        hwnd,
                        active_snapshot.tx_id,
                        MoveCompletion::Settled,
                        landed,
                        now,
                    )
                    .cloned();

                if active_snapshot.kind == MoveKind::ClearTopmost {
                    if let Some(next_mv) = promoted {
                        out.actions.push(DockDispatchAction::DispatchMove(next_mv));
                    }
                    runtime.prune_stale_transaction_identities();
                    out.state_changed = true;
                } else if active_snapshot.kind.is_visibility_follow() {
                    let vis_slot_id = slot_id.clone().or_else(|| {
                        runtime
                            .visibility_tokens
                            .iter()
                            .find(|(_, t)| {
                                t.hwnd == hwnd && t.identity_epoch == active_snapshot.identity_epoch
                            })
                            .map(|(sid, _)| sid.clone())
                    });
                    if let Some(ref sid) = vis_slot_id {
                        let desired_restore = if runtime.is_shutting_down() {
                            Rect {
                                x: 0,
                                y: 0,
                                w: 0,
                                h: 0,
                            }
                        } else {
                            runtime
                                .relative_occupancy
                                .get(sid)
                                .and_then(|o| o.committed_rect)
                                .unwrap_or(active_snapshot.desired_visible)
                        };
                        let action = super::group_tx::visibility::on_visibility_move_settled(
                            runtime,
                            sid,
                            hwnd,
                            active_snapshot.identity_epoch,
                            active_snapshot.tx_id,
                            observed,
                            desired_restore,
                            active_snapshot.expected_topmost,
                            now,
                        );
                        if let super::group_tx::visibility::VisibilityFollowAction::DispatchMinimize(mv)
                        | super::group_tx::visibility::VisibilityFollowAction::DispatchRestore(mv) =
                            action
                        {
                            out.actions.push(DockDispatchAction::DispatchMove(mv));
                        }
                    }
                    if let Some(next_mv) = promoted {
                        out.actions.push(DockDispatchAction::DispatchMove(next_mv));
                    }
                    runtime.prune_superseded_in_flight();
                    runtime.prune_stale_transaction_identities();
                    out.state_changed = true;
                } else if active_snapshot.kind.is_restore() {
                    if !clamped || promoted.is_some() {
                        complete_restore_settlement(
                            runtime,
                            ownership,
                            raw_work_area,
                            slot_id,
                            hwnd,
                            active_snapshot.identity_epoch,
                            active_snapshot.apply_epoch,
                            active_snapshot.tx_id,
                            active_snapshot.kind,
                            clamped,
                            landed,
                            promoted.map_or(
                                PromotedMoveDispatch::None,
                                PromotedMoveDispatch::DispatchNow,
                            ),
                            &mut out,
                        );
                    } else {
                        // OriginalWindowState: NEVER release ownership or drop
                        // OriginalWindowState; retain exact occupied geometry protection
                        // from the observed landed rect and mark the slot Degraded.
                        let (side, occupied_strip) = match slot_id.as_deref() {
                            Some(sid) => {
                                let side = runtime
                                    .slots
                                    .get(sid)
                                    .map(|s| s.side)
                                    .unwrap_or(DockSide::Right);
                                let strip = occupied_strip_for_slot(
                                    runtime,
                                    sid,
                                    side,
                                    raw_work_area,
                                    landed,
                                );
                                (side, strip)
                            }
                            None => (DockSide::Right, landed),
                        };
                        let sid_label = slot_id.clone().unwrap_or_else(|| format!("hwnd-{hwnd}"));
                        if let Some(ex) = quarantined_exclusion_from_observed(
                            sid_label.clone(),
                            side,
                            raw_work_area,
                            landed,
                            occupied_strip,
                        ) {
                            runtime.occupied_exclusions.insert(sid_label, ex);
                        } else {
                            runtime.occupied_exclusions.remove(&sid_label);
                        }
                        if let Some(ref sid) = slot_id {
                            if let Some(slot) = runtime.slots.get_mut(sid) {
                                if slot.attached_hwnd() == Some(hwnd)
                                    && slot.identity_epoch == active_snapshot.identity_epoch
                                {
                                    slot.last_landed_rect = Some(landed);
                                    slot.status = DockSlotStatus::Degraded;
                                    slot.last_error = Some("restore_clamped_by_app".into());
                                }
                            }
                        }
                        if let Some(ref sid) = slot_id {
                            runtime.fail_pending_apply_slot(
                                sid,
                                active_snapshot.apply_epoch,
                                active_snapshot.tx_id,
                            );
                        }
                        runtime.prune_superseded_in_flight();
                        runtime.prune_stale_transaction_identities();
                        runtime.refresh_tiling_deferred(raw_work_area);
                        out.actions.push(DockDispatchAction::MoveSettled {
                            slot_id,
                            tx_id: active_snapshot.tx_id,
                            hwnd,
                            layout_generation: active_snapshot.layout_generation,
                            landed,
                            clamped: true,
                            stale_generation: false,
                        });
                        out.state_changed = true;
                    }
                } else {
                    complete_non_restore_settlement(
                        runtime,
                        raw_work_area,
                        slot_id,
                        hwnd,
                        active_snapshot.apply_epoch,
                        active_snapshot.tx_id,
                        active_snapshot.layout_generation,
                        landed,
                        clamped,
                        promoted,
                        &mut out,
                    );
                }
            }
            PendingMoveOutcome::TimedOut { landed } => {
                timeout_active_move(
                    runtime,
                    raw_work_area,
                    &slot_meta,
                    &active_snapshot,
                    Some(landed),
                    now,
                    &mut out,
                );
            }
        }
    }

    // 2. Reconcile quarantined HWNDs ONLY when quarantine check is due.
    if runtime.quarantine_check_due(now) {
        let quarantined_hwnds = runtime.queue.quarantined_hwnds();
        for hwnd in quarantined_hwnds {
            let Some(quar) = runtime.queue.quarantine(hwnd) else {
                continue;
            };
            let slot_meta = find_slot_for_hwnd_epoch(runtime, hwnd, quar.identity_epoch);
            let slot_id = slot_meta.as_ref().map(|(id, _)| id.clone());
            if let Some((_, Some(identity))) = slot_meta.as_ref() {
                let id_res = verify_identity(identity);
                match id_res {
                    IdentityVerification::Match => {}
                    IdentityVerification::ConfirmedGoneOrReplaced => {
                        complete_identity_gone(
                            runtime,
                            ownership,
                            raw_work_area,
                            slot_id,
                            hwnd,
                            quar.identity_epoch,
                            0,
                            Some((quar.tx_id, runtime.apply_epoch)),
                            &mut observe,
                            &mut verify_identity,
                            now,
                            &mut out,
                        );
                        continue;
                    }
                    IdentityVerification::QueryFailure => {
                        let _ = handle_identity_verification(
                            runtime,
                            ownership,
                            raw_work_area,
                            hwnd,
                            quar.identity_epoch,
                            id_res,
                        );
                        continue;
                    }
                }
            }
            let Some(observed) = observe(hwnd) else {
                continue;
            };
            if quar.observed_state_matches(observed) {
                let promoted = runtime
                    .queue
                    .reconcile_quarantined_observed(hwnd, quar.tx_id, observed, now)
                    .cloned();
                if quar.kind == MoveKind::ClearTopmost {
                    if let Some(next_mv) = promoted {
                        out.actions.push(DockDispatchAction::DispatchMove(next_mv));
                    }
                    runtime.prune_stale_transaction_identities();
                    out.state_changed = true;
                } else if quar.kind.is_restore() {
                    if let Some(ref sid) = slot_id {
                        runtime.occupied_exclusions.remove(sid);
                    }
                    complete_restore_settlement(
                        runtime,
                        ownership,
                        raw_work_area,
                        slot_id.clone(),
                        hwnd,
                        quar.identity_epoch,
                        0,
                        quar.tx_id,
                        quar.kind,
                        false,
                        observed.visible,
                        promoted.map_or(
                            PromotedMoveDispatch::None,
                            PromotedMoveDispatch::DispatchNow,
                        ),
                        &mut out,
                    );
                    out.actions.push(DockDispatchAction::QuarantineReconciled {
                        slot_id,
                        tx_id: quar.tx_id,
                        hwnd,
                    });
                } else {
                    let mut needs_reconcile_relayout = false;
                    if let Some(ref sid) = slot_id {
                        let slot_info = runtime.slots.get(sid).map(|s| (s.side, s.reserve_space));
                        if let Some((slot_side, reserve_space)) = slot_info {
                            if promoted.is_some() {
                                runtime.occupied_exclusions.remove(sid);
                                if let Some(slot) = runtime.slots.get_mut(sid) {
                                    slot.status = DockSlotStatus::RelayoutInFlight;
                                    slot.last_landed_rect = Some(observed.visible);
                                    slot.last_error = None;
                                }
                            } else if reserve_space {
                                let strip = occupied_strip_for_slot(
                                    runtime,
                                    sid,
                                    slot_side,
                                    raw_work_area,
                                    observed.visible,
                                );
                                match quarantined_exclusion_from_observed(
                                    sid.clone(),
                                    slot_side,
                                    raw_work_area,
                                    observed.visible,
                                    strip,
                                ) {
                                    Some(ex) => {
                                        let new_res = SlotDockReservation {
                                            slot_id: sid.clone(),
                                            side: ex.side,
                                            extent_px: ex.extent_px,
                                            gap_px: 0,
                                        };
                                        let mut entries: Vec<(SlotDockReservation, Rect)> = runtime
                                            .committed_reservations
                                            .iter()
                                            .filter(|r| r.slot_id != *sid)
                                            .map(|r| {
                                                let landed = runtime
                                                    .slots
                                                    .get(&r.slot_id)
                                                    .and_then(|s| s.last_landed_rect)
                                                    .unwrap_or_else(|| {
                                                        reservation_strip_rect(raw_work_area, r)
                                                    });
                                                (r.clone(), landed)
                                            })
                                            .collect();
                                        entries.push((new_res.clone(), observed.visible));
                                        let remaining_exclusions: Vec<QuarantinedExclusion> =
                                            runtime
                                                .active_exclusions_vec()
                                                .into_iter()
                                                .filter(|e| e.slot_id != *sid)
                                                .collect();
                                        if validate_dock_reservation_set(
                                            raw_work_area,
                                            &entries,
                                            &remaining_exclusions,
                                        )
                                        .is_ok()
                                        {
                                            runtime.occupied_exclusions.remove(sid);
                                            runtime
                                                .committed_reservations
                                                .retain(|r| r.slot_id != *sid);
                                            runtime.committed_reservations.push(new_res);
                                            if let Some(slot) = runtime.slots.get_mut(sid) {
                                                slot.status = DockSlotStatus::Attached;
                                                slot.last_landed_rect = Some(observed.visible);
                                                slot.last_error = None;
                                            }
                                        } else {
                                            // Keep occupied edge protected and request coordinated relayout.
                                            runtime.occupied_exclusions.insert(sid.clone(), ex);
                                            if let Some(slot) = runtime.slots.get_mut(sid) {
                                                slot.status = DockSlotStatus::RelayoutInFlight;
                                                slot.last_landed_rect = Some(observed.visible);
                                                slot.last_error = None;
                                            }
                                            needs_reconcile_relayout = true;
                                        }
                                    }
                                    None => {
                                        runtime.occupied_exclusions.remove(sid);
                                        runtime
                                            .committed_reservations
                                            .retain(|r| r.slot_id != *sid);
                                        if let Some(slot) = runtime.slots.get_mut(sid) {
                                            slot.status = DockSlotStatus::Attached;
                                            slot.last_landed_rect = Some(observed.visible);
                                            slot.last_error = None;
                                        }
                                    }
                                }
                            } else {
                                runtime.occupied_exclusions.remove(sid);
                                if let Some(slot) = runtime.slots.get_mut(sid) {
                                    slot.status = DockSlotStatus::Attached;
                                    slot.last_landed_rect = Some(observed.visible);
                                    slot.last_error = None;
                                }
                            }
                        } else {
                            runtime.occupied_exclusions.remove(sid);
                        }
                    }
                    runtime.prune_stale_transaction_identities();
                    runtime.refresh_tiling_deferred(raw_work_area);
                    out.actions.push(DockDispatchAction::QuarantineReconciled {
                        slot_id: slot_id.clone(),
                        tx_id: quar.tx_id,
                        hwnd,
                    });
                    if needs_reconcile_relayout {
                        out.actions
                            .push(DockDispatchAction::ReconcileRelayoutNeeded { slot_id, hwnd });
                    }
                    if let Some(next_mv) = promoted {
                        out.actions.push(DockDispatchAction::DispatchMove(next_mv));
                    }
                    out.state_changed = true;
                }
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

/// Controls how `complete_restore_settlement` handles a promoted follow-up move.
pub(crate) enum PromotedMoveDispatch {
    /// Emit `DockDispatchAction::DispatchMove(next_mv)` immediately.
    DispatchNow(PendingMove),
    /// Caller verifies the promoted move's identity before dispatching (e.g. post-resume).
    CallerVerifies { kind: MoveKind, identity_epoch: u64 },
    /// No promoted follow-up move.
    None,
}

/// Complete coordinator-level bookkeeping for a settled non-restore move
/// (used by both normal `step_verifications` and post-resume reconciliation).
#[allow(clippy::too_many_arguments)]
pub(crate) fn complete_non_restore_settlement(
    runtime: &mut DockRuntime,
    raw_work_area: Rect,
    slot_id: Option<String>,
    hwnd: isize,
    apply_epoch: u64,
    tx_id: u64,
    layout_generation: u64,
    landed: Rect,
    clamped: bool,
    promoted: Option<PendingMove>,
    out: &mut VerificationStepResult,
) {
    let current_gen = runtime.layout_generation();
    let stale_generation = layout_generation > 0 && layout_generation < current_gen;
    if let Some(ref sid) = slot_id {
        if let Some(slot) = runtime.slots.get_mut(sid) {
            slot.last_landed_rect = Some(landed);
            if layout_generation > 0 {
                slot.last_landed_generation = Some(layout_generation);
            }
            if !stale_generation && slot.status != DockSlotStatus::Quarantined {
                slot.status = if clamped {
                    DockSlotStatus::Degraded
                } else {
                    DockSlotStatus::Attached
                };
            }
        }
        if !stale_generation && runtime.queue.quarantine(hwnd).is_none() {
            // Verified non-restore settlement resolves any prior clamped-restore
            // occupied exclusion for this slot (geometry protection continues via
            // `committed_reservations` / `in_flight_by_gen` and unblocks relayout).
            runtime.occupied_exclusions.remove(sid);
        }
        if stale_generation && clamped {
            let side = runtime
                .slots
                .get(sid)
                .map(|s| s.side)
                .unwrap_or(DockSide::Right);
            let extent_px = match side {
                DockSide::Left | DockSide::Right => landed.w,
                DockSide::Top | DockSide::Bottom => landed.h,
            };
            runtime.update_in_flight_extent(layout_generation, sid, extent_px);
        }
    }
    if let Some(ref sid) = slot_id {
        if !stale_generation {
            if layout_generation == 0 {
                // Stage 2 group moves are promoted atomically ONLY when the
                // entire `ActiveGroupTransaction` commits — never promote an
                // individual Relative slot early from `step_verifications` or
                // post-resume reconciliation.
                if !runtime.is_tracked_by_active_group_tx(hwnd, tx_id) {
                    let _ = runtime.settle_pending_apply_slot(sid, apply_epoch, tx_id);
                }
            } else if let Some(active) = runtime.active_relayout.as_mut() {
                if active.generation == layout_generation {
                    active
                        .settled_apply_txs
                        .insert(sid.clone(), (apply_epoch, tx_id));
                }
            }
        }
    }
    runtime.prune_superseded_in_flight();
    runtime.prune_stale_transaction_identities();
    runtime.refresh_tiling_deferred(raw_work_area);
    out.actions.push(DockDispatchAction::MoveSettled {
        slot_id,
        tx_id,
        hwnd,
        layout_generation,
        landed,
        clamped,
        stale_generation,
    });
    if let Some(next_mv) = promoted {
        out.actions.push(DockDispatchAction::DispatchMove(next_mv));
    }
    out.state_changed = true;
}

/// Complete coordinator-level cleanup and queued follow-up promotion when a window
/// identity is confirmed gone or replaced (used by both `step_verifications` and
/// post-resume reconciliation).
#[allow(clippy::too_many_arguments)]
pub(crate) fn complete_identity_gone<FObs, FId>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    raw_work_area: Rect,
    slot_id: Option<String>,
    hwnd: isize,
    identity_epoch: u64,
    layout_generation: u64,
    fallback_tx_meta: Option<(u64, u64)>,
    mut observe: FObs,
    mut verify_identity: FId,
    now: Instant,
    out: &mut VerificationStepResult,
) where
    FObs: FnMut(isize) -> Option<ObservedWindowState>,
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
{
    if handle_identity_verification_with_tx_meta(
        runtime,
        ownership,
        raw_work_area,
        hwnd,
        identity_epoch,
        IdentityVerification::ConfirmedGoneOrReplaced,
        fallback_tx_meta,
    ) {
        out.state_changed = true;
    }
    out.actions.push(DockDispatchAction::IdentityGone {
        slot_id,
        hwnd,
        layout_generation,
    });
    if let Some(next_mv) = promote_queued_after_identity_gone(
        runtime,
        ownership,
        raw_work_area,
        hwnd,
        &mut observe,
        &mut verify_identity,
        now,
        out,
    ) {
        out.actions.push(DockDispatchAction::DispatchMove(next_mv));
        out.state_changed = true;
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn complete_restore_settlement(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    raw_work_area: Rect,
    slot_id: Option<String>,
    hwnd: isize,
    identity_epoch: u64,
    apply_epoch: u64,
    tx_id: u64,
    kind: MoveKind,
    clamped: bool,
    landed: Rect,
    promoted: PromotedMoveDispatch,
    out: &mut VerificationStepResult,
) {
    let (next_kind, next_epoch, dispatch_now) = match promoted {
        PromotedMoveDispatch::DispatchNow(next_mv) => {
            (Some(next_mv.kind), next_mv.identity_epoch, Some(next_mv))
        }
        PromotedMoveDispatch::CallerVerifies {
            kind: next_kind,
            identity_epoch: next_epoch,
        } => (Some(next_kind), next_epoch, None),
        PromotedMoveDispatch::None => (None, 0, None),
    };
    if let Some(next_kind) = next_kind {
        // Rapid detach -> re-attach: keep ownership and preserved OriginalWindowState
        // intact for the same epoch, and dispatch the promoted move (when requested).
        // If restoration was ClampedByApp, the window did NOT leave the dock strip:
        // retain/update exact occupied geometry protection from `landed` until the
        // promoted reattachment actually verifies settlement.
        if clamped {
            let (side, occupied_strip) = match slot_id.as_deref() {
                Some(sid) => {
                    let side = runtime
                        .slots
                        .get(sid)
                        .map(|s| s.side)
                        .unwrap_or(DockSide::Right);
                    let strip = occupied_strip_for_slot(runtime, sid, side, raw_work_area, landed);
                    (side, strip)
                }
                None => (DockSide::Right, landed),
            };
            let sid_label = slot_id.clone().unwrap_or_else(|| format!("hwnd-{hwnd}"));
            if let Some(ex) = quarantined_exclusion_from_observed(
                sid_label.clone(),
                side,
                raw_work_area,
                landed,
                occupied_strip,
            ) {
                runtime.occupied_exclusions.insert(sid_label, ex);
            } else {
                runtime.occupied_exclusions.remove(&sid_label);
            }
        } else if !next_kind.is_restore() {
            if let Some(ref sid) = slot_id {
                runtime.occupied_exclusions.remove(sid);
            }
        }
        if next_epoch != identity_epoch {
            runtime.take_original_state(hwnd, identity_epoch);
            runtime
                .transaction_identities
                .remove(&(hwnd, identity_epoch));
        }
        runtime.prune_superseded_in_flight();
        runtime.prune_stale_transaction_identities();
        runtime.refresh_tiling_deferred(raw_work_area);
        if let Some(next_mv) = dispatch_now {
            out.actions.push(DockDispatchAction::DispatchMove(next_mv));
        }
        out.state_changed = true;
        return;
    }

    runtime.take_original_state(hwnd, identity_epoch);
    if let Some(ref sid) = slot_id {
        if runtime
            .relative_bindings
            .get(sid)
            .is_some_and(|b| b.hwnd == hwnd && b.identity_epoch == identity_epoch)
        {
            runtime.relative_bindings.remove(sid);
            runtime.relative_occupancy.remove(sid);
            runtime.make_room_accepted_envelopes.remove(sid);
        }
    }
    let held_by_newer = runtime
        .slots
        .values()
        .any(|s| s.attached_hwnd() == Some(hwnd) && s.identity_epoch != identity_epoch)
        || runtime
            .relative_bindings
            .values()
            .any(|b| b.hwnd == hwnd && b.identity_epoch != identity_epoch);
    if !held_by_newer {
        ownership.release_hwnd(hwnd);
    }
    if let Some(ref sid) = slot_id {
        runtime.occupied_exclusions.remove(sid);
        runtime.committed_reservations.retain(|r| r.slot_id != *sid);
        let gens: Vec<u64> = runtime.in_flight_by_gen.keys().copied().collect();
        for g in gens {
            runtime.prune_in_flight_slot(g, sid);
        }
        let settled_removal = runtime.settle_pending_apply_removal(sid, apply_epoch, tx_id);
        let settled_anchor_removal =
            runtime.settle_pending_apply_anchor_removal(sid, apply_epoch, tx_id);
        let settled_target_swap = !settled_removal
            && !settled_anchor_removal
            && runtime.settle_pending_apply_slot(sid, apply_epoch, tx_id);
        if let Some(slot) = runtime.slots.get_mut(sid) {
            if slot.attached_hwnd() == Some(hwnd) && slot.identity_epoch == identity_epoch {
                slot.attached_identity = None;
                slot.bound_target = None;
                slot.last_landed_rect = None;
                slot.last_landed_generation = None;
                slot.clear_movesize_tracking();
                slot.pending_visibility = None;
                if settled_target_swap {
                    slot.auto_reattach_suppressed = false;
                    slot.status = DockSlotStatus::Watching;
                } else {
                    slot.status = match kind {
                        MoveKind::DetachRestore => DockSlotStatus::Disabled,
                        MoveKind::RollbackRestore | MoveKind::GroupRollback => {
                            DockSlotStatus::Degraded
                        }
                        MoveKind::AttachOrRelayout
                        | MoveKind::MinimizeFollow
                        | MoveKind::RestoreFollow
                        | MoveKind::ClearTopmost => DockSlotStatus::Disabled,
                    };
                }
            }
        }
    }
    runtime.mark_native_sync_dirty();
    runtime.prune_superseded_in_flight();
    runtime.prune_stale_transaction_identities();
    runtime.refresh_tiling_deferred(raw_work_area);
    out.actions.push(DockDispatchAction::DetachCompleted {
        slot_id,
        hwnd,
        kind,
    });
    out.state_changed = true;
}

/// Promote a queued move belonging to a newer identity epoch on a recycled HWND
/// after the prior epoch was confirmed gone — ONLY after verifying the newer
/// window's identity via `verify_identity`.
#[allow(clippy::too_many_arguments)]
fn promote_queued_after_identity_gone<FObs, FId>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    raw_work_area: Rect,
    hwnd: isize,
    observe: &mut FObs,
    verify_identity: &mut FId,
    now: Instant,
    out: &mut VerificationStepResult,
) -> Option<PendingMove>
where
    FObs: FnMut(isize) -> Option<ObservedWindowState>,
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
{
    let (queued_tx_id, queued_epoch, queued_desired, queued_gen) =
        runtime.queue.queued(hwnd).map(|m| {
            (
                m.tx_id,
                m.identity_epoch,
                m.desired_visible,
                m.layout_generation,
            )
        })?;

    let queued_slot_meta = find_slot_for_hwnd_epoch(runtime, hwnd, queued_epoch);
    let Some((queued_slot_id, Some(queued_identity))) = queued_slot_meta else {
        // Fail closed: never promote/dispatch without a verifiable window identity,
        // and emit MoveCancelled so any pending coordinated relayout resolves cleanly.
        let cancelled_slot_id = queued_slot_meta.map(|(sid, _)| sid);
        let _ =
            runtime
                .queue
                .clear_if_identity_gone_scoped(hwnd, queued_tx_id, queued_epoch, false);
        runtime.prune_superseded_in_flight();
        runtime.prune_stale_transaction_identities();
        out.actions.push(DockDispatchAction::MoveCancelled {
            slot_id: cancelled_slot_id,
            tx_id: queued_tx_id,
            hwnd,
            layout_generation: queued_gen,
        });
        out.state_changed = true;
        return None;
    };

    match verify_identity(&queued_identity) {
        IdentityVerification::Match => {}
        IdentityVerification::ConfirmedGoneOrReplaced => {
            let _ = handle_identity_verification(
                runtime,
                ownership,
                raw_work_area,
                hwnd,
                queued_epoch,
                IdentityVerification::ConfirmedGoneOrReplaced,
            );
            out.actions.push(DockDispatchAction::IdentityGone {
                slot_id: Some(queued_slot_id),
                hwnd,
                layout_generation: queued_gen,
            });
            out.state_changed = true;
            return None;
        }
        IdentityVerification::QueryFailure => {
            // Fail closed: preserve ownership/reservations, mark slot Degraded,
            // drop the un-dispatched queued move so it never dispatches unverified,
            // and emit MoveCancelled so any pending coordinated relayout resolves.
            let _ = handle_identity_verification(
                runtime,
                ownership,
                raw_work_area,
                hwnd,
                queued_epoch,
                IdentityVerification::QueryFailure,
            );
            let _ = runtime.queue.clear_if_identity_gone_scoped(
                hwnd,
                queued_tx_id,
                queued_epoch,
                false,
            );
            runtime.prune_superseded_in_flight();
            runtime.prune_stale_transaction_identities();
            out.actions.push(DockDispatchAction::MoveCancelled {
                slot_id: Some(queued_slot_id),
                tx_id: queued_tx_id,
                hwnd,
                layout_generation: queued_gen,
            });
            out.state_changed = true;
            return None;
        }
    }

    let origin = observe(hwnd)
        .map(|o| o.visible)
        .or_else(|| {
            runtime
                .original_state(hwnd, queued_epoch)
                .map(|s| s.visible_rect)
        })
        .unwrap_or(queued_desired);
    runtime
        .queue
        .promote_queued_if_idle(hwnd, origin, now)
        .cloned()
}

fn timeout_active_move(
    runtime: &mut DockRuntime,
    raw_work_area: Rect,
    slot_meta: &Option<(String, Option<WindowIdentity>)>,
    active_snapshot: &PendingMove,
    observed_visible: Option<Rect>,
    now: Instant,
    out: &mut VerificationStepResult,
) {
    let hwnd = active_snapshot.hwnd;
    let tx_id = active_snapshot.tx_id;
    let fallback_origin = match active_snapshot.phase {
        crate::core::dock::MoveAttemptPhase::PendingApply { origin_visible } => origin_visible,
        crate::core::dock::MoveAttemptPhase::Settling { last_landed } => last_landed,
    };
    let effective_observed = observed_visible.unwrap_or(fallback_origin);

    let _ = runtime.queue.finish_active(
        hwnd,
        tx_id,
        MoveCompletion::TimedOut,
        effective_observed,
        now,
    );

    let slot_id = slot_meta.as_ref().map(|(id, _)| id.clone());
    let (side, occupied_strip) = match slot_id.as_deref() {
        Some(sid) => {
            if active_snapshot.layout_generation > 0 {
                runtime.prune_in_flight_slot(active_snapshot.layout_generation, sid);
            }
            let side = runtime
                .slots
                .get(sid)
                .map(|s| s.side)
                .unwrap_or(DockSide::Right);
            let strip = occupied_strip_for_slot(
                runtime,
                sid,
                side,
                raw_work_area,
                active_snapshot.desired_visible,
            );
            (side, strip)
        }
        None => (DockSide::Right, active_snapshot.desired_visible),
    };

    let sid_label = slot_id.clone().unwrap_or_else(|| format!("hwnd-{hwnd}"));
    // Compute exact occupied edge exclusion from live observed geometry ONLY if
    // the window physically overlaps its dock strip (zero phantom exclusions).
    let exclusion = quarantined_exclusion_from_observed(
        sid_label.clone(),
        side,
        raw_work_area,
        effective_observed,
        occupied_strip,
    );
    if let Some(ref ex) = exclusion {
        runtime
            .occupied_exclusions
            .insert(sid_label.clone(), ex.clone());
    } else {
        runtime.occupied_exclusions.remove(&sid_label);
    }

    if let Some(ref sid) = slot_id {
        if let Some(slot) = runtime.slots.get_mut(sid) {
            slot.status = DockSlotStatus::Quarantined;
            slot.last_error = Some("move_timed_out".into());
        }
        runtime.fail_pending_apply_slot(sid, active_snapshot.apply_epoch, tx_id);
    }
    runtime.mark_native_sync_dirty();
    runtime.prune_superseded_in_flight();
    runtime.refresh_tiling_deferred(raw_work_area);
    runtime.schedule_quarantine_check(now + QUARANTINE_RECONCILE_INTERVAL);
    out.actions.push(DockDispatchAction::MoveQuarantined {
        slot_id,
        tx_id,
        hwnd,
        layout_generation: active_snapshot.layout_generation,
        exclusion,
    });
    out.state_changed = true;
}

/// Union of the slot's last known dock strip (committed/planned/last_landed) and
/// target rect so `quarantined_exclusion_from_observed` detects whether a live
/// stranded window physically occupies its dock edge strip.
fn occupied_strip_for_slot(
    runtime: &DockRuntime,
    slot_id: &str,
    side: DockSide,
    raw: Rect,
    desired: Rect,
) -> Rect {
    if let Some(committed) = runtime
        .committed_reservations
        .iter()
        .find(|r| r.slot_id == slot_id)
    {
        let ext = committed
            .extent_px
            .max(0)
            .saturating_add(committed.gap_px.max(0));
        let committed_strip = match committed.side {
            DockSide::Left => Rect {
                x: raw.x,
                y: raw.y,
                w: ext,
                h: raw.h,
            },
            DockSide::Right => Rect {
                x: raw.x + raw.w - ext,
                y: raw.y,
                w: ext,
                h: raw.h,
            },
            DockSide::Top => Rect {
                x: raw.x,
                y: raw.y,
                w: raw.w,
                h: ext,
            },
            DockSide::Bottom => Rect {
                x: raw.x,
                y: raw.y + raw.h - ext,
                w: raw.w,
                h: ext,
            },
        };
        return rect_union(committed_strip, desired);
    }
    let _ = side;
    desired
}

fn rect_union(a: Rect, b: Rect) -> Rect {
    if a.w <= 0 || a.h <= 0 {
        return b;
    }
    if b.w <= 0 || b.h <= 0 {
        return a;
    }
    let x1 = a.x.min(b.x);
    let y1 = a.y.min(b.y);
    let x2 = (a.x + a.w).max(b.x + b.w);
    let y2 = (a.y + a.h).max(b.y + b.h);
    Rect {
        x: x1,
        y: y1,
        w: x2 - x1,
        h: y2 - y1,
    }
}

fn reservation_strip_rect(raw: Rect, res: &SlotDockReservation) -> Rect {
    let ext = res.extent_px.max(0).saturating_add(res.gap_px.max(0));
    match res.side {
        DockSide::Left => Rect {
            x: raw.x,
            y: raw.y,
            w: ext,
            h: raw.h,
        },
        DockSide::Right => Rect {
            x: raw.x + raw.w - ext,
            y: raw.y,
            w: ext,
            h: raw.h,
        },
        DockSide::Top => Rect {
            x: raw.x,
            y: raw.y,
            w: raw.w,
            h: ext,
        },
        DockSide::Bottom => Rect {
            x: raw.x,
            y: raw.y + raw.h - ext,
            w: raw.w,
            h: ext,
        },
    }
}

pub(crate) fn find_slot_for_hwnd_epoch(
    runtime: &DockRuntime,
    hwnd: isize,
    identity_epoch: u64,
) -> Option<(String, Option<WindowIdentity>)> {
    if let Some(found) = runtime
        .slots
        .values()
        .find(|s| s.attached_hwnd() == Some(hwnd) && s.identity_epoch == identity_epoch)
        .map(|s| (s.slot_id.clone(), s.attached_identity.clone()))
    {
        return Some(found);
    }
    if let Some(found) = runtime
        .transaction_identities
        .get(&(hwnd, identity_epoch))
        .map(|(sid, id)| (sid.clone(), Some(id.clone())))
    {
        return Some(found);
    }
    runtime
        .relative_bindings
        .iter()
        .find(|(_, b)| b.hwnd == hwnd && b.identity_epoch == identity_epoch)
        .map(|(sid, b)| (sid.clone(), Some(b.identity.clone())))
}
