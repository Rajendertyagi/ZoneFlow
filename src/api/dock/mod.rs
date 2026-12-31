//! Authoritative runtime dock engine (Layer 3): transaction coordinator,
//! coordinated multi-dock relayout, quarantine serialization, and state types.
//!
//! Zero `unsafe` code; all Win32 operations flow through `crate::platform::win32`.

pub mod coordinator;
pub mod events;
pub mod group_tx;
pub mod relayout;
pub mod shutdown;

#[cfg(test)]
mod tests;

pub use group_tx::{
    ActiveGroupTransaction, GroupTxKey, GroupTxPhase, GroupTxPlanError, GroupTxStepOutcome,
    PendingApplyAnchor, PendingApplyAnchorRemoval, RelativeOccupancyEntry, RollbackWavePlan,
    TopologySettleReason, TopologySettleState, VisibilityFollowState, VisibilityFollowToken,
    DEFAULT_TOPOLOGY_DEBOUNCE_MS,
};

use crate::core::config::{AppAnchorConfig, DockConfig, DockSlotConfig, DockTargetSpec};
use crate::core::dock::{
    combined_work_area_slots, validate_dock_reservation_set, DockLayoutRequest,
    DockReservationError, DockSide, DockSlotPlacement, OccupiedRegion, PendingMoveQueue,
    QuarantinedExclusion, SlotDockReservation,
};
use crate::core::engine_core::Rect;
use crate::platform::native::DockProducerAcks;
pub use crate::platform::win32::OriginalWindowState;
use crate::platform::win32::WindowIdentity;
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

/// Default polling interval used while reconciling quarantined windows.
pub const QUARANTINE_RECONCILE_INTERVAL: Duration = Duration::from_millis(120);
/// Self-move suppression window after a programmatic dock placement (§5.3).
pub const SELF_MOVE_SUPPRESSION_WINDOW: Duration = Duration::from_millis(150);
/// Bounded `GetGUIThreadInfo` probe interval while a docked window is in a user drag/resize.
pub const DRAG_PROBE_INTERVAL: Duration = Duration::from_millis(250);
/// UIPI fallback static-frame timeout when `GetGUIThreadInfo` is unavailable.
pub const UIPI_STATIC_FALLBACK_WINDOW: Duration = Duration::from_millis(1_500);
/// Polling interval for delayed minimize/restore state verification (§5.3).
pub const VISIBILITY_POLL_INTERVAL: Duration = Duration::from_millis(40);
/// Hard deadline for delayed minimize/restore state transitions.
pub const VISIBILITY_TRANSITION_DEADLINE: Duration = Duration::from_millis(600);
/// Bounded retry interval when `claim_dock_tentative` returns `native_mutation_in_progress`.
pub const BUSY_CLAIM_RETRY_INTERVAL: Duration = Duration::from_millis(50);
/// Hard deadline for bounded `native_mutation_in_progress` claim retries.
pub const BUSY_CLAIM_DEADLINE: Duration = Duration::from_millis(300);
/// Maximum retry attempts for a busy tentative claim.
pub const BUSY_CLAIM_MAX_ATTEMPTS: u8 = 3;
/// Default startup auto-launch/match deadline before declaring `LaunchTimedOut`.
pub const STARTUP_MATCH_DEADLINE: Duration = Duration::from_secs(10);

#[cfg(feature = "bench-counters")]
mod bench_counters {
    use std::sync::atomic::{AtomicU64, Ordering};

    static VERIFY_WAKEUPS: AtomicU64 = AtomicU64::new(0);

    pub fn inc_verify_wakeups() {
        VERIFY_WAKEUPS.fetch_add(1, Ordering::Relaxed);
    }

    pub fn verify_wakeups() -> u64 {
        VERIFY_WAKEUPS.load(Ordering::Relaxed)
    }

    pub fn reset_verify_wakeups() {
        VERIFY_WAKEUPS.store(0, Ordering::Relaxed);
    }
}

#[cfg(feature = "bench-counters")]
pub use bench_counters::{
    inc_verify_wakeups as bench_inc_verify_wakeups,
    reset_verify_wakeups as bench_reset_verify_wakeups, verify_wakeups as bench_verify_wakeups,
};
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
    Minimized,
    Ambiguous,
    CompetingSlots,
    LaunchTimedOut,
}

impl DockSlotStatus {
    pub fn to_dto(self) -> crate::core::contracts::dto::DockSlotStatusDto {
        use crate::core::contracts::dto::DockSlotStatusDto as D;
        match self {
            Self::Disabled => D::Disabled,
            Self::Watching => D::Watching,
            Self::Attached => D::Attached,
            Self::RelayoutInFlight => D::RelayoutInFlight,
            Self::Degraded => D::Degraded,
            Self::Quarantined => D::Quarantined,
            Self::Minimized => D::Minimized,
            Self::Ambiguous => D::Ambiguous,
            Self::CompetingSlots => D::CompetingSlots,
            Self::LaunchTimedOut => D::LaunchTimedOut,
        }
    }
}
/// Bounded delayed minimize/restore verification tracker for a docked slot (§5.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingVisibilityTransition {
    pub expected_iconic: bool,
    pub deadline: Instant,
    pub next_poll_at: Instant,
}

/// Bounded non-fatal retry entry queued when `Inner::claim_dock_tentative`
/// returns `Err("native_mutation_in_progress")` (§3.1).
///
/// Stores ONLY `(slot_id, target, identity)` and retry timestamps — never stale geometry
/// or pre-captured `OriginalWindowState` — so every retry re-verifies identity and target,
/// re-validates coordinated geometry/reservations, and captures fresh state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingBusyClaim {
    pub slot_id: String,
    pub target: DockTargetSpec,
    pub identity: WindowIdentity,
    pub attempts: u8,
    pub next_retry_at: Instant,
    pub deadline: Instant,
}

/// Pending asynchronous Apply settlement entry for a slot (§7.2).
///
/// Bound to both the explicit `apply_epoch` and the `originating_tx_id` so an
/// older transaction can NEVER promote a newer configuration and automatic
/// relayouts (which preserve `apply_epoch` while updating `originating_tx_id`)
/// do not drop Apply settlement.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingApplySlot {
    pub apply_epoch: u64,
    pub originating_tx_id: u64,
    pub config: DockSlotConfig,
}

/// Pending asynchronous Apply removal entry for a slot being detached/disabled (§7.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PendingApplyRemoval {
    pub apply_epoch: u64,
    pub originating_tx_id: u64,
}

/// Bounded drag-end recovery probe state for an active relative-binding `MoveSizeStart..End`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelativeMoveSizeState {
    pub binding_epoch: u64,
    pub movesize_inactive_streak: u8,
    pub movesize_last_frame: Option<Rect>,
    pub movesize_static_since: Option<Instant>,
    pub next_movesize_probe_at: Instant,
}

/// Anchor visibility intent preserved across pause (session lock / power suspend / settle).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeferredAnchorVisibility {
    Hidden,
    Shown,
}

/// Authoritative per-slot runtime tracking inside [`DockRuntime`].
#[derive(Clone, Debug, PartialEq)]
pub struct ManagedSlotRuntime {
    pub slot_id: String,
    pub side: DockSide,
    pub reserve_space: bool,
    pub status: DockSlotStatus,
    pub attached_identity: Option<WindowIdentity>,
    /// Target spec that was active when `attached_identity` was bound, so a target
    /// change during an unfinished Apply epoch always detects the mismatch and detaches
    /// the old window cleanly.
    pub bound_target: Option<DockTargetSpec>,
    pub identity_epoch: u64,
    pub last_landed_rect: Option<Rect>,
    /// Layout generation in which this slot most recently physically landed,
    /// retained until superseded by a newer verified landing, atomic commit,
    /// detach, or confirmed window disappearance.
    pub last_landed_generation: Option<u64>,
    pub last_error: Option<String>,
    /// True while the user is actively dragging or resizing this docked window.
    pub in_user_movesize: bool,
    /// Consecutive `MoveSizeProbe::Inactive` observations during drag-end recovery.
    pub movesize_inactive_streak: u8,
    /// Last observed visible rect while `in_user_movesize` (for UIPI static fallback).
    pub movesize_last_frame: Option<Rect>,
    /// Timestamp when `movesize_last_frame` stopped changing (for UIPI static fallback).
    pub movesize_static_since: Option<Instant>,
    /// Next bounded `GetGUIThreadInfo` probe instant while `in_user_movesize`.
    pub next_movesize_probe_at: Option<Instant>,
    /// Timestamp of the last programmatic dock placement (150 ms self-move suppression).
    pub last_programmatic_move_at: Option<Instant>,
    /// Delayed minimize/restore verification tracker (`40 ms` poll / `600 ms` deadline).
    pub pending_visibility: Option<PendingVisibilityTransition>,
    /// Startup auto-launch/match deadline (`10 s`); cleared on match or timeout.
    pub startup_match_deadline: Option<Instant>,
    /// Latched once a manual detach / drag-undock / toggle-off occurred; prevents
    /// `auto_reattach` from recapturing until explicit attach, re-enable, fresh launch, or restart.
    pub auto_reattach_suppressed: bool,
    /// Last floating rect captured on drag-to-undock when `remember_floating_rect` is enabled.
    pub saved_floating_rect: Option<Rect>,
    /// Candidate window identities captured when status is `Ambiguous` or `CompetingSlots`
    /// so the UI can offer inline one-click manual attachment via `DockAttachWindow`.
    pub ambiguous_candidates: Vec<WindowIdentity>,
    /// Candidate slot config captured when status is `Ambiguous` or `CompetingSlots`
    /// so manual `DockAttachWindow` can resolve ambiguity even for newly created or
    /// modified-target slots without promoting prematurely into `applied_dock_slots`.
    pub ambiguous_slot_config: Option<DockSlotConfig>,
    /// Deferred manual window attachment queued when `DockAttachWindow` is called
    /// while a previous window in this slot has an in-flight `DetachRestore`
    /// (for example during the Window Picker's "Update Target & Apply" workflow).
    /// Consumed once `DetachCompleted` settles, revalidating target, identity, and ownership.
    pub pending_manual_attach: Option<(DockTargetSpec, WindowIdentity)>,
}
impl ManagedSlotRuntime {
    pub fn new(slot_id: impl Into<String>, side: DockSide, reserve_space: bool) -> Self {
        Self {
            slot_id: slot_id.into(),
            side,
            reserve_space,
            status: DockSlotStatus::Disabled,
            attached_identity: None,
            bound_target: None,
            identity_epoch: 0,
            last_landed_rect: None,
            last_landed_generation: None,
            last_error: None,
            in_user_movesize: false,
            movesize_inactive_streak: 0,
            movesize_last_frame: None,
            movesize_static_since: None,
            next_movesize_probe_at: None,
            last_programmatic_move_at: None,
            pending_visibility: None,
            startup_match_deadline: None,
            auto_reattach_suppressed: false,
            saved_floating_rect: None,
            ambiguous_candidates: Vec::new(),
            ambiguous_slot_config: None,
            pending_manual_attach: None,
        }
    }

    pub fn attached_hwnd(&self) -> Option<isize> {
        self.attached_identity.as_ref().map(|id| id.hwnd)
    }

    pub fn clear_movesize_tracking(&mut self) {
        self.in_user_movesize = false;
        self.movesize_inactive_streak = 0;
        self.movesize_last_frame = None;
        self.movesize_static_since = None;
        self.next_movesize_probe_at = None;
    }

    /// True when this slot may participate in a coordinated relayout pass:
    /// excludes Quarantined, Minimized (so relayout never un-minimizes a
    /// user-minimized dock), and actively user-dragged slots.
    pub fn is_relayout_eligible(&self) -> bool {
        !matches!(
            self.status,
            DockSlotStatus::Quarantined | DockSlotStatus::Minimized
        ) && !self.in_user_movesize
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
    /// Settled `(apply_epoch, tx_id)` per slot in this generation for atomic Apply promotion.
    pub settled_apply_txs: HashMap<String, (u64, u64)>,
}

/// Deferred tiling operation queued while `tiling_deferred_for_relayout` is active,
/// preserving the exact semantics of the original command (`Retile` vs `Apply` vs
/// `LaunchArrange`) until safe work area is restored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeferredTilingOp {
    Retile,
    ApplyProfile { name: String, launch: bool },
}

/// Committed live window binding for a Stage 2 relative companion slot or `MakeRoomTarget` anchor.
///
/// Populated atomically on `GroupTxPhase::Committed` and retained until verified `DetachRestore`
/// settlement or `ConfirmedGoneOrReplaced`, preserving identity epoch, `OriginalWindowState`,
/// and ownership lifecycle across re-Apply, rollback, and removal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelativeBinding {
    pub owner_key: crate::core::dock::DockOwnerKey,
    pub hwnd: isize,
    pub identity_epoch: u64,
    pub identity: WindowIdentity,
}

/// Authoritative headless dock runtime owned by [`crate::api::state::Inner`].
///
/// Single source of truth for transactions, slot lifecycles, captured Win32
/// [`OriginalWindowState`]s, committed reservations, cross-generation in-flight
/// reservations, quarantined exclusions, pending restore exclusions, and
/// tiling-deferral state.
/// Verified 5-field topmost-clear intent queued on immediate undock (drag-away or
/// external maximize) so `HWND_NOTOPMOST` always goes through full identity
/// verification and `PendingMoveQueue` transaction settlement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingTopmostClear {
    pub slot_id: String,
    pub identity: WindowIdentity,
    pub identity_epoch: u64,
}

#[derive(Clone, Debug, Default)]
pub struct DockRuntime {
    pub queue: PendingMoveQueue,
    pub slots: HashMap<String, ManagedSlotRuntime>,
    /// Preserved pre-dock Win32 window state keyed by `(hwnd, identity_epoch)`
    /// (captured ONCE per managed window identity so recycled HWNDs always
    /// capture their own state without overwriting or inheriting a prior window's).
    pub original_states: HashMap<(isize, u64), OriginalWindowState>,
    /// Authoritative committed slot reservations (mutated ONLY via atomic replacement).
    pub committed_reservations: Vec<SlotDockReservation>,
    /// Unresolved in-flight reservations preserved per layout generation until
    /// atomic commitment, rollback/restore transfer, or `ConfirmedGoneOrReplaced`.
    pub in_flight_by_gen: BTreeMap<u64, Vec<SlotDockReservation>>,
    /// Exact observed occupied edge strips of slots that are currently quarantined,
    /// undergoing unverified `DetachRestore`/`RollbackRestore`, or awaiting
    /// reconcile relayout — preserved until atomic commit, verified restoration,
    /// or `ConfirmedGoneOrReplaced`.
    pub occupied_exclusions: BTreeMap<String, QuarantinedExclusion>,
    /// Preserved `(slot_id, WindowIdentity)` for active/queued/quarantined transactions
    /// keyed by `(hwnd, identity_epoch)` so rapid reattachment or epoch transitions
    /// never lose identity verification or slot attribution for still-active prior moves.
    pub transaction_identities: HashMap<(isize, u64), (String, WindowIdentity)>,
    /// True when the un-clamped `(committed + all in_flight + occupied_exclusions)`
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
    /// Out-of-band native dock sync dirty flag (hooks, tracked HWNDs, show watch).
    pub native_state_dirty: bool,
    /// Monotonic native dock state generation published to `NativeQueue`.
    pub native_state_gen: u64,
    /// Highest processed dock producer batch generations awaiting publication.
    pub pending_acks: DockProducerAcks,
    /// True when `pending_acks` has advanced since the last native publication.
    pub acks_dirty: bool,
    /// Monotonic Apply epoch incremented ONLY on explicit Apply or disk reload
    /// (never on automatic relayouts).
    pub apply_epoch: u64,
    /// Authoritative applied global dock settings (separate from Draft and Saved).
    pub applied_dock_global: DockConfig,
    /// Authoritative applied per-slot dock configs promoted only on verified settlement.
    pub applied_dock_slots: BTreeMap<String, DockSlotConfig>,
    /// Pending Apply slot configs awaiting transaction settlement (`(apply_epoch, tx_id)`).
    pub pending_apply_slots: BTreeMap<String, PendingApplySlot>,
    /// Pending Apply slot removals awaiting restore settlement (`(apply_epoch, tx_id)`).
    pub pending_apply_removals: BTreeMap<String, PendingApplyRemoval>,
    /// Settled `(apply_epoch, tx_id)` per slot awaiting atomic reservation commit for a generation.
    pub ready_apply_txs: BTreeMap<u64, HashMap<String, (u64, u64)>>,
    /// Bounded non-fatal retries for `claim_dock_tentative` busy collisions.
    pub busy_claims: Vec<PendingBusyClaim>,
    /// True when a dock event command mutated visible dock runtime state and
    /// the worker should broadcast `state-changed` SSE after the command settles.
    pub sse_state_dirty: bool,
    /// Last settled `effective_work_area` observed for `auto_retile_on_dock_change`
    /// so retile fires once per settled work-area transition rather than comparing
    /// against an already-shrunk in-flight reservation.
    pub last_retiled_effective_area: Option<Rect>,
    /// HWNDs whose `WS_EX_TOPMOST` must be cleared asynchronously after an
    /// immediate undock (drag-to-undock or external maximize) of an
    /// `always_on_top` slot whose original window was not topmost.
    /// Verified 5-field topmost-clear intents queued by drag-undock or external maximize
    /// when a slot had `always_on_top == true` and was not originally topmost.
    /// Drained by `coordinator::flush_pending_topmost_clears` so every `HWND_NOTOPMOST`
    /// goes through full identity verification and `PendingMoveQueue` settlement.
    pub pending_topmost_clears: Vec<PendingTopmostClear>,
    /// True only while initial startup dock scanning/launching is in progress,
    /// keeping `EVENT_OBJECT_SHOW` armed before startup launches without leaving
    /// startup-only slots permanently watching after startup completes.
    startup_scan_active: bool,
    /// Runtime-only global dock enable override set by `DockToggleAll` (tray/hotkey/GUI).
    /// Isolated from Draft, Saved, and Applied; cleared on explicit Apply or Reload.
    pub runtime_enabled_override: Option<bool>,
    /// Runtime-only per-slot enable overrides set by `DockToggleSlot` (tray/hotkey/GUI).
    /// Isolated from Draft, Saved, and Applied; cleared on explicit Apply or Reload.
    pub runtime_slot_enabled_overrides: HashMap<String, bool>,
    /// Authoritative committed per-anchor configs promoted only on verified settlement (WP-3).
    pub applied_dock_anchors: BTreeMap<String, AppAnchorConfig>,
    /// Pending Apply anchor configs awaiting transaction settlement (`(apply_epoch, tx_id)`).
    pub pending_apply_anchors: BTreeMap<String, PendingApplyAnchor>,
    /// Pending Apply anchor removals awaiting detach/restore settlement (`(apply_epoch, tx_id)`).
    pub pending_apply_anchor_removals: BTreeMap<String, PendingApplyAnchorRemoval>,
    /// Active bounded dependency-ordered group transactions keyed by `group_id`.
    pub active_group_transactions: HashMap<String, ActiveGroupTransaction>,
    /// Multi-monitor occupied rects of committed, in-flight, and quarantined relative docks
    /// (preserves prior committed rects until verified settlement and retains quarantined rects
    /// across rollback; primary-monitor entries participate in bidirectional `ScreenEdge` gating).
    pub relative_occupancy: BTreeMap<String, RelativeOccupancyEntry>,
    /// Committed outer `accepted_envelope` per `MakeRoom` anchor ID (updated atomically
    /// only on verified `GroupTxPhase::Committed` so re-applying never re-shrinks an
    /// already-shrunk live target interior).
    pub make_room_accepted_envelopes: BTreeMap<String, Rect>,
    /// Committed live window bindings for Stage 2 relative companion slots and `MakeRoomTarget`
    /// anchors, keyed by slot ID or anchor ID. Retained until verified `DetachRestore` or
    /// `ConfirmedGoneOrReplaced` so re-Apply preserves `OriginalWindowState` and removals
    /// restore before releasing ownership.
    pub relative_bindings: BTreeMap<String, RelativeBinding>,
    /// Staged `Observe` anchor bindings awaiting transaction commit (`GroupTxPhase::Committed`)
    /// so `take_pending_native_sync` registers them as `TrackedRole::AnchorObserve` without
    /// ever claiming them in `DockOwnershipRegistry`.
    pub pending_observe_bindings: HashMap<String, RelativeBinding>,
    /// Cached monitor topology snapshot refreshed on topology settle / first miss so
    /// geometry and lifecycle reconciliations do not call `EnumDisplayMonitors` repeatedly.
    pub cached_monitors: Vec<crate::core::dock::MonitorInfo>,
    /// Identity- & transaction-scoped visibility-follow tokens keyed by companion `slot_id`.
    pub visibility_tokens: HashMap<String, VisibilityFollowToken>,
    /// Newly enqueued visibility-follow moves (`MinimizeFollow` / `RestoreFollow`) waiting
    /// to be dispatched by `handle_dock_lifecycle_cmd` on the current worker tick.
    pub pending_visibility_dispatches: Vec<crate::core::dock::PendingMove>,
    /// Last-event-wins anchor visibility intent received while dispatch was paused
    /// (session lock / power suspend / topology settle), reconciled once dispatch resumes.
    pub deferred_anchor_visibility: HashMap<String, DeferredAnchorVisibility>,
    /// HWNDs of Stage 2 relative bindings currently inside a user `MoveSizeStart..MoveSizeEnd`
    /// drag/resize, with bounded drag-end recovery probe state, suspending automatic relative
    /// relayout until the drag finishes or recovers.
    pub active_relative_movesize_hwnds: HashMap<isize, RelativeMoveSizeState>,
    /// Proposed relative drag geometries staged until the verifying group transaction commits.
    pub pending_relative_geometry_saves: HashMap<String, crate::core::config::RelativeGeometry>,
    /// Verified relative drag geometries promoted on `GroupTxPhase::Committed`, drained by the
    /// worker to persist via `save_relative_geometry_only`.
    pub committed_relative_geometry_saves: Vec<(String, crate::core::config::RelativeGeometry)>,
    /// Proposed `MakeRoom` outer `accepted_envelope` updates from anchor drags, staged until
    /// `reconcile_relative_groups_for_config_with_native_gate` validates and commits via `ActiveGroupTransaction`.
    pub pending_make_room_envelopes: HashMap<String, Rect>,
    /// Per-slot `anchor_visibility_gen` manual override guard so ZoneFlow never fights user hides/restores.
    pub manual_visibility_overrides: HashMap<String, u64>,
    /// Monotonic visibility generation per anchor/slot for manual override scoping.
    pub anchor_visibility_gens: HashMap<String, u64>,
    /// Independent power-suspend state (`PBT_APMSUSPEND` / `PBT_APMRESUME*`).
    pub system_suspended: bool,
    /// Independent session-lock state (`WTS_SESSION_LOCK` / `WTS_SESSION_UNLOCK`).
    pub session_locked: bool,
    /// One-shot bounded topology settle debounce (`300 ms`); `None` when idle/disarmed.
    pub topology_settling: Option<TopologySettleState>,
    /// Monotonic topology generation incremented when `topology_settling` fires.
    pub topology_gen: u64,
    /// Non-fatal diagnostic flag set if `WTSRegisterSessionNotification` fails.
    pub wts_session_notification_degraded: bool,
    /// Runtime-only user-selected 5-field identities for manual Relative companion
    /// ambiguity resolution (`DockAttachWindow`). Never persisted to disk; retained
    /// across temporary `QueryFailure` and cleared on `ConfirmedGoneOrReplaced`,
    /// explicit detach/release, or target/config change.
    pub manual_relative_companion_identities: HashMap<String, (DockTargetSpec, WindowIdentity)>,
    /// Runtime-only user-selected 5-field identities for manual App Anchor ambiguity
    /// resolution (`DockAttachAnchor`). Never persisted to disk; retained across
    /// temporary `QueryFailure` and cleared on `ConfirmedGoneOrReplaced`, explicit
    /// detach/release, or matcher/config change.
    pub manual_anchor_identities:
        HashMap<String, (crate::core::config::DockAnchorTargetSpec, WindowIdentity)>,
    /// Live candidate identities captured when an `AppAnchorConfig` matches `>= 2` windows.
    pub anchor_ambiguous_candidates: HashMap<String, Vec<WindowIdentity>>,
    /// Last group/anchor error per `anchor_id` projected into `DockAnchorRuntimeDto`.
    pub anchor_last_errors: HashMap<String, String>,
    /// Last resolved monitor display name (`szDevice`) per `anchor_id`.
    pub anchor_resolved_monitors: HashMap<String, String>,
    /// Last resolved monitor display name (`szDevice`) per Relative `slot_id`.
    pub relative_slot_resolved_monitors: HashMap<String, String>,
    /// Last observed visible rect per bound `anchor_id` (for pure-solver UI preview).
    pub anchor_observed_rects: HashMap<String, Rect>,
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

    pub fn set_startup_scan_active(&mut self, active: bool) {
        if self.startup_scan_active != active {
            self.startup_scan_active = active;
            self.native_state_dirty = true;
        }
    }

    /// Clear all runtime-only toggle overrides (called on explicit Apply or Reload).
    pub fn clear_runtime_overrides(&mut self) {
        if self.runtime_enabled_override.is_some()
            || !self.runtime_slot_enabled_overrides.is_empty()
        {
            self.runtime_enabled_override = None;
            self.runtime_slot_enabled_overrides.clear();
            self.native_state_dirty = true;
        }
    }

    /// Clear any runtime-only manual disambiguation identities whose slot/anchor
    /// was removed or whose target/matcher changed in `next_dock`.
    pub fn prune_manual_identities_for_config(&mut self, next_dock: &DockConfig) {
        self.manual_relative_companion_identities
            .retain(|slot_id, (saved_target, _)| {
                next_dock
                    .slots
                    .iter()
                    .find(|s| s.id == *slot_id && s.enabled && !s.is_screen_edge())
                    .is_some_and(|s| s.target == *saved_target)
            });
        self.manual_anchor_identities
            .retain(|anchor_id, (saved_matcher, _)| {
                next_dock
                    .app_anchors
                    .iter()
                    .find(|a| a.id == *anchor_id)
                    .is_some_and(|a| a.matcher == *saved_matcher)
            });
        self.anchor_ambiguous_candidates
            .retain(|anchor_id, _| next_dock.app_anchors.iter().any(|a| a.id == *anchor_id));
        self.anchor_last_errors
            .retain(|anchor_id, _| next_dock.app_anchors.iter().any(|a| a.id == *anchor_id));
        self.anchor_resolved_monitors
            .retain(|anchor_id, _| next_dock.app_anchors.iter().any(|a| a.id == *anchor_id));
        self.anchor_observed_rects
            .retain(|anchor_id, _| next_dock.app_anchors.iter().any(|a| a.id == *anchor_id));
    }

    pub fn mark_sse_state_dirty(&mut self) {
        self.sse_state_dirty = true;
    }

    pub fn take_sse_state_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.sse_state_dirty, false)
    }

    pub fn push_pending_topmost_clear(&mut self, clear: PendingTopmostClear) {
        if !self.pending_topmost_clears.iter().any(|c| {
            c.identity.hwnd == clear.identity.hwnd && c.identity_epoch == clear.identity_epoch
        }) {
            self.pending_topmost_clears.push(clear);
        }
    }

    pub fn take_pending_topmost_clears(&mut self) -> Vec<PendingTopmostClear> {
        std::mem::take(&mut self.pending_topmost_clears)
    }

    /// Update `last_requests` for `slot_id` with a newly learned drag thickness
    /// (clamped to `[min_px, max_px]`) so subsequent relayouts preserve the size.
    pub fn update_slot_requested_px(&mut self, slot_id: &str, landed_px: i32) {
        if let Some(req) = self.last_requests.iter_mut().find(|r| r.slot_id == slot_id) {
            let min_p = req.min_px.max(1);
            let max_p = req.max_px.max(min_p);
            req.requested_px = landed_px.clamp(min_p, max_p);
        }
    }

    /// Ensure `self.slots` and `self.last_requests` contain an entry for `slot_cfg`
    /// and return its initial strip rect along `slot_cfg.side` of `raw_work_area`
    /// (never the full `raw_work_area`).
    pub fn ensure_slot_and_request(&mut self, slot_cfg: &DockSlotConfig, raw: Rect) -> Rect {
        let entry = self.slots.entry(slot_cfg.id.clone()).or_insert_with(|| {
            ManagedSlotRuntime::new(slot_cfg.id.clone(), slot_cfg.side, slot_cfg.reserve_space)
        });
        entry.side = slot_cfg.side;
        entry.reserve_space = slot_cfg.reserve_space;

        if !slot_cfg.is_screen_edge() {
            self.last_requests.retain(|r| r.slot_id != slot_cfg.id);
            return Rect::default();
        }

        let req = Self::build_layout_request(slot_cfg, raw);
        let thickness = req.requested_px;
        if let Some(existing) = self
            .last_requests
            .iter_mut()
            .find(|r| r.slot_id == slot_cfg.id)
        {
            *existing = req;
        } else {
            self.last_requests.push(req);
        }
        match slot_cfg.side {
            DockSide::Left => Rect {
                x: raw.x,
                y: raw.y,
                w: thickness,
                h: raw.h,
            },
            DockSide::Right => Rect {
                x: raw.x + raw.w - thickness,
                y: raw.y,
                w: thickness,
                h: raw.h,
            },
            DockSide::Top => Rect {
                x: raw.x,
                y: raw.y,
                w: raw.w,
                h: thickness,
            },
            DockSide::Bottom => Rect {
                x: raw.x,
                y: raw.y + raw.h - thickness,
                w: raw.w,
                h: thickness,
            },
        }
    }

    /// Build a canonical [`DockLayoutRequest`] from `slot_cfg` for `raw` work area.
    pub fn build_layout_request(slot_cfg: &DockSlotConfig, raw: Rect) -> DockLayoutRequest {
        let axis_span = match slot_cfg.side {
            DockSide::Left | DockSide::Right => raw.w,
            DockSide::Top | DockSide::Bottom => raw.h,
        };
        let thickness = slot_cfg.resolved_px(axis_span).min(axis_span.max(1));
        let min_px = slot_cfg.min_size_px.clamp(120, 1200);
        DockLayoutRequest {
            slot_id: slot_cfg.id.clone(),
            side: slot_cfg.side,
            requested_px: thickness,
            min_px,
            max_px: slot_cfg.max_size_px.clamp(min_px, 1600),
            gap_px: slot_cfg.gap_px.clamp(0, 32),
            reserve_space: slot_cfg.reserve_space,
            is_percent: slot_cfg.size_unit == crate::core::config::DockSizeUnit::Percent,
            allow_min_size_expand: slot_cfg.allow_min_size_expand,
        }
    }

    /// Recompute `last_requests` for all enabled slots against the current `raw`
    /// work area (so `Percent` slots resize accurately on monitor / taskbar changes),
    /// preserving current-epoch pending Apply slot configs over settled `applied_dock_slots`
    /// and excluding current-epoch pending Apply removals.
    pub fn refresh_slot_requests_for_work_area(&mut self, dock_cfg: &DockConfig, raw: Rect) {
        let cur_epoch = self.apply_epoch;
        let mut effective_slots: BTreeMap<String, DockSlotConfig> = BTreeMap::new();
        if dock_cfg.enabled {
            for slot_cfg in &dock_cfg.slots {
                if slot_cfg.enabled {
                    effective_slots.insert(slot_cfg.id.clone(), slot_cfg.clone());
                }
            }
        }
        for (sid, pending) in &self.pending_apply_slots {
            if pending.apply_epoch > 0 && pending.apply_epoch == cur_epoch && pending.config.enabled
            {
                effective_slots.insert(sid.clone(), pending.config.clone());
            }
        }
        for (sid, removal) in &self.pending_apply_removals {
            if removal.apply_epoch > 0 && removal.apply_epoch == cur_epoch {
                effective_slots.remove(sid);
            }
        }
        for (sid, slot_cfg) in effective_slots {
            if self.slots.contains_key(&sid) {
                if slot_cfg.is_screen_edge() {
                    let _ = self.ensure_slot_and_request(&slot_cfg, raw);
                } else {
                    self.last_requests.retain(|r| r.slot_id != sid);
                }
            }
        }
    }

    /// Authoritative filter selecting only requests for slots that currently
    /// hold a live, non-restoring, non-quarantined, relayout-eligible window
    /// without an unresolved occupied exclusion. Shared by both
    /// [`validate_candidate_slot_attach`] and `plan_and_dispatch_relayout`.
    pub fn relayout_eligible_requests(
        &self,
        requests: &[DockLayoutRequest],
    ) -> Vec<DockLayoutRequest> {
        requests
            .iter()
            .filter(|r| {
                self.slots.get(&r.slot_id).is_some_and(|s| {
                    s.attached_hwnd().is_some_and(|h| {
                        !self.is_hwnd_restoring(h) && self.queue.quarantine(h).is_none()
                    }) && s.is_relayout_eligible()
                }) && !self.occupied_exclusions.contains_key(&r.slot_id)
            })
            .cloned()
            .collect()
    }

    /// Validate that attaching `slot_cfg` produces a valid, non-shed coordinated dock
    /// geometry and valid reservation set against all currently relayout-eligible
    /// attached slots and active exclusions BEFORE any window is claimed or moved.
    pub fn validate_candidate_slot_attach(
        &self,
        slot_cfg: &DockSlotConfig,
        raw: Rect,
    ) -> Result<Rect, String> {
        if !slot_cfg.is_screen_edge() {
            return Err("relative_slot_cannot_use_screen_edge_path".into());
        }
        if self.occupied_exclusions.contains_key(&slot_cfg.id)
            || self
                .slots
                .get(&slot_cfg.id)
                .is_some_and(|s| s.status == DockSlotStatus::Quarantined)
        {
            return Err("dock_slot_quarantined_or_excluded".into());
        }
        let mut candidate_requests = self.relayout_eligible_requests(&self.last_requests);
        let req = Self::build_layout_request(slot_cfg, raw);
        if let Some(existing) = candidate_requests
            .iter_mut()
            .find(|r| r.slot_id == slot_cfg.id)
        {
            *existing = req;
        } else {
            candidate_requests.push(req);
        }
        let exclusions = self.active_exclusions_vec();
        let solved = crate::core::dock::solve_dock_layout(raw, &candidate_requests, &exclusions)
            .map_err(|e| format!("dock_layout_invalid: {e:?}"))?;
        if solved
            .detached_for_display_shrink
            .iter()
            .any(|id| id == &slot_cfg.id)
        {
            return Err("dock_slot_shed_by_solver".into());
        }
        let placement = solved
            .placements
            .iter()
            .find(|p| p.slot_id == slot_cfg.id)
            .ok_or_else(|| "dock_slot_missing_from_solution".to_string())?;
        let reservation_entries: Vec<(SlotDockReservation, Rect)> = solved
            .reservations
            .iter()
            .filter_map(|res| {
                solved
                    .placements
                    .iter()
                    .find(|p| p.slot_id == res.slot_id)
                    .map(|p| (res.clone(), p.rect))
            })
            .collect();
        if let Err(e) = validate_dock_reservation_set(raw, &reservation_entries, &exclusions) {
            return Err(format!("dock_reservation_invalid: {e:?}"));
        }
        Ok(placement.rect)
    }
    pub fn begin_shutdown(&mut self) {
        self.shutting_down = true;
        // Shutdown reconciliation: drop all queued intents, deferred tiling,
        // startup deadlines, visibility polls, drag probes, and busy retries
        // immediately so nothing can promote or mutate during teardown (§7.3).
        self.queue.clear_all_queued();
        self.deferred_tiling_op = None;
        self.busy_claims.clear();
        self.pending_apply_slots.clear();
        self.pending_apply_removals.clear();
        self.pending_apply_anchors.clear();
        self.pending_apply_anchor_removals.clear();
        self.ready_apply_txs.clear();
        self.pending_visibility_dispatches.clear();
        self.deferred_anchor_visibility.clear();
        self.active_relative_movesize_hwnds.clear();
        self.pending_relative_geometry_saves.clear();
        self.committed_relative_geometry_saves.clear();
        self.pending_make_room_envelopes.clear();
        self.topology_settling = None;
        for slot in self.slots.values_mut() {
            slot.clear_movesize_tracking();
            slot.pending_visibility = None;
            slot.startup_match_deadline = None;
        }
        self.native_state_dirty = true;
    }

    /// Increment the explicit Apply epoch (called ONLY on explicit Apply or
    /// disk reload — never on automatic G -> G+1 relayouts).
    pub fn bump_apply_epoch(&mut self) -> u64 {
        self.apply_epoch = self.apply_epoch.saturating_add(1).max(1);
        self.apply_epoch
    }

    pub fn apply_epoch(&self) -> u64 {
        self.apply_epoch
    }

    /// Returns `apply_epoch` ONLY while at least one slot or anchor still has a pending Apply
    /// awaiting verified settlement; returns `0` in steady state.
    pub fn active_apply_epoch(&self) -> u64 {
        if !self.pending_apply_slots.is_empty() || !self.pending_apply_anchors.is_empty() {
            self.apply_epoch
        } else {
            0
        }
    }

    /// Compute the current live ScreenEdge occupied regions from committed reservations,
    /// in-flight relayout reservations, and quarantined exclusions on `primary_raw_work_area`.
    pub fn current_screen_edge_occupied_regions(
        &self,
        primary_raw_work_area: Option<Rect>,
    ) -> Vec<crate::core::dock::OccupiedRegion> {
        let edge_strip_rect = |side: DockSide, extent_px: i32| -> Option<Rect> {
            let wa = primary_raw_work_area?;
            let ext = extent_px.max(0);
            if ext == 0 {
                return None;
            }
            Some(match side {
                DockSide::Left => Rect {
                    x: wa.x,
                    y: wa.y,
                    w: ext,
                    h: wa.h,
                },
                DockSide::Right => Rect {
                    x: wa.x.saturating_add(wa.w).saturating_sub(ext),
                    y: wa.y,
                    w: ext,
                    h: wa.h,
                },
                DockSide::Top => Rect {
                    x: wa.x,
                    y: wa.y,
                    w: wa.w,
                    h: ext,
                },
                DockSide::Bottom => Rect {
                    x: wa.x,
                    y: wa.y.saturating_add(wa.h).saturating_sub(ext),
                    w: wa.w,
                    h: ext,
                },
            })
        };

        self.committed_reservations
            .iter()
            .filter_map(|r| {
                let rect = self
                    .slots
                    .get(&r.slot_id)
                    .and_then(|s| s.last_landed_rect)
                    .or_else(|| edge_strip_rect(r.side, r.extent_px))?;
                Some(crate::core::dock::OccupiedRegion {
                    owner_id: r.slot_id.clone(),
                    rect,
                    allow_overlap: false,
                })
            })
            .chain(
                self.in_flight_by_gen
                    .values()
                    .flat_map(|list| list.iter())
                    .filter_map(|r| {
                        let rect = edge_strip_rect(r.side, r.extent_px)?;
                        Some(crate::core::dock::OccupiedRegion {
                            owner_id: r.slot_id.clone(),
                            rect,
                            allow_overlap: false,
                        })
                    }),
            )
            .chain(self.occupied_exclusions.iter().filter_map(|(sid, ex)| {
                let rect = edge_strip_rect(ex.side, ex.extent_px)?;
                Some(crate::core::dock::OccupiedRegion {
                    owner_id: sid.clone(),
                    rect,
                    allow_overlap: false,
                })
            }))
            .collect()
    }
    /// Update `originating_tx_id` for a pending Apply slot or removal ONLY when
    /// it belongs to the same `apply_epoch` (preserving Apply settlement across
    /// automatic relayouts without letting an older epoch overwrite a newer one).
    pub fn update_pending_apply_tx_for_epoch(
        &mut self,
        slot_id: &str,
        apply_epoch: u64,
        new_tx_id: u64,
    ) {
        if apply_epoch == 0 {
            return;
        }
        if let Some(entry) = self.pending_apply_slots.get_mut(slot_id) {
            if entry.apply_epoch == apply_epoch {
                entry.originating_tx_id = new_tx_id;
            }
        }
        if let Some(entry) = self.pending_apply_removals.get_mut(slot_id) {
            if entry.apply_epoch == apply_epoch {
                entry.originating_tx_id = new_tx_id;
            }
        }
    }

    /// Promote a pending Apply slot into `applied_dock_slots` ONLY if both
    /// `apply_epoch` (matching current `self.apply_epoch`) and `originating_tx_id`
    /// match verbatim (§7.2).
    pub fn settle_pending_apply_slot(
        &mut self,
        slot_id: &str,
        apply_epoch: u64,
        tx_id: u64,
    ) -> bool {
        if apply_epoch == 0 || apply_epoch != self.apply_epoch {
            return false;
        }
        let matches = self
            .pending_apply_slots
            .get(slot_id)
            .is_some_and(|e| e.apply_epoch == apply_epoch && e.originating_tx_id == tx_id);
        if !matches {
            return false;
        }
        if let Some(entry) = self.pending_apply_slots.remove(slot_id) {
            self.applied_dock_slots
                .insert(slot_id.to_string(), entry.config);
            return true;
        }
        false
    }

    /// Remove a pending Apply slot from `applied_dock_slots` ONLY if both
    /// `apply_epoch` (matching current `self.apply_epoch`) and `originating_tx_id`
    /// match verbatim (§7.2).
    pub fn settle_pending_apply_removal(
        &mut self,
        slot_id: &str,
        apply_epoch: u64,
        tx_id: u64,
    ) -> bool {
        if apply_epoch == 0 || apply_epoch != self.apply_epoch {
            return false;
        }
        let matches = self
            .pending_apply_removals
            .get(slot_id)
            .is_some_and(|e| e.apply_epoch == apply_epoch && e.originating_tx_id == tx_id);
        if !matches {
            return false;
        }
        self.pending_apply_removals.remove(slot_id);
        self.applied_dock_slots.remove(slot_id);
        true
    }

    /// Clear a failed/quarantined pending Apply entry for `(slot_id, apply_epoch, tx_id)`
    /// while retaining the prior `applied_dock_slots` entry unchanged (§7.2).
    pub fn fail_pending_apply_slot(&mut self, slot_id: &str, apply_epoch: u64, tx_id: u64) {
        if apply_epoch == 0 {
            return;
        }
        let matches_slot = self
            .pending_apply_slots
            .get(slot_id)
            .is_some_and(|e| e.apply_epoch == apply_epoch && e.originating_tx_id == tx_id);
        if matches_slot {
            self.pending_apply_slots.remove(slot_id);
        }
        let matches_removal = self
            .pending_apply_removals
            .get(slot_id)
            .is_some_and(|e| e.apply_epoch == apply_epoch && e.originating_tx_id == tx_id);
        if matches_removal {
            self.pending_apply_removals.remove(slot_id);
        }
    }

    /// Update `originating_tx_id` for a pending Apply anchor or removal ONLY when it belongs
    /// to the same `apply_epoch`.
    pub fn update_pending_apply_anchor_tx_for_epoch(
        &mut self,
        anchor_id: &str,
        apply_epoch: u64,
        new_tx_id: u64,
    ) {
        if apply_epoch == 0 {
            return;
        }
        if let Some(entry) = self.pending_apply_anchors.get_mut(anchor_id) {
            if entry.apply_epoch == apply_epoch {
                entry.originating_tx_id = new_tx_id;
            }
        }
        if let Some(entry) = self.pending_apply_anchor_removals.get_mut(anchor_id) {
            if entry.apply_epoch == apply_epoch {
                entry.originating_tx_id = new_tx_id;
            }
        }
    }

    /// Promote a pending Apply anchor into `applied_dock_anchors` ONLY if both
    /// `apply_epoch` (matching current `self.apply_epoch`) and `originating_tx_id` match verbatim.
    pub fn settle_pending_apply_anchor(
        &mut self,
        anchor_id: &str,
        apply_epoch: u64,
        tx_id: u64,
    ) -> bool {
        if apply_epoch == 0 || apply_epoch != self.apply_epoch {
            return false;
        }
        let matches = self
            .pending_apply_anchors
            .get(anchor_id)
            .is_some_and(|e| e.apply_epoch == apply_epoch && e.originating_tx_id == tx_id);
        if !matches {
            return false;
        }
        if let Some(entry) = self.pending_apply_anchors.remove(anchor_id) {
            self.applied_dock_anchors
                .insert(anchor_id.to_string(), entry.config);
            return true;
        }
        false
    }

    /// Remove a pending Apply anchor from `applied_dock_anchors` ONLY if both
    /// `apply_epoch` (matching current `self.apply_epoch`) and `originating_tx_id` match verbatim.
    pub fn settle_pending_apply_anchor_removal(
        &mut self,
        anchor_id: &str,
        apply_epoch: u64,
        tx_id: u64,
    ) -> bool {
        if apply_epoch == 0 || apply_epoch != self.apply_epoch {
            return false;
        }
        let matches = self
            .pending_apply_anchor_removals
            .get(anchor_id)
            .is_some_and(|e| e.apply_epoch == apply_epoch && e.originating_tx_id == tx_id);
        if !matches {
            return false;
        }
        self.pending_apply_anchor_removals.remove(anchor_id);
        self.applied_dock_anchors.remove(anchor_id);
        true
    }

    /// Clear a failed/quarantined pending Apply anchor entry for `(anchor_id, apply_epoch, tx_id)`
    /// while retaining any prior `applied_dock_anchors` entry unchanged.
    pub fn fail_pending_apply_anchor(&mut self, anchor_id: &str, apply_epoch: u64, tx_id: u64) {
        if apply_epoch == 0 {
            return;
        }
        let matches_anchor = self
            .pending_apply_anchors
            .get(anchor_id)
            .is_some_and(|e| e.apply_epoch == apply_epoch && e.originating_tx_id == tx_id);
        if matches_anchor {
            self.pending_apply_anchors.remove(anchor_id);
        }
        let matches_removal = self
            .pending_apply_anchor_removals
            .get(anchor_id)
            .is_some_and(|e| e.apply_epoch == apply_epoch && e.originating_tx_id == tx_id);
        if matches_removal {
            self.pending_apply_anchor_removals.remove(anchor_id);
        }
    }

    /// True while dock/reconcile dispatches must be paused (independent suspend, session lock,
    /// or bounded one-shot topology settle debounce).
    pub fn is_dispatch_paused(&self) -> bool {
        self.system_suspended || self.session_locked || self.topology_settling.is_some()
    }

    /// Preserve dispatch intent for any newly enqueued visibility-follow moves that have not
    /// been dispatched yet when dispatch transitions to paused (`SessionLock`, `PowerSuspend`,
    /// or `TopologySettling`). Reverts the undispatched queue entry and token state cleanly,
    /// and records `DeferredAnchorVisibility` so `reconcile_deferred_anchor_visibility`
    /// re-verifies fresh 5-field identity and dispatches once pause clears.
    pub fn defer_undispatched_visibility_moves_on_pause(&mut self) -> bool {
        if self.pending_visibility_dispatches.is_empty() {
            return false;
        }
        let undispatched = std::mem::take(&mut self.pending_visibility_dispatches);
        let mut deferred_any = false;
        for mv in undispatched {
            let matching_slot = self
                .visibility_tokens
                .iter()
                .find(|(_, tok)| {
                    tok.hwnd == mv.hwnd
                        && tok.identity_epoch == mv.identity_epoch
                        && tok.follow_tx_id == mv.tx_id
                })
                .map(|(sid, tok)| (sid.clone(), tok.clone()));

            if let Some((slot_id, tok)) = matching_slot {
                let intent = match mv.kind {
                    crate::core::dock::MoveKind::MinimizeFollow => DeferredAnchorVisibility::Hidden,
                    crate::core::dock::MoveKind::RestoreFollow => DeferredAnchorVisibility::Shown,
                    _ => continue,
                };
                self.deferred_anchor_visibility
                    .insert(tok.anchor_id.clone(), intent);
                self.queue.clear_for_tx(mv.hwnd, mv.tx_id);
                match tok.state {
                    VisibilityFollowState::Minimizing
                    | VisibilityFollowState::CancellingMinimize { .. } => {
                        self.visibility_tokens.remove(&slot_id);
                    }
                    VisibilityFollowState::Restoring
                    | VisibilityFollowState::CancellingRestore { .. } => {
                        if let Some(t) = self.visibility_tokens.get_mut(&slot_id) {
                            t.state = VisibilityFollowState::MinimizedByZoneFlow;
                        }
                    }
                    VisibilityFollowState::MinimizedByZoneFlow => {}
                }
                deferred_any = true;
            } else {
                self.queue.clear_for_tx(mv.hwnd, mv.tx_id);
            }
        }
        deferred_any
    }

    /// Handle `PBT_APMSUSPEND`: pauses dispatch without dropping ownership or committed state.
    pub fn on_power_suspend(&mut self) {
        self.system_suspended = true;
        self.defer_undispatched_visibility_moves_on_pause();
    }

    /// Handle `PBT_APMRESUMEAUTOMATIC`: clears `system_suspended` ONLY (NEVER clears
    /// `session_locked`), and arms the one-shot `300 ms` topology settle debounce.
    pub fn on_power_resume_automatic(&mut self, now: Instant) {
        self.system_suspended = false;
        self.topology_settling = Some(TopologySettleState::arm(
            now,
            TopologySettleReason::PowerResumeAutomatic,
        ));
    }

    /// Handle `PBT_APMRESUMESUSPEND`: clears `system_suspended` and arms topology debounce.
    pub fn on_power_resume_suspend(&mut self, now: Instant) {
        self.system_suspended = false;
        self.topology_settling = Some(TopologySettleState::arm(
            now,
            TopologySettleReason::PowerResumeSuspend,
        ));
    }

    /// Handle `WTS_SESSION_LOCK`: sets `session_locked = true` independently of suspend.
    pub fn on_session_lock(&mut self) {
        self.session_locked = true;
        self.defer_undispatched_visibility_moves_on_pause();
    }

    /// Handle `WTS_SESSION_UNLOCK`: clears `session_locked` and arms topology debounce.
    pub fn on_session_unlock(&mut self, now: Instant) {
        self.session_locked = false;
        self.topology_settling = Some(TopologySettleState::arm(
            now,
            TopologySettleReason::SessionUnlock,
        ));
    }

    /// Arm/reset the bounded one-shot `300 ms` topology settle debounce.
    pub fn on_topology_event(&mut self, reason: TopologySettleReason, now: Instant) {
        self.topology_settling = Some(TopologySettleState::arm(now, reason));
        self.defer_undispatched_visibility_moves_on_pause();
    }

    /// Record non-fatal `WTSRegisterSessionNotification` registration failure without
    /// wedging `session_locked` or falling back to periodic polling.
    pub fn on_wts_registration_failed(&mut self) {
        self.wts_session_notification_degraded = true;
        self.session_locked = false;
    }

    /// Poll the one-shot topology settle timer. Fires ONLY once `!system_suspended && !session_locked`
    /// and `now >= settle_at`, disarming `topology_settling` (zero idle wakeups) and returning
    /// the newly incremented `topology_gen`.
    pub fn poll_topology_settle(&mut self, now: Instant) -> Option<u64> {
        if self.system_suspended || self.session_locked {
            return None;
        }
        let state = self.topology_settling?;
        if now < state.settle_at {
            return None;
        }
        self.topology_settling = None;
        self.topology_gen = self.topology_gen.saturating_add(1).max(1);
        Some(self.topology_gen)
    }

    /// Transition any active moves whose deadline elapsed during `system_suspended || session_locked`
    /// into `SuspendedPendingVerify` instead of treating them as hung-app timeouts or dropping ownership.
    pub fn suspend_expired_moves_during_pause(&mut self, now: Instant) -> Vec<(isize, u64)> {
        if !self.system_suspended && !self.session_locked {
            return Vec::new();
        }
        let expired: Vec<(isize, u64)> = self
            .queue
            .active_hwnds()
            .into_iter()
            .filter_map(|hwnd| {
                self.queue
                    .active(hwnd)
                    .filter(|m| now >= m.deadline)
                    .map(|m| (hwnd, m.tx_id))
            })
            .collect();
        let mut transitioned = Vec::new();
        for (hwnd, tx_id) in expired {
            if self.queue.suspend_active_for_verify(hwnd, tx_id) {
                transitioned.push((hwnd, tx_id));
            }
        }
        transitioned
    }

    /// Bidirectional `ScreenEdge` ↔ `Relative` pre-dispatch check: returns `Some((screen_rect, rel_rect))`
    /// if any candidate `ScreenEdge` placement overlaps a primary-monitor relative dock region
    /// (committed, in-flight, or quarantined).
    pub fn screen_edge_conflicts_with_relative(
        &self,
        placements: &[DockSlotPlacement],
    ) -> Option<(Rect, Rect)> {
        group_tx::find_screen_edge_conflict_with_relative(placements, &self.relative_occupancy)
    }

    /// Return all active relative dock occupied regions across ALL monitors (committed, in-flight,
    /// and quarantined) for pre-dispatch relative group occupancy validation.
    pub fn all_relative_occupied_regions(&self) -> Vec<OccupiedRegion> {
        group_tx::all_relative_occupied_regions(&self.relative_occupancy)
    }

    pub fn mark_native_sync_dirty(&mut self) {
        self.native_state_dirty = true;
    }

    pub fn record_geometry_ack(&mut self, gen: u64) {
        if gen > self.pending_acks.geometry_ack_gen {
            self.pending_acks.geometry_ack_gen = gen;
            self.acks_dirty = true;
        }
    }

    pub fn record_lifecycle_ack(&mut self, gen: u64) {
        if gen > self.pending_acks.lifecycle_ack_gen {
            self.pending_acks.lifecycle_ack_gen = gen;
            self.acks_dirty = true;
        }
    }

    pub fn record_work_area_ack(&mut self, gen: u64) {
        if gen > self.pending_acks.work_area_ack_gen {
            self.pending_acks.work_area_ack_gen = gen;
            self.acks_dirty = true;
        }
    }

    pub fn record_reconcile_ack(&mut self, gen: u64) {
        if gen > self.pending_acks.reconcile_ack_gen {
            self.pending_acks.reconcile_ack_gen = gen;
            self.acks_dirty = true;
        }
    }

    pub fn needs_native_publish(&self) -> bool {
        self.native_state_dirty || self.acks_dirty
    }

    /// Build the authoritative out-of-band native dock sync snapshot + acks
    /// and clear dirty flags.
    #[allow(clippy::type_complexity)]
    pub fn build_native_sync_snapshot(
        &mut self,
        dock_cfg: &DockConfig,
    ) -> (
        Option<(
            HashMap<isize, (u64, crate::core::contracts::commands::TrackedRole)>,
            bool,
            bool,
            u64,
        )>,
        DockProducerAcks,
    ) {
        let sync_state = if self.native_state_dirty {
            self.native_state_gen = self.native_state_gen.saturating_add(1).max(1);
            let mut tracked_hwnds = HashMap::new();
            for slot in self.slots.values() {
                if let Some(hwnd) = slot.attached_hwnd() {
                    if matches!(
                        slot.status,
                        DockSlotStatus::Attached
                            | DockSlotStatus::RelayoutInFlight
                            | DockSlotStatus::Degraded
                            | DockSlotStatus::Quarantined
                            | DockSlotStatus::Minimized
                    ) {
                        tracked_hwnds.insert(
                            hwnd,
                            (
                                slot.identity_epoch,
                                crate::core::contracts::commands::TrackedRole::Companion,
                            ),
                        );
                    }
                }
            }
            for binding in self.relative_bindings.values() {
                let role = match &binding.owner_key {
                    crate::core::dock::DockOwnerKey::Slot(_) => {
                        crate::core::contracts::commands::TrackedRole::Companion
                    }
                    crate::core::dock::DockOwnerKey::AnchorGroup(anchor_id) => {
                        let is_make_room = dock_cfg
                            .app_anchors
                            .iter()
                            .find(|a| a.id == *anchor_id)
                            .or_else(|| self.applied_dock_anchors.get(anchor_id))
                            .is_some_and(|a| {
                                a.mode == crate::core::config::AppAnchorMode::MakeRoom
                            });
                        if is_make_room {
                            crate::core::contracts::commands::TrackedRole::AnchorMakeRoom
                        } else {
                            crate::core::contracts::commands::TrackedRole::AnchorObserve
                        }
                    }
                };
                tracked_hwnds.insert(binding.hwnd, (binding.identity_epoch, role));
            }
            let hooks_needed = !self.shutting_down
                && (!tracked_hwnds.is_empty()
                    || self.queue.has_any_pending()
                    || !self.busy_claims.is_empty());
            let has_startup_deadline = self
                .slots
                .values()
                .any(|s| s.startup_match_deadline.is_some());
            let watching_show = !self.shutting_down
                && (self.startup_scan_active
                    || has_startup_deadline
                    || !self.visibility_tokens.is_empty()
                    || (dock_cfg.enabled
                        && dock_cfg.slots.iter().any(|s| {
                            s.enabled
                                && s.auto_reattach
                                && !self.relative_bindings.contains_key(&s.id)
                                && self.slots.get(&s.id).is_none_or(|rt| {
                                    rt.attached_hwnd().is_none() && !rt.auto_reattach_suppressed
                                })
                        })));
            Some((
                tracked_hwnds,
                hooks_needed,
                watching_show,
                self.native_state_gen,
            ))
        } else {
            None
        };
        let acks = self.pending_acks;
        self.native_state_dirty = false;
        self.acks_dirty = false;
        (sync_state, acks)
    }

    /// Capture `state` for `(hwnd, identity_epoch)` ONLY if not already captured
    /// for that window identity. Rapid dock/relayout/retry transitions for the
    /// same window preserve its original pre-dock `WINDOWPLACEMENT` and styles,
    /// while a recycled HWND with a new `identity_epoch` captures its own state.
    pub fn capture_original_state_once(
        &mut self,
        hwnd: isize,
        identity_epoch: u64,
        state: OriginalWindowState,
    ) {
        self.original_states
            .entry((hwnd, identity_epoch))
            .or_insert(state);
    }

    pub fn original_state(&self, hwnd: isize, identity_epoch: u64) -> Option<&OriginalWindowState> {
        self.original_states.get(&(hwnd, identity_epoch))
    }

    pub fn take_original_state(
        &mut self,
        hwnd: isize,
        identity_epoch: u64,
    ) -> Option<OriginalWindowState> {
        self.original_states.remove(&(hwnd, identity_epoch))
    }

    pub fn has_pending_work(&self) -> bool {
        self.queue.has_any_pending()
    }

    pub fn has_any_reservations(&self) -> bool {
        !self.committed_reservations.is_empty()
            || !self.in_flight_by_gen.is_empty()
            || !self.occupied_exclusions.is_empty()
    }

    /// Whether `hwnd` currently has an active, queued, or quarantined restore move.
    pub fn is_hwnd_restoring(&self, hwnd: isize) -> bool {
        self.queue.active(hwnd).is_some_and(|m| m.kind.is_restore())
            || self.queue.queued(hwnd).is_some_and(|m| m.kind.is_restore())
            || self
                .queue
                .quarantine(hwnd)
                .is_some_and(|q| q.kind.is_restore())
    }

    pub fn active_exclusions_vec(&self) -> Vec<QuarantinedExclusion> {
        self.occupied_exclusions.values().cloned().collect()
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

    /// True when `(hwnd, tx_id)` is currently tracked by an active Stage 2 group transaction
    /// so individual slot promotion in `step_verifications` defers to atomic group settlement.
    pub fn is_tracked_by_active_group_tx(&self, hwnd: isize, tx_id: u64) -> bool {
        self.active_group_transactions
            .values()
            .any(|tx| tx.tracks_move(hwnd, tx_id))
    }

    /// Prune transaction identity and captured original-state entries that are
    /// no longer referenced by any active, queued, or quarantined move, any
    /// managed ScreenEdge slot, any committed relative binding, or any active
    /// group transaction participant.
    pub fn prune_stale_transaction_identities(&mut self) {
        let slots = &self.slots;
        let queue = &self.queue;
        let relative_bindings = &self.relative_bindings;
        let active_group_txs = &self.active_group_transactions;
        let is_live = |hwnd: isize, epoch: u64| {
            queue.has_any_for_hwnd_epoch(hwnd, epoch)
                || slots
                    .values()
                    .any(|s| s.attached_hwnd() == Some(hwnd) && s.identity_epoch == epoch)
                || relative_bindings
                    .values()
                    .any(|b| b.hwnd == hwnd && b.identity_epoch == epoch)
                || active_group_txs.values().any(|tx| {
                    tx.participants
                        .iter()
                        .any(|p| p.hwnd == hwnd && p.identity_epoch == epoch)
                })
        };
        self.transaction_identities
            .retain(|&(hwnd, epoch), _| is_live(hwnd, epoch));
        self.original_states
            .retain(|&(hwnd, epoch), _| is_live(hwnd, epoch));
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

    /// Remove `slot_id` from `in_flight_by_gen[generation]` once that slot's
    /// geometry protection has transferred to `occupied_exclusions` or been
    /// confirmed gone.
    pub fn prune_in_flight_slot(&mut self, generation: u64, slot_id: &str) {
        if let Some(list) = self.in_flight_by_gen.get_mut(&generation) {
            list.retain(|r| r.slot_id != slot_id);
            if list.is_empty() {
                self.in_flight_by_gen.remove(&generation);
            }
        }
    }

    /// Expand an in-flight reservation's `extent_px` if the slot's actual landed
    /// visible rect occupies a wider edge strip than planned (e.g. `ClampedByApp`),
    /// preserving exact occupied geometry during intermediate multi-window states.
    pub fn update_in_flight_extent(&mut self, generation: u64, slot_id: &str, extent_px: i32) {
        if let Some(list) = self.in_flight_by_gen.get_mut(&generation) {
            if let Some(res) = list.iter_mut().find(|r| r.slot_id == slot_id) {
                if extent_px > res.extent_px {
                    res.extent_px = extent_px;
                }
            }
        }
    }

    /// Prune any `in_flight_by_gen` reservation entries that are no longer live
    /// in the window lifecycle.
    ///
    /// A reservation `(gen, slot_id)` remains live if:
    /// 1. `gen` is the active coordinated relayout generation AND `slot_id` is
    ///    still participating in `active_relayout` (either still pending or
    ///    already landed awaiting atomic commitment of `gen`), OR
    /// 2. The slot's attached HWND still has an active or queued move for `gen`
    ///    in [`PendingMoveQueue`], OR
    /// 3. The slot is still attached with `reserve_space` and physically landed
    ///    in `gen` (`last_landed_generation == Some(gen)`), preserving occupied
    ///    geometry across superseded generations until verified replacement.
    pub fn prune_superseded_in_flight(&mut self) {
        let slots = &self.slots;
        let queue = &self.queue;
        let active_relayout = self.active_relayout.as_ref();
        self.in_flight_by_gen.retain(|&gen, list| {
            let is_active_gen = active_relayout.is_some_and(|a| a.generation == gen);
            list.retain(|res| {
                let in_active_relayout = is_active_gen
                    && active_relayout.is_some_and(|a| {
                        a.landed_rects.contains_key(&res.slot_id)
                            || a.pending_hwnds.values().any(|sid| sid == &res.slot_id)
                    });
                if in_active_relayout {
                    return true;
                }
                slots.get(&res.slot_id).is_some_and(|s| {
                    let has_live_move = s
                        .attached_hwnd()
                        .is_some_and(|hwnd| queue.has_move_for_generation(gen, hwnd));
                    // Retain physically occupied reservations even if a superseding
                    // generation toggled `reserve_space = false` until the newer move
                    // actually verifies settlement or commits.
                    let physically_occupied =
                        s.attached_hwnd().is_some() && s.last_landed_generation == Some(gen);
                    has_live_move || physically_occupied
                })
            });
            !list.is_empty()
        });
    }

    /// Atomically validate and replace `committed_reservations` for `generation`.
    ///
    /// Rejects stale generations (`generation < self.layout_generation`), validates
    /// every reservation against its actual landed visible rect and preserved
    /// `occupied_exclusions`, swaps `committed_reservations` all-or-nothing,
    /// prunes `in_flight_by_gen[generation]` and any superseded generations, and
    /// refreshes `tiling_deferred_for_relayout`.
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
        for slot in self.slots.values_mut() {
            if slot.last_landed_generation.is_some_and(|g| g <= generation)
                && (self
                    .committed_reservations
                    .iter()
                    .any(|r| r.slot_id == slot.slot_id)
                    || !slot.reserve_space
                    || slot.attached_hwnd().is_none())
            {
                slot.last_landed_generation = None;
            }
        }
        self.prune_superseded_in_flight();
        self.refresh_tiling_deferred(raw);
        if let Some(txs) = self.ready_apply_txs.remove(&generation) {
            for (sid, (epoch, tx_id)) in txs {
                let _ = self.settle_pending_apply_slot(&sid, epoch, tx_id);
            }
        }
        self.ready_apply_txs.retain(|&g, _| g > generation);
        Ok(next_area)
    }

    /// Earliest instant the worker loop must wake to evaluate active move
    /// verification, quarantined window reconciliation, drag-end probes,
    /// delayed minimize/restore polls, startup deadlines, or busy-claim retries.
    ///
    /// Returns `None` when no dock timers are pending, preserving zero-wakeup
    /// idle parity when docks are unused or settled.
    pub fn next_verify_at(&self) -> Option<Instant> {
        // While system_suspended or session_locked, the worker pause gate returns
        // early after suspending expired active moves. Only wake for unexpired
        // active move deadlines; once all active moves are in SuspendedPendingVerify,
        // return None for zero-wakeup idle parity.
        if self.system_suspended || self.session_locked {
            return self.queue.next_active_deadline();
        }
        // While topology_settling debounce is armed, the worker returns early until
        // settle_at; wake strictly at settle_at instead of spinning on earlier timers.
        if let Some(ts) = self.topology_settling {
            return Some(ts.settle_at);
        }

        let mut earliest = self.queue.next_verify_at();
        let mut consider = |candidate: Option<Instant>| {
            if let Some(c) = candidate {
                earliest = Some(match earliest {
                    Some(e) => e.min(c),
                    None => c,
                });
            }
        };
        if !self.queue.quarantined_hwnds().is_empty() {
            consider(self.next_quarantine_check_at);
        }
        for slot in self.slots.values() {
            if slot.in_user_movesize {
                consider(slot.next_movesize_probe_at);
            }
            if let Some(pv) = slot.pending_visibility {
                consider(Some(pv.next_poll_at.min(pv.deadline)));
            }
            consider(slot.startup_match_deadline);
        }
        for rel_drag in self.active_relative_movesize_hwnds.values() {
            consider(Some(rel_drag.next_movesize_probe_at));
        }
        for busy in &self.busy_claims {
            consider(Some(busy.next_retry_at.min(busy.deadline)));
        }
        earliest
    }

    pub fn quarantine_check_due(&self, now: Instant) -> bool {
        !self.queue.quarantined_hwnds().is_empty()
            && self.next_quarantine_check_at.is_none_or(|t| now >= t)
    }

    /// Force the next `step_verifications` call to run quarantine reconciliation
    /// immediately (used during bounded shutdown teardown).
    pub fn force_quarantine_check_now(&mut self) {
        self.next_quarantine_check_at = None;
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
