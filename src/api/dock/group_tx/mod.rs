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
    GroupTxPlanError, GroupTxStepOutcome, MutatedParticipant, RollbackWavePlan,
};
pub use visibility::{
    collect_zoneflow_minimized_tokens, on_anchor_visible_return, on_companion_visibility_winevent,
    on_visibility_identity_gone, on_visibility_move_settled, plan_minimize_follow,
    VisibilityFollowAction, VisibilityFollowState, VisibilityFollowToken,
};

use crate::core::config::{AppAnchorConfig, DockLength, MakeRoomSplitPrecedence, RelativeGeometry};
use crate::core::dock::{
    invert_make_room_thickness, solve_make_room_group, DockOwnershipRegistry,
    MakeRoomCompanionInput, MakeRoomGroupInput, MakeRoomGroupSolution, ObservedWindowState,
    PendingMoveQueue, RelativeInvertError, RelativeSolveEnv, RelativeSolveError,
    SuspendedResumeOutcome,
};
use crate::core::engine_core::Rect;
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
    /// Prior async move already settled: queue slot is now clear.
    PriorSettled { hwnd: isize, tx_id: u64 },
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
                SuspendedResumeOutcome::AlreadySettled { tx_id } => {
                    SuspendedReconcileAction::PriorSettled { hwnd, tx_id }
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
