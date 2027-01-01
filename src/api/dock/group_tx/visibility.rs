//! Identity- & transaction-scoped visibility-follow tokens (`hide_with_target`).

use crate::api::dock::DockRuntime;
use crate::core::dock::{MoveKind, ObservedWindowState, PendingMove};
use crate::core::engine_core::Rect;
use std::time::Instant;

/// Lifecycle state of a ZoneFlow-induced companion minimize/restore token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisibilityFollowState {
    Minimizing,
    CancellingMinimize { cancelled_tx_id: u64 },
    MinimizedByZoneFlow,
    Restoring,
    CancellingRestore { cancelled_tx_id: u64 },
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
    if runtime.queue.is_quarantined(hwnd) {
        return VisibilityFollowAction::Ignored;
    }
    if runtime
        .manual_visibility_overrides
        .get(slot_id)
        .is_some_and(|&gen| gen == anchor_visibility_gen)
    {
        return VisibilityFollowAction::Ignored;
    }
    // Idempotency & rapid reversal: never overwrite an active visibility transaction token for
    // the same `(hwnd, identity_epoch)`. Check active tokens BEFORE `observed_is_iconic` so a
    // hide arriving while `RestoreFollow` is still in flight (when the companion may still be
    // iconic or just finished restoring) transitions to `CancellingRestore` deterministically.
    if let Some(existing) = runtime.visibility_tokens.get(slot_id).cloned() {
        if existing.hwnd == hwnd && existing.identity_epoch == identity_epoch {
            return match existing.state {
                VisibilityFollowState::Minimizing
                | VisibilityFollowState::MinimizedByZoneFlow
                | VisibilityFollowState::CancellingRestore { .. } => {
                    VisibilityFollowAction::Ignored
                }
                VisibilityFollowState::CancellingMinimize { cancelled_tx_id } => {
                    if let Some(tok) = runtime.visibility_tokens.get_mut(slot_id) {
                        tok.anchor_visibility_gen = anchor_visibility_gen;
                        tok.follow_tx_id = cancelled_tx_id;
                        tok.state = VisibilityFollowState::Minimizing;
                    }
                    VisibilityFollowAction::StateUpdated(VisibilityFollowState::Minimizing)
                }
                VisibilityFollowState::Restoring => {
                    let cancelled = VisibilityFollowState::CancellingRestore {
                        cancelled_tx_id: existing.follow_tx_id,
                    };
                    if let Some(tok) = runtime.visibility_tokens.get_mut(slot_id) {
                        tok.anchor_visibility_gen = anchor_visibility_gen;
                        tok.state = cancelled;
                    }
                    VisibilityFollowAction::StateUpdated(cancelled)
                }
            };
        }
    }
    if observed_is_iconic || !observed_is_visible {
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
        VisibilityFollowState::CancellingRestore { cancelled_tx_id } => {
            if let Some(tok) = runtime.visibility_tokens.get_mut(slot_id) {
                tok.anchor_visibility_gen = new_anchor_visibility_gen;
                tok.follow_tx_id = cancelled_tx_id;
                tok.state = VisibilityFollowState::Restoring;
            }
            VisibilityFollowAction::StateUpdated(VisibilityFollowState::Restoring)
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
        VisibilityFollowState::CancellingRestore { cancelled_tx_id } => {
            if cancelled_tx_id != tx_id {
                return VisibilityFollowAction::Ignored;
            }
            if !observed.is_iconic {
                // Delayed OS restore landed after anchor hid again: issue ONE bounded
                // compensating `MinimizeFollow` through `PendingMoveQueue`.
                let min_tx_id = runtime.next_tx_id();
                let mv = PendingMove::new(
                    min_tx_id,
                    hwnd,
                    observed.visible,
                    observed.visible,
                    observed.visible,
                    now,
                    crate::core::dock::DEFAULT_MOVE_MAX_ATTEMPTS,
                )
                .with_kind(MoveKind::MinimizeFollow)
                .with_expected_state(None, Some(true), None)
                .with_identity_epoch(identity_epoch);
                if let Some(tok) = runtime.visibility_tokens.get_mut(slot_id) {
                    tok.follow_tx_id = min_tx_id;
                    tok.state = VisibilityFollowState::Minimizing;
                }
                if let Some(dispatched) = runtime.queue.enqueue(mv) {
                    VisibilityFollowAction::DispatchMinimize(dispatched.clone())
                } else {
                    VisibilityFollowAction::StateUpdated(VisibilityFollowState::Minimizing)
                }
            } else {
                if let Some(tok) = runtime.visibility_tokens.get_mut(slot_id) {
                    tok.state = VisibilityFollowState::MinimizedByZoneFlow;
                }
                VisibilityFollowAction::StateUpdated(VisibilityFollowState::MinimizedByZoneFlow)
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
    anchor_id: Option<&str>,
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
            VisibilityFollowState::CancellingRestore { cancelled_tx_id } => {
                // Programmatic restore landed after anchor hid again: compensate once!
                if !observed.is_iconic {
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
        let resolved_anchor_id = anchor_id.or_else(|| {
            runtime
                .applied_dock_slots
                .get(slot_id)
                .and_then(|slot| match &slot.placement {
                    crate::core::config::DockPlacement::Relative {
                        anchor: crate::core::config::DockAnchorRef::App { anchor_id },
                        ..
                    } => Some(anchor_id.as_str()),
                    _ => None,
                })
        });
        let gen = resolved_anchor_id
            .and_then(|aid| runtime.anchor_visibility_gens.get(aid).copied())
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
/// ONLY verified ZoneFlow-induced minimization (`MinimizedByZoneFlow` / `CancellingMinimize`),
/// never user-minimized windows.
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
