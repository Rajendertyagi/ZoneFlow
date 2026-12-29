//! Authoritative runtime dock engine (Layer 3): transaction coordinator,
//! coordinated multi-dock relayout, quarantine serialization, and state types.
//!
//! Zero `unsafe` code; all Win32 operations flow through `crate::platform::win32`.

pub mod coordinator;
pub mod relayout;

#[cfg(test)]
mod tests;

use crate::core::dock::{
    DockLayoutRequest, DockReservation, DockSide, DockSlotPlacement, PendingMoveQueue,
    QuarantinedExclusion, SlotDockReservation,
};
use crate::core::engine_core::Rect;
use crate::platform::win32::WindowIdentity;
use std::collections::HashMap;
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

/// Captured pre-dock window geometry and styles for restoration on detach/shutdown.
///
/// Captured ONCE on first claim for a given HWND and preserved across rapid
/// dock/relayout/retry transitions until the window is finally restored or gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OriginalWindowState {
    pub hwnd: isize,
    pub visible_rect: Rect,
    pub was_zoomed: bool,
    pub was_iconic: bool,
    pub was_topmost: bool,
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
    pub failed_slots: Vec<String>,
}

impl ActiveRelayout {
    pub fn in_flight_reservations(&self) -> Vec<DockReservation> {
        self.planned_reservations
            .iter()
            .map(SlotDockReservation::as_reservation)
            .collect()
    }
}

/// Authoritative headless dock runtime owned by [`crate::api::state::Inner`].
#[derive(Clone, Debug, Default)]
pub struct DockRuntime {
    pub queue: PendingMoveQueue,
    pub slots: HashMap<String, ManagedSlotRuntime>,
    /// Preserved original window states keyed by HWND (captured once per managed lifecycle).
    pub original_states: HashMap<isize, OriginalWindowState>,
    /// Active coordinated multi-dock relayout, if any.
    pub active_relayout: Option<ActiveRelayout>,
    /// Last layout requests used to plan relayout (for rollback/re-solve).
    pub last_requests: Vec<DockLayoutRequest>,
    /// Next monotonic transaction ID (`1..`).
    next_tx_id: u64,
    /// Next monotonic identity epoch (`1..`) so destroyed-identity cleanup is epoch-scoped.
    next_identity_epoch: u64,
    /// Monotonic coordinated layout generation counter.
    layout_generation: u64,
    /// Next scheduled quarantine reconciliation instant (used when only quarantined HWNDs remain).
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
    /// the original pre-dock geometry and styles.
    pub fn capture_original_state_once(&mut self, state: OriginalWindowState) {
        self.original_states.entry(state.hwnd).or_insert(state);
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

    pub fn schedule_quarantine_check(&mut self, at: Instant) {
        self.next_quarantine_check_at = Some(at);
    }

    pub fn clear_quarantine_check_if_empty(&mut self) {
        if self.queue.quarantined_hwnds().is_empty() {
            self.next_quarantine_check_at = None;
        }
    }

    /// Compute a conservative [`QuarantinedExclusion`] for a slot that timed out
    /// on `side` spanning the worst-case extent of `origin` and `desired`.
    pub fn exclusion_for_timeout(
        slot_id: impl Into<String>,
        side: DockSide,
        origin: Rect,
        desired: Rect,
    ) -> QuarantinedExclusion {
        let extent_px = match side {
            DockSide::Left | DockSide::Right => origin.w.max(desired.w).max(1),
            DockSide::Top | DockSide::Bottom => origin.h.max(desired.h).max(1),
        };
        QuarantinedExclusion {
            slot_id: slot_id.into(),
            side,
            extent_px,
        }
    }
}
