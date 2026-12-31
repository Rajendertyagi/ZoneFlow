//! Stage 2 WP-3: Bounded dependency-ordered group transaction barrier,
//! pending anchor Apply epoch records, identity- & transaction-scoped
//! visibility-follow tokens, bidirectional `ScreenEdge` ↔ `Relative`
//! occupancy coordination, and independent suspend / session-lock /
//! topology-settling recovery state machine.
//!
//! Zero `unsafe` code; all Win32 operations flow through `crate::platform::win32`.

pub mod occupancy;
pub mod transaction;
pub mod visibility;

#[cfg(test)]
mod tests;

pub use occupancy::{
    all_relative_occupied_regions, find_screen_edge_conflict_with_relative,
    validate_relative_against_shared_occupancy, RelativeOccupancyEntry,
};
pub use transaction::{
    advance_active_group_tx_on_failed, advance_active_group_tx_on_settled, build_dependency_waves,
    build_rollback_waves, handle_active_group_tx_on_identity_gone, pair_overlap_permitted,
    ActiveGroupTransaction, GroupParticipantRole, GroupParticipantSpec, GroupTxKey, GroupTxPhase,
    GroupTxPlanError, GroupTxStepOutcome, MutatedParticipant, PreTxWindowState, RollbackWavePlan,
};
pub use visibility::{
    collect_zoneflow_minimized_tokens, on_anchor_visible_return, on_companion_visibility_winevent,
    on_visibility_identity_gone, on_visibility_move_settled, plan_minimize_follow,
    VisibilityFollowAction, VisibilityFollowState, VisibilityFollowToken,
};

use crate::api::dock::DockRuntime;
use crate::core::config::{
    AppAnchorConfig, AppAnchorMode, DockAnchorRef, DockConfig, DockLength, DockPlacement,
    DockSlotConfig, MakeRoomSplitPrecedence, RelativeGeometry,
};
use crate::core::dock::{
    invert_make_room_thickness, solve_make_room_group, solve_relative_slot, DockOwnershipRegistry,
    MakeRoomCompanionInput, MakeRoomGroupInput, MakeRoomGroupSolution, MonitorInfo,
    ObservedWindowState, OccupiedRegion, PendingMove, PendingMoveQueue, RelativeInvertError,
    RelativeSlotInput, RelativeSolveEnv, RelativeSolveError, ResolvedAnchorKind,
    SuspendedResumeOutcome,
};
use crate::core::engine_core::Rect;
use crate::platform::win32::{IdentityVerification, OriginalWindowState, WindowIdentity};
use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

/// Bounded one-shot topology debounce duration (`300 ms`).
pub const DEFAULT_TOPOLOGY_DEBOUNCE_MS: u64 = 300;

/// Pending asynchronous Apply settlement entry for an app anchor (§7.2 / WP-3).
#[derive(Clone, Debug, PartialEq)]
pub struct PendingApplyAnchor {
    pub apply_epoch: u64,
    pub originating_tx_id: u64,
    pub config: AppAnchorConfig,
}

/// Pending asynchronous Apply removal entry for an app anchor being detached/deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingApplyAnchorRemoval {
    pub apply_epoch: u64,
    pub originating_tx_id: u64,
}

/// Reason a one-shot topology settle debounce timer was armed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopologySettleReason {
    DisplayChange,
    SettingChange,
    DpiChanged,
    PowerResumeAutomatic,
    PowerResumeSuspend,
    SessionUnlock,
}

/// Bounded one-shot debounce state armed on display/DPI/power/unlock events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TopologySettleState {
    pub armed_at: Instant,
    pub settle_at: Instant,
    pub reason: TopologySettleReason,
}

impl TopologySettleState {
    pub fn arm(now: Instant, reason: TopologySettleReason) -> Self {
        Self {
            armed_at: now,
            settle_at: now + Duration::from_millis(DEFAULT_TOPOLOGY_DEBOUNCE_MS),
            reason,
        }
    }
}

/// Outcome of verifying a window's 5-field identity before write/retry/resume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityCheckOutcome {
    ConfirmedSame,
    GoneOrReplaced,
    QueryFailure,
}

/// Result of reconciling one `SuspendedPendingVerify` move after resume + topology settle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SuspendedReconcileAction {
    /// Window disappeared or was recycled: ownership released, entry discarded.
    ReleasedGone { hwnd: isize },
    /// Identity query failed: moved to bounded quarantine while preserving ownership.
    Quarantined { hwnd: isize, tx_id: u64 },
    /// Prior async move already settled: queue slot is now clear (or promoted to a queued follow-up).
    PriorSettled {
        hwnd: isize,
        tx_id: u64,
        promoted: Option<PendingMove>,
    },
    /// Prior async move still pending: extended one bounded observation window without redispatching.
    ExtendedObservation { hwnd: isize, tx_id: u64 },
    /// Not found or stale tx_id.
    NoOp,
}

/// Reconcile a single `SuspendedPendingVerify` move after `!system_suspended && !session_locked`
/// and topology settle completion, strictly preserving `PendingMoveQueue` serialization.
pub fn reconcile_suspended_move_after_resume(
    queue: &mut PendingMoveQueue,
    ownership: &mut DockOwnershipRegistry,
    hwnd: isize,
    identity_epoch: u64,
    identity: IdentityCheckOutcome,
    observed: Option<ObservedWindowState>,
    now: Instant,
) -> SuspendedReconcileAction {
    match identity {
        IdentityCheckOutcome::GoneOrReplaced => {
            if queue.clear_suspended_if_gone(hwnd, identity_epoch) {
                ownership.release_hwnd(hwnd);
                SuspendedReconcileAction::ReleasedGone { hwnd }
            } else {
                SuspendedReconcileAction::NoOp
            }
        }
        IdentityCheckOutcome::QueryFailure => {
            if let Some(tx_id) = queue.quarantine_suspended(hwnd) {
                SuspendedReconcileAction::Quarantined { hwnd, tx_id }
            } else {
                SuspendedReconcileAction::NoOp
            }
        }
        IdentityCheckOutcome::ConfirmedSame => {
            let Some(obs) = observed else {
                if let Some(tx_id) = queue.quarantine_suspended(hwnd) {
                    return SuspendedReconcileAction::Quarantined { hwnd, tx_id };
                }
                return SuspendedReconcileAction::NoOp;
            };
            match queue.resume_suspended_move(hwnd, obs, now) {
                SuspendedResumeOutcome::AlreadySettled { tx_id, promoted } => {
                    SuspendedReconcileAction::PriorSettled {
                        hwnd,
                        tx_id,
                        promoted,
                    }
                }
                SuspendedResumeOutcome::ExtendedObservation { tx_id } => {
                    SuspendedReconcileAction::ExtendedObservation { hwnd, tx_id }
                }
                SuspendedResumeOutcome::Quarantined { tx_id } => {
                    SuspendedReconcileAction::Quarantined { hwnd, tx_id }
                }
                SuspendedResumeOutcome::NotSuspended => SuspendedReconcileAction::NoOp,
            }
        }
    }
}

/// Error returned when a user-resized MakeRoom companion border cannot be accepted.
#[derive(Clone, Debug, PartialEq)]
pub enum CoupledResizeError {
    Invert(RelativeInvertError),
    Solve(RelativeSolveError),
    CompanionNotFound(String),
}

/// Pure coupled MakeRoom shared-border resize re-solve:
///
/// 1. Inverts `observed_landed_rect` against `accepted_envelope` via the pure inverse
///    geometry helper (preserving `Px` / `Percent` units).
/// 2. Re-solves the entire `MakeRoom` group inside `accepted_envelope` (enforcing
///    `min_target_width_px` / `min_target_height_px` and all companion minima).
/// 3. Returns the learned `DockLength` + full `MakeRoomGroupSolution` for dispatch through
///    [`ActiveGroupTransaction`], or `Err` without mutating `accepted_envelope`.
#[allow(clippy::too_many_arguments)]
pub fn plan_coupled_make_room_resize(
    anchor_id: &str,
    accepted_envelope: Rect,
    resized_slot_id: &str,
    observed_landed_rect: Rect,
    split_precedence: MakeRoomSplitPrecedence,
    min_target_width_px: i32,
    min_target_height_px: i32,
    companions: &[MakeRoomCompanionInput],
    env: &RelativeSolveEnv,
) -> Result<(DockLength, MakeRoomGroupSolution), CoupledResizeError> {
    let mut updated_companions = companions.to_vec();
    let Some(target_comp) = updated_companions
        .iter_mut()
        .find(|c| c.slot_id == resized_slot_id)
    else {
        return Err(CoupledResizeError::CompanionNotFound(
            resized_slot_id.to_string(),
        ));
    };

    let (side, template_thickness) = match target_comp.geometry {
        RelativeGeometry::Edge {
            side, thickness, ..
        } => (side, thickness),
        RelativeGeometry::Free { .. } => {
            return Err(CoupledResizeError::Invert(
                RelativeInvertError::NotRepresentable("MakeRoom requires Edge geometry".into()),
            ));
        }
    };

    let learned_thickness = invert_make_room_thickness(
        observed_landed_rect,
        accepted_envelope,
        side,
        template_thickness,
    )
    .map_err(CoupledResizeError::Invert)?;

    if let RelativeGeometry::Edge { thickness, .. } = &mut target_comp.geometry {
        *thickness = learned_thickness;
    }

    let solution = solve_make_room_group(
        &MakeRoomGroupInput {
            anchor_id: anchor_id.to_string(),
            accepted_envelope,
            split_precedence,
            min_target_width_px,
            min_target_height_px,
            companions: updated_companions,
        },
        env,
    )
    .map_err(CoupledResizeError::Solve)?;

    Ok((learned_thickness, solution))
}

/// Live window metadata resolved for a relative anchor or companion slot prior to group dispatch.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedRelativeWindow {
    pub identity: WindowIdentity,
    pub identity_epoch: u64,
    pub current_rect: Rect,
    pub pre_tx_state: PreTxWindowState,
    pub original_state: Option<OriginalWindowState>,
    pub origin_monitor: Option<String>,
}

/// Production relative / Make-Room group reconciliation for Apply / Reload / Toggle paths.
///
/// Delegates to [`reconcile_relative_groups_for_config_with_native_gate`] with a pass-through
/// native claim gate for headless tests.
#[allow(clippy::too_many_arguments)]
pub fn reconcile_relative_groups_for_config<FResAnchor, FResSlot, FId>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    next_dock: &DockConfig,
    apply_epoch: u64,
    monitors: &[MonitorInfo],
    primary_effective_work_area: Option<Rect>,
    resolve_anchor_window: FResAnchor,
    resolve_slot_window: FResSlot,
    verify_identity: FId,
    now: Instant,
) -> Vec<PendingMove>
where
    FResAnchor: FnMut(&AppAnchorConfig) -> Option<ResolvedRelativeWindow>,
    FResSlot: FnMut(&DockSlotConfig) -> Option<ResolvedRelativeWindow>,
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
{
    reconcile_relative_groups_for_config_with_native_gate(
        runtime,
        ownership,
        next_dock,
        apply_epoch,
        monitors,
        primary_effective_work_area,
        resolve_anchor_window,
        resolve_slot_window,
        verify_identity,
        |_| true,
        now,
    )
}

/// Production relative / Make-Room group reconciliation with native mutation gate synchronization.
///
/// Groups enabled `DockPlacement::Relative` slots by anchor, solves target rectangles using
/// the pure WP-2 solvers (`solve_make_room_group` / `solve_relative_slot`), verifies full
/// 5-field `WindowIdentity` and `try_claim_native` via
/// `ActiveGroupTransaction::start_with_native_gate`, preserves prior identity epochs across
/// re-Apply so `OriginalWindowState` is never overwritten, records each started transaction
/// in `runtime.active_group_transactions`, and returns all Wave 0 `PendingMove`s for immediate
/// async dispatch.
#[allow(clippy::too_many_arguments)]
pub fn reconcile_relative_groups_for_config_with_native_gate<FResAnchor, FResSlot, FId, FClaim>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    next_dock: &DockConfig,
    apply_epoch: u64,
    monitors: &[MonitorInfo],
    primary_effective_work_area: Option<Rect>,
    mut resolve_anchor_window: FResAnchor,
    mut resolve_slot_window: FResSlot,
    mut verify_identity: FId,
    mut try_claim_native: FClaim,
    now: Instant,
) -> Vec<PendingMove>
where
    FResAnchor: FnMut(&AppAnchorConfig) -> Option<ResolvedRelativeWindow>,
    FResSlot: FnMut(&DockSlotConfig) -> Option<ResolvedRelativeWindow>,
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
    FClaim: FnMut(isize) -> bool,
{
    if !next_dock.enabled || runtime.is_dispatch_paused() || monitors.is_empty() {
        return Vec::new();
    }

    let primary_raw_work_area = monitors
        .iter()
        .find(|m| m.is_primary)
        .map(|m| m.work_area)
        .or(primary_effective_work_area);
    let screen_edge_occupied = runtime.current_screen_edge_occupied_regions(primary_raw_work_area);

    let mut app_groups: BTreeMap<String, Vec<&DockSlotConfig>> = BTreeMap::new();
    let mut monitor_slots: Vec<&DockSlotConfig> = Vec::new();

    // Seed every currently-bound MakeRoom anchor so releasing, dragging away, or
    // disabling its last companion still restores the anchor back to its full envelope.
    for anchor_cfg in &next_dock.app_anchors {
        if anchor_cfg.mode == AppAnchorMode::MakeRoom
            && runtime.relative_bindings.contains_key(&anchor_cfg.id)
        {
            app_groups.entry(anchor_cfg.id.clone()).or_default();
        }
    }

    for slot in &next_dock.slots {
        if !slot.enabled {
            continue;
        }
        let slot_rt = runtime.slots.get(&slot.id);
        let currently_bound = runtime.relative_bindings.contains_key(&slot.id);
        if !currently_bound {
            if slot_rt.is_some_and(|rt| {
                rt.auto_reattach_suppressed
                    || rt.status == crate::api::dock::DockSlotStatus::Quarantined
            }) {
                continue;
            }
            let has_manual = runtime
                .manual_relative_companion_identities
                .contains_key(&slot.id);
            let in_startup_window = slot_rt.is_some_and(|rt| rt.startup_match_deadline.is_some());
            let is_pending_apply = apply_epoch > 0
                && runtime
                    .pending_apply_slots
                    .get(&slot.id)
                    .is_some_and(|e| e.apply_epoch == apply_epoch);
            let eligible = has_manual
                || in_startup_window
                || slot.auto_reattach
                || (runtime.startup_scan_active
                    && (slot.auto_attach_on_startup || slot.auto_launch_on_startup))
                || is_pending_apply;
            if !eligible {
                continue;
            }
        }
        if let DockPlacement::Relative { anchor, .. } = &slot.placement {
            match anchor {
                DockAnchorRef::App { anchor_id } => {
                    app_groups.entry(anchor_id.clone()).or_default().push(slot);
                }
                DockAnchorRef::Monitor { .. } => {
                    monitor_slots.push(slot);
                }
            }
        }
    }

    let mut dispatched_moves = Vec::new();
    let is_primary_mon = |name: &str| {
        monitors
            .iter()
            .any(|m| m.display_name == name && m.is_primary)
    };

    let mut failed_anchor_ids: HashSet<String> = HashSet::new();
    let mut deferred_anchor_ids: HashSet<String> = HashSet::new();

    // 1. App-anchored groups (MakeRoom and Observe).
    for (anchor_id, group_slots) in app_groups {
        if runtime.active_group_transactions.contains_key(&anchor_id) {
            continue;
        }
        if runtime
            .relative_bindings
            .get(&anchor_id)
            .is_some_and(|b| runtime.is_hwnd_restoring(b.hwnd))
        {
            deferred_anchor_ids.insert(anchor_id);
            continue;
        }
        let Some(anchor_cfg) = next_dock.app_anchors.iter().find(|a| a.id == anchor_id) else {
            continue;
        };
        let Some(mut anchor_win) = resolve_anchor_window(anchor_cfg) else {
            // If a MakeRoom anchor is already bound (we know its exact 5-field WindowIdentity)
            // and anchor auto-matching became ambiguous (or unavailable), still restore the
            // bound anchor once all companions are released/gone.
            if anchor_cfg.mode == AppAnchorMode::MakeRoom {
                if let Some(anchor_binding) = runtime.relative_bindings.get(&anchor_id).cloned() {
                    if !runtime
                        .active_relative_movesize_hwnds
                        .contains_key(&anchor_binding.hwnd)
                    {
                        let mut any_companion_alive_or_restoring = false;
                        for slot_cfg in &group_slots {
                            if let Some(b) = runtime.relative_bindings.get(&slot_cfg.id) {
                                if runtime.is_hwnd_restoring(b.hwnd)
                                    || !matches!(
                                        verify_identity(&b.identity),
                                        IdentityVerification::ConfirmedGoneOrReplaced
                                    )
                                {
                                    any_companion_alive_or_restoring = true;
                                    break;
                                }
                            } else if runtime
                                .slots
                                .get(&slot_cfg.id)
                                .and_then(|s| s.attached_hwnd())
                                .is_some_and(|h| runtime.is_hwnd_restoring(h))
                            {
                                any_companion_alive_or_restoring = true;
                                break;
                            }
                        }
                        if !any_companion_alive_or_restoring {
                            let restore_envelope = runtime
                                .make_room_accepted_envelopes
                                .get(&anchor_id)
                                .copied();
                            let current_fallback = runtime
                                .relative_occupancy
                                .get(&anchor_id)
                                .and_then(|o| o.committed_rect)
                                .or(restore_envelope)
                                .unwrap_or_default();
                            if let Some(mv) =
                                crate::api::dock::coordinator::detach_relative_binding_with_restore_rect(
                                    runtime,
                                    ownership,
                                    &anchor_id,
                                    current_fallback,
                                    restore_envelope,
                                    0,
                                    &mut verify_identity,
                                    now,
                                )
                            {
                                dispatched_moves.push(mv);
                            }
                        }
                    }
                }
            }
            continue;
        };
        if anchor_win.identity_epoch == 0 {
            anchor_win.identity_epoch = runtime
                .relative_bindings
                .get(&anchor_id)
                .filter(|b| b.identity == anchor_win.identity)
                .map(|b| b.identity_epoch)
                .unwrap_or_else(|| runtime.next_identity_epoch());
        }
        runtime
            .anchor_observed_rects
            .insert(anchor_id.clone(), anchor_win.current_rect);
        if let Some(mon) = anchor_win.origin_monitor.clone() {
            runtime
                .anchor_resolved_monitors
                .insert(anchor_id.clone(), mon);
        }

        let mut any_companion_restoring = false;
        let mut any_companion_bound_alive = false;
        let mut resolved_companions: Vec<(&DockSlotConfig, ResolvedRelativeWindow)> = Vec::new();
        for slot_cfg in group_slots {
            let prev_restoring = runtime
                .relative_bindings
                .get(&slot_cfg.id)
                .is_some_and(|b| runtime.is_hwnd_restoring(b.hwnd))
                || runtime
                    .slots
                    .get(&slot_cfg.id)
                    .and_then(|s| s.attached_hwnd())
                    .is_some_and(|h| runtime.is_hwnd_restoring(h));
            if prev_restoring {
                any_companion_restoring = true;
                continue;
            }
            if let Some(mut win) = resolve_slot_window(slot_cfg) {
                if win.identity_epoch == 0 {
                    win.identity_epoch = runtime
                        .relative_bindings
                        .get(&slot_cfg.id)
                        .filter(|b| b.identity == win.identity)
                        .map(|b| b.identity_epoch)
                        .unwrap_or_else(|| runtime.next_identity_epoch());
                }
                resolved_companions.push((slot_cfg, win));
            } else if let Some(binding) = runtime.relative_bindings.get(&slot_cfg.id) {
                // Temporarily hidden, minimized, yielded, or unverifiable (`QueryFailure`)
                // bound companions are NOT released and must NOT trigger MakeRoom anchor restore.
                if !matches!(
                    verify_identity(&binding.identity),
                    IdentityVerification::ConfirmedGoneOrReplaced
                ) {
                    any_companion_bound_alive = true;
                }
            }
        }
        if any_companion_restoring {
            deferred_anchor_ids.insert(anchor_id);
            continue;
        }
        if resolved_companions.is_empty() {
            if !any_companion_bound_alive
                && anchor_cfg.mode == AppAnchorMode::MakeRoom
                && runtime.relative_bindings.contains_key(&anchor_id)
                && !runtime
                    .active_relative_movesize_hwnds
                    .contains_key(&anchor_win.identity.hwnd)
            {
                let restore_envelope = runtime
                    .make_room_accepted_envelopes
                    .get(&anchor_id)
                    .copied();
                if let Some(mv) =
                    crate::api::dock::coordinator::detach_relative_binding_with_restore_rect(
                        runtime,
                        ownership,
                        &anchor_id,
                        anchor_win.current_rect,
                        restore_envelope,
                        0,
                        &mut verify_identity,
                        now,
                    )
                {
                    dispatched_moves.push(mv);
                }
            }
            continue;
        }
        // Suspend automatic relative relayout while the user is actively dragging/resizing
        // the anchor or any companion in this group.
        let group_in_movesize = runtime
            .active_relative_movesize_hwnds
            .contains_key(&anchor_win.identity.hwnd)
            || resolved_companions.iter().any(|(_, w)| {
                runtime
                    .active_relative_movesize_hwnds
                    .contains_key(&w.identity.hwnd)
            });
        if group_in_movesize {
            deferred_anchor_ids.insert(anchor_id);
            continue;
        }
        // Honor `on_anchor_maximize` (`YieldWhileMaximized` vs `KeepDocked`) when the anchor
        // is currently maximized (`is_zoomed == true`).
        if anchor_win.pre_tx_state.is_zoomed {
            match anchor_cfg.mode {
                AppAnchorMode::MakeRoom => {
                    let any_yield = resolved_companions.iter().any(|(s, _)| {
                        matches!(
                            s.placement,
                            DockPlacement::Relative {
                                on_anchor_maximize:
                                    crate::core::config::AnchorMaximizePolicy::YieldWhileMaximized,
                                ..
                            }
                        )
                    });
                    if any_yield {
                        continue;
                    }
                }
                AppAnchorMode::Observe => {
                    resolved_companions.retain(|(s, _)| {
                        matches!(
                            s.placement,
                            DockPlacement::Relative {
                                on_anchor_maximize:
                                    crate::core::config::AnchorMaximizePolicy::KeepDocked,
                                ..
                            }
                        )
                    });
                    if resolved_companions.is_empty() {
                        continue;
                    }
                }
            }
        }
        let group_member_ids: HashSet<&str> = std::iter::once(anchor_id.as_str())
            .chain(resolved_companions.iter().map(|(s, _)| s.id.as_str()))
            .collect();
        let other_relative_occupied: Vec<OccupiedRegion> =
            all_relative_occupied_regions(&runtime.relative_occupancy)
                .into_iter()
                .filter(|r| !group_member_ids.contains(r.owner_id.as_str()))
                .collect();

        let mut all_occupied = screen_edge_occupied.clone();
        all_occupied.extend(other_relative_occupied.iter().cloned());
        let env = RelativeSolveEnv {
            monitors: monitors.to_vec(),
            primary_effective_work_area,
            occupied_regions: all_occupied,
        };

        let mut participants: Vec<GroupParticipantSpec> = Vec::new();
        let mut tx_proposed_geometries: std::collections::HashMap<
            String,
            crate::core::config::RelativeGeometry,
        > = std::collections::HashMap::new();
        let mut tx_expand_bounds: std::collections::HashMap<String, Rect> =
            std::collections::HashMap::new();
        let monitor_work_area = |name: &str| {
            monitors.iter().find(|m| m.display_name == name).map(|m| {
                if m.is_primary {
                    primary_effective_work_area.unwrap_or(m.work_area)
                } else {
                    m.work_area
                }
            })
        };
        let (prior_env, proposed_env) = match anchor_cfg.mode {
            AppAnchorMode::MakeRoom => {
                let mut staged_geoms: std::collections::HashMap<
                    String,
                    crate::core::config::RelativeGeometry,
                > = std::collections::HashMap::new();
                for (s, _) in &resolved_companions {
                    if let Some(g) = runtime.pending_relative_geometry_saves.remove(&s.id) {
                        staged_geoms.insert(s.id.clone(), g);
                    }
                }
                let build_comp_inputs = |use_pending: bool| {
                    resolved_companions
                        .iter()
                        .filter_map(|(s, _)| match &s.placement {
                            DockPlacement::Relative {
                                geometry,
                                destination,
                                min_width_px,
                                min_height_px,
                                ..
                            } => {
                                let eff_geom = if use_pending {
                                    staged_geoms.get(&s.id).copied().unwrap_or(*geometry)
                                } else {
                                    *geometry
                                };
                                Some(MakeRoomCompanionInput {
                                    slot_id: s.id.clone(),
                                    geometry: eff_geom,
                                    destination: destination.clone(),
                                    min_width_px: *min_width_px,
                                    min_height_px: *min_height_px,
                                })
                            }
                            DockPlacement::ScreenEdge => None,
                        })
                        .collect::<Vec<_>>()
                };
                let prior_accepted = runtime
                    .make_room_accepted_envelopes
                    .get(&anchor_id)
                    .copied();
                let pending_env = runtime.pending_make_room_envelopes.remove(&anchor_id);
                let has_pending_geom = !staged_geoms.is_empty();
                let proposed_envelope = pending_env
                    .or(prior_accepted)
                    .unwrap_or(anchor_win.current_rect);
                let (accepted_envelope, sol) = match solve_make_room_group(
                    &MakeRoomGroupInput {
                        anchor_id: anchor_id.clone(),
                        accepted_envelope: proposed_envelope,
                        split_precedence: anchor_cfg.split_precedence,
                        min_target_width_px: anchor_cfg.min_target_width_px,
                        min_target_height_px: anchor_cfg.min_target_height_px,
                        companions: build_comp_inputs(true),
                    },
                    &env,
                ) {
                    Ok(sol) => {
                        tx_proposed_geometries = staged_geoms;
                        (proposed_envelope, sol)
                    }
                    Err(_) if pending_env.is_some() || has_pending_geom => {
                        let fallback_env = prior_accepted.unwrap_or(anchor_win.current_rect);
                        let Ok(sol) = solve_make_room_group(
                            &MakeRoomGroupInput {
                                anchor_id: anchor_id.clone(),
                                accepted_envelope: fallback_env,
                                split_precedence: anchor_cfg.split_precedence,
                                min_target_width_px: anchor_cfg.min_target_width_px,
                                min_target_height_px: anchor_cfg.min_target_height_px,
                                companions: build_comp_inputs(false),
                            },
                            &env,
                        ) else {
                            failed_anchor_ids.insert(anchor_id.clone());
                            runtime.anchor_last_errors.insert(
                                anchor_id.clone(),
                                "Not enough room on the anchor monitor to satisfy minimum sizes."
                                    .to_string(),
                            );
                            if apply_epoch > 0 {
                                runtime.fail_pending_apply_anchor(&anchor_id, apply_epoch, 0);
                            }
                            continue;
                        };
                        (fallback_env, sol)
                    }
                    Err(e) => {
                        failed_anchor_ids.insert(anchor_id.clone());
                        runtime
                            .anchor_last_errors
                            .insert(anchor_id.clone(), format!("{e:?}"));
                        if apply_epoch > 0 {
                            runtime.fail_pending_apply_anchor(&anchor_id, apply_epoch, 0);
                        }
                        continue;
                    }
                };
                runtime.anchor_last_errors.remove(&anchor_id);
                runtime
                    .anchor_resolved_monitors
                    .insert(anchor_id.clone(), sol.monitor_display_name.clone());
                let target_on_primary = is_primary_mon(&sol.monitor_display_name);
                let target_cross = anchor_win
                    .origin_monitor
                    .as_deref()
                    .is_some_and(|m| m != sol.monitor_display_name);
                participants.push(GroupParticipantSpec {
                    id: anchor_id.clone(),
                    role: GroupParticipantRole::MakeRoomTarget {
                        anchor_id: anchor_id.clone(),
                    },
                    hwnd: anchor_win.identity.hwnd,
                    identity: anchor_win.identity.clone(),
                    identity_epoch: anchor_win.identity_epoch,
                    pre_tx_rect: anchor_win.current_rect,
                    pre_tx_state: anchor_win.pre_tx_state,
                    original_state: anchor_win.original_state,
                    pre_tx_accepted_envelope: prior_accepted,
                    target_rect: sol.target_interior,
                    expected_topmost: None,
                    cross_monitor: target_cross,
                    on_primary_monitor: target_on_primary,
                });
                for comp_sol in &sol.companions {
                    if let Some((slot_cfg, win)) = resolved_companions
                        .iter()
                        .find(|(s, _)| s.id == comp_sol.slot_id)
                    {
                        let comp_cross = win
                            .origin_monitor
                            .as_deref()
                            .is_some_and(|m| m != comp_sol.monitor_display_name);
                        runtime
                            .relative_slot_resolved_monitors
                            .insert(slot_cfg.id.clone(), comp_sol.monitor_display_name.clone());
                        if slot_cfg.allow_min_size_expand {
                            if let Some(wa) = monitor_work_area(&comp_sol.monitor_display_name) {
                                tx_expand_bounds.insert(slot_cfg.id.clone(), wa);
                            }
                        }
                        participants.push(GroupParticipantSpec {
                            id: slot_cfg.id.clone(),
                            role: GroupParticipantRole::Companion {
                                slot_id: slot_cfg.id.clone(),
                                allow_overlap: comp_sol.allow_overlap,
                            },
                            hwnd: win.identity.hwnd,
                            identity: win.identity.clone(),
                            identity_epoch: win.identity_epoch,
                            pre_tx_rect: win.current_rect,
                            pre_tx_state: win.pre_tx_state,
                            original_state: win.original_state,
                            pre_tx_accepted_envelope: None,
                            target_rect: comp_sol.rect,
                            expected_topmost: if slot_cfg.always_on_top {
                                Some(true)
                            } else {
                                None
                            },
                            cross_monitor: comp_cross,
                            on_primary_monitor: is_primary_mon(&comp_sol.monitor_display_name),
                        });
                    }
                }
                (prior_accepted, Some(accepted_envelope))
            }
            AppAnchorMode::Observe => {
                let mut group_env = env;
                for (slot_cfg, win) in &resolved_companions {
                    let DockPlacement::Relative {
                        geometry,
                        destination,
                        min_width_px,
                        min_height_px,
                        ..
                    } = &slot_cfg.placement
                    else {
                        continue;
                    };
                    let pending_geom = runtime.pending_relative_geometry_saves.remove(&slot_cfg.id);
                    let eff_geom = pending_geom.unwrap_or(*geometry);
                    let sol = match solve_relative_slot(
                        &RelativeSlotInput {
                            slot_id: slot_cfg.id.clone(),
                            anchor: ResolvedAnchorKind::AppObserve {
                                anchor_id: anchor_id.clone(),
                                anchor_rect: anchor_win.current_rect,
                            },
                            geometry: eff_geom,
                            destination: destination.clone(),
                            min_width_px: *min_width_px,
                            min_height_px: *min_height_px,
                        },
                        &group_env,
                    ) {
                        Ok(sol) => {
                            if let Some(g) = pending_geom {
                                tx_proposed_geometries.insert(slot_cfg.id.clone(), g);
                            }
                            sol
                        }
                        Err(_) if pending_geom.is_some() => {
                            let Ok(sol) = solve_relative_slot(
                                &RelativeSlotInput {
                                    slot_id: slot_cfg.id.clone(),
                                    anchor: ResolvedAnchorKind::AppObserve {
                                        anchor_id: anchor_id.clone(),
                                        anchor_rect: anchor_win.current_rect,
                                    },
                                    geometry: *geometry,
                                    destination: destination.clone(),
                                    min_width_px: *min_width_px,
                                    min_height_px: *min_height_px,
                                },
                                &group_env,
                            ) else {
                                continue;
                            };
                            sol
                        }
                        Err(_) => continue,
                    };
                    let comp_cross = win
                        .origin_monitor
                        .as_deref()
                        .is_some_and(|m| m != sol.monitor_display_name);
                    group_env.occupied_regions.push(OccupiedRegion {
                        owner_id: slot_cfg.id.clone(),
                        rect: sol.rect,
                        allow_overlap: sol.allow_overlap,
                    });
                    runtime
                        .relative_slot_resolved_monitors
                        .insert(slot_cfg.id.clone(), sol.monitor_display_name.clone());
                    if slot_cfg.allow_min_size_expand {
                        if let Some(wa) = monitor_work_area(&sol.monitor_display_name) {
                            tx_expand_bounds.insert(slot_cfg.id.clone(), wa);
                        }
                    }
                    participants.push(GroupParticipantSpec {
                        id: slot_cfg.id.clone(),
                        role: GroupParticipantRole::Companion {
                            slot_id: slot_cfg.id.clone(),
                            allow_overlap: sol.allow_overlap,
                        },
                        hwnd: win.identity.hwnd,
                        identity: win.identity.clone(),
                        identity_epoch: win.identity_epoch,
                        pre_tx_rect: win.current_rect,
                        pre_tx_state: win.pre_tx_state,
                        original_state: win.original_state,
                        pre_tx_accepted_envelope: None,
                        target_rect: sol.rect,
                        expected_topmost: if slot_cfg.always_on_top {
                            Some(true)
                        } else {
                            None
                        },
                        cross_monitor: comp_cross,
                        on_primary_monitor: is_primary_mon(&sol.monitor_display_name),
                    });
                }
                (None, None)
            }
        };

        if participants.is_empty() {
            continue;
        }

        let observe_anchor_id = if anchor_cfg.mode == AppAnchorMode::Observe {
            runtime.pending_observe_bindings.insert(
                anchor_id.clone(),
                crate::api::dock::RelativeBinding {
                    owner_key: crate::core::dock::DockOwnerKey::AnchorGroup(anchor_id.clone()),
                    hwnd: anchor_win.identity.hwnd,
                    identity_epoch: anchor_win.identity_epoch,
                    identity: anchor_win.identity.clone(),
                },
            );
            Some(anchor_id.clone())
        } else {
            None
        };
        let key = GroupTxKey {
            group_id: anchor_id.clone(),
            topology_gen: runtime.topology_gen,
            layout_generation: 0,
            apply_epoch,
        };
        match ActiveGroupTransaction::start_with_native_gate(
            runtime,
            ownership,
            key,
            participants,
            &screen_edge_occupied,
            &other_relative_occupied,
            prior_env,
            proposed_env,
            observe_anchor_id,
            &mut verify_identity,
            &mut try_claim_native,
            now,
        ) {
            Ok((tx, moves)) => {
                runtime.anchor_last_errors.remove(&anchor_id);
                runtime.active_group_transactions.insert(
                    anchor_id,
                    tx.with_proposed_relative_geometry_saves(tx_proposed_geometries)
                        .with_allow_min_size_expand(tx_expand_bounds, screen_edge_occupied.clone())
                        .with_primary_raw_work_area(primary_raw_work_area),
                );
                dispatched_moves.extend(moves);
            }
            Err(err) => {
                runtime.pending_observe_bindings.remove(&anchor_id);
                failed_anchor_ids.insert(anchor_id.clone());
                runtime
                    .anchor_last_errors
                    .insert(anchor_id.clone(), format!("{err:?}"));
                if apply_epoch > 0 {
                    runtime.fail_pending_apply_anchor(&anchor_id, apply_epoch, 0);
                }
            }
        }
    }

    // Settle any pending app anchors that have no active companions (e.g., anchor defined
    // with zero enabled companions, anchor window not running, or no companion windows
    // running) so they never remain permanently pending in `pending_apply_anchors`.
    if apply_epoch > 0 {
        for anchor_cfg in &next_dock.app_anchors {
            if runtime
                .active_group_transactions
                .contains_key(&anchor_cfg.id)
                || failed_anchor_ids.contains(&anchor_cfg.id)
                || deferred_anchor_ids.contains(&anchor_cfg.id)
                || runtime
                    .anchor_ambiguous_candidates
                    .contains_key(&anchor_cfg.id)
                || runtime
                    .relative_bindings
                    .get(&anchor_cfg.id)
                    .is_some_and(|b| runtime.is_hwnd_restoring(b.hwnd))
            {
                continue;
            }
            let _ = runtime.settle_pending_apply_anchor(&anchor_cfg.id, apply_epoch, 0);
        }
    }
    // 2. Monitor-anchored relative slots.
    for slot_cfg in monitor_slots {
        let group_id = format!("monitor_slot:{}", slot_cfg.id);
        if runtime.active_group_transactions.contains_key(&group_id) {
            continue;
        }
        let prev_restoring = runtime
            .relative_bindings
            .get(&slot_cfg.id)
            .is_some_and(|b| runtime.is_hwnd_restoring(b.hwnd))
            || runtime
                .slots
                .get(&slot_cfg.id)
                .and_then(|s| s.attached_hwnd())
                .is_some_and(|h| runtime.is_hwnd_restoring(h));
        if prev_restoring {
            continue;
        }
        let DockPlacement::Relative {
            anchor: DockAnchorRef::Monitor { selector },
            geometry,
            destination,
            min_width_px,
            min_height_px,
            ..
        } = &slot_cfg.placement
        else {
            continue;
        };
        let Some(mut win) = resolve_slot_window(slot_cfg) else {
            continue;
        };
        if runtime
            .active_relative_movesize_hwnds
            .contains_key(&win.identity.hwnd)
        {
            continue;
        }
        if win.identity_epoch == 0 {
            win.identity_epoch = runtime
                .relative_bindings
                .get(&slot_cfg.id)
                .filter(|b| b.identity == win.identity)
                .map(|b| b.identity_epoch)
                .unwrap_or_else(|| runtime.next_identity_epoch());
        }
        let other_relative_occupied: Vec<OccupiedRegion> =
            all_relative_occupied_regions(&runtime.relative_occupancy)
                .into_iter()
                .filter(|r| r.owner_id != slot_cfg.id)
                .collect();
        let mut all_occupied = screen_edge_occupied.clone();
        all_occupied.extend(other_relative_occupied.iter().cloned());
        let env = RelativeSolveEnv {
            monitors: monitors.to_vec(),
            primary_effective_work_area,
            occupied_regions: all_occupied,
        };
        let pending_geom = runtime.pending_relative_geometry_saves.remove(&slot_cfg.id);
        let eff_geom = pending_geom.unwrap_or(*geometry);
        let mut monitor_tx_geoms = std::collections::HashMap::new();
        let sol = match solve_relative_slot(
            &RelativeSlotInput {
                slot_id: slot_cfg.id.clone(),
                anchor: ResolvedAnchorKind::Monitor {
                    selector: selector.clone(),
                    on_attach_display_name: win.origin_monitor.clone(),
                },
                geometry: eff_geom,
                destination: destination.clone(),
                min_width_px: *min_width_px,
                min_height_px: *min_height_px,
            },
            &env,
        ) {
            Ok(sol) => {
                if let Some(g) = pending_geom {
                    monitor_tx_geoms.insert(slot_cfg.id.clone(), g);
                }
                sol
            }
            Err(_) if pending_geom.is_some() => {
                let Ok(sol) = solve_relative_slot(
                    &RelativeSlotInput {
                        slot_id: slot_cfg.id.clone(),
                        anchor: ResolvedAnchorKind::Monitor {
                            selector: selector.clone(),
                            on_attach_display_name: win.origin_monitor.clone(),
                        },
                        geometry: *geometry,
                        destination: destination.clone(),
                        min_width_px: *min_width_px,
                        min_height_px: *min_height_px,
                    },
                    &env,
                ) else {
                    continue;
                };
                sol
            }
            Err(_) => continue,
        };
        let cross_monitor = win
            .origin_monitor
            .as_deref()
            .is_some_and(|m| m != sol.monitor_display_name);
        runtime
            .relative_slot_resolved_monitors
            .insert(slot_cfg.id.clone(), sol.monitor_display_name.clone());
        let mut mon_expand_bounds = std::collections::HashMap::new();
        if slot_cfg.allow_min_size_expand {
            if let Some(wa) = monitors
                .iter()
                .find(|m| m.display_name == sol.monitor_display_name)
                .map(|m| {
                    if m.is_primary {
                        primary_effective_work_area.unwrap_or(m.work_area)
                    } else {
                        m.work_area
                    }
                })
            {
                mon_expand_bounds.insert(slot_cfg.id.clone(), wa);
            }
        }
        let participant = GroupParticipantSpec {
            id: slot_cfg.id.clone(),
            role: GroupParticipantRole::Companion {
                slot_id: slot_cfg.id.clone(),
                allow_overlap: sol.allow_overlap,
            },
            hwnd: win.identity.hwnd,
            identity: win.identity.clone(),
            identity_epoch: win.identity_epoch,
            pre_tx_rect: win.current_rect,
            pre_tx_state: win.pre_tx_state,
            original_state: win.original_state,
            pre_tx_accepted_envelope: None,
            target_rect: sol.rect,
            expected_topmost: if slot_cfg.always_on_top {
                Some(true)
            } else {
                None
            },
            cross_monitor,
            on_primary_monitor: is_primary_mon(&sol.monitor_display_name),
        };
        let key = GroupTxKey {
            group_id: group_id.clone(),
            topology_gen: runtime.topology_gen,
            layout_generation: 0,
            apply_epoch,
        };
        if let Ok((tx, moves)) = ActiveGroupTransaction::start_with_native_gate(
            runtime,
            ownership,
            key,
            vec![participant],
            &screen_edge_occupied,
            &other_relative_occupied,
            None,
            None,
            None,
            &mut verify_identity,
            &mut try_claim_native,
            now,
        ) {
            runtime.active_group_transactions.insert(
                group_id,
                tx.with_proposed_relative_geometry_saves(monitor_tx_geoms)
                    .with_allow_min_size_expand(mon_expand_bounds, screen_edge_occupied.clone())
                    .with_primary_raw_work_area(primary_raw_work_area),
            );
            dispatched_moves.extend(moves);
        }
    }

    dispatched_moves
}
