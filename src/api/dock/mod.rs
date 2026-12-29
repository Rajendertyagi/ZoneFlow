//! Authoritative runtime dock engine (Layer 3): transaction coordinator,
//! coordinated multi-dock relayout, quarantine serialization, and state types.
//!
//! Zero `unsafe` code; all Win32 operations flow through `crate::platform::win32`.

pub mod coordinator;
pub mod relayout;

#[cfg(test)]
mod tests;

use crate::core::dock::{
    combined_work_area_slots, validate_dock_reservation_set, DockLayoutRequest,
    DockReservationError, DockSide, DockSlotPlacement, PendingMoveQueue, QuarantinedExclusion,
    SlotDockReservation,
};
use crate::core::engine_core::Rect;
pub use crate::platform::win32::OriginalWindowState;
use crate::platform::win32::WindowIdentity;
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

/// Default polling interval used while reconciling quarantined windows.
pub const QUARANTINE_RECONCILE_INTERVAL: Duration = Duration::from_millis(120);

/// Lifecycle status for one configured dock slot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DockSlotStatus {
    #[default]
    Disabled,
    Watching,
    Attached,
    RelayoutInFlight,
    Degraded,
    Quarantined,
}

/// Authoritative per-slot runtime tracking inside [`DockRuntime`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedSlotRuntime {
    pub slot_id: String,
    pub side: DockSide,
    pub reserve_space: bool,
    pub status: DockSlotStatus,
    pub attached_identity: Option<WindowIdentity>,
    pub identity_epoch: u64,
    pub last_landed_rect: Option<Rect>,
    pub last_error: Option<String>,
}

impl ManagedSlotRuntime {
    pub fn new(slot_id: impl Into<String>, side: DockSide, reserve_space: bool) -> Self {
        Self {
            slot_id: slot_id.into(),
            side,
            reserve_space,
            status: DockSlotStatus::Disabled,
            attached_identity: None,
            identity_epoch: 0,
            last_landed_rect: None,
            last_error: None,
        }
    }

    pub fn attached_hwnd(&self) -> Option<isize> {
        self.attached_identity.as_ref().map(|id| id.hwnd)
    }
}

/// In-flight coordinated layout generation awaiting verification of its slot moves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveRelayout {
    pub generation: u64,
    pub planned_placements: Vec<DockSlotPlacement>,
    pub planned_reservations: Vec<SlotDockReservation>,
    /// HWNDs whose active move belongs to this generation and must settle before commit.
    pub pending_hwnds: HashMap<isize, String>,
    /// Actual landed visible rects collected as each slot in this generation settles.
    pub landed_rects: HashMap<String, Rect>,
    /// Slots in this generation that failed (timed out, destroyed, or min-size blocked).
    pub failed_slots: Vec<String>,
    /// Slots whose `ClampedByApp` landed rect exceeded the planned strip and requested expansion.
    pub expanded_requests: HashMap<String, i32>,
}

/// Deferred tiling operation queued while `tiling_deferred_for_relayout` is active,
/// preserving the exact semantics of the original command (`Retile` vs `Apply` vs
/// `LaunchArrange`) until safe work area is restored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeferredTilingOp {
    Retile,
    ApplyProfile { name: String, launch: bool },
}

/// Authoritative headless dock runtime owned by [`crate::api::state::Inner`].
///
/// Single source of truth for transactions, slot lifecycles, captured Win32
/// [`OriginalWindowState`]s, committed reservations, cross-generation in-flight
/// reservations, quarantined exclusions, pending restore exclusions, and
/// tiling-deferral state.
#[derive(Clone, Debug, Default)]
pub struct DockRuntime {
    pub queue: PendingMoveQueue,
    pub slots: HashMap<String, ManagedSlotRuntime>,
    /// Preserved pre-dock Win32 window state keyed by HWND (captured ONCE per managed lifecycle).
    pub original_states: HashMap<isize, OriginalWindowState>,
    /// Authoritative committed slot reservations (mutated ONLY via atomic replacement).
    pub committed_reservations: Vec<SlotDockReservation>,
    /// Unresolved in-flight reservations preserved per layout generation until each slot
    /// settles, is superseded by a newer generation, enters quarantine, or is confirmed gone.
    pub in_flight_by_gen: BTreeMap<u64, Vec<SlotDockReservation>>,
    /// Exact observed occupied edge strips of live stranded `Quarantined` slots,
    /// preserved across layout generations until reconciled or `ConfirmedGoneOrReplaced`.
    pub quarantined_exclusions: BTreeMap<String, QuarantinedExclusion>,
    /// Exact observed occupied edge strips of slots currently undergoing unverified
    /// `DetachRestore` or `RollbackRestore` so their occupied space remains protected
    /// until restoration verifies, enters quarantine, or is confirmed gone.
    pub pending_restore_exclusions: BTreeMap<String, QuarantinedExclusion>,
    /// Preserved `(slot_id, WindowIdentity)` for active/queued/quarantined transactions
    /// keyed by `(hwnd, identity_epoch)` so rapid reattachment or epoch transitions
    /// never lose identity verification or slot attribution for still-active prior moves.
    pub transaction_identities: HashMap<(isize, u64), (String, WindowIdentity)>,
    /// True when the un-clamped `(committed + all in_flight + quarantined + pending_restore)`
    /// envelope temporarily leaves less than `MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`, deferring tiling.
    pub tiling_deferred_for_relayout: bool,
    /// Deferred tiling operation queued while `tiling_deferred_for_relayout` was set,
    /// executed with its original semantics once safe work area is restored.
    pub deferred_tiling_op: Option<DeferredTilingOp>,
    /// Active coordinated multi-dock relayout, if any.
    pub active_relayout: Option<ActiveRelayout>,
    /// Last layout requests used to plan relayout (for G -> G+1 rollback/re-solve).
    pub last_requests: Vec<DockLayoutRequest>,
    /// Next monotonic transaction ID (`1..`).
    next_tx_id: u64,
    /// Next monotonic identity epoch (`1..`) so destroyed-identity cleanup is epoch-scoped.
    next_identity_epoch: u64,
    /// Monotonic coordinated layout generation counter.
    layout_generation: u64,
    /// Next scheduled quarantine reconciliation instant (used when quarantined HWNDs exist).
    next_quarantine_check_at: Option<Instant>,
    /// True once shutdown begins; blocks all new attach/launch/relayout intents.
    shutting_down: bool,
}

impl DockRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn next_tx_id(&mut self) -> u64 {
        self.next_tx_id = self.next_tx_id.saturating_add(1).max(1);
        self.next_tx_id
    }

    pub fn next_identity_epoch(&mut self) -> u64 {
        self.next_identity_epoch = self.next_identity_epoch.saturating_add(1).max(1);
        self.next_identity_epoch
    }

    pub fn bump_layout_generation(&mut self) -> u64 {
        self.layout_generation = self.layout_generation.saturating_add(1).max(1);
        self.layout_generation
    }

    pub fn layout_generation(&self) -> u64 {
        self.layout_generation
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down
    }

    pub fn begin_shutdown(&mut self) {
        self.shutting_down = true;
        // Shutdown reconciliation: drop all queued intents immediately so no
        // queued attachment or relayout can promote during teardown.
        self.queue.clear_all_queued();
    }

    /// Capture `state` for `hwnd` ONLY if not already captured during the current
    /// managed lifecycle. Rapid dock/relayout/retry transitions never overwrite
    /// the original pre-dock `WINDOWPLACEMENT` and styles.
    pub fn capture_original_state_once(&mut self, hwnd: isize, state: OriginalWindowState) {
        self.original_states.entry(hwnd).or_insert(state);
    }

    pub fn original_state(&self, hwnd: isize) -> Option<&OriginalWindowState> {
        self.original_states.get(&hwnd)
    }

    pub fn take_original_state(&mut self, hwnd: isize) -> Option<OriginalWindowState> {
        self.original_states.remove(&hwnd)
    }

    pub fn has_pending_work(&self) -> bool {
        self.queue.has_any_pending()
    }

    pub fn has_any_reservations(&self) -> bool {
        !self.committed_reservations.is_empty()
            || !self.in_flight_by_gen.is_empty()
            || !self.quarantined_exclusions.is_empty()
            || !self.pending_restore_exclusions.is_empty()
    }

    pub fn quarantined_exclusions_vec(&self) -> Vec<QuarantinedExclusion> {
        self.quarantined_exclusions.values().cloned().collect()
    }

    /// Combined active exclusions across `quarantined_exclusions` and unverified
    /// `pending_restore_exclusions`, deduplicated by `slot_id` (keeping max extent).
    pub fn active_exclusions_vec(&self) -> Vec<QuarantinedExclusion> {
        let mut merged: BTreeMap<String, QuarantinedExclusion> =
            self.quarantined_exclusions.clone();
        for (sid, ex) in &self.pending_restore_exclusions {
            merged
                .entry(sid.clone())
                .and_modify(|existing| {
                    if ex.extent_px > existing.extent_px {
                        *existing = ex.clone();
                    }
                })
                .or_insert_with(|| ex.clone());
        }
        merged.into_values().collect()
    }

    /// Record the `(slot_id, WindowIdentity)` for a transaction `(hwnd, identity_epoch)`.
    pub fn record_transaction_identity(
        &mut self,
        hwnd: isize,
        identity_epoch: u64,
        slot_id: String,
        identity: WindowIdentity,
    ) {
        if identity_epoch > 0 {
            self.transaction_identities
                .insert((hwnd, identity_epoch), (slot_id, identity));
        }
    }

    /// Prune transaction identity entries that are no longer referenced by any active,
    /// queued, or quarantined move and no longer held by any managed slot.
    pub fn prune_stale_transaction_identities(&mut self) {
        let slots = &self.slots;
        let queue = &self.queue;
        self.transaction_identities.retain(|&(hwnd, epoch), _| {
            queue.has_any_for_hwnd_epoch(hwnd, epoch)
                || slots
                    .values()
                    .any(|s| s.attached_hwnd() == Some(hwnd) && s.identity_epoch == epoch)
        });
    }

    /// Exact un-clamped combined work area across committed reservations,
    /// ALL unresolved in-flight generations, quarantined exclusions, and unverified
    /// pending-restore exclusions.
    pub fn effective_work_area_checked(&self, raw: Rect) -> Result<Rect, DockReservationError> {
        if !self.has_any_reservations() {
            return Ok(raw);
        }
        let in_flight_slices: Vec<&[SlotDockReservation]> =
            self.in_flight_by_gen.values().map(Vec::as_slice).collect();
        let active_exclusions = self.active_exclusions_vec();
        combined_work_area_slots(
            raw,
            &self.committed_reservations,
            &in_flight_slices,
            &active_exclusions,
        )
    }

    /// Whether affected tiling operations must be deferred because the combined
    /// `(committed + all in_flight + quarantined + pending_restore)` envelope
    /// temporarily leaves less than `MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`.
    pub fn is_tiling_deferred(&self, raw: Rect) -> bool {
        self.tiling_deferred_for_relayout || self.effective_work_area_checked(raw).is_err()
    }

    /// Re-evaluate and update `tiling_deferred_for_relayout` from the current
    /// authoritative reservation + in-flight + exclusion envelope.
    pub fn refresh_tiling_deferred(&mut self, raw: Rect) {
        self.tiling_deferred_for_relayout = self.effective_work_area_checked(raw).is_err();
    }

    /// Remove `slot_id` from `in_flight_by_gen[generation]` once that slot's move
    /// in `generation` has settled, entered quarantine, or been confirmed gone.
    pub fn prune_in_flight_slot(&mut self, generation: u64, slot_id: &str) {
        if let Some(list) = self.in_flight_by_gen.get_mut(&generation) {
            list.retain(|r| r.slot_id != slot_id);
            if list.is_empty() {
                self.in_flight_by_gen.remove(&generation);
            }
        }
    }

    /// Prune any `in_flight_by_gen` reservation entries whose slot no longer has an
    /// active or queued move in [`PendingMoveQueue`] for that layout generation.
    ///
    /// Prevents superseded generations (whose queued moves were overwritten by a newer
    /// generation) from leaking permanent reservations or unbounded memory.
    pub fn prune_superseded_in_flight(&mut self) {
        let slots = &self.slots;
        let queue = &self.queue;
        self.in_flight_by_gen.retain(|&gen, list| {
            list.retain(|res| {
                slots
                    .get(&res.slot_id)
                    .and_then(|s| s.attached_hwnd())
                    .is_some_and(|hwnd| queue.has_move_for_generation(gen, hwnd))
            });
            !list.is_empty()
        });
    }

    /// Atomically validate and replace `committed_reservations` for `generation`.
    ///
    /// Rejects stale generations (`generation < self.layout_generation`), validates
    /// every reservation against its actual landed visible rect and preserved active
    /// exclusions (`quarantined_exclusions` + `pending_restore_exclusions`), swaps
    /// `committed_reservations` all-or-nothing, prunes `in_flight_by_gen[generation]`
    /// and any superseded generations, and refreshes `tiling_deferred_for_relayout`.
    pub fn replace_committed_reservations(
        &mut self,
        raw: Rect,
        generation: u64,
        entries: Vec<(SlotDockReservation, Rect)>,
    ) -> Result<Rect, String> {
        if generation < self.layout_generation {
            return Err("stale_layout_generation".into());
        }
        let active_exclusions = self.active_exclusions_vec();
        let next_area = validate_dock_reservation_set(raw, &entries, &active_exclusions)
            .map_err(|e| format!("{e:?}"))?;
        let next_committed: Vec<SlotDockReservation> =
            entries.into_iter().map(|(r, _)| r).collect();
        self.committed_reservations = next_committed;
        self.in_flight_by_gen.remove(&generation);
        self.prune_superseded_in_flight();
        self.refresh_tiling_deferred(raw);
        Ok(next_area)
    }

    /// Earliest instant the worker loop must wake to evaluate active move
    /// verification or quarantined window reconciliation.
    ///
    /// Returns `None` when no dock moves or quarantines are pending, preserving
    /// zero-wakeup idle parity when docks are unused or settled.
    pub fn next_verify_at(&self) -> Option<Instant> {
        let active_at = self.queue.next_verify_at();
        let quar_at = if self.queue.quarantined_hwnds().is_empty() {
            None
        } else {
            self.next_quarantine_check_at
        };
        match (active_at, quar_at) {
            (Some(a), Some(q)) => Some(a.min(q)),
            (Some(a), None) => Some(a),
            (None, Some(q)) => Some(q),
            (None, None) => None,
        }
    }

    pub fn quarantine_check_due(&self, now: Instant) -> bool {
        !self.queue.quarantined_hwnds().is_empty()
            && self.next_quarantine_check_at.is_none_or(|t| now >= t)
    }

    pub fn schedule_quarantine_check(&mut self, at: Instant) {
        self.next_quarantine_check_at = Some(at);
    }

    pub fn clear_quarantine_check_if_empty(&mut self) {
        if self.queue.quarantined_hwnds().is_empty() {
            self.next_quarantine_check_at = None;
        }
    }
}
