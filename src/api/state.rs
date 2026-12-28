//! Authoritative in-memory state owned exclusively by the command worker.
//!
//! `Inner` is never shared: every mutation happens on the worker thread in
//! response to one serialized `Command`. HTTP handlers only observe snapshots
//! returned over oneshot replies.

use super::dto::{
    AppEntryDto, EngineStatusDto, HotkeyDto, LogLineDto, ProfileSummary, RectDto, StateSnapshot,
    ZoneDto,
};
use crate::config::AppConfig;
use crate::native_loop::OverlayZone;
use crate::system::HotkeyFailures;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

/// Maximum number of retained log lines (oldest are dropped first).
const LOG_CAP: usize = 500;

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
    pub installed_cache: Option<(std::time::Instant, usize, Vec<crate::apps::AppEntry>)>,
    /// Most recent apply outcome + monotonic sequence (Task 4.1), mirrored
    /// into every snapshot so tray-originated applies surface in the GUI
    /// results panel exactly like toolbar applies.
    pub last_apply: Option<crate::api::dto::ApplyResultDto>,
    pub last_apply_inactive: bool,
    pub last_apply_seq: u64,
    /// First-seen pre-snap window rects for unsnap restore (F4). Runtime
    /// only (never persisted, not part of snapshots); threaded through
    /// every engine snap entry point by the worker handlers.
    pub unsnap_cache: crate::engine::UnsnapCache,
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
            last_apply: None,
            last_apply_inactive: false,
            last_apply_seq: 0,
            unsnap_cache: crate::engine::UnsnapCache::default(),
            draft_rev: 0,
            cached_draft_json: std::cell::RefCell::new(None),
            last_zones: super::last_zones::LastZoneMemory::default(),
            last_zones_loaded: false,
            last_zones_persist_pending: false,
        }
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
        let pid = crate::engine::window_pid(h);
        if pid == 0 {
            return;
        }
        let Some(exe_path) = crate::engine::process_path(pid) else {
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
        self.apply_reloaded_config(crate::config::load_config());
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
        let mut cfg = self.draft.clone();
        cfg.active_profile = self.selected_profile.clone();
        let area = crate::engine::work_area();
        let profile = cfg.active();
        let geometry = crate::engine_core::compute_zones(profile, area);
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
    pub fn tray_menu_state(&self) -> crate::contracts::commands::TrayMenuState {
        crate::contracts::commands::TrayMenuState {
            applied: self.applied_profile.clone(),
            selected: self.selected_profile.clone(),
            profiles: self.draft.profiles.keys().cloned().collect(),
            enabled: self.layout_enabled,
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
        let mut cfg = self.draft.clone();
        cfg.active_profile = self.applied_profile.clone();
        let area = crate::engine::work_area();
        crate::engine_core::compute_zones(cfg.active(), area)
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
        match self.save_path.clone() {
            Some(path) => self.save_to(&path),
            None => {
                crate::config::save_config(&self.draft).map_err(|e| e.to_string())?;
                self.last_saved_json = serde_json::to_string(&self.draft).unwrap_or_default();
                // Perf H3: draft unchanged by a save; the new baseline is its
                // serialization, so it seeds the cache at the current revision.
                *self.cached_draft_json.borrow_mut() =
                    Some((self.draft_rev, self.last_saved_json.clone()));
                // Fix 4: only a successful full save flushes a deferred
                // last-zone persist (reconcile + persist + clear pending).
                let config_path = crate::config::config_path();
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
        crate::config::save_config_to(path, &self.draft).map_err(|e| e.to_string())?;
        crate::config::refresh_loaded_settings(&self.draft.settings);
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
    fn saved_baseline_config(&self) -> Result<AppConfig, String> {
        match serde_json::from_str::<AppConfig>(&self.last_saved_json) {
            Ok(cfg) => Ok(cfg),
            Err(baseline_err) => {
                let path = self
                    .save_path
                    .clone()
                    .unwrap_or_else(crate::config::config_path);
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
            Some(path) => crate::config::save_config_to(&path, saved).map_err(|e| e.to_string())?,
            None => crate::config::save_config_to(&crate::config::config_path(), saved)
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
        saved.hotkeys = self.draft.hotkeys.clone();
        for (name, profile) in &self.draft.profiles {
            if let Some(saved_profile) = saved.profiles.get_mut(name) {
                saved_profile.hotkey = profile.hotkey.clone();
            }
        }
        self.persist_patched_saved(&saved)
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
        }
    }

    /// Build a lightweight app list DTO from discovered entries.
    pub fn app_dtos(apps: &[crate::apps::AppEntry]) -> Vec<AppEntryDto> {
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
mod tests {
    use super::*;
    use crate::config::{default_config, CustomApp, Profile, Zone};
    use std::sync::{Arc, Mutex};

    fn cfg() -> AppConfig {
        default_config()
    }

    #[test]
    fn new_state_starts_clean_and_enabled() {
        let s = Inner::new(cfg());
        assert!(!s.is_dirty());
        assert!(s.layout_enabled);
        assert_eq!(s.applied_profile, "Website");
        assert_eq!(s.selected_profile, "Website");
        assert_eq!(s.selected_zone, -1);
        assert!(!s.can_undo());
        assert!(!s.can_redo());
    }

    #[test]
    fn dirty_check_detects_any_draft_change() {
        let mut s = Inner::new(cfg());
        assert!(!s.is_dirty());
        s.draft.gap = 99;
        s.bump_draft_rev();
        assert!(s.is_dirty());
        s.revert_draft();
        assert!(!s.is_dirty());
        assert_eq!(s.draft.gap, 8);
    }

    /// Perf H3: a clean draft stays clean across repeated snapshots (the
    /// cached serialization must not drift from the baseline).
    #[test]
    fn clean_stays_clean_across_snapshots() {
        let s = Inner::new(cfg());
        for _ in 0..3 {
            assert!(!s.is_dirty());
            let snap = s.state_snapshot(
                RectDto {
                    x: 0,
                    y: 0,
                    w: 1,
                    h: 1,
                },
                &HotkeyFailures::default(),
                false,
            );
            assert!(!snap.dirty);
        }
    }

    /// Perf H3: a dirty draft stays dirty across an unrelated snapshot
    /// (StateGet must not "clean" it by refreshing the cache baseline).
    #[test]
    fn dirty_preserved_across_unrelated_snapshot() {
        let mut s = Inner::new(cfg());
        s.draft.gap = 42;
        s.bump_draft_rev();
        assert!(s.is_dirty());
        let snap = s.state_snapshot(
            RectDto {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            &HotkeyFailures::default(),
            false,
        );
        assert!(snap.dirty);
        assert!(s.is_dirty(), "snapshot must not clear the dirty flag");
    }

    /// Perf H3: a revision bump invalidates the cached serialization, so a
    /// mutation after the cache was populated flips the dirty answer — and
    /// mutating back to the baseline value flips it clean again.
    #[test]
    fn mutation_invalidates_cached_serialization() {
        let mut s = Inner::new(cfg());
        assert!(!s.is_dirty(), "populates the cache with the clean draft");
        s.draft.gap = 99;
        s.bump_draft_rev();
        assert!(s.is_dirty());
        s.draft.gap = 8;
        s.bump_draft_rev();
        assert!(!s.is_dirty(), "back at the baseline value means clean");
    }

    /// Perf H3: `push_history` bumps the revision before snapshotting, so a
    /// handler that mutated the draft without an explicit bump is still
    /// reflected correctly by the next dirty check.
    #[test]
    fn push_history_invalidates_cached_serialization() {
        let mut s = Inner::new(cfg());
        assert!(!s.is_dirty(), "populates the cache with the clean draft");
        s.draft.gap = 33; // no explicit bump — push_history must cover it
        s.push_history();
        assert!(s.is_dirty());
        assert_eq!(s.history.len(), 2);
    }

    #[test]
    fn save_clears_dirty_baseline() {
        let mut s = Inner::new(cfg());
        s.draft.gap = 12;
        assert!(s.is_dirty());
        // Avoid touching the real config file: update the baseline directly the
        // same way `save` does after a successful disk write.
        s.last_saved_json = serde_json::to_string(&s.draft).unwrap();
        assert!(!s.is_dirty());
    }

    /// Unique temp config path per test (atomic counter, mirroring
    /// `api::commands` tests) so parallel runs cannot collide on one file.
    fn temp_save_path(stem: &str) -> std::path::PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "zoneflow_state_{}_{}_{}.json",
            stem,
            std::process::id(),
            n
        ))
    }

    /// A save path inside a nonexistent directory: every write fails.
    fn failing_save_path() -> std::path::PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir()
            .join(format!(
                "zoneflow_state_missing_{}_{}",
                std::process::id(),
                n
            ))
            .join("ScreenLayout.json")
    }

    #[test]
    fn save_to_writes_config_file_and_clears_dirty() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let path = temp_save_path("save");
        let mut s = Inner::new(cfg());
        s.draft.gap = 12;
        s.draft.settings.grid_cols = 9;
        assert!(s.is_dirty());

        s.save_to(&path).unwrap();

        assert!(
            !s.is_dirty(),
            "a successful save updates the dirty baseline"
        );
        let written: AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.gap, 12);
        assert_eq!(written.settings.grid_cols, 9);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn save_failure_keeps_dirty_baseline() {
        // A path inside a nonexistent directory makes the atomic write fail
        // before anything touches disk beyond the temp attempt.
        let path = failing_save_path();
        let mut s = Inner::new(cfg());
        s.draft.gap = 12;
        s.save_path = Some(path);
        assert!(s.is_dirty());

        assert!(s.save().is_err(), "the write must fail");
        assert!(
            s.is_dirty(),
            "a failed save must not move the dirty baseline"
        );
        assert_eq!(
            s.draft.gap, 12,
            "the draft edit itself is retained for retry"
        );
    }

    #[test]
    fn save_custom_apps_only_persists_only_custom_apps_and_keeps_other_edits_dirty() {
        let path = temp_save_path("custom_only_dirty");
        let mut s = Inner::new(cfg());
        s.save_path = Some(path.clone());
        // Unsaved edit that must NOT be persisted by the custom-apps save.
        s.draft.gap = 15;
        s.draft.custom_apps.push(CustomApp {
            name: "Portable".into(),
            path: r"C:\Portable\app.exe".into(),
        });
        assert!(s.is_dirty());

        s.save_custom_apps_only().unwrap();

        assert_eq!(s.draft.gap, 15, "draft edit is retained in memory");
        assert!(s.is_dirty(), "other unsaved edits stay dirty");
        let written: AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.gap, 8, "on-disk gap must be the OLD saved value");
        assert_eq!(written.custom_apps.len(), 1);
        assert_eq!(written.custom_apps[0].name, "Portable");
        let baseline: AppConfig = serde_json::from_str(&s.last_saved_json).unwrap();
        assert_eq!(
            baseline.gap, 8,
            "baseline reflects only the custom_apps change"
        );
        assert_eq!(baseline.custom_apps.len(), 1);
        assert_eq!(baseline.custom_apps[0].path, r"C:\Portable\app.exe");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn save_custom_apps_only_on_clean_draft_stays_clean() {
        let path = temp_save_path("custom_only_clean");
        let mut s = Inner::new(cfg());
        s.save_path = Some(path.clone());
        assert!(!s.is_dirty());
        s.draft.custom_apps.push(CustomApp {
            name: "Portable".into(),
            path: r"C:\Portable\app.exe".into(),
        });
        s.bump_draft_rev();

        s.save_custom_apps_only().unwrap();

        assert!(!s.is_dirty(), "a clean draft stays clean after the patch");
        let written: AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.custom_apps.len(), 1);
        assert_eq!(written.gap, 8);

        // Removal on a clean draft also stays clean.
        s.draft.custom_apps.clear();
        s.bump_draft_rev();
        s.save_custom_apps_only().unwrap();
        assert!(!s.is_dirty());
        let written: AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(written.custom_apps.is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn save_custom_apps_only_failure_keeps_baseline_unchanged() {
        let mut s = Inner::new(cfg());
        s.save_path = Some(failing_save_path());
        s.draft.gap = 15;
        s.draft.custom_apps.push(CustomApp {
            name: "Portable".into(),
            path: r"C:\Portable\app.exe".into(),
        });
        let baseline_before = s.last_saved_json.clone();
        assert!(s.is_dirty());

        assert!(s.save_custom_apps_only().is_err(), "the write must fail");
        assert_eq!(
            s.last_saved_json, baseline_before,
            "a failed patch must not move the baseline"
        );
        assert!(s.is_dirty());
        assert_eq!(s.draft.gap, 15);
        assert_eq!(s.draft.custom_apps.len(), 1);
    }

    #[test]
    fn save_custom_apps_only_falls_back_to_config_file_when_baseline_invalid() {
        let path = temp_save_path("custom_only_fallback");
        // On-disk saved config: old gap, no custom apps.
        let mut on_disk = cfg();
        on_disk.gap = 8;
        crate::config::save_config_to(&path, &on_disk).unwrap();

        let mut s = Inner::new(cfg());
        s.save_path = Some(path.clone());
        s.last_saved_json = "not valid json".into();
        s.draft.gap = 15;
        s.draft.custom_apps.push(CustomApp {
            name: "Portable".into(),
            path: r"C:\Portable\app.exe".into(),
        });

        s.save_custom_apps_only().unwrap();

        let written: AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.gap, 8, "fallback must patch the file's old gap");
        assert_eq!(written.custom_apps.len(), 1);
        assert_eq!(s.draft.gap, 15);
        assert!(s.is_dirty(), "the unsaved gap edit stays dirty");
        let baseline: AppConfig = serde_json::from_str(&s.last_saved_json).unwrap();
        assert_eq!(baseline.gap, 8);
        assert_eq!(baseline.custom_apps.len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn save_custom_apps_only_errors_when_baseline_and_file_both_invalid() {
        let path = temp_save_path("custom_only_both_invalid");
        std::fs::write(&path, "{ not json").unwrap();
        let mut s = Inner::new(cfg());
        s.save_path = Some(path.clone());
        s.last_saved_json = String::new();
        s.draft.gap = 15;
        s.draft.custom_apps.push(CustomApp {
            name: "Portable".into(),
            path: r"C:\Portable\app.exe".into(),
        });
        let baseline_before = s.last_saved_json.clone();

        assert!(
            s.save_custom_apps_only().is_err(),
            "must never fall back to saving the full draft"
        );
        assert_eq!(s.last_saved_json, baseline_before);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{ not json",
            "the config file must be unchanged on failure"
        );
        assert_eq!(s.draft.gap, 15);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn save_hotkey_bindings_only_persists_only_hotkeys_and_keeps_other_edits_dirty() {
        let path = temp_save_path("hotkey_only_dirty");
        let mut s = Inner::new(cfg());
        s.save_path = Some(path.clone());
        // Unsaved edit that must NOT be persisted by the hotkey save.
        s.draft.gap = 15;
        s.draft
            .hotkeys
            .insert("clear_layout".into(), "Ctrl+Alt+F9".into());
        s.draft.profiles.get_mut("Coding").unwrap().hotkey = "Ctrl+Alt+F8".into();
        assert!(s.is_dirty());

        s.save_hotkey_bindings_only().unwrap();

        assert_eq!(s.draft.gap, 15, "draft edit is retained in memory");
        assert!(s.is_dirty(), "other unsaved edits stay dirty");
        let written: AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.gap, 8, "on-disk gap must be the OLD saved value");
        assert_eq!(
            written.hotkeys.get("clear_layout").map(String::as_str),
            Some("Ctrl+Alt+F9")
        );
        assert_eq!(written.profiles["Coding"].hotkey, "Ctrl+Alt+F8");
        let baseline: AppConfig = serde_json::from_str(&s.last_saved_json).unwrap();
        assert_eq!(baseline.gap, 8, "baseline reflects only the hotkey changes");
        assert_eq!(
            baseline.hotkeys.get("clear_layout").map(String::as_str),
            Some("Ctrl+Alt+F9")
        );
        assert_eq!(baseline.profiles["Coding"].hotkey, "Ctrl+Alt+F8");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn save_hotkey_bindings_only_on_clean_draft_stays_clean() {
        let path = temp_save_path("hotkey_only_clean");
        let mut s = Inner::new(cfg());
        s.save_path = Some(path.clone());
        assert!(!s.is_dirty());
        s.draft
            .hotkeys
            .insert("clear_layout".into(), "Ctrl+Alt+F9".into());
        s.draft.profiles.get_mut("Coding").unwrap().hotkey = "Ctrl+Alt+F8".into();
        s.bump_draft_rev();

        s.save_hotkey_bindings_only().unwrap();

        assert!(!s.is_dirty(), "a clean draft stays clean after the patch");
        let written: AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            written.hotkeys.get("clear_layout").map(String::as_str),
            Some("Ctrl+Alt+F9")
        );
        assert_eq!(written.profiles["Coding"].hotkey, "Ctrl+Alt+F8");
        assert_eq!(written.gap, 8);

        // Clearing a profile hotkey on a clean draft also stays clean.
        s.draft.profiles.get_mut("Coding").unwrap().hotkey.clear();
        s.bump_draft_rev();
        s.save_hotkey_bindings_only().unwrap();
        assert!(!s.is_dirty());
        let written: AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.profiles["Coding"].hotkey, "");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn save_hotkey_bindings_only_failure_keeps_baseline_unchanged() {
        let mut s = Inner::new(cfg());
        s.save_path = Some(failing_save_path());
        s.draft.gap = 15;
        s.draft
            .hotkeys
            .insert("clear_layout".into(), "Ctrl+Alt+F9".into());
        s.draft.profiles.get_mut("Coding").unwrap().hotkey = "Ctrl+Alt+F8".into();
        let baseline_before = s.last_saved_json.clone();
        assert!(s.is_dirty());

        assert!(
            s.save_hotkey_bindings_only().is_err(),
            "the write must fail"
        );
        assert_eq!(
            s.last_saved_json, baseline_before,
            "a failed patch must not move the baseline"
        );
        assert!(s.is_dirty());
        assert_eq!(s.draft.gap, 15);
        assert_eq!(
            s.draft.hotkeys.get("clear_layout").map(String::as_str),
            Some("Ctrl+Alt+F9")
        );
        assert_eq!(s.draft.profiles["Coding"].hotkey, "Ctrl+Alt+F8");
    }

    #[test]
    fn save_hotkey_bindings_only_falls_back_to_config_file_when_baseline_invalid() {
        let path = temp_save_path("hotkey_only_fallback");
        // On-disk saved config: old gap, old hotkeys.
        let mut on_disk = cfg();
        on_disk.gap = 8;
        crate::config::save_config_to(&path, &on_disk).unwrap();

        let mut s = Inner::new(cfg());
        s.save_path = Some(path.clone());
        s.last_saved_json = "not valid json".into();
        s.draft.gap = 15;
        s.draft
            .hotkeys
            .insert("clear_layout".into(), "Ctrl+Alt+F9".into());
        s.draft.profiles.get_mut("Coding").unwrap().hotkey = "Ctrl+Alt+F8".into();

        s.save_hotkey_bindings_only().unwrap();

        let written: AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.gap, 8, "fallback must patch the file's old gap");
        assert_eq!(
            written.hotkeys.get("clear_layout").map(String::as_str),
            Some("Ctrl+Alt+F9")
        );
        assert_eq!(written.profiles["Coding"].hotkey, "Ctrl+Alt+F8");
        assert_eq!(s.draft.gap, 15);
        assert!(s.is_dirty(), "the unsaved gap edit stays dirty");
        let baseline: AppConfig = serde_json::from_str(&s.last_saved_json).unwrap();
        assert_eq!(baseline.gap, 8);
        assert_eq!(
            baseline.hotkeys.get("clear_layout").map(String::as_str),
            Some("Ctrl+Alt+F9")
        );
        assert_eq!(baseline.profiles["Coding"].hotkey, "Ctrl+Alt+F8");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn save_hotkey_bindings_only_errors_when_baseline_and_file_both_invalid() {
        let path = temp_save_path("hotkey_only_both_invalid");
        std::fs::write(&path, "{ not json").unwrap();
        let mut s = Inner::new(cfg());
        s.save_path = Some(path.clone());
        s.last_saved_json = String::new();
        s.draft.gap = 15;
        s.draft
            .hotkeys
            .insert("clear_layout".into(), "Ctrl+Alt+F9".into());
        let baseline_before = s.last_saved_json.clone();

        assert!(
            s.save_hotkey_bindings_only().is_err(),
            "must never fall back to saving the full draft"
        );
        assert_eq!(s.last_saved_json, baseline_before);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{ not json",
            "the config file must be unchanged on failure"
        );
        assert_eq!(s.draft.gap, 15);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn save_hotkey_bindings_only_skips_profiles_missing_from_saved() {
        let path = temp_save_path("hotkey_only_missing_profile");
        let mut s = Inner::new(cfg());
        s.save_path = Some(path.clone());
        // A draft-only profile (itself an unsaved edit) with a hotkey: the
        // hotkey save must not invent it in the saved config.
        s.draft.profiles.insert(
            "DraftOnly".into(),
            Profile {
                name: "DraftOnly".into(),
                hotkey: "Ctrl+Alt+F7".into(),
                zones: Vec::new(),
            },
        );
        s.draft
            .hotkeys
            .insert("clear_layout".into(), "Ctrl+Alt+F9".into());
        assert!(s.is_dirty());

        s.save_hotkey_bindings_only().unwrap();

        let written: AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(
            !written.profiles.contains_key("DraftOnly"),
            "a profile missing from the saved config is skipped, not inserted"
        );
        assert_eq!(
            written.hotkeys.get("clear_layout").map(String::as_str),
            Some("Ctrl+Alt+F9")
        );
        assert!(
            s.is_dirty(),
            "the unsaved new profile keeps the draft dirty"
        );
        let baseline: AppConfig = serde_json::from_str(&s.last_saved_json).unwrap();
        assert!(!baseline.profiles.contains_key("DraftOnly"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn history_undo_redo_round_trip() {
        let mut s = Inner::new(cfg());
        s.draft.gap = 10;
        s.push_history();
        s.draft.gap = 20;
        s.push_history();
        assert_eq!(s.draft.gap, 20);
        assert!(s.undo());
        assert_eq!(s.draft.gap, 10);
        assert!(s.undo());
        assert_eq!(s.draft.gap, 8);
        assert!(!s.undo());
        assert!(s.redo());
        assert_eq!(s.draft.gap, 10);
        assert!(s.redo());
        assert_eq!(s.draft.gap, 20);
        assert!(!s.redo());
    }

    #[test]
    fn push_history_ignores_unchanged_state() {
        let mut s = Inner::new(cfg());
        s.push_history();
        assert_eq!(s.history.len(), 1);
        s.draft.gap = 5;
        s.push_history();
        s.push_history(); // no change since last push
        assert_eq!(s.history.len(), 2);
    }

    #[test]
    fn reload_resets_history_so_undo_cannot_restore_a_stale_draft() {
        let mut s = Inner::new(cfg());
        s.draft.gap = 10;
        s.push_history();
        s.draft.gap = 20;
        s.push_history();
        assert!(s.can_undo());
        assert!(s.undo()); // step back so both undo and redo are available
        assert!(s.can_undo());
        assert!(s.can_redo());
        s.selected_zone = 0; // no zones in the default config -> stale

        let mut reloaded = cfg();
        reloaded.gap = 77;
        s.apply_reloaded_config(reloaded);

        assert_eq!(s.draft.gap, 77);
        assert!(!s.can_undo());
        assert!(!s.can_redo());
        assert_eq!(s.history.len(), 1);
        assert_eq!(s.hindex, 0);
        assert_eq!(s.selected_zone, -1);
        assert!(!s.undo(), "undo must not restore the pre-reload draft");
        assert_eq!(
            s.draft.gap, 77,
            "the reloaded draft must remain authoritative"
        );
    }

    #[test]
    fn reload_keeps_a_still_valid_zone_selection() {
        let mut s = Inner::new(cfg());
        let mut reloaded = cfg();
        reloaded
            .active_mut()
            .zones
            .push(Zone::new(0, "A", "a.exe", 0.0, 0.0, 50.0, 100.0));
        s.selected_zone = 0;

        s.apply_reloaded_config(reloaded);

        assert_eq!(s.selected_zone, 0);
        assert_eq!(s.draft.active().zones.len(), 1);
    }

    #[test]
    fn logs_are_bounded_and_since_filtered() {
        let mut s = Inner::new(cfg());
        for i in 0..(LOG_CAP + 10) {
            s.log("info", format!("line {i}"));
        }
        assert_eq!(s.logs.len(), LOG_CAP);
        let all = s.logs_since(0);
        assert_eq!(all.len(), LOG_CAP);
        let first_seq = all[0].seq;
        let tail = s.logs_since(first_seq);
        assert_eq!(tail.len(), LOG_CAP - 1);
    }

    #[test]
    fn state_snapshot_reports_independent_dimensions() {
        let mut s = Inner::new(cfg());
        s.applied_profile = "Coding".into();
        s.selected_profile = "Trading".into();
        s.layout_enabled = false;
        s.draft.gap = 3;
        let snap = s.state_snapshot(
            RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1040,
            },
            &HotkeyFailures::default(),
            false,
        );
        assert!(snap.dirty);
        assert_eq!(snap.applied, "Coding");
        assert_eq!(snap.selected, "Trading");
        assert!(!snap.enabled);
        assert_eq!(snap.profiles.len(), 3);
        assert!(snap
            .profiles
            .iter()
            .any(|p| p.name == "Coding" && p.applied));
        assert!(snap
            .profiles
            .iter()
            .any(|p| p.name == "Trading" && p.selected));
    }

    #[test]
    fn state_snapshot_includes_hotkey_failures_from_shared_slot() {
        let s = Inner::new(cfg());
        let slot: HotkeyFailures = Arc::new(Mutex::new(vec![
            "clear_layout (Ctr+Shift+0)".into(),
            "move_left (Ctrl+Alt+Left)".into(),
        ]));
        let snap = s.state_snapshot(
            RectDto {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            &slot,
            false,
        );
        assert_eq!(
            snap.hotkey_failures,
            vec!["clear_layout (Ctr+Shift+0)", "move_left (Ctrl+Alt+Left)"]
        );
        // The snapshot is a copy: later native writes must not mutate it.
        slot.lock().unwrap().push("later (X)".into());
        assert_eq!(snap.hotkey_failures.len(), 2);
    }

    #[test]
    fn state_snapshot_zones_come_from_active_profile() {
        let mut s = Inner::new(cfg());
        s.draft
            .active_mut()
            .zones
            .push(Zone::new(1, "A", "a.exe", 0.0, 0.0, 50.0, 100.0));
        let snap = s.state_snapshot(
            RectDto {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            &HotkeyFailures::default(),
            false,
        );
        assert_eq!(snap.zones.len(), 1);
        assert_eq!(snap.zones[0].exe, "a.exe");
        assert_eq!(snap.status.zone_count, 1);
    }

    #[test]
    fn profile_summary_helper_handles_empty_profiles() {
        let p = Profile {
            name: "Empty".into(),
            hotkey: String::new(),
            zones: Vec::new(),
        };
        let s = ProfileSummary::new(&p, "Empty", "Other");
        assert_eq!(s.zone_count, 0);
        assert!(s.applied);
        assert!(!s.selected);
    }

    #[test]
    fn drag_zones_follow_selected_profile_not_draft() {
        let mut s = Inner::new(cfg());
        // The draft's active profile and the selected profile have different
        // zone ids. A Home `select` changes only `selected_profile`, so the
        // overlay cache and the drag-release snap must both follow the selected
        // profile — otherwise the drop lands in a rectangle the user never saw.
        s.draft
            .profiles
            .get_mut("Website")
            .unwrap()
            .zones
            .push(Zone::new(1, "Web", "web.exe", 0.0, 0.0, 100.0, 100.0));
        s.draft
            .profiles
            .get_mut("Coding")
            .unwrap()
            .zones
            .push(Zone::new(2, "Code", "code.exe", 0.0, 0.0, 50.0, 50.0));
        s.selected_profile = "Coding".into();
        assert_eq!(s.draft.active_profile, "Website");
        let zones = s.drag_zones();
        assert_eq!(zones.len(), 1);
        assert_eq!(
            zones[0].id, 2,
            "drag zones must come from the selected profile"
        );
    }

    #[test]
    fn overlay_zones_carry_labels_from_selected_profile() {
        let mut s = Inner::new(cfg());
        s.draft
            .profiles
            .get_mut("Coding")
            .unwrap()
            .zones
            .push(Zone::new(2, "Code", "code.exe", 0.0, 0.0, 50.0, 50.0));
        s.selected_profile = "Coding".into();
        let zones = s.overlay_zones();
        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0].id, 2);
        assert_eq!(zones[0].label, "Code");
        // Same geometry source as the authoritative drag zones.
        assert_eq!(zones[0].rect, s.drag_zones()[0].rect);
    }

    #[test]
    fn applied_zone_rects_follow_applied_not_selected_profile() {
        // N1: windows were snapped into the APPLIED profile's zones, so
        // the applied rects must track `applied_profile` even when a
        // Home select moved `selected_profile` elsewhere.
        let mut s = Inner::new(cfg());
        s.draft
            .profiles
            .get_mut("Website")
            .unwrap()
            .zones
            .push(Zone::new(1, "Web", "web.exe", 0.0, 0.0, 100.0, 100.0));
        s.draft
            .profiles
            .get_mut("Coding")
            .unwrap()
            .zones
            .push(Zone::new(2, "Code", "code.exe", 0.0, 0.0, 50.0, 50.0));
        s.applied_profile = "Website".into();
        s.selected_profile = "Coding".into();
        let applied = s.applied_zone_rects();
        assert_eq!(applied.len(), 1);
        // Website zone covers the whole work area; Coding's is a quarter.
        let area = crate::engine::work_area();
        let zone_gap = s.draft.profiles.get("Website").unwrap().zones[0].gap;
        assert_eq!(applied[0].w, area.w - 2 * zone_gap);
        assert_ne!(applied[0].w, s.drag_zones()[0].rect.w);
        // Unknown applied name: no rects (fallback profile has no zones).
        s.applied_profile = "Ghost".into();
        assert!(s.applied_zone_rects().is_empty());
    }

    #[test]
    fn snapshot_captures_all_four_dimensions() {
        let mut s = Inner::new(cfg());
        s.selected_zone = 4;
        s.selected_profile = "Trading".into();
        s.applied_profile = "Coding".into();
        s.draft.gap = 12;
        let snap = s.snapshot();
        assert_eq!(snap.selected_zone, 4);
        assert_eq!(snap.selected_profile, "Trading");
        assert_eq!(snap.applied_profile, "Coding");
        assert!(snap.cfg_json.contains("\"gap\":12"));
    }

    #[test]
    fn apply_snapshot_keeps_valid_current_names() {
        let mut s = Inner::new(cfg());
        // Both current names are valid in the restored draft. Apply/Select are
        // operational actions, so undo/redo must not rewind them even though the
        // snapshot records different (also valid) names.
        s.selected_profile = "Trading".into();
        s.applied_profile = "Coding".into();
        let snap = Snapshot {
            cfg_json: serde_json::to_string(&cfg()).unwrap(),
            selected_zone: 2,
            selected_profile: "Website".into(),
            applied_profile: "Website".into(),
        };
        s.apply_snapshot(&snap);
        assert_eq!(s.selected_zone, 2);
        assert_eq!(s.selected_profile, "Trading");
        assert_eq!(s.applied_profile, "Coding");
    }

    #[test]
    fn apply_snapshot_repairs_stale_profile_names() {
        let mut s = Inner::new(cfg());
        // Both current AND snapshot names are absent from the restored draft:
        // selected falls back to the draft's active profile, applied is cleared
        // (ProfileDelete D-rule).
        s.selected_profile = "Ghost".into();
        s.applied_profile = "Phantom".into();
        let snap = Snapshot {
            cfg_json: serde_json::to_string(&cfg()).unwrap(),
            selected_zone: 7,
            selected_profile: "Ghost".into(),
            applied_profile: "Phantom".into(),
        };
        s.apply_snapshot(&snap);
        assert_eq!(s.selected_zone, 7);
        assert_eq!(s.selected_profile, "Website");
        assert_eq!(s.applied_profile, "");
        assert!(s.draft.profiles.contains_key(&s.selected_profile));
    }

    #[test]
    fn apply_snapshot_restores_valid_names_and_repairs_only_stale_ones() {
        let mut s = Inner::new(cfg());
        // Current names are stale (e.g. after undoing a rename/delete). The
        // snapshot's selected name is valid in the restored draft -> restore it;
        // its applied name is stale -> clear it (ProfileDelete D-rule).
        s.selected_profile = "Ghost".into();
        s.applied_profile = "Phantom".into();
        let snap = Snapshot {
            cfg_json: serde_json::to_string(&cfg()).unwrap(),
            selected_zone: 2,
            selected_profile: "Coding".into(),
            applied_profile: "Phantom".into(),
        };
        s.apply_snapshot(&snap);
        assert_eq!(s.selected_profile, "Coding");
        assert_eq!(s.applied_profile, "");
        assert!(s.draft.profiles.contains_key(&s.selected_profile));
    }

    #[test]
    fn apply_snapshot_invalid_json_leaves_all_dimensions_unchanged() {
        let mut s = Inner::new(cfg());
        s.selected_zone = 3;
        s.selected_profile = "Coding".into();
        s.applied_profile = "Trading".into();
        s.draft.gap = 99;
        let snap = Snapshot {
            cfg_json: "not valid json".into(),
            selected_zone: 99,
            selected_profile: "Ghost".into(),
            applied_profile: "Phantom".into(),
        };
        s.apply_snapshot(&snap);
        assert_eq!(s.selected_zone, 3);
        assert_eq!(s.selected_profile, "Coding");
        assert_eq!(s.applied_profile, "Trading");
        assert_eq!(s.draft.gap, 99);
    }

    #[test]
    fn undo_of_zone_create_restores_prior_selected_zone() {
        let mut s = Inner::new(cfg());
        // Baseline snapshot has selected_zone = -1.
        s.draft
            .active_mut()
            .zones
            .push(Zone::new(1, "A", "a.exe", 0.0, 0.0, 100.0, 100.0));
        s.selected_zone = 1;
        s.push_history();
        assert_eq!(s.selected_zone, 1);
        assert!(s.undo());
        assert_eq!(s.selected_zone, -1);
        assert!(s.draft.active().zones.is_empty());
        assert!(s.redo());
        assert_eq!(s.selected_zone, 1);
        assert_eq!(s.draft.active().zones.len(), 1);
    }

    /// The registry flag is injected through a pure seam (a bool argument), so
    /// this test proves the snapshot carries it without touching the real
    /// registry. Both `true` and `false` must round-trip verbatim.
    #[test]
    fn state_snapshot_carries_registry_autostart_flag() {
        let s = Inner::new(cfg());
        let area = RectDto {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        };
        let registered = s.state_snapshot(area, &HotkeyFailures::default(), true);
        assert!(registered.auto_start_registered);
        let not_registered = s.state_snapshot(area, &HotkeyFailures::default(), false);
        assert!(!not_registered.auto_start_registered);
        // The flag is independent of the draft's target value.
        assert!(!registered.draft.auto_start);
    }
}
