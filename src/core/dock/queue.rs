//! Non-blocking async move verification, quarantine serialization, and per-HWND queue (Layer 1).

use super::geometry::rect_within_tolerance;
use crate::core::engine_core::{mover_delta, Rect};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Default maximum corrective async placement attempts before clamping.
pub const DEFAULT_MOVE_MAX_ATTEMPTS: u8 = 3;
/// Default wall-clock deadline (ms) for an async placement or restoration transaction.
pub const DEFAULT_MOVE_DEADLINE_MS: u64 = 600;
/// Default settle interval (ms) between non-blocking DWM frame read-backs.
pub const DEFAULT_VERIFY_INTERVAL_MS: u64 = 30;
/// Conservative extended initial settle interval (ms) when a move crosses monitors
/// (`origin_monitor != target_monitor`) so Per-Monitor-DPI-aware apps finish
/// processing `WM_DPICHANGED` and asymmetric DWM borders without premature clamping.
/// Strictly bounded within `DEFAULT_MOVE_DEADLINE_MS` (`600 ms`) and `DEFAULT_MOVE_MAX_ATTEMPTS` (`3`).
pub const CROSS_MONITOR_INITIAL_VERIFY_INTERVAL_MS: u64 = 60;

/// Lifecycle / transaction phase for one dock slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DockTransactionPhase {
    Detached,
    Attaching { tx_id: u64, deadline: Instant },
    Active,
    Detaching { tx_id: u64, deadline: Instant },
    Minimized,
    WaitingForApp,
    WaitingForTarget,
}

impl DockTransactionPhase {
    /// Only committed `Active` slots may contribute to `effective_work_area()`.
    pub fn reserves_work_area(&self) -> bool {
        matches!(self, Self::Active)
    }

    /// Whether an async transaction is currently in flight.
    pub fn in_flight_tx(&self) -> Option<u64> {
        match self {
            Self::Attaching { tx_id, .. } | Self::Detaching { tx_id, .. } => Some(*tx_id),
            _ => None,
        }
    }
}

/// Outcome of evaluating one non-blocking verification tick for a [`PendingMove`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingMoveOutcome {
    /// Transaction was superseded by a newer `tx_id`; discard.
    Stale,
    /// Settle interval has not elapsed yet, or awaiting second stability confirmation.
    Wait,
    /// Visible frame matched `desired_visible` within ±1 px on two consecutive reads.
    Verified,
    /// Visible frame drifted; caller should issue one corrective async move to `next_outer`.
    Retry { next_outer: Rect },
    /// Exhausted `max_attempts`; app likely enforces a minimum/fixed size constraint.
    ClampedByApp { landed: Rect },
    /// Wall-clock deadline elapsed before convergence.
    TimedOut { landed: Rect },
}

/// Whether the current async placement attempt is still waiting for the target
/// thread to process the posted Win32 move or has already observed a new frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveAttemptPhase {
    /// Posted `SWP_ASYNCWINDOWPOS` from `origin_visible`; target window has not
    /// yet visibly moved away from `origin_visible`. Retries are forbidden here
    /// so slow/busy threads are never flooded or misclassified as clamped.
    PendingApply { origin_visible: Rect },
    /// Target window moved away from `origin_visible`; waiting for a second
    /// consecutive identical read at `last_landed` to confirm settlement.
    Settling { last_landed: Rect },
}

/// Full observed runtime state of a window read back during async move
/// verification (DWM visible frame + show state + z-order topmost flag).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObservedWindowState {
    pub visible: Rect,
    pub is_zoomed: bool,
    pub is_iconic: bool,
    pub is_topmost: bool,
    pub is_visible: bool,
}

impl ObservedWindowState {
    pub const fn new(visible: Rect, is_zoomed: bool, is_iconic: bool, is_topmost: bool) -> Self {
        Self {
            visible,
            is_zoomed,
            is_iconic,
            is_topmost,
            is_visible: true,
        }
    }

    pub const fn with_visibility(mut self, is_visible: bool) -> Self {
        self.is_visible = is_visible;
        self
    }

    /// True when the window is either minimized (`IsIconic`) or hidden to tray
    /// (`!IsWindowVisible`).
    pub const fn is_effectively_hidden(&self) -> bool {
        self.is_iconic || !self.is_visible
    }

    /// Convenience constructor for geometry-only checks where no show-state
    /// or topmost transition was requested.
    pub const fn rect_only(visible: Rect) -> Self {
        Self {
            visible,
            is_zoomed: false,
            is_iconic: false,
            is_topmost: false,
            is_visible: true,
        }
    }
}

/// Semantic purpose of a queued/active dock transaction so the worker executes
/// the matching Win32 primitive (`place_window_once` vs `restore_window_state_async`)
/// and performs ownership/state cleanup only when restoration settles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MoveKind {
    #[default]
    AttachOrRelayout,
    DetachRestore,
    RollbackRestore,
    /// Compensating rollback for a Stage 2 relative / MakeRoom group transaction:
    /// restores the participant to its verified pre-transaction rectangle (`desired_visible`)
    /// rather than its original pre-dock floating state.
    GroupRollback,
    /// Visibility-only minimize follow (`ShowWindowAsync(SW_SHOWMINNOACTIVE)`):
    /// verifies `observed.is_iconic == true` and skips `rect_within_tolerance`
    /// (minimized windows report iconic sentinel coordinates `-32000, -32000`).
    MinimizeFollow,
    /// Restore follow (`ShowWindowAsync(SW_SHOWNOACTIVATE)` + verified geometry
    /// reconciliation to `desired_visible` with `observed.is_iconic == false`).
    RestoreFollow,
    /// Topmost-only removal (`SetWindowPos(HWND_NOTOPMOST)`): verifies
    /// `observed.is_topmost == false` via `expected_topmost` and skips geometry
    /// verification so floating or maximized windows are never repositioned.
    ClearTopmost,
}

impl MoveKind {
    pub const fn is_restore(self) -> bool {
        matches!(self, Self::DetachRestore | Self::RollbackRestore)
    }

    pub const fn is_group_rollback(self) -> bool {
        matches!(self, Self::GroupRollback)
    }

    pub const fn is_visibility_only(self) -> bool {
        matches!(self, Self::MinimizeFollow)
    }

    pub const fn is_visibility_follow(self) -> bool {
        matches!(self, Self::MinimizeFollow | Self::RestoreFollow)
    }
}

/// Shared predicate for moves verified solely on visibility/iconic state rather
/// than frame geometry (`MinimizeFollow`, and shutdown `RestoreFollow` with a
/// zero-sized `desired_visible` sentinel).
pub(crate) const fn is_visibility_only_verify(kind: MoveKind, desired_visible: Rect) -> bool {
    kind.is_visibility_only()
        || (matches!(kind, MoveKind::RestoreFollow)
            && desired_visible.w == 0
            && desired_visible.h == 0)
}

const fn visibility_only_state_ok(kind: MoveKind, observed: ObservedWindowState) -> bool {
    if matches!(kind, MoveKind::MinimizeFollow) {
        observed.is_iconic
    } else {
        !observed.is_iconic && observed.is_visible
    }
}

/// Pure non-blocking verification state for one asynchronous window placement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingMove {
    pub tx_id: u64,
    pub hwnd: isize,
    pub desired_visible: Rect,
    pub last_outer: Rect,
    pub attempt: u8,
    pub max_attempts: u8,
    pub next_verify_at: Instant,
    pub deadline: Instant,
    pub stable_hits: u8,
    pub expected_zoomed: Option<bool>,
    pub expected_iconic: Option<bool>,
    pub expected_topmost: Option<bool>,
    /// Coordinated layout generation this move belongs to (`0` for single-slot/restore).
    pub layout_generation: u64,
    /// Monotonic identity epoch tying this move to a specific captured `WindowIdentity`
    /// so destroyed-identity cleanup never wipes a newer attachment on a recycled HWND.
    pub identity_epoch: u64,
    /// Monotonic explicit-Apply epoch this move belongs to (`0` for non-Apply moves).
    /// Carried forward across automatic relayouts so pending Apply snapshots survive
    /// `layout_generation` bumps while older transactions never promote newer configs.
    pub apply_epoch: u64,
    pub kind: MoveKind,
    /// True when the move crosses monitors (`origin_monitor != target_monitor`),
    /// arming the conservative 60 ms initial settle beat.
    pub cross_monitor: bool,
    /// True once a `SuspendedPendingVerify` move has already been granted its
    /// single bounded post-resume observation window (prevents infinite re-extension).
    pub post_resume_extended: bool,
    /// True when a move promoted out of `queued` on resume hit transient `QueryFailure`
    /// during identity verification and has not yet been dispatched to Win32.
    /// `step_verifications` retries identity verification on `next_verify_at` until `Match`
    /// (rebases & dispatches), `ConfirmedGoneOrReplaced` (cleans up), or `deadline` (cancels).
    pub awaiting_dispatch: bool,
    pub phase: MoveAttemptPhase,
}

impl PendingMove {
    pub fn new(
        tx_id: u64,
        hwnd: isize,
        origin_visible: Rect,
        desired_visible: Rect,
        initial_outer: Rect,
        now: Instant,
        max_attempts: u8,
    ) -> Self {
        Self {
            tx_id,
            hwnd,
            desired_visible,
            last_outer: initial_outer,
            attempt: 1,
            max_attempts: max_attempts.max(1),
            next_verify_at: now + Duration::from_millis(DEFAULT_VERIFY_INTERVAL_MS),
            deadline: now + Duration::from_millis(DEFAULT_MOVE_DEADLINE_MS),
            stable_hits: 0,
            expected_zoomed: None,
            expected_iconic: None,
            expected_topmost: None,
            layout_generation: 0,
            identity_epoch: 0,
            apply_epoch: 0,
            kind: MoveKind::AttachOrRelayout,
            cross_monitor: false,
            post_resume_extended: false,
            awaiting_dispatch: false,
            phase: MoveAttemptPhase::PendingApply { origin_visible },
        }
    }

    /// Attach expected post-mutation show-state and/or topmost invariants that
    /// must be observed before verification can report completion.
    pub fn with_expected_state(
        mut self,
        expected_zoomed: Option<bool>,
        expected_iconic: Option<bool>,
        expected_topmost: Option<bool>,
    ) -> Self {
        self.expected_zoomed = expected_zoomed;
        self.expected_iconic = expected_iconic;
        self.expected_topmost = expected_topmost;
        self
    }

    pub fn with_layout_generation(mut self, layout_generation: u64) -> Self {
        self.layout_generation = layout_generation;
        self
    }

    pub fn with_identity_epoch(mut self, identity_epoch: u64) -> Self {
        self.identity_epoch = identity_epoch;
        self
    }

    pub fn with_kind(mut self, kind: MoveKind) -> Self {
        self.kind = kind;
        self
    }

    pub fn with_apply_epoch(mut self, apply_epoch: u64) -> Self {
        self.apply_epoch = apply_epoch;
        self
    }

    /// Mark whether this move crosses monitors (`origin_monitor != target_monitor`).
    /// When true, extends the initial settle beat from `30 ms` to `60 ms` while
    /// preserving the hard `600 ms` deadline and `3`-attempt ceiling.
    pub fn with_cross_monitor(mut self, cross_monitor: bool, now: Instant) -> Self {
        self.cross_monitor = cross_monitor;
        if cross_monitor {
            self.next_verify_at =
                now + Duration::from_millis(CROSS_MONITOR_INITIAL_VERIFY_INTERVAL_MS);
        }
        self
    }

    /// Whether `observed` satisfies all expected show-state and topmost invariants.
    pub fn observed_state_matches(&self, observed: ObservedWindowState) -> bool {
        self.expected_zoomed
            .is_none_or(|expected| observed.is_zoomed == expected)
            && self
                .expected_iconic
                .is_none_or(|expected| observed.is_iconic == expected)
            && self
                .expected_topmost
                .is_none_or(|expected| observed.is_topmost == expected)
    }

    /// Rebase a queued move right before dispatching it as the new active move.
    pub fn rebase_for_dispatch(&mut self, origin_visible: Rect, now: Instant) {
        self.attempt = 1;
        self.stable_hits = 0;
        let initial_ms = if self.cross_monitor {
            CROSS_MONITOR_INITIAL_VERIFY_INTERVAL_MS
        } else {
            DEFAULT_VERIFY_INTERVAL_MS
        };
        self.next_verify_at = now + Duration::from_millis(initial_ms);
        self.deadline = now + Duration::from_millis(DEFAULT_MOVE_DEADLINE_MS);
        self.phase = MoveAttemptPhase::PendingApply { origin_visible };
    }

    /// Whether the currently dispatched async request has not yet been observed
    /// to move the window away from its pre-attempt visible frame.
    pub fn is_pending_apply(&self) -> bool {
        matches!(self.phase, MoveAttemptPhase::PendingApply { .. })
    }

    /// Evaluate a non-blocking window-state read-back at `now`.
    pub fn evaluate_verify(
        &mut self,
        current_tx_id: u64,
        now: Instant,
        observed: ObservedWindowState,
        verify_interval: Duration,
    ) -> PendingMoveOutcome {
        if current_tx_id != self.tx_id {
            return PendingMoveOutcome::Stale;
        }
        if now >= self.deadline {
            return PendingMoveOutcome::TimedOut {
                landed: observed.visible,
            };
        }
        if now < self.next_verify_at {
            return PendingMoveOutcome::Wait;
        }
        if self.kind == MoveKind::ClearTopmost {
            // Topmost-only verification: settle after 2 stable `is_topmost == false`
            // reads without enforcing geometry; retry `HWND_NOTOPMOST` up to `max_attempts`
            // if topmost is still set (including after a deferred `QueryFailure` enqueue).
            if self.observed_state_matches(observed) {
                self.stable_hits = self.stable_hits.saturating_add(1);
                if self.stable_hits >= 2 {
                    return PendingMoveOutcome::Verified;
                }
                self.next_verify_at = now + verify_interval;
                return PendingMoveOutcome::Wait;
            }
            self.stable_hits = 0;
            if self.attempt < self.max_attempts {
                self.attempt = self.attempt.saturating_add(1);
                self.next_verify_at = now + verify_interval;
                return PendingMoveOutcome::Retry {
                    next_outer: self.last_outer,
                };
            }
            self.next_verify_at = now + verify_interval;
            return PendingMoveOutcome::Wait;
        }
        if !self.observed_state_matches(observed) {
            self.stable_hits = 0;
            if self.kind == MoveKind::GroupRollback && self.attempt < self.max_attempts {
                self.attempt = self.attempt.saturating_add(1);
                self.next_verify_at = now + verify_interval;
                return PendingMoveOutcome::Retry {
                    next_outer: self.last_outer,
                };
            }
            self.next_verify_at = now + verify_interval;
            return PendingMoveOutcome::Wait;
        }
        if is_visibility_only_verify(self.kind, self.desired_visible) {
            // Visibility-only verification: MinimizeFollow verifies `observed.is_iconic == true`
            // (minimized windows report `-32000, -32000`), and shutdown visibility-only
            // RestoreFollow (`desired_visible == 0x0`) verifies `!observed.is_iconic && observed.is_visible`
            // without forcing a geometry reposition.
            let state_ok = visibility_only_state_ok(self.kind, observed);
            if state_ok {
                self.stable_hits = self.stable_hits.saturating_add(1);
                if self.stable_hits >= 2 {
                    return PendingMoveOutcome::Verified;
                }
            } else {
                self.stable_hits = 0;
            }
            self.next_verify_at = now + verify_interval;
            return PendingMoveOutcome::Wait;
        }
        let landed_visible = observed.visible;
        if rect_within_tolerance(landed_visible, self.desired_visible, 1) {
            self.stable_hits = self.stable_hits.saturating_add(1);
            if self.stable_hits >= 2 {
                return PendingMoveOutcome::Verified;
            }
            self.next_verify_at = now + verify_interval;
            return PendingMoveOutcome::Wait;
        }
        self.stable_hits = 0;
        match self.phase {
            MoveAttemptPhase::PendingApply { origin_visible } => {
                if landed_visible == origin_visible {
                    self.next_verify_at = now + verify_interval;
                    return PendingMoveOutcome::Wait;
                }
                self.phase = MoveAttemptPhase::Settling {
                    last_landed: landed_visible,
                };
                self.next_verify_at = now + verify_interval;
                PendingMoveOutcome::Wait
            }
            MoveAttemptPhase::Settling { last_landed } => {
                if landed_visible != last_landed {
                    self.phase = MoveAttemptPhase::Settling {
                        last_landed: landed_visible,
                    };
                    self.next_verify_at = now + verify_interval;
                    return PendingMoveOutcome::Wait;
                }
                if self.attempt >= self.max_attempts {
                    return PendingMoveOutcome::ClampedByApp {
                        landed: landed_visible,
                    };
                }
                let (dx, dy, dw, dh) = mover_delta(self.desired_visible, landed_visible);
                let next_outer = Rect {
                    x: self.last_outer.x + dx,
                    y: self.last_outer.y + dy,
                    w: (self.last_outer.w + dw).max(1),
                    h: (self.last_outer.h + dh).max(1),
                };
                self.last_outer = next_outer;
                self.attempt = self.attempt.saturating_add(1);
                self.phase = MoveAttemptPhase::PendingApply {
                    origin_visible: landed_visible,
                };
                self.next_verify_at = now + verify_interval;
                PendingMoveOutcome::Retry { next_outer }
            }
        }
    }
}

/// Terminal outcome of an active async move reported to [`PendingMoveQueue`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveCompletion {
    Settled,
    TimedOut,
}

/// Quarantined state for an HWND whose active async move timed out before
/// settlement. Preserves the **full expected window state** (visible frame +
/// show-state + topmost) so quarantine reconciliation enforces the exact same
/// invariants as [`PendingMove::observed_state_matches`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuarantinedMove {
    pub tx_id: u64,
    pub desired_visible: Rect,
    pub expected_zoomed: Option<bool>,
    pub expected_iconic: Option<bool>,
    pub expected_topmost: Option<bool>,
    pub identity_epoch: u64,
    pub kind: MoveKind,
    pub degraded: bool,
}

impl QuarantinedMove {
    /// Whether `observed` satisfies the full expected post-move state
    /// (visible frame within ±1 px unless `ClearTopmost` or visibility-only
    /// `MinimizeFollow`/zero-sized `RestoreFollow` + show-state + z-order topmost).
    pub fn observed_state_matches(&self, observed: ObservedWindowState) -> bool {
        let rect_or_iconic_ok = if self.kind == MoveKind::ClearTopmost {
            true
        } else if is_visibility_only_verify(self.kind, self.desired_visible) {
            visibility_only_state_ok(self.kind, observed)
        } else {
            rect_within_tolerance(observed.visible, self.desired_visible, 1)
        };
        rect_or_iconic_ok
            && self
                .expected_zoomed
                .is_none_or(|expected| observed.is_zoomed == expected)
            && self
                .expected_iconic
                .is_none_or(|expected| observed.is_iconic == expected)
            && self
                .expected_topmost
                .is_none_or(|expected| observed.is_topmost == expected)
    }
}

/// Outcome of resuming a `SuspendedPendingVerify` move after sleep/lock/topology recovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SuspendedResumeOutcome {
    /// No suspended move existed for this HWND.
    NotSuspended,
    /// The prior in-flight async OS request had already settled cleanly; the
    /// queue slot is now clear (or promoted to any queued follow-up).
    AlreadySettled {
        tx_id: u64,
        promoted: Option<PendingMove>,
    },
    /// The prior async OS request has not settled yet; extended one bounded
    /// observation window without redispatching a duplicate move over it.
    ExtendedObservation { tx_id: u64 },
    /// Already extended once and still unsettled; transitioned to `QuarantinedMove`
    /// while preserving ownership and per-HWND serialization.
    Quarantined { tx_id: u64 },
}

/// Serializes async window placements per HWND so a new move request never
/// overlaps an in-flight or unconfirmed OS placement for the same window.
#[derive(Clone, Debug, Default)]
pub struct PendingMoveQueue {
    active: HashMap<isize, PendingMove>,
    queued: HashMap<isize, PendingMove>,
    quarantined: HashMap<isize, QuarantinedMove>,
    /// Unresolved async moves whose deadline elapsed while `system_suspended || session_locked`.
    /// Preserves per-HWND serialization so a new move is NEVER redispatched over an
    /// unresolved asynchronous `SetWindowPos` / `ShowWindowAsync` operation.
    suspended_pending_verify: HashMap<isize, PendingMove>,
}

impl PendingMoveQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enqueue(&mut self, pm: PendingMove) -> Option<&PendingMove> {
        let hwnd = pm.hwnd;
        if self.quarantined.contains_key(&hwnd)
            || self.active.contains_key(&hwnd)
            || self.suspended_pending_verify.contains_key(&hwnd)
        {
            self.queued.insert(hwnd, pm);
            return None;
        }
        self.active.insert(hwnd, pm);
        self.active.get(&hwnd)
    }

    pub fn active(&self, hwnd: isize) -> Option<&PendingMove> {
        self.active.get(&hwnd)
    }

    pub fn active_mut(&mut self, hwnd: isize) -> Option<&mut PendingMove> {
        self.active.get_mut(&hwnd)
    }

    pub fn queued(&self, hwnd: isize) -> Option<&PendingMove> {
        self.queued.get(&hwnd)
    }

    pub fn is_in_flight(&self, hwnd: isize) -> bool {
        self.active.contains_key(&hwnd)
            || self.quarantined.contains_key(&hwnd)
            || self.suspended_pending_verify.contains_key(&hwnd)
    }

    pub fn is_suspended_pending_verify(&self, hwnd: isize) -> bool {
        self.suspended_pending_verify.contains_key(&hwnd)
    }

    pub fn suspended_pending_verify(&self, hwnd: isize) -> Option<&PendingMove> {
        self.suspended_pending_verify.get(&hwnd)
    }

    pub fn suspended_hwnds(&self) -> Vec<isize> {
        self.suspended_pending_verify.keys().copied().collect()
    }

    pub fn is_quarantined(&self, hwnd: isize) -> bool {
        self.quarantined.contains_key(&hwnd)
    }

    pub fn quarantine(&self, hwnd: isize) -> Option<QuarantinedMove> {
        self.quarantined.get(&hwnd).copied()
    }

    pub fn active_hwnds(&self) -> Vec<isize> {
        self.active.keys().copied().collect()
    }

    pub fn quarantined_hwnds(&self) -> Vec<isize> {
        self.quarantined.keys().copied().collect()
    }

    pub fn suspended_hwnd_epochs(&self) -> Vec<(isize, u64)> {
        self.suspended_pending_verify
            .iter()
            .map(|(&hwnd, mv)| (hwnd, mv.identity_epoch))
            .collect()
    }

    pub fn has_any_pending(&self) -> bool {
        !self.active.is_empty()
            || !self.quarantined.is_empty()
            || !self.queued.is_empty()
            || !self.suspended_pending_verify.is_empty()
    }

    /// Whether `hwnd` currently has an active or queued move belonging to `generation`.
    pub fn has_move_for_generation(&self, generation: u64, hwnd: isize) -> bool {
        self.active
            .get(&hwnd)
            .is_some_and(|m| m.layout_generation == generation)
            || self
                .queued
                .get(&hwnd)
                .is_some_and(|m| m.layout_generation == generation)
    }

    /// Whether `hwnd` currently has any active, queued, or quarantined transaction
    /// belonging to `identity_epoch`.
    pub fn has_any_for_hwnd_epoch(&self, hwnd: isize, identity_epoch: u64) -> bool {
        self.active
            .get(&hwnd)
            .is_some_and(|m| m.identity_epoch == identity_epoch)
            || self
                .queued
                .get(&hwnd)
                .is_some_and(|m| m.identity_epoch == identity_epoch)
            || self
                .quarantined
                .get(&hwnd)
                .is_some_and(|q| q.identity_epoch == identity_epoch)
            || self
                .suspended_pending_verify
                .get(&hwnd)
                .is_some_and(|m| m.identity_epoch == identity_epoch)
    }

    /// Whether `hwnd` currently has any active, queued, quarantined, or suspended move.
    pub fn has_any_for_hwnd(&self, hwnd: isize) -> bool {
        self.active.contains_key(&hwnd)
            || self.queued.contains_key(&hwnd)
            || self.quarantined.contains_key(&hwnd)
            || self.suspended_pending_verify.contains_key(&hwnd)
    }

    /// Earliest next verification tick or deadline across all active moves.
    pub fn next_verify_at(&self) -> Option<Instant> {
        self.active
            .values()
            .map(|pm| pm.next_verify_at.min(pm.deadline))
            .min()
    }

    /// Purge all coalesced queued intents without disturbing active or
    /// quarantined records.
    ///
    /// MUST be called at the start of `ShutdownDockRelease` before any active
    /// polling, quarantine probe, or restore enqueue so `finish_active(Settled)`
    /// and `reconcile_quarantined(true)` can never promote a pre-shutdown
    /// attach/resize/relayout intent during teardown.
    pub fn clear_all_queued(&mut self) {
        self.queued.clear();
    }

    pub fn finish_active(
        &mut self,
        hwnd: isize,
        tx_id: u64,
        completion: MoveCompletion,
        current_visible: Rect,
        now: Instant,
    ) -> Option<&PendingMove> {
        let matches_active = self.active.get(&hwnd).is_some_and(|pm| pm.tx_id == tx_id);
        if !matches_active {
            return None;
        }
        let finished = self.active.remove(&hwnd)?;
        match completion {
            MoveCompletion::Settled => {
                if let Some(mut next) = self.queued.remove(&hwnd) {
                    next.rebase_for_dispatch(current_visible, now);
                    self.active.insert(hwnd, next);
                    self.active.get(&hwnd)
                } else {
                    None
                }
            }
            MoveCompletion::TimedOut => {
                self.quarantined.insert(
                    hwnd,
                    QuarantinedMove {
                        tx_id: finished.tx_id,
                        desired_visible: finished.desired_visible,
                        expected_zoomed: finished.expected_zoomed,
                        expected_iconic: finished.expected_iconic,
                        expected_topmost: finished.expected_topmost,
                        identity_epoch: finished.identity_epoch,
                        kind: finished.kind,
                        degraded: true,
                    },
                );
                None
            }
        }
    }

    pub fn reconcile_quarantined(
        &mut self,
        hwnd: isize,
        tx_id: u64,
        observed_settled: bool,
        current_visible: Rect,
        now: Instant,
    ) -> Option<&PendingMove> {
        if !observed_settled || self.active.contains_key(&hwnd) {
            return None;
        }
        let matches_quarantine = self
            .quarantined
            .get(&hwnd)
            .is_some_and(|q| q.tx_id == tx_id);
        if !matches_quarantine {
            return None;
        }
        self.quarantined.remove(&hwnd);
        if let Some(mut next) = self.queued.remove(&hwnd) {
            next.rebase_for_dispatch(current_visible, now);
            self.active.insert(hwnd, next);
            self.active.get(&hwnd)
        } else {
            None
        }
    }

    /// Reconcile a quarantined `(hwnd, tx_id)` directly against a full
    /// [`ObservedWindowState`], verifying visible frame, show-state, and topmost
    /// against the stored [`QuarantinedMove`] invariants.
    pub fn reconcile_quarantined_observed(
        &mut self,
        hwnd: isize,
        tx_id: u64,
        observed: ObservedWindowState,
        now: Instant,
    ) -> Option<&PendingMove> {
        let settled = self
            .quarantined
            .get(&hwnd)
            .is_some_and(|q| q.tx_id == tx_id && q.observed_state_matches(observed));
        self.reconcile_quarantined(hwnd, tx_id, settled, observed.visible, now)
    }

    pub fn clear_if_identity_gone(
        &mut self,
        hwnd: isize,
        tx_id: u64,
        identity_matches: bool,
    ) -> bool {
        if identity_matches {
            return false;
        }
        self.clear_for_tx(hwnd, tx_id)
    }

    /// Clear active/quarantined state for `(hwnd, tx_id)` and clear any queued
    /// intent belonging to the same destroyed `identity_epoch` (or `tx_id`),
    /// **never** clearing a queued intent belonging to a newer attachment on a
    /// recycled/rebound HWND.
    pub fn clear_if_identity_gone_scoped(
        &mut self,
        hwnd: isize,
        tx_id: u64,
        destroyed_identity_epoch: u64,
        identity_matches: bool,
    ) -> bool {
        if identity_matches {
            return false;
        }
        let mut cleared = false;
        if self.active.get(&hwnd).is_some_and(|m| m.tx_id == tx_id) {
            self.active.remove(&hwnd);
            cleared = true;
        }
        if self
            .quarantined
            .get(&hwnd)
            .is_some_and(|q| q.tx_id == tx_id)
        {
            self.quarantined.remove(&hwnd);
            cleared = true;
        }
        if self.queued.get(&hwnd).is_some_and(|m| {
            m.tx_id == tx_id
                || (destroyed_identity_epoch != 0 && m.identity_epoch == destroyed_identity_epoch)
        }) {
            self.queued.remove(&hwnd);
            cleared = true;
        }
        cleared
    }
    /// If `hwnd` has neither an active nor a quarantined move, promote any
    /// queued move (e.g. a newer attachment on a recycled HWND after the prior
    /// identity was confirmed gone) to active and rebase it for dispatch.
    pub fn promote_queued_if_idle(
        &mut self,
        hwnd: isize,
        current_visible: Rect,
        now: Instant,
    ) -> Option<&PendingMove> {
        if self.active.contains_key(&hwnd)
            || self.quarantined.contains_key(&hwnd)
            || self.suspended_pending_verify.contains_key(&hwnd)
        {
            return None;
        }
        let mut next = self.queued.remove(&hwnd)?;
        next.rebase_for_dispatch(current_visible, now);
        self.active.insert(hwnd, next);
        self.active.get(&hwnd)
    }

    /// Move an active `PendingMove` whose deadline elapsed while `system_suspended || session_locked`
    /// into `SuspendedPendingVerify`, preserving per-HWND queue serialization without
    /// treating it as a hung-app timeout or releasing ownership.
    pub fn suspend_active_for_verify(&mut self, hwnd: isize, tx_id: u64) -> bool {
        if !self.active.get(&hwnd).is_some_and(|m| m.tx_id == tx_id) {
            return false;
        }
        if let Some(pm) = self.active.remove(&hwnd) {
            self.suspended_pending_verify.insert(hwnd, pm);
            return true;
        }
        false
    }

    /// Re-verify a `SuspendedPendingVerify` move after resume + topology settle.
    ///
    /// Never redispatches a new move over an unresolved async OS request:
    /// - If `observed` already matches the prior target state, closes the prior move
    ///   and returns `AlreadySettled` so current-generation reconciliation can proceed.
    /// - If not yet settled and not yet extended, grants ONE bounded post-resume
    ///   observation window (with `attempt = max_attempts` so it observes/quarantines
    ///   rather than issuing a duplicate write).
    /// - If already extended once and still unsettled, transitions to `QuarantinedMove`.
    pub fn resume_suspended_move(
        &mut self,
        hwnd: isize,
        observed: ObservedWindowState,
        now: Instant,
    ) -> SuspendedResumeOutcome {
        let Some(mut pm) = self.suspended_pending_verify.remove(&hwnd) else {
            return SuspendedResumeOutcome::NotSuspended;
        };
        let tx_id = pm.tx_id;
        let state_ok = pm.observed_state_matches(observed)
            && if pm.kind == MoveKind::ClearTopmost {
                true
            } else if is_visibility_only_verify(pm.kind, pm.desired_visible) {
                visibility_only_state_ok(pm.kind, observed)
            } else {
                rect_within_tolerance(observed.visible, pm.desired_visible, 1)
            };
        if state_ok {
            let promoted = self
                .promote_queued_if_idle(hwnd, observed.visible, now)
                .cloned();
            return SuspendedResumeOutcome::AlreadySettled { tx_id, promoted };
        }
        if !pm.post_resume_extended {
            pm.post_resume_extended = true;
            pm.attempt = pm.max_attempts;
            pm.stable_hits = 0;
            pm.next_verify_at = now + Duration::from_millis(DEFAULT_VERIFY_INTERVAL_MS);
            pm.deadline = now + Duration::from_millis(DEFAULT_MOVE_DEADLINE_MS);
            self.active.insert(hwnd, pm);
            return SuspendedResumeOutcome::ExtendedObservation { tx_id };
        }
        self.quarantined.insert(
            hwnd,
            QuarantinedMove {
                tx_id: pm.tx_id,
                desired_visible: pm.desired_visible,
                expected_zoomed: pm.expected_zoomed,
                expected_iconic: pm.expected_iconic,
                expected_topmost: pm.expected_topmost,
                identity_epoch: pm.identity_epoch,
                kind: pm.kind,
                degraded: true,
            },
        );
        SuspendedResumeOutcome::Quarantined { tx_id }
    }

    /// Transition a `SuspendedPendingVerify` move into `QuarantinedMove` on `QueryFailure` at resume.
    pub fn quarantine_suspended(&mut self, hwnd: isize) -> Option<u64> {
        let pm = self.suspended_pending_verify.remove(&hwnd)?;
        let tx_id = pm.tx_id;
        self.quarantined.insert(
            hwnd,
            QuarantinedMove {
                tx_id,
                desired_visible: pm.desired_visible,
                expected_zoomed: pm.expected_zoomed,
                expected_iconic: pm.expected_iconic,
                expected_topmost: pm.expected_topmost,
                identity_epoch: pm.identity_epoch,
                kind: pm.kind,
                degraded: true,
            },
        );
        Some(tx_id)
    }

    /// Discard a `SuspendedPendingVerify` move (and matching-epoch queued intent) on `GoneOrReplaced`.
    /// Never removes a suspended move belonging to a newer `identity_epoch` on a recycled HWND.
    pub fn clear_suspended_if_gone(&mut self, hwnd: isize, destroyed_identity_epoch: u64) -> bool {
        let matches_epoch = self.suspended_pending_verify.get(&hwnd).is_some_and(|pm| {
            destroyed_identity_epoch == 0 || pm.identity_epoch == destroyed_identity_epoch
        });
        if !matches_epoch {
            return false;
        }
        if let Some(pm) = self.suspended_pending_verify.remove(&hwnd) {
            if self.queued.get(&hwnd).is_some_and(|q| {
                q.tx_id == pm.tx_id
                    || (destroyed_identity_epoch != 0
                        && q.identity_epoch == destroyed_identity_epoch)
            }) {
                self.queued.remove(&hwnd);
            }
            return true;
        }
        false
    }

    /// Earliest deadline among currently active moves (used during system suspend /
    /// session lock so the worker wakes at most once per active move deadline to
    /// transition it to `SuspendedPendingVerify`, and never spins once all are suspended).
    pub fn next_active_deadline(&self) -> Option<Instant> {
        self.active.values().map(|m| m.deadline).min()
    }

    pub fn clear_for_tx(&mut self, hwnd: isize, tx_id: u64) -> bool {
        let mut cleared = false;
        if self.active.get(&hwnd).is_some_and(|m| m.tx_id == tx_id) {
            self.active.remove(&hwnd);
            cleared = true;
        }
        if self.queued.get(&hwnd).is_some_and(|m| m.tx_id == tx_id) {
            self.queued.remove(&hwnd);
            cleared = true;
        }
        if self
            .quarantined
            .get(&hwnd)
            .is_some_and(|q| q.tx_id == tx_id)
        {
            self.quarantined.remove(&hwnd);
            cleared = true;
        }
        if self
            .suspended_pending_verify
            .get(&hwnd)
            .is_some_and(|m| m.tx_id == tx_id)
        {
            self.suspended_pending_verify.remove(&hwnd);
            cleared = true;
        }
        cleared
    }
}
