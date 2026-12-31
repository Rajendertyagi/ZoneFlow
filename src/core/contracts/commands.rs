//! Command payloads, worker error type, and tray menu snapshot (Layer 1).
//!
//! Shared across `native_loop`, `api`, and `gui` so lower layers never import
//! upward into `api/`.

use crate::core::config::{AppAnchorConfig, DockSlotConfig};
use crate::core::contracts::dto::{
    AppOptionsDto, AssignDto, DockSlotPatchDto, MergeDto, RectDto, SettingsDto, SplitDto,
    WindowIdentityDto, ZoneDto, ZoneGeometryUpdateDto,
};
use crate::core::contracts::hotkeys::Action;
use serde_json::Value;
use std::collections::BTreeMap;
use tokio::sync::oneshot;

/// Error type returned by worker commands. The GPUI UI surfaces it as
/// notification text; no HTTP status mapping remains.
#[derive(Debug)]
pub enum ApiError {
    /// Dirty draft; save or discard first.
    DirtyState,
    /// Malformed or rejected input.
    BadRequest(String),
    /// Named resource missing.
    NotFound(String),
    /// Internal failure (serialization, disk I/O, …).
    Internal(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::DirtyState => write!(f, "unsaved changes — save or discard first"),
            ApiError::BadRequest(message) => write!(f, "{message}"),
            ApiError::NotFound(what) => write!(f, "{what} not found"),
            ApiError::Internal(message) => write!(f, "{message}"),
        }
    }
}

/// One dock slot row mirrored in the native tray menu (`Docks` submenu).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayDockSlotState {
    pub id: String,
    pub name: String,
    pub side: String,
    pub enabled: bool,
    pub status_label: String,
    pub active: bool,
}

/// Full-state snapshot pushed to the native tray menu on refresh.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayMenuState {
    pub applied: String,
    pub selected: String,
    pub profiles: Vec<String>,
    pub enabled: bool,
    pub dock_enabled: bool,
    pub dock_slots: Vec<TrayDockSlotState>,
}

/// Lightweight role metadata for a dock-tracked HWND mirrored on `zoneflow-native`.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TrackedRole {
    #[default]
    Companion = 0,
    AnchorObserve = 1,
    AnchorMakeRoom = 2,
}

/// Tracked-window and startup lifecycle events delivered in exact FIFO WinEvent
/// causal order via [`CommandPayload::DockLifecycleBatch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockLifecycleEvent {
    WindowShown {
        hwnd: isize,
        auto_snap_eligible: bool,
    },
    Hidden {
        hwnd: isize,
        binding_epoch: u64,
    },
    Destroyed {
        hwnd: isize,
        binding_epoch: u64,
    },
    MoveSizeStart {
        hwnd: isize,
        binding_epoch: u64,
    },
    MoveSizeEnd {
        hwnd: isize,
        binding_epoch: u64,
    },
    MinimizeStart {
        hwnd: isize,
        binding_epoch: u64,
    },
    MinimizeEnd {
        hwnd: isize,
        binding_epoch: u64,
    },
    PowerSuspend,
    PowerResumeAutomatic,
    PowerResumeSuspend,
    SessionLock,
    SessionUnlock,
    WtsRegistrationDegraded,
}

impl DockLifecycleEvent {
    /// True for power/session/WTS lifecycle transitions that must survive queue
    /// overflow and preserve exact causal ordering within the 4-credit budget.
    #[inline]
    pub const fn is_power_or_session(&self) -> bool {
        matches!(
            self,
            Self::PowerSuspend
                | Self::PowerResumeAutomatic
                | Self::PowerResumeSuspend
                | Self::SessionLock
                | Self::SessionUnlock
                | Self::WtsRegistrationDegraded
        )
    }

    /// True for critical lifecycle events (`Destroyed` and power/session transitions)
    /// that must not be evicted by non-critical event bursts during queue overflow.
    #[inline]
    pub const fn is_must_not_evict(&self) -> bool {
        matches!(self, Self::Destroyed { .. }) || self.is_power_or_session()
    }
}

/// Coalesced bitwise-OR reasons for [`CommandPayload::DockReconcile`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DockReconcileReasons {
    pub lifecycle_overflow: bool,
    pub geometry_overflow: bool,
    pub startup_hook_ready: bool,
    pub drag_recovery: bool,
}

impl DockReconcileReasons {
    pub const fn is_empty(&self) -> bool {
        !self.lifecycle_overflow
            && !self.geometry_overflow
            && !self.startup_hook_ready
            && !self.drag_recovery
    }

    pub fn merge(&mut self, other: Self) {
        self.lifecycle_overflow |= other.lifecycle_overflow;
        self.geometry_overflow |= other.geometry_overflow;
        self.startup_hook_ready |= other.startup_hook_ready;
        self.drag_recovery |= other.drag_recovery;
    }
}

/// One command plus its oneshot reply channel.
pub struct Command {
    pub payload: CommandPayload,
    pub reply: oneshot::Sender<Result<Value, ApiError>>,
}

/// Every operation the worker can perform. Covers all §5 endpoints plus the
/// native-side `Action` / `MoveWindow` inputs and shutdown.
#[derive(Debug, Clone)]
pub enum CommandPayload {
    // --- state / status ---
    StateGet,
    StatusGet,
    Shutdown,

    // --- profiles (D6) ---
    ProfilesList,
    ProfileCreate {
        name: String,
        discard_dirty: bool,
    },
    ProfileRename {
        name: String,
        new_name: String,
    },
    ProfileDelete {
        name: String,
    },
    ProfileDuplicate {
        name: String,
        new_name: String,
    },
    ProfileLoad {
        name: String,
        discard_dirty: bool,
    },
    ProfileSelect {
        name: String,
        discard_dirty: bool,
    },
    ProfileApply {
        name: String,
        discard_dirty: bool,
    },

    // --- zones ---
    ZonesList,
    ZoneCreate {
        zone: ZoneDto,
    },
    ZoneUpdate {
        id: i32,
        zone: ZoneDto,
    },
    /// Set every zone's per-zone gap in the active profile as ONE history
    /// entry (Inspector "Apply to all zones").
    ZoneGapSetAll {
        gap: i32,
    },
    ZonesBatchUpdate {
        updates: Vec<ZoneGeometryUpdateDto>,
    },
    /// Apply a wizard template atomically (Task 4.5): `zones` are the
    /// template's blank zones (ids ignored). With `replace`, the first
    /// existing zone is reused in place (geometry + label only, other
    /// fields preserved) and the rest are deleted; without it, every
    /// template zone is created — and rejected up front when it would
    /// overlap an existing zone. Validation completes before any
    /// mutation, and the whole apply is ONE history entry.
    WizardApply {
        zones: Vec<ZoneDto>,
        replace: bool,
    },
    ZoneDelete {
        id: i32,
    },
    /// Remove every zone from the active profile as ONE history entry,
    /// so a single Undo restores the whole set.
    ZoneClear,
    ZoneSplit {
        id: i32,
        spec: SplitDto,
    },
    ZoneMerge {
        spec: MergeDto,
    },
    ZoneAssign {
        id: i32,
        spec: AssignDto,
    },
    ZoneUnassign {
        id: i32,
    },
    Undo,
    Redo,

    // --- applications ---
    AppsList {
        source: String,
    },
    /// Add a portable/standalone executable to the library (Task F9).
    CustomAppAdd {
        name: String,
        path: String,
    },
    /// Remove a custom library entry by path (Task F9).
    CustomAppRemove {
        path: String,
    },

    // --- actions (D1–D5) ---
    Save,
    /// Apply the selected profile. `discard_dirty` mirrors
    /// `ProfileApply`: on a dirty draft the GUI confirms first, then
    /// retries with `true` (Task 4.2).
    Apply {
        discard_dirty: bool,
    },
    /// Apply + launch missing apps; same dirty contract as `Apply`.
    LaunchArrange {
        discard_dirty: bool,
    },
    Preview,
    Revert,
    Disable,
    Enable,

    // --- settings / hotkeys / logs ---
    SettingsGet,
    SettingsSet {
        settings: SettingsDto,
    },
    /// AppConfig-level options (autostart + close behavior) — no other command
    /// exposes these, so the Settings view needs its own.
    AppOptionsSet {
        options: AppOptionsDto,
    },
    /// Apply settings and app options together as ONE mutation with a single
    /// undo point. The Settings view uses this so one "Apply settings" click
    /// cannot create two history entries. The two individual commands above are
    /// kept for compatibility with other callers (e.g. CloseDialog).
    SettingsApply {
        settings: SettingsDto,
        options: AppOptionsDto,
    },
    HotkeysGet,
    HotkeysSet {
        hotkeys: BTreeMap<String, String>,
    },
    /// Temporarily unregister all global hotkeys so the GUI capture
    /// flow can receive keydowns for currently-registered combos
    /// (Task F11/D1): the OS delivers registered combos as WM_HOTKEY,
    /// never WM_KEYDOWN. Draft/config bindings are untouched; the
    /// native thread's Finished ack still bumps the registration
    /// sequence and republishes failures (empty while suspended).
    HotkeysSuspend,
    /// Re-register global hotkeys from the current draft bindings
    /// after a capture-time suspend (Task F11/D1).
    HotkeysResume,
    /// Set (or clear, with an empty binding) one profile's switch hotkey
    /// (F5). Validated against the binding grammar; unknown profiles are
    /// `not_found`. Persists and re-registers the combined map.
    SetProfileHotkey {
        name: String,
        binding: String,
    },
    LogsGet {
        since: u64,
    },

    // --- native inputs ---
    Action(Action),
    MoveWindow {
        hwnd: isize,
        zone_id: i32,
        /// True when this move came from a snap-assist thumbnail pick:
        /// suppresses re-triggering the assist (drag-drop only trigger).
        from_assist: bool,
    },
    /// Drop-outside unsnap restore (F4): restore the cached pre-snap size
    /// keeping the current top-left, when the setting is on and an entry
    /// exists. Fire-and-forget from the native drag release; no state
    /// change is emitted.
    RestoreUnsnap {
        hwnd: isize,
    },
    /// The native thread found the mirrored unsnap entry stale at drag
    /// start (the window no longer matches any zone, so it was already
    /// unsnapped/resized by hand); drop the worker cache entry so a later
    /// command's mirror re-push cannot resurrect it. Idempotent; no state
    /// change is emitted.
    UnsnapConsumed {
        hwnd: isize,
    },
    /// Multi-zone span drop (F6): move `hwnd` to the bounding-box union
    /// `rect`. The worker validates the rect against the active profile's
    /// zones before moving.
    MoveWindowUnion {
        hwnd: isize,
        rect: RectDto,
    },
    /// Auto-snap a newly shown window into its assigned zone (F7, Pass 3).
    /// Sent by the native thread after the SHOW settle debounce; the
    /// worker replies via `NativeMessage::AutoSnapResult`. No state
    /// change is emitted.
    AutoSnapWindow {
        hwnd: isize,
    },
    /// Fire-and-forget acknowledgement sent by the native thread once it has
    /// finished processing a `ReregisterHotkeys` message (U-03). It carries no
    /// data; its only effects are bumping `hotkey_registration_seq` and making
    /// the worker emit a post-registration `state-changed` so clients refresh
    /// the shared failure slot after `System::publish_failures()` has run.
    HotkeyRegistrationFinished,
    /// Fixed-credit (1 global credit) coalesced geometry updates for tracked
    /// docked windows (`(hwnd, binding_epoch)`).
    DockGeometryBatch {
        gen: u64,
        updates: Vec<(isize, u64)>,
    },
    /// Fixed-credit (1 global credit) FIFO causal-order lifecycle event batch.
    DockLifecycleBatch {
        gen: u64,
        events: Vec<DockLifecycleEvent>,
    },
    /// Fixed-credit (1 global credit) display/work-area/DPI change notification.
    DockWorkAreaChanged {
        gen: u64,
    },
    /// Fixed-credit (1 global credit) bounded reconciliation trigger for
    /// lifecycle/geometry overflow, startup hook readiness, or drag recovery.
    DockReconcile {
        gen: u64,
        reasons: DockReconcileReasons,
    },
    // --- dock GUI / runtime / picker commands (WP-6) ---
    /// Draft-only update of all 4 top-level `DockConfig` fields.
    DockSettingsSet {
        enabled: bool,
        auto_retile_on_dock_change: bool,
        restore_on_exit: bool,
        drag_undock_threshold_px: i32,
    },
    /// Draft-only append of a new dock slot (`MAX_DOCK_SLOTS = 8`).
    DockSlotCreate {
        slot: Box<DockSlotConfig>,
    },
    /// Draft-only field-specific partial update with optional `expected_draft_rev`
    /// stale-edit guard for geometry-sensitive fields.
    DockSlotPatch {
        id: String,
        expected_draft_rev: Option<u64>,
        patch: Box<DockSlotPatchDto>,
    },
    /// Draft-only removal of a dock slot by immutable ID.
    DockSlotDelete {
        id: String,
    },
    /// Draft-only reorder of dock slots by immutable IDs.
    DockSlotReorder {
        ordered_ids: Vec<String>,
        expected_draft_rev: Option<u64>,
    },
    /// Immediate-persist hotkey binding for a saved/applied dock slot (`dock_toggle:<slot_id>`).
    SetDockSlotHotkey {
        slot_id: String,
        binding: String,
    },
    /// Apply current `draft.dock` under a new `apply_epoch` (0 disk writes).
    DockApply,
    /// Shared runtime-only toggle of all docks (GUI / hotkey / tray).
    DockToggleAll,
    /// Shared runtime-only toggle of one dock slot by immutable ID (GUI / hotkey / tray).
    DockToggleSlot {
        slot_id: String,
    },
    /// Safe serialized retry/re-attach for one slot through `PendingMoveQueue`.
    DockRetrySlot {
        slot_id: String,
    },
    /// Safe serialized detach/restore for one slot through `PendingMoveQueue`.
    DockReleaseSlot {
        slot_id: String,
    },
    /// Manual or ambiguity-resolution attachment with full 5-field `WindowIdentity`
    /// (supports both `ScreenEdge` and `Relative` companion slots).
    DockAttachWindow {
        slot_id: String,
        identity: WindowIdentityDto,
    },
    /// Manual or ambiguity-resolution anchor attachment with full 5-field `WindowIdentity`
    /// (Stage 2 M3-A; retained in runtime-only disambiguation state).
    DockAttachAnchor {
        anchor_id: String,
        identity: WindowIdentityDto,
    },
    /// On-demand read-only enumeration of live desktop windows (never emitted during render).
    DockListWindows {
        slot_id: Option<String>,
        anchor_id: Option<String>,
    },
    /// On-demand read-only enumeration of connected monitors (Stage 2 M2-C / M3-B).
    /// When `force` is true, bypasses the `topology_gen` response cache.
    MonitorsList {
        force: bool,
    },
    /// Draft-only creation of a shared `AppAnchorConfig` (Stage 2 M2-C).
    DockAnchorCreate {
        anchor: Box<AppAnchorConfig>,
    },
    /// Draft-only update of an existing `AppAnchorConfig` by immutable ID (Stage 2 M2-C / M3-B).
    DockAnchorUpdate {
        anchor: Box<AppAnchorConfig>,
        expected_draft_rev: Option<u64>,
    },
    /// Draft-only deletion of an `AppAnchorConfig` by immutable ID.
    /// Rejects deletion while referenced by slots unless `reassign_to_anchor_id`
    /// atomically reassigns them to another existing anchor (Stage 2 M2-C / M3-B).
    DockAnchorDelete {
        anchor_id: String,
        reassign_to_anchor_id: Option<String>,
        expected_draft_rev: Option<u64>,
    },
    /// Draft-only inverse capture of a verified window's current desktop position
    /// into a `Relative` slot's `RelativeGeometry`, preserving mode/side/relation/units
    /// and rejecting non-representable positions without mutating Draft (Stage 2 M2-C).
    DockCaptureCurrentPosition {
        slot_id: String,
        expected_draft_rev: Option<u64>,
        identity: WindowIdentityDto,
    },
}

impl CommandPayload {
    /// Whether a *successful* command should broadcast a `state-changed` SSE
    /// event. Strictly read-only commands return `false`: a client that
    /// re-fetches its snapshot on `state-changed` would otherwise trigger yet
    /// another event on every fetch — the idle-CPU feedback loop. Every
    /// mutation/action returns `true` so the UI stays in sync after a real
    /// state change.
    ///
    /// The match is deliberately exhaustive: adding a new variant forces the
    /// author to decide whether it changes authoritative state.
    pub fn emits_state_change(&self) -> bool {
        match self {
            // --- read-only: no authoritative state change ---
            CommandPayload::StateGet
            | CommandPayload::StatusGet
            | CommandPayload::ProfilesList
            | CommandPayload::ZonesList
            | CommandPayload::AppsList { .. }
            | CommandPayload::Preview
            | CommandPayload::SettingsGet
            | CommandPayload::HotkeysGet
            // Suspend/Resume only queue a native re-registration; the
            // Finished ack (emits=true) publishes the resulting state.
            | CommandPayload::HotkeysSuspend
            | CommandPayload::HotkeysResume
            // Drop-outside unsnap restore changes no authoritative state.
            | CommandPayload::RestoreUnsnap { .. }
            // Stale-entry drop at drag start changes no authoritative state.
            | CommandPayload::UnsnapConsumed { .. }
            // Auto-snap is a fire-and-forget native round-trip; the
            // AutoSnapResult/UnsnapMirror messages carry the outcome, not
            // a state-changed broadcast.
            | CommandPayload::AutoSnapWindow { .. }
            | CommandPayload::DockGeometryBatch { .. }
            | CommandPayload::DockLifecycleBatch { .. }
            | CommandPayload::DockWorkAreaChanged { .. }
            | CommandPayload::DockReconcile { .. }
            | CommandPayload::DockListWindows { .. }
            | CommandPayload::MonitorsList { .. }
            | CommandPayload::LogsGet { .. } => false,

            // --- mutations / actions ---
            CommandPayload::Shutdown
            | CommandPayload::ProfileCreate { .. }
            | CommandPayload::ProfileRename { .. }
            | CommandPayload::ProfileDelete { .. }
            | CommandPayload::ProfileDuplicate { .. }
            | CommandPayload::ProfileLoad { .. }
            | CommandPayload::ProfileSelect { .. }
            | CommandPayload::ProfileApply { .. }
            | CommandPayload::ZoneCreate { .. }
            | CommandPayload::ZoneUpdate { .. }
            | CommandPayload::ZoneGapSetAll { .. }
            | CommandPayload::ZonesBatchUpdate { .. }
            | CommandPayload::WizardApply { .. }
            | CommandPayload::ZoneDelete { .. }
            | CommandPayload::ZoneClear
            | CommandPayload::ZoneSplit { .. }
            | CommandPayload::ZoneMerge { .. }
            | CommandPayload::ZoneAssign { .. }
            | CommandPayload::ZoneUnassign { .. }
            | CommandPayload::Undo
            | CommandPayload::Redo
            | CommandPayload::Save
            | CommandPayload::Apply { .. }
            | CommandPayload::LaunchArrange { .. }
            | CommandPayload::Revert
            | CommandPayload::Disable
            | CommandPayload::Enable
            | CommandPayload::SettingsSet { .. }
            | CommandPayload::AppOptionsSet { .. }
            | CommandPayload::SettingsApply { .. }
            | CommandPayload::HotkeysSet { .. }
            | CommandPayload::CustomAppAdd { .. }
            | CommandPayload::CustomAppRemove { .. }
            | CommandPayload::Action(_)
            | CommandPayload::MoveWindow { .. }
            | CommandPayload::MoveWindowUnion { .. }
            | CommandPayload::SetProfileHotkey { .. }
            | CommandPayload::HotkeyRegistrationFinished
            | CommandPayload::DockSettingsSet { .. }
            | CommandPayload::DockSlotCreate { .. }
            | CommandPayload::DockSlotPatch { .. }
            | CommandPayload::DockSlotDelete { .. }
            | CommandPayload::DockSlotReorder { .. }
            | CommandPayload::SetDockSlotHotkey { .. }
            | CommandPayload::DockApply
            | CommandPayload::DockToggleAll
            | CommandPayload::DockToggleSlot { .. }
            | CommandPayload::DockRetrySlot { .. }
            | CommandPayload::DockReleaseSlot { .. }
            | CommandPayload::DockAttachWindow { .. }
            | CommandPayload::DockAttachAnchor { .. }
            | CommandPayload::DockAnchorCreate { .. }
            | CommandPayload::DockAnchorUpdate { .. }
            | CommandPayload::DockAnchorDelete { .. }
            | CommandPayload::DockCaptureCurrentPosition { .. } => true,
        }
    }
}
