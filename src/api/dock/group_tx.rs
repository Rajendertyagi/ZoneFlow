//! Stage 2 WP-3: Bounded dependency-ordered group transaction barrier,
//! pending anchor Apply epoch records, identity- & transaction-scoped
//! visibility-follow tokens, bidirectional `ScreenEdge` ↔ `Relative`
//! occupancy coordination, and independent suspend / session-lock /
//! topology-settling recovery state machine.
//!
//! Zero `unsafe` code; all Win32 operations flow through `crate::platform::win32`.

use super::DockRuntime;
use crate::core::config::{AppAnchorConfig, DockLength, MakeRoomSplitPrecedence, RelativeGeometry};
use crate::core::dock::{
    invert_make_room_thickness, rects_overlap, solve_make_room_group, DockOwnerKey,
    DockOwnershipRegistry, DockSlotPlacement, MakeRoomCompanionInput, MakeRoomGroupInput,
    MakeRoomGroupSolution, MoveKind, ObservedWindowState, OccupiedRegion, PendingMove,
    PendingMoveQueue, RelativeInvertError, RelativeSolveEnv, RelativeSolveError,
    SuspendedResumeOutcome,
};
use crate::core::engine_core::Rect;
use std::collections::{BTreeMap, HashMap, HashSet};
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

// ---------------------------------------------------------------------------
// Identity- & Transaction-Scoped Visibility-Follow Tokens (`hide_with_target`)
// ---------------------------------------------------------------------------

/// Lifecycle state of a ZoneFlow-induced companion minimize/restore token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisibilityFollowState {
    Minimizing,
    CancellingMinimize { cancelled_tx_id: u64 },
    MinimizedByZoneFlow,
    Restoring,
}

/// Structured token tracking ZoneFlow-induced minimization for a companion slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisibilityFollowToken {
    pub hwnd: isize,
    pub identity_epoch: u64,
    pub anchor_id: String,
    pub anchor_visibility_gen: u64,
    pub follow_tx_id: u64,
    pub state: VisibilityFollowState,
}

/// Action returned by the visibility-follow state machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VisibilityFollowAction {
    /// Enqueue and dispatch `MoveKind::MinimizeFollow`.
    DispatchMinimize(PendingMove),
    /// Enqueue and dispatch `MoveKind::RestoreFollow`.
    DispatchRestore(PendingMove),
    /// Token advanced state without needing a new OS dispatch.
    StateUpdated(VisibilityFollowState),
    /// Token cleared cleanly (restored, cancelled without minimizing, manual override, or gone).
    Cleared,
    /// Moved to quarantine while preserving token provenance.
    Quarantined { tx_id: u64 },
    /// Event was ignored (already user-hidden, manual override active, or stale tx/epoch).
    Ignored,
}

/// Plan and enqueue `MoveKind::MinimizeFollow` when a tracked anchor minimizes/hides.
///
/// Pre-condition: `observed_is_iconic == false && observed_is_visible == true` and
/// no manual override recorded for `(slot_id, anchor_visibility_gen)`. If the companion
/// is already manually minimized or hidden by the user, does NOT dispatch and does NOT
/// mint a token so ZoneFlow will never restore a user-hidden window.
#[allow(clippy::too_many_arguments)]
pub fn plan_minimize_follow(
    runtime: &mut DockRuntime,
    slot_id: &str,
    anchor_id: &str,
    anchor_visibility_gen: u64,
    hwnd: isize,
    identity_epoch: u64,
    origin_visible: Rect,
    observed_is_iconic: bool,
    observed_is_visible: bool,
    now: Instant,
) -> VisibilityFollowAction {
    if observed_is_iconic || !observed_is_visible {
        return VisibilityFollowAction::Ignored;
    }
    if runtime
        .manual_visibility_overrides
        .get(slot_id)
        .is_some_and(|&gen| gen == anchor_visibility_gen)
    {
        return VisibilityFollowAction::Ignored;
    }
    let tx_id = runtime.next_tx_id();
    let mv = PendingMove::new(
        tx_id,
        hwnd,
        origin_visible,
        origin_visible,
        origin_visible,
        now,
        crate::core::dock::DEFAULT_MOVE_MAX_ATTEMPTS,
    )
    .with_kind(MoveKind::MinimizeFollow)
    .with_expected_state(None, Some(true), None)
    .with_identity_epoch(identity_epoch);

    runtime.visibility_tokens.insert(
        slot_id.to_string(),
        VisibilityFollowToken {
            hwnd,
            identity_epoch,
            anchor_id: anchor_id.to_string(),
            anchor_visibility_gen,
            follow_tx_id: tx_id,
            state: VisibilityFollowState::Minimizing,
        },
    );

    if let Some(dispatched) = runtime.queue.enqueue(mv) {
        VisibilityFollowAction::DispatchMinimize(dispatched.clone())
    } else {
        VisibilityFollowAction::StateUpdated(VisibilityFollowState::Minimizing)
    }
}

/// Handle anchor returning to visible state (advancing `anchor_visibility_gen`).
///
/// - If token is `Minimizing` (in-flight minimize not yet settled): transitions to
///   `CancellingMinimize { cancelled_tx_id }` preserving provenance so a delayed OS
///   minimize deterministically triggers one bounded compensating `RestoreFollow`.
/// - If token is `MinimizedByZoneFlow` with matching `(hwnd, identity_epoch)` and
///   `observed_is_iconic == true`: transitions to `Restoring` and enqueues `RestoreFollow`.
#[allow(clippy::too_many_arguments)]
pub fn on_anchor_visible_return(
    runtime: &mut DockRuntime,
    slot_id: &str,
    new_anchor_visibility_gen: u64,
    hwnd: isize,
    identity_epoch: u64,
    observed_visible: Rect,
    desired_visible: Rect,
    observed_is_iconic: bool,
    expected_topmost: Option<bool>,
    now: Instant,
) -> VisibilityFollowAction {
    let Some(existing) = runtime.visibility_tokens.get(slot_id).cloned() else {
        return VisibilityFollowAction::Ignored;
    };
    if existing.hwnd != hwnd || existing.identity_epoch != identity_epoch {
        return VisibilityFollowAction::Ignored;
    }

    match existing.state {
        VisibilityFollowState::Minimizing => {
            let cancelled = VisibilityFollowState::CancellingMinimize {
                cancelled_tx_id: existing.follow_tx_id,
            };
            if let Some(tok) = runtime.visibility_tokens.get_mut(slot_id) {
                tok.anchor_visibility_gen = new_anchor_visibility_gen;
                tok.state = cancelled;
            }
            VisibilityFollowAction::StateUpdated(cancelled)
        }
        VisibilityFollowState::MinimizedByZoneFlow => {
            if !observed_is_iconic {
                runtime.visibility_tokens.remove(slot_id);
                return VisibilityFollowAction::Cleared;
            }
            let tx_id = runtime.next_tx_id();
            let mv = PendingMove::new(
                tx_id,
                hwnd,
                observed_visible,
                desired_visible,
                desired_visible,
                now,
                crate::core::dock::DEFAULT_MOVE_MAX_ATTEMPTS,
            )
            .with_kind(MoveKind::RestoreFollow)
            .with_expected_state(Some(false), Some(false), expected_topmost)
            .with_identity_epoch(identity_epoch);
            if let Some(tok) = runtime.visibility_tokens.get_mut(slot_id) {
                tok.anchor_visibility_gen = new_anchor_visibility_gen;
                tok.follow_tx_id = tx_id;
                tok.state = VisibilityFollowState::Restoring;
            }
            if let Some(dispatched) = runtime.queue.enqueue(mv) {
                VisibilityFollowAction::DispatchRestore(dispatched.clone())
            } else {
                VisibilityFollowAction::StateUpdated(VisibilityFollowState::Restoring)
            }
        }
        VisibilityFollowState::CancellingMinimize { .. } | VisibilityFollowState::Restoring => {
            VisibilityFollowAction::Ignored
        }
    }
}

/// Handle verified settlement of a `MinimizeFollow` or `RestoreFollow` transaction.
///
/// Drops unrelated stale completions whose `(hwnd, identity_epoch, tx_id)` matches
/// neither `follow_tx_id` nor `CancellingMinimize { cancelled_tx_id }`.
#[allow(clippy::too_many_arguments)]
pub fn on_visibility_move_settled(
    runtime: &mut DockRuntime,
    slot_id: &str,
    hwnd: isize,
    identity_epoch: u64,
    tx_id: u64,
    observed: ObservedWindowState,
    desired_restore_rect: Rect,
    expected_topmost: Option<bool>,
    now: Instant,
) -> VisibilityFollowAction {
    let Some(token) = runtime.visibility_tokens.get(slot_id).cloned() else {
        return VisibilityFollowAction::Ignored;
    };
    if token.hwnd != hwnd || token.identity_epoch != identity_epoch {
        return VisibilityFollowAction::Ignored;
    }

    match token.state {
        VisibilityFollowState::Minimizing => {
            if token.follow_tx_id != tx_id {
                return VisibilityFollowAction::Ignored;
            }
            if observed.is_iconic {
                if let Some(tok) = runtime.visibility_tokens.get_mut(slot_id) {
                    tok.state = VisibilityFollowState::MinimizedByZoneFlow;
                }
                VisibilityFollowAction::StateUpdated(VisibilityFollowState::MinimizedByZoneFlow)
            } else {
                VisibilityFollowAction::Ignored
            }
        }
        VisibilityFollowState::CancellingMinimize { cancelled_tx_id } => {
            if cancelled_tx_id != tx_id {
                return VisibilityFollowAction::Ignored;
            }
            if observed.is_iconic {
                // Delayed OS SW_SHOWMINNOACTIVE landed: deterministically issue ONE
                // bounded compensating RestoreFollow.
                let restore_tx_id = runtime.next_tx_id();
                let mv = PendingMove::new(
                    restore_tx_id,
                    hwnd,
                    observed.visible,
                    desired_restore_rect,
                    desired_restore_rect,
                    now,
                    crate::core::dock::DEFAULT_MOVE_MAX_ATTEMPTS,
                )
                .with_kind(MoveKind::RestoreFollow)
                .with_expected_state(Some(false), Some(false), expected_topmost)
                .with_identity_epoch(identity_epoch);
                if let Some(tok) = runtime.visibility_tokens.get_mut(slot_id) {
                    tok.follow_tx_id = restore_tx_id;
                    tok.state = VisibilityFollowState::Restoring;
                }
                if let Some(dispatched) = runtime.queue.enqueue(mv) {
                    VisibilityFollowAction::DispatchRestore(dispatched.clone())
                } else {
                    VisibilityFollowAction::StateUpdated(VisibilityFollowState::Restoring)
                }
            } else {
                runtime.visibility_tokens.remove(slot_id);
                VisibilityFollowAction::Cleared
            }
        }
        VisibilityFollowState::Restoring => {
            if token.follow_tx_id != tx_id {
                return VisibilityFollowAction::Ignored;
            }
            if !observed.is_iconic {
                runtime.visibility_tokens.remove(slot_id);
                VisibilityFollowAction::Cleared
            } else {
                VisibilityFollowAction::Ignored
            }
        }
        VisibilityFollowState::MinimizedByZoneFlow => VisibilityFollowAction::Ignored,
    }
}

/// Correlate an incoming companion visibility WinEvent (`MINIMIZESTART`, `HIDE`, `MINIMIZEEND`,
/// `SHOW`) against any in-flight programmatic visibility transaction so ZoneFlow's own
/// `SW_SHOWMINNOACTIVE` / `SW_SHOWNOACTIVATE` events are never misclassified as manual user overrides.
#[allow(clippy::too_many_arguments)]
pub fn on_companion_visibility_winevent(
    runtime: &mut DockRuntime,
    slot_id: &str,
    hwnd: isize,
    identity_epoch: u64,
    observed: ObservedWindowState,
    desired_restore_rect: Rect,
    expected_topmost: Option<bool>,
    now: Instant,
) -> VisibilityFollowAction {
    let has_inflight_vis_move = runtime
        .queue
        .active(hwnd)
        .is_some_and(|m| m.identity_epoch == identity_epoch && m.kind.is_visibility_follow())
        || runtime
            .queue
            .quarantine(hwnd)
            .is_some_and(|q| q.identity_epoch == identity_epoch && q.kind.is_visibility_follow());

    if let Some(token) = runtime.visibility_tokens.get(slot_id).cloned() {
        if token.hwnd != hwnd || token.identity_epoch != identity_epoch {
            return VisibilityFollowAction::Ignored;
        }
        match token.state {
            VisibilityFollowState::Minimizing => {
                // Programmatic minimize in-flight: expected settlement signal, NEVER manual override.
                if observed.is_iconic {
                    if let Some(tok) = runtime.visibility_tokens.get_mut(slot_id) {
                        tok.state = VisibilityFollowState::MinimizedByZoneFlow;
                    }
                    return VisibilityFollowAction::StateUpdated(
                        VisibilityFollowState::MinimizedByZoneFlow,
                    );
                }
                return VisibilityFollowAction::Ignored;
            }
            VisibilityFollowState::CancellingMinimize { cancelled_tx_id } => {
                // Programmatic minimize landed after anchor returned: compensate once!
                if observed.is_iconic {
                    return on_visibility_move_settled(
                        runtime,
                        slot_id,
                        hwnd,
                        identity_epoch,
                        cancelled_tx_id,
                        observed,
                        desired_restore_rect,
                        expected_topmost,
                        now,
                    );
                }
                return VisibilityFollowAction::Ignored;
            }
            VisibilityFollowState::Restoring => {
                // Programmatic restore in-flight: expected settlement signal, NEVER manual override.
                if !observed.is_iconic {
                    runtime.visibility_tokens.remove(slot_id);
                    return VisibilityFollowAction::Cleared;
                }
                return VisibilityFollowAction::Ignored;
            }
            VisibilityFollowState::MinimizedByZoneFlow => {
                if has_inflight_vis_move {
                    return VisibilityFollowAction::Ignored;
                }
                // No programmatic visibility tx in-flight and user manually restored the companion:
                // clear token and record manual override for this anchor_visibility_gen.
                if !observed.is_iconic {
                    runtime.visibility_tokens.remove(slot_id);
                    runtime
                        .manual_visibility_overrides
                        .insert(slot_id.to_string(), token.anchor_visibility_gen);
                    return VisibilityFollowAction::Cleared;
                }
                return VisibilityFollowAction::Ignored;
            }
        }
    }

    // No token present: if no programmatic visibility tx is in-flight and user manually
    // minimized/hid the companion, record manual override so future anchor hides don't mint a token.
    if !has_inflight_vis_move && observed.is_iconic {
        let gen = runtime
            .anchor_visibility_gens
            .get(slot_id)
            .copied()
            .unwrap_or(0);
        runtime
            .manual_visibility_overrides
            .insert(slot_id.to_string(), gen);
        return VisibilityFollowAction::Cleared;
    }

    VisibilityFollowAction::Ignored
}

/// Discard any visibility-follow token immediately on `GoneOrReplaced`.
pub fn on_visibility_identity_gone(runtime: &mut DockRuntime, slot_id: &str, hwnd: isize) -> bool {
    if runtime
        .visibility_tokens
        .get(slot_id)
        .is_some_and(|t| t.hwnd == hwnd)
    {
        runtime.visibility_tokens.remove(slot_id);
        true
    } else {
        false
    }
}

/// Collect tokens eligible for restore on explicit detach or shutdown:
/// ONLY verified ZoneFlow-induced minimization (`MinimizedByZoneFlow` / `CancellingMinimize`
/// / settled `Minimizing`), never user-minimized windows.
pub fn collect_zoneflow_minimized_tokens(
    runtime: &DockRuntime,
) -> Vec<(String, VisibilityFollowToken)> {
    runtime
        .visibility_tokens
        .iter()
        .filter(|(_, tok)| {
            matches!(
                tok.state,
                VisibilityFollowState::MinimizedByZoneFlow
                    | VisibilityFollowState::CancellingMinimize { .. }
            )
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

// ---------------------------------------------------------------------------
// Bounded Dependency-Ordered Group Barrier (`ActiveGroupTransaction`)
// ---------------------------------------------------------------------------

/// Composite key binding a group transaction to its exact topology, layout, and Apply epochs.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GroupTxKey {
    pub group_id: String,
    pub topology_gen: u64,
    pub layout_generation: u64,
    pub apply_epoch: u64,
}

/// Role of one participant in a relative / MakeRoom group transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupParticipantRole {
    Companion {
        slot_id: String,
        allow_overlap: bool,
    },
    MakeRoomTarget {
        anchor_id: String,
    },
}

impl GroupParticipantRole {
    pub fn owner_key(&self) -> DockOwnerKey {
        match self {
            Self::Companion { slot_id, .. } => DockOwnerKey::Slot(slot_id.clone()),
            Self::MakeRoomTarget { anchor_id } => DockOwnerKey::AnchorGroup(anchor_id.clone()),
        }
    }

    pub fn is_target(&self) -> bool {
        matches!(self, Self::MakeRoomTarget { .. })
    }

    pub fn allows_overlap(&self) -> bool {
        match self {
            Self::Companion { allow_overlap, .. } => *allow_overlap,
            Self::MakeRoomTarget { .. } => false,
        }
    }
}

/// Pre-flight participant specification for an [`ActiveGroupTransaction`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupParticipantSpec {
    pub id: String,
    pub role: GroupParticipantRole,
    pub hwnd: isize,
    pub identity_epoch: u64,
    pub pre_tx_rect: Rect,
    pub pre_tx_accepted_envelope: Option<Rect>,
    pub target_rect: Rect,
    pub expected_topmost: Option<bool>,
    pub cross_monitor: bool,
    pub on_primary_monitor: bool,
}

/// Ledger entry for any participant whose move was dispatched or settled in any wave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MutatedParticipant {
    pub id: String,
    pub role: GroupParticipantRole,
    pub hwnd: isize,
    pub identity_epoch: u64,
    pub pre_tx_rect: Rect,
    pub pre_tx_accepted_envelope: Option<Rect>,
    pub expected_topmost: Option<bool>,
    pub cross_monitor: bool,
}

/// Phase of an [`ActiveGroupTransaction`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupTxPhase {
    DispatchingWave { wave_index: usize },
    RollingBack { rollback_wave_index: usize },
    Committed,
    RolledBack,
    Failed,
}

/// Pre-flight rejection error for an [`ActiveGroupTransaction`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupTxPlanError {
    DispatchPaused,
    EmptyGroup,
    CycleConflict {
        involved_ids: Vec<String>,
    },
    OccupancyConflict {
        participant_id: String,
        blocker_id: String,
    },
    ClaimConflict {
        detail: String,
    },
}

/// Outcome of advancing an [`ActiveGroupTransaction`] after a participant settles or fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupTxStepOutcome {
    /// Ignored because key/tx_id is stale or transaction is not active.
    StaleOrInactive,
    /// Waiting for other participants in the current wave.
    InProgress { remaining_in_wave: usize },
    /// Current wave drained cleanly; next wave moves were enqueued.
    DispatchedNextWave {
        wave_index: usize,
        moves: Vec<PendingMove>,
    },
    /// All waves settled cleanly; ready for atomic promotion of Apply slots/anchors/envelope.
    Committed { key: GroupTxKey },
    /// Partial failure in a wave triggered dependency-ordered compensating rollback.
    RollbackDispatched {
        rollback_wave_index: usize,
        cycle_fallback: bool,
        moves: Vec<PendingMove>,
    },
    /// Compensating rollback completed across all mutated participants.
    RolledBack {
        key: GroupTxKey,
        failed_participant_id: String,
    },
}

/// Returns true if overlap between two distinct participants `a` and `b` is explicitly permitted:
/// - `allow_overlap: true` on both companions, OR
/// - `allow_overlap: true` on a companion paired with a `MakeRoomTarget` anchor.
pub fn pair_overlap_permitted(a: &GroupParticipantRole, b: &GroupParticipantRole) -> bool {
    matches!(
        (a, b),
        (
            GroupParticipantRole::Companion {
                allow_overlap: true,
                ..
            },
            GroupParticipantRole::Companion {
                allow_overlap: true,
                ..
            },
        ) | (
            GroupParticipantRole::Companion {
                allow_overlap: true,
                ..
            },
            GroupParticipantRole::MakeRoomTarget { .. },
        ) | (
            GroupParticipantRole::MakeRoomTarget { .. },
            GroupParticipantRole::Companion {
                allow_overlap: true,
                ..
            },
        )
    )
}

/// Build bounded topological wave layers via Kahn's algorithm over distinct participants (`u != v`).
///
/// - Adds directed edge `u -> v` whenever participant `u`'s verified pre-transaction rect
///   intersects participant `v`'s target rect (`u` must vacate before `v` enters).
/// - Explicitly excludes self-overlap (`u == v`) and any pair whose overlap is permitted.
/// - Returns `Ok(waves)` (`waves.len() <= participants.len()`), with a single Wave 0 fast path
///   when the graph has 0 edges.
/// - Returns `Err(involved_ids)` on any cycle (e.g., two windows swapping overlapping rects
///   with no free intermediate region) so the caller rejects at pre-flight with zero moves.
pub fn build_dependency_waves(
    participants: &[GroupParticipantSpec],
) -> Result<Vec<Vec<usize>>, Vec<String>> {
    let n = participants.len();
    if n == 0 {
        return Ok(Vec::new());
    }

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_degree: Vec<usize> = vec![0; n];
    let mut edge_count = 0usize;

    for u in 0..n {
        for v in 0..n {
            if u == v {
                continue;
            }
            if pair_overlap_permitted(&participants[u].role, &participants[v].role) {
                continue;
            }
            if rects_overlap(participants[u].pre_tx_rect, participants[v].target_rect) {
                adj[u].push(v);
                in_degree[v] += 1;
                edge_count += 1;
            }
        }
    }

    if edge_count == 0 {
        return Ok(vec![(0..n).collect()]);
    }

    let mut waves: Vec<Vec<usize>> = Vec::new();
    let mut placed = 0usize;
    let mut current_wave: Vec<usize> = (0..n).filter(|&i| in_degree[i] == 0).collect();

    while !current_wave.is_empty() {
        placed += current_wave.len();
        let mut next_wave = Vec::new();
        for &u in &current_wave {
            for &v in &adj[u] {
                in_degree[v] -= 1;
                if in_degree[v] == 0 {
                    next_wave.push(v);
                }
            }
        }
        next_wave.sort_unstable();
        waves.push(current_wave);
        current_wave = next_wave;
    }

    if placed < n {
        let involved: Vec<String> = (0..n)
            .filter(|&i| in_degree[i] > 0)
            .map(|i| participants[i].id.clone())
            .collect();
        return Err(involved);
    }

    Ok(waves)
}

/// Build dependency-ordered compensating rollback waves over `mutated` participants.
///
/// Edge `u -> v` (`u != v`, excluding permitted overlaps) means `u`'s current observed rect
/// intersects `v`'s verified `pre_tx_rect` (`u` must vacate before `v` restores).
/// If external movement induced a rollback cycle, falls back cleanly to vacate-first
/// ordering and returns `cycle_fallback = true`.
pub fn build_rollback_waves(
    mutated: &[MutatedParticipant],
    observed_rects: &HashMap<isize, Rect>,
) -> (Vec<Vec<usize>>, bool) {
    let n = mutated.len();
    if n == 0 {
        return (Vec::new(), false);
    }

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_degree: Vec<usize> = vec![0; n];

    for u in 0..n {
        let Some(&u_obs) = observed_rects.get(&mutated[u].hwnd) else {
            continue;
        };
        for v in 0..n {
            if u == v {
                continue;
            }
            if pair_overlap_permitted(&mutated[u].role, &mutated[v].role) {
                continue;
            }
            if rects_overlap(u_obs, mutated[v].pre_tx_rect) {
                adj[u].push(v);
                in_degree[v] += 1;
            }
        }
    }

    let mut waves: Vec<Vec<usize>> = Vec::new();
    let mut placed = vec![false; n];
    let mut current: Vec<usize> = (0..n).filter(|&i| in_degree[i] == 0).collect();

    while !current.is_empty() {
        let mut next = Vec::new();
        for &u in &current {
            placed[u] = true;
            for &v in &adj[u] {
                in_degree[v] = in_degree[v].saturating_sub(1);
                if in_degree[v] == 0 && !placed[v] {
                    next.push(v);
                }
            }
        }
        next.sort_unstable();
        waves.push(current);
        current = next;
    }

    let remaining: Vec<usize> = (0..n).filter(|&i| !placed[i]).collect();
    if !remaining.is_empty() {
        // External movement induced a rollback cycle: dispatch remaining in deterministic
        // single-item vacate-first fallback waves.
        for idx in remaining {
            waves.push(vec![idx]);
        }
        return (waves, true);
    }

    (waves, false)
}

/// Validate every relative group participant's `target_rect` against Stage 1 `ScreenEdge`
/// reservations/exclusions (on primary monitor) and all other relative groups' occupied rects.
pub fn validate_relative_against_shared_occupancy(
    participants: &[GroupParticipantSpec],
    screen_edge_occupied: &[OccupiedRegion],
    other_relative_occupied: &[OccupiedRegion],
) -> Result<(), GroupTxPlanError> {
    let participant_ids: HashSet<&str> = participants.iter().map(|p| p.id.as_str()).collect();

    for p in participants {
        if p.on_primary_monitor {
            for occ in screen_edge_occupied {
                if participant_ids.contains(occ.owner_id.as_str()) {
                    continue;
                }
                if rects_overlap(p.target_rect, occ.rect) {
                    return Err(GroupTxPlanError::OccupancyConflict {
                        participant_id: p.id.clone(),
                        blocker_id: occ.owner_id.clone(),
                    });
                }
            }
        }
        for occ in other_relative_occupied {
            if participant_ids.contains(occ.owner_id.as_str()) {
                continue;
            }
            let permitted = p.role.allows_overlap() && occ.allow_overlap;
            if !permitted && rects_overlap(p.target_rect, occ.rect) {
                return Err(GroupTxPlanError::OccupancyConflict {
                    participant_id: p.id.clone(),
                    blocker_id: occ.owner_id.clone(),
                });
            }
        }
    }

    Ok(())
}

/// Check whether any candidate Stage 1 `ScreenEdge` placement overlaps committed, in-flight,
/// or quarantined primary-monitor relative dock occupancy (bidirectional pre-dispatch gate).
pub fn find_screen_edge_conflict_with_relative(
    placements: &[DockSlotPlacement],
    relative_occupied: &BTreeMap<String, OccupiedRegion>,
) -> Option<(Rect, Rect)> {
    for p in placements {
        for (rel_owner, occ) in relative_occupied {
            if p.slot_id == *rel_owner {
                continue;
            }
            if rects_overlap(p.rect, occ.rect) {
                return Some((p.rect, occ.rect));
            }
        }
    }
    None
}

/// Worker-owned bounded dependency-ordered group transaction barrier.
#[derive(Clone, Debug)]
pub struct ActiveGroupTransaction {
    pub key: GroupTxKey,
    pub phase: GroupTxPhase,
    pub participants: Vec<GroupParticipantSpec>,
    pub waves: Vec<Vec<usize>>,
    /// Active `(hwnd -> (participant_index, tx_id))` in the current wave.
    pub pending_in_wave: HashMap<isize, (usize, u64)>,
    /// Ledger of every participant whose move was dispatched or settled across ANY wave.
    pub mutated_participants: Vec<MutatedParticipant>,
    /// Rollback waves computed if a partial failure occurs in any wave.
    pub rollback_waves: Vec<Vec<usize>>,
    /// Active `(hwnd -> (mutated_index, tx_id))` in the current rollback wave.
    pub pending_rollback_in_wave: HashMap<isize, (usize, u64)>,
    /// Participant ID that triggered rollback (if any).
    pub failed_participant_id: Option<String>,
    /// Updated `accepted_envelope` proposed by this transaction (promoted only on `Committed`).
    pub proposed_accepted_envelope: Option<Rect>,
    /// Prior `accepted_envelope` preserved for rollback.
    pub prior_accepted_envelope: Option<Rect>,
    /// Pre-tx snapshot of `runtime.relative_occupied_rects` entries touched by this tx,
    /// restored cleanly if the transaction rolls back or fails.
    pub prior_relative_occupied: HashMap<String, Option<OccupiedRegion>>,
    /// HWNDs whose tentative ownership claim was newly acquired by this transaction
    /// (not already dock-protected before `start`), released on rollback unless quarantined.
    pub newly_claimed_hwnds: Vec<isize>,
    /// Observed rects recorded when rollback begins so `RollbackRestore` uses the window's
    /// true current rect as `origin_visible` (preventing premature `PendingApply -> Settling`).
    pub rollback_observed_rects: HashMap<isize, Rect>,
    /// Quarantined HWNDs whose ownership must remain protected across rollback cleanup.
    pub rollback_quarantined_hwnds: HashSet<isize>,
    /// Whether rollback used cycle-fallback ordering.
    pub rollback_cycle_fallback: bool,
    /// Whether any `RollbackRestore` move itself failed during `RollingBack`.
    pub rollback_had_failure: bool,
}

impl ActiveGroupTransaction {
    /// Pre-flight validate, compute dependency waves, atomically acquire tentative ownership
    /// claims, and dispatch Wave 0 through `PendingMoveQueue`.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        runtime: &mut DockRuntime,
        ownership: &mut DockOwnershipRegistry,
        key: GroupTxKey,
        participants: Vec<GroupParticipantSpec>,
        screen_edge_occupied: &[OccupiedRegion],
        other_relative_occupied: &[OccupiedRegion],
        prior_accepted_envelope: Option<Rect>,
        proposed_accepted_envelope: Option<Rect>,
        now: Instant,
    ) -> Result<(Self, Vec<PendingMove>), GroupTxPlanError> {
        if runtime.is_dispatch_paused() {
            return Err(GroupTxPlanError::DispatchPaused);
        }
        if participants.is_empty() {
            return Err(GroupTxPlanError::EmptyGroup);
        }

        // 1. Bidirectional pre-dispatch occupancy validation.
        validate_relative_against_shared_occupancy(
            &participants,
            screen_edge_occupied,
            other_relative_occupied,
        )?;

        // 2. Build bounded dependency waves; reject impossible cycles before any claim/move.
        let waves = build_dependency_waves(&participants)
            .map_err(|involved_ids| GroupTxPlanError::CycleConflict { involved_ids })?;

        // 3. Atomically acquire tentative ownership claims for all participants,
        //    recording which HWNDs were newly claimed so rollback releases only tentative
        //    claims acquired by this transaction (preserving prior committed claims).
        let newly_claimed_hwnds: Vec<isize> = participants
            .iter()
            .filter(|p| !ownership.is_dock_protected(p.hwnd))
            .map(|p| p.hwnd)
            .collect();
        let claim_specs: Vec<(isize, DockOwnerKey)> = participants
            .iter()
            .map(|p| (p.hwnd, p.role.owner_key()))
            .collect();
        ownership
            .claim_group_atomic(&claim_specs)
            .map_err(|detail| GroupTxPlanError::ClaimConflict { detail })?;

        let mut tx = Self {
            key,
            phase: GroupTxPhase::DispatchingWave { wave_index: 0 },
            participants,
            waves,
            pending_in_wave: HashMap::new(),
            mutated_participants: Vec::new(),
            rollback_waves: Vec::new(),
            pending_rollback_in_wave: HashMap::new(),
            failed_participant_id: None,
            proposed_accepted_envelope,
            prior_accepted_envelope,
            prior_relative_occupied: HashMap::new(),
            newly_claimed_hwnds,
            rollback_observed_rects: HashMap::new(),
            rollback_quarantined_hwnds: HashSet::new(),
            rollback_cycle_fallback: false,
            rollback_had_failure: false,
        };
        let dispatched = tx.dispatch_wave(runtime, 0, now);
        Ok((tx, dispatched))
    }

    fn dispatch_wave(
        &mut self,
        runtime: &mut DockRuntime,
        wave_index: usize,
        now: Instant,
    ) -> Vec<PendingMove> {
        self.phase = GroupTxPhase::DispatchingWave { wave_index };
        self.pending_in_wave.clear();
        let mut dispatched = Vec::new();
        let Some(indices) = self.waves.get(wave_index).cloned() else {
            return dispatched;
        };

        for idx in indices {
            let p = &self.participants[idx];
            let tx_id = runtime.next_tx_id();
            let mv = PendingMove::new(
                tx_id,
                p.hwnd,
                p.pre_tx_rect,
                p.target_rect,
                p.target_rect,
                now,
                crate::core::dock::DEFAULT_MOVE_MAX_ATTEMPTS,
            )
            .with_expected_state(Some(false), Some(false), p.expected_topmost)
            .with_layout_generation(self.key.layout_generation)
            .with_identity_epoch(p.identity_epoch)
            .with_apply_epoch(self.key.apply_epoch)
            .with_cross_monitor(p.cross_monitor, now);

            self.pending_in_wave.insert(p.hwnd, (idx, tx_id));
            if !self
                .mutated_participants
                .iter()
                .any(|m| m.hwnd == p.hwnd && m.identity_epoch == p.identity_epoch)
            {
                self.mutated_participants.push(MutatedParticipant {
                    id: p.id.clone(),
                    role: p.role.clone(),
                    hwnd: p.hwnd,
                    identity_epoch: p.identity_epoch,
                    pre_tx_rect: p.pre_tx_rect,
                    pre_tx_accepted_envelope: p.pre_tx_accepted_envelope,
                    expected_topmost: p.expected_topmost,
                    cross_monitor: p.cross_monitor,
                });
            }

            if p.on_primary_monitor {
                self.prior_relative_occupied
                    .entry(p.id.clone())
                    .or_insert_with(|| runtime.relative_occupied_rects.get(&p.id).cloned());
                runtime.relative_occupied_rects.insert(
                    p.id.clone(),
                    OccupiedRegion {
                        owner_id: p.id.clone(),
                        rect: p.target_rect,
                        allow_overlap: p.role.allows_overlap(),
                    },
                );
            }
            if let Some(active_mv) = runtime.queue.enqueue(mv) {
                dispatched.push(active_mv.clone());
            }
        }

        dispatched
    }

    /// Record verified settlement of one participant move `(hwnd, tx_id)`.
    pub fn record_settled(
        &mut self,
        runtime: &mut DockRuntime,
        ownership: &mut DockOwnershipRegistry,
        hwnd: isize,
        tx_id: u64,
        now: Instant,
    ) -> GroupTxStepOutcome {
        match self.phase {
            GroupTxPhase::DispatchingWave { wave_index } => {
                let Some(&(idx, expected_tx)) = self.pending_in_wave.get(&hwnd) else {
                    return GroupTxStepOutcome::StaleOrInactive;
                };
                if expected_tx != tx_id {
                    return GroupTxStepOutcome::StaleOrInactive;
                }
                self.pending_in_wave.remove(&hwnd);
                let _ = idx;
                if !self.pending_in_wave.is_empty() {
                    return GroupTxStepOutcome::InProgress {
                        remaining_in_wave: self.pending_in_wave.len(),
                    };
                }
                let next_wave = wave_index + 1;
                if next_wave < self.waves.len() {
                    let moves = self.dispatch_wave(runtime, next_wave, now);
                    GroupTxStepOutcome::DispatchedNextWave {
                        wave_index: next_wave,
                        moves,
                    }
                } else {
                    // All waves settled cleanly: commit ownership atomically.
                    for p in &self.participants {
                        ownership.commit_owner(&p.role.owner_key());
                    }
                    self.phase = GroupTxPhase::Committed;
                    GroupTxStepOutcome::Committed {
                        key: self.key.clone(),
                    }
                }
            }
            GroupTxPhase::RollingBack {
                rollback_wave_index,
            } => {
                let Some(&(_, expected_tx)) = self.pending_rollback_in_wave.get(&hwnd) else {
                    return GroupTxStepOutcome::StaleOrInactive;
                };
                if expected_tx != tx_id {
                    return GroupTxStepOutcome::StaleOrInactive;
                }
                self.pending_rollback_in_wave.remove(&hwnd);
                if !self.pending_rollback_in_wave.is_empty() {
                    return GroupTxStepOutcome::InProgress {
                        remaining_in_wave: self.pending_rollback_in_wave.len(),
                    };
                }
                let next_rb = rollback_wave_index + 1;
                if next_rb < self.rollback_waves.len() {
                    let moves = self.dispatch_rollback_wave(runtime, next_rb, now);
                    GroupTxStepOutcome::RollbackDispatched {
                        rollback_wave_index: next_rb,
                        cycle_fallback: self.rollback_cycle_fallback,
                        moves,
                    }
                } else {
                    self.finalize_rollback_cleanup(runtime, ownership);
                    self.phase = if self.rollback_had_failure {
                        GroupTxPhase::Failed
                    } else {
                        GroupTxPhase::RolledBack
                    };
                    GroupTxStepOutcome::RolledBack {
                        key: self.key.clone(),
                        failed_participant_id: self
                            .failed_participant_id
                            .clone()
                            .unwrap_or_default(),
                    }
                }
            }
            GroupTxPhase::Committed | GroupTxPhase::RolledBack | GroupTxPhase::Failed => {
                GroupTxStepOutcome::StaleOrInactive
            }
        }
    }

    /// Record failure of one participant in ANY wave (Wave 0, intermediate, or final wave).
    ///
    /// Immediately cancels all undispatched subsequent waves, filters out `GoneOrReplaced`
    /// and unresolved quarantined HWNDs, builds a dependency-ordered compensating rollback
    /// plan over `mutated_participants`, and dispatches Wave 0 of `MoveKind::RollbackRestore`.
    #[allow(clippy::too_many_arguments)]
    pub fn record_failed(
        &mut self,
        runtime: &mut DockRuntime,
        ownership: &mut DockOwnershipRegistry,
        failed_hwnd: isize,
        tx_id: u64,
        gone_or_replaced_hwnds: &HashSet<isize>,
        quarantined_hwnds: &HashSet<isize>,
        observed_rects: &HashMap<isize, Rect>,
        now: Instant,
    ) -> GroupTxStepOutcome {
        match self.phase {
            GroupTxPhase::DispatchingWave { .. } => {
                let Some(&(idx, expected_tx)) = self.pending_in_wave.get(&failed_hwnd) else {
                    return GroupTxStepOutcome::StaleOrInactive;
                };
                if expected_tx != tx_id {
                    return GroupTxStepOutcome::StaleOrInactive;
                }
                self.pending_in_wave.remove(&failed_hwnd);
                let failed_id = self.participants[idx].id.clone();
                self.failed_participant_id = Some(failed_id.clone());
                self.rollback_observed_rects = observed_rects.clone();
                self.rollback_quarantined_hwnds
                    .extend(quarantined_hwnds.iter().copied());

                // Release ownership for any GoneOrReplaced HWNDs immediately; retain ownership
                // for unresolved quarantined HWNDs.
                for &gone_hwnd in gone_or_replaced_hwnds {
                    ownership.release_hwnd(gone_hwnd);
                }

                // Filter mutated participants eligible for compensating RollbackRestore:
                // exclude GoneOrReplaced and unresolved quarantined HWNDs.
                self.mutated_participants.retain(|m| {
                    !gone_or_replaced_hwnds.contains(&m.hwnd)
                        && !quarantined_hwnds.contains(&m.hwnd)
                });

                if self.mutated_participants.is_empty() {
                    self.finalize_rollback_cleanup(runtime, ownership);
                    self.phase = GroupTxPhase::RolledBack;
                    return GroupTxStepOutcome::RolledBack {
                        key: self.key.clone(),
                        failed_participant_id: failed_id,
                    };
                }

                let (rb_waves, cycle_fallback) =
                    build_rollback_waves(&self.mutated_participants, observed_rects);
                self.rollback_waves = rb_waves;
                self.rollback_cycle_fallback = cycle_fallback;
                let moves = self.dispatch_rollback_wave(runtime, 0, now);
                GroupTxStepOutcome::RollbackDispatched {
                    rollback_wave_index: 0,
                    cycle_fallback,
                    moves,
                }
            }
            GroupTxPhase::RollingBack {
                rollback_wave_index,
            } => {
                let Some(&(_, expected_tx)) = self.pending_rollback_in_wave.get(&failed_hwnd)
                else {
                    return GroupTxStepOutcome::StaleOrInactive;
                };
                if expected_tx != tx_id {
                    return GroupTxStepOutcome::StaleOrInactive;
                }
                self.pending_rollback_in_wave.remove(&failed_hwnd);
                self.rollback_had_failure = true;
                self.rollback_quarantined_hwnds
                    .extend(quarantined_hwnds.iter().copied());
                for &gone_hwnd in gone_or_replaced_hwnds {
                    ownership.release_hwnd(gone_hwnd);
                }
                if !self.pending_rollback_in_wave.is_empty() {
                    return GroupTxStepOutcome::InProgress {
                        remaining_in_wave: self.pending_rollback_in_wave.len(),
                    };
                }
                let next_rb = rollback_wave_index + 1;
                if next_rb < self.rollback_waves.len() {
                    let moves = self.dispatch_rollback_wave(runtime, next_rb, now);
                    GroupTxStepOutcome::RollbackDispatched {
                        rollback_wave_index: next_rb,
                        cycle_fallback: self.rollback_cycle_fallback,
                        moves,
                    }
                } else {
                    self.finalize_rollback_cleanup(runtime, ownership);
                    self.phase = GroupTxPhase::Failed;
                    GroupTxStepOutcome::RolledBack {
                        key: self.key.clone(),
                        failed_participant_id: self
                            .failed_participant_id
                            .clone()
                            .unwrap_or_default(),
                    }
                }
            }
            GroupTxPhase::Committed | GroupTxPhase::RolledBack | GroupTxPhase::Failed => {
                GroupTxStepOutcome::StaleOrInactive
            }
        }
    }

    fn finalize_rollback_cleanup(
        &mut self,
        runtime: &mut DockRuntime,
        ownership: &mut DockOwnershipRegistry,
    ) {
        for (id, prev) in self.prior_relative_occupied.drain() {
            if let Some(region) = prev {
                runtime.relative_occupied_rects.insert(id, region);
            } else {
                runtime.relative_occupied_rects.remove(&id);
            }
        }
        for hwnd in self.newly_claimed_hwnds.drain(..) {
            if !self.rollback_quarantined_hwnds.contains(&hwnd) {
                ownership.release_hwnd(hwnd);
            }
        }
    }

    fn dispatch_rollback_wave(
        &mut self,
        runtime: &mut DockRuntime,
        rb_wave_index: usize,
        now: Instant,
    ) -> Vec<PendingMove> {
        self.phase = GroupTxPhase::RollingBack {
            rollback_wave_index: rb_wave_index,
        };
        self.pending_rollback_in_wave.clear();
        let mut dispatched = Vec::new();
        let Some(indices) = self.rollback_waves.get(rb_wave_index).cloned() else {
            return dispatched;
        };

        for idx in indices {
            let m = &self.mutated_participants[idx];
            let rb_tx_id = runtime.next_tx_id();
            let origin_visible = self
                .rollback_observed_rects
                .get(&m.hwnd)
                .copied()
                .unwrap_or(m.pre_tx_rect);
            let mv = PendingMove::new(
                rb_tx_id,
                m.hwnd,
                origin_visible,
                m.pre_tx_rect,
                m.pre_tx_rect,
                now,
                crate::core::dock::DEFAULT_MOVE_MAX_ATTEMPTS,
            )
            .with_kind(MoveKind::RollbackRestore)
            .with_expected_state(Some(false), Some(false), m.expected_topmost)
            .with_layout_generation(self.key.layout_generation)
            .with_identity_epoch(m.identity_epoch)
            .with_cross_monitor(m.cross_monitor, now);

            self.pending_rollback_in_wave
                .insert(m.hwnd, (idx, rb_tx_id));
            if let Some(active_mv) = runtime.queue.enqueue(mv) {
                dispatched.push(active_mv.clone());
            }
        }

        dispatched
    }
}

// ---------------------------------------------------------------------------
// Coupled MakeRoom Shared-Border Resize Re-Solve
// ---------------------------------------------------------------------------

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::dock::relayout::plan_and_dispatch_relayout;
    use crate::api::dock::{DockSlotStatus, ManagedSlotRuntime};
    use crate::api::state::Inner;
    use crate::core::config::{
        AppAnchorConfig, AppAnchorMode, AppConfig, DockAnchorTargetSpec, DockConfig, DockLength,
        MakeRoomSplitPrecedence,
    };
    use crate::core::dock::{DockLayoutRequest, DockReservationError, DockSide, MoveCompletion};
    use crate::platform::win32::WindowIdentity;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }

    fn make_anchor(id: &str, exe: &str, mode: AppAnchorMode) -> AppAnchorConfig {
        AppAnchorConfig {
            id: id.into(),
            name: id.into(),
            matcher: DockAnchorTargetSpec {
                exe_path: exe.into(),
                ..Default::default()
            },
            mode,
            split_precedence: MakeRoomSplitPrecedence::TopBottomFirst,
            min_target_width_px: 480,
            min_target_height_px: 320,
        }
    }

    #[test]
    fn anchor_epoch_authority_isolated_across_applied_effective_matching_retry_reload_toggle() {
        let mut cfg = AppConfig::default();
        cfg.dock.enabled = true;
        cfg.dock
            .app_anchors
            .push(make_anchor("a1", "code.exe", AppAnchorMode::Observe));
        let mut inner = Inner::new(cfg);

        // Initial committed anchor matches disk/initial config.
        assert_eq!(inner.applied_dock_config().app_anchors.len(), 1);
        assert_eq!(
            inner.applied_dock_config().app_anchors[0].matcher.exe_path,
            "code.exe"
        );
        assert_eq!(
            inner.applied_dock_config().app_anchors[0].mode,
            AppAnchorMode::Observe
        );

        // Apply #1 modifies a1 to MakeRoom + idea.exe and adds a2.
        let mut next = DockConfig {
            enabled: true,
            ..Default::default()
        };
        next.app_anchors
            .push(make_anchor("a1", "idea.exe", AppAnchorMode::MakeRoom));
        next.app_anchors
            .push(make_anchor("a2", "wt.exe", AppAnchorMode::Observe));
        let ep1 = inner.begin_dock_apply_epoch(&next);
        assert_eq!(ep1, 1);

        // BEFORE settlement: applied_dock_config and effective_runtime_dock_config STILL hold
        // committed a1 (code.exe, Observe) and NOT a2!
        let applied = inner.applied_dock_config();
        assert_eq!(applied.app_anchors.len(), 1);
        assert_eq!(applied.app_anchors[0].matcher.exe_path, "code.exe");
        assert_eq!(applied.app_anchors[0].mode, AppAnchorMode::Observe);
        assert_eq!(
            inner.effective_runtime_dock_config().app_anchors,
            applied.app_anchors
        );

        // matching_dock_config overlays current-epoch pending anchors without promoting them.
        let matching = inner.matching_dock_config();
        assert_eq!(matching.app_anchors.len(), 2);
        assert!(matching
            .app_anchors
            .iter()
            .any(|a| a.id == "a1" && a.matcher.exe_path == "idea.exe"));
        assert!(matching.app_anchors.iter().any(|a| a.id == "a2"));

        // Bind tx_id 10 to a1 and fail it -> committed a1 remains code.exe.
        inner
            .dock_runtime
            .update_pending_apply_anchor_tx_for_epoch("a1", ep1, 10);
        inner.dock_runtime.fail_pending_apply_anchor("a1", ep1, 10);
        assert_eq!(
            inner.applied_dock_config().app_anchors[0].matcher.exe_path,
            "code.exe"
        );

        // Apply #2 supersedes Apply #1 and removes a1, adding a2.
        let mut next2 = DockConfig {
            enabled: true,
            ..Default::default()
        };
        next2
            .app_anchors
            .push(make_anchor("a2", "wt.exe", AppAnchorMode::Observe));
        let ep2 = inner.begin_dock_apply_epoch(&next2);
        assert_eq!(ep2, 2);

        // Stale ep1 settlement is rejected.
        assert!(!inner.dock_runtime.settle_pending_apply_anchor("a2", ep1, 0));
        // Pending removal of a1 excludes a1 from matching_dock_config while retaining it in applied.
        assert!(inner
            .matching_dock_config()
            .app_anchors
            .iter()
            .all(|a| a.id != "a1"));
        assert!(inner
            .applied_dock_config()
            .app_anchors
            .iter()
            .any(|a| a.id == "a1"));

        // Verified settlement of ep2 promotes a2 and removes a1 atomically.
        assert!(inner.dock_runtime.settle_pending_apply_anchor("a2", ep2, 0));
        assert!(inner
            .dock_runtime
            .settle_pending_apply_anchor_removal("a1", ep2, 0));
        let final_applied = inner.applied_dock_config();
        assert_eq!(final_applied.app_anchors.len(), 1);
        assert_eq!(final_applied.app_anchors[0].id, "a2");
    }

    #[test]
    fn group_tx_dependency_waves_permitted_overlaps_and_cycle_rejection() {
        let p_a = GroupParticipantSpec {
            id: "a".into(),
            role: GroupParticipantRole::Companion {
                slot_id: "a".into(),
                allow_overlap: false,
            },
            hwnd: 101,
            identity_epoch: 1,
            pre_tx_rect: rect(0, 0, 500, 500),
            pre_tx_accepted_envelope: None,
            target_rect: rect(100, 0, 500, 500),
            expected_topmost: None,
            cross_monitor: false,
            on_primary_monitor: true,
        };
        let waves_self = build_dependency_waves(&[p_a]).expect("self overlap excluded");
        assert_eq!(waves_self, vec![vec![0]]);

        // Multi-wave: target shrinks out of right strip [700..1000], companion enters [700..1000].
        let target = GroupParticipantSpec {
            id: "anchor".into(),
            role: GroupParticipantRole::MakeRoomTarget {
                anchor_id: "anchor".into(),
            },
            hwnd: 201,
            identity_epoch: 1,
            pre_tx_rect: rect(0, 0, 1000, 800),
            pre_tx_accepted_envelope: Some(rect(0, 0, 1000, 800)),
            target_rect: rect(0, 0, 700, 800),
            expected_topmost: None,
            cross_monitor: false,
            on_primary_monitor: true,
        };
        let comp = GroupParticipantSpec {
            id: "comp".into(),
            role: GroupParticipantRole::Companion {
                slot_id: "comp".into(),
                allow_overlap: false,
            },
            hwnd: 202,
            identity_epoch: 1,
            pre_tx_rect: rect(1100, 0, 300, 800),
            pre_tx_accepted_envelope: None,
            target_rect: rect(700, 0, 300, 800),
            expected_topmost: None,
            cross_monitor: false,
            on_primary_monitor: true,
        };
        let waves = build_dependency_waves(&[target, comp]).expect("2-wave DAG");
        assert_eq!(waves, vec![vec![0], vec![1]]);

        // Impossible swap cycle: A currently at R1 moving to R2, B currently at R2 moving to R1.
        let swap_a = GroupParticipantSpec {
            id: "swap_a".into(),
            role: GroupParticipantRole::Companion {
                slot_id: "swap_a".into(),
                allow_overlap: false,
            },
            hwnd: 301,
            identity_epoch: 1,
            pre_tx_rect: rect(0, 0, 400, 400),
            pre_tx_accepted_envelope: None,
            target_rect: rect(400, 0, 400, 400),
            expected_topmost: None,
            cross_monitor: false,
            on_primary_monitor: true,
        };
        let swap_b = GroupParticipantSpec {
            id: "swap_b".into(),
            role: GroupParticipantRole::Companion {
                slot_id: "swap_b".into(),
                allow_overlap: false,
            },
            hwnd: 302,
            identity_epoch: 1,
            pre_tx_rect: rect(400, 0, 400, 400),
            pre_tx_accepted_envelope: None,
            target_rect: rect(0, 0, 400, 400),
            expected_topmost: None,
            cross_monitor: false,
            on_primary_monitor: true,
        };
        let mut rt = DockRuntime::new();
        let mut own = DockOwnershipRegistry::new();
        let err = ActiveGroupTransaction::start(
            &mut rt,
            &mut own,
            GroupTxKey {
                group_id: "g_cycle".into(),
                topology_gen: 1,
                layout_generation: 1,
                apply_epoch: 1,
            },
            vec![swap_a.clone(), swap_b.clone()],
            &[],
            &[],
            None,
            None,
            Instant::now(),
        )
        .expect_err("swap cycle must be rejected at pre-flight");
        assert!(matches!(err, GroupTxPlanError::CycleConflict { .. }));
        assert!(
            own.is_empty(),
            "zero ownership claims on pre-flight cycle rejection"
        );
        assert!(
            !rt.queue.has_any_pending(),
            "zero moves dispatched on cycle rejection"
        );

        // Same swap with allow_overlap: true on BOTH companions is permitted -> single Wave 0.
        let mut ov_a = swap_a;
        let mut ov_b = swap_b;
        ov_a.role = GroupParticipantRole::Companion {
            slot_id: "swap_a".into(),
            allow_overlap: true,
        };
        ov_b.role = GroupParticipantRole::Companion {
            slot_id: "swap_b".into(),
            allow_overlap: true,
        };
        let waves_ov = build_dependency_waves(&[ov_a, ov_b]).expect("permitted overlap");
        assert_eq!(waves_ov, vec![vec![0, 1]]);
    }

    #[test]
    fn bidirectional_screen_edge_and_relative_occupancy_blocks_before_dispatch() {
        let now = Instant::now();
        let raw = rect(0, 0, 1920, 1040);

        // Direction 1: Relative -> ScreenEdge blocked before claim/move.
        let mut rt = DockRuntime::new();
        let mut own = DockOwnershipRegistry::new();
        let screen_edge_occ = vec![OccupiedRegion {
            owner_id: "edge_left".into(),
            rect: rect(0, 0, 300, 1040),
            allow_overlap: false,
        }];
        let rel_p = GroupParticipantSpec {
            id: "rel_1".into(),
            role: GroupParticipantRole::Companion {
                slot_id: "rel_1".into(),
                allow_overlap: false,
            },
            hwnd: 401,
            identity_epoch: 1,
            pre_tx_rect: rect(500, 100, 300, 400),
            pre_tx_accepted_envelope: None,
            target_rect: rect(100, 100, 300, 400),
            expected_topmost: None,
            cross_monitor: false,
            on_primary_monitor: true,
        };
        let err = ActiveGroupTransaction::start(
            &mut rt,
            &mut own,
            GroupTxKey {
                group_id: "g1".into(),
                topology_gen: 1,
                layout_generation: 1,
                apply_epoch: 1,
            },
            vec![rel_p],
            &screen_edge_occ,
            &[],
            None,
            None,
            now,
        )
        .expect_err("relative overlapping screen edge must fail pre-flight");
        assert_eq!(
            err,
            GroupTxPlanError::OccupancyConflict {
                participant_id: "rel_1".into(),
                blocker_id: "edge_left".into(),
            }
        );
        assert!(own.is_empty());

        // Direction 2: ScreenEdge -> Relative blocked BEFORE bumping generation or dispatching.
        let mut slot_rt = ManagedSlotRuntime::new("edge_right", DockSide::Right, true);
        slot_rt.status = DockSlotStatus::Attached;
        slot_rt.attached_identity = Some(WindowIdentity {
            hwnd: 501,
            pid: 501,
            process_creation_time: 1,
            exe_path_normalized: "app.exe".into(),
            class_name: "Wnd".into(),
        });
        rt.slots.insert("edge_right".into(), slot_rt);
        rt.relative_occupied_rects.insert(
            "rel_right".into(),
            OccupiedRegion {
                owner_id: "rel_right".into(),
                rect: rect(1500, 100, 400, 600),
                allow_overlap: false,
            },
        );
        let reqs = vec![DockLayoutRequest {
            slot_id: "edge_right".into(),
            side: DockSide::Right,
            requested_px: 350,
            min_px: 200,
            max_px: 600,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        }];
        let gen_before = rt.layout_generation();
        let res = plan_and_dispatch_relayout(&mut rt, raw, &reqs, |_| rect(0, 0, 400, 400), now);
        assert_eq!(
            res,
            Err(DockReservationError::OverlappingDocks {
                first: rect(1570, 0, 350, 1040),
                second: rect(1500, 100, 400, 600),
            })
        );
        assert_eq!(rt.layout_generation(), gen_before);
        assert!(!rt.queue.has_any_pending());
    }

    #[test]
    fn group_tx_multi_wave_partial_failure_rolls_back_all_mutated_in_dependency_order() {
        let t0 = Instant::now();
        let mut rt = DockRuntime::new();
        let mut own = DockOwnershipRegistry::new();

        let target = GroupParticipantSpec {
            id: "anchor".into(),
            role: GroupParticipantRole::MakeRoomTarget {
                anchor_id: "anchor".into(),
            },
            hwnd: 601,
            identity_epoch: 1,
            pre_tx_rect: rect(0, 0, 1000, 800),
            pre_tx_accepted_envelope: Some(rect(0, 0, 1000, 800)),
            target_rect: rect(0, 0, 700, 800),
            expected_topmost: None,
            cross_monitor: false,
            on_primary_monitor: true,
        };
        let comp = GroupParticipantSpec {
            id: "comp".into(),
            role: GroupParticipantRole::Companion {
                slot_id: "comp".into(),
                allow_overlap: false,
            },
            hwnd: 602,
            identity_epoch: 1,
            pre_tx_rect: rect(1100, 0, 300, 800),
            pre_tx_accepted_envelope: None,
            target_rect: rect(700, 0, 300, 800),
            expected_topmost: None,
            cross_monitor: false,
            on_primary_monitor: true,
        };

        let (mut tx, w0_moves) = ActiveGroupTransaction::start(
            &mut rt,
            &mut own,
            GroupTxKey {
                group_id: "g_rb".into(),
                topology_gen: 1,
                layout_generation: 1,
                apply_epoch: 1,
            },
            vec![target, comp],
            &[],
            &[],
            Some(rect(0, 0, 1000, 800)),
            Some(rect(0, 0, 1000, 800)),
            t0,
        )
        .expect("start 2-wave tx");
        assert_eq!(w0_moves.len(), 1);
        assert_eq!(w0_moves[0].hwnd, 601);

        let _ = rt.queue.finish_active(
            601,
            w0_moves[0].tx_id,
            MoveCompletion::Settled,
            rect(0, 0, 700, 800),
            t0 + Duration::from_millis(50),
        );
        let step1 = tx.record_settled(
            &mut rt,
            &mut own,
            601,
            w0_moves[0].tx_id,
            t0 + Duration::from_millis(50),
        );
        let w1_tx_id = match step1 {
            GroupTxStepOutcome::DispatchedNextWave { wave_index, moves } => {
                assert_eq!(wave_index, 1);
                assert_eq!(moves.len(), 1);
                assert_eq!(moves[0].hwnd, 602);
                moves[0].tx_id
            }
            other => panic!("expected DispatchedNextWave, got {other:?}"),
        };

        let _ = rt.queue.finish_active(
            602,
            w1_tx_id,
            MoveCompletion::Settled,
            rect(650, 0, 350, 800),
            t0 + Duration::from_millis(120),
        );
        let mut observed = HashMap::new();
        observed.insert(601, rect(0, 0, 700, 800));
        observed.insert(602, rect(650, 0, 350, 800));
        let rb_step = tx.record_failed(
            &mut rt,
            &mut own,
            602,
            w1_tx_id,
            &HashSet::new(),
            &HashSet::new(),
            &observed,
            t0 + Duration::from_millis(120),
        );
        let rb0_tx = match rb_step {
            GroupTxStepOutcome::RollbackDispatched {
                rollback_wave_index,
                cycle_fallback,
                moves,
            } => {
                assert_eq!(rollback_wave_index, 0);
                assert!(!cycle_fallback);
                assert_eq!(moves.len(), 1);
                assert_eq!(moves[0].hwnd, 602);
                assert_eq!(moves[0].kind, MoveKind::RollbackRestore);
                assert_eq!(moves[0].desired_visible, rect(1100, 0, 300, 800));
                moves[0].tx_id
            }
            other => panic!("expected RollbackDispatched wave 0, got {other:?}"),
        };

        let _ = rt.queue.finish_active(
            602,
            rb0_tx,
            MoveCompletion::Settled,
            rect(1100, 0, 300, 800),
            t0 + Duration::from_millis(180),
        );
        let rb1_step = tx.record_settled(
            &mut rt,
            &mut own,
            602,
            rb0_tx,
            t0 + Duration::from_millis(180),
        );
        let rb1_tx = match rb1_step {
            GroupTxStepOutcome::RollbackDispatched {
                rollback_wave_index,
                moves,
                ..
            } => {
                assert_eq!(rollback_wave_index, 1);
                assert_eq!(moves.len(), 1);
                assert_eq!(moves[0].hwnd, 601);
                assert_eq!(moves[0].desired_visible, rect(0, 0, 1000, 800));
                moves[0].tx_id
            }
            other => panic!("expected RollbackDispatched wave 1, got {other:?}"),
        };

        let _ = rt.queue.finish_active(
            601,
            rb1_tx,
            MoveCompletion::Settled,
            rect(0, 0, 1000, 800),
            t0 + Duration::from_millis(240),
        );
        let done = tx.record_settled(
            &mut rt,
            &mut own,
            601,
            rb1_tx,
            t0 + Duration::from_millis(240),
        );
        assert!(matches!(done, GroupTxStepOutcome::RolledBack { .. }));
        assert_eq!(tx.phase, GroupTxPhase::RolledBack);
    }

    #[test]
    fn coupled_make_room_shared_border_resize_valid_and_invalid_rollback() {
        use crate::core::config::{
            DockOffset, EdgeAlignment, EdgeRelation, EdgeSpan, RelativeDestination,
        };
        use crate::core::dock::MonitorInfo;

        let env_rect = rect(0, 0, 1200, 800);
        let solve_env = RelativeSolveEnv {
            monitors: vec![MonitorInfo {
                display_name: "\\\\.\\DISPLAY1".into(),
                work_area: rect(0, 0, 1920, 1040),
                monitor_rect: rect(0, 0, 1920, 1080),
                is_primary: true,
            }],
            primary_effective_work_area: Some(rect(0, 0, 1920, 1040)),
            occupied_regions: Vec::new(),
        };
        let comps = vec![MakeRoomCompanionInput {
            slot_id: "side_a".into(),
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Inside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Start,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 200,
            min_height_px: 200,
        }];

        let (learned, sol) = plan_coupled_make_room_resize(
            "a1",
            env_rect,
            "side_a",
            rect(800, 0, 400, 800),
            MakeRoomSplitPrecedence::TopBottomFirst,
            480,
            320,
            &comps,
            &solve_env,
        )
        .expect("valid coupled resize");
        assert_eq!(learned, DockLength::Px(400));
        assert_eq!(sol.target_interior, rect(0, 0, 800, 800));
        assert_eq!(sol.companions[0].rect, rect(800, 0, 400, 800));

        let err = plan_coupled_make_room_resize(
            "a1",
            env_rect,
            "side_a",
            rect(400, 0, 800, 800),
            MakeRoomSplitPrecedence::TopBottomFirst,
            480,
            320,
            &comps,
            &solve_env,
        );
        assert!(err.is_err());
    }

    #[test]
    fn visibility_follow_token_lifecycle_cancelling_minimize_and_manual_override() {
        let t0 = Instant::now();
        let mut rt = DockRuntime::new();
        let visible_rect = rect(100, 100, 300, 400);
        let iconic_rect = rect(-32000, -32000, 160, 28);

        // 1. Already user-minimized companion -> Ignored, NO token minted!
        let ignored =
            plan_minimize_follow(&mut rt, "c1", "a1", 1, 701, 1, visible_rect, true, true, t0);
        assert_eq!(ignored, VisibilityFollowAction::Ignored);
        assert!(!rt.visibility_tokens.contains_key("c1"));

        // 2. Visible companion -> Minimizing minted and MinimizeFollow dispatched.
        let min_tx = match plan_minimize_follow(
            &mut rt,
            "c1",
            "a1",
            1,
            701,
            1,
            visible_rect,
            false,
            true,
            t0,
        ) {
            VisibilityFollowAction::DispatchMinimize(mv) => {
                assert_eq!(mv.kind, MoveKind::MinimizeFollow);
                mv.tx_id
            }
            other => panic!("expected DispatchMinimize, got {other:?}"),
        };

        // 3. Anchor returns BEFORE MinimizeFollow settles -> CancellingMinimize preserves provenance!
        let cancel_act = on_anchor_visible_return(
            &mut rt,
            "c1",
            2,
            701,
            1,
            visible_rect,
            visible_rect,
            false,
            None,
            t0 + Duration::from_millis(15),
        );
        assert_eq!(
            cancel_act,
            VisibilityFollowAction::StateUpdated(VisibilityFollowState::CancellingMinimize {
                cancelled_tx_id: min_tx
            })
        );

        // 4. Delayed OS SW_SHOWMINNOACTIVE lands (is_iconic == true) -> deterministically
        //    issues ONE compensating RestoreFollow (NOT misclassified as manual override)!
        let _ = rt.queue.finish_active(
            701,
            min_tx,
            MoveCompletion::Settled,
            iconic_rect,
            t0 + Duration::from_millis(40),
        );
        let restore_tx = match on_companion_visibility_winevent(
            &mut rt,
            "c1",
            701,
            1,
            ObservedWindowState::new(iconic_rect, false, true, false),
            visible_rect,
            None,
            t0 + Duration::from_millis(40),
        ) {
            VisibilityFollowAction::DispatchRestore(mv) => {
                assert_eq!(mv.kind, MoveKind::RestoreFollow);
                mv.tx_id
            }
            other => panic!("expected compensating DispatchRestore, got {other:?}"),
        };
        assert!(!rt.manual_visibility_overrides.contains_key("c1"));

        // 5. Compensating restore settles -> token cleared.
        let cleared = on_visibility_move_settled(
            &mut rt,
            "c1",
            701,
            1,
            restore_tx,
            ObservedWindowState::new(visible_rect, false, false, false),
            visible_rect,
            None,
            t0 + Duration::from_millis(80),
        );
        assert_eq!(cleared, VisibilityFollowAction::Cleared);
        assert!(!rt.visibility_tokens.contains_key("c1"));

        // 6. Settled MinimizedByZoneFlow + user manual restore -> clears token & records override.
        let _ = rt.queue.finish_active(
            701,
            restore_tx,
            MoveCompletion::Settled,
            visible_rect,
            t0 + Duration::from_millis(80),
        );
        let min_tx2 = match plan_minimize_follow(
            &mut rt,
            "c1",
            "a1",
            3,
            701,
            1,
            visible_rect,
            false,
            true,
            t0 + Duration::from_millis(100),
        ) {
            VisibilityFollowAction::DispatchMinimize(mv) => mv.tx_id,
            other => panic!("expected DispatchMinimize, got {other:?}"),
        };
        let _ = rt.queue.finish_active(
            701,
            min_tx2,
            MoveCompletion::Settled,
            iconic_rect,
            t0 + Duration::from_millis(130),
        );
        assert_eq!(
            on_visibility_move_settled(
                &mut rt,
                "c1",
                701,
                1,
                min_tx2,
                ObservedWindowState::new(iconic_rect, false, true, false),
                visible_rect,
                None,
                t0 + Duration::from_millis(130),
            ),
            VisibilityFollowAction::StateUpdated(VisibilityFollowState::MinimizedByZoneFlow)
        );
        assert_eq!(collect_zoneflow_minimized_tokens(&rt).len(), 1);

        assert_eq!(
            on_companion_visibility_winevent(
                &mut rt,
                "c1",
                701,
                1,
                ObservedWindowState::new(visible_rect, false, false, false),
                visible_rect,
                None,
                t0 + Duration::from_millis(200),
            ),
            VisibilityFollowAction::Cleared
        );
        assert_eq!(rt.manual_visibility_overrides.get("c1"), Some(&3));
    }

    #[test]
    fn independent_suspend_lock_topology_and_suspended_pending_verify_recovery() {
        let t0 = Instant::now();
        let mut rt = DockRuntime::new();
        let mut own = DockOwnershipRegistry::new();
        let _ = own.claim_tentative_owner(801, DockOwnerKey::Slot("s1".into()));

        let r1 = rect(0, 0, 400, 800);
        let r2 = rect(100, 0, 400, 800);
        let mv = PendingMove::new(1, 801, r1, r2, r2, t0, 3);
        assert!(rt.queue.enqueue(mv).is_some());

        // Enter suspend + session lock.
        rt.on_power_suspend();
        rt.on_session_lock();
        assert!(rt.is_dispatch_paused());

        // Deadline elapses while suspended/locked -> SuspendedPendingVerify (NOT TimedOut, ownership kept).
        let t_expired = t0 + Duration::from_secs(2);
        let suspended = rt.suspend_expired_moves_during_pause(t_expired);
        assert_eq!(suspended, vec![(801, 1)]);
        assert!(rt.queue.is_suspended_pending_verify(801));
        assert!(own.is_dock_protected(801));

        // Automatic wake clears system_suspended ONLY — session_locked remains true!
        rt.on_power_resume_automatic(t_expired);
        assert!(!rt.system_suspended);
        assert!(rt.session_locked);
        assert!(rt.is_dispatch_paused());
        assert_eq!(rt.next_verify_at(), None, "zero idle wakeups while locked");
        assert_eq!(
            rt.poll_topology_settle(t_expired + Duration::from_millis(500)),
            None,
            "topology settle must not fire while session is locked"
        );

        // Session unlock arms 300ms one-shot debounce.
        let t_unlock = t_expired + Duration::from_secs(1);
        rt.on_session_unlock(t_unlock);
        assert!(!rt.session_locked);
        assert!(rt.is_dispatch_paused());
        assert_eq!(
            rt.next_verify_at(),
            Some(t_unlock + Duration::from_millis(DEFAULT_TOPOLOGY_DEBOUNCE_MS))
        );

        // After 300 ms debounce fires ONCE and disarms completely (zero idle wakeups!).
        let t_settle = t_unlock + Duration::from_millis(DEFAULT_TOPOLOGY_DEBOUNCE_MS);
        assert_eq!(rt.poll_topology_settle(t_settle), Some(1));
        assert!(!rt.is_dispatch_paused());
        assert_eq!(rt.next_verify_at(), None);

        // Reconcile suspended move on resume: ConfirmedSame + not yet settled -> ExtendedObservation
        // (does NOT redispatch over unresolved async move).
        let act = reconcile_suspended_move_after_resume(
            &mut rt.queue,
            &mut own,
            801,
            1,
            IdentityCheckOutcome::ConfirmedSame,
            Some(ObservedWindowState::rect_only(r1)),
            t_settle,
        );
        assert_eq!(
            act,
            SuspendedReconcileAction::ExtendedObservation {
                hwnd: 801,
                tx_id: 1
            }
        );
        assert!(own.is_dock_protected(801));

        // WTS registration failure degrades cleanly without locking out docking.
        rt.on_wts_registration_failed();
        assert!(rt.wts_session_notification_degraded);
        assert!(!rt.session_locked);
    }

    #[test]
    fn rollback_uses_observed_origin_reverts_occupancy_and_releases_tentative_claims() {
        let mut rt = DockRuntime::new();
        let mut own = DockOwnershipRegistry::new();
        let now = Instant::now();

        // Pre-existing committed owner for target hwnd 901; companion hwnd 902 is newly claimed.
        own.claim_tentative_owner(901, DockOwnerKey::AnchorGroup("ide".into()))
            .unwrap();
        own.commit_owner(&DockOwnerKey::AnchorGroup("ide".into()));

        let pre_target = rect(0, 0, 1200, 900);
        let new_target = rect(300, 0, 900, 900);
        let pre_comp = rect(1300, 0, 300, 900);
        let new_comp = rect(0, 0, 300, 900);

        let participants = vec![
            GroupParticipantSpec {
                id: "ide".into(),
                role: GroupParticipantRole::MakeRoomTarget {
                    anchor_id: "ide".into(),
                },
                hwnd: 901,
                identity_epoch: 1,
                pre_tx_rect: pre_target,
                pre_tx_accepted_envelope: Some(pre_target),
                target_rect: new_target,
                expected_topmost: None,
                cross_monitor: false,
                on_primary_monitor: true,
            },
            GroupParticipantSpec {
                id: "comp_left".into(),
                role: GroupParticipantRole::Companion {
                    slot_id: "comp_left".into(),
                    allow_overlap: false,
                },
                hwnd: 902,
                identity_epoch: 1,
                pre_tx_rect: pre_comp,
                pre_tx_accepted_envelope: None,
                target_rect: new_comp,
                expected_topmost: Some(true),
                cross_monitor: false,
                on_primary_monitor: true,
            },
        ];

        let (mut tx, w0) = ActiveGroupTransaction::start(
            &mut rt,
            &mut own,
            GroupTxKey {
                group_id: "ide".into(),
                topology_gen: 1,
                layout_generation: 1,
                apply_epoch: 1,
            },
            participants,
            &[],
            &[],
            Some(pre_target),
            Some(pre_target),
            now,
        )
        .unwrap();

        // Wave 0: target vacates and settles.
        assert_eq!(w0.len(), 1);
        assert_eq!(w0[0].hwnd, 901);
        let _ = rt
            .queue
            .finish_active(901, w0[0].tx_id, MoveCompletion::Settled, new_target, now);
        let step = tx.record_settled(&mut rt, &mut own, 901, w0[0].tx_id, now);
        let GroupTxStepOutcome::DispatchedNextWave { moves: w1, .. } = step else {
            panic!("expected Wave 1 dispatch, got {step:?}");
        };
        assert_eq!(w1.len(), 1);
        assert_eq!(w1[0].hwnd, 902);
        assert!(rt.relative_occupied_rects.contains_key("comp_left"));
        assert!(own.is_dock_protected(902));

        // Wave 1: companion fails at an intermediate observed rect.
        let _ = rt.queue.finish_active(
            902,
            w1[0].tx_id,
            MoveCompletion::Settled,
            rect(50, 0, 300, 900),
            now,
        );
        let mut observed = HashMap::new();
        observed.insert(901, new_target);
        observed.insert(902, rect(50, 0, 300, 900));
        let rb = tx.record_failed(
            &mut rt,
            &mut own,
            902,
            w1[0].tx_id,
            &HashSet::new(),
            &HashSet::new(),
            &observed,
            now,
        );
        let GroupTxStepOutcome::RollbackDispatched { moves: rb0, .. } = rb else {
            panic!("expected RollbackDispatched, got {rb:?}");
        };
        // Rollback move's origin_visible must be the observed rect, not pre_tx_rect!
        assert_eq!(rb0.len(), 1);
        assert_eq!(rb0[0].hwnd, 902);
        assert_eq!(
            rb0[0].phase,
            crate::core::dock::MoveAttemptPhase::PendingApply {
                origin_visible: rect(50, 0, 300, 900)
            }
        );

        // Complete rollback waves 0 and 1.
        let _ = rt
            .queue
            .finish_active(902, rb0[0].tx_id, MoveCompletion::Settled, pre_comp, now);
        let rb1_step = tx.record_settled(&mut rt, &mut own, 902, rb0[0].tx_id, now);
        let GroupTxStepOutcome::RollbackDispatched { moves: rb1, .. } = rb1_step else {
            panic!("expected second rollback wave, got {rb1_step:?}");
        };
        assert_eq!(rb1[0].hwnd, 901);
        assert_eq!(
            rb1[0].phase,
            crate::core::dock::MoveAttemptPhase::PendingApply {
                origin_visible: new_target
            }
        );
        let _ = rt
            .queue
            .finish_active(901, rb1[0].tx_id, MoveCompletion::Settled, pre_target, now);
        let done = tx.record_settled(&mut rt, &mut own, 901, rb1[0].tx_id, now);
        assert!(matches!(done, GroupTxStepOutcome::RolledBack { .. }));
        assert_eq!(tx.phase, GroupTxPhase::RolledBack);

        // Phantom relative_occupied_rects must be reverted cleanly.
        assert!(!rt.relative_occupied_rects.contains_key("ide"));
        assert!(!rt.relative_occupied_rects.contains_key("comp_left"));
        // Newly acquired tentative claim (902) must be released; pre-existing committed owner (901) retained.
        assert!(!own.is_dock_protected(902));
        assert!(own.is_dock_protected(901));
    }

    #[test]
    fn rollback_move_failure_drains_remaining_waves_without_wedging() {
        let mut rt = DockRuntime::new();
        let mut own = DockOwnershipRegistry::new();
        let now = Instant::now();

        let pre_target = rect(0, 0, 1200, 900);
        let new_target = rect(300, 0, 900, 900);
        let pre_comp = rect(1300, 0, 300, 900);
        let new_comp = rect(0, 0, 300, 900);

        let (mut tx, w0) = ActiveGroupTransaction::start(
            &mut rt,
            &mut own,
            GroupTxKey {
                group_id: "ide".into(),
                topology_gen: 1,
                layout_generation: 1,
                apply_epoch: 1,
            },
            vec![
                GroupParticipantSpec {
                    id: "ide".into(),
                    role: GroupParticipantRole::MakeRoomTarget {
                        anchor_id: "ide".into(),
                    },
                    hwnd: 911,
                    identity_epoch: 1,
                    pre_tx_rect: pre_target,
                    pre_tx_accepted_envelope: Some(pre_target),
                    target_rect: new_target,
                    expected_topmost: None,
                    cross_monitor: false,
                    on_primary_monitor: true,
                },
                GroupParticipantSpec {
                    id: "comp_left".into(),
                    role: GroupParticipantRole::Companion {
                        slot_id: "comp_left".into(),
                        allow_overlap: false,
                    },
                    hwnd: 912,
                    identity_epoch: 1,
                    pre_tx_rect: pre_comp,
                    pre_tx_accepted_envelope: None,
                    target_rect: new_comp,
                    expected_topmost: None,
                    cross_monitor: false,
                    on_primary_monitor: true,
                },
            ],
            &[],
            &[],
            None,
            None,
            now,
        )
        .unwrap();

        let _ = rt
            .queue
            .finish_active(911, w0[0].tx_id, MoveCompletion::Settled, new_target, now);
        let GroupTxStepOutcome::DispatchedNextWave { moves: w1, .. } =
            tx.record_settled(&mut rt, &mut own, 911, w0[0].tx_id, now)
        else {
            panic!("expected Wave 1");
        };
        let _ = rt.queue.finish_active(
            912,
            w1[0].tx_id,
            MoveCompletion::Settled,
            rect(20, 0, 300, 900),
            now,
        );

        let mut observed = HashMap::new();
        observed.insert(911, new_target);
        observed.insert(912, rect(20, 0, 300, 900));
        let GroupTxStepOutcome::RollbackDispatched { moves: rb0, .. } = tx.record_failed(
            &mut rt,
            &mut own,
            912,
            w1[0].tx_id,
            &HashSet::new(),
            &HashSet::new(),
            &observed,
            now,
        ) else {
            panic!("expected Rollback Wave 0");
        };

        // Rollback Wave 0 (912) ITSELF fails and is quarantined: must NOT wedge!
        let _ = rt.queue.finish_active(
            912,
            rb0[0].tx_id,
            MoveCompletion::Settled,
            rect(20, 0, 300, 900),
            now,
        );
        let mut quarantined = HashSet::new();
        quarantined.insert(912);
        let rb1_step = tx.record_failed(
            &mut rt,
            &mut own,
            912,
            rb0[0].tx_id,
            &HashSet::new(),
            &quarantined,
            &observed,
            now,
        );
        let GroupTxStepOutcome::RollbackDispatched { moves: rb1, .. } = rb1_step else {
            panic!("expected Rollback Wave 1 to still dispatch, got {rb1_step:?}");
        };
        assert_eq!(rb1[0].hwnd, 911);
        let _ = rt
            .queue
            .finish_active(911, rb1[0].tx_id, MoveCompletion::Settled, pre_target, now);
        let done = tx.record_settled(&mut rt, &mut own, 911, rb1[0].tx_id, now);
        assert!(matches!(done, GroupTxStepOutcome::RolledBack { .. }));
        assert_eq!(tx.phase, GroupTxPhase::Failed);
        // Quarantined 912 remains protected; non-quarantined newly-claimed 911 is released.
        assert!(own.is_dock_protected(912));
        assert!(!own.is_dock_protected(911));
        assert!(rt.relative_occupied_rects.is_empty());
    }
}
