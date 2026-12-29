//! Pure Dock geometry, ownership registry, and non-blocking verification state machine (Layer 1).
//!
//! Zero Win32 calls, zero `unsafe`, zero I/O. Every invariant here is unit-testable
//! headlessly without creating OS windows.

use crate::core::engine_core::{mover_delta, Rect};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Minimum remaining effective work-area width (px) preserved for tiling.
pub const MIN_EFFECTIVE_W: i32 = 480;
/// Minimum remaining effective work-area height (px) preserved for tiling.
pub const MIN_EFFECTIVE_H: i32 = 320;
/// Default maximum corrective async placement attempts before clamping.
pub const DEFAULT_MOVE_MAX_ATTEMPTS: u8 = 3;
/// Default wall-clock deadline (ms) for an async placement or restoration transaction.
pub const DEFAULT_MOVE_DEADLINE_MS: u64 = 600;
/// Default settle interval (ms) between non-blocking DWM frame read-backs.
pub const DEFAULT_VERIFY_INTERVAL_MS: u64 = 30;

/// Screen edge or target-window edge a dock slot attaches to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DockSide {
    Left,
    Right,
    Top,
    Bottom,
}

/// One active, verified work-area reservation contributed by a docked window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DockReservation {
    pub side: DockSide,
    pub extent_px: i32,
}

/// Validation error when attempting to commit a dock work-area reservation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockReservationError {
    /// Raw monitor work area has non-positive dimensions.
    InvalidWorkArea,
    /// Candidate reservation has non-positive extent.
    InvalidExtent { extent_px: i32 },
    /// Candidate reservation would violate `MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`
    /// instead of fitting cleanly alongside existing reservations.
    ExceedsTilingFloor {
        side: DockSide,
        requested_px: i32,
        max_available_px: i32,
    },
    /// Actual landed dock window geometry has non-positive dimensions.
    InvalidDockRect { dock_rect: Rect },
    /// Actual landed dock window geometry overlaps the resulting effective work area.
    OverlapsEffectiveWorkArea {
        dock_rect: Rect,
        effective_work_area: Rect,
    },
    /// Actual landed dock window geometry does not lie within the intended
    /// monitor edge strip (e.g., off-screen, wrong edge, or another monitor).
    OutsideReservedStrip {
        dock_rect: Rect,
        reserved_strip: Rect,
    },
}

/// Whether two axis-aligned rectangles have a positive-area intersection.
pub fn rects_overlap(a: Rect, b: Rect) -> bool {
    if a.w <= 0 || a.h <= 0 || b.w <= 0 || b.h <= 0 {
        return false;
    }
    let ax1 = i64::from(a.x);
    let ay1 = i64::from(a.y);
    let ax2 = ax1 + i64::from(a.w);
    let ay2 = ay1 + i64::from(a.h);
    let bx1 = i64::from(b.x);
    let by1 = i64::from(b.y);
    let bx2 = bx1 + i64::from(b.w);
    let by2 = by1 + i64::from(b.h);
    ax1 < bx2 && bx1 < ax2 && ay1 < by2 && by1 < ay2
}

/// Compute the single authoritative effective work area by subtracting active
/// dock reservations from `raw`, enforcing the minimum remaining tiling floor
/// (`MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`, clamped to `raw` if `raw` itself is smaller).
pub fn effective_work_area(raw: Rect, reservations: &[DockReservation]) -> Rect {
    if raw.w <= 0 || raw.h <= 0 || reservations.is_empty() {
        return raw;
    }
    let min_w = MIN_EFFECTIVE_W.min(raw.w);
    let min_h = MIN_EFFECTIVE_H.min(raw.h);
    let mut area = raw;

    for res in reservations {
        let req = res.extent_px.max(0);
        if req == 0 {
            continue;
        }
        match res.side {
            DockSide::Left => {
                let max_inset = (area.w - min_w).max(0);
                let inset = req.min(max_inset);
                area.x += inset;
                area.w -= inset;
            }
            DockSide::Right => {
                let max_inset = (area.w - min_w).max(0);
                let inset = req.min(max_inset);
                area.w -= inset;
            }
            DockSide::Top => {
                let max_inset = (area.h - min_h).max(0);
                let inset = req.min(max_inset);
                area.y += inset;
                area.h -= inset;
            }
            DockSide::Bottom => {
                let max_inset = (area.h - min_h).max(0);
                let inset = req.min(max_inset);
                area.h -= inset;
            }
        }
    }
    area
}

/// Validate a candidate [`DockReservation`] against the raw work area,
/// existing reservations, and the window's actual landed visible rect before
/// committing it to the active reservation list.
///
/// Unlike [`effective_work_area`] (which defensively clamps on read), this
/// rejects oversized reservations that would violate `MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`,
/// rejects degenerate/empty actual dock rects, and rejects any actual dock rect
/// that overlaps the resulting tiling area.
pub fn validate_dock_reservation(
    raw: Rect,
    existing: &[DockReservation],
    candidate: DockReservation,
    actual_dock_rect: Rect,
) -> Result<Rect, DockReservationError> {
    if raw.w <= 0 || raw.h <= 0 {
        return Err(DockReservationError::InvalidWorkArea);
    }
    if candidate.extent_px <= 0 {
        return Err(DockReservationError::InvalidExtent {
            extent_px: candidate.extent_px,
        });
    }
    let min_w = MIN_EFFECTIVE_W.min(raw.w);
    let min_h = MIN_EFFECTIVE_H.min(raw.h);
    let current = effective_work_area(raw, existing);
    let max_available_px = match candidate.side {
        DockSide::Left | DockSide::Right => (current.w - min_w).max(0),
        DockSide::Top | DockSide::Bottom => (current.h - min_h).max(0),
    };
    if candidate.extent_px > max_available_px {
        return Err(DockReservationError::ExceedsTilingFloor {
            side: candidate.side,
            requested_px: candidate.extent_px,
            max_available_px,
        });
    }
    let (reserved_strip, next) = match candidate.side {
        DockSide::Left => (
            Rect {
                x: current.x,
                y: current.y,
                w: candidate.extent_px,
                h: current.h,
            },
            Rect {
                x: current.x + candidate.extent_px,
                y: current.y,
                w: current.w - candidate.extent_px,
                h: current.h,
            },
        ),
        DockSide::Right => (
            Rect {
                x: current.x + current.w - candidate.extent_px,
                y: current.y,
                w: candidate.extent_px,
                h: current.h,
            },
            Rect {
                x: current.x,
                y: current.y,
                w: current.w - candidate.extent_px,
                h: current.h,
            },
        ),
        DockSide::Top => (
            Rect {
                x: current.x,
                y: current.y,
                w: current.w,
                h: candidate.extent_px,
            },
            Rect {
                x: current.x,
                y: current.y + candidate.extent_px,
                w: current.w,
                h: current.h - candidate.extent_px,
            },
        ),
        DockSide::Bottom => (
            Rect {
                x: current.x,
                y: current.y + current.h - candidate.extent_px,
                w: current.w,
                h: candidate.extent_px,
            },
            Rect {
                x: current.x,
                y: current.y,
                w: current.w,
                h: current.h - candidate.extent_px,
            },
        ),
    };
    if actual_dock_rect.w <= 0 || actual_dock_rect.h <= 0 {
        return Err(DockReservationError::InvalidDockRect {
            dock_rect: actual_dock_rect,
        });
    }
    if rects_overlap(actual_dock_rect, next) {
        return Err(DockReservationError::OverlapsEffectiveWorkArea {
            dock_rect: actual_dock_rect,
            effective_work_area: next,
        });
    }
    // Verify the actual landed window genuinely occupies the intended monitor
    // edge strip (allowing ±1 px DWM frame rounding), rejecting off-screen,
    // wrong-edge, or other-monitor windows that would create phantom space.
    if !rect_contained_in(actual_dock_rect, reserved_strip, 1) {
        return Err(DockReservationError::OutsideReservedStrip {
            dock_rect: actual_dock_rect,
            reserved_strip,
        });
    }
    Ok(next)
}

/// Whether `inner` lies completely inside `outer` within `±tol_px` on each edge.
pub fn rect_contained_in(inner: Rect, outer: Rect, tol_px: i32) -> bool {
    if inner.w <= 0 || inner.h <= 0 || outer.w <= 0 || outer.h <= 0 {
        return false;
    }
    let tol = i64::from(tol_px.max(0));
    let ix1 = i64::from(inner.x);
    let iy1 = i64::from(inner.y);
    let ix2 = ix1 + i64::from(inner.w);
    let iy2 = iy1 + i64::from(inner.h);
    let ox1 = i64::from(outer.x);
    let oy1 = i64::from(outer.y);
    let ox2 = ox1 + i64::from(outer.w);
    let oy2 = oy1 + i64::from(outer.h);
    ix1 >= ox1 - tol && iy1 >= oy1 - tol && ix2 <= ox2 + tol && iy2 <= oy2 + tol
}

/// Exclusive ownership state of a top-level window HWND.
///
/// Both `Docked` windows and `ManagedTarget` (Make-Room) windows are protected
/// from tiling, auto-snap, snap-assist, and zone-cycling operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowOwner {
    Unmanaged,
    Tiled,
    Docked { slot_id: String, tentative: bool },
    ManagedTarget { slot_id: String, tentative: bool },
}

impl WindowOwner {
    /// Whether this owner prevents tiling / auto-snap / snap-assist from touching the window.
    pub fn is_dock_protected(&self) -> bool {
        matches!(self, Self::Docked { .. } | Self::ManagedTarget { .. })
    }

    /// Slot ID owning this window, if dock-protected.
    pub fn slot_id(&self) -> Option<&str> {
        match self {
            Self::Docked { slot_id, .. } | Self::ManagedTarget { slot_id, .. } => {
                Some(slot_id.as_str())
            }
            Self::Unmanaged | Self::Tiled => None,
        }
    }
}

/// Authoritative registry enforcing exclusive window ownership between
/// docking (both docked windows and Make-Room targets) and tiling.
#[derive(Clone, Debug, Default)]
pub struct DockOwnershipRegistry {
    owners: HashMap<isize, WindowOwner>,
    /// Cached set of dock-protected HWNDs (`Docked` and `ManagedTarget`) so
    /// hot tiling/snap/hotkey checks read `&HashSet<isize>` in O(1) without
    /// rebuilding a set on every command.
    protected_cache: HashSet<isize>,
    /// Set whenever `protected_cache` changes so the worker can mirror updates
    /// to the native thread only when needed.
    dirty: bool,
}

impl DockOwnershipRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn owner(&self, hwnd: isize) -> WindowOwner {
        self.owners
            .get(&hwnd)
            .cloned()
            .unwrap_or(WindowOwner::Unmanaged)
    }

    pub fn is_dock_protected(&self, hwnd: isize) -> bool {
        self.protected_cache.contains(&hwnd)
    }

    /// Borrowed set of all HWNDs currently protected by docking (both `Docked`
    /// and `ManagedTarget`, including tentative in-flight transactions).
    pub fn protected_hwnds(&self) -> &HashSet<isize> {
        &self.protected_cache
    }

    /// Whether the protected HWND set changed since the last [`Self::mark_synced`].
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn mark_synced(&mut self) {
        self.dirty = false;
    }

    /// Claim tentative ownership for `slot_id`.
    ///
    /// Rejects if another dock slot already owns `hwnd`, OR if the same slot
    /// already owns `hwnd` in a different role (`Docked` vs `ManagedTarget`) —
    /// a single window can never be both a docked window and a Make-Room target.
    pub fn claim_tentative(
        &mut self,
        hwnd: isize,
        slot_id: &str,
        as_target: bool,
    ) -> Result<(), String> {
        if let Some(existing) = self.owners.get(&hwnd) {
            match existing {
                WindowOwner::Docked {
                    slot_id: existing_slot,
                    ..
                } => {
                    if existing_slot != slot_id {
                        return Err(existing_slot.clone());
                    }
                    if as_target {
                        return Err(format!("{slot_id}:role_conflict"));
                    }
                }
                WindowOwner::ManagedTarget {
                    slot_id: existing_slot,
                    ..
                } => {
                    if existing_slot != slot_id {
                        return Err(existing_slot.clone());
                    }
                    if !as_target {
                        return Err(format!("{slot_id}:role_conflict"));
                    }
                }
                WindowOwner::Unmanaged | WindowOwner::Tiled => {}
            }
        }
        let owner = if as_target {
            WindowOwner::ManagedTarget {
                slot_id: slot_id.to_string(),
                tentative: true,
            }
        } else {
            WindowOwner::Docked {
                slot_id: slot_id.to_string(),
                tentative: true,
            }
        };
        self.owners.insert(hwnd, owner);
        if self.protected_cache.insert(hwnd) {
            self.dirty = true;
        }
        Ok(())
    }

    /// Commit all tentative claims belonging to `slot_id`.
    pub fn commit_slot(&mut self, slot_id: &str) {
        for owner in self.owners.values_mut() {
            match owner {
                WindowOwner::Docked {
                    slot_id: id,
                    tentative,
                }
                | WindowOwner::ManagedTarget {
                    slot_id: id,
                    tentative,
                } if id == slot_id => {
                    *tentative = false;
                }
                _ => {}
            }
        }
    }

    /// Release all ownership entries (both docked and managed target) for `slot_id`.
    pub fn release_slot(&mut self, slot_id: &str) {
        let mut removed_any = false;
        self.owners.retain(|&hwnd, owner| {
            if owner.slot_id() == Some(slot_id) {
                if self.protected_cache.remove(&hwnd) {
                    removed_any = true;
                }
                false
            } else {
                true
            }
        });
        if removed_any {
            self.dirty = true;
        }
    }

    /// Release a single HWND's ownership entry.
    pub fn release_hwnd(&mut self, hwnd: isize) {
        self.owners.remove(&hwnd);
        if self.protected_cache.remove(&hwnd) {
            self.dirty = true;
        }
    }

    pub fn is_empty(&self) -> bool {
        self.owners.is_empty()
    }
}

/// Lifecycle / transaction phase for one dock slot.
///
/// Conflicting async operations per HWND are serialized through these phases:
/// `tx_id` invalidates stale verification ticks, while `Detaching` verifies
/// restoration (or reaches deadline/dead-window check) before ownership is released.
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
    /// Distinguishes an unapplied async request (`PendingApply`) from a
    /// completed/settling placement (`Settling`).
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
            phase: MoveAttemptPhase::PendingApply { origin_visible },
        }
    }

    /// Rebase a queued move right before dispatching it as the new active move.
    ///
    /// Resets `origin_visible`, attempt counter, settle timer, and wall-clock
    /// deadline so time spent waiting behind a previous in-flight move never
    /// eats into this move's budget or leaves a stale origin rect.
    pub fn rebase_for_dispatch(&mut self, origin_visible: Rect, now: Instant) {
        self.attempt = 1;
        self.stable_hits = 0;
        self.next_verify_at = now + Duration::from_millis(DEFAULT_VERIFY_INTERVAL_MS);
        self.deadline = now + Duration::from_millis(DEFAULT_MOVE_DEADLINE_MS);
        self.phase = MoveAttemptPhase::PendingApply { origin_visible };
    }

    /// Whether the currently dispatched async request has not yet been observed
    /// to move the window away from its pre-attempt visible frame.
    pub fn is_pending_apply(&self) -> bool {
        matches!(self.phase, MoveAttemptPhase::PendingApply { .. })
    }

    /// Evaluate a non-blocking DWM visible-frame read-back at `now`.
    ///
    /// Guarantees:
    /// - Stale `tx_id` is discarded immediately.
    /// - Once `now >= deadline`, always returns `TimedOut` (never verifies or
    ///   retries after the deadline).
    /// - While `phase` is `PendingApply { origin_visible }` and `landed_visible == origin_visible`,
    ///   the prior async request has not yet completed on the target thread: always
    ///   returns `Wait` (never retries prematurely or misclassifies a slow/hung
    ///   window as `ClampedByApp`).
    /// - Once the window moves to a new off-target rect, waits for two consecutive
    ///   identical reads (`Settling { last_landed }`) before retrying or classifying
    ///   as `ClampedByApp`.
    pub fn evaluate_verify(
        &mut self,
        current_tx_id: u64,
        now: Instant,
        landed_visible: Rect,
        verify_interval: Duration,
    ) -> PendingMoveOutcome {
        if current_tx_id != self.tx_id {
            return PendingMoveOutcome::Stale;
        }
        if now >= self.deadline {
            return PendingMoveOutcome::TimedOut {
                landed: landed_visible,
            };
        }
        if now < self.next_verify_at {
            return PendingMoveOutcome::Wait;
        }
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
                    // Prior async request has not yet taken effect on the target thread.
                    self.next_verify_at = now + verify_interval;
                    return PendingMoveOutcome::Wait;
                }
                // Movement observed! Wait for one more matching read to confirm settle.
                self.phase = MoveAttemptPhase::Settling {
                    last_landed: landed_visible,
                };
                self.next_verify_at = now + verify_interval;
                PendingMoveOutcome::Wait
            }
            MoveAttemptPhase::Settling { last_landed } => {
                if landed_visible != last_landed {
                    // Still transitioning; track latest rect and wait for settle.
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
    /// Target window settled (`Verified` or `ClampedByApp`): the OS request
    /// was observed to have been applied, so a coalesced queued move may be
    /// promoted and dispatched immediately.
    Settled,
    /// Wall-clock deadline elapsed (`TimedOut`) before settlement: the prior
    /// OS async request may still be queued on the target thread. Promotion
    /// and new dispatch for this HWND are quarantined (fail closed) until
    /// full observed window state reconciles for this exact `tx_id` via
    /// [`PendingMoveQueue::reconcile_quarantined`] or the original window
    /// identity is confirmed gone via [`PendingMoveQueue::clear_if_identity_gone`].
    TimedOut,
}

/// Quarantined state for an HWND whose active async move timed out before
/// settlement.
///
/// Ownership must be retained (fail closed) while an HWND is quarantined.
/// `WM_NULL` liveness is NOT sufficient to clear quarantine: callers must
/// verify full observed post-move state (frame, show state, and z-order) or
/// confirm the original window identity no longer exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuarantinedMove {
    pub tx_id: u64,
    pub desired_visible: Rect,
    pub degraded: bool,
}

/// Serializes async window placements per HWND so a new move request never
/// overlaps an in-flight or unconfirmed OS placement for the same window.
///
/// At most one active [`PendingMove`] runs per HWND, and at most one latest
/// replacement request is coalesced in `queued`. Every terminal or quarantine
/// transition requires matching `tx_id` so stale signals can never affect a
/// newer transaction. If an active move times out, the HWND enters degraded
/// `quarantined` state (fail closed) until observed state reconciles for that
/// exact `tx_id` or the original window identity is gone.
#[derive(Clone, Debug, Default)]
pub struct PendingMoveQueue {
    active: HashMap<isize, PendingMove>,
    queued: HashMap<isize, PendingMove>,
    quarantined: HashMap<isize, QuarantinedMove>,
}

impl PendingMoveQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enqueue a placement for `pm.hwnd`.
    ///
    /// Returns `Some(&PendingMove)` when the move can be dispatched immediately
    /// (no active move in flight and no timed-out request quarantined for that
    /// HWND). Returns `None` when an active move is in flight or the HWND is
    /// quarantined — the new request is coalesced (latest wins) and will only
    /// be promoted once the prior move settles or reconciles.
    pub fn enqueue(&mut self, pm: PendingMove) -> Option<&PendingMove> {
        let hwnd = pm.hwnd;
        if self.quarantined.contains_key(&hwnd) || self.active.contains_key(&hwnd) {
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

    /// Whether `hwnd` has an active move or a timed-out OS request in quarantine.
    pub fn is_in_flight(&self, hwnd: isize) -> bool {
        self.active.contains_key(&hwnd) || self.quarantined.contains_key(&hwnd)
    }

    /// Whether `hwnd` is quarantined in a degraded state after a timeout.
    pub fn is_quarantined(&self, hwnd: isize) -> bool {
        self.quarantined.contains_key(&hwnd)
    }

    /// Inspect the quarantined transaction record for `hwnd`, if any.
    pub fn quarantine(&self, hwnd: isize) -> Option<QuarantinedMove> {
        self.quarantined.get(&hwnd).copied()
    }

    /// Finish the active move for `(hwnd, tx_id)` with its terminal [`MoveCompletion`].
    ///
    /// If no active move exists for `hwnd` or the active move's `tx_id` does
    /// not match `tx_id`, this stale signal is ignored and returns `None`
    /// without mutating queue or quarantine state.
    ///
    /// - [`MoveCompletion::Settled`]: promotes any coalesced queued move,
    ///   rebasing its `origin_visible` and deadlines to `(current_visible, now)`.
    /// - [`MoveCompletion::TimedOut`]: quarantines `(hwnd, tx_id)` in a
    ///   degraded fail-closed state and returns `None`.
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
                        degraded: true,
                    },
                );
                None
            }
        }
    }

    /// Reconcile a quarantined `(hwnd, tx_id)` once the caller has verified
    /// full observed post-move state (visible frame, show state, and z-order)
    /// — never based on `WM_NULL` liveness alone.
    ///
    /// Rejects stale `tx_id` (leaves quarantine untouched). When `tx_id`
    /// matches and `observed_settled` is `false`, fails closed and keeps
    /// `hwnd` quarantined. When `tx_id` matches and `observed_settled` is
    /// `true`, clears quarantine and promotes any coalesced queued move with
    /// rebased `(current_visible, now)`.
    ///
    /// Note: observed geometry alone cannot distinguish a no-op geometry or
    /// z-order-only mutation; callers must include show state and z-order
    /// verification in `observed_settled` or remain quarantined.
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

    /// Clear active, queued, and quarantined state for `hwnd` only when the
    /// original window identity is verified gone (`identity_matches == false`,
    /// e.g. window destroyed or HWND recycled to another process/window).
    /// Returns `true` if state was cleared.
    pub fn clear_if_identity_gone(&mut self, hwnd: isize, identity_matches: bool) -> bool {
        if identity_matches {
            return false;
        }
        let removed_active = self.active.remove(&hwnd).is_some();
        let removed_queued = self.queued.remove(&hwnd).is_some();
        let removed_quarantined = self.quarantined.remove(&hwnd).is_some();
        removed_active || removed_queued || removed_quarantined
    }

    /// Drop all active, queued, and quarantined state for `hwnd` unconditionally.
    pub fn clear_hwnd(&mut self, hwnd: isize) {
        self.active.remove(&hwnd);
        self.queued.remove(&hwnd);
        self.quarantined.remove(&hwnd);
    }
}

/// Whether `actual` matches `expected` within `±tol_px` on every edge.
pub fn rect_within_tolerance(actual: Rect, expected: Rect, tol_px: i32) -> bool {
    let tol = i64::from(tol_px.max(0));
    let ax = i64::from(actual.x);
    let ay = i64::from(actual.y);
    let ar = ax + i64::from(actual.w);
    let ab = ay + i64::from(actual.h);
    let ex = i64::from(expected.x);
    let ey = i64::from(expected.y);
    let er = ex + i64::from(expected.w);
    let eb = ey + i64::from(expected.h);
    (ax - ex).abs() <= tol
        && (ay - ey).abs() <= tol
        && (ar - er).abs() <= tol
        && (ab - eb).abs() <= tol
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_work_area_no_reservations_is_identity() {
        let raw = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        assert_eq!(effective_work_area(raw, &[]), raw);
    }

    #[test]
    fn effective_work_area_subtracts_all_four_edges() {
        let raw = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        let eff = effective_work_area(
            raw,
            &[
                DockReservation {
                    side: DockSide::Left,
                    extent_px: 300,
                },
                DockReservation {
                    side: DockSide::Right,
                    extent_px: 400,
                },
                DockReservation {
                    side: DockSide::Top,
                    extent_px: 100,
                },
                DockReservation {
                    side: DockSide::Bottom,
                    extent_px: 140,
                },
            ],
        );
        assert_eq!(
            eff,
            Rect {
                x: 300,
                y: 100,
                w: 1220,
                h: 800,
            }
        );
    }

    #[test]
    fn effective_work_area_enforces_minimum_floor() {
        let raw = Rect {
            x: 0,
            y: 0,
            w: 1000,
            h: 600,
        };
        let eff = effective_work_area(
            raw,
            &[
                DockReservation {
                    side: DockSide::Left,
                    extent_px: 700,
                },
                DockReservation {
                    side: DockSide::Right,
                    extent_px: 400,
                },
                DockReservation {
                    side: DockSide::Bottom,
                    extent_px: 500,
                },
            ],
        );
        assert_eq!(eff.w, MIN_EFFECTIVE_W);
        assert_eq!(eff.h, MIN_EFFECTIVE_H);
        assert_eq!(eff.x, 520);
        assert_eq!(eff.y, 0);
    }

    #[test]
    fn ownership_registry_protects_docked_and_managed_targets() {
        let mut reg = DockOwnershipRegistry::new();
        assert!(reg.claim_tentative(100, "slot_a", false).is_ok());
        assert!(reg.claim_tentative(200, "slot_a", true).is_ok());

        // Tentative claims already protect both windows from tiling.
        assert!(reg.is_dock_protected(100));
        assert!(reg.is_dock_protected(200));
        let protected = reg.protected_hwnds();
        assert!(protected.contains(&100));
        assert!(protected.contains(&200));

        // Second slot cannot steal either window.
        assert_eq!(
            reg.claim_tentative(100, "slot_b", false),
            Err("slot_a".to_string())
        );
        assert_eq!(
            reg.claim_tentative(200, "slot_b", false),
            Err("slot_a".to_string())
        );

        // Same slot cannot replace role (Docked <-> ManagedTarget) on the same HWND.
        assert_eq!(
            reg.claim_tentative(100, "slot_a", true),
            Err("slot_a:role_conflict".to_string())
        );
        assert_eq!(
            reg.claim_tentative(200, "slot_a", false),
            Err("slot_a:role_conflict".to_string())
        );
        // Dirty flag tracks protected set changes.
        assert!(reg.is_dirty());
        reg.mark_synced();
        assert!(!reg.is_dirty());

        reg.commit_slot("slot_a");
        assert_eq!(
            reg.owner(100),
            WindowOwner::Docked {
                slot_id: "slot_a".to_string(),
                tentative: false,
            }
        );
        assert_eq!(
            reg.owner(200),
            WindowOwner::ManagedTarget {
                slot_id: "slot_a".to_string(),
                tentative: false,
            }
        );

        reg.release_slot("slot_a");
        assert!(reg.is_empty());
        assert!(reg.is_dirty());
        assert!(!reg.is_dock_protected(100));
        assert!(!reg.is_dock_protected(200));
    }

    #[test]
    fn validate_dock_reservation_rejects_oversized_and_overlapping_geometry() {
        let raw = Rect {
            x: 0,
            y: 0,
            w: 1000,
            h: 600,
        };
        // Oversized reservation (would leave w = 300 < MIN_EFFECTIVE_W = 480) must be rejected,
        // never silently clamped.
        let oversized_candidate_rect = Rect {
            x: 0,
            y: 0,
            w: 700,
            h: 600,
        };
        assert_eq!(
            validate_dock_reservation(
                raw,
                &[],
                DockReservation {
                    side: DockSide::Left,
                    extent_px: 700,
                },
                oversized_candidate_rect,
            ),
            Err(DockReservationError::ExceedsTilingFloor {
                side: DockSide::Left,
                requested_px: 700,
                max_available_px: 520,
            })
        );

        // Reservation fits, but actual landed dock window is wider than reserved (min-width app)
        // and overlaps the resulting effective work area -> rejected.
        let oversized_actual = Rect {
            x: 0,
            y: 0,
            w: 500,
            h: 600,
        };
        let expected_eff = Rect {
            x: 400,
            y: 0,
            w: 600,
            h: 600,
        };
        assert_eq!(
            validate_dock_reservation(
                raw,
                &[],
                DockReservation {
                    side: DockSide::Left,
                    extent_px: 400,
                },
                oversized_actual,
            ),
            Err(DockReservationError::OverlapsEffectiveWorkArea {
                dock_rect: oversized_actual,
                effective_work_area: expected_eff,
            })
        );

        // Degenerate/zero-sized actual dock rect must be rejected rather than
        // silently passing `rects_overlap` as false.
        let empty_actual = Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 600,
        };
        assert_eq!(
            validate_dock_reservation(
                raw,
                &[],
                DockReservation {
                    side: DockSide::Left,
                    extent_px: 400,
                },
                empty_actual,
            ),
            Err(DockReservationError::InvalidDockRect {
                dock_rect: empty_actual,
            })
        );

        // Off-screen actual dock rect (disjoint from effective_work_area, but
        // outside the intended monitor edge strip) must be rejected.
        let offscreen_actual = Rect {
            x: -500,
            y: 0,
            w: 400,
            h: 600,
        };
        let expected_left_strip = Rect {
            x: 0,
            y: 0,
            w: 400,
            h: 600,
        };
        assert_eq!(
            validate_dock_reservation(
                raw,
                &[],
                DockReservation {
                    side: DockSide::Left,
                    extent_px: 400,
                },
                offscreen_actual,
            ),
            Err(DockReservationError::OutsideReservedStrip {
                dock_rect: offscreen_actual,
                reserved_strip: expected_left_strip,
            })
        );

        // Wrong-edge actual dock rect sitting inside an existing Right strip
        // while claiming a Left reservation (disjoint from `next`, but wrong edge)
        // must be rejected as OutsideReservedStrip.
        let existing_right = [DockReservation {
            side: DockSide::Right,
            extent_px: 200,
        }];
        let wrong_edge_actual = Rect {
            x: 800,
            y: 0,
            w: 200,
            h: 600,
        };
        assert_eq!(
            validate_dock_reservation(
                raw,
                &existing_right,
                DockReservation {
                    side: DockSide::Left,
                    extent_px: 200,
                },
                wrong_edge_actual,
            ),
            Err(DockReservationError::OutsideReservedStrip {
                dock_rect: wrong_edge_actual,
                reserved_strip: Rect {
                    x: 0,
                    y: 0,
                    w: 200,
                    h: 600,
                },
            })
        );

        // Clean dock geometry within the intended left strip succeeds and returns
        // the new effective work area.
        let clean_actual = Rect {
            x: 0,
            y: 0,
            w: 400,
            h: 600,
        };
        assert_eq!(
            validate_dock_reservation(
                raw,
                &[],
                DockReservation {
                    side: DockSide::Left,
                    extent_px: 400,
                },
                clean_actual,
            ),
            Ok(expected_eff)
        );
    }

    #[test]
    fn pending_move_verifies_on_two_stable_reads() {
        let t0 = Instant::now();
        let origin = Rect {
            x: 100,
            y: 100,
            w: 600,
            h: 400,
        };
        let desired = Rect {
            x: 1520,
            y: 0,
            w: 400,
            h: 1040,
        };
        let mut pm = PendingMove::new(1, 42, origin, desired, desired, t0, 3);
        let interval = Duration::from_millis(30);

        // Before settle interval -> Wait
        assert_eq!(
            pm.evaluate_verify(1, t0 + Duration::from_millis(10), desired, interval),
            PendingMoveOutcome::Wait
        );
        // Stale tx_id -> Stale
        assert_eq!(
            pm.evaluate_verify(2, t0 + Duration::from_millis(40), desired, interval),
            PendingMoveOutcome::Stale
        );
        // First exact read -> Wait (requires second confirmation)
        assert_eq!(
            pm.evaluate_verify(1, t0 + Duration::from_millis(35), desired, interval),
            PendingMoveOutcome::Wait
        );
        // Second exact read -> Verified
        assert_eq!(
            pm.evaluate_verify(1, t0 + Duration::from_millis(70), desired, interval),
            PendingMoveOutcome::Verified
        );
    }

    #[test]
    fn pending_move_never_verifies_at_or_after_deadline() {
        let t0 = Instant::now();
        let origin = Rect {
            x: 100,
            y: 100,
            w: 600,
            h: 400,
        };
        let desired = Rect {
            x: 1520,
            y: 0,
            w: 400,
            h: 1040,
        };
        let mut pm = PendingMove::new(1, 42, origin, desired, desired, t0, 3);
        let interval = Duration::from_millis(30);
        // First exact read before deadline succeeds as Wait.
        assert_eq!(
            pm.evaluate_verify(1, t0 + Duration::from_millis(35), desired, interval),
            PendingMoveOutcome::Wait
        );
        // Exact read AT or AFTER deadline must return TimedOut, never Verified.
        assert_eq!(
            pm.evaluate_verify(1, pm.deadline, desired, interval),
            PendingMoveOutcome::TimedOut { landed: desired }
        );
    }

    #[test]
    fn pending_move_never_retries_while_placement_unapplied() {
        let t0 = Instant::now();
        let origin = Rect {
            x: 100,
            y: 100,
            w: 600,
            h: 400,
        };
        let desired = Rect {
            x: 1520,
            y: 0,
            w: 400,
            h: 1040,
        };
        let mut pm = PendingMove::new(5, 77, origin, desired, desired, t0, 3);
        let interval = Duration::from_millis(30);

        // Multiple consecutive reads at `origin` mean the target thread has not
        // yet processed the posted async move: must stay Wait (never Retry or ClampedByApp).
        for step in 1..=6 {
            let now = t0 + Duration::from_millis(step * 35);
            assert_eq!(
                pm.evaluate_verify(5, now, origin, interval),
                PendingMoveOutcome::Wait
            );
            assert!(pm.is_pending_apply());
            assert_eq!(pm.attempt, 1);
        }

        // At deadline, an unapplied move resolves truthfully to TimedOut.
        assert_eq!(
            pm.evaluate_verify(5, pm.deadline, origin, interval),
            PendingMoveOutcome::TimedOut { landed: origin }
        );
    }

    #[test]
    fn pending_move_waits_for_settle_before_retry_and_clamp() {
        let t0 = Instant::now();
        let origin = Rect {
            x: 100,
            y: 100,
            w: 600,
            h: 400,
        };
        let desired = Rect {
            x: 1520,
            y: 0,
            w: 400,
            h: 1040,
        };
        let mid_rect = Rect {
            x: 1460,
            y: 0,
            w: 460,
            h: 1040,
        };
        let clamped_rect = Rect {
            x: 1420,
            y: 0,
            w: 500,
            h: 1040,
        };
        let clamped_rect2 = Rect {
            x: 1418,
            y: 0,
            w: 502,
            h: 1040,
        };
        let mut pm = PendingMove::new(7, 99, origin, desired, desired, t0, 2);
        let interval = Duration::from_millis(30);

        // Moving rect (still transitioning): must Wait, never retry prematurely.
        assert_eq!(
            pm.evaluate_verify(7, t0 + Duration::from_millis(35), mid_rect, interval),
            PendingMoveOutcome::Wait
        );
        assert!(!pm.is_pending_apply());
        // Changed again to clamped_rect: first read at clamped_rect -> Wait.
        assert_eq!(
            pm.evaluate_verify(7, t0 + Duration::from_millis(70), clamped_rect, interval),
            PendingMoveOutcome::Wait
        );
        // Second consecutive read at clamped_rect -> settled, issue Retry (attempt 1 -> 2).
        let r1 = pm.evaluate_verify(7, t0 + Duration::from_millis(105), clamped_rect, interval);
        assert!(matches!(r1, PendingMoveOutcome::Retry { .. }));
        assert!(pm.is_pending_apply());

        // Attempt 2: while still at clamped_rect (origin of attempt 2), must Wait.
        assert_eq!(
            pm.evaluate_verify(7, t0 + Duration::from_millis(140), clamped_rect, interval),
            PendingMoveOutcome::Wait
        );
        // Attempt 2: moves to clamped_rect2 -> first read Wait, second read ClampedByApp.
        assert_eq!(
            pm.evaluate_verify(7, t0 + Duration::from_millis(175), clamped_rect2, interval),
            PendingMoveOutcome::Wait
        );
        let r2 = pm.evaluate_verify(7, t0 + Duration::from_millis(210), clamped_rect2, interval);
        assert_eq!(
            r2,
            PendingMoveOutcome::ClampedByApp {
                landed: clamped_rect2
            }
        );
    }

    #[test]
    fn pending_move_queue_serializes_and_coalesces_per_hwnd() {
        let t0 = Instant::now();
        let origin = Rect {
            x: 0,
            y: 0,
            w: 400,
            h: 400,
        };
        let r1 = Rect {
            x: 100,
            y: 0,
            w: 400,
            h: 800,
        };
        let r2 = Rect {
            x: 200,
            y: 0,
            w: 400,
            h: 800,
        };
        let r3 = Rect {
            x: 300,
            y: 0,
            w: 400,
            h: 800,
        };
        let mut q = PendingMoveQueue::new();

        // First move for hwnd 42 dispatches immediately.
        assert_eq!(
            q.enqueue(PendingMove::new(1, 42, origin, r1, r1, t0, 3))
                .map(|m| m.tx_id),
            Some(1)
        );
        assert!(q.is_in_flight(42));

        // Conflicting moves for hwnd 42 while active are queued and coalesced (latest wins).
        assert!(q
            .enqueue(PendingMove::new(2, 42, origin, r2, r2, t0, 3))
            .is_none());
        assert!(q
            .enqueue(PendingMove::new(3, 42, origin, r3, r3, t0, 3))
            .is_none());
        assert_eq!(q.active(42).map(|m| m.tx_id), Some(1));

        // Stale finish_active with wrong tx_id MUST be ignored (cannot remove active tx_id 1).
        let t_dispatch = t0 + Duration::from_millis(500);
        assert!(q
            .finish_active(42, 999, MoveCompletion::Settled, r1, t_dispatch)
            .is_none());
        assert_eq!(q.active(42).map(|m| m.tx_id), Some(1));

        // Settling active move (matching tx_id 1) promotes the latest coalesced move (tx_id 3,
        // skipping 2) and rebases its origin_visible and deadline to the dispatch time.
        let promoted = q
            .finish_active(42, 1, MoveCompletion::Settled, r1, t_dispatch)
            .expect("coalesced move should be promoted after settlement");
        assert_eq!(promoted.tx_id, 3);
        assert_eq!(promoted.desired_visible, r3);
        assert_eq!(
            promoted.phase,
            MoveAttemptPhase::PendingApply { origin_visible: r1 }
        );
        assert_eq!(
            promoted.deadline,
            t_dispatch + Duration::from_millis(DEFAULT_MOVE_DEADLINE_MS)
        );
        assert_eq!(q.active(42).map(|m| m.desired_visible), Some(r3));

        // Queue another move (tx_id 4) while tx_id 3 is active, then time out tx_id 3:
        // timeout MUST NOT promote tx_id 4 while the prior OS request may still be queued.
        assert!(q
            .enqueue(PendingMove::new(4, 42, r1, r2, r2, t_dispatch, 3))
            .is_none());
        let t_timeout = t_dispatch + Duration::from_millis(650);
        assert!(q
            .finish_active(42, 3, MoveCompletion::TimedOut, r1, t_timeout)
            .is_none());
        assert!(q.is_quarantined(42));
        assert_eq!(
            q.quarantine(42),
            Some(QuarantinedMove {
                tx_id: 3,
                desired_visible: r3,
                degraded: true,
            })
        );
        assert!(q.is_in_flight(42));
        assert!(q.active(42).is_none());

        // New enqueues while quarantined coalesce in `queued` and are NEVER dispatched yet.
        assert!(q
            .enqueue(PendingMove::new(5, 42, r1, origin, origin, t_timeout, 3))
            .is_none());
        assert!(q.active(42).is_none());

        // Stale tx_id reconciliation and unsettled observations fail closed.
        let t_reconciled = t_timeout + Duration::from_millis(200);
        assert!(q
            .reconcile_quarantined(42, 1, true, r3, t_reconciled)
            .is_none());
        assert!(q
            .reconcile_quarantined(42, 3, false, r1, t_reconciled)
            .is_none());
        assert!(q.is_quarantined(42));

        // Matching tx_id with verified full observed state clears quarantine and
        // promotes the latest coalesced move (tx_id 5) with rebased origin + deadline.
        let after_reconcile = q
            .reconcile_quarantined(42, 3, true, r3, t_reconciled)
            .expect("latest coalesced move should promote once observed state reconciles");
        assert_eq!(after_reconcile.tx_id, 5);
        assert_eq!(after_reconcile.desired_visible, origin);
        assert_eq!(
            after_reconcile.phase,
            MoveAttemptPhase::PendingApply { origin_visible: r3 }
        );
        assert_eq!(
            after_reconcile.deadline,
            t_reconciled + Duration::from_millis(DEFAULT_MOVE_DEADLINE_MS)
        );
        assert!(!q.is_quarantined(42));

        // Repeated timeout on the promoted move (tx_id 5) quarantines under tx_id 5;
        // stale tx_id 3 cannot clear it, live identity preserves it, and identity
        // loss clears it cleanly.
        let t_timeout2 = t_reconciled + Duration::from_millis(650);
        assert!(q
            .finish_active(42, 5, MoveCompletion::TimedOut, r3, t_timeout2)
            .is_none());
        assert_eq!(q.quarantine(42).map(|m| m.tx_id), Some(5));
        assert!(q
            .reconcile_quarantined(42, 3, true, origin, t_timeout2)
            .is_none());
        assert!(!q.clear_if_identity_gone(42, true));
        assert!(q.is_quarantined(42));
        assert!(q.clear_if_identity_gone(42, false));
        assert!(!q.is_quarantined(42));
        assert!(!q.is_in_flight(42));
    }
}
