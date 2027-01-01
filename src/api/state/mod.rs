//! Authoritative in-memory state owned exclusively by the command worker.
//!
//! `Inner` is never shared: every mutation happens on the worker thread in
//! response to one serialized `Command`. HTTP handlers only observe snapshots
//! returned over oneshot replies.

use super::dto::{
    AppEntryDto, EngineStatusDto, HotkeyDto, LogLineDto, ProfileSummary, RectDto, StateSnapshot,
    ZoneDto,
};
use crate::core::config::AppConfig;
use crate::platform::native::OverlayZone;
use crate::platform::system::HotkeyFailures;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

/// Maximum number of retained log lines (oldest are dropped first).
const LOG_CAP: usize = 500;

/// Outcome of [`Inner::save_dock_geometry_only`] (§7.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockGeometrySaveOutcome {
    Saved,
    SkippedUnsavedSlot,
}

/// One undo/redo entry. The draft config is stored as JSON so snapshots are
/// cheap to clone and compare (the same representation used for dirty checks).
///
/// The two profile dimensions are captured alongside the draft because profile
/// commands (rename/delete/create/load) mutate `selected_profile` and
/// `applied_profile` in the same atomic step as the draft. Restoring only the
/// draft would leave those names pointing at profiles that no longer exist in
/// the restored config (e.g. after undoing a rename), breaking `Apply` and the
/// drag overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub cfg_json: String,
    pub selected_zone: i32,
    pub selected_profile: String,
    pub applied_profile: String,
}

/// One console log line with a monotonic sequence number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogLine {
    pub seq: u64,
    pub level: String,
    pub message: String,
}

impl From<&LogLine> for LogLineDto {
    fn from(l: &LogLine) -> Self {
        Self {
            seq: l.seq,
            level: l.level.clone(),
            message: l.message.clone(),
        }
    }
}

/// The authoritative draft state. All fields are private to the worker module
/// except through the accessor methods below.
pub struct Inner {
    /// The editable configuration (may differ from disk).
    pub draft: AppConfig,
    /// Serialized config at the last successful save/load — the dirty baseline.
    pub last_saved_json: String,
    /// Profile whose layout is currently applied to Windows (runtime only).
    pub applied_profile: String,
    /// Profile currently selected in Home / tray (runtime only, distinct from
    /// both the applied profile and the draft's `active_profile`).
    pub selected_profile: String,
    /// D4: runtime-only automation suspension. Resets to `true` on restart.
    pub layout_enabled: bool,
    /// Zone currently selected in the editor canvas (-1 = none).
    pub selected_zone: i32,
    /// Undo history.
    pub history: Vec<Snapshot>,
    /// Index of the current history entry.
    pub hindex: usize,
    /// Bounded console log.
    pub logs: VecDeque<LogLine>,
    /// Next log sequence number.
    next_seq: u64,
    /// Test seam: when set, [`Inner::save`] writes to this path instead of the
    /// production `config_path()`. Production workers leave it `None`.
    pub save_path: Option<PathBuf>,
    /// Monotonic count of completed native hotkey registrations, bumped by
    /// the `HotkeyRegistrationFinished` ack. The GUI compares it against the
    /// value captured when a hotkey save was submitted so its "saved"
    /// feedback waits for the registration outcome instead of reporting
    /// success as soon as the (async) re-registration is merely queued.
    pub hotkey_registration_seq: u64,
    /// Installed-apps enumeration cache: `(cached_at, app_list_cap_used,
    /// entries)`. Runtime-only (never persisted, not part of snapshots);
    /// the cap is part of the validity key so a live cap change cannot
    /// serve a stale-capped list. See `INSTALLED_APPS_TTL_SECS` in
    /// `commands.rs`.
    pub installed_cache: Option<(
        std::time::Instant,
        usize,
        Vec<crate::platform::apps::AppEntry>,
    )>,
    /// Cold-path `MonitorsList` response cache keyed by `dock_runtime.topology_gen`
    /// (Stage 2 M3-B). Runtime-only; auto-invalidates whenever `topology_gen` advances.
    pub monitors_cache: Option<(u64, serde_json::Value)>,
    /// Most recent apply outcome + monotonic sequence (Task 4.1), mirrored
    /// into every snapshot so tray-originated applies surface in the GUI
    /// results panel exactly like toolbar applies.
    pub last_apply: Option<crate::api::dto::ApplyResultDto>,
    pub last_apply_inactive: bool,
    pub last_apply_seq: u64,
    /// First-seen pre-snap window rects for unsnap restore (F4). Runtime
    /// only (never persisted, not part of snapshots); threaded through
    /// every engine snap entry point by the worker handlers.
    pub unsnap_cache: crate::platform::win32::UnsnapCache,
    /// Perf H3: draft-serialization cache revision. Bumped at every
    /// production mutation site (see [`Inner::bump_draft_rev`]); the cached
    /// JSON is trusted only while its revision matches this counter.
    draft_rev: u64,
    /// Perf H3: `(revision, serialized draft)` cache so `is_dirty` /
    /// `snapshot` need not re-serialize the whole draft per `StateGet`.
    /// Interior mutability because both take `&self`; `Inner` is owned by
    /// the single worker thread, so no synchronization is needed.
    cached_draft_json: std::cell::RefCell<Option<(u64, String)>>,
    /// Last-known-zone memory (per-profile zone sets per app), loaded
    /// lazily from the `last_zones.json` sidecar on first use (seam-aware:
    /// `Inner::new` must not touch the real user sidecar in tests) and
    /// persisted on every recorded snap unless a rename/delete persist
    /// is pending (Fix 4 deferral). Runtime-owned like the draft;
    /// never part of undo snapshots.
    pub last_zones: super::last_zones::LastZoneMemory,
    /// Whether `last_zones` has been loaded from disk yet (lazy, seam-aware).
    last_zones_loaded: bool,
    /// Deferred-persistence flag (Fix 4): set when a profile rename/delete
    /// has mutated `last_zones` in memory but the sidecar on disk must not
    /// be touched until the next successful full Save. While set,
    /// `record_last_zone` also defers its persist. Cleared by a successful
    /// full Save (after reconcile + flush), by `revert_draft`, and by a
    /// disk reload; retained across partial saves and failed saves.
    last_zones_persist_pending: bool,
    /// Runtime-only dock ownership registry (Stage 0 foundation). Tracks both
    /// docked windows and Make Room targets so tiling, auto-snap, Snap Assist,
    /// and hotkeys never fight over dock-protected windows. Empty when 0 docks
    /// are active.
    pub dock_ownership: crate::core::dock::DockOwnershipRegistry,
    /// Authoritative headless dock runtime (transaction queue, slots, Win32
    /// original window states, committed/in-flight/quarantined reservations,
    /// and tiling deferral state). Single source of truth for dock state.
    pub dock_runtime: super::dock::DockRuntime,
    /// Effective DPI awareness verified on the `zoneflow-worker` thread at spawn.
    /// Combined with `NativeNotifier::native_dpi_status()` via [`Inner::effective_dpi_status`].
    pub dpi_awareness: crate::platform::win32::DpiAwarenessStatus,
    /// Deterministic display work-area override for unit tests (compiled out in production).
    #[cfg(test)]
    pub(crate) raw_work_area_override: Option<crate::core::engine_core::Rect>,
}

impl Inner {
    /// Initialize from a freshly loaded config. The draft starts clean, the
    /// selected and applied profiles both start at the config's active profile,
    /// and layout automation starts enabled (D4 runtime-only default).
    pub fn new(cfg: AppConfig) -> Self {
        let last_saved_json = serde_json::to_string(&cfg).unwrap_or_default();
        let active = cfg.active_profile.clone();
        let history = vec![Snapshot {
            cfg_json: last_saved_json.clone(),
            selected_zone: -1,
            selected_profile: active.clone(),
            applied_profile: active.clone(),
        }];
        let mut dock_runtime = super::dock::DockRuntime::new();
        dock_runtime.applied_dock_global = cfg.dock.clone();
        for slot in &cfg.dock.slots {
            dock_runtime
                .applied_dock_slots
                .insert(slot.id.clone(), slot.clone());
        }
        for anchor in &cfg.dock.app_anchors {
            dock_runtime
                .applied_dock_anchors
                .insert(anchor.id.clone(), anchor.clone());
        }
        dock_runtime.mark_native_sync_dirty();
        Self {
            draft: cfg,
            last_saved_json,
            applied_profile: active.clone(),
            selected_profile: active,
            layout_enabled: true,
            selected_zone: -1,
            history,
            hindex: 0,
            logs: VecDeque::new(),
            next_seq: 1,
            save_path: None,
            hotkey_registration_seq: 0,
            installed_cache: None,
            monitors_cache: None,
            last_apply: None,
            last_apply_inactive: false,
            last_apply_seq: 0,
            unsnap_cache: crate::platform::win32::UnsnapCache::default(),
            draft_rev: 0,
            cached_draft_json: std::cell::RefCell::new(None),
            last_zones: super::last_zones::LastZoneMemory::default(),
            last_zones_loaded: false,
            last_zones_persist_pending: false,
            dock_ownership: crate::core::dock::DockOwnershipRegistry::default(),
            dock_runtime,
            dpi_awareness: crate::platform::win32::DpiAwarenessStatus::PerMonitorV2,
            #[cfg(test)]
            raw_work_area_override: None,
        }
    }

    /// Effective Per-Monitor V2 DPI awareness across both `zoneflow-worker` and
    /// `zoneflow-native` threads. Returns `PerMonitorV2` only when both threads
    /// independently verified Per-Monitor V2 awareness.
    pub fn effective_dpi_status(
        &self,
        notifier: &crate::platform::native::NativeNotifier,
    ) -> crate::platform::win32::DpiAwarenessStatus {
        match notifier.native_dpi_status() {
            Some(native) => self.dpi_awareness.combine(native),
            None => self.dpi_awareness,
        }
    }

    /// Initialize with an explicit config file path (used by E2E and benchmark
    /// harnesses to isolate persistence inside a temporary directory without
    /// ever touching `%APPDATA%`).
    pub fn with_config_path(cfg: AppConfig, path: PathBuf) -> Self {
        let mut inner = Self::new(cfg);
        inner.save_path = Some(path);
        inner
    }

    /// Raw primary-monitor OS work area (`SPI_GETWORKAREA`), without dock
    /// reservations subtracted.
    pub fn raw_work_area(&self) -> crate::core::engine_core::Rect {
        #[cfg(test)]
        if let Some(area) = self.raw_work_area_override {
            return area;
        }
        crate::platform::win32::work_area()
    }

    /// Authoritative effective work area for read-only display/status snapshots.
    ///
    /// When no docks are active, returns `raw_work_area()` identically with zero
    /// overhead. When tiling is deferred because the combined `(committed +
    /// in_flight + quarantined)` envelope temporarily leaves less than
    /// `MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`, returns a zero-size rect rather than
    /// falling back to unsafe geometry that overlaps an active or stranded dock.
    pub fn effective_work_area(&self) -> crate::core::engine_core::Rect {
        let raw = self.raw_work_area();
        if !self.dock_runtime.has_any_reservations() {
            return raw;
        }
        self.effective_work_area_checked()
            .unwrap_or(crate::core::engine_core::Rect {
                x: raw.x,
                y: raw.y,
                w: 0,
                h: 0,
            })
    }

    /// Exact un-clamped three-source combined work area across `committed_reservations`,
    /// all unresolved `in_flight_by_gen`, and preserved `quarantined_exclusions`.
    ///
    /// Returns `Err(DockReservationError::ExceedsTilingFloor)` instead of silently
    /// clamping away occupied dock space when a transition temporarily leaves less
    /// than `MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`.
    pub fn effective_work_area_checked(
        &self,
    ) -> Result<crate::core::engine_core::Rect, crate::core::dock::DockReservationError> {
        self.dock_runtime
            .effective_work_area_checked(self.raw_work_area())
    }

    /// Authoritative effective work area for any tiling, Auto-Snap, retile, or
    /// drag-snap operation. Returns `Err(reason)` when tiling must be deferred
    /// until dock relayout or quarantine reconciliation restores safe space.
    pub fn effective_work_area_for_tiling(
        &self,
    ) -> Result<crate::core::engine_core::Rect, &'static str> {
        let raw = self.raw_work_area();
        if self.dock_runtime.is_tiling_deferred(raw) {
            return Err(if !self.dock_runtime.queue.quarantined_hwnds().is_empty() {
                "work_area_constrained_by_quarantine"
            } else {
                "dock_relayout_deferred"
            });
        }
        self.dock_runtime
            .effective_work_area_checked(raw)
            .map_err(|_| "dock_relayout_deferred")
    }

    /// Whether affected tiling operations must be deferred because the combined
    /// `(committed + all in_flight + quarantined)` dock envelope temporarily leaves
    /// insufficient safe tiling space.
    pub fn is_tiling_deferred_for_dock_relayout(&self) -> bool {
        self.dock_runtime.is_tiling_deferred(self.raw_work_area())
    }

    /// Borrowed set of all HWNDs currently protected by the dock ownership
    /// registry (`Docked` and `ManagedTarget`). Empty when no docks are active.
    pub fn dock_protected_hwnds(&self) -> &std::collections::HashSet<isize> {
        self.dock_ownership.protected_hwnds()
    }

    /// Tentatively claim `hwnd` for `slot_id` (`Docked` or `ManagedTarget`)
    /// and publish the updated protection set synchronously to the native
    /// thread BEFORE any Win32 window mutation occurs.
    ///
    /// Non-blocking: if a native-thread Win32 mutation or drag-transparency
    /// cleanup is currently in progress on `hwnd`, returns
    /// `Err("native_mutation_in_progress")` immediately without blocking claims
    /// on unrelated windows or ordinary worker commands.
    #[allow(dead_code)] // Stage 1 dock attach entry point; exercised by Stage 0 tests
    pub fn claim_dock_tentative(
        &mut self,
        hwnd: isize,
        slot_id: &str,
        as_target: bool,
        notifier: &crate::platform::native::NativeNotifier,
    ) -> Result<(), String> {
        let was_dirty = self.dock_ownership.is_dirty();
        let prev_protected = self.dock_ownership.is_dock_protected(hwnd);
        self.dock_ownership
            .claim_tentative(hwnd, slot_id, as_target)?;
        if !notifier.try_claim_dock_protected(hwnd) {
            if !prev_protected {
                self.dock_ownership.release_hwnd(hwnd);
                if !was_dirty {
                    self.dock_ownership.mark_synced();
                }
            }
            return Err("native_mutation_in_progress".to_string());
        }
        if !was_dirty {
            self.dock_ownership.mark_synced();
        }
        Ok(())
    }

    /// Release all ownership entries for `slot_id` and publish the updated
    /// protection set synchronously to the native thread.
    #[allow(dead_code)] // Stage 1 dock detach/rollback entry point; exercised by Stage 0 tests
    pub fn release_dock_slot(
        &mut self,
        slot_id: &str,
        notifier: &crate::platform::native::NativeNotifier,
    ) {
        self.dock_ownership.release_slot(slot_id);
        if self.dock_ownership.is_dirty() {
            notifier.sync_dock_protected(self.dock_ownership.protected_hwnds());
            self.dock_ownership.mark_synced();
        }
    }

    /// Tentatively claim `hwnd` for a typed [`crate::core::dock::DockOwnerKey`]
    /// (`Slot` or `AnchorGroup`) and publish the updated protection set synchronously.
    pub fn claim_dock_owner_tentative(
        &mut self,
        hwnd: isize,
        owner: crate::core::dock::DockOwnerKey,
        notifier: &crate::platform::native::NativeNotifier,
    ) -> Result<(), String> {
        let was_dirty = self.dock_ownership.is_dirty();
        let prev_protected = self.dock_ownership.is_dock_protected(hwnd);
        self.dock_ownership.claim_tentative_owner(hwnd, owner)?;
        if !notifier.try_claim_dock_protected(hwnd) {
            if !prev_protected {
                self.dock_ownership.release_hwnd(hwnd);
                if !was_dirty {
                    self.dock_ownership.mark_synced();
                }
            }
            return Err("native_mutation_in_progress".to_string());
        }
        if !was_dirty {
            self.dock_ownership.mark_synced();
        }
        Ok(())
    }

    /// Release all ownership entries for a typed [`crate::core::dock::DockOwnerKey`]
    /// and publish the updated protection set synchronously.
    pub fn release_dock_owner(
        &mut self,
        owner: &crate::core::dock::DockOwnerKey,
        notifier: &crate::platform::native::NativeNotifier,
    ) {
        self.dock_ownership.release_owner(owner);
        if self.dock_ownership.is_dirty() {
            notifier.sync_dock_protected(self.dock_ownership.protected_hwnds());
            self.dock_ownership.mark_synced();
        }
    }

    /// Release any dock ownership role (`Docked` or `ManagedTarget`) held by
    /// `hwnd` and publish the updated protection set synchronously.
    #[allow(dead_code)] // Stage 1 dock teardown entry point; exercised by Stage 0 tests
    pub fn release_dock_hwnd(
        &mut self,
        hwnd: isize,
        notifier: &crate::platform::native::NativeNotifier,
    ) {
        self.dock_ownership.release_hwnd(hwnd);
        if self.dock_ownership.is_dirty() {
            notifier.sync_dock_protected(self.dock_ownership.protected_hwnds());
            self.dock_ownership.mark_synced();
        }
    }

    /// Validate a candidate dock reservation against the current raw work area,
    /// existing committed reservations, and the window's required actual landed
    /// visible rect, then commit it only if the tiling floor holds and the dock
    /// does not overlap the resulting effective work area.
    #[allow(dead_code)] // Stage 0/1 dock commit entry point; exercised by tests
    pub fn commit_dock_reservation(
        &mut self,
        candidate: crate::core::dock::DockReservation,
        actual_dock_rect: crate::core::engine_core::Rect,
    ) -> Result<crate::core::engine_core::Rect, crate::core::dock::DockReservationError> {
        let existing: Vec<crate::core::dock::DockReservation> = self
            .dock_runtime
            .committed_reservations
            .iter()
            .map(crate::core::dock::SlotDockReservation::as_reservation)
            .collect();
        let effective = crate::core::dock::validate_dock_reservation(
            self.raw_work_area(),
            &existing,
            candidate,
            actual_dock_rect,
        )?;
        let slot_id = format!("slot-{}", self.dock_runtime.committed_reservations.len());
        self.dock_runtime
            .committed_reservations
            .push(crate::core::dock::SlotDockReservation {
                slot_id,
                side: candidate.side,
                extent_px: candidate.extent_px,
                gap_px: 0,
            });
        self.dock_runtime
            .refresh_tiling_deferred(self.raw_work_area());
        Ok(effective)
    }

    /// Atomically validate and replace the committed dock reservation set for
    /// `generation` against actual observed landed rects and preserved
    /// `quarantined_exclusions`.
    pub fn replace_dock_reservations(
        &mut self,
        generation: u64,
        entries: Vec<(
            crate::core::dock::SlotDockReservation,
            crate::core::engine_core::Rect,
        )>,
    ) -> Result<crate::core::engine_core::Rect, String> {
        let raw = self.raw_work_area();
        self.dock_runtime
            .replace_committed_reservations(raw, generation, entries)
    }

    /// Load the last-zone sidecar once, from the seam-aware path
    /// (`last_zones_path()`), so `Inner::new` never touches the real user
    /// sidecar in tests. A memory seeded directly by a test (non-empty)
    /// is preserved instead of being overwritten by the disk load.
    pub fn ensure_last_zones_loaded(&mut self) {
        if self.last_zones_loaded {
            return;
        }
        self.last_zones_loaded = true;
        if self.last_zones.total_entries() == 0 {
            let path = self.last_zones_path();
            self.last_zones = super::last_zones::LastZoneMemory::load_from(&path);
        }
    }

    /// Sidecar path for the last-zone memory: next to the config file the
    /// `save_path` test seam points at, or next to the production config.
    pub fn last_zones_path(&self) -> PathBuf {
        match &self.save_path {
            Some(path) => {
                let mut sidecar = path.clone();
                sidecar.pop();
                sidecar.push("last_zones.json");
                sidecar
            }
            None => super::last_zones::LastZoneMemory::default_path(),
        }
    }

    /// Record that `hwnd` was snapped into `zone_ids` under `profile`:
    /// resolve the window's exe path via pid (the `auto_snap_window`
    /// pattern), normalize it to an app key, and persist the sidecar on
    /// change. Unresolvable windows (dead handle, unknown pid/path) are
    /// skipped silently.
    ///
    /// Fix 4 (defer-disk-persistence): while a rename/delete persist is
    /// pending, the record still lands in the (already renamed/purged)
    /// in-memory map — so a record under the new name is correct with no
    /// save-time merge — but the sidecar write is deferred to the next
    /// successful full Save. With no pending persist, records keep the
    /// historical immediate persistence.
    pub fn record_last_zone(&mut self, profile: &str, hwnd: isize, zone_ids: &[i32]) {
        if zone_ids.is_empty() {
            return;
        }
        self.ensure_last_zones_loaded();
        let h = windows::Win32::Foundation::HWND(hwnd as *mut _);
        let pid = crate::platform::win32::window_pid(h);
        if pid == 0 {
            return;
        }
        let Some(exe_path) = crate::platform::win32::process_path(pid) else {
            return;
        };
        if exe_path.is_empty() {
            return;
        }
        let app_key = super::last_zones::app_key_for_path(&exe_path);
        if self.last_zones.record(profile, &app_key, zone_ids) && !self.last_zones_persist_pending {
            let path = self.last_zones_path();
            self.last_zones.save_to(&path);
        }
    }

    /// Move last-zone entries from `old` to `new` after a successful
    /// profile rename, in memory only (Fix 4): the sidecar on disk is
    /// NOT touched until the next successful full Save, so Undo/Revert
    /// can still abandon the rename without losing history. Sets the
    /// deferred-persist flag iff anything actually changed. Loads
    /// lazily first so an unloaded empty memory is never saved over
    /// the sidecar.
    pub fn rename_last_zone_profile(&mut self, old: &str, new: &str) -> bool {
        self.ensure_last_zones_loaded();
        let changed = self.last_zones.rename_profile(old, new);
        if changed {
            self.last_zones_persist_pending = true;
        }
        changed
    }

    /// Purge last-zone entries for `name` after a successful profile
    /// delete, in memory only (Fix 4 — see
    /// [`Self::rename_last_zone_profile`]). Loads lazily first.
    pub fn purge_last_zone_profile(&mut self, name: &str) -> bool {
        self.ensure_last_zones_loaded();
        let changed = self.last_zones.purge_profile(name);
        if changed {
            self.last_zones_persist_pending = true;
        }
        changed
    }

    /// Fix 4 flush, called only after a successful FULL config save
    /// (`save` / `save_to`): reconcile the in-memory sidecar against
    /// the just-saved profiles (drop keys whose profile no longer
    /// exists — e.g. rename → Undo → Save, where the renamed history
    /// is dropped rather than persisted under an orphan name), persist
    /// the sidecar iff a rename/delete persist is pending or the
    /// reconcile dropped anything, then clear the pending flag.
    ///
    /// Gate: when the sidecar was never loaded and nothing is pending,
    /// skip entirely — a plain Save must never load/persist untouched
    /// memory (and must never touch the real user sidecar from a
    /// default `Inner` in tests). Partial saves never call this, so
    /// they neither persist memory nor clear pending. On save failure
    /// this is never reached, so pending is retained and disk is
    /// untouched.
    fn flush_last_zones_after_full_save(&mut self, saved_config_path: &Path) {
        if !self.last_zones_loaded && !self.last_zones_persist_pending {
            return;
        }
        let valid: Vec<String> = self.draft.profiles.keys().cloned().collect();
        let map_before = self.last_zones.map.len();
        self.last_zones
            .map
            .retain(|profile, _| valid.contains(profile));
        let order_before = self.last_zones.order.len();
        self.last_zones
            .order
            .retain(|(profile, _)| valid.contains(profile));
        let reconciled =
            self.last_zones.map.len() != map_before || self.last_zones.order.len() != order_before;
        if self.last_zones_persist_pending || reconciled {
            let mut sidecar = saved_config_path.to_path_buf();
            sidecar.pop();
            sidecar.push("last_zones.json");
            self.last_zones.save_to(&sidecar);
        }
        self.last_zones_persist_pending = false;
    }

    /// Fix 4 abandon path, shared by `revert_draft` and disk reload:
    /// when the sidecar memory was loaded, reload it from disk via the
    /// seam-aware `last_zones_path()` (discarding in-memory
    /// rename/delete/record mutations since the last persist — the
    /// disk sidecar was never touched while pending, so this is a
    /// clean restore). When it was never loaded, leave memory
    /// untouched and `last_zones_loaded` false, so a default `Inner`
    /// (e.g. `save_path = None` in tests) never reads the real user
    /// sidecar. Clears the pending flag either way.
    fn reload_last_zones_guarded(&mut self) {
        if self.last_zones_loaded {
            let path = self.last_zones_path();
            self.last_zones = super::last_zones::LastZoneMemory::load_from(&path);
        }
        self.last_zones_persist_pending = false;
    }

    /// Perf H3: invalidate the cached draft serialization. Must be called
    /// after any direct `draft` mutation that is not already covered by
    /// [`Self::push_history`] (which bumps first thing) or by the
    /// whole-draft restores (`apply_snapshot` / `revert_draft` /
    /// `apply_reloaded_config`, which bump internally). Production sites
    /// without `push_history`: `CustomAppAdd` / `CustomAppRemove` in
    /// `commands.rs` (including their save-failure rollbacks).
    pub fn bump_draft_rev(&mut self) {
        self.draft_rev = self.draft_rev.wrapping_add(1);
        *self.cached_draft_json.borrow_mut() = None;
    }

    /// Serialized draft, served from the revision-keyed cache when the
    /// revision is unchanged since the last serialization.
    fn draft_json(&self) -> String {
        if let Some((rev, json)) = self.cached_draft_json.borrow().as_ref() {
            if *rev == self.draft_rev {
                return json.clone();
            }
        }
        let json = serde_json::to_string(&self.draft).unwrap_or_default();
        *self.cached_draft_json.borrow_mut() = Some((self.draft_rev, json.clone()));
        json
    }

    /// D2: the draft is dirty when its serialization differs from the last
    /// saved/loaded baseline. `AppConfig` uses `BTreeMap`, so serialization is
    /// deterministic and this comparison is stable. Perf H3: compares the
    /// cached serialization without re-serializing when the draft revision
    /// is unchanged.
    pub fn is_dirty(&self) -> bool {
        if let Some((rev, json)) = self.cached_draft_json.borrow().as_ref() {
            if *rev == self.draft_rev {
                return *json != self.last_saved_json;
            }
        }
        self.draft_json() != self.last_saved_json
    }

    /// Current history snapshot (without pushing). Captures all four dimensions
    /// that profile/zone commands can mutate atomically with the draft.
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            cfg_json: self.draft_json(),
            selected_zone: self.selected_zone,
            selected_profile: self.selected_profile.clone(),
            applied_profile: self.applied_profile.clone(),
        }
    }

    /// Record the current state as a new undo point. No-op when unchanged.
    pub fn push_history(&mut self) {
        // Bump FIRST: handlers mutate the draft before calling this, so any
        // serialization cached at the old revision must be invalidated
        // before `snapshot()` reads the draft.
        self.bump_draft_rev();
        let snap = self.snapshot();
        if self.history.get(self.hindex) == Some(&snap) {
            return;
        }
        self.history.truncate(self.hindex + 1);
        self.history.push(snap);
        let depth = self.draft.settings.undo_depth.max(1);
        if self.history.len() > depth {
            self.history.remove(0);
        }
        self.hindex = self.history.len() - 1;
    }

    /// Restore a history snapshot into the draft and the two runtime profile
    /// dimensions. All-or-nothing: an invalid `cfg_json` leaves every dimension
    /// untouched. Profile names are restored only when they exist in the
    /// restored draft, so no undo/redo can leave a dangling name behind.
    pub fn apply_snapshot(&mut self, snap: &Snapshot) {
        let Ok(cfg) = serde_json::from_str::<AppConfig>(&snap.cfg_json) else {
            tracing::warn!("undo snapshot failed to deserialize; state left unchanged");
            return;
        };
        self.draft = cfg;
        // Guarantee the restored config has a valid active profile before any
        // fallback reads `active_profile` below.
        self.draft.validate();
        // Perf H3: whole-draft restore — cached serialization is stale.
        // (Not seeded from `snap.cfg_json`: `validate()` may have repaired
        // the draft, so its serialization can differ.)
        self.bump_draft_rev();
        self.selected_zone = snap.selected_zone;

        // Apply/Select are operational actions that do NOT create a history
        // point. Undo/redo must not rewind a still-valid current profile name —
        // doing so would make the UI claim a profile is applied while Windows
        // are still arranged per the newer one. Precedence for each dimension:
        //   1. current name, if it exists in the restored draft -> keep it;
        //   2. else the snapshot's name, if it exists -> restore it (repairs
        //      rename/delete undo, where the current name went stale);
        //   3. else Selected falls back to the restored active profile and
        //      Applied is cleared (the ProfileDelete D-rule).
        if !self.draft.profiles.contains_key(&self.selected_profile) {
            if self.draft.profiles.contains_key(&snap.selected_profile) {
                self.selected_profile = snap.selected_profile.clone();
            } else {
                self.selected_profile = self.draft.active_profile.clone();
            }
        }

        if !self.draft.profiles.contains_key(&self.applied_profile) {
            if self.draft.profiles.contains_key(&snap.applied_profile) {
                self.applied_profile = snap.applied_profile.clone();
            } else {
                self.applied_profile.clear();
            }
        }
    }

    /// Move one step back in history. Returns `false` when already at the start.
    pub fn undo(&mut self) -> bool {
        if self.hindex == 0 {
            return false;
        }
        self.hindex -= 1;
        let snap = self.history[self.hindex].clone();
        self.apply_snapshot(&snap);
        true
    }

    /// Move one step forward in history. Returns `false` at the end.
    pub fn redo(&mut self) -> bool {
        if self.hindex + 1 >= self.history.len() {
            return false;
        }
        self.hindex += 1;
        let snap = self.history[self.hindex].clone();
        self.apply_snapshot(&snap);
        true
    }

    pub fn can_undo(&self) -> bool {
        self.hindex > 0
    }

    pub fn can_redo(&self) -> bool {
        self.hindex + 1 < self.history.len()
    }

    /// Append a log line, evicting the oldest when the cap is reached.
    pub fn log(&mut self, level: &str, message: impl Into<String>) {
        let line = LogLine {
            seq: self.next_seq,
            level: level.to_string(),
            message: message.into(),
        };
        self.next_seq = self.next_seq.wrapping_add(1);
        if self.logs.len() == LOG_CAP {
            self.logs.pop_front();
        }
        self.logs.push_back(line);
    }

    /// Log lines with `seq > since`, oldest first.
    pub fn logs_since(&self, since: u64) -> Vec<LogLineDto> {
        self.logs
            .iter()
            .filter(|l| l.seq > since)
            .map(LogLineDto::from)
            .collect()
    }

    /// Discard the draft and reload it from the last saved baseline (D2
    /// `discard_dirty=true` path). Does not change applied/selected profiles.
    pub fn revert_draft(&mut self) {
        match serde_json::from_str::<AppConfig>(&self.last_saved_json) {
            Ok(cfg) => {
                self.draft = cfg;
                // Perf H3: whole-draft restore — cached serialization is stale.
                self.bump_draft_rev();
            }
            Err(e) => tracing::warn!(error = %e, "revert failed: saved baseline is invalid"),
        }
        // Fix 4: reverting the draft also abandons any deferred
        // last-zone rename/delete/record mutations (guarded reload +
        // pending clear; see `reload_last_zones_guarded`).
        self.reload_last_zones_guarded();
    }

    /// Re-read the authoritative config from disk (legacy "Reload config"
    /// hotkey / tray item). Unlike [`Self::revert_draft`], this picks up external
    /// edits and refreshes the dirty baseline, matching the pre-headless
    /// behaviour. Applied/selected names are repaired if the reloaded config no
    /// longer contains them.
    pub fn reload_from_disk(&mut self) {
        self.apply_reloaded_config(crate::core::config::load_config());
    }

    /// Apply an already-loaded config as the new authoritative baseline.
    /// Factored out of [`Self::reload_from_disk`] so the history/zone reset is
    /// unit-testable without touching the real config file.
    fn apply_reloaded_config(&mut self, cfg: AppConfig) {
        if !cfg.profiles.contains_key(&self.applied_profile) {
            self.applied_profile = cfg.active_profile.clone();
        }
        if !cfg.profiles.contains_key(&self.selected_profile) {
            self.selected_profile = cfg.active_profile.clone();
        }
        self.draft = cfg.clone();
        self.last_saved_json = serde_json::to_string(&cfg).unwrap_or_default();
        // Perf H3: whole-draft replace. The draft is exactly `cfg`, so the
        // fresh baseline serialization is also the draft's — seed the cache.
        self.bump_draft_rev();
        *self.cached_draft_json.borrow_mut() = Some((self.draft_rev, self.last_saved_json.clone()));
        // `selected_zone` indexes the zones shown in the editor. Keep it only
        // while it still addresses a real zone in the reloaded draft; otherwise
        // clear it to the same -1 sentinel a fresh `Inner` uses.
        let zone_count = self.draft.active().zones.len();
        if self.selected_zone < 0 || self.selected_zone as usize >= zone_count {
            self.selected_zone = -1;
        }
        // A reload replaces the whole draft. Any pre-reload undo/redo entry
        // would restore a stale snapshot over the freshly loaded config, so
        // start a brand-new history at this (now coherent) baseline.
        self.history = vec![self.snapshot()];
        self.hindex = 0;
        // Fix 4: a disk reload likewise abandons deferred last-zone
        // mutations (guarded reload + pending clear).
        self.reload_last_zones_guarded();
        // Stage a new Apply epoch against the reloaded dock config so live docks
        // can be reconciled (removed slots detached, modified slots relayouted)
        // without allowing any pre-reload transaction to promote (§7.2).
        let reloaded_dock = self.draft.dock.clone();
        if reloaded_dock.validate_strict().is_ok() {
            self.begin_dock_apply_epoch(&reloaded_dock);
        }
    }

    /// Authoritative zone geometry + short labels for the selected profile.
    ///
    /// Both the overlay cache (worker → native `SetZones`) and the `MoveWindow`
    /// command MUST derive their geometry from this single source. They key off
    /// `selected_profile` (the operational profile used by every other action —
    /// apply, launch, hotkeys), so a Home `select` that leaves the draft's
    /// `active_profile` unchanged cannot make the overlay show one profile's
    /// zones while the drop snaps to another's.
    ///
    /// `label` is native-only visualization data (WP5): it is not a new
    /// persisted field and never affects the final move decision. The native
    /// cached rectangle is never authoritative — the worker re-derives it from
    /// this method at release time before issuing `MoveWindow`.
    pub fn drag_zones(&self) -> Vec<OverlayZone> {
        let Ok(area) = self.effective_work_area_for_tiling() else {
            return Vec::new();
        };
        let mut cfg = self.draft.clone();
        cfg.active_profile = self.selected_profile.clone();
        let profile = cfg.active();
        let geometry = crate::core::engine_core::compute_zones(profile, area);
        // `compute_zones` maps 1:1 over `profile.zones` in order, so zipping
        // preserves the id → label association without a second lookup.
        geometry
            .into_iter()
            .zip(profile.zones.iter())
            .map(|((id, rect), zone)| OverlayZone {
                id,
                rect,
                label: zone.label.clone(),
            })
            .collect()
    }

    /// Native-only overlay payload view (visualization / hit-testing only).
    /// Reuses the exact geometry from [`Self::drag_zones`]; the worker remains
    /// authoritative for the final `MoveWindow` decision.
    pub fn overlay_zones(&self) -> Vec<OverlayZone> {
        self.drag_zones()
    }

    /// Snapshot of the fields needed to rebuild the native tray menu.
    pub fn tray_menu_state(&self) -> crate::core::contracts::commands::TrayMenuState {
        let eff = self.effective_runtime_dock_config();
        let dock_slots = eff
            .slots
            .iter()
            .map(|slot| {
                let rel_binding = self.dock_runtime.relative_bindings.get(&slot.id);
                let rt_opt = self.dock_runtime.slots.get(&slot.id);
                let in_group_tx = self
                    .dock_runtime
                    .active_group_transactions
                    .values()
                    .any(|tx| tx.participants.iter().any(|p| p.id == slot.id));
                let status_label = if !eff.enabled || !slot.enabled {
                    "Disabled".to_string()
                } else if let Some(rb) = rel_binding {
                    if self.dock_runtime.queue.is_quarantined(rb.hwnd) {
                        "Quarantined".to_string()
                    } else if self.dock_runtime.visibility_tokens.contains_key(&slot.id) {
                        "Minimized".to_string()
                    } else {
                        "Docked".to_string()
                    }
                } else if in_group_tx {
                    "Docking".to_string()
                } else {
                    rt_opt
                        .map(|rt| rt.status.to_dto().label().to_string())
                        .unwrap_or_else(|| "Waiting".to_string())
                };
                let active = eff.enabled
                    && slot.enabled
                    && (rt_opt.is_some_and(|rt| rt.attached_hwnd().is_some())
                        || rel_binding.is_some());
                let side = match &slot.placement {
                    crate::core::config::DockPlacement::ScreenEdge => format!("{:?}", slot.side),
                    crate::core::config::DockPlacement::Relative {
                        anchor, geometry, ..
                    } => {
                        let anchor_lbl = match anchor {
                            crate::core::config::DockAnchorRef::App { anchor_id } => eff
                                .app_anchors
                                .iter()
                                .find(|a| a.id == *anchor_id)
                                .map(|a| a.name.clone())
                                .unwrap_or_else(|| anchor_id.clone()),
                            crate::core::config::DockAnchorRef::Monitor { .. } => {
                                "Monitor".to_string()
                            }
                        };
                        let geom_lbl = match geometry {
                            crate::core::config::RelativeGeometry::Edge { side, .. } => {
                                format!("{side:?}")
                            }
                            crate::core::config::RelativeGeometry::Free { .. } => {
                                "Free".to_string()
                            }
                        };
                        format!("{anchor_lbl} · {geom_lbl}")
                    }
                };
                crate::core::contracts::commands::TrayDockSlotState {
                    id: slot.id.clone(),
                    name: slot.name.clone(),
                    side,
                    enabled: eff.enabled && slot.enabled,
                    status_label,
                    active,
                }
            })
            .collect();
        crate::core::contracts::commands::TrayMenuState {
            applied: self.applied_profile.clone(),
            selected: self.selected_profile.clone(),
            profiles: self.draft.profiles.keys().cloned().collect(),
            enabled: self.layout_enabled,
            dock_enabled: eff.enabled,
            dock_slots,
        }
    }

    /// Monotonic draft revision counter (used for `DockSlotPatch` stale-edit checks).
    pub fn draft_rev(&self) -> u64 {
        self.draft_rev
    }

    /// Saved (`saved_baseline_config`) dock slot IDs. Live dock hotkey registration,
    /// `SetDockSlotHotkey` eligibility, and `save_hotkey_bindings_only` persistence all
    /// anchor to this single Saved source so unsaved Draft or Applied-only slots never
    /// alter live OS registrations or persist orphaned bindings.
    pub fn saved_dock_slot_ids(&self) -> std::collections::HashSet<String> {
        self.saved_baseline_config()
            .map(|saved| saved.dock.slots.into_iter().map(|s| s.id).collect())
            .unwrap_or_default()
    }

    /// Authoritative live OS hotkey binding map: non-dock bindings follow the active
    /// hotkey map while `dock_toggle:<id>` bindings come strictly from Saved config
    /// (`saved_baseline_config`) anchored to Saved dock slot IDs.
    pub fn live_hotkey_bindings(&self) -> std::collections::BTreeMap<String, String> {
        let empty = std::collections::HashSet::new();
        let mut map =
            crate::platform::system::combined_bindings_with_allowed_dock_slots(&self.draft, &empty);
        if let Ok(saved) = self.saved_baseline_config() {
            let saved_ids: std::collections::HashSet<&str> =
                saved.dock.slots.iter().map(|s| s.id.as_str()).collect();
            for (name, binding) in saved.hotkeys {
                if let Some(slot_id) = name.strip_prefix("dock_toggle:") {
                    if saved_ids.contains(slot_id) && !binding.trim().is_empty() {
                        map.insert(name, binding);
                    }
                }
            }
        }
        map
    }

    /// Remove orphaned `dock_toggle:<id>` keys from `self.draft.hotkeys` whose
    /// slot ID no longer exists in `self.draft.dock.slots`.
    fn prune_orphaned_dock_hotkeys(&mut self) {
        let draft_ids: std::collections::HashSet<&str> = self
            .draft
            .dock
            .slots
            .iter()
            .map(|s| s.id.as_str())
            .collect();
        let before = self.draft.hotkeys.len();
        self.draft.hotkeys.retain(|k, _| {
            k.strip_prefix("dock_toggle:")
                .is_none_or(|sid| draft_ids.contains(sid))
        });
        if self.draft.hotkeys.len() != before {
            self.bump_draft_rev();
        }
    }

    /// Applied-profile zone rects (N1): the geometry windows were actually
    /// snapped into, as opposed to [`Self::drag_zones`] (selected profile).
    /// Sent alongside the unsnap mirror so drag-start validation can accept
    /// a window still snapped into the applied profile even after a Home
    /// select changed the selected profile without applying. Mirrors
    /// `drag_zones`' computation with `applied_profile` in place of
    /// `selected_profile`; an empty/unknown applied name yields no rects
    /// (the `active()` fallback profile has no zones).
    pub fn applied_zone_rects(&self) -> Vec<RectDto> {
        let Ok(area) = self.effective_work_area_for_tiling() else {
            return Vec::new();
        };
        let mut cfg = self.draft.clone();
        cfg.active_profile = self.applied_profile.clone();
        crate::core::engine_core::compute_zones(cfg.active(), area)
            .iter()
            .map(|(_, r)| RectDto::from(r))
            .collect()
    }

    /// Record an apply outcome for snapshot mirroring (Task 4.1). Bumps
    /// the sequence so GUI clients can sync exactly once per apply.
    pub fn record_apply(&mut self, dto: crate::api::dto::ApplyResultDto) {
        self.last_apply = Some(dto);
        self.last_apply_inactive = false;
        self.last_apply_seq = self.last_apply_seq.wrapping_add(1);
    }

    /// Record a layout-disabled (inactive) apply outcome.
    pub fn record_apply_inactive(&mut self) {
        self.last_apply = None;
        self.last_apply_inactive = true;
        self.last_apply_seq = self.last_apply_seq.wrapping_add(1);
    }

    /// Persist the current draft: write to disk, then update the dirty baseline.
    /// Writes to `save_path` when the test seam is set, otherwise to the
    /// production config path. A failed write leaves the baseline untouched,
    /// so the draft stays dirty and the caller can surface the error.
    pub fn save(&mut self) -> Result<(), String> {
        self.prune_orphaned_dock_hotkeys();
        match self.save_path.clone() {
            Some(path) => self.save_to(&path),
            None => {
                crate::core::config::save_config(&self.draft).map_err(|e| e.to_string())?;
                self.last_saved_json = serde_json::to_string(&self.draft).unwrap_or_default();
                // Perf H3: draft unchanged by a save; the new baseline is its
                // serialization, so it seeds the cache at the current revision.
                *self.cached_draft_json.borrow_mut() =
                    Some((self.draft_rev, self.last_saved_json.clone()));
                // Fix 4: only a successful full save flushes a deferred
                // last-zone persist (reconcile + persist + clear pending).
                let config_path = crate::core::config::config_path();
                self.flush_last_zones_after_full_save(&config_path);
                Ok(())
            }
        }
    }

    /// Persist the current draft to an explicit path (the seam `save` uses in
    /// tests). Mirrors `save_config`'s side effects — atomic write plus the
    /// loaded-settings refresh — via the single `save_config_to`
    /// implementation; on success the path becomes the dirty baseline.
    pub fn save_to(&mut self, path: &Path) -> Result<(), String> {
        self.prune_orphaned_dock_hotkeys();
        crate::core::config::save_config_to(path, &self.draft).map_err(|e| e.to_string())?;
        crate::core::config::refresh_loaded_settings(&self.draft.settings);
        self.last_saved_json = serde_json::to_string(&self.draft).unwrap_or_default();
        // Perf H3: see `save` — baseline serialization seeds the cache.
        *self.cached_draft_json.borrow_mut() = Some((self.draft_rev, self.last_saved_json.clone()));
        // Fix 4: flush a deferred last-zone persist only now that the
        // config write has succeeded (failure above retains pending).
        self.flush_last_zones_after_full_save(path);
        Ok(())
    }

    /// Reconstruct the saved config for a partial (single-field-group) save:
    /// from the dirty baseline (`last_saved_json`) first; if that is
    /// empty/unparsable, from the config file instead. If neither yields a
    /// config, returns an error and changes nothing — callers must never
    /// fall back to saving the full draft.
    pub(crate) fn saved_baseline_config(&self) -> Result<AppConfig, String> {
        match serde_json::from_str::<AppConfig>(&self.last_saved_json) {
            Ok(cfg) => Ok(cfg),
            Err(baseline_err) => {
                let path = self
                    .save_path
                    .clone()
                    .unwrap_or_else(crate::core::config::config_path);
                let text = std::fs::read_to_string(&path).map_err(|e| {
                    format!(
                        "saved baseline is invalid ({baseline_err}) and config file {} could not be read: {e}",
                        path.display()
                    )
                })?;
                serde_json::from_str::<AppConfig>(&text).map_err(|e| {
                    format!(
                        "saved baseline is invalid ({baseline_err}) and config file {} could not be parsed: {e}",
                        path.display()
                    )
                })
            }
        }
    }

    /// Write a patched saved config (see [`Self::saved_baseline_config`]) to
    /// disk and, only on success, make it the new dirty baseline. Settings
    /// did not change in a partial save, so `refresh_loaded_settings` is
    /// intentionally not called. A failed write leaves the baseline
    /// untouched.
    ///
    /// Fix 4: partial saves must NOT flush deferred last-zone memory and
    /// must NOT clear `last_zones_persist_pending` — they do not change
    /// profile names, and flushing here would reintroduce premature
    /// persistence. Only a successful full `save`/`save_to` flushes.
    fn persist_patched_saved(&mut self, saved: &AppConfig) -> Result<(), String> {
        match self.save_path.clone() {
            Some(path) => {
                crate::core::config::save_config_to(&path, saved).map_err(|e| e.to_string())?
            }
            None => crate::core::config::save_config_to(&crate::core::config::config_path(), saved)
                .map_err(|e| e.to_string())?,
        }
        self.last_saved_json = serde_json::to_string(saved).unwrap_or_default();
        Ok(())
    }

    /// Persist ONLY the draft's `custom_apps`, leaving every other unsaved
    /// draft edit unsaved (Task P1).
    ///
    /// The saved config is reconstructed from the dirty baseline
    /// (`last_saved_json`); if that is empty/unparsable the config file is
    /// read instead. If neither yields a config, this returns an error and
    /// changes nothing — it never falls back to saving the full draft.
    /// On success the baseline becomes the patched saved config, so dirty
    /// state is exactly what it was before the custom-app change: other
    /// unsaved edits stay dirty and a clean draft stays clean. Settings did
    /// not change, so `refresh_loaded_settings` is intentionally not called.
    pub fn save_custom_apps_only(&mut self) -> Result<(), String> {
        let mut saved = self.saved_baseline_config()?;
        saved.custom_apps = self.draft.custom_apps.clone();
        self.persist_patched_saved(&saved)
    }

    /// Persist ONLY the draft's hotkey bindings — the global `hotkeys` map
    /// and each profile's `hotkey` — leaving every other unsaved draft edit
    /// unsaved. Mirrors [`Self::save_custom_apps_only`] (Task P1 class):
    /// baseline-first reconstruction, file fallback, error changes nothing,
    /// baseline updated only on success, no `refresh_loaded_settings`.
    ///
    /// A draft profile that is missing from the saved config is skipped:
    /// the hotkey handlers never add profiles, so such a profile is itself
    /// an unsaved edit and its hotkey stays unsaved (and the draft stays
    /// dirty) until a full save.
    pub fn save_hotkey_bindings_only(&mut self) -> Result<(), String> {
        let mut saved = self.saved_baseline_config()?;
        let saved_slot_ids: std::collections::HashSet<&str> =
            saved.dock.slots.iter().map(|s| s.id.as_str()).collect();
        let draft_slot_ids: std::collections::HashSet<&str> = self
            .draft
            .dock
            .slots
            .iter()
            .map(|s| s.id.as_str())
            .collect();
        let mut next_hotkeys = std::collections::BTreeMap::new();
        for (name, binding) in &self.draft.hotkeys {
            if let Some(slot_id) = name.strip_prefix("dock_toggle:") {
                if !saved_slot_ids.contains(slot_id) {
                    continue;
                }
            }
            next_hotkeys.insert(name.clone(), binding.clone());
        }
        // Preserve saved dock_toggle:<id> bindings for saved slots deleted only in unsaved Draft.
        for (name, binding) in &saved.hotkeys {
            if let Some(slot_id) = name.strip_prefix("dock_toggle:") {
                if saved_slot_ids.contains(slot_id)
                    && !draft_slot_ids.contains(slot_id)
                    && !next_hotkeys.contains_key(name)
                {
                    next_hotkeys.insert(name.clone(), binding.clone());
                }
            }
        }
        saved.hotkeys = next_hotkeys;
        for (name, profile) in &self.draft.profiles {
            if let Some(saved_profile) = saved.profiles.get_mut(name) {
                saved_profile.hotkey = profile.hotkey.clone();
            }
        }
        self.persist_patched_saved(&saved)
    }

    /// Stage a new explicit Apply epoch for `next_dock` (§7.2).
    ///
    /// Increments `apply_epoch` (never incremented by automatic relayouts),
    /// updates global applied dock flags, and stages `pending_apply_slots` /
    /// `pending_apply_removals` so each slot promotes into `applied_dock_slots`
    /// ONLY when its originating transaction for this `apply_epoch` settles cleanly.
    pub fn begin_dock_apply_epoch(&mut self, next_dock: &crate::core::config::DockConfig) -> u64 {
        let epoch = self.dock_runtime.bump_apply_epoch();
        self.dock_runtime.applied_dock_global = next_dock.clone();
        self.dock_runtime.pending_apply_slots.clear();
        self.dock_runtime.pending_apply_removals.clear();
        self.dock_runtime.pending_apply_anchors.clear();
        self.dock_runtime.pending_apply_anchor_removals.clear();
        self.dock_runtime.ready_apply_txs.clear();

        let enabled_anchor_ids: std::collections::HashSet<&str> = if next_dock.enabled {
            next_dock
                .app_anchors
                .iter()
                .map(|a| a.id.as_str())
                .collect()
        } else {
            std::collections::HashSet::new()
        };
        if next_dock.enabled {
            for anchor in &next_dock.app_anchors {
                self.dock_runtime.pending_apply_anchors.insert(
                    anchor.id.clone(),
                    super::dock::PendingApplyAnchor {
                        apply_epoch: epoch,
                        originating_tx_id: 0,
                        config: anchor.clone(),
                    },
                );
            }
        }
        let prev_anchor_ids: std::collections::BTreeSet<String> = self
            .dock_runtime
            .applied_dock_anchors
            .keys()
            .cloned()
            .collect();
        for prev_aid in prev_anchor_ids {
            if !enabled_anchor_ids.contains(prev_aid.as_str()) {
                self.dock_runtime.pending_apply_anchor_removals.insert(
                    prev_aid,
                    super::dock::PendingApplyAnchorRemoval {
                        apply_epoch: epoch,
                        originating_tx_id: 0,
                    },
                );
            }
        }

        let enabled_ids: std::collections::HashSet<&str> = if next_dock.enabled {
            next_dock
                .slots
                .iter()
                .filter(|s| s.enabled)
                .map(|s| s.id.as_str())
                .collect()
        } else {
            std::collections::HashSet::new()
        };

        if next_dock.enabled {
            for slot in &next_dock.slots {
                if slot.enabled {
                    self.dock_runtime.pending_apply_slots.insert(
                        slot.id.clone(),
                        super::dock::PendingApplySlot {
                            apply_epoch: epoch,
                            originating_tx_id: 0,
                            config: slot.clone(),
                        },
                    );
                }
            }
        }

        // Collect every previously applied, live-attached, reserved, or excluded slot ID
        // so an Apply that cancels a prior pending Apply epoch (before its slots settled
        // into `applied_dock_slots`) still queues removals and detaches them cleanly.
        let mut prev_ids: std::collections::BTreeSet<String> = self
            .dock_runtime
            .applied_dock_slots
            .keys()
            .cloned()
            .collect();
        prev_ids.extend(self.dock_runtime.slots.keys().cloned());
        prev_ids.extend(
            self.dock_runtime
                .committed_reservations
                .iter()
                .map(|r| r.slot_id.clone()),
        );
        prev_ids.extend(self.dock_runtime.occupied_exclusions.keys().cloned());
        for prev_id in prev_ids {
            if !enabled_ids.contains(prev_id.as_str()) {
                self.dock_runtime.pending_apply_removals.insert(
                    prev_id,
                    super::dock::PendingApplyRemoval {
                        apply_epoch: epoch,
                        originating_tx_id: 0,
                    },
                );
            }
        }
        // Drop any queued busy-claim retries for slots disabled, removed, or whose target
        // spec changed in this Apply epoch so a stale busy retry can never attach the wrong window.
        let enabled_targets: std::collections::HashMap<&str, &crate::core::config::DockTargetSpec> =
            if next_dock.enabled {
                next_dock
                    .slots
                    .iter()
                    .filter(|s| s.enabled)
                    .map(|s| (s.id.as_str(), &s.target))
                    .collect()
            } else {
                std::collections::HashMap::new()
            };
        self.dock_runtime.busy_claims.retain(|b| {
            enabled_targets
                .get(b.slot_id.as_str())
                .is_some_and(|t| **t == b.target)
        });
        self.dock_runtime.mark_native_sync_dirty();
        epoch
    }

    /// Reconstruct the authoritative Applied [`DockConfig`] (isolated from unsaved
    /// `Draft` edits, §7.2): uses `applied_dock_global` flags with the settled
    /// per-slot configs from `applied_dock_slots` in deterministic order.
    pub fn applied_dock_config(&self) -> crate::core::config::DockConfig {
        let mut cfg = self.dock_runtime.applied_dock_global.clone();
        let mut slots = Vec::with_capacity(self.dock_runtime.applied_dock_slots.len());
        let mut seen = std::collections::HashSet::new();
        for global_slot in &self.dock_runtime.applied_dock_global.slots {
            if let Some(settled) = self.dock_runtime.applied_dock_slots.get(&global_slot.id) {
                slots.push(settled.clone());
                seen.insert(global_slot.id.as_str());
            }
        }
        for (id, settled) in &self.dock_runtime.applied_dock_slots {
            if !seen.contains(id.as_str()) {
                slots.push(settled.clone());
            }
        }
        cfg.slots = slots;

        let mut anchors = Vec::with_capacity(self.dock_runtime.applied_dock_anchors.len());
        let mut seen_anchors = std::collections::HashSet::new();
        for global_anchor in &self.dock_runtime.applied_dock_global.app_anchors {
            if let Some(settled) = self
                .dock_runtime
                .applied_dock_anchors
                .get(&global_anchor.id)
            {
                anchors.push(settled.clone());
                seen_anchors.insert(global_anchor.id.as_str());
            }
        }
        for (id, settled) in &self.dock_runtime.applied_dock_anchors {
            if !seen_anchors.contains(id.as_str()) {
                anchors.push(settled.clone());
            }
        }
        cfg.app_anchors = anchors;
        cfg
    }

    /// Reconstruct the effective runtime [`DockConfig`]: starts from the
    /// authoritative [`Self::applied_dock_config`] and overlays runtime-only
    /// global/per-slot toggle overrides (`DockToggleAll` / `DockToggleSlot`)
    /// without mutating Draft, Saved, or Applied.
    pub fn effective_runtime_dock_config(&self) -> crate::core::config::DockConfig {
        let mut cfg = self.applied_dock_config();
        if let Some(ov) = self.dock_runtime.runtime_enabled_override {
            cfg.enabled = ov;
        }
        for slot in &mut cfg.slots {
            if let Some(&ov) = self
                .dock_runtime
                .runtime_slot_enabled_overrides
                .get(&slot.id)
            {
                slot.enabled = ov;
            }
        }
        cfg
    }

    /// Reconstruct the single authoritative [`DockConfig`] used for live window matching
    /// and attachment across `WindowShown`, overflow recovery (`DockReconcile`),
    /// pre-timeout startup scans, `step_busy_claims`, `DockAttachWindow`, `DockRetrySlot`,
    /// and native `watching_show` sync: overlays current-epoch `pending_apply_slots`
    /// (and excludes `pending_apply_removals` or pending-disabled slots) onto
    /// [`Self::applied_dock_config`] without promoting them into `applied_dock_slots`,
    /// and then applies any active runtime-only toggle overrides on top.
    pub fn matching_dock_config(&self) -> crate::core::config::DockConfig {
        let mut cfg = self.applied_dock_config();
        let cur_epoch = self.dock_runtime.apply_epoch();
        if cur_epoch > 0 {
            if !self.dock_runtime.pending_apply_removals.is_empty() {
                cfg.slots
                    .retain(|s| !self.dock_runtime.pending_apply_removals.contains_key(&s.id));
            }
            for (sid, entry) in &self.dock_runtime.pending_apply_slots {
                if entry.apply_epoch != cur_epoch {
                    continue;
                }
                if !entry.config.enabled {
                    cfg.slots.retain(|s| s.id != *sid);
                    continue;
                }
                cfg.enabled = true;
                if let Some(existing) = cfg.slots.iter_mut().find(|s| s.id == *sid) {
                    *existing = entry.config.clone();
                } else {
                    cfg.slots.push(entry.config.clone());
                }
            }
            if !self.dock_runtime.pending_apply_anchor_removals.is_empty() {
                cfg.app_anchors.retain(|a| {
                    !self
                        .dock_runtime
                        .pending_apply_anchor_removals
                        .contains_key(&a.id)
                });
            }
            for (aid, entry) in &self.dock_runtime.pending_apply_anchors {
                if entry.apply_epoch != cur_epoch {
                    continue;
                }
                if let Some(existing) = cfg.app_anchors.iter_mut().find(|a| a.id == *aid) {
                    *existing = entry.config.clone();
                } else {
                    cfg.app_anchors.push(entry.config.clone());
                }
            }
        }
        if let Some(ov) = self.dock_runtime.runtime_enabled_override {
            cfg.enabled = ov;
        }
        for slot in &mut cfg.slots {
            if let Some(&ov) = self
                .dock_runtime
                .runtime_slot_enabled_overrides
                .get(&slot.id)
            {
                slot.enabled = ov;
            }
        }
        cfg
    }

    /// Build the authoritative [`crate::core::contracts::dto::DockStateDto`]
    /// projecting Applied, Saved, Draft, and live runtime override/status state.
    pub fn dock_state_dto(&self) -> crate::core::contracts::dto::DockStateDto {
        self.dock_state_dto_with_notifier(None)
    }

    /// Like [`Self::dock_state_dto`], optionally combining `zoneflow-native`'s DPI awareness
    /// status with the worker's own status via [`Self::effective_dpi_status`].
    pub fn dock_state_dto_with_notifier(
        &self,
        notifier: Option<&crate::platform::native::NativeNotifier>,
    ) -> crate::core::contracts::dto::DockStateDto {
        use crate::core::contracts::dto::{
            DockAnchorRuntimeDto, DockAnchorStatusDto, DockAppliedGlobalDto, DockSlotRuntimeDto,
            DockSlotStatusDto, DockStateDto, DockWindowCandidateDto, WindowIdentityDto,
        };
        let raw = self.raw_work_area();
        let eff_area = self.effective_work_area();
        let applied_global = &self.dock_runtime.applied_dock_global;
        let eff_cfg = self.effective_runtime_dock_config();
        let saved_cfg = self.saved_baseline_config().ok();
        let saved_slots: std::collections::HashMap<String, crate::core::config::DockSlotConfig> =
            saved_cfg
                .as_ref()
                .map(|c| {
                    c.dock
                        .slots
                        .iter()
                        .map(|s| (s.id.clone(), s.clone()))
                        .collect()
                })
                .unwrap_or_default();
        let saved_anchors: std::collections::HashMap<String, crate::core::config::AppAnchorConfig> =
            saved_cfg
                .as_ref()
                .map(|c| {
                    c.dock
                        .app_anchors
                        .iter()
                        .map(|a| (a.id.clone(), a.clone()))
                        .collect()
                })
                .unwrap_or_default();

        // Collect all slot IDs in deterministic display order: Draft order first,
        // then any Applied/runtime-only slots not present in Draft (e.g. unsaved deletes).
        let mut ordered_ids: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for s in &self.draft.dock.slots {
            if seen.insert(s.id.clone()) {
                ordered_ids.push(s.id.clone());
            }
        }
        for id in self.dock_runtime.applied_dock_slots.keys() {
            if seen.insert(id.clone()) {
                ordered_ids.push(id.clone());
            }
        }
        for id in self.dock_runtime.slots.keys() {
            if seen.insert(id.clone()) {
                ordered_ids.push(id.clone());
            }
        }
        for (id, binding) in &self.dock_runtime.relative_bindings {
            if !binding.owner_key.is_anchor_group() && seen.insert(id.clone()) {
                ordered_ids.push(id.clone());
            }
        }

        let cur_epoch = self.dock_runtime.apply_epoch();

        let slots = ordered_ids
            .into_iter()
            .map(|id| {
                let draft_slot = self.draft.dock.slots.iter().find(|s| s.id == id);
                let saved_slot = saved_slots.get(&id);
                let applied_slot = self.dock_runtime.applied_dock_slots.get(&id);
                let rt = self.dock_runtime.slots.get(&id);
                let rel_binding = self.dock_runtime.relative_bindings.get(&id);
                let in_group_tx = self
                    .dock_runtime
                    .active_group_transactions
                    .values()
                    .any(|tx| tx.participants.iter().any(|p| p.id == id));
                let runtime_ov = self
                    .dock_runtime
                    .runtime_slot_enabled_overrides
                    .get(&id)
                    .copied();
                let applied_enabled = applied_slot.is_some_and(|s| s.enabled);
                let effective_enabled = eff_cfg.enabled && runtime_ov.unwrap_or(applied_enabled);

                let attached_identity_ref = rt
                    .and_then(|r| r.attached_identity.as_ref())
                    .or_else(|| rel_binding.map(|b| &b.identity));
                let attached_hwnd = attached_identity_ref.map(|i| i.hwnd);
                let attached_identity = attached_identity_ref.map(|i| WindowIdentityDto {
                    hwnd: i.hwnd,
                    pid: i.pid,
                    process_creation_time: i.process_creation_time,
                    exe_path_normalized: i.exe_path_normalized.clone(),
                    class_name: i.class_name.clone(),
                });
                let attached_exe = attached_identity_ref.map(|i| i.exe_path_normalized.clone());
                let attached_title = attached_hwnd.and_then(|h| {
                    let t = crate::platform::win32::window_title(windows::Win32::Foundation::HWND(
                        h as *mut _,
                    ));
                    if t.is_empty() {
                        None
                    } else {
                        Some(t)
                    }
                });

                let has_pending_apply = self
                    .dock_runtime
                    .pending_apply_slots
                    .get(&id)
                    .is_some_and(|e| e.apply_epoch > 0 && e.apply_epoch == cur_epoch);
                let pending_apply_enabled = self
                    .dock_runtime
                    .pending_apply_slots
                    .get(&id)
                    .is_some_and(|e| {
                        e.apply_epoch > 0 && e.apply_epoch == cur_epoch && e.config.enabled
                    });
                let has_active_runtime_status = rt.is_some_and(|r| {
                    matches!(
                        r.status,
                        crate::api::dock::DockSlotStatus::Ambiguous
                            | crate::api::dock::DockSlotStatus::CompetingSlots
                            | crate::api::dock::DockSlotStatus::RelayoutInFlight
                            | crate::api::dock::DockSlotStatus::Quarantined
                    )
                });
                let status = if let Some(rb) = rel_binding {
                    if self.dock_runtime.queue.is_quarantined(rb.hwnd) {
                        DockSlotStatusDto::Quarantined
                    } else if self.dock_runtime.visibility_tokens.contains_key(&id) {
                        DockSlotStatusDto::Minimized
                    } else {
                        DockSlotStatusDto::Attached
                    }
                } else if in_group_tx {
                    DockSlotStatusDto::RelayoutInFlight
                } else if !effective_enabled
                    && !pending_apply_enabled
                    && attached_hwnd.is_none()
                    && !has_active_runtime_status
                {
                    DockSlotStatusDto::Disabled
                } else {
                    rt.map(|r| r.status.to_dto()).unwrap_or_else(|| {
                        if effective_enabled || pending_apply_enabled {
                            DockSlotStatusDto::Watching
                        } else {
                            DockSlotStatusDto::Disabled
                        }
                    })
                };

                let ambiguous_candidates = rt
                    .map(|r| {
                        r.ambiguous_candidates
                            .iter()
                            .map(|cid| {
                                let title = crate::platform::win32::window_title(
                                    windows::Win32::Foundation::HWND(cid.hwnd as *mut _),
                                );
                                let owner = self.dock_ownership.owner(cid.hwnd);
                                DockWindowCandidateDto {
                                    identity: WindowIdentityDto {
                                        hwnd: cid.hwnd,
                                        pid: cid.pid,
                                        process_creation_time: cid.process_creation_time,
                                        exe_path_normalized: cid.exe_path_normalized.clone(),
                                        class_name: cid.class_name.clone(),
                                    },
                                    exe_path: cid.exe_path_normalized.clone(),
                                    title,
                                    is_elevated: false,
                                    is_minimized: false,
                                    already_docked_slot_id: owner.slot_id().map(str::to_string),
                                    already_managed_anchor_id: owner
                                        .anchor_id()
                                        .map(str::to_string),
                                    matches_slot_target: true,
                                    matches_anchor_target: false,
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                let is_saved_slot = saved_slots.contains_key(&id);
                let last_landed_rect = rt
                    .and_then(|r| r.last_landed_rect.as_ref())
                    .or_else(|| {
                        self.dock_runtime
                            .relative_occupancy
                            .get(&id)
                            .and_then(|o| o.committed_rect.as_ref())
                    })
                    .map(RectDto::from);
                let resolved_monitor = self
                    .dock_runtime
                    .relative_slot_resolved_monitors
                    .get(&id)
                    .cloned();

                DockSlotRuntimeDto {
                    slot_id: id,
                    status,
                    status_label: status.label().to_string(),
                    effective_enabled,
                    attached_hwnd,
                    attached_identity,
                    attached_title,
                    attached_exe,
                    resolved_monitor,
                    last_landed_rect,
                    last_error: rt.and_then(|r| r.last_error.clone()),
                    has_pending_apply,
                    has_unsaved_changes: draft_slot != saved_slot,
                    has_unapplied_changes: draft_slot != applied_slot,
                    is_manually_detached: rt.is_some_and(|r| r.auto_reattach_suppressed),
                    is_saved_slot,
                    ambiguous_candidates,
                }
            })
            .collect();

        // Collect all App Anchor IDs in deterministic display order: Draft, Applied, runtime bindings.
        let mut ordered_anchor_ids: Vec<String> = Vec::new();
        let mut seen_anchors = std::collections::HashSet::new();
        for a in &self.draft.dock.app_anchors {
            if seen_anchors.insert(a.id.clone()) {
                ordered_anchor_ids.push(a.id.clone());
            }
        }
        for id in self.dock_runtime.applied_dock_anchors.keys() {
            if seen_anchors.insert(id.clone()) {
                ordered_anchor_ids.push(id.clone());
            }
        }
        for (id, binding) in &self.dock_runtime.relative_bindings {
            if binding.owner_key.is_anchor_group() && seen_anchors.insert(id.clone()) {
                ordered_anchor_ids.push(id.clone());
            }
        }

        let anchors: Vec<DockAnchorRuntimeDto> = ordered_anchor_ids
            .into_iter()
            .map(|aid| {
                let draft_anchor = self.draft.dock.app_anchors.iter().find(|a| a.id == aid);
                let saved_anchor = saved_anchors.get(&aid);
                let applied_anchor = self.dock_runtime.applied_dock_anchors.get(&aid);
                let binding = self.dock_runtime.relative_bindings.get(&aid);
                let bound_identity = binding.map(|b| WindowIdentityDto {
                    hwnd: b.identity.hwnd,
                    pid: b.identity.pid,
                    process_creation_time: b.identity.process_creation_time,
                    exe_path_normalized: b.identity.exe_path_normalized.clone(),
                    class_name: b.identity.class_name.clone(),
                });
                let bound_hwnd = binding.map(|b| b.hwnd);
                let bound_exe = binding.map(|b| b.identity.exe_path_normalized.clone());
                let bound_title = bound_hwnd.and_then(|h| {
                    let t = crate::platform::win32::window_title(windows::Win32::Foundation::HWND(
                        h as *mut _,
                    ));
                    if t.is_empty() {
                        None
                    } else {
                        Some(t)
                    }
                });
                let ambiguous_candidates: Vec<DockWindowCandidateDto> = self
                    .dock_runtime
                    .anchor_ambiguous_candidates
                    .get(&aid)
                    .map(|list| {
                        list.iter()
                            .map(|cid| {
                                let title = crate::platform::win32::window_title(
                                    windows::Win32::Foundation::HWND(cid.hwnd as *mut _),
                                );
                                let owner = self.dock_ownership.owner(cid.hwnd);
                                DockWindowCandidateDto {
                                    identity: WindowIdentityDto {
                                        hwnd: cid.hwnd,
                                        pid: cid.pid,
                                        process_creation_time: cid.process_creation_time,
                                        exe_path_normalized: cid.exe_path_normalized.clone(),
                                        class_name: cid.class_name.clone(),
                                    },
                                    exe_path: cid.exe_path_normalized.clone(),
                                    title,
                                    is_elevated: false,
                                    is_minimized: false,
                                    already_docked_slot_id: owner.slot_id().map(str::to_string),
                                    already_managed_anchor_id: owner
                                        .anchor_id()
                                        .map(str::to_string),
                                    matches_slot_target: false,
                                    matches_anchor_target: true,
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                let status = if !ambiguous_candidates.is_empty() {
                    DockAnchorStatusDto::Ambiguous
                } else if let Some(b) = binding {
                    if self.dock_runtime.queue.is_quarantined(b.hwnd) {
                        DockAnchorStatusDto::Quarantined
                    } else if let Some(obs) = crate::platform::win32::observe_window_state(
                        windows::Win32::Foundation::HWND(b.hwnd as *mut _),
                    ) {
                        if obs.is_iconic || !obs.is_visible {
                            DockAnchorStatusDto::Hidden
                        } else if obs.is_zoomed {
                            DockAnchorStatusDto::Maximized
                        } else {
                            DockAnchorStatusDto::Bound
                        }
                    } else {
                        DockAnchorStatusDto::Bound
                    }
                } else {
                    DockAnchorStatusDto::Watching
                };

                let has_pending_apply = self
                    .dock_runtime
                    .pending_apply_anchors
                    .get(&aid)
                    .is_some_and(|e| e.apply_epoch > 0 && e.apply_epoch == cur_epoch);

                DockAnchorRuntimeDto {
                    anchor_id: aid.clone(),
                    status,
                    status_label: status.label().to_string(),
                    bound_hwnd,
                    bound_identity,
                    bound_title,
                    bound_exe,
                    resolved_monitor: self
                        .dock_runtime
                        .anchor_resolved_monitors
                        .get(&aid)
                        .cloned(),
                    observed_rect: self
                        .dock_runtime
                        .anchor_observed_rects
                        .get(&aid)
                        .map(RectDto::from),
                    accepted_envelope: self
                        .dock_runtime
                        .make_room_accepted_envelopes
                        .get(&aid)
                        .map(RectDto::from),
                    last_error: self.dock_runtime.anchor_last_errors.get(&aid).cloned(),
                    ambiguous_candidates,
                    has_pending_apply,
                    has_unsaved_changes: draft_anchor != saved_anchor,
                    has_unapplied_changes: draft_anchor != applied_anchor,
                }
            })
            .collect();

        let pending_apply_epoch = {
            let ep = self.dock_runtime.apply_epoch();
            if ep > 0
                && (!self.dock_runtime.pending_apply_slots.is_empty()
                    || !self.dock_runtime.pending_apply_removals.is_empty()
                    || !self.dock_runtime.pending_apply_anchors.is_empty()
                    || !self.dock_runtime.pending_apply_anchor_removals.is_empty())
            {
                Some(ep)
            } else {
                None
            }
        };

        let dpi_awareness_verified = notifier.map_or_else(
            || self.dpi_awareness.is_verified(),
            |n| self.effective_dpi_status(n).is_verified(),
        );

        DockStateDto {
            applied_global: DockAppliedGlobalDto {
                enabled: applied_global.enabled,
                auto_retile_on_dock_change: applied_global.auto_retile_on_dock_change,
                restore_on_exit: applied_global.restore_on_exit,
                drag_undock_threshold_px: applied_global.drag_undock_threshold_px,
            },
            applied_slots: self.dock_runtime.applied_dock_slots.clone(),
            applied_anchors: self.dock_runtime.applied_dock_anchors.clone(),
            dpi_awareness_verified,
            wts_registration_degraded: self.dock_runtime.wts_session_notification_degraded,
            future_schema_readonly: self.draft.future_schema_readonly,
            system_suspended: self.dock_runtime.system_suspended,
            session_locked: self.dock_runtime.session_locked,
            topology_settling: self.dock_runtime.topology_settling.is_some(),
            topology_gen: self.dock_runtime.topology_gen,
            runtime_enabled_override: self.dock_runtime.runtime_enabled_override,
            runtime_slot_enabled_overrides: self
                .dock_runtime
                .runtime_slot_enabled_overrides
                .iter()
                .map(|(k, &v)| (k.clone(), v))
                .collect(),
            effective_runtime_enabled: eff_cfg.enabled,
            raw_work_area: RectDto::from(&raw),
            effective_work_area: RectDto::from(&eff_area),
            tiling_deferred_for_relayout: self.dock_runtime.is_tiling_deferred(raw),
            work_area_constrained_by_quarantine: !self.dock_runtime.occupied_exclusions.is_empty(),
            pending_apply_epoch,
            slots,
            anchors,
        }
    }

    /// Persist ONLY the learned drag geometry for `slot_id`, preserving each
    /// config's (`Saved`, `Applied`, `Draft`) own `size_unit` (`Px` vs `Percent`)
    /// independently and never clobbering newer unsaved `Draft` edits (§7.2).
    pub fn save_dock_geometry_only(
        &mut self,
        slot_id: &str,
        landed_px: i32,
        axis_extent_px: i32,
    ) -> Result<DockGeometrySaveOutcome, String> {
        let pre_drag_applied = self.dock_runtime.applied_dock_slots.get(slot_id).cloned();
        let pre_drag_draft_size = self
            .draft
            .dock
            .slots
            .iter()
            .find(|s| s.id == slot_id)
            .map(|s| s.size_value);
        let pre_draft_rev = self.draft_rev();

        // 1. Reconstruct Saved from baseline first (never saving full Draft) so
        //    we never mutate Applied/Draft for unsaved slots or load errors.
        let mut saved = self.saved_baseline_config()?;
        let Some(saved_slot) = saved.dock.slots.iter_mut().find(|s| s.id == slot_id) else {
            return Ok(DockGeometrySaveOutcome::SkippedUnsavedSlot);
        };
        saved_slot.size_value = crate::core::config::size_value_for_unit(
            landed_px,
            saved_slot.size_unit,
            axis_extent_px,
            saved_slot.min_size_px,
            saved_slot.max_size_px,
        );

        // 2. Update Applied in Applied's own size_unit.
        if let Some(applied_slot) = self.dock_runtime.applied_dock_slots.get_mut(slot_id) {
            applied_slot.size_value = crate::core::config::size_value_for_unit(
                landed_px,
                applied_slot.size_unit,
                axis_extent_px,
                applied_slot.min_size_px,
                applied_slot.max_size_px,
            );
        }

        // 3. Update Draft ONLY if Draft's side/unit/size still matches pre-drag Applied
        //    (preserving any newer unsaved Draft edits untouched).
        let mut updated_draft = false;
        if let Some(draft_slot) = self.draft.dock.slots.iter_mut().find(|s| s.id == slot_id) {
            let matches_pre_drag = pre_drag_applied.as_ref().is_some_and(|pre| {
                draft_slot.side == pre.side
                    && draft_slot.size_unit == pre.size_unit
                    && (draft_slot.size_value - pre.size_value).abs() < 0.05
            });
            if matches_pre_drag {
                draft_slot.size_value = crate::core::config::size_value_for_unit(
                    landed_px,
                    draft_slot.size_unit,
                    axis_extent_px,
                    draft_slot.min_size_px,
                    draft_slot.max_size_px,
                );
                updated_draft = true;
            }
        }
        if updated_draft {
            self.bump_draft_rev();
        }

        // 4. Persist Saved baseline; roll back Applied/Draft if disk write fails.
        if let Err(e) = self.persist_patched_saved(&saved) {
            if let (Some(pre), Some(applied_slot)) = (
                pre_drag_applied.as_ref(),
                self.dock_runtime.applied_dock_slots.get_mut(slot_id),
            ) {
                applied_slot.size_value = pre.size_value;
            }
            if updated_draft {
                if let (Some(prev), Some(draft_slot)) = (
                    pre_drag_draft_size,
                    self.draft.dock.slots.iter_mut().find(|s| s.id == slot_id),
                ) {
                    draft_slot.size_value = prev;
                }
                self.draft_rev = pre_draft_rev;
            }
            return Err(e);
        }
        Ok(DockGeometrySaveOutcome::Saved)
    }

    /// Persist ONLY the learned floating rect for `slot_id` when
    /// `remember_floating_rect` is enabled, updating `Applied`, `Draft` (if
    /// unchanged from pre-undock Applied), and `Saved` baseline without saving
    /// unrelated dirty Draft edits.
    pub fn save_dock_floating_rect_only(
        &mut self,
        slot_id: &str,
        floating_rect: crate::core::engine_core::Rect,
    ) -> Result<DockGeometrySaveOutcome, String> {
        let dto = RectDto::from(&floating_rect);
        let pre_applied = self
            .dock_runtime
            .applied_dock_slots
            .get(slot_id)
            .and_then(|s| s.saved_floating_rect);
        let pre_draft_rect = self
            .draft
            .dock
            .slots
            .iter()
            .find(|s| s.id == slot_id)
            .and_then(|s| s.saved_floating_rect);
        let pre_draft_rev = self.draft_rev();

        if let Some(applied_slot) = self.dock_runtime.applied_dock_slots.get(slot_id) {
            if !applied_slot.remember_floating_rect {
                return Ok(DockGeometrySaveOutcome::SkippedUnsavedSlot);
            }
        }

        let mut saved = self.saved_baseline_config()?;
        let Some(saved_slot) = saved.dock.slots.iter_mut().find(|s| s.id == slot_id) else {
            return Ok(DockGeometrySaveOutcome::SkippedUnsavedSlot);
        };
        if !saved_slot.remember_floating_rect {
            return Ok(DockGeometrySaveOutcome::SkippedUnsavedSlot);
        }
        saved_slot.saved_floating_rect = Some(dto);

        if let Some(applied_slot) = self.dock_runtime.applied_dock_slots.get_mut(slot_id) {
            applied_slot.saved_floating_rect = Some(dto);
        }

        let mut updated_draft = false;
        if let Some(draft_slot) = self.draft.dock.slots.iter_mut().find(|s| s.id == slot_id) {
            if draft_slot.remember_floating_rect && draft_slot.saved_floating_rect == pre_applied {
                draft_slot.saved_floating_rect = Some(dto);
                updated_draft = true;
            }
        }
        if updated_draft {
            self.bump_draft_rev();
        }

        if let Err(e) = self.persist_patched_saved(&saved) {
            if let Some(applied_slot) = self.dock_runtime.applied_dock_slots.get_mut(slot_id) {
                applied_slot.saved_floating_rect = pre_applied;
            }
            if updated_draft {
                if let Some(draft_slot) = self.draft.dock.slots.iter_mut().find(|s| s.id == slot_id)
                {
                    draft_slot.saved_floating_rect = pre_draft_rect;
                }
                self.draft_rev = pre_draft_rev;
            }
            return Err(e);
        }
        Ok(DockGeometrySaveOutcome::Saved)
    }

    /// Persist ONLY the learned `RelativeGeometry` for a Stage 2 `Relative` slot,
    /// preserving unrelated dirty `Draft` edits and rolling back `Applied`/`Draft`
    /// if the disk save fails (Stage 2 M2-C).
    pub fn save_relative_geometry_only(
        &mut self,
        slot_id: &str,
        learned: crate::core::config::RelativeGeometry,
    ) -> Result<DockGeometrySaveOutcome, String> {
        let pre_applied_placement = self
            .dock_runtime
            .applied_dock_slots
            .get(slot_id)
            .map(|s| s.placement.clone());
        let pre_draft_placement = self
            .draft
            .dock
            .slots
            .iter()
            .find(|s| s.id == slot_id)
            .map(|s| s.placement.clone());
        let pre_draft_rev = self.draft_rev();

        // 1. Reconstruct Saved baseline first so we never mutate Applied/Draft for unsaved slots.
        let mut saved = self.saved_baseline_config()?;
        let Some(saved_slot) = saved.dock.slots.iter_mut().find(|s| s.id == slot_id) else {
            return Ok(DockGeometrySaveOutcome::SkippedUnsavedSlot);
        };
        match &mut saved_slot.placement {
            crate::core::config::DockPlacement::Relative {
                ref mut geometry, ..
            } => {
                *geometry = learned;
            }
            crate::core::config::DockPlacement::ScreenEdge => {
                return Ok(DockGeometrySaveOutcome::SkippedUnsavedSlot);
            }
        }

        // 2. Update Applied geometry.
        if let Some(applied_slot) = self.dock_runtime.applied_dock_slots.get_mut(slot_id) {
            if let crate::core::config::DockPlacement::Relative {
                ref mut geometry, ..
            } = applied_slot.placement
            {
                *geometry = learned;
            }
        }

        // 3. Update Draft ONLY if Draft's placement still matches pre-drag Applied
        //    (preserving any newer unsaved Draft edits untouched).
        let mut updated_draft = false;
        if let Some(pre_applied) = pre_applied_placement.as_ref() {
            if let Some(draft_slot) = self.draft.dock.slots.iter_mut().find(|s| s.id == slot_id) {
                if &draft_slot.placement == pre_applied {
                    if let crate::core::config::DockPlacement::Relative {
                        ref mut geometry, ..
                    } = draft_slot.placement
                    {
                        *geometry = learned;
                        updated_draft = true;
                    }
                }
            }
        }
        if updated_draft {
            self.bump_draft_rev();
        }

        // 4. Persist Saved baseline; roll back Applied/Draft if disk write fails.
        if let Err(e) = self.persist_patched_saved(&saved) {
            if let (Some(prev), Some(applied_slot)) = (
                pre_applied_placement,
                self.dock_runtime.applied_dock_slots.get_mut(slot_id),
            ) {
                applied_slot.placement = prev;
            }
            if updated_draft {
                if let (Some(prev), Some(draft_slot)) = (
                    pre_draft_placement,
                    self.draft.dock.slots.iter_mut().find(|s| s.id == slot_id),
                ) {
                    draft_slot.placement = prev;
                }
                self.draft_rev = pre_draft_rev;
            }
            return Err(e);
        }
        Ok(DockGeometrySaveOutcome::Saved)
    }

    /// Build the full `GET /api/state` snapshot. `work_area`, the shared
    /// `hotkey_failures` slot and the registry-derived `auto_start_registered`
    /// flag are supplied by the caller (the worker reads the area from
    /// `engine::work_area()`, owns the slot handle and queries the registry) so
    /// this method stays unit-testable without native or registry access.
    pub fn state_snapshot(
        &self,
        work_area: RectDto,
        hotkey_failures: &HotkeyFailures,
        auto_start_registered: bool,
    ) -> StateSnapshot {
        self.state_snapshot_with_notifier(work_area, hotkey_failures, auto_start_registered, None)
    }

    /// Like [`Self::state_snapshot`], optionally passing `NativeNotifier` so `dock.dpi_awareness_verified`
    /// reflects the combined worker + native Per-Monitor V2 verification status.
    pub fn state_snapshot_with_notifier(
        &self,
        work_area: RectDto,
        hotkey_failures: &HotkeyFailures,
        auto_start_registered: bool,
        notifier: Option<&crate::platform::native::NativeNotifier>,
    ) -> StateSnapshot {
        let profiles: Vec<ProfileSummary> = self
            .draft
            .profiles
            .values()
            .map(|p| ProfileSummary::new(p, &self.applied_profile, &self.selected_profile))
            .collect();
        let zones: Vec<ZoneDto> = self
            .draft
            .active()
            .zones
            .iter()
            .map(ZoneDto::from)
            .collect();
        let hotkeys: Vec<HotkeyDto> = self
            .draft
            .hotkeys
            .iter()
            .map(|(name, binding)| HotkeyDto {
                name: name.clone(),
                binding: binding.clone(),
            })
            .collect();
        let logs: Vec<LogLineDto> = self.logs.iter().map(LogLineDto::from).collect();
        // Tolerate a poisoned slot: it holds only display strings, so the
        // snapshot must still be buildable.
        let hotkey_failures = match hotkey_failures.lock() {
            Ok(slot) => slot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        StateSnapshot {
            draft: self.draft.clone(),
            dirty: self.is_dirty(),
            applied: self.applied_profile.clone(),
            selected: self.selected_profile.clone(),
            enabled: self.layout_enabled,
            selected_zone: self.selected_zone,
            profiles,
            zones,
            settings: super::dto::SettingsDto::from(&self.draft.settings),
            hotkeys,
            logs,
            status: EngineStatusDto {
                work_area,
                zone_count: self.draft.active().zones.len(),
                applied: self.applied_profile.clone(),
                enabled: self.layout_enabled,
            },
            hotkey_failures,
            hotkey_registration_seq: self.hotkey_registration_seq,
            last_apply: self.last_apply.clone(),
            last_apply_inactive: self.last_apply_inactive,
            last_apply_seq: self.last_apply_seq,
            auto_start_registered,
            can_undo: self.can_undo(),
            can_redo: self.can_redo(),
            draft_rev: self.draft_rev,
            dock: self.dock_state_dto_with_notifier(notifier),
        }
    }

    /// Build a lightweight app list DTO from discovered entries.
    pub fn app_dtos(apps: &[crate::platform::apps::AppEntry]) -> Vec<AppEntryDto> {
        apps.iter()
            .map(|a| AppEntryDto {
                id: a.id.clone(),
                label: a.label.clone(),
                exe: a.exe.clone(),
                path: a.path.clone(),
            })
            .collect()
    }
}

/* --------------------------------- tests --------------------------------- */

#[cfg(test)]
mod tests;
