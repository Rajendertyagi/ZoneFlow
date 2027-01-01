//! Runtime WinEvent handlers, drag-end recovery, delayed minimize/restore polling,
//! DockReconcile, Dock-before-Auto-Snap `WindowShown`, and bounded busy-claim retries
//! (WP-4 + WP-5, §§5.3, 6.2, 6.3).

use super::coordinator::{bind_slot_window, detach_slot, handle_identity_verification};
use super::relayout::plan_and_dispatch_relayout;
use super::{
    DockRuntime, DockSlotStatus, ManagedSlotRuntime, PendingVisibilityTransition,
    BUSY_CLAIM_DEADLINE, BUSY_CLAIM_MAX_ATTEMPTS, BUSY_CLAIM_RETRY_INTERVAL, DRAG_PROBE_INTERVAL,
    SELF_MOVE_SUPPRESSION_WINDOW, UIPI_STATIC_FALLBACK_WINDOW, VISIBILITY_POLL_INTERVAL,
    VISIBILITY_TRANSITION_DEADLINE,
};
use crate::core::config::{DockConfig, DockSlotConfig};
use crate::core::contracts::commands::{DockLifecycleEvent, DockReconcileReasons};
use crate::core::dock::{DockOwnershipRegistry, DockSide, ObservedWindowState, PendingMove};
use crate::core::engine_core::Rect;
use crate::platform::win32::{
    IdentityVerification, MoveSizeProbe, OriginalWindowState, WindowIdentity,
};
use std::time::Instant;

/// Tolerance (`±2 px` per edge) used to ignore self-moves and stationary frames (§5.3).
pub const GEOMETRY_TOLERANCE_PX: i32 = 2;

/// Outcome of confirming a user drag/resize completion on a docked window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UserMoveSizeOutcome {
    /// Window remained within its dock strip without thickness change -> snap back.
    SnapBack { slot_id: String },
    /// Window was resized along its inner edge (`learn_size_on_drag`) -> persist & relayout.
    Resized {
        slot_id: String,
        landed_px: i32,
        axis_extent_px: i32,
    },
    /// Window was dragged away past `drag_undock_threshold_px` -> cleanly undocked.
    Undocked {
        slot_id: String,
        floating_rect: Rect,
    },
    /// Stage 2 relative binding completed a user drag/resize (via normal `MoveSizeEnd`
    /// or bounded drag-end recovery) -> stage learned geometry / MakeRoom envelope & reconcile.
    RelativeCompleted { hwnd: isize, binding_epoch: u64 },
}

/// Decision emitted by [`evaluate_window_shown_for_dock`] for a newly shown window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowShownDecision {
    /// Zero armed dock slots matched: caller may run normal Auto-Snap if `auto_snap_eligible`.
    RunAutoSnap,
    /// Matched a unique armed dock slot (caller must claim synchronously via
    /// `Inner::claim_dock_tentative` and suppress Auto-Snap).
    ClaimSlot { slot_id: String },
    /// Multiple competing slots matched the same window: marked `CompetingSlots`,
    /// suppress Auto-Snap.
    CompetingSlots { slot_ids: Vec<String> },
    /// Matched an unbound App Anchor that has enabled relative companion slots waiting
    /// to attach; caller should run relative group reconciliation.
    ReconcileAnchor { anchor_id: String },
    /// Suppressed (e.g. dock-protected or no-op).
    NoOp,
}

/// True when `a` and `b` match within `±tol` px on every edge.
pub fn rect_within_tolerance(a: Rect, b: Rect, tol: i32) -> bool {
    (a.x - b.x).abs() <= tol
        && (a.y - b.y).abs() <= tol
        && ((a.x + a.w) - (b.x + b.w)).abs() <= tol
        && ((a.y + a.h) - (b.y + b.h)).abs() <= tol
}

/// True while `now` is within the `150 ms` self-move suppression window for `slot`.
pub fn is_within_self_move_suppression(slot: &ManagedSlotRuntime, now: Instant) -> bool {
    slot.last_programmatic_move_at
        .is_some_and(|t| now.saturating_duration_since(t) < SELF_MOVE_SUPPRESSION_WINDOW)
}

/// Compute how far `rect` has been dragged away from the docked edge of `raw_work_area`.
pub fn edge_drag_away_distance_px(side: DockSide, raw: Rect, rect: Rect) -> i32 {
    match side {
        DockSide::Left => (rect.x - raw.x).abs(),
        DockSide::Right => ((raw.x + raw.w) - (rect.x + rect.w)).abs(),
        DockSide::Top => (rect.y - raw.y).abs(),
        DockSide::Bottom => ((raw.y + raw.h) - (rect.y + rect.h)).abs(),
    }
}

/// Thickness of `rect` along the slot's dock axis (`w` for Left/Right, `h` for Top/Bottom)
/// and the corresponding display work-area axis extent.
pub fn slot_axis_metrics(side: DockSide, raw: Rect, rect: Rect) -> (i32, i32) {
    match side {
        DockSide::Left | DockSide::Right => (rect.w, raw.w),
        DockSide::Top | DockSide::Bottom => (rect.h, raw.h),
    }
}

/// Look up the bound slot matching `(hwnd, binding_epoch)`. Drops stale-epoch events.
pub fn find_slot_id_for_binding(
    runtime: &DockRuntime,
    hwnd: isize,
    binding_epoch: u64,
) -> Option<String> {
    if binding_epoch == 0 {
        return None;
    }
    runtime
        .slots
        .values()
        .find(|s| s.attached_hwnd() == Some(hwnd) && s.identity_epoch == binding_epoch)
        .map(|s| s.slot_id.clone())
}

/// Process a `DockGeometryBatch` (`EVENT_OBJECT_LOCATIONCHANGE`) with stale-epoch filtering,
/// `150 ms` self-move suppression, `±2 px` tolerance, and mid-drag suspension (§5.3).
///
/// Returns slot IDs that drifted externally and require snap-back / relayout.
pub fn handle_dock_geometry_batch<FObs>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    raw_work_area: Rect,
    updates: &[(isize, u64)],
    now: Instant,
    mut observe: FObs,
) -> (Vec<String>, bool)
where
    FObs: FnMut(isize) -> Option<ObservedWindowState>,
{
    let mut needs_snapback = Vec::new();
    let mut state_changed = false;

    for &(hwnd, binding_epoch) in updates {
        let Some(slot_id) = find_slot_id_for_binding(runtime, hwnd, binding_epoch) else {
            // Stale binding_epoch or unbound HWND: drop silently.
            continue;
        };
        if runtime.queue.active(hwnd).is_some() || runtime.queue.is_quarantined(hwnd) {
            continue;
        }
        let Some(observed) = observe(hwnd) else {
            continue;
        };

        let (in_movesize, suppressed, expected_rect, status) = {
            let slot = &runtime.slots[&slot_id];
            (
                slot.in_user_movesize,
                is_within_self_move_suppression(slot, now),
                slot.last_landed_rect,
                slot.status,
            )
        };

        if in_movesize {
            // Mid-drag: suspend snap-back and record latest observed frame for UIPI fallback.
            if let Some(slot) = runtime.slots.get_mut(&slot_id) {
                let unchanged = slot.movesize_last_frame.is_some_and(|prev| {
                    rect_within_tolerance(prev, observed.visible, GEOMETRY_TOLERANCE_PX)
                });
                if !unchanged {
                    slot.movesize_last_frame = Some(observed.visible);
                    slot.movesize_static_since = Some(now);
                }
            }
            continue;
        }

        if status == DockSlotStatus::Minimized || observed.is_iconic {
            continue;
        }

        if suppressed {
            continue;
        }

        if expected_rect
            .is_some_and(|exp| rect_within_tolerance(exp, observed.visible, GEOMETRY_TOLERANCE_PX))
        {
            continue;
        }

        // External maximize override: cleanly undock and latch `auto_reattach_suppressed`.
        if observed.is_zoomed {
            let had_always_on_top = runtime
                .applied_dock_slots
                .get(&slot_id)
                .is_some_and(|c| c.always_on_top);
            if undock_slot_immediately(
                runtime,
                ownership,
                raw_work_area,
                &slot_id,
                None,
                had_always_on_top,
            )
            .is_some()
            {
                state_changed = true;
            }
            continue;
        }

        if !needs_snapback.contains(&slot_id) {
            needs_snapback.push(slot_id);
        }
    }

    (needs_snapback, state_changed)
}

/// Shared immediate-undock helper used by drag-to-undock (`finalize_user_movesize`)
/// and external maximize override (`handle_dock_geometry_batch`).
///
/// Preserves Milestone 1 quarantine and active-transaction invariants: refuses to
/// mutate quarantined or active-move slots, prunes `in_flight_by_gen`,
/// `transaction_identities`, and `original_states`, and queues an async
/// `HWND_NOTOPMOST` clear whenever `had_always_on_top` was applied over a
/// non-topmost original window.
fn undock_slot_immediately(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    raw_work_area: Rect,
    slot_id: &str,
    saved_floating_rect: Option<Rect>,
    had_always_on_top: bool,
) -> Option<isize> {
    let (hwnd, epoch, identity_opt) = {
        let slot = runtime.slots.get(slot_id)?;
        if slot.status == DockSlotStatus::Quarantined {
            return None;
        }
        let identity = slot.attached_identity.clone()?;
        (identity.hwnd, slot.identity_epoch, Some(identity))
    };
    if runtime.queue.is_quarantined(hwnd) || runtime.queue.active(hwnd).is_some() {
        return None;
    }

    let was_originally_topmost = runtime
        .original_state(hwnd, epoch)
        .is_some_and(|o| o.was_topmost);
    if had_always_on_top && !was_originally_topmost {
        if let Some(identity) = identity_opt {
            runtime.push_pending_topmost_clear(super::PendingTopmostClear {
                slot_id: slot_id.to_string(),
                identity,
                identity_epoch: epoch,
            });
        }
    }

    if let Some(slot) = runtime.slots.get_mut(slot_id) {
        if let Some(rect) = saved_floating_rect {
            slot.saved_floating_rect = Some(rect);
        }
        slot.attached_identity = None;
        slot.bound_target = None;
        slot.last_landed_rect = None;
        slot.last_landed_generation = None;
        slot.status = DockSlotStatus::Watching;
        slot.auto_reattach_suppressed = true;
        slot.clear_movesize_tracking();
        slot.pending_visibility = None;
    }
    runtime.occupied_exclusions.remove(slot_id);
    runtime
        .committed_reservations
        .retain(|r| r.slot_id != slot_id);
    let gens: Vec<u64> = runtime.in_flight_by_gen.keys().copied().collect();
    for g in gens {
        runtime.prune_in_flight_slot(g, slot_id);
    }
    runtime.prune_stale_transaction_identities();
    ownership.release_hwnd(hwnd);
    runtime.mark_native_sync_dirty();
    runtime.refresh_tiling_deferred(raw_work_area);
    Some(hwnd)
}

/// Finalize a confirmed user drag/resize on `slot_id` (either from `MoveSizeEnd` or from
/// bounded `GetGUIThreadInfo` / UIPI static-frame drag-end recovery).
pub fn finalize_user_movesize(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    dock_cfg: &DockConfig,
    raw_work_area: Rect,
    slot_id: &str,
    observed_visible: Rect,
) -> Option<UserMoveSizeOutcome> {
    let (side, expected_rect, slot_cfg, blocked) = {
        let slot = runtime.slots.get_mut(slot_id)?;
        slot.clear_movesize_tracking();
        let hwnd = slot.attached_hwnd()?;
        let blocked =
            slot.status == DockSlotStatus::Quarantined || runtime.queue.is_quarantined(hwnd);
        let cfg = runtime
            .applied_dock_slots
            .get(slot_id)
            .or_else(|| dock_cfg.slots.iter().find(|s| s.id == slot_id))
            .cloned();
        (slot.side, slot.last_landed_rect, cfg, blocked)
    };
    if blocked {
        return None;
    }

    let drag_threshold = dock_cfg.drag_undock_threshold_px.max(1);
    let edge_dist = edge_drag_away_distance_px(side, raw_work_area, observed_visible);

    let allow_drag_undock = slot_cfg.as_ref().is_none_or(|c| c.drag_to_undock);
    if edge_dist > drag_threshold {
        if !allow_drag_undock {
            return Some(UserMoveSizeOutcome::SnapBack {
                slot_id: slot_id.to_string(),
            });
        }
        // Titlebar drag-away -> cleanly undock without snapping back, save floating rect if
        // configured, restore non-topmost if `always_on_top` was applied, and latch
        // `auto_reattach_suppressed = true`.
        let remember_floating = slot_cfg.as_ref().is_some_and(|c| c.remember_floating_rect);
        let had_always_on_top = slot_cfg.as_ref().is_some_and(|c| c.always_on_top);
        undock_slot_immediately(
            runtime,
            ownership,
            raw_work_area,
            slot_id,
            remember_floating.then_some(observed_visible),
            had_always_on_top,
        )?;
        return Some(UserMoveSizeOutcome::Undocked {
            slot_id: slot_id.to_string(),
            floating_rect: observed_visible,
        });
    }

    let (landed_px, axis_extent_px) = slot_axis_metrics(side, raw_work_area, observed_visible);
    let expected_px = expected_rect.map(|r| slot_axis_metrics(side, raw_work_area, r).0);
    let thickness_changed =
        expected_px.is_none_or(|exp| (landed_px - exp).abs() > GEOMETRY_TOLERANCE_PX);
    let learn_on_drag = slot_cfg.as_ref().is_none_or(|c| c.learn_size_on_drag);

    if thickness_changed && learn_on_drag && landed_px > 0 {
        return Some(UserMoveSizeOutcome::Resized {
            slot_id: slot_id.to_string(),
            landed_px,
            axis_extent_px,
        });
    }

    Some(UserMoveSizeOutcome::SnapBack {
        slot_id: slot_id.to_string(),
    })
}

/// Unified tracked-target lookup across ScreenEdge slots and Stage 2 relative bindings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackedTargetRef {
    ScreenEdge(String),
    RelativeBinding {
        key: String,
        owner_key: crate::core::dock::DockOwnerKey,
    },
}

/// Resolve `(hwnd, binding_epoch)` against both `runtime.slots` and `runtime.relative_bindings`.
pub fn resolve_tracked_target_ref(
    runtime: &DockRuntime,
    hwnd: isize,
    binding_epoch: u64,
) -> Option<TrackedTargetRef> {
    if let Some(slot_id) = find_slot_id_for_binding(runtime, hwnd, binding_epoch) {
        return Some(TrackedTargetRef::ScreenEdge(slot_id));
    }
    runtime
        .relative_bindings
        .iter()
        .find(|(_, b)| b.hwnd == hwnd && b.identity_epoch == binding_epoch)
        .map(|(k, b)| TrackedTargetRef::RelativeBinding {
            key: k.clone(),
            owner_key: b.owner_key.clone(),
        })
}

/// Process a `DockLifecycleBatch` (in-order lifecycle events from `DockEventProducer`).
///
/// Returns `(movesize_outcomes, shown_candidates, relayout_needed, state_changed)`.
#[allow(clippy::too_many_arguments)]
pub fn handle_dock_lifecycle_batch<FObs, FId>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    dock_cfg: &DockConfig,
    raw_work_area: Rect,
    events: &[DockLifecycleEvent],
    now: Instant,
    mut observe: FObs,
    mut verify_identity: FId,
) -> (Vec<UserMoveSizeOutcome>, Vec<(isize, bool)>, bool, bool)
where
    FObs: FnMut(isize) -> Option<ObservedWindowState>,
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
{
    let mut movesize_outcomes = Vec::new();
    let mut shown_candidates = Vec::new();
    let mut relayout_needed = false;
    let mut state_changed = false;

    for ev in events {
        match *ev {
            DockLifecycleEvent::MoveSizeStart {
                hwnd,
                binding_epoch,
            } => {
                if let Some(target_ref) = resolve_tracked_target_ref(runtime, hwnd, binding_epoch) {
                    match target_ref {
                        TrackedTargetRef::ScreenEdge(slot_id) => {
                            if let Some(slot) = runtime.slots.get_mut(&slot_id) {
                                slot.in_user_movesize = true;
                                slot.movesize_inactive_streak = 0;
                                slot.movesize_last_frame =
                                    observe(hwnd).map(|o| o.visible).or(slot.last_landed_rect);
                                slot.movesize_static_since = Some(now);
                                slot.next_movesize_probe_at = Some(now + DRAG_PROBE_INTERVAL);
                            }
                        }
                        TrackedTargetRef::RelativeBinding { .. } => {
                            let last_frame = observe(hwnd).map(|o| o.visible);
                            runtime.active_relative_movesize_hwnds.insert(
                                hwnd,
                                super::RelativeMoveSizeState {
                                    binding_epoch,
                                    movesize_inactive_streak: 0,
                                    movesize_last_frame: last_frame,
                                    movesize_static_since: Some(now),
                                    next_movesize_probe_at: now + DRAG_PROBE_INTERVAL,
                                },
                            );
                        }
                    }
                }
            }
            DockLifecycleEvent::MoveSizeEnd {
                hwnd,
                binding_epoch,
            } => {
                if let Some(target_ref) = resolve_tracked_target_ref(runtime, hwnd, binding_epoch) {
                    match target_ref {
                        TrackedTargetRef::ScreenEdge(slot_id) => {
                            let observed_rect = observe(hwnd)
                                .map(|o| o.visible)
                                .or_else(|| {
                                    runtime.slots.get(&slot_id).and_then(|s| s.last_landed_rect)
                                })
                                .unwrap_or(raw_work_area);
                            if let Some(outcome) = finalize_user_movesize(
                                runtime,
                                ownership,
                                dock_cfg,
                                raw_work_area,
                                &slot_id,
                                observed_rect,
                            ) {
                                if matches!(
                                    outcome,
                                    UserMoveSizeOutcome::Undocked { .. }
                                        | UserMoveSizeOutcome::Resized { .. }
                                ) {
                                    relayout_needed = true;
                                    state_changed = true;
                                }
                                movesize_outcomes.push(outcome);
                            }
                        }
                        TrackedTargetRef::RelativeBinding { .. } => {
                            runtime.active_relative_movesize_hwnds.remove(&hwnd);
                            movesize_outcomes.push(UserMoveSizeOutcome::RelativeCompleted {
                                hwnd,
                                binding_epoch,
                            });
                            relayout_needed = true;
                            state_changed = true;
                        }
                    }
                }
            }
            DockLifecycleEvent::MinimizeStart {
                hwnd,
                binding_epoch,
            } => {
                if let Some(target_ref) = resolve_tracked_target_ref(runtime, hwnd, binding_epoch) {
                    match target_ref {
                        TrackedTargetRef::ScreenEdge(slot_id) => {
                            if let Some(slot) = runtime.slots.get_mut(&slot_id) {
                                // Last-event-wins delayed minimize verification (40ms poll, 600ms deadline).
                                slot.pending_visibility = Some(PendingVisibilityTransition {
                                    expected_iconic: true,
                                    deadline: now + VISIBILITY_TRANSITION_DEADLINE,
                                    next_poll_at: now,
                                });
                            }
                        }
                        TrackedTargetRef::RelativeBinding { owner_key, .. } => {
                            match owner_key {
                                crate::core::dock::DockOwnerKey::Slot(ref sid) => {
                                    let _ = handle_companion_visibility_event(
                                        runtime,
                                        ownership,
                                        dock_cfg,
                                        raw_work_area,
                                        sid,
                                        hwnd,
                                        binding_epoch,
                                        now,
                                        &mut observe,
                                        &mut verify_identity,
                                    );
                                }
                                crate::core::dock::DockOwnerKey::AnchorGroup(ref anchor_id) => {
                                    let _ = handle_anchor_visibility_hidden(
                                        runtime,
                                        ownership,
                                        dock_cfg,
                                        raw_work_area,
                                        anchor_id,
                                        hwnd,
                                        binding_epoch,
                                        now,
                                        &mut observe,
                                        &mut verify_identity,
                                    );
                                }
                            }
                            relayout_needed = true;
                            state_changed = true;
                        }
                    }
                }
            }
            DockLifecycleEvent::MinimizeEnd {
                hwnd,
                binding_epoch,
            } => {
                if let Some(target_ref) = resolve_tracked_target_ref(runtime, hwnd, binding_epoch) {
                    match target_ref {
                        TrackedTargetRef::ScreenEdge(slot_id) => {
                            if let Some(slot) = runtime.slots.get_mut(&slot_id) {
                                // Last-event-wins delayed restore verification (40ms poll, 600ms deadline).
                                slot.pending_visibility = Some(PendingVisibilityTransition {
                                    expected_iconic: false,
                                    deadline: now + VISIBILITY_TRANSITION_DEADLINE,
                                    next_poll_at: now,
                                });
                            }
                        }
                        TrackedTargetRef::RelativeBinding { owner_key, .. } => {
                            match owner_key {
                                crate::core::dock::DockOwnerKey::Slot(ref sid) => {
                                    let _ = handle_companion_visibility_event(
                                        runtime,
                                        ownership,
                                        dock_cfg,
                                        raw_work_area,
                                        sid,
                                        hwnd,
                                        binding_epoch,
                                        now,
                                        &mut observe,
                                        &mut verify_identity,
                                    );
                                }
                                crate::core::dock::DockOwnerKey::AnchorGroup(ref anchor_id) => {
                                    let _ = handle_anchor_visibility_shown(
                                        runtime,
                                        ownership,
                                        dock_cfg,
                                        raw_work_area,
                                        anchor_id,
                                        hwnd,
                                        binding_epoch,
                                        now,
                                        &mut observe,
                                        &mut verify_identity,
                                    );
                                }
                            }
                            relayout_needed = true;
                            state_changed = true;
                        }
                    }
                }
            }
            DockLifecycleEvent::Destroyed {
                hwnd,
                binding_epoch,
            } => {
                let Some(target_ref) = resolve_tracked_target_ref(runtime, hwnd, binding_epoch)
                else {
                    continue;
                };
                let identity = match &target_ref {
                    TrackedTargetRef::ScreenEdge(slot_id) => runtime
                        .slots
                        .get(slot_id)
                        .and_then(|s| s.attached_identity.clone()),
                    TrackedTargetRef::RelativeBinding { key, .. } => runtime
                        .relative_bindings
                        .get(key)
                        .map(|b| b.identity.clone()),
                };
                let res = identity
                    .as_ref()
                    .map(&mut verify_identity)
                    .unwrap_or(IdentityVerification::ConfirmedGoneOrReplaced);
                if handle_identity_verification(
                    runtime,
                    ownership,
                    raw_work_area,
                    hwnd,
                    binding_epoch,
                    res,
                ) {
                    relayout_needed = true;
                    state_changed = true;
                }
            }
            DockLifecycleEvent::WindowShown {
                hwnd,
                auto_snap_eligible,
            } => {
                if let Some((_key, binding)) = runtime
                    .relative_bindings
                    .iter()
                    .find(|(_, b)| b.hwnd == hwnd)
                    .map(|(k, b)| (k.clone(), b.clone()))
                {
                    let owner_key = binding.owner_key.clone();
                    let res = verify_identity(&binding.identity);
                    match res {
                        IdentityVerification::ConfirmedGoneOrReplaced => {
                            if handle_identity_verification(
                                runtime,
                                ownership,
                                raw_work_area,
                                hwnd,
                                binding.identity_epoch,
                                res,
                            ) {
                                relayout_needed = true;
                                state_changed = true;
                            }
                            // Recycled HWND: allow normal WindowShown evaluation for the new window.
                            shown_candidates.push((hwnd, auto_snap_eligible));
                        }
                        IdentityVerification::Match => match owner_key {
                            crate::core::dock::DockOwnerKey::AnchorGroup(ref anchor_id) => {
                                if handle_anchor_visibility_shown(
                                    runtime,
                                    ownership,
                                    dock_cfg,
                                    raw_work_area,
                                    anchor_id,
                                    hwnd,
                                    binding.identity_epoch,
                                    now,
                                    &mut observe,
                                    &mut verify_identity,
                                ) {
                                    relayout_needed = true;
                                    state_changed = true;
                                }
                            }
                            crate::core::dock::DockOwnerKey::Slot(ref sid) => {
                                if handle_companion_visibility_event(
                                    runtime,
                                    ownership,
                                    dock_cfg,
                                    raw_work_area,
                                    sid,
                                    hwnd,
                                    binding.identity_epoch,
                                    now,
                                    &mut observe,
                                    &mut verify_identity,
                                ) {
                                    relayout_needed = true;
                                    state_changed = true;
                                }
                            }
                        },
                        IdentityVerification::QueryFailure => {}
                    }
                } else {
                    shown_candidates.push((hwnd, auto_snap_eligible));
                }
            }
            DockLifecycleEvent::Hidden {
                hwnd,
                binding_epoch,
            } => {
                if let Some(target_ref) = resolve_tracked_target_ref(runtime, hwnd, binding_epoch) {
                    let identity = match &target_ref {
                        TrackedTargetRef::ScreenEdge(slot_id) => runtime
                            .slots
                            .get(slot_id)
                            .and_then(|s| s.attached_identity.clone()),
                        TrackedTargetRef::RelativeBinding { key, .. } => runtime
                            .relative_bindings
                            .get(key)
                            .map(|b| b.identity.clone()),
                    };
                    if let Some(id) = identity.as_ref() {
                        let res = verify_identity(id);
                        match res {
                            IdentityVerification::ConfirmedGoneOrReplaced => {
                                if handle_identity_verification(
                                    runtime,
                                    ownership,
                                    raw_work_area,
                                    hwnd,
                                    binding_epoch,
                                    res,
                                ) {
                                    relayout_needed = true;
                                    state_changed = true;
                                }
                            }
                            IdentityVerification::Match => {
                                if let TrackedTargetRef::RelativeBinding { owner_key, .. } =
                                    target_ref
                                {
                                    match owner_key {
                                        crate::core::dock::DockOwnerKey::AnchorGroup(
                                            ref anchor_id,
                                        ) => {
                                            if handle_anchor_visibility_hidden(
                                                runtime,
                                                ownership,
                                                dock_cfg,
                                                raw_work_area,
                                                anchor_id,
                                                hwnd,
                                                binding_epoch,
                                                now,
                                                &mut observe,
                                                &mut verify_identity,
                                            ) {
                                                relayout_needed = true;
                                                state_changed = true;
                                            }
                                        }
                                        crate::core::dock::DockOwnerKey::Slot(ref sid) => {
                                            if handle_companion_visibility_event(
                                                runtime,
                                                ownership,
                                                dock_cfg,
                                                raw_work_area,
                                                sid,
                                                hwnd,
                                                binding_epoch,
                                                now,
                                                &mut observe,
                                                &mut verify_identity,
                                            ) {
                                                relayout_needed = true;
                                                state_changed = true;
                                            }
                                        }
                                    }
                                }
                            }
                            IdentityVerification::QueryFailure => {}
                        }
                    }
                }
            }
            DockLifecycleEvent::PowerSuspend => {
                runtime.on_power_suspend();
            }
            DockLifecycleEvent::PowerResumeAutomatic => {
                runtime.on_power_resume_automatic(now);
            }
            DockLifecycleEvent::PowerResumeSuspend => {
                runtime.on_power_resume_suspend(now);
            }
            DockLifecycleEvent::SessionLock => {
                runtime.on_session_lock();
            }
            DockLifecycleEvent::SessionUnlock => {
                runtime.on_session_unlock(now);
            }
            DockLifecycleEvent::WtsRegistrationDegraded => {
                runtime.on_wts_registration_failed();
            }
        }
    }

    (
        movesize_outcomes,
        shown_candidates,
        relayout_needed,
        state_changed,
    )
}

/// Evaluate bounded `GetGUIThreadInfo` / UIPI static-frame drag-end recovery probes (§5.3).
#[allow(clippy::too_many_arguments)]
pub fn step_drag_recovery_probes<FProbe, FObs, FLBtn>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    dock_cfg: &DockConfig,
    raw_work_area: Rect,
    now: Instant,
    mut probe_movesize: FProbe,
    mut observe: FObs,
    mut is_lbutton_down: FLBtn,
) -> (Vec<UserMoveSizeOutcome>, bool)
where
    FProbe: FnMut(isize) -> MoveSizeProbe,
    FObs: FnMut(isize) -> Option<ObservedWindowState>,
    FLBtn: FnMut() -> bool,
{
    let due_slots: Vec<(String, isize)> = runtime
        .slots
        .values()
        .filter(|s| s.in_user_movesize && s.next_movesize_probe_at.is_some_and(|t| now >= t))
        .filter_map(|s| s.attached_hwnd().map(|h| (s.slot_id.clone(), h)))
        .collect();

    let mut outcomes = Vec::new();
    let mut state_changed = false;

    for (slot_id, hwnd) in due_slots {
        match probe_movesize(hwnd) {
            MoveSizeProbe::Active => {
                if let Some(slot) = runtime.slots.get_mut(&slot_id) {
                    slot.movesize_inactive_streak = 0;
                    slot.next_movesize_probe_at = Some(now + DRAG_PROBE_INTERVAL);
                }
            }
            MoveSizeProbe::Inactive => {
                let confirmed = if let Some(slot) = runtime.slots.get_mut(&slot_id) {
                    slot.movesize_inactive_streak = slot.movesize_inactive_streak.saturating_add(1);
                    if slot.movesize_inactive_streak >= 2 {
                        true
                    } else {
                        slot.next_movesize_probe_at = Some(now + DRAG_PROBE_INTERVAL);
                        false
                    }
                } else {
                    false
                };
                if confirmed {
                    let observed_rect = observe(hwnd)
                        .map(|o| o.visible)
                        .or_else(|| runtime.slots.get(&slot_id).and_then(|s| s.last_landed_rect))
                        .unwrap_or(raw_work_area);
                    if let Some(outcome) = finalize_user_movesize(
                        runtime,
                        ownership,
                        dock_cfg,
                        raw_work_area,
                        &slot_id,
                        observed_rect,
                    ) {
                        state_changed = true;
                        outcomes.push(outcome);
                    }
                }
            }
            MoveSizeProbe::Unavailable => {
                // UIPI fallback: if frame has been unchanged for >= 1,500 ms AND left mouse
                // button is up, confirm drag end.
                let observed_rect = observe(hwnd).map(|o| o.visible);
                let uipi_done = if let Some(slot) = runtime.slots.get_mut(&slot_id) {
                    if let Some(rect) = observed_rect {
                        let unchanged = slot.movesize_last_frame.is_some_and(|prev| {
                            rect_within_tolerance(prev, rect, GEOMETRY_TOLERANCE_PX)
                        });
                        if !unchanged {
                            slot.movesize_last_frame = Some(rect);
                            slot.movesize_static_since = Some(now);
                            slot.next_movesize_probe_at = Some(now + DRAG_PROBE_INTERVAL);
                            false
                        } else {
                            let static_since = slot.movesize_static_since.get_or_insert(now);
                            if now.saturating_duration_since(*static_since)
                                >= UIPI_STATIC_FALLBACK_WINDOW
                                && !is_lbutton_down()
                            {
                                true
                            } else {
                                slot.next_movesize_probe_at = Some(now + DRAG_PROBE_INTERVAL);
                                false
                            }
                        }
                    } else {
                        slot.next_movesize_probe_at = Some(now + DRAG_PROBE_INTERVAL);
                        false
                    }
                } else {
                    false
                };
                if uipi_done {
                    let rect = observed_rect
                        .or_else(|| runtime.slots.get(&slot_id).and_then(|s| s.last_landed_rect))
                        .unwrap_or(raw_work_area);
                    if let Some(outcome) = finalize_user_movesize(
                        runtime,
                        ownership,
                        dock_cfg,
                        raw_work_area,
                        &slot_id,
                        rect,
                    ) {
                        state_changed = true;
                        outcomes.push(outcome);
                    }
                }
            }
        }
    }

    // Bounded drag-end recovery for Stage 2 relative bindings so a missed `MoveSizeEnd`
    // or destroyed window can never leave relative docking permanently suspended.
    let due_relative_hwnds: Vec<isize> = runtime
        .active_relative_movesize_hwnds
        .iter()
        .filter(|(_, s)| now >= s.next_movesize_probe_at)
        .map(|(&h, _)| h)
        .collect();

    for hwnd in due_relative_hwnds {
        if !runtime.relative_bindings.values().any(|b| b.hwnd == hwnd) {
            runtime.active_relative_movesize_hwnds.remove(&hwnd);
            state_changed = true;
            continue;
        }
        match probe_movesize(hwnd) {
            MoveSizeProbe::Active => {
                if let Some(st) = runtime.active_relative_movesize_hwnds.get_mut(&hwnd) {
                    st.movesize_inactive_streak = 0;
                    st.next_movesize_probe_at = now + DRAG_PROBE_INTERVAL;
                }
            }
            MoveSizeProbe::Inactive => {
                let confirmed =
                    if let Some(st) = runtime.active_relative_movesize_hwnds.get_mut(&hwnd) {
                        st.movesize_inactive_streak = st.movesize_inactive_streak.saturating_add(1);
                        if st.movesize_inactive_streak >= 2 {
                            Some(st.binding_epoch)
                        } else {
                            st.next_movesize_probe_at = now + DRAG_PROBE_INTERVAL;
                            None
                        }
                    } else {
                        None
                    };
                if let Some(binding_epoch) = confirmed {
                    runtime.active_relative_movesize_hwnds.remove(&hwnd);
                    outcomes.push(UserMoveSizeOutcome::RelativeCompleted {
                        hwnd,
                        binding_epoch,
                    });
                    state_changed = true;
                }
            }
            MoveSizeProbe::Unavailable => {
                let observed_rect = observe(hwnd).map(|o| o.visible);
                let uipi_done =
                    if let Some(st) = runtime.active_relative_movesize_hwnds.get_mut(&hwnd) {
                        if let Some(rect) = observed_rect {
                            let unchanged = st.movesize_last_frame.is_some_and(|prev| {
                                rect_within_tolerance(prev, rect, GEOMETRY_TOLERANCE_PX)
                            });
                            if !unchanged {
                                st.movesize_last_frame = Some(rect);
                                st.movesize_static_since = Some(now);
                                st.next_movesize_probe_at = now + DRAG_PROBE_INTERVAL;
                                None
                            } else {
                                let static_since = st.movesize_static_since.get_or_insert(now);
                                if now.saturating_duration_since(*static_since)
                                    >= UIPI_STATIC_FALLBACK_WINDOW
                                    && !is_lbutton_down()
                                {
                                    Some((true, st.binding_epoch))
                                } else {
                                    st.next_movesize_probe_at = now + DRAG_PROBE_INTERVAL;
                                    None
                                }
                            }
                        } else {
                            // Window can no longer be observed (destroyed/invalid): clear drag hold
                            // without staging learned geometry.
                            Some((false, st.binding_epoch))
                        }
                    } else {
                        None
                    };
                if let Some((live_window, binding_epoch)) = uipi_done {
                    runtime.active_relative_movesize_hwnds.remove(&hwnd);
                    if live_window {
                        outcomes.push(UserMoveSizeOutcome::RelativeCompleted {
                            hwnd,
                            binding_epoch,
                        });
                    }
                    state_changed = true;
                }
            }
        }
    }

    (outcomes, state_changed)
}

/// Stage learned relative geometry and/or `MakeRoom` outer envelope updates after a user
/// drag/resize completes on a relative binding (shared by normal `MoveSizeEnd` and bounded
/// missed drag-end recovery).
///
/// Strictly gated on fresh 5-field identity verification and live visible/non-iconic/non-zoomed
/// Outcome of processing a relative-binding `MoveSizeEnd` completion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelativeDragOutcome {
    /// No active relative binding matched or 5-field identity verification failed.
    None,
    /// Anchor envelope or companion geometry was staged, or snap-back relayout is needed.
    Relayout,
    /// Relative companion was dragged away past `drag_undock_threshold_px` with `drag_to_undock`
    /// enabled and cleanly undocked (binding + ownership released, topmost clear queued if needed,
    /// `auto_reattach_suppressed` latched, manual identity cleared).
    Undocked {
        slot_id: String,
        floating_rect: Rect,
        save_floating_rect: bool,
    },
}

/// Stage a relative anchor envelope or companion geometry update after a user `MoveSizeEnd`
/// observation; proposed geometries remain staged in `pending_relative_geometry_saves` /
/// `pending_make_room_envelopes` until the verifying group transaction reaches `Committed`.
#[allow(clippy::too_many_arguments)]
pub fn stage_relative_drag_completion<FObs, FId, FMon, FHwndMon>(
    runtime: &mut DockRuntime,
    dock_cfg: &DockConfig,
    primary_effective_work_area: Rect,
    hwnd: isize,
    binding_epoch: u64,
    observe: FObs,
    verify_identity: FId,
    enumerate_monitors: FMon,
    monitor_for_hwnd: FHwndMon,
) -> bool
where
    FObs: FnMut(isize) -> Option<ObservedWindowState>,
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
    FMon: FnMut() -> Vec<crate::core::dock::MonitorInfo>,
    FHwndMon: FnMut(isize) -> Option<String>,
{
    matches!(
        stage_relative_drag_completion_with_undock(
            runtime,
            None,
            dock_cfg,
            primary_effective_work_area,
            hwnd,
            binding_epoch,
            observe,
            verify_identity,
            enumerate_monitors,
            monitor_for_hwnd,
        ),
        RelativeDragOutcome::Relayout
    )
}

/// Full relative `MoveSizeEnd` handler supporting both `drag_to_undock` (with `remember_floating_rect`
/// and `always_on_top` clear-on-undock) and `learn_size_on_drag` / `MakeRoom` envelope staging.
#[allow(clippy::too_many_arguments)]
pub fn stage_relative_drag_completion_with_undock<FObs, FId, FMon, FHwndMon>(
    runtime: &mut DockRuntime,
    ownership: Option<&mut DockOwnershipRegistry>,
    dock_cfg: &DockConfig,
    primary_effective_work_area: Rect,
    hwnd: isize,
    binding_epoch: u64,
    mut observe: FObs,
    mut verify_identity: FId,
    mut enumerate_monitors: FMon,
    mut monitor_for_hwnd: FHwndMon,
) -> RelativeDragOutcome
where
    FObs: FnMut(isize) -> Option<ObservedWindowState>,
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
    FMon: FnMut() -> Vec<crate::core::dock::MonitorInfo>,
    FHwndMon: FnMut(isize) -> Option<String>,
{
    let matched = runtime
        .relative_bindings
        .iter()
        .find(|(_, b)| b.hwnd == hwnd && (binding_epoch == 0 || b.identity_epoch == binding_epoch))
        .map(|(_, b)| b.clone());
    let Some(matched_binding) = matched else {
        return RelativeDragOutcome::None;
    };
    if verify_identity(&matched_binding.identity) != IdentityVerification::Match {
        return RelativeDragOutcome::None;
    }
    let mut staged_or_relayout = false;

    if let crate::core::dock::DockOwnerKey::AnchorGroup(ref anchor_id) = matched_binding.owner_key {
        let is_make_room = dock_cfg
            .app_anchors
            .iter()
            .find(|a| a.id == *anchor_id)
            .is_some_and(|a| a.mode == crate::core::config::AppAnchorMode::MakeRoom);
        if is_make_room {
            if let Some(obs) = observe(hwnd) {
                if !obs.is_iconic && obs.is_visible && !obs.is_zoomed {
                    let proposed_envelope = match (
                        runtime.make_room_accepted_envelopes.get(anchor_id).copied(),
                        runtime
                            .relative_occupancy
                            .get(anchor_id)
                            .and_then(|o| o.committed_rect),
                    ) {
                        (Some(prior_env), Some(committed_interior)) => {
                            let left_margin = committed_interior.x - prior_env.x;
                            let top_margin = committed_interior.y - prior_env.y;
                            let right_margin = (prior_env.x + prior_env.w)
                                - (committed_interior.x + committed_interior.w);
                            let bottom_margin = (prior_env.y + prior_env.h)
                                - (committed_interior.y + committed_interior.h);
                            Rect {
                                x: obs.visible.x - left_margin,
                                y: obs.visible.y - top_margin,
                                w: (obs.visible.w + left_margin + right_margin).max(1),
                                h: (obs.visible.h + top_margin + bottom_margin).max(1),
                            }
                        }
                        _ => obs.visible,
                    };
                    runtime
                        .pending_make_room_envelopes
                        .insert(anchor_id.clone(), proposed_envelope);
                    staged_or_relayout = true;
                }
            }
        }
    }

    if let crate::core::dock::DockOwnerKey::Slot(ref slot_id_ref) = matched_binding.owner_key {
        let slot_id = slot_id_ref.clone();
        let slot_cfg = dock_cfg.slots.iter().find(|s| s.id == slot_id).cloned();
        if let Some(slot_cfg) = slot_cfg {
            if let Some(obs) = observe(hwnd) {
                if !obs.is_iconic && obs.is_visible && !obs.is_zoomed {
                    // Check drag-away threshold against committed rect before treating as resize.
                    let drag_threshold = dock_cfg.drag_undock_threshold_px.max(1);
                    let dragged_away = runtime
                        .relative_occupancy
                        .get(&slot_id)
                        .and_then(|o| o.committed_rect)
                        .is_some_and(|committed| {
                            let left_delta = (obs.visible.x - committed.x).abs();
                            let right_delta = ((obs.visible.x + obs.visible.w)
                                - (committed.x + committed.w))
                                .abs();
                            let top_delta = (obs.visible.y - committed.y).abs();
                            let bottom_delta = ((obs.visible.y + obs.visible.h)
                                - (committed.y + committed.h))
                                .abs();
                            (left_delta > drag_threshold && right_delta > drag_threshold)
                                || (top_delta > drag_threshold && bottom_delta > drag_threshold)
                        });
                    if dragged_away {
                        if !slot_cfg.drag_to_undock {
                            return RelativeDragOutcome::Relayout;
                        }
                        if let Some(own) = ownership {
                            let orig =
                                runtime.take_original_state(hwnd, matched_binding.identity_epoch);
                            if slot_cfg.always_on_top && orig.is_none_or(|o| !o.was_topmost) {
                                runtime.push_pending_topmost_clear(super::PendingTopmostClear {
                                    slot_id: slot_id.clone(),
                                    identity: matched_binding.identity.clone(),
                                    identity_epoch: matched_binding.identity_epoch,
                                });
                            }
                            runtime.relative_bindings.remove(&slot_id);
                            runtime.relative_occupancy.remove(&slot_id);
                            runtime.visibility_tokens.remove(&slot_id);
                            runtime.pending_relative_geometry_saves.remove(&slot_id);
                            runtime
                                .manual_relative_companion_identities
                                .remove(&slot_id);
                            runtime.active_relative_movesize_hwnds.remove(&hwnd);
                            let held_by_newer = runtime.slots.values().any(|s| {
                                s.attached_hwnd() == Some(hwnd)
                                    && s.identity_epoch != matched_binding.identity_epoch
                            }) || runtime.relative_bindings.values().any(|b| {
                                b.hwnd == hwnd && b.identity_epoch != matched_binding.identity_epoch
                            });
                            if !held_by_newer {
                                own.release_owner(&matched_binding.owner_key);
                            }
                            let slot_rt =
                                runtime.slots.entry(slot_id.clone()).or_insert_with(|| {
                                    super::ManagedSlotRuntime::new(
                                        slot_id.clone(),
                                        slot_cfg.side,
                                        slot_cfg.reserve_space,
                                    )
                                });
                            slot_rt.auto_reattach_suppressed = true;
                            slot_rt.status = DockSlotStatus::Watching;
                            slot_rt.last_error = None;
                            runtime.mark_native_sync_dirty();
                            return RelativeDragOutcome::Undocked {
                                slot_id,
                                floating_rect: obs.visible,
                                save_floating_rect: slot_cfg.remember_floating_rect,
                            };
                        }
                    }

                    if slot_cfg.learn_size_on_drag {
                        if let crate::core::config::DockPlacement::Relative {
                            ref anchor,
                            geometry,
                            ref destination,
                            min_width_px,
                            min_height_px,
                            ..
                        } = slot_cfg.placement
                        {
                            let inverted = match anchor {
                                crate::core::config::DockAnchorRef::App { anchor_id } => {
                                    let mode = dock_cfg
                                        .app_anchors
                                        .iter()
                                        .find(|a| a.id == *anchor_id)
                                        .map(|a| a.mode);
                                    if mode == Some(crate::core::config::AppAnchorMode::MakeRoom) {
                                        if let (
                                            crate::core::config::RelativeGeometry::Edge {
                                                side,
                                                relation: crate::core::config::EdgeRelation::Inside,
                                                thickness,
                                                span: crate::core::config::EdgeSpan::Stretch,
                                                alignment,
                                                along_offset,
                                                gap,
                                            },
                                            Some(&accepted_env),
                                        ) = (
                                            geometry,
                                            runtime.make_room_accepted_envelopes.get(anchor_id),
                                        ) {
                                            crate::core::dock::invert_make_room_thickness(
                                                obs.visible,
                                                accepted_env,
                                                side,
                                                thickness,
                                            )
                                            .ok()
                                            .map(
                                                |new_thickness| {
                                                    crate::core::config::RelativeGeometry::Edge {
                                                    side,
                                                    relation:
                                                        crate::core::config::EdgeRelation::Inside,
                                                    thickness: new_thickness,
                                                    span: crate::core::config::EdgeSpan::Stretch,
                                                    alignment,
                                                    along_offset,
                                                    gap,
                                                }
                                                },
                                            )
                                        } else {
                                            None
                                        }
                                    } else {
                                        let anchor_rect = runtime
                                            .relative_bindings
                                            .get(anchor_id)
                                            .filter(|ab| {
                                                verify_identity(&ab.identity)
                                                    == IdentityVerification::Match
                                            })
                                            .and_then(|ab| observe(ab.hwnd).map(|o| o.visible));
                                        anchor_rect.and_then(|rect| {
                                            let monitors = if !runtime.cached_monitors.is_empty() {
                                                runtime.cached_monitors.clone()
                                            } else {
                                                let fresh = enumerate_monitors();
                                                if !fresh.is_empty() {
                                                    runtime.cached_monitors = fresh.clone();
                                                }
                                                fresh
                                            };
                                            let env = crate::core::dock::RelativeSolveEnv {
                                                monitors,
                                                primary_effective_work_area: Some(
                                                    primary_effective_work_area,
                                                ),
                                                occupied_regions: runtime
                                                    .all_relative_occupied_regions(),
                                            };
                                            crate::core::dock::invert_relative_geometry(
                                                &slot_id,
                                                obs.visible,
                                                geometry,
                                                &crate::core::dock::ResolvedAnchorKind::AppObserve {
                                                    anchor_id: anchor_id.clone(),
                                                    anchor_rect: rect,
                                                },
                                                destination,
                                                min_width_px,
                                                min_height_px,
                                                &env,
                                            )
                                            .ok()
                                        })
                                    }
                                }
                                crate::core::config::DockAnchorRef::Monitor { selector } => {
                                    let monitors = if !runtime.cached_monitors.is_empty() {
                                        runtime.cached_monitors.clone()
                                    } else {
                                        let fresh = enumerate_monitors();
                                        if !fresh.is_empty() {
                                            runtime.cached_monitors = fresh.clone();
                                        }
                                        fresh
                                    };
                                    let on_attach = monitor_for_hwnd(hwnd);
                                    let env = crate::core::dock::RelativeSolveEnv {
                                        monitors,
                                        primary_effective_work_area: Some(
                                            primary_effective_work_area,
                                        ),
                                        occupied_regions: runtime.all_relative_occupied_regions(),
                                    };
                                    crate::core::dock::invert_relative_geometry(
                                        &slot_id,
                                        obs.visible,
                                        geometry,
                                        &crate::core::dock::ResolvedAnchorKind::Monitor {
                                            selector: selector.clone(),
                                            on_attach_display_name: on_attach,
                                        },
                                        destination,
                                        min_width_px,
                                        min_height_px,
                                        &env,
                                    )
                                    .ok()
                                }
                            };
                            if let Some(new_geom) = inverted {
                                runtime
                                    .pending_relative_geometry_saves
                                    .insert(slot_id.clone(), new_geom);
                            }
                            staged_or_relayout = true;
                        }
                    }
                }
            }
        }
    }

    if staged_or_relayout {
        RelativeDragOutcome::Relayout
    } else {
        RelativeDragOutcome::None
    }
}

/// Evaluate delayed minimize/restore verification polls (`40 ms` poll, `600 ms` deadline, §5.3).
///
/// Returns `(relayout_needed, state_changed)`.
pub fn step_visibility_transitions<FVis, FId>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    raw_work_area: Rect,
    now: Instant,
    mut probe_visibility: FVis,
    mut verify_identity: FId,
) -> (bool, bool)
where
    FVis: FnMut(isize) -> (bool, bool, bool),
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
{
    let due_slots: Vec<(String, WindowIdentity, u64, PendingVisibilityTransition)> = runtime
        .slots
        .values()
        .filter_map(|s| {
            let pv = s.pending_visibility?;
            if now >= pv.next_poll_at || now >= pv.deadline {
                s.attached_identity
                    .clone()
                    .map(|id| (s.slot_id.clone(), id, s.identity_epoch, pv))
            } else {
                None
            }
        })
        .collect();

    let mut relayout_needed = false;
    let mut state_changed = false;

    for (slot_id, identity, identity_epoch, pv) in due_slots {
        let hwnd = identity.hwnd;
        // Verify full window identity BEFORE mutating slot visibility state so
        // a recycled HWND can never masquerade as the previously docked window.
        match verify_identity(&identity) {
            IdentityVerification::ConfirmedGoneOrReplaced => {
                if let Some(slot) = runtime.slots.get_mut(&slot_id) {
                    slot.pending_visibility = None;
                }
                if handle_identity_verification(
                    runtime,
                    ownership,
                    raw_work_area,
                    hwnd,
                    identity_epoch,
                    IdentityVerification::ConfirmedGoneOrReplaced,
                ) {
                    relayout_needed = true;
                    state_changed = true;
                }
                continue;
            }
            IdentityVerification::QueryFailure => {
                if let Some(slot) = runtime.slots.get_mut(&slot_id) {
                    if now >= pv.deadline {
                        slot.pending_visibility = None;
                    } else if let Some(ref mut cur) = slot.pending_visibility {
                        cur.next_poll_at = (now + VISIBILITY_POLL_INTERVAL).min(cur.deadline);
                    }
                }
                continue;
            }
            IdentityVerification::Match => {}
        }

        let (is_window, is_visible, is_iconic) = probe_visibility(hwnd);
        if !is_window {
            if let Some(slot) = runtime.slots.get_mut(&slot_id) {
                slot.pending_visibility = None;
            }
            if handle_identity_verification(
                runtime,
                ownership,
                raw_work_area,
                hwnd,
                identity_epoch,
                IdentityVerification::ConfirmedGoneOrReplaced,
            ) {
                relayout_needed = true;
                state_changed = true;
            }
            continue;
        }

        // Treat both iconic (minimized) and hidden (`!is_visible`, e.g. hide-to-tray)
        // windows as non-occupying so reservations are never held for invisible windows.
        let effectively_hidden = is_iconic || !is_visible;
        let reached = effectively_hidden == pv.expected_iconic;
        let expired = now >= pv.deadline;
        if !reached && !expired {
            if let Some(slot) = runtime.slots.get_mut(&slot_id) {
                if let Some(ref mut cur) = slot.pending_visibility {
                    cur.next_poll_at = (now + VISIBILITY_POLL_INTERVAL).min(cur.deadline);
                }
            }
            continue;
        }

        // Reached target state OR 600 ms deadline expired: reconcile via the shared
        // quarantine-safe visibility transition helper.
        //
        // Never discard a minimize/restore event while an active transaction is in
        // flight on `hwnd`: keep `pending_visibility` armed until the bounded active
        // transaction settles (or enters quarantine / confirms gone).
        let is_quarantined = runtime.queue.is_quarantined(hwnd)
            || runtime
                .slots
                .get(&slot_id)
                .is_some_and(|s| s.status == DockSlotStatus::Quarantined);
        if is_quarantined {
            if let Some(slot) = runtime.slots.get_mut(&slot_id) {
                slot.pending_visibility = None;
            }
            continue;
        }
        if runtime.queue.active(hwnd).is_some() {
            if let Some(slot) = runtime.slots.get_mut(&slot_id) {
                if let Some(ref mut cur) = slot.pending_visibility {
                    let next_poll = now + VISIBILITY_POLL_INTERVAL;
                    cur.next_poll_at = next_poll;
                    if cur.deadline < next_poll {
                        cur.deadline = next_poll;
                    }
                }
            }
            continue;
        }

        if let Some(slot) = runtime.slots.get_mut(&slot_id) {
            slot.pending_visibility = None;
        }
        let (relayout, changed) =
            apply_slot_visibility_state(runtime, &slot_id, hwnd, raw_work_area, effectively_hidden);
        if relayout {
            relayout_needed = true;
        }
        if changed {
            state_changed = true;
        }
    }

    (relayout_needed, state_changed)
}

/// Shared authoritative visibility transition helper used by BOTH
/// [`step_visibility_transitions`] and [`handle_dock_reconcile`].
///
/// Preserves Milestone 1 quarantine and active-transaction invariants: never
/// overwrites a `Quarantined` slot or removes `occupied_exclusions` while an
/// HWND is quarantined or has an active unverified move.
fn apply_slot_visibility_state(
    runtime: &mut DockRuntime,
    slot_id: &str,
    hwnd: isize,
    raw_work_area: Rect,
    effectively_hidden: bool,
) -> (bool, bool) {
    if runtime.queue.is_quarantined(hwnd) || runtime.queue.active(hwnd).is_some() {
        return (false, false);
    }
    let Some(cur_status) = runtime.slots.get(slot_id).map(|s| s.status) else {
        return (false, false);
    };
    if cur_status == DockSlotStatus::Quarantined {
        return (false, false);
    }
    if effectively_hidden {
        if cur_status != DockSlotStatus::Minimized {
            if let Some(slot) = runtime.slots.get_mut(slot_id) {
                slot.status = DockSlotStatus::Minimized;
                slot.pending_visibility = None;
            }
            runtime
                .committed_reservations
                .retain(|r| r.slot_id != slot_id);
            runtime.occupied_exclusions.remove(slot_id);
            runtime.mark_native_sync_dirty();
            runtime.refresh_tiling_deferred(raw_work_area);
            return (true, true);
        }
    } else if cur_status == DockSlotStatus::Minimized {
        if let Some(slot) = runtime.slots.get_mut(slot_id) {
            slot.status = DockSlotStatus::Attached;
            slot.pending_visibility = None;
        }
        runtime.mark_native_sync_dirty();
        return (true, true);
    }
    (false, false)
}

/// Evaluate `DockReconcile` reasons (`lifecycle_overflow`, `geometry_overflow`,
/// `startup_hook_ready`, `drag_recovery`) with bounded O(slots) verification (§5.3).
///
/// Returns `(drifted_slots, needs_startup_scan, relayout_needed, state_changed)`.
#[allow(clippy::too_many_arguments)]
pub fn handle_dock_reconcile<FObs, FId, FProbe>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    dock_cfg: &DockConfig,
    raw_work_area: Rect,
    reasons: DockReconcileReasons,
    now: Instant,
    mut observe: FObs,
    mut verify_identity: FId,
    mut probe_movesize: FProbe,
) -> (Vec<String>, bool, bool, bool)
where
    FObs: FnMut(isize) -> Option<ObservedWindowState>,
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
    FProbe: FnMut(isize) -> MoveSizeProbe,
{
    let mut drifted_slots = Vec::new();
    let mut relayout_needed = false;
    let mut state_changed = false;

    #[allow(clippy::type_complexity)]
    let slot_snapshot: Vec<(
        String,
        Option<WindowIdentity>,
        u64,
        DockSlotStatus,
        bool,
        Option<Rect>,
    )> = runtime
        .slots
        .values()
        .map(|s| {
            (
                s.slot_id.clone(),
                s.attached_identity.clone(),
                s.identity_epoch,
                s.status,
                s.in_user_movesize,
                s.last_landed_rect,
            )
        })
        .collect();

    if reasons.lifecycle_overflow || reasons.drag_recovery {
        for (slot_id, identity, epoch, status, in_movesize, _last_rect) in &slot_snapshot {
            let Some(id) = identity else {
                continue;
            };
            match verify_identity(id) {
                IdentityVerification::ConfirmedGoneOrReplaced => {
                    if handle_identity_verification(
                        runtime,
                        ownership,
                        raw_work_area,
                        id.hwnd,
                        *epoch,
                        IdentityVerification::ConfirmedGoneOrReplaced,
                    ) {
                        relayout_needed = true;
                        state_changed = true;
                    }
                    continue;
                }
                IdentityVerification::QueryFailure => {
                    // Fail closed on identity QueryFailure: never mutate visibility,
                    // movesize, or exclusions when identity cannot be verified.
                    continue;
                }
                IdentityVerification::Match => {}
            }
            if let Some(obs) = observe(id.hwnd) {
                let (relayout, changed) = apply_slot_visibility_state(
                    runtime,
                    slot_id,
                    id.hwnd,
                    raw_work_area,
                    obs.is_effectively_hidden(),
                );
                if relayout {
                    relayout_needed = true;
                }
                if changed {
                    state_changed = true;
                }
            }
            if *in_movesize
                && *status != DockSlotStatus::Quarantined
                && !runtime.queue.is_quarantined(id.hwnd)
                && probe_movesize(id.hwnd) == MoveSizeProbe::Inactive
            {
                let rect = observe(id.hwnd)
                    .map(|o| o.visible)
                    .or(*_last_rect)
                    .unwrap_or(raw_work_area);
                if finalize_user_movesize(
                    runtime,
                    ownership,
                    dock_cfg,
                    raw_work_area,
                    slot_id,
                    rect,
                )
                .is_some()
                {
                    relayout_needed = true;
                    state_changed = true;
                }
            }
        }
    }

    if reasons.geometry_overflow {
        for (slot_id, identity, epoch, status, in_movesize, last_rect) in &slot_snapshot {
            if *in_movesize || *status != DockSlotStatus::Attached {
                continue;
            }
            let Some(id) = identity else {
                continue;
            };
            if runtime.queue.active(id.hwnd).is_some() || runtime.queue.is_quarantined(id.hwnd) {
                continue;
            }
            match verify_identity(id) {
                IdentityVerification::ConfirmedGoneOrReplaced => {
                    if handle_identity_verification(
                        runtime,
                        ownership,
                        raw_work_area,
                        id.hwnd,
                        *epoch,
                        IdentityVerification::ConfirmedGoneOrReplaced,
                    ) {
                        relayout_needed = true;
                        state_changed = true;
                    }
                    continue;
                }
                IdentityVerification::QueryFailure => {
                    // Fail closed on identity QueryFailure: never mark drift or
                    // mutate slot state when identity cannot be verified.
                    continue;
                }
                IdentityVerification::Match => {}
            }
            let Some(obs) = observe(id.hwnd) else {
                continue;
            };
            if obs.is_effectively_hidden() {
                continue;
            }
            if last_rect
                .is_some_and(|exp| !rect_within_tolerance(exp, obs.visible, GEOMETRY_TOLERANCE_PX))
            {
                drifted_slots.push(slot_id.clone());
            }
        }
    }
    let _ = now;
    let needs_startup_scan = reasons.startup_hook_ready || reasons.lifecycle_overflow;
    (
        drifted_slots,
        needs_startup_scan,
        relayout_needed,
        state_changed,
    )
}

/// Authoritative slot match eligibility rule shared by startup scans, Apply
/// reconciliation, `DockReconcile`, and runtime `WindowShown` (§6.2).
///
/// Startup-only flags (`auto_attach_on_startup` / `auto_launch_on_startup`) are
/// eligible ONLY during explicit startup/initial-attach scans (`include_startup_only == true`)
/// or while `startup_match_deadline` is armed after launch. After startup completes,
/// only `auto_reattach` (when not suppressed) remains eligible.
pub fn is_slot_match_eligible(
    slot_cfg: &DockSlotConfig,
    slot_rt: Option<&super::ManagedSlotRuntime>,
    include_startup_only: bool,
) -> bool {
    if !slot_cfg.enabled {
        return false;
    }
    if slot_rt
        .is_some_and(|s| s.attached_hwnd().is_some() || s.status == DockSlotStatus::Quarantined)
    {
        return false;
    }
    if slot_rt.is_some_and(|s| s.startup_match_deadline.is_some()) {
        return true;
    }
    if slot_rt.is_some_and(|s| s.auto_reattach_suppressed) {
        return false;
    }
    slot_cfg.auto_reattach
        || (include_startup_only
            && (slot_cfg.auto_attach_on_startup || slot_cfg.auto_launch_on_startup))
}

/// Evaluate a newly shown window against armed dock slots and unbound App Anchors
/// BEFORE Auto-Snap (§6.2).
///
/// `matches_slot(slot_cfg)` returns whether the window matches that slot's matcher.
pub fn evaluate_window_shown_for_dock<FMatch>(
    runtime: &mut DockRuntime,
    ownership: &DockOwnershipRegistry,
    dock_cfg: &DockConfig,
    hwnd: isize,
    auto_snap_eligible: bool,
    matches_slot: FMatch,
) -> WindowShownDecision
where
    FMatch: FnMut(&DockSlotConfig) -> bool,
{
    evaluate_window_shown_for_dock_with_anchors(
        runtime,
        ownership,
        dock_cfg,
        hwnd,
        auto_snap_eligible,
        matches_slot,
        |_| false,
    )
}

/// Evaluate a newly shown window against armed dock slots AND unbound App Anchors
/// BEFORE Auto-Snap (§6.2), so an anchor launched after its companion still triggers
/// relative group reconciliation.
pub fn evaluate_window_shown_for_dock_with_anchors<FSlot, FAnchor>(
    runtime: &mut DockRuntime,
    ownership: &DockOwnershipRegistry,
    dock_cfg: &DockConfig,
    hwnd: isize,
    auto_snap_eligible: bool,
    mut matches_slot: FSlot,
    mut matches_anchor: FAnchor,
) -> WindowShownDecision
where
    FSlot: FnMut(&DockSlotConfig) -> bool,
    FAnchor: FnMut(&crate::core::config::AppAnchorConfig) -> bool,
{
    if ownership.is_dock_protected(hwnd) {
        return WindowShownDecision::NoOp;
    }
    if dock_cfg.enabled {
        let mut matched_slots = Vec::new();
        for slot_cfg in &dock_cfg.slots {
            if runtime.relative_bindings.contains_key(&slot_cfg.id) {
                continue;
            }
            let slot_rt = runtime.slots.get(&slot_cfg.id);
            if !is_slot_match_eligible(slot_cfg, slot_rt, false) {
                continue;
            }
            if matches_slot(slot_cfg) {
                matched_slots.push(slot_cfg.id.clone());
            }
        }

        if matched_slots.len() > 1 {
            for sid in &matched_slots {
                if let Some(slot) = runtime.slots.get_mut(sid) {
                    slot.status = DockSlotStatus::CompetingSlots;
                    slot.last_error = Some("competing_dock_slots".into());
                }
            }
            return WindowShownDecision::CompetingSlots {
                slot_ids: matched_slots,
            };
        }
        if let Some(slot_id) = matched_slots.into_iter().next() {
            return WindowShownDecision::ClaimSlot { slot_id };
        }

        for anchor_cfg in &dock_cfg.app_anchors {
            if runtime.relative_bindings.contains_key(&anchor_cfg.id)
                || runtime
                    .pending_observe_bindings
                    .contains_key(&anchor_cfg.id)
            {
                continue;
            }
            let has_waiting_companion = dock_cfg.slots.iter().any(|s| {
                s.enabled
                    && !runtime.relative_bindings.contains_key(&s.id)
                    && runtime
                        .slots
                        .get(&s.id)
                        .is_none_or(|rt| !rt.auto_reattach_suppressed)
                    && matches!(
                        &s.placement,
                        crate::core::config::DockPlacement::Relative {
                            anchor: crate::core::config::DockAnchorRef::App { anchor_id },
                            ..
                        } if anchor_id == &anchor_cfg.id
                    )
            });
            if has_waiting_companion && matches_anchor(anchor_cfg) {
                return WindowShownDecision::ReconcileAnchor {
                    anchor_id: anchor_cfg.id.clone(),
                };
            }
        }
    }

    if auto_snap_eligible {
        WindowShownDecision::RunAutoSnap
    } else {
        WindowShownDecision::NoOp
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_companion_visibility_event<FObs, FId>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    dock_cfg: &crate::core::config::DockConfig,
    raw_work_area: Rect,
    slot_id: &str,
    hwnd: isize,
    binding_epoch: u64,
    now: Instant,
    observe: &mut FObs,
    verify_identity: &mut FId,
) -> bool
where
    FObs: FnMut(isize) -> Option<ObservedWindowState>,
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
{
    let Some(binding) = runtime.relative_bindings.get(slot_id).cloned() else {
        return false;
    };
    let id_check = verify_identity(&binding.identity);
    if id_check == IdentityVerification::ConfirmedGoneOrReplaced {
        return handle_identity_verification(
            runtime,
            ownership,
            raw_work_area,
            hwnd,
            binding.identity_epoch,
            id_check,
        );
    }
    if id_check != IdentityVerification::Match {
        return false;
    }
    let Some(obs) = observe(hwnd) else {
        return false;
    };
    let desired_restore = runtime
        .relative_occupancy
        .get(slot_id)
        .and_then(|o| o.committed_rect)
        .unwrap_or(obs.visible);
    let anchor_id = dock_cfg
        .slots
        .iter()
        .find(|s| s.id == slot_id)
        .and_then(|slot| match &slot.placement {
            crate::core::config::DockPlacement::Relative {
                anchor: crate::core::config::DockAnchorRef::App { anchor_id },
                ..
            } => Some(anchor_id.as_str()),
            _ => None,
        });
    let action = super::group_tx::visibility::on_companion_visibility_winevent(
        runtime,
        slot_id,
        anchor_id,
        hwnd,
        if binding_epoch > 0 {
            binding_epoch
        } else {
            binding.identity_epoch
        },
        obs,
        desired_restore,
        None,
        now,
    );
    match action {
        super::group_tx::visibility::VisibilityFollowAction::DispatchMinimize(mv)
        | super::group_tx::visibility::VisibilityFollowAction::DispatchRestore(mv) => {
            if !runtime.is_dispatch_paused() && !runtime.is_shutting_down() {
                runtime.record_transaction_identity(
                    binding.hwnd,
                    binding.identity_epoch,
                    slot_id.to_string(),
                    binding.identity,
                );
                runtime.pending_visibility_dispatches.push(mv);
            }
            runtime.mark_native_sync_dirty();
            true
        }
        super::group_tx::visibility::VisibilityFollowAction::StateUpdated(_)
        | super::group_tx::visibility::VisibilityFollowAction::Cleared
        | super::group_tx::visibility::VisibilityFollowAction::Quarantined { .. } => {
            runtime.mark_native_sync_dirty();
            true
        }
        super::group_tx::visibility::VisibilityFollowAction::Ignored => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_anchor_visibility_hidden<FObs, FId>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    dock_cfg: &DockConfig,
    raw_work_area: Rect,
    anchor_id: &str,
    anchor_hwnd: isize,
    anchor_binding_epoch: u64,
    now: Instant,
    observe: &mut FObs,
    verify_identity: &mut FId,
) -> bool
where
    FObs: FnMut(isize) -> Option<ObservedWindowState>,
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
{
    let Some(anchor_binding) = runtime.relative_bindings.get(anchor_id).cloned() else {
        return false;
    };
    let id_check = verify_identity(&anchor_binding.identity);
    if id_check == IdentityVerification::ConfirmedGoneOrReplaced {
        return handle_identity_verification(
            runtime,
            ownership,
            raw_work_area,
            anchor_hwnd,
            if anchor_binding_epoch > 0 {
                anchor_binding_epoch
            } else {
                anchor_binding.identity_epoch
            },
            id_check,
        );
    }
    if id_check != IdentityVerification::Match {
        return false;
    }
    if runtime.is_shutting_down() {
        return false;
    }
    if runtime.is_dispatch_paused() {
        runtime.deferred_anchor_visibility.insert(
            anchor_id.to_string(),
            super::DeferredAnchorVisibility::Hidden,
        );
        return true;
    }
    runtime.deferred_anchor_visibility.remove(anchor_id);
    let next_gen = {
        let entry = runtime
            .anchor_visibility_gens
            .entry(anchor_id.to_string())
            .or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    };
    let comp_slots: Vec<String> = dock_cfg
        .slots
        .iter()
        .filter(|s| {
            s.enabled
                && matches!(
                    &s.placement,
                    crate::core::config::DockPlacement::Relative {
                        anchor: crate::core::config::DockAnchorRef::App { anchor_id: a },
                        hide_with_target: true,
                        ..
                    } if a == anchor_id
                )
        })
        .map(|s| s.id.clone())
        .collect();
    let mut changed = false;
    for comp_sid in comp_slots {
        if let Some(comp_binding) = runtime.relative_bindings.get(&comp_sid).cloned() {
            let comp_id_check = verify_identity(&comp_binding.identity);
            if comp_id_check == IdentityVerification::ConfirmedGoneOrReplaced {
                if handle_identity_verification(
                    runtime,
                    ownership,
                    raw_work_area,
                    comp_binding.hwnd,
                    comp_binding.identity_epoch,
                    comp_id_check,
                ) {
                    changed = true;
                }
                continue;
            }
            if comp_id_check != IdentityVerification::Match {
                continue;
            }
            if let Some(obs) = observe(comp_binding.hwnd) {
                let action = super::group_tx::visibility::plan_minimize_follow(
                    runtime,
                    &comp_sid,
                    anchor_id,
                    next_gen,
                    comp_binding.hwnd,
                    comp_binding.identity_epoch,
                    obs.visible,
                    obs.is_iconic,
                    obs.is_visible,
                    now,
                );
                if let super::group_tx::visibility::VisibilityFollowAction::DispatchMinimize(mv)
                | super::group_tx::visibility::VisibilityFollowAction::DispatchRestore(mv) =
                    action
                {
                    runtime.record_transaction_identity(
                        comp_binding.hwnd,
                        comp_binding.identity_epoch,
                        comp_sid.clone(),
                        comp_binding.identity,
                    );
                    runtime.pending_visibility_dispatches.push(mv);
                    runtime.mark_native_sync_dirty();
                    changed = true;
                } else if !matches!(
                    action,
                    super::group_tx::visibility::VisibilityFollowAction::Ignored
                ) {
                    runtime.mark_native_sync_dirty();
                    changed = true;
                }
            }
        }
    }
    changed
}

#[allow(clippy::too_many_arguments)]
fn handle_anchor_visibility_shown<FObs, FId>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    dock_cfg: &DockConfig,
    raw_work_area: Rect,
    anchor_id: &str,
    anchor_hwnd: isize,
    anchor_binding_epoch: u64,
    now: Instant,
    observe: &mut FObs,
    verify_identity: &mut FId,
) -> bool
where
    FObs: FnMut(isize) -> Option<ObservedWindowState>,
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
{
    let Some(anchor_binding) = runtime.relative_bindings.get(anchor_id).cloned() else {
        return false;
    };
    let id_check = verify_identity(&anchor_binding.identity);
    if id_check == IdentityVerification::ConfirmedGoneOrReplaced {
        return handle_identity_verification(
            runtime,
            ownership,
            raw_work_area,
            anchor_hwnd,
            if anchor_binding_epoch > 0 {
                anchor_binding_epoch
            } else {
                anchor_binding.identity_epoch
            },
            id_check,
        );
    }
    if id_check != IdentityVerification::Match {
        return false;
    }
    if runtime.is_shutting_down() {
        return false;
    }
    if runtime.is_dispatch_paused() {
        runtime.deferred_anchor_visibility.insert(
            anchor_id.to_string(),
            super::DeferredAnchorVisibility::Shown,
        );
        return true;
    }
    runtime.deferred_anchor_visibility.remove(anchor_id);
    let next_gen = {
        let entry = runtime
            .anchor_visibility_gens
            .entry(anchor_id.to_string())
            .or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    };
    let comp_slots: Vec<String> = dock_cfg
        .slots
        .iter()
        .filter(|s| {
            s.enabled
                && matches!(
                    &s.placement,
                    crate::core::config::DockPlacement::Relative {
                        anchor: crate::core::config::DockAnchorRef::App { anchor_id: a },
                        hide_with_target: true,
                        ..
                    } if a == anchor_id
                )
        })
        .map(|s| s.id.clone())
        .collect();
    let mut changed = false;
    for comp_sid in comp_slots {
        if let Some(comp_binding) = runtime.relative_bindings.get(&comp_sid).cloned() {
            let comp_id_check = verify_identity(&comp_binding.identity);
            if comp_id_check == IdentityVerification::ConfirmedGoneOrReplaced {
                if handle_identity_verification(
                    runtime,
                    ownership,
                    raw_work_area,
                    comp_binding.hwnd,
                    comp_binding.identity_epoch,
                    comp_id_check,
                ) {
                    changed = true;
                }
                continue;
            }
            if comp_id_check != IdentityVerification::Match {
                continue;
            }
            if let Some(obs) = observe(comp_binding.hwnd) {
                let desired = runtime
                    .relative_occupancy
                    .get(&comp_sid)
                    .and_then(|o| o.committed_rect)
                    .unwrap_or(obs.visible);
                let action = super::group_tx::visibility::on_anchor_visible_return(
                    runtime,
                    &comp_sid,
                    next_gen,
                    comp_binding.hwnd,
                    comp_binding.identity_epoch,
                    obs.visible,
                    desired,
                    obs.is_iconic,
                    None,
                    now,
                );
                if let super::group_tx::visibility::VisibilityFollowAction::DispatchMinimize(mv)
                | super::group_tx::visibility::VisibilityFollowAction::DispatchRestore(mv) =
                    action
                {
                    runtime.record_transaction_identity(
                        comp_binding.hwnd,
                        comp_binding.identity_epoch,
                        comp_sid.clone(),
                        comp_binding.identity,
                    );
                    runtime.pending_visibility_dispatches.push(mv);
                    runtime.mark_native_sync_dirty();
                    changed = true;
                } else if !matches!(
                    action,
                    super::group_tx::visibility::VisibilityFollowAction::Ignored
                ) {
                    runtime.mark_native_sync_dirty();
                    changed = true;
                }
            }
        }
    }
    changed
}

/// Reconcile any anchor visibility-follow intents preserved while dispatch was paused
/// (session lock / power suspend / topology settle). Verifies fresh 5-field identity and
/// re-observes each anchor's live post-resume visibility state before planning moves so
/// stale pause-time transitions never fight the anchor's actual current state.
#[allow(clippy::too_many_arguments)]
pub fn reconcile_deferred_anchor_visibility<FObs, FId>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    dock_cfg: &DockConfig,
    raw_work_area: Rect,
    now: Instant,
    mut observe: FObs,
    mut verify_identity: FId,
) -> Vec<PendingMove>
where
    FObs: FnMut(isize) -> Option<ObservedWindowState>,
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
{
    if runtime.is_dispatch_paused()
        || runtime.is_shutting_down()
        || runtime.deferred_anchor_visibility.is_empty()
    {
        return Vec::new();
    }
    let pending = std::mem::take(&mut runtime.deferred_anchor_visibility);
    for (anchor_id, intent) in pending {
        let Some(anchor_binding) = runtime.relative_bindings.get(&anchor_id).cloned() else {
            continue;
        };
        let id_check = verify_identity(&anchor_binding.identity);
        if id_check == IdentityVerification::ConfirmedGoneOrReplaced {
            let _ = handle_identity_verification(
                runtime,
                ownership,
                raw_work_area,
                anchor_binding.hwnd,
                anchor_binding.identity_epoch,
                id_check,
            );
            continue;
        }
        if id_check != IdentityVerification::Match {
            continue;
        }
        let is_currently_hidden = observe(anchor_binding.hwnd)
            .map(|o| o.is_iconic || !o.is_visible)
            .unwrap_or(intent == super::DeferredAnchorVisibility::Hidden);
        if is_currently_hidden {
            let _ = handle_anchor_visibility_hidden(
                runtime,
                ownership,
                dock_cfg,
                raw_work_area,
                &anchor_id,
                anchor_binding.hwnd,
                anchor_binding.identity_epoch,
                now,
                &mut observe,
                &mut verify_identity,
            );
        } else {
            let _ = handle_anchor_visibility_shown(
                runtime,
                ownership,
                dock_cfg,
                raw_work_area,
                &anchor_id,
                anchor_binding.hwnd,
                anchor_binding.identity_epoch,
                now,
                &mut observe,
                &mut verify_identity,
            );
        }
    }
    std::mem::take(&mut runtime.pending_visibility_dispatches)
}

/// Result of one authoritative validated dock-window attachment attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachAttemptOutcome {
    /// Window passed fresh identity + coordinated geometry/reservation validation,
    /// claimed ownership, bound to the slot, and dispatched coordinated relayout moves.
    Attached(Vec<PendingMove>),
    /// Native thread was mutating `hwnd`; caller should retry within the bounded budget.
    BusyRetry,
    /// Temporary identity query failure; caller may retry within budget without claiming.
    QueryFailure,
    /// Terminal rejection (slot disabled/attached/quarantined, identity gone/replaced,
    /// coordinated validation failed, or claim/relayout failed).
    Rejected,
}

/// Single authoritative dock-window attachment path used by initial `WindowShown`,
/// startup/Apply scans, and [`step_busy_claims`] retries.
///
/// Enforces fresh identity verification, coordinated geometry + reservation validation
/// BEFORE claiming ownership, fresh `OriginalWindowState` capture, atomic bind via
/// [`bind_slot_window`], and coordinated dispatch via [`plan_and_dispatch_relayout`].
#[allow(clippy::too_many_arguments)]
pub fn attach_validated_dock_window<FId, FOrig, FClaim, FRelease, FObs>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    dock_cfg: &DockConfig,
    slot_id: &str,
    identity: WindowIdentity,
    raw_work_area: Rect,
    now: Instant,
    mut verify_identity: FId,
    mut capture_original: FOrig,
    mut try_claim: FClaim,
    mut release_claim: FRelease,
    mut observe_origin: FObs,
) -> AttachAttemptOutcome
where
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
    FOrig: FnMut(isize) -> Option<OriginalWindowState>,
    FClaim: FnMut(&mut DockOwnershipRegistry, isize, &str) -> Result<(), String>,
    FRelease: FnMut(&mut DockOwnershipRegistry, isize),
    FObs: FnMut(isize) -> Rect,
{
    if runtime.is_shutting_down() || !dock_cfg.enabled {
        return AttachAttemptOutcome::Rejected;
    }
    if runtime.pending_apply_removals.contains_key(slot_id) {
        return AttachAttemptOutcome::Rejected;
    }
    let Some(matched_slot) = dock_cfg.slots.iter().find(|s| s.id == slot_id && s.enabled) else {
        return AttachAttemptOutcome::Rejected;
    };
    let pending_cfg = runtime
        .pending_apply_slots
        .get(slot_id)
        .filter(|e| e.apply_epoch > 0 && e.apply_epoch == runtime.apply_epoch())
        .map(|e| &e.config);
    let slot_cfg = match pending_cfg {
        Some(pending) if pending.enabled && pending.target == matched_slot.target => {
            pending.clone()
        }
        Some(_) => return AttachAttemptOutcome::Rejected,
        None => matched_slot.clone(),
    };
    let hwnd = identity.hwnd;
    if runtime.queue.is_quarantined(hwnd) {
        return AttachAttemptOutcome::Rejected;
    }
    if runtime
        .slots
        .get(slot_id)
        .is_some_and(|s| s.attached_hwnd().is_some() || s.status == DockSlotStatus::Quarantined)
    {
        return AttachAttemptOutcome::Rejected;
    }

    match verify_identity(&identity) {
        IdentityVerification::ConfirmedGoneOrReplaced => return AttachAttemptOutcome::Rejected,
        IdentityVerification::QueryFailure => return AttachAttemptOutcome::QueryFailure,
        IdentityVerification::Match => {}
    }

    if !slot_cfg.is_screen_edge() {
        tracing::debug!(
            slot_id = %slot_id,
            hwnd,
            "skipping legacy ScreenEdge attach path for Relative dock slot"
        );
        return AttachAttemptOutcome::Rejected;
    }

    if let Err(reason) = runtime.validate_candidate_slot_attach(&slot_cfg, raw_work_area) {
        if let Some(slot) = runtime.slots.get_mut(slot_id) {
            slot.status = DockSlotStatus::Degraded;
            slot.last_error = Some(reason.clone());
        }
        runtime.mark_sse_state_dirty();
        tracing::warn!(
            slot_id = %slot_id,
            hwnd,
            reason = %reason,
            "rejected dock attach: coordinated geometry/reservation validation failed"
        );
        return AttachAttemptOutcome::Rejected;
    }

    // Acquire exclusive ownership BEFORE capturing `OriginalWindowState` so no
    // concurrent Auto-Snap/tile mutation can race between capture and claim.
    match try_claim(ownership, hwnd, slot_id) {
        Ok(()) => {}
        Err(e) if e == "native_mutation_in_progress" => return AttachAttemptOutcome::BusyRetry,
        Err(e) => {
            tracing::warn!(slot_id = %slot_id, hwnd, error = %e, "dock tentative claim failed");
            return AttachAttemptOutcome::Rejected;
        }
    }

    // Post-claim identity verification under exclusive ownership before capturing state.
    match verify_identity(&identity) {
        IdentityVerification::ConfirmedGoneOrReplaced => {
            release_claim(ownership, hwnd);
            return AttachAttemptOutcome::Rejected;
        }
        IdentityVerification::QueryFailure => {
            release_claim(ownership, hwnd);
            return AttachAttemptOutcome::QueryFailure;
        }
        IdentityVerification::Match => {}
    }

    let Some(orig) = capture_original(hwnd) else {
        release_claim(ownership, hwnd);
        tracing::warn!(
            slot_id = %slot_id,
            hwnd,
            "dock attach rejected: failed to capture OriginalWindowState under ownership"
        );
        return AttachAttemptOutcome::Rejected;
    };

    let prev_request = runtime
        .last_requests
        .iter()
        .find(|r| r.slot_id == slot_id)
        .cloned();
    let _ = runtime.ensure_slot_and_request(&slot_cfg, raw_work_area);
    let rollback_last_request =
        |rt: &mut DockRuntime, prev: Option<crate::core::dock::DockLayoutRequest>| {
            if let Some(old_req) = prev {
                if let Some(existing) = rt.last_requests.iter_mut().find(|r| r.slot_id == slot_id) {
                    *existing = old_req;
                } else {
                    rt.last_requests.push(old_req);
                }
            } else {
                rt.last_requests.retain(|r| r.slot_id != slot_id);
            }
        };

    if let Err(e) = bind_slot_window(runtime, ownership, slot_id, identity, orig, now) {
        rollback_last_request(runtime, prev_request);
        runtime.prune_stale_transaction_identities();
        release_claim(ownership, hwnd);
        tracing::warn!(
            slot_id = %slot_id,
            hwnd,
            error = %e,
            "dock bind_slot_window failed; released tentative claim"
        );
        return AttachAttemptOutcome::Rejected;
    }
    if let Some(slot) = runtime.slots.get_mut(slot_id) {
        slot.bound_target = Some(slot_cfg.target.clone());
    }

    let reqs = runtime.last_requests.clone();
    match plan_and_dispatch_relayout(runtime, raw_work_area, &reqs, &mut observe_origin, now) {
        Ok(dispatch) => {
            runtime.mark_sse_state_dirty();
            AttachAttemptOutcome::Attached(dispatch.dispatched_moves)
        }
        Err(e) => {
            if let Some(slot) = runtime.slots.get_mut(slot_id) {
                slot.attached_identity = None;
                slot.bound_target = None;
                slot.last_landed_rect = None;
                slot.last_landed_generation = None;
                slot.status = DockSlotStatus::Degraded;
                slot.last_error = Some(format!("{e:?}"));
            }
            rollback_last_request(runtime, prev_request);
            runtime.prune_stale_transaction_identities();
            release_claim(ownership, hwnd);
            runtime.mark_native_sync_dirty();
            runtime.mark_sse_state_dirty();
            tracing::warn!(
                slot_id = %slot_id,
                hwnd,
                error = ?e,
                "coordinated dock attach relayout failed; released tentative claim"
            );
            AttachAttemptOutcome::Rejected
        }
    }
}

/// Queue a bounded non-fatal retry when `Inner::claim_dock_tentative` returns
/// `Err("native_mutation_in_progress")` (§3.1).
pub fn queue_busy_claim_retry(
    runtime: &mut DockRuntime,
    slot_id: String,
    target: crate::core::config::DockTargetSpec,
    identity: WindowIdentity,
    now: Instant,
) {
    // Preserve an existing retry budget for the exact same `(slot_id, hwnd, target)`
    // so repeated scans or events can never reset `attempts` or `deadline`.
    if runtime
        .busy_claims
        .iter()
        .any(|b| b.slot_id == slot_id && b.identity.hwnd == identity.hwnd && b.target == target)
    {
        return;
    }
    // Replace any stale busy retry for a different window or target on the same slot/HWND.
    runtime
        .busy_claims
        .retain(|b| b.slot_id != slot_id && b.identity.hwnd != identity.hwnd);
    runtime.busy_claims.push(super::PendingBusyClaim {
        slot_id,
        target,
        identity,
        attempts: 0,
        next_retry_at: now + BUSY_CLAIM_RETRY_INTERVAL,
        deadline: now + BUSY_CLAIM_DEADLINE,
    });
    runtime.mark_native_sync_dirty();
}

/// Retry any due `PendingBusyClaim` entries through the shared authoritative
/// [`attach_validated_dock_window`] path (fresh identity verification, fresh
/// coordinated geometry/reservation validation, fresh original-state capture,
/// and coordinated relayout dispatch) (§3.1).
#[allow(clippy::too_many_arguments)]
pub fn step_busy_claims<FId, FOrig, FClaim, FRelease, FObs>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    dock_cfg: &DockConfig,
    raw_work_area: Rect,
    now: Instant,
    mut verify_identity: FId,
    mut capture_original: FOrig,
    mut try_claim: FClaim,
    mut release_claim: FRelease,
    mut observe_origin: FObs,
) -> Vec<PendingMove>
where
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
    FOrig: FnMut(isize) -> Option<OriginalWindowState>,
    FClaim: FnMut(&mut DockOwnershipRegistry, isize, &str) -> Result<(), String>,
    FRelease: FnMut(&mut DockOwnershipRegistry, isize),
    FObs: FnMut(isize) -> Rect,
{
    if runtime.is_shutting_down() || runtime.busy_claims.is_empty() {
        return Vec::new();
    }
    let mut dispatched = Vec::new();
    let mut remaining = Vec::new();
    let pending = std::mem::take(&mut runtime.busy_claims);

    for mut item in pending {
        if now < item.next_retry_at && now < item.deadline {
            remaining.push(item);
            continue;
        }
        let cur_epoch = runtime.apply_epoch();
        let active_target = runtime
            .pending_apply_slots
            .get(&item.slot_id)
            .filter(|e| e.apply_epoch > 0 && e.apply_epoch == cur_epoch)
            .map(|e| &e.config)
            .or_else(|| dock_cfg.slots.iter().find(|s| s.id == item.slot_id))
            .filter(|s| s.enabled)
            .map(|s| &s.target);
        if active_target != Some(&item.target) {
            // Slot was disabled, removed, or retargeted since this busy retry was queued;
            // drop it so a stale candidate can never attach under the new target.
            continue;
        }
        item.attempts = item.attempts.saturating_add(1);
        match attach_validated_dock_window(
            runtime,
            ownership,
            dock_cfg,
            &item.slot_id,
            item.identity.clone(),
            raw_work_area,
            now,
            &mut verify_identity,
            &mut capture_original,
            &mut try_claim,
            &mut release_claim,
            &mut observe_origin,
        ) {
            AttachAttemptOutcome::Attached(moves) => {
                dispatched.extend(moves);
            }
            AttachAttemptOutcome::BusyRetry | AttachAttemptOutcome::QueryFailure => {
                if item.attempts < BUSY_CLAIM_MAX_ATTEMPTS && now < item.deadline {
                    item.next_retry_at = (now + BUSY_CLAIM_RETRY_INTERVAL).min(item.deadline);
                    remaining.push(item);
                } else {
                    let cur_epoch = runtime.apply_epoch();
                    runtime.fail_pending_apply_slot(&item.slot_id, cur_epoch, 0);
                    if let Some(prev_cfg) = runtime.applied_dock_slots.get(&item.slot_id).cloned() {
                        let _ = runtime.ensure_slot_and_request(&prev_cfg, raw_work_area);
                    } else {
                        runtime.last_requests.retain(|r| r.slot_id != item.slot_id);
                    }
                    tracing::warn!(
                        slot_id = %item.slot_id,
                        hwnd = item.identity.hwnd,
                        attempts = item.attempts,
                        "dock busy-claim retry budget exhausted"
                    );
                }
            }
            AttachAttemptOutcome::Rejected => {
                let cur_epoch = runtime.apply_epoch();
                runtime.fail_pending_apply_slot(&item.slot_id, cur_epoch, 0);
                if let Some(prev_cfg) = runtime.applied_dock_slots.get(&item.slot_id).cloned() {
                    let _ = runtime.ensure_slot_and_request(&prev_cfg, raw_work_area);
                } else {
                    runtime.last_requests.retain(|r| r.slot_id != item.slot_id);
                }
            }
        }
    }

    runtime.busy_claims = remaining;
    if runtime.busy_claims.is_empty() {
        runtime.mark_native_sync_dirty();
    }
    dispatched
}

/// Evaluate expired `startup_match_deadline` slots (`10 s`): runs `pre_timeout_scan`
/// once right before declaring `LaunchTimedOut` (§6.2).
pub fn step_startup_deadlines<FScan>(
    runtime: &mut DockRuntime,
    now: Instant,
    mut pre_timeout_scan: FScan,
) -> bool
where
    FScan: FnMut(&mut DockRuntime, &str) -> bool,
{
    if runtime.is_shutting_down() {
        return false;
    }
    let mut changed = false;
    // Clear stale startup deadlines for Relative slots already bound in `relative_bindings`
    // so they are never falsely transitioned to `LaunchTimedOut`.
    let already_bound_relative: Vec<String> = runtime
        .slots
        .values()
        .filter(|s| {
            s.startup_match_deadline.is_some() && runtime.relative_bindings.contains_key(&s.slot_id)
        })
        .map(|s| s.slot_id.clone())
        .collect();
    for sid in already_bound_relative {
        if let Some(slot) = runtime.slots.get_mut(&sid) {
            slot.startup_match_deadline = None;
            changed = true;
        }
        runtime.mark_native_sync_dirty();
    }

    let expired: Vec<String> = runtime
        .slots
        .values()
        .filter(|s| {
            s.attached_hwnd().is_none()
                && !runtime.relative_bindings.contains_key(&s.slot_id)
                && s.startup_match_deadline.is_some_and(|d| now >= d)
        })
        .map(|s| s.slot_id.clone())
        .collect();

    for sid in expired {
        let active_in_group_tx = runtime
            .active_group_transactions
            .values()
            .any(|tx| tx.participants.iter().any(|p| p.id == sid));
        if active_in_group_tx || pre_timeout_scan(runtime, &sid) {
            // Clear the expired startup deadline even when `pre_timeout_scan`
            // queued a bounded `PendingBusyClaim` (`BusyRetry`) instead of an
            // immediate bind, so the expired deadline never causes a 0 ms hot
            // spin or repeated retry-budget resets on subsequent worker ticks.
            if let Some(slot) = runtime.slots.get_mut(&sid) {
                slot.startup_match_deadline = None;
            }
            runtime.mark_native_sync_dirty();
            changed = true;
            continue;
        }
        if let Some(slot) = runtime.slots.get_mut(&sid) {
            slot.startup_match_deadline = None;
            slot.status = DockSlotStatus::LaunchTimedOut;
            slot.last_error = Some("launch_timed_out".into());
            changed = true;
        }
        let cur_epoch = runtime.apply_epoch();
        runtime.fail_pending_apply_slot(&sid, cur_epoch, 0);
        runtime.mark_native_sync_dirty();
    }
    changed
}

/// Cleanly detach a slot when explicitly requested by the user (latches `auto_reattach_suppressed`).
pub fn manual_detach_slot(
    runtime: &mut DockRuntime,
    slot_id: &str,
    raw_work_area: Rect,
    current_visible: Rect,
    now: Instant,
) -> Result<Option<PendingMove>, String> {
    if let Some(slot) = runtime.slots.get_mut(slot_id) {
        slot.auto_reattach_suppressed = true;
    }
    detach_slot(runtime, slot_id, raw_work_area, current_visible, now)
}
