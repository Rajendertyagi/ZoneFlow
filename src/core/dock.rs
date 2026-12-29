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
    /// Most recent off-target visible rect observed for the current attempt.
    /// A retry or `ClampedByApp` classification is only emitted after a second
    /// consecutive identical off-target read confirms the prior async move settled.
    pub last_landed: Option<Rect>,
}

impl PendingMove {
    pub fn new(
        tx_id: u64,
        hwnd: isize,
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
            last_landed: None,
        }
    }

    /// Evaluate a non-blocking DWM visible-frame read-back at `now`.
    ///
    /// Guarantees:
    /// - Stale `tx_id` is discarded immediately.
    /// - Once `now >= deadline`, always returns `TimedOut` (never verifies or
    ///   retries after the deadline).
    /// - Off-target reads wait until two consecutive reads match (`settled_off_target >= 2`)
    ///   before retrying or classifying the window as `ClampedByApp`, so an
    ///   in-flight async move is neither retried prematurely nor misclassified
    ///   as clamped while still moving.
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
            self.last_landed = None;
            self.stable_hits = self.stable_hits.saturating_add(1);
            if self.stable_hits >= 2 {
                return PendingMoveOutcome::Verified;
            }
            self.next_verify_at = now + verify_interval;
            return PendingMoveOutcome::Wait;
        }
        self.stable_hits = 0;
        if self.last_landed != Some(landed_visible) {
            self.last_landed = Some(landed_visible);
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
        self.last_landed = None;
        self.next_verify_at = now + verify_interval;
        PendingMoveOutcome::Retry { next_outer }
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
    fn pending_move_verifies_on_two_stable_reads() {
        let t0 = Instant::now();
        let desired = Rect {
            x: 1520,
            y: 0,
            w: 400,
            h: 1040,
        };
        let mut pm = PendingMove::new(1, 42, desired, desired, t0, 3);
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
        let desired = Rect {
            x: 1520,
            y: 0,
            w: 400,
            h: 1040,
        };
        let mut pm = PendingMove::new(1, 42, desired, desired, t0, 3);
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
    fn pending_move_waits_for_settle_before_retry_and_clamp() {
        let t0 = Instant::now();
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
        let mut pm = PendingMove::new(7, 99, desired, desired, t0, 2);
        let interval = Duration::from_millis(30);

        // Moving rect (still transitioning): must Wait, never retry prematurely.
        assert_eq!(
            pm.evaluate_verify(7, t0 + Duration::from_millis(35), mid_rect, interval),
            PendingMoveOutcome::Wait
        );
        // Changed again to clamped_rect: first read at clamped_rect -> Wait.
        assert_eq!(
            pm.evaluate_verify(7, t0 + Duration::from_millis(70), clamped_rect, interval),
            PendingMoveOutcome::Wait
        );
        // Second consecutive read at clamped_rect -> settled, issue Retry (attempt 1 -> 2).
        let r1 = pm.evaluate_verify(7, t0 + Duration::from_millis(105), clamped_rect, interval);
        assert!(matches!(r1, PendingMoveOutcome::Retry { .. }));

        // Attempt 2: first read after retry -> Wait (not falsely clamped yet).
        assert_eq!(
            pm.evaluate_verify(7, t0 + Duration::from_millis(140), clamped_rect, interval),
            PendingMoveOutcome::Wait
        );
        // Attempt 2: second settled read at clamped_rect -> ClampedByApp.
        let r2 = pm.evaluate_verify(7, t0 + Duration::from_millis(175), clamped_rect, interval);
        assert_eq!(
            r2,
            PendingMoveOutcome::ClampedByApp {
                landed: clamped_rect
            }
        );
    }
}
