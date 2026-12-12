//! Command payloads and their D1–D6 behavior.
//!
//! Every mutating operation is executed here, serialized on the command worker
//! thread. HTTP handlers never touch authoritative state directly — they send a
//! `Command` and await a oneshot reply.

use super::dto::{
    ApplyIntent, ApplyResultDto, AssignDto, MergeDto, PreviewDto, RectDto, SplitDto, ZoneDto,
    ZoneGeometryUpdateDto, ZoneOutcomeDto, ZoneOutcomeStatus,
};
use super::state::Inner;
use super::ApiError;
use crate::apps::{self, AppEntry};
use crate::config::{AppConfig, Profile, Zone};
use crate::native_loop::{NativeNotifier, ShutdownHandle};
use crate::system::{validate_binding, Action, HotkeyFailures};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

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
        settings: super::dto::SettingsDto,
    },
    /// AppConfig-level options (autostart + close behavior) — no other command
    /// exposes these, so the Settings view needs its own.
    AppOptionsSet {
        options: super::dto::AppOptionsDto,
    },
    /// Apply settings and app options together as ONE mutation with a single
    /// undo point. The Settings view uses this so one "Apply settings" click
    /// cannot create two history entries. The two individual commands above are
    /// kept for compatibility with other callers (e.g. CloseDialog).
    SettingsApply {
        settings: super::dto::SettingsDto,
        options: super::dto::AppOptionsDto,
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
            | CommandPayload::HotkeyRegistrationFinished => true,
        }
    }
}

/// Non-authoritative context passed to the handler: side-effect channels and
/// short-lived caches that do not belong in the persisted draft.
pub struct CommandContext<'a> {
    pub notifier: Arc<NativeNotifier>,
    pub shutdown: ShutdownHandle,
    /// 2-second TTL cache for running-app enumeration (§5.4).
    pub running_cache: &'a mut Option<(Instant, Vec<AppEntry>)>,
    /// Shared hotkey-registration failures written on the native thread (U-03).
    pub hotkey_failures: HotkeyFailures,
}

/// TTL for the installed-apps enumeration cache. Deliberately longer than
/// the running-apps TTL (the `running_apps_ttl_secs` setting, 2s by
/// default): the installed set changes only on install/uninstall, while
/// running processes change constantly. 60s keeps window reopen instant
/// (the enumeration itself takes seconds) while bounding staleness —
/// a newly installed app appears in the list within a minute.
const INSTALLED_APPS_TTL_SECS: u64 = 60;

/// Whether the installed-apps cache may be served for `cap`: present, not
/// expired, and enumerated with the same app-list cap. The cap is part of
/// the validity key because enumeration applies it and SettingsApply
/// refreshes `loaded_settings` live — a cap change must re-enumerate
/// instead of serving the stale-capped list until expiry. Pure so the
/// hit/miss/expiry decision is testable without enumerating anything.
fn installed_cache_fresh(cached: &Option<(Instant, usize, Vec<AppEntry>)>, cap: usize) -> bool {
    cached.as_ref().is_some_and(|(at, cached_cap, _)| {
        *cached_cap == cap && at.elapsed() < std::time::Duration::from_secs(INSTALLED_APPS_TTL_SECS)
    })
}

/// D2 unified dirty contract. Clean → proceed. Dirty + discard → revert the
/// draft, then proceed. Dirty + no discard → 409 with **no state change**.
fn guard_dirty(inner: &mut Inner, discard_dirty: bool) -> Result<(), ApiError> {
    if !inner.is_dirty() {
        return Ok(());
    }
    if discard_dirty {
        inner.revert_draft();
        Ok(())
    } else {
        Err(ApiError::DirtyState)
    }
}

/// Percent-rect overlap test for the wizard's non-replace guard (Task
/// 4.5). Edge-touching rects (shared border) do not overlap. Pure so the
/// boundary semantics are testable without a worker.
fn rects_overlap(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)) -> bool {
    let (ax, ay, aw, ah) = a;
    let (bx, by, bw, bh) = b;
    ax < bx + bw && bx < ax + aw && ay < by + bh && by < ay + ah
}

fn ok() -> Result<Value, ApiError> {
    Ok(json!({ "ok": true }))
}

fn not_found(what: &str) -> ApiError {
    ApiError::NotFound(what.to_string())
}

fn bad_request(msg: impl Into<String>) -> ApiError {
    ApiError::BadRequest(msg.into())
}

/// Normalised comparison key for Windows paths (Task F9): trimmed,
/// forward slashes folded to backslashes, lowercased.
fn normalize_path_key(path: &str) -> String {
    path.trim().replace('/', "\\").to_lowercase()
}

/// Validate a custom library entry (Task F9): extension must be
/// exe/lnk/bat/cmd (case-insensitive), the file must exist, and the
/// name falls back to the file stem when blank.
fn validate_custom_app(name: &str, path: &str) -> Result<crate::config::CustomApp, ApiError> {
    let path = path.trim();
    let p = std::path::Path::new(path);
    let ext_ok = p.extension().is_some_and(|e| {
        ["exe", "lnk", "bat", "cmd"]
            .iter()
            .any(|k| e.eq_ignore_ascii_case(k))
    });
    if !ext_ok {
        return Err(bad_request(format!(
            "'{path}' is not an .exe, .lnk, .bat or .cmd file"
        )));
    }
    if !p.is_file() {
        return Err(bad_request(format!("'{path}' does not exist")));
    }
    let name = name.trim();
    let name = if name.is_empty() {
        p.file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default()
    } else {
        name.to_string()
    };
    if name.is_empty() {
        return Err(bad_request("application name is empty"));
    }
    Ok(crate::config::CustomApp {
        name,
        path: path.to_string(),
    })
}

/// Map an autostart registry failure to the API error the UI surfaces. Kept as
/// a pure function so the mapping is testable without touching the registry.
fn autostart_api_error(message: String) -> ApiError {
    ApiError::Internal(message)
}

/// Convert a settings DTO into the authoritative config and repair any
/// out-of-range values. Infallible by design — validation clamps rather than
/// rejects, so a crafted PUT can never poison the editor.
fn apply_settings_dto(inner: &mut Inner, settings: super::dto::SettingsDto) {
    let mut settings: crate::config::Settings = settings.into();
    settings.validate();
    inner.draft.settings = settings;
}

/// Apply AppConfig-level options. The registry is the only fallible step and is
/// performed first, so a failure leaves the draft completely unchanged.
/// Validate in-app shortcut keystrokes (Task 5.10): every entry must
/// parse under the shared GPUI-grammar check. Pure string validation
/// in the config layer; the GUI validates per-row first, this is the
/// worker backstop for crafted payloads.
fn validate_app_shortcuts(
    shortcuts: &std::collections::BTreeMap<String, Vec<String>>,
) -> Result<(), ApiError> {
    for (action, keys) in shortcuts {
        for key in keys {
            if !crate::config::validate_app_shortstroke(key) {
                return Err(bad_request(format!(
                    "invalid app shortcut '{key}' for '{action}'"
                )));
            }
        }
    }
    Ok(())
}

fn apply_options_dto(
    inner: &mut Inner,
    options: super::dto::AppOptionsDto,
) -> Result<(), ApiError> {
    validate_app_shortcuts(&options.app_shortcuts)?;
    // Only touch the registry when the value actually changes — avoids a
    // redundant HKCU write on every Settings save (R-01). A registry failure is
    // surfaced to the UI as an Internal error instead of a false success.
    if inner.draft.auto_start != options.auto_start {
        crate::autostart::set_auto_start(options.auto_start).map_err(autostart_api_error)?;
    }
    apply_options_fields(inner, options);
    Ok(())
}

/// Write the draft-level option fields only (no registry access, infallible).
/// `SettingsApply` uses this plus [`commit_autostart`] so the registry write
/// can be deferred until after the disk persist succeeds.
fn apply_options_fields(inner: &mut Inner, options: super::dto::AppOptionsDto) {
    inner.draft.auto_start = options.auto_start;
    inner.draft.close_action = options.close_action;
    inner.draft.app_shortcuts = options.app_shortcuts;
}

/// Whether the registry must be written to reach the target autostart state.
/// Pure so the commit decision is testable without touching the registry.
fn autostart_needs_write(registered: bool, target: bool) -> bool {
    registered != target
}

/// Commit the autostart preference to the registry, comparing against the
/// *registered* truth rather than the draft. That makes a retry converge
/// after a partial failure (save succeeded but the registry write failed, or
/// an external change flipped the registry): the next call re-derives the
/// write from reality instead of assuming draft == registry.
fn commit_autostart(target: bool) -> Result<(), ApiError> {
    if autostart_needs_write(crate::autostart::is_auto_start(), target) {
        crate::autostart::set_auto_start(target).map_err(autostart_api_error)?;
    }
    Ok(())
}

/// Map an engine failure to its wire status. Kept as a pure function so every
/// edge case in Decision 7 is pinned down by a test.
fn outcome_status(failure: crate::engine::ZoneFailure) -> ZoneOutcomeStatus {
    use crate::engine::ZoneFailure;
    match failure {
        ZoneFailure::Unassigned => ZoneOutcomeStatus::Unassigned,
        ZoneFailure::Unresolved => ZoneOutcomeStatus::Unresolved,
        ZoneFailure::AmbiguousPath => ZoneOutcomeStatus::AmbiguousPath,
        ZoneFailure::AmbiguousWindow => ZoneOutcomeStatus::AmbiguousWindow,
        ZoneFailure::NotRunning => ZoneOutcomeStatus::NotRunning,
        ZoneFailure::NoEligibleWindow => ZoneOutcomeStatus::NoEligibleWindow,
        ZoneFailure::LaunchFailed => ZoneOutcomeStatus::LaunchFailed,
        ZoneFailure::LauncherFailed => ZoneOutcomeStatus::LauncherFailed,
    }
}

/// Apply a profile's layout without mutating the draft (D1 "Apply does not
/// change the draft"). `launch=true` is Launch & Arrange; `launch=false` is
/// Apply (arrange running windows only, never spawn). Both verbs report the
/// same per-zone outcome shape (Decision 6).
fn apply_profile(inner: &mut Inner, name: &str, launch: bool) -> Result<ApplyResultDto, ApiError> {
    if !inner.draft.profiles.contains_key(name) {
        return Err(not_found("profile"));
    }
    let mut cfg = inner.draft.clone();
    cfg.active_profile = name.to_string();
    let area = crate::engine::work_area();
    let zones = crate::engine_core::compute_zones(cfg.active(), area);
    // One process snapshot for the whole profile — resolution is per zone but
    // enumeration is not (Decision 5). The snapshot is mutable: when a zone
    // launches an app, its resolved path is added so later zones targeting the
    // same exe/path see it as running and do not spawn a duplicate (Finding 1).
    let mut running_paths = crate::apps::running_process_image_paths();
    let intent = if launch {
        ApplyIntent::LaunchArrange
    } else {
        ApplyIntent::Apply
    };

    let mut outcomes = Vec::new();
    for z in &cfg.active().zones {
        let Some(rect) = crate::engine_core::zone_by_id(&zones, z.id) else {
            outcomes.push(ZoneOutcomeDto {
                zone_id: z.id,
                label: z.label.clone(),
                exe: z.exe.clone(),
                status: ZoneOutcomeStatus::Error,
                message: "zone has no computed rectangle".to_string(),
                launched: false, // no execution happened for this zone
            });
            continue;
        };
        let execution = crate::engine::execute_zone_with_mutable_context(
            z,
            rect,
            &cfg,
            launch,
            &mut running_paths,
            &mut inner.unsnap_cache,
        );
        let status = match &execution {
            crate::engine::ZoneExecution::Snapped { launched, .. } => {
                if *launched {
                    ZoneOutcomeStatus::LaunchedAndSnapped
                } else {
                    ZoneOutcomeStatus::Snapped
                }
            }
            crate::engine::ZoneExecution::Failed { failure, .. } => outcome_status(*failure),
        };
        // Last-known-zone memory: record per-zone successes under the
        // applied profile name (the window's actual exe via pid).
        if let crate::engine::ZoneExecution::Snapped { hwnd, .. } = &execution {
            let snapped_hwnd = *hwnd;
            inner.record_last_zone(name, snapped_hwnd, &[z.id]);
        }
        if !status.is_success() {
            tracing::warn!(
                profile = %name,
                zone = z.id,
                status = ?status,
                message = execution.message(),
                "zone did not snap"
            );
        }
        outcomes.push(ZoneOutcomeDto {
            zone_id: z.id,
            label: z.label.clone(),
            exe: z.exe.clone(),
            status,
            message: execution.message().to_string(),
            launched: execution.launched(),
        });
    }

    inner.applied_profile = name.to_string();
    inner.selected_profile = name.to_string();
    inner.log("info", format!("Applied profile {name}"));
    let result = ApplyResultDto::new(name.to_string(), intent, outcomes);
    inner.record_apply(result.clone());
    Ok(result)
}

/// Ids of the zones intersecting `rect` (strict overlap on both axes),
/// in zone order. Extracted from the span validation so `MoveWindowUnion`
/// recording and the snap-assist exclusion share the exact same set.
fn intersecting_zone_ids(
    rect: crate::engine_core::Rect,
    zones: &[crate::native_loop::OverlayZone],
) -> Vec<i32> {
    zones
        .iter()
        .filter(|zone| {
            let z = zone.rect;
            rect.x < z.x + z.w
                && z.x < rect.x + rect.w
                && rect.y < z.y + z.h
                && z.y < rect.y + rect.h
        })
        .map(|zone| zone.id)
        .collect()
}

/// Bounding-box union of the zones whose ids are in `ids`; `None` when
/// no listed zone exists in `zones`.
fn zones_bbox(
    zones: &[crate::native_loop::OverlayZone],
    ids: &[i32],
) -> Option<crate::engine_core::Rect> {
    let mut bbox: Option<crate::engine_core::Rect> = None;
    for zone in zones {
        if ids.contains(&zone.id) {
            bbox = Some(match bbox {
                None => zone.rect,
                Some(b) => crate::engine_core::zones_span_union(b, zone.rect),
            });
        }
    }
    bbox
}

/// Bounding-box union over `(id, rect)` pairs (the `compute_zones`
/// shape) — the applied-profile counterpart of [`zones_bbox`].
fn rects_bbox_for_ids(
    zones: &[(i32, crate::engine_core::Rect)],
    ids: &[i32],
) -> Option<crate::engine_core::Rect> {
    let mut bbox: Option<crate::engine_core::Rect> = None;
    for (id, rect) in zones {
        if ids.contains(id) {
            bbox = Some(match bbox {
                None => *rect,
                Some(b) => crate::engine_core::zones_span_union(b, *rect),
            });
        }
    }
    bbox
}

/// Whether `target` equals (within ±2 px per edge) the bounding-box union
/// of the zones intersecting it (F6 span validation). Pure so the accept /
/// reject decision is testable without moving a real window. The ±2px
/// per-edge tolerance is normative — not literal equality.
fn union_rect_matches_zones(
    target: crate::engine_core::Rect,
    zones: &[crate::native_loop::OverlayZone],
) -> bool {
    let ids = intersecting_zone_ids(target, zones);
    let Some(bbox) = zones_bbox(zones, &ids) else {
        return false;
    };
    (target.x - bbox.x).abs() <= 2
        && (target.y - bbox.y).abs() <= 2
        && ((target.x + target.w) - (bbox.x + bbox.w)).abs() <= 2
        && ((target.y + target.h) - (bbox.y + bbox.h)).abs() <= 2
}

/// First zone (in profile order) whose assignment resolves to `exe_path`,
/// with its pixel rect (F7). Pure: matching goes through
/// `engine::resolve_zone_paths` against the single running path, so a
/// path-assigned zone matches only on exact (normalized) equality and an
/// exe-only zone matches on basename — the same strict rules Apply uses.
fn auto_snap_zone_for_path(
    cfg: &AppConfig,
    exe_path: &str,
    area: crate::engine_core::Rect,
) -> Option<(String, crate::engine_core::Rect, i32)> {
    let running = [exe_path.to_string()];
    let normalized_exe = normalize_path_key(exe_path);
    for zone in &cfg.active().zones {
        let candidates = match crate::engine::resolve_zone_paths(zone, &running) {
            crate::engine::ZoneResolution::Resolved { candidates, .. } => candidates,
            _ => continue,
        };
        if candidates
            .iter()
            .any(|c| normalize_path_key(c) == normalized_exe)
        {
            let rect = crate::engine_core::zone_pixels(zone, area);
            return Some((zone.label.clone(), rect, zone.id));
        }
    }
    None
}

/// F7 auto-snap execution: snap `hwnd` into its assigned zone in the
/// APPLIED profile. Returns whether the window was snapped. Every
/// failure path (disabled, setting off, elevation-blocked, unknown exe,
/// no matching zone) returns `false` so the native side drops the hwnd
/// from `attempted` and it becomes eligible again on the next SHOW.
fn auto_snap_window(inner: &mut Inner, hwnd: isize) -> bool {
    if !inner.layout_enabled || !inner.draft.settings.auto_snap_new_windows {
        return false;
    }
    let h = windows::Win32::Foundation::HWND(hwnd as *mut _);
    if crate::engine::elevation_blocks(h) {
        inner.log(
            "warn",
            format!("Skipped auto-snap for elevated window {hwnd}"),
        );
        return false;
    }
    let pid = crate::engine::window_pid(h);
    let Some(exe_path) = crate::engine::process_path(pid) else {
        return false;
    };
    // Resolve against the APPLIED profile, not the draft's active one.
    let applied = inner.applied_profile.clone();
    let mut cfg = inner.draft.clone();
    cfg.active_profile = applied.clone();
    let area = crate::engine::work_area();
    let (label, rect, zone_ids) = match auto_snap_zone_for_path(&cfg, &exe_path, area) {
        Some((label, rect, zone_id)) => (label, rect, vec![zone_id]),
        None => {
            // Last-known-zone fallback (assignment always wins): when the
            // setting is on, snap into the bounding-box union of the zone
            // set this app was last snapped into under the applied
            // profile. Every remembered id must still exist there.
            if !inner.draft.settings.last_known_zone_snap {
                return false;
            }
            let app_key = super::last_zones::app_key_for_path(&exe_path);
            inner.ensure_last_zones_loaded();
            let Some(remembered) = inner.last_zones.lookup(&applied, &app_key) else {
                return false;
            };
            if remembered.is_empty()
                || !remembered
                    .iter()
                    .all(|id| cfg.active().zones.iter().any(|z| z.id == *id))
            {
                return false;
            }
            let computed = crate::engine_core::compute_zones(cfg.active(), area);
            let Some(bbox) = rects_bbox_for_ids(&computed, &remembered) else {
                return false;
            };
            (format!("last zone(s) {remembered:?}"), bbox, remembered)
        }
    };
    // F4: remember the pre-snap rect (first-seen only) before the move.
    inner.unsnap_cache.record(hwnd);
    if crate::engine::window_has_sizebox(h) {
        crate::engine::move_window_with_retries(h, rect, inner.draft.settings.dwm_snap_retries);
    } else {
        // Non-resizable window: move-only, keep size (F7).
        crate::engine::move_window_keep_size(h, rect.x, rect.y);
    }
    inner.log(
        "info",
        format!("Auto-snapped window {hwnd} into zone {label}"),
    );
    // Record on assignment-success AND fallback-success (the fallback
    // re-records the same set, refreshing its eviction recency).
    inner.record_last_zone(&applied, hwnd, &zone_ids);
    true
}

/* ------------------------- snap assist (worker) ------------------------- */

/// Facts about one enumerated real window for the snap-assist decision.
/// Gathered on the worker from `enumerate_real_windows` (visible,
/// non-tool, above the minimum size) plus the cloaked/iconic/elevation
/// probes the pure helpers need. Pure helpers below take these facts so
/// the whole occupancy/candidate matrix is unit-testable without Win32.
#[derive(Clone, Debug, PartialEq)]
struct AssistWindowFact {
    hwnd: isize,
    pid: u32,
    rect: crate::engine_core::Rect,
    title: String,
    exe_name: String,
    cloaked: bool,
    iconic: bool,
    /// Target elevated while we are not (`engine::elevation_blocks`):
    /// such windows are never offered as candidates, but they DO count
    /// toward occupancy (they physically cover space).
    elevation_blocked: bool,
}

/// Own-process test mirroring `native_loop::is_own_pid`: pid 0 (query
/// failed) never counts as own.
fn assist_is_own(pid: u32, own_pid: u32) -> bool {
    pid != 0 && pid == own_pid
}

/// Eligible snap-assist candidates in enumeration (Z-)order, capped at
/// 6: visible real windows that are not minimized, not cloaked, not
/// ours, not elevation-blocked, and not the just-snapped window.
fn assist_candidates(
    facts: &[AssistWindowFact],
    just_snapped: isize,
    own_pid: u32,
) -> Vec<crate::native_loop::AssistCandidate> {
    facts
        .iter()
        .filter(|f| {
            !f.cloaked
                && !f.iconic
                && !f.elevation_blocked
                && f.pid != 0
                && !assist_is_own(f.pid, own_pid)
                && f.hwnd != just_snapped
        })
        .take(6)
        .map(|f| crate::native_loop::AssistCandidate {
            hwnd: f.hwnd,
            exe_name: f.exe_name.clone(),
            title: f.title.clone(),
        })
        .collect()
}

/// Whether any window of the occupancy population covers `zone_rect`:
/// its centre lies inside the zone, OR it intersects the zone with
/// intersection area > 50% of the ZONE's area (degenerate zones with
/// area <= 0 skip the intersection test). The population is every
/// enumerated visible real window except cloaked, iconic/minimized,
/// own-pid and the just-snapped window; elevated windows count.
fn assist_zone_occupied(
    zone_rect: crate::engine_core::Rect,
    facts: &[AssistWindowFact],
    just_snapped: isize,
    own_pid: u32,
) -> bool {
    let zone_area = zone_rect.w as i64 * zone_rect.h as i64;
    facts.iter().any(|f| {
        if f.cloaked || f.iconic || f.hwnd == just_snapped || assist_is_own(f.pid, own_pid) {
            return false;
        }
        let cx = f.rect.x + f.rect.w / 2;
        let cy = f.rect.y + f.rect.h / 2;
        if cx >= zone_rect.x
            && cx < zone_rect.x + zone_rect.w
            && cy >= zone_rect.y
            && cy < zone_rect.y + zone_rect.h
        {
            return true;
        }
        if zone_area <= 0 {
            return false;
        }
        let ix = (f.rect.x + f.rect.w).min(zone_rect.x + zone_rect.w) - f.rect.x.max(zone_rect.x);
        let iy = (f.rect.y + f.rect.h).min(zone_rect.y + zone_rect.h) - f.rect.y.max(zone_rect.y);
        if ix <= 0 || iy <= 0 {
            return false;
        }
        2 * (ix as i64 * iy as i64) > zone_area
    })
}

/// Drag zones that are neither excluded (the just-snapped target zone /
/// intersecting span set — defense in depth on top of occupancy) nor
/// occupied, in zone order.
fn empty_assist_zones(
    zones: &[crate::native_loop::OverlayZone],
    facts: &[AssistWindowFact],
    just_snapped: isize,
    own_pid: u32,
    excluded_ids: &[i32],
) -> Vec<crate::native_loop::OverlayZone> {
    zones
        .iter()
        .filter(|z| !excluded_ids.contains(&z.id))
        .filter(|z| !assist_zone_occupied(z.rect, facts, just_snapped, own_pid))
        .cloned()
        .collect()
}

/// Pure snap-assist decision: `Some((target_zone, target_rect,
/// candidates))` only when the setting is on, the layout is enabled,
/// at least one candidate exists, and at least one empty zone remains.
/// The target is the first empty zone by zone order.
fn compute_assist_payload(
    snap_assist_on: bool,
    layout_enabled: bool,
    zones: &[crate::native_loop::OverlayZone],
    facts: &[AssistWindowFact],
    just_snapped: isize,
    own_pid: u32,
    excluded_ids: &[i32],
) -> Option<(
    i32,
    crate::engine_core::Rect,
    Vec<crate::native_loop::AssistCandidate>,
)> {
    if !snap_assist_on || !layout_enabled {
        return None;
    }
    let candidates = assist_candidates(facts, just_snapped, own_pid);
    if candidates.is_empty() {
        return None;
    }
    let empties = empty_assist_zones(zones, facts, just_snapped, own_pid, excluded_ids);
    let target = empties.first()?;
    Some((target.id, target.rect, candidates))
}

/// Shell/desktop window classes that must never count as assist
/// candidates or occupants: the desktop itself (Progman/WorkerW cover
/// the whole screen and would mark every zone occupied) and the
/// taskbar. Mirrors the auto-snap excluded classes in `native_loop`.
fn assist_shell_class_excluded(class: &str) -> bool {
    ["Progman", "WorkerW", "Shell_TrayWnd"]
        .iter()
        .any(|c| class.eq_ignore_ascii_case(c))
}

/// Gather assist facts from the live desktop (worker thread).
fn gather_assist_facts(min_px: i32) -> Vec<AssistWindowFact> {
    crate::engine::enumerate_real_windows(min_px)
        .into_iter()
        .filter(|w| !assist_shell_class_excluded(&w.class))
        .map(|w| {
            let h = windows::Win32::Foundation::HWND(w.hwnd as *mut _);
            let exe_name = w
                .process_path
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or("")
                .to_string();
            AssistWindowFact {
                hwnd: w.hwnd,
                pid: w.pid,
                rect: w.rect,
                title: w.title,
                exe_name,
                cloaked: crate::engine::is_cloaked(h),
                iconic: unsafe { windows::Win32::UI::WindowsAndMessaging::IsIconic(h).as_bool() },
                elevation_blocked: crate::engine::elevation_blocks(h),
            }
        })
        .collect()
}

/// Worker snap-assist trigger, called at the MoveWindow/MoveWindowUnion
/// success points only (zone found / union validated + move issued).
/// Sends `ShowSnapAssist` when the pure decision yields a payload.
fn maybe_show_snap_assist(
    inner: &Inner,
    notifier: &NativeNotifier,
    zones: &[crate::native_loop::OverlayZone],
    anchor: crate::engine_core::Rect,
    excluded_ids: &[i32],
    just_snapped: isize,
) {
    let facts = gather_assist_facts(inner.draft.settings.min_window_px);
    let Some((target_zone, target_rect, candidates)) = compute_assist_payload(
        inner.draft.settings.snap_assist,
        inner.layout_enabled,
        zones,
        &facts,
        just_snapped,
        std::process::id(),
        excluded_ids,
    ) else {
        return;
    };
    tracing::info!(
        target_zone,
        candidates = candidates.len(),
        "snap assist offered after drag-snap"
    );
    notifier.show_snap_assist(anchor, target_zone, target_rect, candidates);
}

fn inactive_result(inner: &Inner) -> Value {
    json!({
        "ok": true,
        "applied": false,
        "inactive": true,
        "reason": "layout_disabled",
        "profile": inner.selected_profile,
    })
}

/// Push every full-state native refresh after a whole-draft restore
/// (N2): the exact sync set the Reload arm sends, so Undo/Redo/Revert
/// cannot leave the tray, hotkeys, overlay style, drag-snap options or
/// auto-snap toggle describing the pre-restore draft.
fn sync_native_after_draft_restore(inner: &Inner, notifier: &NativeNotifier) {
    notifier.rebuild_menu(inner);
    notifier.set_toggle_label(inner.layout_enabled);
    notifier.reregister_hotkeys(&crate::system::combined_bindings(&inner.draft));
    notifier.sync_overlay_style(&inner.draft.settings);
    notifier.sync_drag_snap_options(&inner.draft.settings);
    notifier.sync_auto_snap(&inner.draft.settings);
}

/// Shared enable path for the UI Enable command and the tray toggle (D4/F6).
/// Re-applies the selected profile with normal Apply behavior when the draft is
/// clean, but never applies a dirty draft (D2). Both surfaces must behave
/// identically for the same "Enable" verb.
fn enable_and_reapply(inner: &mut Inner, ctx: &mut CommandContext<'_>) {
    inner.layout_enabled = true;
    ctx.notifier.set_toggle_label(true);
    ctx.notifier.rebuild_menu(inner);
    inner.log("info", "Layout enabled");
    // Restore automation: re-apply the selected profile with the normal
    // Apply behavior, but never apply a dirty draft (D2).
    if !inner.is_dirty() {
        let name = inner.selected_profile.clone();
        if !name.is_empty() {
            match apply_profile(inner, &name, false) {
                Ok(_) => {
                    // Re-apply may change Applied when Selected differed;
                    // refresh the tray after it, not just before.
                    ctx.notifier.rebuild_menu(inner);
                }
                Err(e) => {
                    tracing::warn!(error = ?e, "re-apply on enable failed");
                    inner.log("error", format!("re-apply on enable failed: {e}"));
                }
            }
        }
    } else {
        tracing::warn!("enable skipped re-apply: draft has unsaved changes");
        inner.log("warn", "enable skipped re-apply: draft has unsaved changes");
    }
}

/// Execute one command against authoritative state.
pub fn handle(
    payload: CommandPayload,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    match payload {
        CommandPayload::StateGet => {
            let area = RectDto::from(&crate::engine::work_area());
            // Read the real registry state so the Settings toggle can be seeded
            // from what Windows actually has, not from the config draft.
            let auto_start_registered = crate::autostart::is_auto_start();
            Ok(serde_json::to_value(inner.state_snapshot(
                area,
                &ctx.hotkey_failures,
                auto_start_registered,
            ))
            .map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::StatusGet => {
            let area = RectDto::from(&crate::engine::work_area());
            // Status-only response discards every other snapshot field, so no
            // registry read is needed here.
            let status = inner
                .state_snapshot(area, &ctx.hotkey_failures, false)
                .status;
            Ok(serde_json::to_value(status).map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::Shutdown => {
            ctx.shutdown.trigger();
            ok()
        }

        // ------------------------------ profiles ---------------------------
        CommandPayload::ProfilesList => {
            let rows: Vec<_> = inner
                .draft
                .profiles
                .values()
                .map(|p| {
                    super::dto::ProfileSummary::new(
                        p,
                        &inner.applied_profile,
                        &inner.selected_profile,
                    )
                })
                .collect();
            Ok(serde_json::to_value(rows).map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::ProfileCreate {
            name,
            discard_dirty,
        } => {
            // D2: creating a profile switches the editor to it, so it is guarded
            // like every other switch operation. Dirty + no discard → 409 with
            // no state change; dirty + discard → revert, then create.
            guard_dirty(inner, discard_dirty)?;
            let name = name.trim().to_string();
            if name.is_empty() {
                return Err(bad_request("profile name is empty"));
            }
            if inner.draft.profiles.contains_key(&name) {
                return Err(bad_request("profile already exists"));
            }
            inner.draft.profiles.insert(
                name.clone(),
                Profile {
                    name: name.clone(),
                    hotkey: String::new(),
                    zones: Vec::new(),
                },
            );
            // Switch to the brand-new profile in the same atomic command so the
            // editor immediately shows its blank canvas. D6: only the draft's
            // active profile and the Selected dimension change — the Applied
            // profile is untouched (creating a profile never applies it).
            inner.draft.active_profile = name.clone();
            inner.selected_profile = name.clone();
            inner.selected_zone = -1;
            inner.push_history();
            ctx.notifier.rebuild_menu(inner);
            inner.log("info", format!("Created profile {name}"));
            Ok(json!({ "name": name }))
        }
        CommandPayload::ProfileRename { name, new_name } => {
            let new_name = new_name.trim().to_string();
            if new_name.is_empty() {
                return Err(bad_request("new profile name is empty"));
            }
            if !inner.draft.profiles.contains_key(&name) {
                return Err(not_found("profile"));
            }
            if name != new_name && inner.draft.profiles.contains_key(&new_name) {
                return Err(bad_request("profile already exists"));
            }
            let mut profile = inner.draft.profiles.remove(&name).unwrap();
            profile.name = new_name.clone();
            inner.draft.profiles.insert(new_name.clone(), profile);
            if inner.applied_profile == name {
                inner.applied_profile = new_name.clone();
            }
            if inner.selected_profile == name {
                inner.selected_profile = new_name.clone();
            }
            if inner.draft.active_profile == name {
                inner.draft.active_profile = new_name.clone();
            }
            // Last-zone hygiene: move remembered zones to the new name
            // so the history is not orphaned under the old profile name.
            inner.rename_last_zone_profile(&name, &new_name);
            inner.push_history();
            ctx.notifier.rebuild_menu(inner);
            // F5: the profile_switch key embeds the profile name, so a
            // rename must re-register the combined map.
            ctx.notifier
                .reregister_hotkeys(&crate::system::combined_bindings(&inner.draft));
            inner.log("info", format!("Renamed profile {name} to {new_name}"));
            ok()
        }
        CommandPayload::ProfileDelete { name } => {
            if !inner.draft.profiles.contains_key(&name) {
                return Err(not_found("profile"));
            }
            if inner.draft.profiles.len() == 1 {
                return Err(bad_request("cannot delete the last profile"));
            }
            inner.draft.profiles.remove(&name);
            let fallback = inner
                .draft
                .profiles
                .keys()
                .next()
                .cloned()
                .unwrap_or_default();
            if inner.applied_profile == name {
                inner.applied_profile.clear(); // D: clear Applied dimension
            }
            if inner.selected_profile == name {
                inner.selected_profile = fallback.clone();
            }
            if inner.draft.active_profile == name {
                inner.draft.active_profile = fallback;
            }
            // Last-zone hygiene: purge remembered zones for the deleted
            // profile so stale entries do not linger in the sidecar.
            inner.purge_last_zone_profile(&name);
            inner.draft.validate();
            inner.push_history();
            ctx.notifier.rebuild_menu(inner);
            // F5: the deleted profile's switch binding must leave the
            // combined map.
            ctx.notifier
                .reregister_hotkeys(&crate::system::combined_bindings(&inner.draft));
            inner.log("info", format!("Deleted profile {name}"));
            ok()
        }
        CommandPayload::ProfileDuplicate { name, new_name } => {
            let new_name = new_name.trim().to_string();
            if new_name.is_empty() {
                return Err(bad_request("new profile name is empty"));
            }
            let mut profile = inner
                .draft
                .profiles
                .get(&name)
                .cloned()
                .ok_or_else(|| not_found("profile"))?;
            if inner.draft.profiles.contains_key(&new_name) {
                return Err(bad_request("profile already exists"));
            }
            profile.name = new_name.clone();
            // F5: the copy must not inherit the source's switch hotkey —
            // two profiles sharing one binding would fail registration
            // for the second. The user binds the copy explicitly.
            profile.hotkey = String::new();
            inner.draft.profiles.insert(new_name.clone(), profile);
            inner.push_history();
            ctx.notifier.rebuild_menu(inner);
            ctx.notifier
                .reregister_hotkeys(&crate::system::combined_bindings(&inner.draft));
            inner.log("info", format!("Duplicated profile {name} as {new_name}"));
            ok()
        }
        CommandPayload::ProfileLoad {
            name,
            discard_dirty,
        } => {
            guard_dirty(inner, discard_dirty)?;
            if !inner.draft.profiles.contains_key(&name) {
                return Err(not_found("profile"));
            }
            // Rail: load the target profile's zones into the draft for editing.
            inner.draft.active_profile = name.clone();
            inner.selected_profile = name.clone();
            inner.push_history();
            ctx.notifier.rebuild_menu(inner);
            inner.log("info", format!("Loaded profile {name} into draft"));
            ok()
        }
        CommandPayload::ProfileSelect {
            name,
            discard_dirty,
        } => {
            guard_dirty(inner, discard_dirty)?;
            if !inner.draft.profiles.contains_key(&name) {
                return Err(not_found("profile"));
            }
            // Home: selection only — no draft change, no apply (D6).
            inner.selected_profile = name.clone();
            ctx.notifier.rebuild_menu(inner);
            inner.log("info", format!("Selected profile {name}"));
            ok()
        }
        CommandPayload::ProfileApply {
            name,
            discard_dirty,
        } => {
            guard_dirty(inner, discard_dirty)?;
            if !inner.draft.profiles.contains_key(&name) {
                inner.log(
                    "error",
                    format!("apply profile {name} failed: profile not found"),
                );
                return Err(not_found("profile"));
            }
            inner.selected_profile = name.clone();
            if !inner.layout_enabled {
                // D6: tray select-only while disabled (D4 suspends automation).
                ctx.notifier.rebuild_menu(inner);
                inner.log("info", format!("Selected profile {name} (layout disabled)"));
                inner.record_apply_inactive();
                return Ok(inactive_result(inner));
            }
            // Worker-level apply failures (tray replies are dropped
            // native-side) land in the snapshot log Console channel
            // (Task 4.3-C); per-zone failures already surface via
            // last_apply + bridge toast (Task 4.1).
            let result = match apply_profile(inner, &name, false) {
                Ok(result) => result,
                Err(e) => {
                    inner.log("error", format!("apply profile {name} failed: {e}"));
                    return Err(e);
                }
            };
            ctx.notifier.rebuild_menu(inner);
            Ok(serde_json::to_value(result).map_err(|e| ApiError::Internal(e.to_string()))?)
        }

        // ------------------------------- zones -----------------------------
        CommandPayload::ZonesList => {
            let zones: Vec<ZoneDto> = inner
                .draft
                .active()
                .zones
                .iter()
                .map(ZoneDto::from)
                .collect();
            Ok(serde_json::to_value(zones).map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::ZoneCreate { zone } => {
            let mut z: Zone = zone.into();
            z.gap = crate::config::clamp_gap(z.gap);
            let next = inner
                .draft
                .active()
                .zones
                .iter()
                .map(|z| z.id)
                .max()
                .unwrap_or(0)
                + 1;
            z.id = next;
            inner.draft.active_mut().zones.push(z.clone());
            inner.selected_zone = next;
            inner.push_history();
            inner.log("info", format!("Created zone {next}"));
            Ok(serde_json::to_value(ZoneDto::from(&z))
                .map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::ZoneUpdate { id, zone } => {
            let mut z: Zone = zone.into();
            z.gap = crate::config::clamp_gap(z.gap);
            z.id = id;
            let zones = &mut inner.draft.active_mut().zones;
            let slot = zones
                .iter_mut()
                .find(|z| z.id == id)
                .ok_or_else(|| not_found("zone"))?;
            *slot = z.clone();
            inner.push_history();
            Ok(serde_json::to_value(ZoneDto::from(&z))
                .map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::ZoneGapSetAll { gap } => {
            let gap = crate::config::clamp_gap(gap);
            for zone in &mut inner.draft.active_mut().zones {
                zone.gap = gap;
            }
            // Exactly ONE history entry for the whole profile (no-op when
            // nothing changed, like every other mutating command), so a
            // single Undo restores every zone's previous gap.
            inner.push_history();
            inner.log("info", format!("Set all zone gaps to {gap}"));
            ok()
        }
        CommandPayload::ZonesBatchUpdate { updates } => {
            {
                let zones = &mut inner.draft.active_mut().zones;
                // Validate every id before touching anything: a single unknown
                // id must leave the draft completely unchanged (no partial
                // mutation) and must not create an undo point.
                for u in &updates {
                    if !zones.iter().any(|z| z.id == u.id) {
                        return Err(not_found("zone"));
                    }
                }
                for u in &updates {
                    if let Some(z) = zones.iter_mut().find(|z| z.id == u.id) {
                        z.x = u.x;
                        z.y = u.y;
                        z.w = u.w;
                        z.h = u.h;
                    }
                }
            }
            // One history entry for the entire batch, regardless of how many
            // zones were affected. `push_history` is a no-op when nothing
            // actually changed, matching every other mutating command.
            inner.push_history();
            let updated: Vec<ZoneDto> = updates
                .iter()
                .map(|u| {
                    inner
                        .draft
                        .active()
                        .zones
                        .iter()
                        .find(|z| z.id == u.id)
                        .map(ZoneDto::from)
                        .unwrap()
                })
                .collect();
            Ok(serde_json::to_value(updated).map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::WizardApply {
            zones: template_zones,
            replace,
        } => {
            // Validate everything before touching the draft (Task 4.5):
            // a rejected template leaves zones and history untouched.
            if template_zones.is_empty() {
                let e = bad_request("wizard template has no zones");
                inner.log("error", format!("wizard apply failed: {e}"));
                return Err(e);
            }
            if !replace {
                let existing = &inner.draft.active().zones;
                for t in &template_zones {
                    if let Some(z) = existing
                        .iter()
                        .find(|z| rects_overlap((t.x, t.y, t.w, t.h), (z.x, z.y, z.w, z.h)))
                    {
                        let e = bad_request(format!(
                            "template zone \"{}\" overlaps existing zone \"{}\" — enable Replace or move the existing zone",
                            t.label, z.label
                        ));
                        inner.log("error", format!("wizard apply failed: {e}"));
                        return Err(e);
                    }
                }
            }
            let zones = &mut inner.draft.active_mut().zones;
            let mut next_id = zones.iter().map(|z| z.id).max().unwrap_or(0) + 1;
            let mut selected = -1;
            if replace && !zones.is_empty() {
                // Reuse the first zone in place (geometry + label + gap,
                // mirroring the old GUI sequence's ZoneUpdate), delete
                // the rest, then create the remaining template zones.
                // Fix 3: Zone 1 takes the template gap like zones 2+
                // (uniform "replace with template"), instead of keeping
                // its old gap.
                let first = &template_zones[0];
                zones[0].x = first.x;
                zones[0].y = first.y;
                zones[0].w = first.w;
                zones[0].h = first.h;
                zones[0].label = first.label.clone();
                zones[0].gap = crate::config::clamp_gap(first.gap);
                selected = zones[0].id;
                zones.drain(1..);
                for t in template_zones.iter().skip(1) {
                    let mut z: Zone = t.clone().into();
                    z.gap = crate::config::clamp_gap(z.gap);
                    z.id = next_id;
                    next_id += 1;
                    selected = z.id;
                    zones.push(z);
                }
            } else {
                for t in &template_zones {
                    let mut z: Zone = t.clone().into();
                    z.gap = crate::config::clamp_gap(z.gap);
                    z.id = next_id;
                    next_id += 1;
                    selected = z.id;
                    zones.push(z);
                }
            }
            let count = zones.len();
            inner.selected_zone = selected;
            // One history entry for the whole template (no-op when the
            // resulting draft is unchanged, like every other command).
            inner.push_history();
            inner.log("info", format!("Applied wizard template ({count} zones)"));
            ok()
        }
        CommandPayload::ZoneDelete { id } => {
            let zones = &mut inner.draft.active_mut().zones;
            let pos = zones
                .iter()
                .position(|z| z.id == id)
                .ok_or_else(|| not_found("zone"))?;
            zones.remove(pos);
            if inner.selected_zone == id {
                inner.selected_zone = -1;
            }
            inner.push_history();
            inner.log("info", format!("Deleted zone {id}"));
            ok()
        }
        CommandPayload::ZoneClear => {
            let zones = &mut inner.draft.active_mut().zones;
            let count = zones.len();
            zones.clear();
            inner.selected_zone = -1;
            // One history entry for the whole clear (no-op when already
            // empty, like every other mutating command), so Ctrl+Z
            // restores the entire set at once.
            inner.push_history();
            inner.log("info", format!("Cleared {count} zones"));
            ok()
        }
        CommandPayload::ZoneSplit { id, spec } => {
            let ratio = spec.ratio.clamp(0.05, 0.95);
            let zones = &mut inner.draft.active_mut().zones;
            let pos = zones
                .iter()
                .position(|z| z.id == id)
                .ok_or_else(|| not_found("zone"))?;
            let original = zones[pos].clone();
            let new_id = zones.iter().map(|z| z.id).max().unwrap_or(0) + 1;
            let mut first = original.clone();
            let mut second = original.clone();
            second.id = new_id;
            if spec.axis.eq_ignore_ascii_case("x") {
                let w1 = original.w * ratio;
                first.w = w1;
                second.x = original.x + w1;
                second.w = original.w - w1;
            } else {
                let h1 = original.h * ratio;
                first.h = h1;
                second.y = original.y + h1;
                second.h = original.h - h1;
            }
            zones[pos] = first.clone();
            zones.insert(pos + 1, second.clone());
            inner.selected_zone = new_id;
            inner.push_history();
            inner.log("info", format!("Split zone {id} into {id} and {new_id}"));
            Ok(json!({
                "first": ZoneDto::from(&first),
                "second": ZoneDto::from(&second),
            }))
        }
        CommandPayload::ZoneMerge { spec } => {
            if spec.source_id == spec.target_id {
                return Err(bad_request("cannot merge a zone into itself"));
            }
            let zones = &mut inner.draft.active_mut().zones;
            let src_pos = zones
                .iter()
                .position(|z| z.id == spec.source_id)
                .ok_or_else(|| not_found("source zone"))?;
            let tgt_pos = zones
                .iter()
                .position(|z| z.id == spec.target_id)
                .ok_or_else(|| not_found("target zone"))?;
            let source = zones[src_pos].clone();
            let mut target = zones[tgt_pos].clone();
            let x = source.x.min(target.x);
            let y = source.y.min(target.y);
            let r = (source.x + source.w).max(target.x + target.w);
            let b = (source.y + source.h).max(target.y + target.h);
            target.x = x;
            target.y = y;
            target.w = r - x;
            target.h = b - y;
            // Remove the higher index first so the other position stays valid.
            let remove_first = src_pos.max(tgt_pos);
            zones.remove(remove_first);
            let keep_pos = src_pos.min(tgt_pos);
            zones[keep_pos] = target.clone();
            if inner.selected_zone == spec.source_id {
                inner.selected_zone = spec.target_id;
            }
            inner.push_history();
            inner.log(
                "info",
                format!("Merged zone {} into {}", spec.source_id, spec.target_id),
            );
            Ok(serde_json::to_value(ZoneDto::from(&target))
                .map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::ZoneAssign { id, spec } => {
            let zones = &mut inner.draft.active_mut().zones;
            let z = zones
                .iter_mut()
                .find(|z| z.id == id)
                .ok_or_else(|| not_found("zone"))?;
            // D3: preserve geometry, id and position; reset *all* automation
            // rules to their `Zone::default()` values — including launch mode
            // and the macro key delay, which are application-specific rules too.
            // The application library entry is never touched.
            z.label = spec.label;
            z.exe = spec.exe;
            z.path = spec.path;
            z.launcher_path = spec.launcher_path;
            z.launcher_show_console = spec.launcher_show_console;
            z.launch_mode = crate::config::LaunchMode::default();
            z.url.clear();
            z.title_match.clear();
            z.tab_behavior = crate::config::TabBehavior::default();
            z.macro_enabled = false;
            z.trigger_title.clear();
            z.macro_text.clear();
            z.notes.clear();
            z.key_delay = crate::config::Zone::default().key_delay;
            let dto = ZoneDto::from(&*z);
            inner.push_history();
            inner.log("info", format!("Assigned {} to zone {id}", dto.exe));
            Ok(serde_json::to_value(dto).map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::ZoneUnassign { id } => {
            let zones = &mut inner.draft.active_mut().zones;
            let z = zones
                .iter_mut()
                .find(|z| z.id == id)
                .ok_or_else(|| not_found("zone"))?;
            // D3: an unassigned zone must be *fully* clean. Reset every
            // automation field to its `Zone::default()` value, mirroring
            // `ZoneAssign` above. A leftover launcher_path would still make
            // `engine_core::launch_spec` return `LaunchSpec::Script` and could
            // execute that script on Apply/hotkey even though the zone shows as
            // unassigned.
            let defaults = crate::config::Zone::default();
            z.label.clear();
            z.exe.clear();
            z.path.clear();
            z.launcher_path = defaults.launcher_path;
            z.launcher_show_console = defaults.launcher_show_console;
            z.launch_mode = crate::config::LaunchMode::default();
            z.url.clear();
            z.title_match.clear();
            z.tab_behavior = crate::config::TabBehavior::default();
            z.macro_enabled = false;
            z.trigger_title.clear();
            z.macro_text.clear();
            z.notes.clear();
            z.key_delay = defaults.key_delay;
            inner.push_history();
            inner.log("info", format!("Cleared assignment on zone {id}"));
            ok()
        }
        CommandPayload::Undo => {
            if !inner.undo() {
                return Err(bad_request("nothing to undo"));
            }
            // Undo restores a whole draft (settings included) without a
            // save; keep the free-function snapshot mirroring the draft.
            crate::config::refresh_loaded_settings(&inner.draft.settings);
            // N2: re-sync native state exactly like Reload.
            sync_native_after_draft_restore(inner, &ctx.notifier);
            inner.log("info", "Undo");
            ok()
        }
        CommandPayload::Redo => {
            if !inner.redo() {
                return Err(bad_request("nothing to redo"));
            }
            crate::config::refresh_loaded_settings(&inner.draft.settings);
            sync_native_after_draft_restore(inner, &ctx.notifier);
            inner.log("info", "Redo");
            ok()
        }

        // ------------------------------ apps -------------------------------
        CommandPayload::AppsList { source } => {
            let ttl = std::time::Duration::from_secs(inner.draft.settings.running_apps_ttl_secs);
            let list = if source.eq_ignore_ascii_case("running") {
                let fresh = ctx
                    .running_cache
                    .as_ref()
                    .is_some_and(|(at, _)| at.elapsed() < ttl);
                if !fresh {
                    let found = apps::enumerate_running_apps();
                    *ctx.running_cache = Some((Instant::now(), found));
                }
                ctx.running_cache
                    .as_ref()
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default()
            } else {
                // Installed enumeration is expensive (Start Menu + registry)
                // and runs synchronously on this worker, so it is cached in
                // Inner state; see INSTALLED_APPS_TTL_SECS / installed_cache_fresh.
                let cap = crate::config::loaded_settings().app_list_cap;
                if !installed_cache_fresh(&inner.installed_cache, cap) {
                    let found = apps::enumerate_installed_apps();
                    inner.installed_cache = Some((Instant::now(), cap, found));
                }
                inner
                    .installed_cache
                    .as_ref()
                    .map(|(_, _, v)| v.clone())
                    .unwrap_or_default()
            };
            let mut dtos = Inner::app_dtos(&list);
            if source.eq_ignore_ascii_case("installed") {
                // Merge custom entries post-cache (Task F9): always
                // from the current draft, so adds/removes appear
                // immediately without waiting out the enumeration TTL.
                // Installed enumeration wins on duplicate paths.
                let installed: std::collections::HashSet<String> =
                    list.iter().map(|e| normalize_path_key(&e.path)).collect();
                for ca in &inner.draft.custom_apps {
                    if installed.contains(&normalize_path_key(&ca.path)) {
                        continue;
                    }
                    let exe = std::path::Path::new(&ca.path)
                        .file_name()
                        .map(|f| f.to_string_lossy().to_string())
                        .unwrap_or_default();
                    dtos.push(super::dto::AppEntryDto {
                        id: format!("custom:{}", ca.path),
                        label: ca.name.clone(),
                        exe,
                        path: ca.path.clone(),
                    });
                }
            }
            Ok(serde_json::to_value(dtos).map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::CustomAppAdd { name, path } => {
            let entry = validate_custom_app(&name, &path)?;
            if inner
                .draft
                .custom_apps
                .iter()
                .any(|c| normalize_path_key(&c.path) == normalize_path_key(&entry.path))
            {
                return Err(bad_request(format!(
                    "'{}' is already in your library",
                    entry.path
                )));
            }
            inner.draft.custom_apps.push(entry);
            // Perf H3: draft mutated without `push_history` — invalidate the
            // cached serialization (also on the rollback path below).
            inner.bump_draft_rev();
            // Persist immediately (explicit user action); roll back on
            // save failure so memory never diverges from disk silently.
            // Only `custom_apps` is written — any other unsaved draft edits
            // must stay unsaved/dirty (Task P1).
            if let Err(e) = inner.save_custom_apps_only() {
                inner.draft.custom_apps.pop();
                inner.bump_draft_rev();
                return Err(ApiError::Internal(e.to_string()));
            }
            inner.log("info", "Added custom application");
            ok()
        }
        CommandPayload::CustomAppRemove { path } => {
            let key = normalize_path_key(&path);
            let Some(ix) = inner
                .draft
                .custom_apps
                .iter()
                .position(|c| normalize_path_key(&c.path) == key)
            else {
                return Err(bad_request(format!("'{path}' is not in your library")));
            };
            let removed = inner.draft.custom_apps.remove(ix);
            // Perf H3: draft mutated without `push_history` — invalidate the
            // cached serialization (also on the rollback path below).
            inner.bump_draft_rev();
            // Only `custom_apps` is written — any other unsaved draft edits
            // must stay unsaved/dirty (Task P1).
            if let Err(e) = inner.save_custom_apps_only() {
                inner.draft.custom_apps.insert(ix, removed);
                inner.bump_draft_rev();
                return Err(ApiError::Internal(e.to_string()));
            }
            inner.log("info", "Removed custom application");
            ok()
        }
        CommandPayload::Save => {
            inner.save().map_err(ApiError::Internal)?;
            inner.log("info", "Saved configuration");
            ok()
        }
        CommandPayload::Apply { discard_dirty } => {
            guard_dirty(inner, discard_dirty)?;
            if !inner.layout_enabled {
                inner.record_apply_inactive();
                return Ok(inactive_result(inner));
            }
            let name = inner.selected_profile.clone();
            let result = apply_profile(inner, &name, false)?;
            // Apply changes the applied dimension; refresh the tray checkmark
            // and header so they never lag behind authoritative state.
            ctx.notifier.rebuild_menu(inner);
            Ok(serde_json::to_value(result).map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::LaunchArrange { discard_dirty } => {
            guard_dirty(inner, discard_dirty)?;
            if !inner.layout_enabled {
                inner.record_apply_inactive();
                return Ok(inactive_result(inner));
            }
            let name = inner.selected_profile.clone();
            let result = apply_profile(inner, &name, true)?;
            ctx.notifier.rebuild_menu(inner);
            Ok(serde_json::to_value(result).map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::Preview => {
            // D5: inspect the steps without executing anything.
            let name = inner.selected_profile.clone();
            let mut cfg = inner.draft.clone();
            cfg.active_profile = name.clone();
            let area = crate::engine::work_area();
            let zones = crate::engine_core::compute_zones(cfg.active(), area);
            let mut steps: Vec<String> = Vec::new();
            let mut placements: Vec<super::dto::PreviewPlacement> = Vec::new();
            for z in cfg.active().zones.iter() {
                let r = crate::engine_core::zone_by_id(&zones, z.id)
                    .map(|r| format!("{},{} {}x{}", r.x, r.y, r.w, r.h))
                    .unwrap_or_else(|| "?".into());
                // D5: describe what would actually run. A launcher script
                // replaces the EXE — never claim the EXE will be launched.
                let what = if z.launcher_path.trim().is_empty() {
                    format!("launch/attach {}", z.exe)
                } else {
                    format!("run script {} (arrange its window)", z.launcher_path.trim())
                };
                let step = format!("{what} -> {r}");
                placements.push(super::dto::PreviewPlacement {
                    label: z.label.clone(),
                    x: z.x,
                    y: z.y,
                    w: z.w,
                    h: z.h,
                    text: step.clone(),
                });
                steps.push(step);
            }
            let dto = PreviewDto {
                profile: name,
                steps,
                executed: false,
                placements,
            };
            Ok(serde_json::to_value(dto).map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::Revert => {
            inner.revert_draft();
            crate::config::refresh_loaded_settings(&inner.draft.settings);
            // N2: re-sync native state exactly like Reload.
            sync_native_after_draft_restore(inner, &ctx.notifier);
            inner.log("info", "Reverted draft to saved state");
            ok()
        }
        CommandPayload::Disable => {
            inner.layout_enabled = false;
            ctx.notifier.set_toggle_label(false);
            ctx.notifier.rebuild_menu(inner);
            // Snap assist must never survive a layout disable.
            ctx.notifier.hide_snap_assist();
            inner.log("info", "Layout disabled (runtime only)");
            ok()
        }
        CommandPayload::Enable => {
            enable_and_reapply(inner, ctx);
            ok()
        }

        // ------------------------ settings / hotkeys -----------------------
        CommandPayload::SettingsGet => {
            let dto = super::dto::SettingsDto::from(&inner.draft.settings);
            Ok(serde_json::to_value(dto).map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::SettingsSet { settings } => {
            apply_settings_dto(inner, settings);
            // No save on this path, so refresh the free-function settings
            // snapshot explicitly: app enumeration reads app-list cap /
            // min-window from it and must see the new values immediately.
            // (`SettingsApply` gets this via `save()` instead.)
            crate::config::refresh_loaded_settings(&inner.draft.settings);
            // Autostart is owned by AppOptionsSet, which the Settings view calls
            // immediately afterwards. Re-writing the OLD value here was both
            // redundant and misleading (R-01); do not touch the registry here.
            inner.push_history();
            // Reverse update: overlay tints/alpha are cached on the native
            // thread, so a Settings edit must refresh them (§3.3 step 4).
            ctx.notifier.sync_overlay_style(&inner.draft.settings);
            ctx.notifier.sync_drag_snap_options(&inner.draft.settings);
            ctx.notifier.sync_auto_snap(&inner.draft.settings);
            inner.log("info", "Settings updated");
            ok()
        }
        CommandPayload::AppOptionsSet { options } => {
            apply_options_dto(inner, options)?;
            inner.push_history();
            inner.log("info", "Application options updated");
            ok()
        }
        CommandPayload::SettingsApply { settings, options } => {
            // One atomic mutation with a SINGLE undo point. The registry
            // commit is deferred until after the disk persist (Task 1.2-C):
            // both DTOs are written to the draft first, then persisted, and
            // only then is the autostart registry value committed — so a
            // failed save can never leave the registry ahead of the disk
            // config. (The loaded-settings snapshot refresh rides along via
            // `save()` → `save_config`/`save_to`.)
            validate_app_shortcuts(&options.app_shortcuts)?;
            let auto_start_target = options.auto_start;
            let hotkeys_before = inner.draft.hotkeys.clone();
            apply_options_fields(inner, options);
            apply_settings_dto(inner, settings);
            // Refresh the loaded snapshot eagerly (mirrors `SettingsSet`):
            // `save()` below refreshes again on success, but a failed save
            // must not leave it stale against the mutated draft.
            crate::config::refresh_loaded_settings(&inner.draft.settings);
            inner.push_history();
            // Persist before any native side-effect: if the disk write
            // fails the command errors (no false success), the draft stays
            // dirty for a retry, and neither the overlay nor the registry
            // moves to the unpersisted values.
            inner.save().map_err(ApiError::Internal)?;
            // Registry second. If this fails the settings are already
            // persisted and the error still surfaces; a retry converges
            // because `commit_autostart` compares against registry truth.
            commit_autostart(auto_start_target)?;
            ctx.notifier.sync_overlay_style(&inner.draft.settings);
            ctx.notifier.sync_drag_snap_options(&inner.draft.settings);
            ctx.notifier.sync_auto_snap(&inner.draft.settings);
            // F5: re-register only when the hotkey map actually changed
            // (SettingsApply carries no hotkeys today, so this is inert
            // until a caller can change them here).
            if inner.draft.hotkeys != hotkeys_before {
                ctx.notifier
                    .reregister_hotkeys(&crate::system::combined_bindings(&inner.draft));
            }
            inner.log("info", "Settings and application options updated");
            ok()
        }
        CommandPayload::HotkeysGet => {
            let rows: Vec<super::dto::HotkeyDto> = inner
                .draft
                .hotkeys
                .iter()
                .map(|(name, binding)| super::dto::HotkeyDto {
                    name: name.clone(),
                    binding: binding.clone(),
                })
                .collect();
            Ok(serde_json::to_value(rows).map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::HotkeysSet { hotkeys } => {
            // Validate ALL bindings before mutating state so a typo can never
            // leave an invalid binding in the draft (U-03, layer 1). Native
            // registration conflicts are still surfaced asynchronously via the
            // shared failure slot (layer 2).
            let invalid: Vec<String> = hotkeys
                .iter()
                .filter(|(_, binding)| validate_binding(binding).is_err())
                .map(|(name, binding)| format!("{} ({})", name, binding))
                .collect();
            if !invalid.is_empty() {
                return Err(bad_request(format!(
                    "invalid hotkey bindings: {}",
                    invalid.join(", ")
                )));
            }
            inner.draft.hotkeys = hotkeys.clone();
            inner.push_history();
            // Persist before re-registering live: if the disk write fails
            // the command errors and the previously registered bindings stay
            // live, so live state never diverges from what is on disk.
            // Only hotkey bindings are written — any other unsaved draft
            // edits must stay unsaved/dirty (same class as Task P1).
            inner
                .save_hotkey_bindings_only()
                .map_err(ApiError::Internal)?;
            // F5: register the combined global + profile-switch map.
            ctx.notifier
                .reregister_hotkeys(&crate::system::combined_bindings(&inner.draft));
            inner.log("info", "Hotkeys updated");
            ok()
        }
        // Capture-time registration suspend/resume (Task F11/D1): no
        // draft/config mutation, no history — only the live OS-level
        // registrations change, via the same native-thread path as
        // HotkeysSet. The Finished ack bumps the sequence and
        // republishes failures for both directions.
        CommandPayload::HotkeysSuspend => {
            ctx.notifier.reregister_hotkeys(&BTreeMap::new());
            ok()
        }
        CommandPayload::HotkeysResume => {
            // STRICT (F5): resume re-registers the combined global +
            // profile-switch map, never the global map alone — a capture
            // suspend must not silently drop profile hotkeys.
            ctx.notifier
                .reregister_hotkeys(&crate::system::combined_bindings(&inner.draft));
            ok()
        }
        CommandPayload::SetProfileHotkey { name, binding } => {
            // F5: one profile's switch hotkey. Unknown profile →
            // not_found; invalid grammar → bad_request (validated via
            // the same classifier registration uses); empty = clear.
            if !inner.draft.profiles.contains_key(&name) {
                return Err(not_found("profile"));
            }
            let binding = binding.trim().to_string();
            if !binding.is_empty() {
                let key = format!("profile_switch:{name}");
                match crate::system::classify_binding(&key, &binding) {
                    crate::system::BindingClass::Register(..) => {}
                    crate::system::BindingClass::Failure(entry) => {
                        return Err(bad_request(format!("invalid profile hotkey: {entry}")));
                    }
                }
            }
            if let Some(profile) = inner.draft.profiles.get_mut(&name) {
                profile.hotkey = binding.clone();
            }
            inner.push_history();
            // Persist before re-registering live, mirroring HotkeysSet:
            // a failed write errors and live bindings stay unchanged.
            // Only hotkey bindings are written — any other unsaved draft
            // edits must stay unsaved/dirty (same class as Task P1).
            inner
                .save_hotkey_bindings_only()
                .map_err(ApiError::Internal)?;
            ctx.notifier
                .reregister_hotkeys(&crate::system::combined_bindings(&inner.draft));
            if binding.is_empty() {
                inner.log("info", format!("Cleared hotkey for profile {name}"));
            } else {
                inner.log("info", format!("Set hotkey {binding} for profile {name}"));
            }
            ok()
        }
        CommandPayload::LogsGet { since } => {
            let rows = inner.logs_since(since);
            Ok(serde_json::to_value(rows).map_err(|e| ApiError::Internal(e.to_string()))?)
        }

        // --------------------------- native inputs -------------------------
        CommandPayload::Action(action) => handle_action(action, inner, ctx),
        // The native thread has already published the registration result
        // into the shared failure slot. Returning `ok()` lets the worker's
        // generic post-command logic emit the single post-registration
        // `state-changed` that refreshes clients (U-03). The sequence bump
        // is the marker that distinguishes this snapshot from the
        // pre-registration one emitted by `HotkeysSet` itself, so the GUI
        // can defer its "saved" feedback until the ack has landed.
        // This arm must never queue another native message, or the ack would
        // feed back into itself.
        CommandPayload::HotkeyRegistrationFinished => {
            inner.hotkey_registration_seq = inner.hotkey_registration_seq.wrapping_add(1);
            ok()
        }
        CommandPayload::MoveWindow {
            hwnd,
            zone_id,
            from_assist,
        } => {
            if !inner.layout_enabled {
                return Ok(inactive_result(inner));
            }
            // Use the same geometry the overlay displayed (Inner::drag_zones),
            // otherwise a Home select can make the drop snap to a different
            // profile's rectangles than the ones the user saw highlighted.
            // The native cached rectangle is NEVER used here: the worker
            // re-derives it from authoritative state at release time and only
            // the selected zone_id crosses the native → worker boundary.
            let zones = inner.drag_zones();
            if let Some(zone) = zones.iter().find(|z| z.id == zone_id) {
                let target_rect = zone.rect;
                // F4: remember the pre-snap rect (first-seen only) before
                // the move so a later unsnap can restore this size.
                inner.unsnap_cache.record(hwnd);
                crate::engine::move_window_with_retries(
                    windows::Win32::Foundation::HWND(hwnd as *mut _),
                    target_rect,
                    inner.draft.settings.dwm_snap_retries,
                );
                // Last-known-zone memory + snap assist at the success
                // point (zone found + move issued), under the SELECTED
                // profile whose geometry resolved the drop.
                let selected = inner.selected_profile.clone();
                inner.record_last_zone(&selected, hwnd, &[zone_id]);
                if !from_assist {
                    maybe_show_snap_assist(
                        inner,
                        &ctx.notifier,
                        &zones,
                        target_rect,
                        &[zone_id],
                        hwnd,
                    );
                }
            } else {
                tracing::warn!(zone_id, "drag release referenced an unknown zone");
            }
            ok()
        }
        CommandPayload::RestoreUnsnap { hwnd } => {
            // F4 drop-outside restore: setting on + cache entry + not
            // elevation-blocked → restore the cached size keeping the
            // current top-left and consume the entry. Every other case
            // is a no-op (entry retained).
            if inner.draft.settings.restore_unsnap_size && inner.unsnap_cache.contains(hwnd) {
                let h = windows::Win32::Foundation::HWND(hwnd as *mut _);
                if crate::engine::elevation_blocks(h) {
                    tracing::warn!(
                        hwnd,
                        "skipping unsnap restore for elevated window; cached size kept"
                    );
                    inner.log(
                        "warn",
                        format!("Skipped unsnap restore for elevated window {hwnd}"),
                    );
                } else if let Some(cached) = inner.unsnap_cache.peek(hwnd) {
                    // Peek first: only consume the entry after a successful
                    // restore, so a failed placement keeps it for a retry.
                    if crate::engine::restore_window_size_keep_top_left(h, cached) {
                        inner.unsnap_cache.remove(hwnd);
                        inner.log("info", format!("Restored unsnapped window {hwnd} size"));
                    } else {
                        inner.log(
                            "warn",
                            format!("Unsnapped window {hwnd} restore failed; cached size kept"),
                        );
                    }
                }
            }
            ok()
        }
        CommandPayload::UnsnapConsumed { hwnd } => {
            // Stale-entry drop (drag start found the window no longer
            // snapped): remove the worker cache entry so the next
            // successful command's mirror re-push cannot resurrect it.
            // Idempotent — an absent entry is still ok.
            inner.unsnap_cache.remove(hwnd);
            ok()
        }
        CommandPayload::MoveWindowUnion { hwnd, rect } => {
            if !inner.layout_enabled {
                return Ok(inactive_result(inner));
            }
            // F6: validate against the same authoritative geometry the
            // overlay displayed (selected profile via drag_zones).
            let target = crate::engine_core::Rect {
                x: rect.x,
                y: rect.y,
                w: rect.w,
                h: rect.h,
            };
            let zones = inner.drag_zones();
            if !union_rect_matches_zones(target, &zones) {
                tracing::warn!(
                    hwnd,
                    rect = ?target,
                    "span drop rejected: rect is not the bounding box of intersecting zones"
                );
                inner.log(
                    "warn",
                    "Span drop rejected: target does not match zone bounding box",
                );
                return ok();
            }
            inner.unsnap_cache.record(hwnd);
            crate::engine::move_window_with_retries(
                windows::Win32::Foundation::HWND(hwnd as *mut _),
                target,
                inner.draft.settings.dwm_snap_retries,
            );
            // Last-known-zone memory + snap assist at the success point
            // (union validated + move issued), under the SELECTED
            // profile with the extracted intersecting zone-id set.
            let intersecting = intersecting_zone_ids(target, &zones);
            let selected = inner.selected_profile.clone();
            inner.record_last_zone(&selected, hwnd, &intersecting);
            maybe_show_snap_assist(inner, &ctx.notifier, &zones, target, &intersecting, hwnd);
            ok()
        }
        CommandPayload::AutoSnapWindow { hwnd } => {
            // F7: snap a newly shown window into its assigned zone in the
            // APPLIED profile. Every failure path replies snapped=false so
            // the native side drops the hwnd from `attempted`.
            let snapped = auto_snap_window(inner, hwnd);
            ctx.notifier.auto_snap_result(hwnd, snapped);
            ok()
        }
    }
}

/// Handle an `Action` produced by `System::poll()` on the native thread.
fn handle_action(
    action: Action,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    match action {
        Action::Exit => {
            ctx.shutdown.trigger();
            ok()
        }
        // Tray editor actions never reach the worker (the native loop
        // forwards them to the GPUI side); keep the match exhaustive.
        Action::ShowSettings | Action::OpenEditor => ok(),
        Action::ToggleEnabled => {
            if inner.layout_enabled {
                // enabled → disabled: just flip + notify, no apply (D4).
                inner.layout_enabled = false;
                ctx.notifier.set_toggle_label(false);
                ctx.notifier.rebuild_menu(inner);
                // Snap assist must never survive a layout disable.
                ctx.notifier.hide_snap_assist();
                inner.log("info", "Layout disabled (runtime only)");
            } else {
                // disabled → enabled: same re-apply path as the UI Enable
                // command, so the tray and UI verbs behave identically (F6).
                enable_and_reapply(inner, ctx);
            }
            ok()
        }
        Action::ProfileApply(name) => {
            // Defense in depth: the native loop now sends the guarded
            // `ProfileApply` command, but any other caller of this legacy
            // action must not silently overwrite a dirty draft either (D2).
            guard_dirty(inner, false)?;
            if !inner.draft.profiles.contains_key(&name) {
                inner.log(
                    "error",
                    format!("apply profile {name} failed: profile not found"),
                );
                return Err(not_found("profile"));
            }
            inner.selected_profile = name.clone();
            if !inner.layout_enabled {
                ctx.notifier.rebuild_menu(inner);
                inner.record_apply_inactive();
                return Ok(inactive_result(inner));
            }
            let result = match apply_profile(inner, &name, false) {
                Ok(result) => result,
                Err(e) => {
                    inner.log("error", format!("apply profile {name} failed: {e}"));
                    return Err(e);
                }
            };
            // F5 HUD: show the profile name + mini zone preview after a
            // successful apply on this direct-Action path. (The native
            // loop routes tray clicks and profile hotkeys through the
            // guarded ProfileApply command and shows the HUD itself on
            // the Ok reply; GUI Apply never shows it.)
            let hud_zones: Vec<crate::ui_core::geometry::RectPct> = inner
                .draft
                .profiles
                .get(&name)
                .map(|p| {
                    p.zones
                        .iter()
                        .map(|z| crate::ui_core::geometry::RectPct {
                            x: z.x,
                            y: z.y,
                            w: z.w,
                            h: z.h,
                        })
                        .collect()
                })
                .unwrap_or_default();
            ctx.notifier.show_profile_hud(&name, hud_zones);
            // Feature A: flash the applied zones alongside the HUD on
            // this direct-Action path (GUI Apply never shows either).
            ctx.notifier.flash_zones();
            ctx.notifier.rebuild_menu(inner);
            Ok(serde_json::to_value(result).map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        Action::Reload => {
            inner.reload_from_disk();
            // A disk reload can change profiles, hotkeys and settings, so push
            // every full-state refresh the native side caches (§3.3 step 4).
            sync_native_after_draft_restore(inner, &ctx.notifier);
            inner.log("info", "Reloaded config from disk");
            ok()
        }
        Action::LaunchApp(i) => {
            if !inner.layout_enabled {
                return Ok(inactive_result(inner));
            }
            let mut cfg = inner.draft.clone();
            cfg.active_profile = inner.selected_profile.clone();
            if let Some(z) = cfg.active().zones.get(i).cloned() {
                let area = crate::engine::work_area();
                let rect = crate::engine_core::zone_pixels(&z, area);
                let execution = crate::engine::execute_zone_with_config(
                    &z,
                    rect,
                    &cfg,
                    true,
                    &mut inner.unsnap_cache,
                );
                // Last-known-zone memory on success, under the SELECTED
                // profile (the one whose zone geometry was used).
                if let crate::engine::ZoneExecution::Snapped { hwnd, .. } = &execution {
                    let snapped_hwnd = *hwnd;
                    let selected = inner.selected_profile.clone();
                    inner.record_last_zone(&selected, snapped_hwnd, &[z.id]);
                }
                if execution.is_success() {
                    inner.log("info", execution.message().to_string());
                } else {
                    tracing::warn!(message = execution.message(), "hotkey launch failed");
                    // Hotkey-initiated: the reply is dropped native-side, so
                    // the snapshot log (Console tab) is the user channel.
                    inner.log(
                        "error",
                        format!("hotkey launch failed: {}", execution.message()),
                    );
                }
            }
            ok()
        }
        Action::Retile => {
            if !inner.layout_enabled {
                return Ok(inactive_result(inner));
            }
            let mut cfg = inner.draft.clone();
            cfg.active_profile = inner.selected_profile.clone();
            crate::engine::retile(&cfg, &mut inner.unsnap_cache);
            ok()
        }
        Action::CycleNext => {
            if !inner.layout_enabled {
                return Ok(inactive_result(inner));
            }
            let mut cfg = inner.draft.clone();
            cfg.active_profile = inner.selected_profile.clone();
            let selected = inner.selected_profile.clone();
            if let Some((hwnd, zone_id)) =
                crate::engine::cycle_zone(&cfg, true, &mut inner.unsnap_cache)
            {
                inner.record_last_zone(&selected, hwnd, &[zone_id]);
            }
            ok()
        }
        Action::CyclePrev => {
            if !inner.layout_enabled {
                return Ok(inactive_result(inner));
            }
            let mut cfg = inner.draft.clone();
            cfg.active_profile = inner.selected_profile.clone();
            let selected = inner.selected_profile.clone();
            if let Some((hwnd, zone_id)) =
                crate::engine::cycle_zone(&cfg, false, &mut inner.unsnap_cache)
            {
                inner.record_last_zone(&selected, hwnd, &[zone_id]);
            }
            ok()
        }
        Action::CycleAxis(dx, dy) => {
            if !inner.layout_enabled {
                return Ok(inactive_result(inner));
            }
            let mut cfg = inner.draft.clone();
            cfg.active_profile = inner.selected_profile.clone();
            let selected = inner.selected_profile.clone();
            if let Some((hwnd, zone_id)) =
                crate::engine::cycle_zone_axis(&cfg, dx, dy, &mut inner.unsnap_cache)
            {
                inner.record_last_zone(&selected, hwnd, &[zone_id]);
            }
            ok()
        }
        Action::StartupAutoApply => {
            // F2: one-shot startup apply. Silent no-op unless the user
            // opted in AND the layout is enabled; a dirty draft at startup
            // (should not happen, but never error-noise on boot) logs info
            // and skips. Otherwise the exact GUI LaunchArrange path.
            if !inner.draft.settings.auto_launch_on_startup || !inner.layout_enabled {
                return ok();
            }
            if inner.is_dirty() {
                tracing::info!("startup auto-apply skipped: draft has unsaved changes");
                inner.log("info", "Startup auto-apply skipped: unsaved changes");
                return ok();
            }
            let name = inner.selected_profile.clone();
            let result = match apply_profile(inner, &name, true) {
                Ok(result) => result,
                Err(e) => {
                    inner.log("error", format!("startup auto-apply failed: {e}"));
                    return Err(e);
                }
            };
            ctx.notifier.rebuild_menu(inner);
            Ok(serde_json::to_value(result).map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        Action::CycleWindowInZone(delta) => {
            // F3: mirrors Retile — inactive (ok) while disabled.
            if !inner.layout_enabled {
                return Ok(inactive_result(inner));
            }
            let mut cfg = inner.draft.clone();
            cfg.active_profile = inner.selected_profile.clone();
            crate::engine::cycle_window_in_zone(&cfg, delta);
            ok()
        }
        Action::Maximize => {
            if inner.layout_enabled {
                crate::engine::maximize_active();
            }
            ok()
        }
        Action::Restore => {
            if inner.layout_enabled {
                let mut cfg = inner.draft.clone();
                cfg.active_profile = inner.selected_profile.clone();
                let outcome = crate::engine::restore_active(&cfg, &mut inner.unsnap_cache);
                if outcome == crate::engine::RestoreOutcome::UnsnapRestored {
                    inner.log("info", "Restored window to pre-snap size");
                } else if outcome == crate::engine::RestoreOutcome::UnsnapBlockedElevated {
                    inner.log("warn", "Skipped unsnap restore for elevated window");
                }
            }
            ok()
        }
    }
}

/* --------------------------------- tests --------------------------------- */

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::dto::{AppOptionsDto, SettingsDto};
    use crate::config::default_config;
    use crate::native_loop::{HwndSend, NativeMessage, NativeQueue, SharedEvent};
    use std::sync::Arc;

    /// Build a context whose side effects are inert (no real window posts).
    fn test_context<'a>(
        queue: &Arc<NativeQueue>,
        shutdown: &ShutdownHandle,
        cache: &'a mut Option<(Instant, Vec<AppEntry>)>,
    ) -> CommandContext<'a> {
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        CommandContext {
            notifier: Arc::new(notifier),
            shutdown: shutdown.clone(),
            running_cache: cache,
            hotkey_failures: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    /// Unique temp config path for a test `Inner`, so commands that persist
    /// (`SettingsApply`/`HotkeysSet`) never touch the real config file and
    /// parallel tests never share a path. The parent (`temp_dir`) exists; the
    /// file itself is created by the save under test.
    fn temp_save_path() -> std::path::PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!("zoneflow_cmd_{}_{}.json", std::process::id(), n))
    }

    /// A save path whose parent directory does not exist: every write fails.
    fn failing_save_path() -> std::path::PathBuf {
        std::env::temp_dir()
            .join(format!("zoneflow_cmd_missing_{}", std::process::id()))
            .join("ScreenLayout.json")
    }

    #[allow(clippy::type_complexity)]
    fn setup() -> (
        Inner,
        Arc<NativeQueue>,
        ShutdownHandle,
        Option<(Instant, Vec<AppEntry>)>,
    ) {
        let mut inner = Inner::new(default_config());
        inner.save_path = Some(temp_save_path());
        let queue = Arc::new(NativeQueue::new());
        let event = SharedEvent::new_test();
        let hwnd = Arc::new(std::sync::OnceLock::<HwndSend>::new());
        let shutdown = ShutdownHandle::new(
            queue.clone(),
            event,
            hwnd,
            tokio::sync::watch::Sender::new(false),
        );
        (inner, queue, shutdown, None)
    }

    /// Every variant is listed exactly once so this test is exhaustive: if a
    /// new `CommandPayload` variant is added, the exhaustive match in
    /// `emits_state_change` fails to compile until it is classified here too.
    #[test]
    fn emits_state_change_classifies_every_variant() {
        let read_only: Vec<CommandPayload> = vec![
            CommandPayload::StateGet,
            CommandPayload::StatusGet,
            CommandPayload::ProfilesList,
            CommandPayload::ZonesList,
            CommandPayload::AppsList {
                source: "installed".into(),
            },
            CommandPayload::Preview,
            CommandPayload::SettingsGet,
            CommandPayload::HotkeysGet,
            CommandPayload::RestoreUnsnap { hwnd: 1 },
            CommandPayload::UnsnapConsumed { hwnd: 1 },
            CommandPayload::AutoSnapWindow { hwnd: 1 },
            CommandPayload::LogsGet { since: 0 },
        ];
        let mutating: Vec<CommandPayload> = vec![
            CommandPayload::Shutdown,
            CommandPayload::ProfileCreate {
                name: "X".into(),
                discard_dirty: false,
            },
            CommandPayload::ProfileRename {
                name: "X".into(),
                new_name: "Y".into(),
            },
            CommandPayload::ProfileDelete { name: "X".into() },
            CommandPayload::ProfileDuplicate {
                name: "X".into(),
                new_name: "Y".into(),
            },
            CommandPayload::ProfileLoad {
                name: "X".into(),
                discard_dirty: false,
            },
            CommandPayload::ProfileSelect {
                name: "X".into(),
                discard_dirty: false,
            },
            CommandPayload::ProfileApply {
                name: "X".into(),
                discard_dirty: false,
            },
            CommandPayload::ZoneCreate {
                zone: ZoneDto::default(),
            },
            CommandPayload::ZoneUpdate {
                id: 1,
                zone: ZoneDto::default(),
            },
            CommandPayload::ZonesBatchUpdate { updates: vec![] },
            CommandPayload::ZoneDelete { id: 1 },
            CommandPayload::ZoneClear,
            CommandPayload::ZoneSplit {
                id: 1,
                spec: SplitDto {
                    axis: "x".into(),
                    ratio: 0.5,
                },
            },
            CommandPayload::ZoneMerge {
                spec: MergeDto {
                    source_id: 1,
                    target_id: 2,
                },
            },
            CommandPayload::ZoneAssign {
                id: 1,
                spec: AssignDto {
                    label: "L".into(),
                    exe: "e.exe".into(),
                    path: String::new(),
                    launcher_path: String::new(),
                    launcher_show_console: true,
                },
            },
            CommandPayload::ZoneUnassign { id: 1 },
            CommandPayload::Undo,
            CommandPayload::Redo,
            CommandPayload::Save,
            CommandPayload::Apply {
                discard_dirty: false,
            },
            CommandPayload::LaunchArrange {
                discard_dirty: false,
            },
            CommandPayload::Revert,
            CommandPayload::Disable,
            CommandPayload::Enable,
            CommandPayload::SettingsSet {
                settings: SettingsDto::default(),
            },
            CommandPayload::AppOptionsSet {
                options: AppOptionsDto::default(),
            },
            CommandPayload::SettingsApply {
                settings: SettingsDto::default(),
                options: AppOptionsDto::default(),
            },
            CommandPayload::HotkeysSet {
                hotkeys: BTreeMap::new(),
            },
            CommandPayload::Action(crate::system::Action::Retile),
            CommandPayload::MoveWindow {
                hwnd: 1,
                zone_id: 1,
                from_assist: false,
            },
            CommandPayload::MoveWindowUnion {
                hwnd: 1,
                rect: RectDto {
                    x: 0,
                    y: 0,
                    w: 100,
                    h: 100,
                },
            },
            CommandPayload::SetProfileHotkey {
                name: "X".into(),
                binding: "Ctrl+Alt+F9".into(),
            },
            CommandPayload::HotkeyRegistrationFinished,
        ];

        for payload in &read_only {
            assert!(
                !payload.emits_state_change(),
                "read-only command must not emit state-changed: {payload:?}"
            );
        }
        for payload in &mutating {
            assert!(
                payload.emits_state_change(),
                "mutation must emit state-changed: {payload:?}"
            );
        }
        // 12 read-only + 34 mutations = all 46 variants listed here. Guards
        // against a new variant being added to the match but forgotten in
        // this test.
        assert_eq!(read_only.len() + mutating.len(), 46);
    }

    /// The native completion ack must be classified as emitting so the worker
    /// broadcasts the post-registration `state-changed` (U-03).
    #[test]
    fn hotkey_registration_finished_emits_state_change() {
        assert!(CommandPayload::HotkeyRegistrationFinished.emits_state_change());
    }

    #[test]
    fn d2_dirty_guard_blocks_without_discard_and_leaves_state_unchanged() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.draft.gap = 99; // make dirty
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let err = handle(
            CommandPayload::Apply {
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap_err();
        assert!(matches!(err, ApiError::DirtyState));
        assert!(inner.is_dirty());
        assert_eq!(inner.draft.gap, 99);
    }

    /// Task 4.2 (#41): Apply with `discard_dirty=true` (the toolbar
    /// Discard-&-apply retry) reverts the draft worker-side, then applies
    /// the last saved state and records the outcome like any apply.
    #[test]
    fn apply_with_discard_dirty_reverts_then_applies() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.draft.gap = 99; // make dirty
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let value = handle(
            CommandPayload::Apply {
                discard_dirty: true,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.gap, 8, "discard must revert the dirty edit");
        assert!(!inner.is_dirty());
        let result = apply_result(value);
        assert_eq!(result.profile, inner.selected_profile);
        assert!(
            inner.last_apply.is_some(),
            "discard-retry apply must record last_apply (Task 4.1)"
        );
        // The DirtyState Display text is what the GUI toast shows.
        assert_eq!(
            ApiError::DirtyState.to_string(),
            "unsaved changes — save or discard first"
        );
    }

    #[test]
    fn d2_discard_reverts_then_executes() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.draft.gap = 99;
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ProfileLoad {
                name: "Coding".into(),
                discard_dirty: true,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        // The dirty gap edit was discarded; loading the profile then makes the
        // draft dirty again by design (active_profile changed).
        assert_eq!(inner.draft.gap, 8);
        assert_eq!(inner.draft.active_profile, "Coding");
    }

    #[test]
    fn d2_all_three_profile_ops_are_guarded() {
        for payload in [
            CommandPayload::ProfileLoad {
                name: "Coding".into(),
                discard_dirty: false,
            },
            CommandPayload::ProfileSelect {
                name: "Coding".into(),
                discard_dirty: false,
            },
            CommandPayload::ProfileApply {
                name: "Coding".into(),
                discard_dirty: false,
            },
            CommandPayload::Apply {
                discard_dirty: false,
            },
            CommandPayload::LaunchArrange {
                discard_dirty: false,
            },
        ] {
            let (mut inner, queue, shutdown, mut cache) = setup();
            inner.draft.gap = 42;
            let mut ctx = test_context(&queue, &shutdown, &mut cache);
            let err = handle(payload, &mut inner, &mut ctx).unwrap_err();
            assert!(
                matches!(err, ApiError::DirtyState),
                "payload was not guarded"
            );
        }
    }

    #[test]
    fn profile_create_switches_active_and_selected_to_empty_profile() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        // Seed a zone in the current active profile so we can prove the new
        // profile starts with a genuinely blank canvas.
        inner
            .draft
            .active_mut()
            .zones
            .push(Zone::new(1, "Old", "old.exe", 0.0, 0.0, 100.0, 100.0));
        // Keep the draft clean so the create guard passes; the seeded zone
        // remains in the old profile while the new one starts empty.
        inner.last_saved_json = serde_json::to_string(&inner.draft).unwrap();
        handle(
            CommandPayload::ProfileCreate {
                name: "Gaming".into(),
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.active_profile, "Gaming");
        assert_eq!(inner.selected_profile, "Gaming");
        assert_eq!(inner.selected_zone, -1);
        // D6: creating a profile never changes the Applied dimension.
        assert_eq!(inner.applied_profile, "Website");
        assert!(
            inner.draft.profiles.get("Gaming").unwrap().zones.is_empty(),
            "a new profile must have zero zones"
        );
        assert!(inner.draft.active().zones.is_empty());
        let snap = inner.state_snapshot(
            RectDto {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            &HotkeyFailures::default(),
            false,
        );
        assert!(snap.zones.is_empty());
        assert_eq!(snap.selected, "Gaming");
    }

    #[test]
    fn profile_create_dirty_without_discard_returns_409_unchanged() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.draft.gap = 99; // make dirty
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let err = handle(
            CommandPayload::ProfileCreate {
                name: "Gaming".into(),
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap_err();
        assert!(matches!(err, ApiError::DirtyState));
        assert!(!inner.draft.profiles.contains_key("Gaming"));
        assert_eq!(inner.draft.active_profile, "Website");
        assert_eq!(inner.selected_profile, "Website");
        assert_eq!(inner.draft.gap, 99);
        assert!(inner.is_dirty());
    }

    #[test]
    fn profile_create_dirty_with_discard_reverts_then_switches() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.draft.gap = 99; // make dirty
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ProfileCreate {
                name: "Gaming".into(),
                discard_dirty: true,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.gap, 8, "the dirty edit was discarded first");
        assert_eq!(inner.draft.active_profile, "Gaming");
        assert_eq!(inner.selected_profile, "Gaming");
        assert_eq!(inner.applied_profile, "Website");
        assert!(inner.draft.active().zones.is_empty());
    }

    #[test]
    fn d4_disable_guards_apply_and_launch() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.layout_enabled = false;
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let v = handle(
            CommandPayload::Apply {
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(v["inactive"], true);
        assert_eq!(v["reason"], "layout_disabled");
        let v = handle(
            CommandPayload::LaunchArrange {
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(v["inactive"], true);
    }

    /// F2: StartupAutoApply is a silent no-op when the opt-in is off, when
    /// the layout is disabled, or when the draft is dirty at startup; with
    /// the opt-in on + enabled + clean it takes the LaunchArrange path.
    #[test]
    fn startup_auto_apply_gating() {
        // Opt-in off (default): no-op ok, nothing applied.
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let v = handle(
            CommandPayload::Action(Action::StartupAutoApply),
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(v["ok"], true);
        assert!(inner.last_apply.is_none(), "opt-in off must not apply");

        // Opt-in on but layout disabled: no-op ok (not inactive_result).
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.draft.settings.auto_launch_on_startup = true;
        inner.layout_enabled = false;
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let v = handle(
            CommandPayload::Action(Action::StartupAutoApply),
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(v["ok"], true);
        assert!(
            v.get("inactive").is_none(),
            "disabled startup apply is a plain no-op"
        );
        assert!(inner.last_apply.is_none());

        // Opt-in on + enabled but dirty draft: info log + no-op, draft kept.
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.draft.settings.auto_launch_on_startup = true;
        inner.draft.gap = 99; // dirty
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let v = handle(
            CommandPayload::Action(Action::StartupAutoApply),
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(v["ok"], true);
        assert!(inner.last_apply.is_none(), "dirty startup must not apply");
        assert_eq!(inner.draft.gap, 99, "dirty draft must be left untouched");
        assert!(inner.is_dirty());

        // Opt-in on + enabled + clean: LaunchArrange path records an apply.
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.draft.settings.auto_launch_on_startup = true;
        // Refresh the saved baseline so the opt-in itself is not "dirty".
        inner.last_saved_json = serde_json::to_string(&inner.draft).unwrap();
        assert!(!inner.is_dirty());
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let v = handle(
            CommandPayload::Action(Action::StartupAutoApply),
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        let result: ApplyResultDto = serde_json::from_value(v).unwrap();
        assert_eq!(result.intent, ApplyIntent::LaunchArrange);
        assert!(
            inner.last_apply.is_some(),
            "startup apply must record last_apply"
        );
        assert_eq!(inner.applied_profile, inner.selected_profile);
    }

    /// F3: CycleWindowInZone mirrors Retile — inactive ok() while disabled.
    #[test]
    fn cycle_window_in_zone_disabled_is_inactive_noop() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.layout_enabled = false;
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        for delta in [1, -1] {
            let v = handle(
                CommandPayload::Action(Action::CycleWindowInZone(delta)),
                &mut inner,
                &mut ctx,
            )
            .unwrap();
            assert_eq!(v["inactive"], true);
            assert_eq!(v["reason"], "layout_disabled");
        }
    }

    #[test]
    fn d6_select_only_does_not_change_applied_or_draft() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ProfileSelect {
                name: "Trading".into(),
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.selected_profile, "Trading");
        assert_eq!(inner.applied_profile, "Website");
        assert_eq!(inner.draft.active_profile, "Website");
        assert!(!inner.is_dirty());
    }

    #[test]
    fn d6_load_changes_draft_but_not_applied() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ProfileLoad {
                name: "Coding".into(),
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.active_profile, "Coding");
        assert_eq!(inner.applied_profile, "Website");
        assert!(inner.is_dirty());
    }

    #[test]
    fn d3_assignment_preserves_geometry_and_resets_rules() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        {
            let z = &mut inner.draft.active_mut().zones;
            let mut zone = Zone::new(1, "Old", "old.exe", 10.0, 20.0, 30.0, 40.0);
            zone.launch_mode = crate::config::LaunchMode::Attach;
            zone.url = "https://old".into();
            zone.macro_enabled = true;
            zone.macro_text = "^t".into();
            zone.notes = "keep?".into();
            zone.key_delay = 999;
            z.push(zone);
        }
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ZoneAssign {
                id: 1,
                spec: AssignDto {
                    label: "New".into(),
                    exe: "new.exe".into(),
                    path: String::new(),
                    launcher_path: String::new(),
                    launcher_show_console: true,
                },
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        let z = &inner.draft.active().zones[0];
        assert_eq!(z.id, 1);
        assert_eq!((z.x, z.y, z.w, z.h), (10.0, 20.0, 30.0, 40.0));
        assert_eq!(z.exe, "new.exe");
        assert_eq!(z.launch_mode, crate::config::LaunchMode::Launch);
        assert!(z.url.is_empty());
        assert!(!z.macro_enabled);
        assert!(z.macro_text.is_empty());
        assert!(z.notes.is_empty());
        assert_eq!(z.key_delay, crate::config::Zone::default().key_delay);
    }

    #[test]
    fn zone_assign_stores_launcher_fields() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner
            .draft
            .active_mut()
            .zones
            .push(Zone::new(1, "Old", "old.exe", 0.0, 0.0, 50.0, 100.0));
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ZoneAssign {
                id: 1,
                spec: AssignDto {
                    label: "Script app".into(),
                    exe: "app.exe".into(),
                    path: r"C:\App\app.exe".into(),
                    launcher_path: r"C:\Scripts\run.bat".into(),
                    launcher_show_console: false,
                },
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        let z = &inner.draft.active().zones[0];
        assert_eq!(z.launcher_path, r"C:\Scripts\run.bat");
        assert!(!z.launcher_show_console);
        // The EXE override is stored for window identification only.
        assert_eq!(z.path, r"C:\App\app.exe");
    }

    #[test]
    fn zone_unassign_clears_all_automation_fields_including_launcher() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner
            .draft
            .active_mut()
            .zones
            .push(Zone::new(1, "Old", "old.exe", 0.0, 0.0, 50.0, 100.0));
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        // Assign a script launcher plus non-default rules first.
        handle(
            CommandPayload::ZoneAssign {
                id: 1,
                spec: AssignDto {
                    label: "Script app".into(),
                    exe: "app.exe".into(),
                    path: r"C:\App\app.exe".into(),
                    launcher_path: r"C:\Scripts\run.bat".into(),
                    launcher_show_console: false,
                },
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        {
            let z = &mut inner.draft.active_mut().zones[0];
            assert!(matches!(
                crate::engine_core::launch_spec(z),
                crate::engine_core::LaunchSpec::Script(_)
            ));
            z.launch_mode = crate::config::LaunchMode::Attach;
            z.tab_behavior = crate::config::TabBehavior::Ignore;
            z.key_delay = 999;
            z.url = "https://old".into();
            z.title_match = "Old title".into();
            z.macro_enabled = true;
            z.trigger_title = "Trigger".into();
            z.macro_text = "^t".into();
            z.notes = "note".into();
        }
        handle(CommandPayload::ZoneUnassign { id: 1 }, &mut inner, &mut ctx).unwrap();
        let z = &inner.draft.active().zones[0];
        let defaults = crate::config::Zone::default();
        assert_eq!(z.label, "");
        assert_eq!(z.exe, "");
        assert_eq!(z.path, "");
        assert_eq!(z.launcher_path, defaults.launcher_path);
        assert_eq!(z.launcher_show_console, defaults.launcher_show_console);
        assert_eq!(z.launch_mode, defaults.launch_mode);
        assert_eq!(z.url, "");
        assert_eq!(z.title_match, "");
        assert_eq!(z.tab_behavior, defaults.tab_behavior);
        assert!(!z.macro_enabled);
        assert_eq!(z.trigger_title, "");
        assert_eq!(z.macro_text, "");
        assert_eq!(z.notes, "");
        assert_eq!(z.key_delay, defaults.key_delay);
        // Geometry and identity are untouched (D3).
        assert_eq!((z.id, z.x, z.y, z.w, z.h), (1, 0.0, 0.0, 50.0, 100.0));
        // The decisive regression: no leftover script can execute on Apply.
        assert!(!matches!(
            crate::engine_core::launch_spec(z),
            crate::engine_core::LaunchSpec::Script(_)
        ));
    }

    #[test]
    fn d5_preview_never_executes() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner
            .draft
            .active_mut()
            .zones
            .push(Zone::new(1, "A", "a.exe", 0.0, 0.0, 50.0, 100.0));
        inner
            .draft
            .active_mut()
            .zones
            .push(Zone::new(2, "B", "b.exe", 50.0, 0.0, 50.0, 100.0));
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let v = handle(CommandPayload::Preview, &mut inner, &mut ctx).unwrap();
        let dto: PreviewDto = serde_json::from_value(v).unwrap();
        assert!(!dto.executed);
        assert_eq!(dto.steps.len(), 2);
        // Task F9: structured placements mirror the steps.
        assert_eq!(dto.placements.len(), 2);
        assert_eq!(dto.placements[0].label, "A");
        assert_eq!(
            (
                dto.placements[0].x,
                dto.placements[0].y,
                dto.placements[0].w,
                dto.placements[0].h
            ),
            (0.0, 0.0, 50.0, 100.0)
        );
        assert_eq!(dto.placements[1].label, "B");
        assert_eq!(
            (
                dto.placements[1].x,
                dto.placements[1].y,
                dto.placements[1].w,
                dto.placements[1].h
            ),
            (50.0, 0.0, 50.0, 100.0)
        );
        assert_eq!(dto.placements[0].text, dto.steps[0]);
        assert_eq!(dto.placements[1].text, dto.steps[1]);
    }

    #[test]
    fn d5_preview_names_the_launcher_not_the_exe() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut zone = Zone::new(1, "A", "a.exe", 0.0, 0.0, 50.0, 100.0);
        zone.launcher_path = r"C:\Scripts\run.bat".into();
        inner.draft.active_mut().zones.push(zone);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let v = handle(CommandPayload::Preview, &mut inner, &mut ctx).unwrap();
        let dto: PreviewDto = serde_json::from_value(v).unwrap();
        assert!(!dto.executed);
        assert_eq!(dto.steps.len(), 1);
        assert!(dto.steps[0].contains(r"C:\Scripts\run.bat"));
        assert!(
            !dto.steps[0].contains("launch/attach a.exe"),
            "preview must not claim the EXE will be launched"
        );
    }

    #[test]
    fn custom_app_add_merge_remove_and_persist() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let dir = std::env::temp_dir().join(format!("zoneflow-custom-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe_path = dir.join("PortableWhere.exe");
        std::fs::write(&exe_path, b"").unwrap();
        let exe_str = exe_path.to_string_lossy().to_string();

        // Invalid extension rejected.
        let txt_path = dir.join("notes.txt");
        std::fs::write(&txt_path, b"").unwrap();
        let err = handle(
            CommandPayload::CustomAppAdd {
                name: "Notes".into(),
                path: txt_path.to_string_lossy().to_string(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap_err();
        assert!(err.to_string().contains(".exe"), "got {err}");
        // Missing file rejected.
        assert!(handle(
            CommandPayload::CustomAppAdd {
                name: "Nope".into(),
                path: dir.join("nope.exe").to_string_lossy().to_string(),
            },
            &mut inner,
            &mut ctx,
        )
        .is_err());

        // Add with blank name → file-stem fallback.
        handle(
            CommandPayload::CustomAppAdd {
                name: String::new(),
                path: exe_str.clone(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.custom_apps.len(), 1);
        assert_eq!(inner.draft.custom_apps[0].name, "PortableWhere");

        // Duplicate (case/slash variant) rejected.
        let dup = exe_str.replace('\\', "/").to_uppercase();
        assert!(handle(
            CommandPayload::CustomAppAdd {
                name: "Dup".into(),
                path: dup,
            },
            &mut inner,
            &mut ctx,
        )
        .is_err());

        // Merged into the installed AppsList with the custom: id.
        let v = handle(
            CommandPayload::AppsList {
                source: "installed".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        let dtos: Vec<crate::api::dto::AppEntryDto> = serde_json::from_value(v).unwrap();
        let entry = dtos
            .iter()
            .find(|d| d.id == format!("custom:{exe_str}"))
            .expect("custom entry merged into installed list");
        assert_eq!(entry.label, "PortableWhere");
        assert_eq!(entry.exe, "PortableWhere.exe");
        assert_eq!(entry.path, exe_str);

        // Persisted to the save-path config on disk.
        let saved = std::fs::read_to_string(inner.save_path.clone().unwrap()).unwrap();
        assert!(
            saved.contains("PortableWhere"),
            "config must persist custom app"
        );

        // Remove → gone from draft, list, and a second remove errors.
        handle(
            CommandPayload::CustomAppRemove {
                path: exe_str.clone(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(inner.draft.custom_apps.is_empty());
        let v = handle(
            CommandPayload::AppsList {
                source: "installed".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        let dtos: Vec<crate::api::dto::AppEntryDto> = serde_json::from_value(v).unwrap();
        assert!(dtos.iter().all(|d| !d.id.starts_with("custom:")));
        assert!(handle(
            CommandPayload::CustomAppRemove {
                path: exe_str.clone(),
            },
            &mut inner,
            &mut ctx,
        )
        .is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_app_add_with_unsaved_gap_does_not_persist_gap() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let dir =
            std::env::temp_dir().join(format!("zoneflow-custom-add-dirty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe_path = dir.join("DirtyAdd.exe");
        std::fs::write(&exe_path, b"").unwrap();
        let exe_str = exe_path.to_string_lossy().to_string();
        let save_path = inner.save_path.clone().unwrap();

        // Unsaved edit: gap 8 (saved) -> 15 (draft only).
        inner.draft.gap = 15;
        assert!(inner.is_dirty());

        handle(
            CommandPayload::CustomAppAdd {
                name: "DirtyAdd".into(),
                path: exe_str.clone(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();

        assert_eq!(inner.draft.gap, 15, "draft keeps the edited gap");
        assert_eq!(inner.draft.custom_apps.len(), 1);
        assert!(
            inner.is_dirty(),
            "draft must remain dirty after a custom-app add"
        );
        let written: crate::config::AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&save_path).unwrap()).unwrap();
        assert_eq!(written.gap, 8, "on-disk config must keep the OLD gap");
        assert_eq!(written.custom_apps.len(), 1);
        assert_eq!(written.custom_apps[0].name, "DirtyAdd");
        assert_eq!(written.custom_apps[0].path, exe_str);
        let baseline: crate::config::AppConfig =
            serde_json::from_str(&inner.last_saved_json).unwrap();
        assert_eq!(
            baseline.gap, 8,
            "baseline reflects only the custom_apps change"
        );
        assert_eq!(baseline.custom_apps.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&save_path);
    }

    #[test]
    fn custom_app_remove_with_unsaved_gap_does_not_persist_gap() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let dir = std::env::temp_dir().join(format!(
            "zoneflow-custom-remove-dirty-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let exe_path = dir.join("DirtyRemove.exe");
        std::fs::write(&exe_path, b"").unwrap();
        let exe_str = exe_path.to_string_lossy().to_string();
        let save_path = inner.save_path.clone().unwrap();

        // Add on a clean draft so disk + baseline both contain the entry.
        handle(
            CommandPayload::CustomAppAdd {
                name: "DirtyRemove".into(),
                path: exe_str.clone(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(!inner.is_dirty());

        // Unsaved edit, then remove the custom app.
        inner.draft.gap = 15;
        inner.bump_draft_rev();
        assert!(inner.is_dirty());
        handle(
            CommandPayload::CustomAppRemove {
                path: exe_str.clone(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();

        assert_eq!(inner.draft.gap, 15, "draft keeps the edited gap");
        assert!(inner.draft.custom_apps.is_empty());
        assert!(
            inner.is_dirty(),
            "draft must remain dirty after a custom-app remove"
        );
        let written: crate::config::AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&save_path).unwrap()).unwrap();
        assert_eq!(written.gap, 8, "on-disk config must keep the OLD gap");
        assert!(
            written.custom_apps.is_empty(),
            "on-disk config must reflect the removal"
        );
        let baseline: crate::config::AppConfig =
            serde_json::from_str(&inner.last_saved_json).unwrap();
        assert_eq!(
            baseline.gap, 8,
            "baseline reflects only the custom_apps change"
        );
        assert!(baseline.custom_apps.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&save_path);
    }

    #[test]
    fn custom_app_add_remove_on_clean_draft_stays_clean() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let dir =
            std::env::temp_dir().join(format!("zoneflow-custom-clean-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe_path = dir.join("CleanApp.exe");
        std::fs::write(&exe_path, b"").unwrap();
        let exe_str = exe_path.to_string_lossy().to_string();
        let save_path = inner.save_path.clone().unwrap();
        assert!(!inner.is_dirty());

        handle(
            CommandPayload::CustomAppAdd {
                name: "CleanApp".into(),
                path: exe_str.clone(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(!inner.is_dirty(), "add on a clean draft stays clean");

        handle(
            CommandPayload::CustomAppRemove {
                path: exe_str.clone(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(!inner.is_dirty(), "remove on a clean draft stays clean");
        let written: crate::config::AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&save_path).unwrap()).unwrap();
        assert!(written.custom_apps.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&save_path);
    }

    #[test]
    fn custom_app_add_save_failure_rolls_back() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.save_path = Some(failing_save_path());
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let dir =
            std::env::temp_dir().join(format!("zoneflow-custom-add-fail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe_path = dir.join("FailAdd.exe");
        std::fs::write(&exe_path, b"").unwrap();
        let exe_str = exe_path.to_string_lossy().to_string();

        inner.draft.gap = 15;
        let baseline_before = inner.last_saved_json.clone();
        let err = handle(
            CommandPayload::CustomAppAdd {
                name: "FailAdd".into(),
                path: exe_str.clone(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap_err();
        assert!(
            matches!(err, ApiError::Internal(_)),
            "expected Internal, got {err:?}"
        );
        assert!(
            inner.draft.custom_apps.is_empty(),
            "failed add must roll the in-memory list back"
        );
        assert_eq!(inner.draft.gap, 15, "other draft edits are retained");
        assert_eq!(
            inner.last_saved_json, baseline_before,
            "baseline must not change on failure"
        );
        assert!(inner.is_dirty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_app_remove_save_failure_rolls_back() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let dir = std::env::temp_dir().join(format!(
            "zoneflow-custom-remove-fail-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let exe_path = dir.join("FailRemove.exe");
        std::fs::write(&exe_path, b"").unwrap();
        let exe_str = exe_path.to_string_lossy().to_string();

        handle(
            CommandPayload::CustomAppAdd {
                name: "FailRemove".into(),
                path: exe_str.clone(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.custom_apps.len(), 1);

        inner.draft.gap = 15;
        let baseline_before = inner.last_saved_json.clone();
        inner.save_path = Some(failing_save_path());
        let err = handle(
            CommandPayload::CustomAppRemove {
                path: exe_str.clone(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap_err();
        assert!(
            matches!(err, ApiError::Internal(_)),
            "expected Internal, got {err:?}"
        );
        assert_eq!(
            inner.draft.custom_apps.len(),
            1,
            "failed remove must roll the in-memory list back"
        );
        assert_eq!(inner.draft.custom_apps[0].path, exe_str);
        assert_eq!(inner.draft.gap, 15);
        assert_eq!(
            inner.last_saved_json, baseline_before,
            "baseline must not change on failure"
        );
        assert!(inner.is_dirty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_redo_revert_resync_native_state_like_reload() {
        // N2: Undo/Redo/Revert restore a whole draft, so they must push
        // the same full-state native syncs as Reload (menu, toggle
        // label, combined hotkeys, overlay style, drag-snap options,
        // auto-snap) — not just refresh the loaded-settings snapshot.
        fn assert_full_sync(queue: &Arc<NativeQueue>, what: &str) {
            let drained = queue.drain();
            let has = |pred: &dyn Fn(&NativeMessage) -> bool| drained.iter().any(pred);
            assert!(
                has(&|m| matches!(m, NativeMessage::RebuildMenu { .. })),
                "{what} must rebuild the menu: {drained:?}"
            );
            assert!(
                has(&|m| matches!(m, NativeMessage::SetToggleLabel { .. })),
                "{what} must set the toggle label: {drained:?}"
            );
            assert!(
                has(&|m| matches!(m, NativeMessage::ReregisterHotkeys { .. })),
                "{what} must re-register combined bindings: {drained:?}"
            );
            assert!(
                has(&|m| matches!(m, NativeMessage::SetOverlayStyle { .. })),
                "{what} must sync overlay style: {drained:?}"
            );
            assert!(
                has(&|m| matches!(m, NativeMessage::SetDragSnapOptions { .. })),
                "{what} must sync drag-snap options: {drained:?}"
            );
            assert!(
                has(&|m| matches!(m, NativeMessage::SetAutoSnap { .. })),
                "{what} must sync auto-snap: {drained:?}"
            );
        }

        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        inner.draft.gap = 10;
        inner.push_history();
        inner.draft.gap = 20;
        inner.push_history();
        queue.drain();

        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        assert_eq!(inner.draft.gap, 10);
        assert_full_sync(&queue, "Undo");

        handle(CommandPayload::Redo, &mut inner, &mut ctx).unwrap();
        assert_eq!(inner.draft.gap, 20);
        assert_full_sync(&queue, "Redo");

        // Revert: dirty edit discarded back to the saved baseline (gap 8).
        handle(CommandPayload::Revert, &mut inner, &mut ctx).unwrap();
        assert_eq!(inner.draft.gap, 8);
        assert_full_sync(&queue, "Revert");
    }

    #[test]
    fn zone_crud_split_merge_and_last_zone_deletion() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ZoneCreate {
                zone: ZoneDto::from(&Zone::new(0, "A", "a.exe", 0.0, 0.0, 100.0, 100.0)),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.active().zones.len(), 1);

        // Deleting the last zone is allowed and leaves the profile empty.
        handle(CommandPayload::ZoneDelete { id: 1 }, &mut inner, &mut ctx).unwrap();
        assert!(
            inner.draft.active().zones.is_empty(),
            "deleting the last zone must empty the profile"
        );

        // An empty profile still serializes and applies safely.
        let json = serde_json::to_string(&inner.draft).unwrap();
        let back: crate::config::AppConfig = serde_json::from_str(&json).unwrap();
        assert!(
            back.active().zones.is_empty(),
            "empty profile must round-trip"
        );
        let applied = handle(
            CommandPayload::Apply {
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        let result: ApplyResultDto = serde_json::from_value(applied).unwrap();
        assert_eq!(result.message, "no zones in profile");
        assert_eq!(result.succeeded, 0);
        assert_eq!(result.failed, 0);

        // Creating a zone afterward works and reuses id 1 for an empty profile.
        handle(
            CommandPayload::ZoneCreate {
                zone: ZoneDto::from(&Zone::new(0, "B", "b.exe", 0.0, 0.0, 100.0, 100.0)),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.active().zones.len(), 1);
        assert_eq!(inner.draft.active().zones[0].id, 1);

        // Undo restores the deleted zone; Redo removes it again.
        // History: [empty, zone A, empty(after delete), zone B].
        // Undo from zone B -> empty(after delete); Undo again -> zone A.
        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        assert!(inner.draft.active().zones.is_empty());
        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        assert_eq!(
            inner.draft.active().zones.len(),
            1,
            "undo must restore the deleted zone"
        );
        assert_eq!(inner.draft.active().zones[0].label, "A");
        handle(CommandPayload::Redo, &mut inner, &mut ctx).unwrap();
        assert!(
            inner.draft.active().zones.is_empty(),
            "redo must remove the restored zone again"
        );

        // Split then merge still work on a freshly created zone.
        handle(
            CommandPayload::ZoneCreate {
                zone: ZoneDto::from(&Zone::new(0, "C", "c.exe", 0.0, 0.0, 100.0, 100.0)),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        handle(
            CommandPayload::ZoneSplit {
                id: 1,
                spec: SplitDto {
                    axis: "x".into(),
                    ratio: 0.5,
                },
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.active().zones.len(), 2);
        handle(
            CommandPayload::ZoneMerge {
                spec: MergeDto {
                    source_id: 2,
                    target_id: 1,
                },
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.active().zones.len(), 1);
    }

    #[test]
    fn zone_clear_removes_all_zones_as_one_history_entry() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);

        // Clearing an already-empty profile is a no-op for history.
        let before_empty = inner.history.len();
        handle(CommandPayload::ZoneClear, &mut inner, &mut ctx).unwrap();
        assert!(inner.draft.active().zones.is_empty());
        assert_eq!(inner.selected_zone, -1);
        assert_eq!(
            inner.history.len(),
            before_empty,
            "clearing an empty profile must not add a history entry"
        );

        seed_two_zones(&mut inner);
        inner.selected_zone = 2;
        let before = inner.history.len();
        handle(CommandPayload::ZoneClear, &mut inner, &mut ctx).unwrap();
        assert!(
            inner.draft.active().zones.is_empty(),
            "ZoneClear must remove every zone from the active profile"
        );
        assert_eq!(inner.selected_zone, -1, "selection must be reset");
        assert_eq!(
            inner.history.len(),
            before + 1,
            "ZoneClear must push exactly one history entry"
        );
        assert!(
            inner
                .logs
                .iter()
                .any(|l| l.level == "info" && l.message == "Cleared 2 zones"),
            "ZoneClear must log the cleared count, got: {:?}",
            inner.logs.iter().map(|l| &l.message).collect::<Vec<_>>()
        );

        // One Undo restores the whole set; Redo clears it again.
        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        assert_eq!(
            inner.draft.active().zones.len(),
            2,
            "undo must restore all cleared zones"
        );
        assert_eq!(inner.draft.active().zones[0].label, "A");
        assert_eq!(inner.draft.active().zones[1].label, "B");
        handle(CommandPayload::Redo, &mut inner, &mut ctx).unwrap();
        assert!(
            inner.draft.active().zones.is_empty(),
            "redo must clear the restored zones again"
        );
    }

    /// Seed the active profile with two adjacent zones (a vertical divider).
    /// The seeded state becomes the undo baseline for the batch tests.
    fn seed_two_zones(inner: &mut Inner) {
        let zones = &mut inner.draft.active_mut().zones;
        zones.push(Zone::new(1, "A", "a.exe", 0.0, 0.0, 50.0, 100.0));
        zones.push(Zone::new(2, "B", "b.exe", 50.0, 0.0, 50.0, 100.0));
        inner.push_history();
    }

    #[test]
    fn zone_create_defaults_gap_zero_and_clamps() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        // Default DTO gap (0) stays 0 for a new zone.
        let dto = ZoneDto {
            label: "New".into(),
            ..Default::default()
        };
        handle(
            CommandPayload::ZoneCreate { zone: dto },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.active().zones[0].gap, 0);
        // Out-of-range gaps are clamped by the worker.
        let dto = ZoneDto {
            label: "Huge".into(),
            gap: 999,
            ..Default::default()
        };
        handle(
            CommandPayload::ZoneCreate { zone: dto },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.active().zones[1].gap, 20);
        let dto = ZoneDto {
            label: "Neg".into(),
            gap: -7,
            ..Default::default()
        };
        handle(
            CommandPayload::ZoneCreate { zone: dto },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.active().zones[2].gap, 0);
    }

    #[test]
    fn zone_update_clamps_gap() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_two_zones(&mut inner);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let mut dto = ZoneDto::from(&inner.draft.active().zones[0].clone());
        dto.gap = 999;
        handle(
            CommandPayload::ZoneUpdate {
                id: 1,
                zone: dto.clone(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.active().zones[0].gap, 20);
        dto.gap = -3;
        handle(
            CommandPayload::ZoneUpdate { id: 1, zone: dto },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.active().zones[0].gap, 0);
    }

    #[test]
    fn zone_gap_set_all_clamps_and_is_single_undo() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_two_zones(&mut inner);
        inner.draft.active_mut().zones[0].gap = 3;
        inner.draft.active_mut().zones[1].gap = 5;
        inner.push_history();
        let before = inner.history.len();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ZoneGapSetAll { gap: 999 },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.active().zones[0].gap, 20, "clamped to 20");
        assert_eq!(inner.draft.active().zones[1].gap, 20);
        assert_eq!(inner.history.len(), before + 1, "exactly one history entry");
        // One Undo restores every zone's previous gap.
        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        assert_eq!(inner.draft.active().zones[0].gap, 3);
        assert_eq!(inner.draft.active().zones[1].gap, 5);
        // Negative clamps to 0.
        handle(
            CommandPayload::ZoneGapSetAll { gap: -9 },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.active().zones[0].gap, 0);
        assert_eq!(inner.draft.active().zones[1].gap, 0);
    }

    #[test]
    fn wizard_apply_replace_uses_template_gap_for_first_zone() {
        // Fix 3: existing Zone 1 gap=8 + template gap=0 → all zones gap=0
        // (Zone 1 takes the template gap like zones 2+, not its old gap).
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_two_zones(&mut inner);
        inner.draft.active_mut().zones[0].gap = 8;
        inner.push_history();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let template = vec![
            ZoneDto {
                label: "Trio 1".into(),
                x: 0.0,
                y: 0.0,
                w: 34.0,
                h: 100.0,
                gap: 0,
                ..Default::default()
            },
            ZoneDto {
                label: "Trio 2".into(),
                x: 34.0,
                y: 0.0,
                w: 33.0,
                h: 100.0,
                gap: 0,
                ..Default::default()
            },
            ZoneDto {
                label: "Trio 3".into(),
                x: 67.0,
                y: 0.0,
                w: 33.0,
                h: 100.0,
                gap: 0,
                ..Default::default()
            },
        ];
        handle(
            CommandPayload::WizardApply {
                zones: template,
                replace: true,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.active().zones.len(), 3);
        assert!(
            inner.draft.active().zones.iter().all(|z| z.gap == 0),
            "replace with a gap=0 template must zero every zone gap, got {:?}",
            inner
                .draft
                .active()
                .zones
                .iter()
                .map(|z| z.gap)
                .collect::<Vec<_>>()
        );
        assert_eq!(inner.draft.active().zones[0].label, "Trio 1");
        assert_eq!(inner.draft.active().zones[0].w, 34.0);

        // Template first gap non-zero (6) → Zone 1 gap=6.
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_two_zones(&mut inner);
        inner.draft.active_mut().zones[0].gap = 8;
        inner.push_history();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let template = vec![ZoneDto {
            label: "Trio 1".into(),
            x: 0.0,
            y: 0.0,
            w: 34.0,
            h: 100.0,
            gap: 6,
            ..Default::default()
        }];
        handle(
            CommandPayload::WizardApply {
                zones: template,
                replace: true,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(
            inner.draft.active().zones[0].gap,
            6,
            "replace-first-slot must take the template gap"
        );
        assert_eq!(inner.draft.active().zones[0].label, "Trio 1");
        assert_eq!(inner.draft.active().zones[0].w, 34.0);
    }

    #[test]
    fn batch_zone_update_creates_exactly_one_history_entry() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_two_zones(&mut inner);
        let before = inner.history.len();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let v = handle(
            CommandPayload::ZonesBatchUpdate {
                updates: vec![
                    ZoneGeometryUpdateDto {
                        id: 1,
                        x: 0.0,
                        y: 0.0,
                        w: 40.0,
                        h: 100.0,
                    },
                    ZoneGeometryUpdateDto {
                        id: 2,
                        x: 40.0,
                        y: 0.0,
                        w: 60.0,
                        h: 100.0,
                    },
                ],
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(
            inner.history.len(),
            before + 1,
            "a 2-zone divider drag must add exactly one undo point"
        );
        let updated: Vec<ZoneDto> = serde_json::from_value(v).unwrap();
        assert_eq!(updated.len(), 2);
        assert_eq!(updated[0].w, 40.0);
        assert_eq!(updated[1].x, 40.0);
    }

    #[test]
    fn batch_zone_update_invalid_id_returns_error_without_partial_mutation() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_two_zones(&mut inner);
        let before = inner.history.len();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let err = handle(
            CommandPayload::ZonesBatchUpdate {
                updates: vec![
                    ZoneGeometryUpdateDto {
                        id: 1,
                        x: 0.0,
                        y: 0.0,
                        w: 10.0,
                        h: 10.0,
                    },
                    ZoneGeometryUpdateDto {
                        id: 999,
                        x: 0.0,
                        y: 0.0,
                        w: 10.0,
                        h: 10.0,
                    },
                ],
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap_err();
        assert!(matches!(err, ApiError::NotFound(_)));
        let z1 = inner
            .draft
            .active()
            .zones
            .iter()
            .find(|z| z.id == 1)
            .unwrap();
        assert_eq!(
            (z1.x, z1.y, z1.w, z1.h),
            (0.0, 0.0, 50.0, 100.0),
            "the valid zone must not be mutated when a later id is invalid"
        );
        assert_eq!(inner.history.len(), before, "no undo point on error");
    }

    /// Task 4.5 (#34): WizardApply replace is atomic with exactly one
    /// history entry — first zone reused in place (exe preserved), the
    /// rest replaced — and one Undo restores the original layout.
    #[test]
    fn wizard_apply_replace_is_atomic_with_one_history_entry() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_two_zones(&mut inner);
        let before = inner.history.len();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let template = vec![
            ZoneDto {
                label: "Trio 1".into(),
                x: 0.0,
                y: 0.0,
                w: 34.0,
                h: 100.0,
                ..Default::default()
            },
            ZoneDto {
                label: "Trio 2".into(),
                x: 34.0,
                y: 0.0,
                w: 33.0,
                h: 100.0,
                ..Default::default()
            },
            ZoneDto {
                label: "Trio 3".into(),
                x: 67.0,
                y: 0.0,
                w: 33.0,
                h: 100.0,
                ..Default::default()
            },
        ];
        handle(
            CommandPayload::WizardApply {
                zones: template,
                replace: true,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(
            inner.history.len(),
            before + 1,
            "whole template must be exactly one undo point"
        );
        let zones = &inner.draft.active().zones;
        assert_eq!(zones.len(), 3);
        assert_eq!(zones[0].id, 1, "first zone reused in place");
        assert_eq!(zones[0].exe, "a.exe", "reused zone keeps its assignment");
        assert_eq!(zones[0].label, "Trio 1");
        assert_eq!(zones[0].w, 34.0);
        assert_eq!(zones[1].label, "Trio 2");
        assert_eq!(zones[2].label, "Trio 3");

        // One Undo restores the exact pre-template layout.
        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        let zones = &inner.draft.active().zones;
        assert_eq!(zones.len(), 2);
        assert_eq!(zones[0].label, "A");
        assert_eq!(zones[1].label, "B");
    }

    /// Task 4.5 (#34): non-replace WizardApply rejects overlapping
    /// template zones before mutating — zones, history and selection
    /// unchanged, error logged for the Console channel.
    #[test]
    fn wizard_apply_non_replace_overlap_rejected_without_mutation() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_two_zones(&mut inner);
        let before = inner.history.len();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let err = handle(
            CommandPayload::WizardApply {
                zones: vec![ZoneDto {
                    label: "Duo 1".into(),
                    x: 0.0,
                    y: 0.0,
                    w: 50.0,
                    h: 100.0,
                    ..Default::default()
                }],
                replace: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap_err();
        assert!(
            matches!(err, ApiError::BadRequest(_)),
            "overlap must be a client error, got {err:?}"
        );
        assert!(err.to_string().contains("overlaps"), "got: {err}");
        let zones = &inner.draft.active().zones;
        assert_eq!(zones.len(), 2, "rejected template must not mutate");
        assert_eq!(zones[0].label, "A");
        assert_eq!(inner.history.len(), before, "no undo point on rejection");
        assert!(
            inner
                .logs_since(0)
                .iter()
                .any(|l| l.message.contains("wizard apply failed")),
            "rejection must be logged"
        );

        // Edge-touching (shared border) is not overlap: a template zone
        // exactly covering the gap between A and B... A is 0..50, B is
        // 50..100, so a 50-wide zone at x=50 overlaps B; use a zone in
        // the y-gap instead — none exists (full height), so verify the
        // pure predicate directly.
        assert!(!rects_overlap(
            (0.0, 0.0, 50.0, 100.0),
            (50.0, 0.0, 50.0, 100.0)
        ));
        assert!(rects_overlap(
            (0.0, 0.0, 50.0, 100.0),
            (49.0, 0.0, 50.0, 100.0)
        ));
        assert!(!rects_overlap(
            (0.0, 0.0, 50.0, 50.0),
            (0.0, 50.0, 50.0, 50.0)
        ));
    }

    #[test]
    fn undo_after_batch_restores_all_zones_atomically() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_two_zones(&mut inner);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ZonesBatchUpdate {
                updates: vec![
                    ZoneGeometryUpdateDto {
                        id: 1,
                        x: 0.0,
                        y: 0.0,
                        w: 30.0,
                        h: 100.0,
                    },
                    ZoneGeometryUpdateDto {
                        id: 2,
                        x: 30.0,
                        y: 0.0,
                        w: 70.0,
                        h: 100.0,
                    },
                ],
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        let zones = &inner.draft.active().zones;
        let z1 = zones.iter().find(|z| z.id == 1).unwrap();
        let z2 = zones.iter().find(|z| z.id == 2).unwrap();
        assert_eq!((z1.x, z1.y, z1.w, z1.h), (0.0, 0.0, 50.0, 100.0));
        assert_eq!((z2.x, z2.y, z2.w, z2.h), (50.0, 0.0, 50.0, 100.0));
    }

    #[test]
    fn profile_crud_updates_all_three_name_references() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ProfileRename {
                name: "Website".into(),
                new_name: "Home".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(inner.draft.profiles.contains_key("Home"));
        assert_eq!(inner.applied_profile, "Home");
        assert_eq!(inner.selected_profile, "Home");
        assert_eq!(inner.draft.active_profile, "Home");
        handle(
            CommandPayload::ProfileDuplicate {
                name: "Home".into(),
                new_name: "Copy".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(inner.draft.profiles.contains_key("Copy"));
        handle(
            CommandPayload::ProfileDelete {
                name: "Copy".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(!inner.draft.profiles.contains_key("Copy"));
    }

    /// Rename / Duplicate / Delete carry no `guard_dirty`: while the draft
    /// is dirty they succeed directly, preserve the active profile's
    /// unsaved edits, and Duplicate copies those unsaved edits into the
    /// copy (the draft is the source of truth).
    #[test]
    fn profile_rename_duplicate_delete_while_dirty_preserve_unsaved_edits() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        // Unsaved edit in the active profile (Website): a zone that exists
        // only in the draft, never saved.
        inner.draft.active_mut().zones.push(Zone::new(
            77,
            "Unsaved",
            "unsaved.exe",
            0.0,
            0.0,
            10.0,
            10.0,
        ));
        assert!(inner.is_dirty(), "seeded zone must make the draft dirty");
        let mut ctx = test_context(&queue, &shutdown, &mut cache);

        // Rename a non-active profile while dirty: succeeds, edits kept.
        handle(
            CommandPayload::ProfileRename {
                name: "Coding".into(),
                new_name: "Dev".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(inner.draft.profiles.contains_key("Dev"));
        assert!(
            inner
                .draft
                .profiles
                .get("Website")
                .unwrap()
                .zones
                .iter()
                .any(|z| z.id == 77),
            "rename must preserve the active profile's unsaved zone"
        );
        assert!(inner.is_dirty(), "rename must not clean the draft");

        // Duplicate the active profile while dirty: the copy inherits the
        // unsaved zone.
        handle(
            CommandPayload::ProfileDuplicate {
                name: "Website".into(),
                new_name: "Website copy".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(
            inner
                .draft
                .profiles
                .get("Website copy")
                .unwrap()
                .zones
                .iter()
                .any(|z| z.id == 77),
            "duplicate while dirty must copy the unsaved edits"
        );

        // Delete a non-active profile while dirty: succeeds, active edits
        // preserved, draft still dirty.
        handle(
            CommandPayload::ProfileDelete { name: "Dev".into() },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(!inner.draft.profiles.contains_key("Dev"));
        assert!(
            inner
                .draft
                .profiles
                .get("Website")
                .unwrap()
                .zones
                .iter()
                .any(|z| z.id == 77),
            "deleting another profile must preserve the active unsaved zone"
        );
        assert!(inner.is_dirty());
    }

    /// Deleting the ACTIVE profile while dirty succeeds directly (no
    /// DirtyState), falls back coherently, and one Undo restores the
    /// profile together with its unsaved zone.
    #[test]
    fn profile_delete_active_while_dirty_succeeds_and_undoes() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.draft.active_mut().zones.push(Zone::new(
            77,
            "Unsaved",
            "unsaved.exe",
            0.0,
            0.0,
            10.0,
            10.0,
        ));
        // A real zone edit records a history point; mirror that so Undo
        // lands on the seeded state.
        inner.push_history();
        assert!(inner.is_dirty());
        assert_eq!(inner.draft.active_profile, "Website");
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ProfileDelete {
                name: "Website".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(!inner.draft.profiles.contains_key("Website"));
        assert_profile_dimensions_coherent(&inner);

        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        assert!(
            inner
                .draft
                .profiles
                .get("Website")
                .unwrap()
                .zones
                .iter()
                .any(|z| z.id == 77),
            "undo must restore the deleted profile with its unsaved zone"
        );
        assert_profile_dimensions_coherent(&inner);
    }

    /// Every runtime profile name must either be empty (Applied after a delete)
    /// or name a profile that actually exists in the restored draft. This is the
    /// invariant that broke when Snapshot captured only the draft config.
    fn assert_profile_dimensions_coherent(inner: &Inner) {
        assert!(
            inner
                .draft
                .profiles
                .contains_key(&inner.draft.active_profile),
            "active_profile '{}' must exist in draft",
            inner.draft.active_profile
        );
        if !inner.selected_profile.is_empty() {
            assert!(
                inner.draft.profiles.contains_key(&inner.selected_profile),
                "selected_profile '{}' must exist in draft",
                inner.selected_profile
            );
        }
        if !inner.applied_profile.is_empty() {
            assert!(
                inner.draft.profiles.contains_key(&inner.applied_profile),
                "applied_profile '{}' must exist in draft",
                inner.applied_profile
            );
        }
    }

    #[test]
    fn undo_rename_restores_profile_dimensions_and_apply_succeeds() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        // Rename the active/applied/selected profile in one atomic command.
        handle(
            CommandPayload::ProfileRename {
                name: "Website".into(),
                new_name: "Home".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.selected_profile, "Home");
        assert_eq!(inner.applied_profile, "Home");
        assert_eq!(inner.draft.active_profile, "Home");

        // Undo must restore the old name in all three dimensions, not leave
        // selected/applied pointing at "Home" (absent from the restored draft).
        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        assert_eq!(inner.selected_profile, "Website");
        assert_eq!(inner.applied_profile, "Website");
        assert_eq!(inner.draft.active_profile, "Website");
        assert!(inner.draft.profiles.contains_key("Website"));
        assert!(!inner.draft.profiles.contains_key("Home"));
        assert_profile_dimensions_coherent(&inner);

        // The original failure mode: Apply on the selected profile returned
        // not_found because selected_profile named a profile absent from draft.
        let applied = handle(
            CommandPayload::Apply {
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        let result: ApplyResultDto = serde_json::from_value(applied).unwrap();
        assert_eq!(result.profile, "Website");
        assert_profile_dimensions_coherent(&inner);

        // Redo restores the renamed state coherently.
        handle(CommandPayload::Redo, &mut inner, &mut ctx).unwrap();
        assert_eq!(inner.selected_profile, "Home");
        assert_eq!(inner.applied_profile, "Home");
        assert_profile_dimensions_coherent(&inner);
    }

    #[test]
    fn undo_delete_restores_deleted_profile_dimensions() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        // Delete the active/applied/selected profile. Applied is cleared (D-rule),
        // Selected falls back to the first remaining profile.
        handle(
            CommandPayload::ProfileDelete {
                name: "Website".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.applied_profile, "");
        assert_eq!(inner.selected_profile, "Coding");
        assert!(!inner.draft.profiles.contains_key("Website"));
        assert_profile_dimensions_coherent(&inner);

        // Undo restores the deleted profile. Applied was cleared by the delete
        // (stale in the restored draft), so it is repaired from the snapshot.
        // Selected "Coding" is still a valid profile in the restored draft, so
        // the operational selection is kept rather than rewound to "Website".
        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        assert!(inner.draft.profiles.contains_key("Website"));
        assert_eq!(inner.selected_profile, "Coding");
        assert_eq!(inner.applied_profile, "Website");
        assert_eq!(inner.draft.active_profile, "Website");
        assert_profile_dimensions_coherent(&inner);

        // Redo re-applies the delete coherently (Applied cleared, Selected valid).
        handle(CommandPayload::Redo, &mut inner, &mut ctx).unwrap();
        assert!(!inner.draft.profiles.contains_key("Website"));
        assert_eq!(inner.applied_profile, "");
        assert_eq!(inner.selected_profile, "Coding");
        assert_profile_dimensions_coherent(&inner);
    }

    #[test]
    fn undo_create_reverts_selected_and_applied_and_removes_new_profile() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ProfileCreate {
                name: "Gaming".into(),
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.selected_profile, "Gaming");
        assert_eq!(inner.applied_profile, "Website"); // D6: create never applies
        assert!(inner.draft.profiles.contains_key("Gaming"));
        assert_profile_dimensions_coherent(&inner);

        // Undo removes the new profile and reverts Selected to the prior profile.
        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        assert!(!inner.draft.profiles.contains_key("Gaming"));
        assert_eq!(inner.selected_profile, "Website");
        assert_eq!(inner.applied_profile, "Website");
        assert_eq!(inner.draft.active_profile, "Website");
        assert_profile_dimensions_coherent(&inner);

        // Redo re-creates it coherently. The current selection "Website" is
        // still valid in the redone draft, so it is kept (operational state is
        // never rewound) rather than being forced back to "Gaming".
        handle(CommandPayload::Redo, &mut inner, &mut ctx).unwrap();
        assert!(inner.draft.profiles.contains_key("Gaming"));
        assert_eq!(inner.selected_profile, "Website");
        assert_eq!(inner.applied_profile, "Website");
        assert_profile_dimensions_coherent(&inner);
    }

    #[test]
    fn undo_after_profile_load_and_select_keeps_selected_coherent() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);

        // ProfileLoad pushes a history point and changes both Selected and the
        // draft's active profile.
        handle(
            CommandPayload::ProfileLoad {
                name: "Coding".into(),
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.selected_profile, "Coding");
        assert_eq!(inner.draft.active_profile, "Coding");
        assert_profile_dimensions_coherent(&inner);

        // Undo restores the pre-load draft. Selected "Coding" is still a valid
        // profile there, so the operational selection is kept rather than being
        // rewound to "Website"; both dimensions remain coherent.
        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        assert_eq!(inner.selected_profile, "Coding");
        assert_eq!(inner.applied_profile, "Website");
        assert_profile_dimensions_coherent(&inner);

        // ProfileSelect changes only Selected (no history point). A subsequent
        // undo of a later history entry must still leave a coherent Selected.
        handle(
            CommandPayload::ProfileSelect {
                name: "Trading".into(),
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.selected_profile, "Trading");
        assert_profile_dimensions_coherent(&inner);
        handle(
            CommandPayload::ProfileCreate {
                name: "Fresh".into(),
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.selected_profile, "Fresh");
        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        assert_eq!(inner.selected_profile, "Website");
        assert_profile_dimensions_coherent(&inner);
        handle(CommandPayload::Redo, &mut inner, &mut ctx).unwrap();
        // "Website" is still valid in the redone draft, so the current selection
        // is kept; the newly re-created "Fresh" profile is not force-selected.
        assert_eq!(inner.selected_profile, "Website");
        assert_profile_dimensions_coherent(&inner);
    }

    #[test]
    fn undo_after_apply_keeps_applied_and_selected_profiles() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);

        // A history point recorded while Website was applied/selected. Update
        // the dirty baseline so Apply's D2 guard does not reject the command.
        inner.draft.gap = 12;
        inner.push_history();
        inner.last_saved_json = serde_json::to_string(&inner.draft).unwrap();
        assert_eq!(inner.applied_profile, "Website");
        assert_eq!(inner.selected_profile, "Website");

        // Apply a different profile. Apply is operational: it changes Applied
        // and Selected WITHOUT creating a history point.
        let applied = handle(
            CommandPayload::ProfileApply {
                name: "Coding".into(),
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        let result: ApplyResultDto = serde_json::from_value(applied).unwrap();
        assert_eq!(result.profile, "Coding", "Apply must not return not_found");
        assert_eq!(inner.applied_profile, "Coding");
        assert_eq!(inner.selected_profile, "Coding");

        // Undo the earlier edit. The operational Apply must survive it: the old
        // code rewound Applied to Website while Windows were still arranged per
        // Coding, so the UI lied about which profile was actually applied.
        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        assert_eq!(inner.draft.gap, 8);
        assert_eq!(inner.applied_profile, "Coding");
        assert_eq!(inner.selected_profile, "Coding");
        assert_profile_dimensions_coherent(&inner);
    }

    #[test]
    fn undo_after_profile_select_keeps_valid_selection() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);

        // A history point recorded while Website was selected.
        inner.draft.gap = 12;
        inner.push_history();
        inner.last_saved_json = serde_json::to_string(&inner.draft).unwrap();

        // ProfileSelect is operational (no history point).
        handle(
            CommandPayload::ProfileSelect {
                name: "Trading".into(),
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.selected_profile, "Trading");

        // Undo the edit: Trading is still a valid profile in the restored draft,
        // so the current selection must survive rather than being rewound.
        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        assert_eq!(inner.draft.gap, 8);
        assert_eq!(inner.selected_profile, "Trading");
        assert_profile_dimensions_coherent(&inner);
    }

    #[test]
    fn apply_refreshes_tray_menu_after_applied_changes() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        // Select a different profile so Apply actually changes Applied.
        handle(
            CommandPayload::ProfileSelect {
                name: "Coding".into(),
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        queue.drain(); // discard the rebuild emitted by Select
        handle(
            CommandPayload::Apply {
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.applied_profile, "Coding");
        assert!(
            queue
                .drain()
                .iter()
                .any(|m| matches!(m, NativeMessage::RebuildMenu { .. })),
            "Apply must refresh the tray checkmark/header"
        );
    }

    #[test]
    fn disable_then_enable_toggles_runtime_flag() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(CommandPayload::Disable, &mut inner, &mut ctx).unwrap();
        assert!(!inner.layout_enabled);
        handle(CommandPayload::Enable, &mut inner, &mut ctx).unwrap();
        assert!(inner.layout_enabled);
    }

    /// F6: the tray toggle's disabled→enabled transition must re-apply the
    /// selected profile exactly like the UI Enable command (D4).
    #[test]
    fn tray_enable_on_clean_draft_reapplies_selected_profile() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.layout_enabled = false;
        inner.selected_profile = "Coding".into();
        inner.applied_profile = "Website".into();
        assert!(!inner.is_dirty(), "default draft must be clean");
        let mut ctx = test_context(&queue, &shutdown, &mut cache);

        handle(
            CommandPayload::Action(Action::ToggleEnabled),
            &mut inner,
            &mut ctx,
        )
        .unwrap();

        assert!(inner.layout_enabled, "tray toggle must enable the layout");
        assert_eq!(
            inner.applied_profile, "Coding",
            "clean enable must re-apply the selected profile"
        );
        assert_eq!(inner.selected_profile, "Coding");
    }

    /// F6 + D2: a dirty draft is never applied, even when the tray enables.
    #[test]
    fn tray_enable_on_dirty_draft_does_not_reapply() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.layout_enabled = false;
        inner.selected_profile = "Coding".into();
        inner.applied_profile = "Website".into();
        inner.draft.gap = 99; // make the draft dirty
        assert!(inner.is_dirty());
        let mut ctx = test_context(&queue, &shutdown, &mut cache);

        handle(
            CommandPayload::Action(Action::ToggleEnabled),
            &mut inner,
            &mut ctx,
        )
        .unwrap();

        assert!(inner.layout_enabled, "the runtime flag still flips");
        assert_eq!(
            inner.applied_profile, "Website",
            "dirty draft must never be applied (D2)"
        );
        assert_eq!(inner.selected_profile, "Coding", "selection is untouched");
    }

    /// F6: the enabled→disabled transition only flips the flag and notifies;
    /// it must not apply anything or change the applied/selected dimensions.
    #[test]
    fn tray_disable_just_flips_without_apply() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.selected_profile = "Coding".into();
        inner.applied_profile = "Website".into();
        assert!(inner.layout_enabled);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);

        handle(
            CommandPayload::Action(Action::ToggleEnabled),
            &mut inner,
            &mut ctx,
        )
        .unwrap();

        assert!(!inner.layout_enabled, "tray toggle must disable the layout");
        assert_eq!(inner.applied_profile, "Website", "disable must not apply");
        assert_eq!(inner.selected_profile, "Coding", "selection is untouched");
    }

    #[test]
    fn app_options_update_autostart_and_close_action() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        // auto_start stays false (the default), so no registry write occurs.
        handle(
            CommandPayload::AppOptionsSet {
                options: super::super::dto::AppOptionsDto {
                    auto_start: false,
                    close_action: crate::config::CloseAction::Exit,
                    ..Default::default()
                },
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(!inner.draft.auto_start);
        assert_eq!(inner.draft.close_action, crate::config::CloseAction::Exit);
        assert_eq!(
            inner.draft.gap, 8,
            "global gap is retained/deprecated, untouched by options"
        );
    }

    #[test]
    fn app_options_set_leaves_global_gap_untouched() {
        // Phase A: AppOptionsDto no longer carries a gap; the retained
        // AppConfig.gap (migration source / dirty sentinel) is untouched.
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::AppOptionsSet {
                options: AppOptionsDto {
                    auto_start: false,
                    close_action: crate::config::CloseAction::Ask,
                    ..Default::default()
                },
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.gap, 8);
    }

    #[test]
    fn settings_set_clamps_out_of_range_values() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let settings = SettingsDto {
            grid_cols: 999,
            min_zone_pct: -5.0,
            snap_points: vec![],
            ..SettingsDto::default()
        };
        handle(
            CommandPayload::SettingsSet { settings },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.settings.grid_cols, 24);
        assert_eq!(inner.draft.settings.min_zone_pct, 1.0);
        assert_eq!(inner.draft.settings.snap_points, vec![25.0, 50.0, 75.0]);
    }

    #[test]
    fn settings_apply_creates_exactly_one_history_entry() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let before = inner.history.len();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let settings = SettingsDto {
            grid_cols: 9,
            ..SettingsDto::default()
        };
        let options = AppOptionsDto {
            // Match the registered truth so the deferred registry commit is
            // a no-op on any machine (never write the real registry in tests).
            auto_start: crate::autostart::is_auto_start(),
            close_action: crate::config::CloseAction::Exit,
            ..Default::default()
        };
        handle(
            CommandPayload::SettingsApply { settings, options },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(
            inner.history.len(),
            before + 1,
            "one Apply must create exactly one undo point"
        );
        assert_eq!(inner.draft.settings.grid_cols, 9);
        assert_eq!(inner.draft.close_action, crate::config::CloseAction::Exit);
        assert_eq!(
            inner.draft.gap, 8,
            "retained global gap untouched by options"
        );

        // A single undo reverts settings and options together.
        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        assert_eq!(inner.draft.settings.grid_cols, 12);
        assert_eq!(inner.draft.close_action, crate::config::CloseAction::Ask);
        assert_eq!(inner.draft.gap, 8);
    }

    #[test]
    fn settings_apply_persists_to_disk_and_clears_dirty() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let path = inner.save_path.clone().unwrap();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let settings = SettingsDto {
            grid_cols: 9,
            ..SettingsDto::default()
        };
        let options = AppOptionsDto {
            // Match the registered truth so the deferred registry commit is
            // a no-op on any machine (never write the real registry in tests).
            auto_start: crate::autostart::is_auto_start(),
            close_action: crate::config::CloseAction::Exit,
            ..Default::default()
        };
        handle(
            CommandPayload::SettingsApply { settings, options },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(!inner.is_dirty(), "persisted settings become the baseline");
        let written: crate::config::AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.settings.grid_cols, 9);
        assert_eq!(written.gap, 8, "retained global gap persists unchanged");
        assert_eq!(written.close_action, crate::config::CloseAction::Exit);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn settings_apply_save_failure_returns_error_without_overlay_sync() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // `loaded_settings()` is process-global: restore the prior snapshot
        // on drop (including assertion panic) so this test cannot leak its
        // mutated settings into parallel tests.
        struct RestoreLoadedSettings(crate::config::Settings);
        impl Drop for RestoreLoadedSettings {
            fn drop(&mut self) {
                crate::config::refresh_loaded_settings(&self.0);
            }
        }
        let _restore = RestoreLoadedSettings(crate::config::loaded_settings());
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.save_path = Some(failing_save_path());
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let err = handle(
            CommandPayload::SettingsApply {
                settings: SettingsDto {
                    grid_cols: 9,
                    ..SettingsDto::default()
                },
                options: AppOptionsDto {
                    auto_start: false,
                    close_action: crate::config::CloseAction::Ask,
                    ..Default::default()
                },
            },
            &mut inner,
            &mut ctx,
        )
        .expect_err("a failed disk write must not report success");
        assert!(
            matches!(err, ApiError::Internal(_)),
            "expected Internal, got {err:?}"
        );
        assert!(
            inner.is_dirty(),
            "the unpersisted edit stays dirty for retry"
        );
        assert!(
            !queue
                .drain()
                .iter()
                .any(|m| matches!(m, NativeMessage::SetOverlayStyle { .. })),
            "the native overlay must not sync settings that failed to persist"
        );
        assert_eq!(
            crate::config::loaded_settings().grid_cols,
            9,
            "the loaded snapshot must mirror the mutated draft even though \
             the save failed (eager refresh, like SettingsSet)"
        );
        assert_eq!(inner.draft.settings.grid_cols, 9);
    }

    /// Task 2.2-A: installed-cache validity is (not expired) AND (same cap).
    /// Pure decision test — no real enumeration runs.
    #[test]
    fn installed_cache_fresh_requires_same_cap_and_within_ttl() {
        let entry = AppEntry {
            id: "x".into(),
            label: "X".into(),
            exe: "x.exe".into(),
            path: String::new(),
        };
        let fresh = Some((Instant::now(), 200, vec![entry.clone()]));
        assert!(installed_cache_fresh(&fresh, 200), "fresh + same cap hits");
        assert!(
            !installed_cache_fresh(&fresh, 50),
            "a changed cap must miss even within the TTL"
        );
        let expired = Some((
            Instant::now() - std::time::Duration::from_secs(INSTALLED_APPS_TTL_SECS + 1),
            200,
            vec![entry],
        ));
        assert!(
            !installed_cache_fresh(&expired, 200),
            "past the TTL must miss even with the same cap"
        );
        assert!(!installed_cache_fresh(&None, 200), "empty cache misses");
    }

    #[test]
    fn autostart_needs_write_only_when_registry_differs_from_target() {
        assert!(!autostart_needs_write(false, false));
        assert!(!autostart_needs_write(true, true));
        assert!(autostart_needs_write(false, true));
        assert!(autostart_needs_write(true, false));
    }

    /// Task 1.2-C: with the registry commit deferred until after the disk
    /// persist, a save failure must leave the real registry value untouched
    /// even when the apply flipped the autostart target. (Read-only under
    /// the new code: the commit is never reached.)
    #[test]
    fn settings_apply_save_failure_leaves_registry_untouched() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let registered_before = crate::autostart::is_auto_start();
        inner.draft.auto_start = registered_before;
        inner.save_path = Some(failing_save_path());
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let err = handle(
            CommandPayload::SettingsApply {
                settings: SettingsDto::default(),
                options: AppOptionsDto {
                    auto_start: !registered_before,
                    close_action: crate::config::CloseAction::Ask,
                    ..Default::default()
                },
            },
            &mut inner,
            &mut ctx,
        )
        .expect_err("a failed disk write must not report success");
        assert!(
            matches!(err, ApiError::Internal(_)),
            "expected Internal, got {err:?}"
        );
        assert_eq!(
            crate::autostart::is_auto_start(),
            registered_before,
            "the registry must not move when the save failed"
        );
        assert!(
            inner.is_dirty(),
            "the unpersisted edit stays dirty for retry"
        );
    }

    /// Task 1.2-B: every handler that replaces the draft's settings must
    /// refresh the free-function snapshot (`loaded_settings()`, read by app
    /// enumeration) — SettingsApply via its save, SettingsSet explicitly,
    /// and Undo/Redo/Revert after restoring a draft. One sequential test so
    /// the shared global snapshot is never raced by a second assert here.
    #[test]
    fn settings_mutations_refresh_loaded_settings_snapshot() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let options = AppOptionsDto {
            auto_start: crate::autostart::is_auto_start(),
            close_action: crate::config::CloseAction::Ask,
            ..Default::default()
        };
        let grid = |cols: u32| SettingsDto {
            grid_cols: cols,
            ..SettingsDto::default()
        };

        handle(
            CommandPayload::SettingsApply {
                settings: grid(9),
                options,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(
            crate::config::loaded_settings().grid_cols,
            9,
            "SettingsApply's save must refresh the loaded snapshot"
        );

        handle(
            CommandPayload::SettingsSet { settings: grid(7) },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(
            crate::config::loaded_settings().grid_cols,
            7,
            "SettingsSet must refresh the loaded snapshot without a save"
        );
        assert!(inner.is_dirty(), "SettingsSet does not persist by itself");

        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        assert_eq!(
            crate::config::loaded_settings().grid_cols,
            9,
            "Undo restores the applied settings into the loaded snapshot"
        );

        handle(CommandPayload::Redo, &mut inner, &mut ctx).unwrap();
        assert_eq!(
            crate::config::loaded_settings().grid_cols,
            7,
            "Redo restores the edited settings into the loaded snapshot"
        );

        handle(CommandPayload::Revert, &mut inner, &mut ctx).unwrap();
        assert_eq!(
            crate::config::loaded_settings().grid_cols,
            9,
            "Revert restores the last saved settings into the loaded snapshot"
        );

        // Restore defaults so this test does not leak state into others.
        crate::config::refresh_loaded_settings(&crate::config::Settings::default());
    }

    #[test]
    fn hotkeys_set_persists_to_disk_and_reregisters() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let path = inner.save_path.clone().unwrap();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let mut hotkeys = inner.draft.hotkeys.clone();
        hotkeys.insert("clear_layout".into(), "Ctrl+Alt+F9".into());
        handle(CommandPayload::HotkeysSet { hotkeys }, &mut inner, &mut ctx).unwrap();
        assert!(!inner.is_dirty(), "persisted hotkeys become the baseline");
        let written: crate::config::AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            written.hotkeys.get("clear_layout").map(String::as_str),
            Some("Ctrl+Alt+F9")
        );
        assert!(
            queue
                .drain()
                .iter()
                .any(|m| matches!(m, NativeMessage::ReregisterHotkeys { .. })),
            "a successful save must still re-register the live bindings"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn hotkeys_set_with_unsaved_gap_edit_keeps_gap_unsaved_and_stays_dirty() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let path = inner.save_path.clone().unwrap();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        // Unsaved zone-layout edit that a hotkey-only save must not persist.
        inner.draft.gap = 15;
        assert!(inner.is_dirty());
        let mut hotkeys = inner.draft.hotkeys.clone();
        hotkeys.insert("clear_layout".into(), "Ctrl+Alt+F9".into());
        handle(CommandPayload::HotkeysSet { hotkeys }, &mut inner, &mut ctx).unwrap();
        assert_eq!(inner.draft.gap, 15, "draft gap edit is retained in memory");
        assert!(
            inner.is_dirty(),
            "the unsaved gap edit must stay dirty after a hotkey-only save"
        );
        let written: crate::config::AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.gap, 8, "on-disk gap must be the OLD saved value");
        assert_eq!(
            written.hotkeys.get("clear_layout").map(String::as_str),
            Some("Ctrl+Alt+F9")
        );
        let baseline: crate::config::AppConfig =
            serde_json::from_str(&inner.last_saved_json).unwrap();
        assert_eq!(baseline.gap, 8, "baseline gap must be unchanged");
        assert_eq!(
            baseline.hotkeys.get("clear_layout").map(String::as_str),
            Some("Ctrl+Alt+F9")
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn set_profile_hotkey_with_unsaved_gap_edit_keeps_gap_unsaved_and_stays_dirty() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let path = inner.save_path.clone().unwrap();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        inner.draft.gap = 15;
        assert!(inner.is_dirty());
        handle(
            CommandPayload::SetProfileHotkey {
                name: "Coding".into(),
                binding: "Ctrl+Alt+F9".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.gap, 15, "draft gap edit is retained in memory");
        assert!(
            inner.is_dirty(),
            "the unsaved gap edit must stay dirty after a profile-hotkey save"
        );
        let written: crate::config::AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.gap, 8, "on-disk gap must be the OLD saved value");
        assert_eq!(written.profiles["Coding"].hotkey, "Ctrl+Alt+F9");
        let baseline: crate::config::AppConfig =
            serde_json::from_str(&inner.last_saved_json).unwrap();
        assert_eq!(baseline.gap, 8, "baseline gap must be unchanged");
        assert_eq!(baseline.profiles["Coding"].hotkey, "Ctrl+Alt+F9");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn hotkeys_set_save_failure_returns_error_without_reregistering() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.save_path = Some(failing_save_path());
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let mut hotkeys = inner.draft.hotkeys.clone();
        hotkeys.insert("clear_layout".into(), "Ctrl+Alt+F9".into());
        let err = handle(CommandPayload::HotkeysSet { hotkeys }, &mut inner, &mut ctx)
            .expect_err("a failed disk write must not report success");
        assert!(
            matches!(err, ApiError::Internal(_)),
            "expected Internal, got {err:?}"
        );
        assert!(
            inner.is_dirty(),
            "the unpersisted edit stays dirty for retry"
        );
        assert!(
            !queue
                .drain()
                .iter()
                .any(|m| matches!(m, NativeMessage::ReregisterHotkeys { .. })),
            "live bindings must not change when the save failed"
        );
    }

    #[test]
    fn hotkey_registration_finished_bumps_snapshot_sequence() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let snap = |inner: &Inner| {
            inner
                .state_snapshot(
                    RectDto {
                        x: 0,
                        y: 0,
                        w: 1,
                        h: 1,
                    },
                    &HotkeyFailures::default(),
                    false,
                )
                .hotkey_registration_seq
        };
        assert_eq!(snap(&inner), 0);
        handle(
            CommandPayload::HotkeyRegistrationFinished,
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(snap(&inner), 1, "the ack must advance the sequence");
        handle(
            CommandPayload::HotkeyRegistrationFinished,
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(snap(&inner), 2, "each ack advances the sequence once");
    }

    #[test]
    fn hotkeys_suspend_resume_reregister_without_touching_draft() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let before = inner.draft.hotkeys.clone();
        let before_dirty = inner.is_dirty();
        handle(CommandPayload::HotkeysSuspend, &mut inner, &mut ctx).unwrap();
        assert!(
            queue.drain().iter().any(|m| matches!(
                m,
                NativeMessage::ReregisterHotkeys { hotkeys } if hotkeys.is_empty()
            )),
            "suspend must unregister all live bindings"
        );
        handle(CommandPayload::HotkeysResume, &mut inner, &mut ctx).unwrap();
        assert!(
            queue.drain().iter().any(|m| matches!(
                m,
                NativeMessage::ReregisterHotkeys { hotkeys } if *hotkeys == before
            )),
            "resume must re-register the draft bindings"
        );
        assert_eq!(
            inner.draft.hotkeys, before,
            "suspend/resume must not touch bindings"
        );
        assert_eq!(
            inner.is_dirty(),
            before_dirty,
            "suspend/resume must not dirty the draft"
        );
    }

    #[test]
    fn autostart_failure_maps_to_internal_api_error() {
        let err = autostart_api_error("RegSetValueExW failed".into());
        match err {
            ApiError::Internal(message) => assert_eq!(message, "RegSetValueExW failed"),
            other => panic!("expected Internal, got {other:?}"),
        }
    }

    #[test]
    fn hotkeys_set_rejects_invalid_binding_without_state_change() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let before = inner.draft.hotkeys.clone();
        let before_dirty = inner.is_dirty();
        let mut hotkeys = before.clone();
        hotkeys.insert("clear_layout".into(), "Ctr+Shift+0".into());

        let err = handle(CommandPayload::HotkeysSet { hotkeys }, &mut inner, &mut ctx)
            .expect_err("invalid binding must be rejected");
        match err {
            ApiError::BadRequest(message) => {
                assert!(message.contains("invalid hotkey bindings"), "{message}");
                assert!(message.contains("clear_layout (Ctr+Shift+0)"), "{message}");
            }
            other => panic!("expected BadRequest, got {other:?}"),
        }
        assert_eq!(
            inner.draft.hotkeys, before,
            "no state change on invalid binding"
        );
        assert_eq!(
            inner.is_dirty(),
            before_dirty,
            "no history/dirty change on rejection"
        );
    }

    #[test]
    fn state_get_surfaces_hotkey_failures_from_shared_slot() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let slot: HotkeyFailures = Arc::new(std::sync::Mutex::new(vec![
            "move_left (Ctrl+Alt+Left)".into(),
        ]));
        let mut ctx = CommandContext {
            notifier: Arc::new(NativeNotifier::new(
                queue.clone(),
                Arc::new(std::sync::OnceLock::new()),
            )),
            shutdown: shutdown.clone(),
            running_cache: &mut cache,
            hotkey_failures: slot,
        };
        let value = handle(CommandPayload::StateGet, &mut inner, &mut ctx).unwrap();
        let failures = value["hotkey_failures"].as_array().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].as_str().unwrap(), "move_left (Ctrl+Alt+Left)");
    }

    /// Seed one zone in the active profile and keep the draft clean so the
    /// D2 guard lets Apply / LaunchArrange through.
    fn seed_zone(inner: &mut Inner, exe: &str, path: &str, attach: bool) {
        let mut zone = Zone::new(1, "Zone 1", exe, 0.0, 0.0, 100.0, 100.0);
        zone.path = path.to_string();
        if attach {
            zone.launch_mode = crate::config::LaunchMode::Attach;
        }
        inner.draft.active_mut().zones.push(zone);
        inner.last_saved_json = serde_json::to_string(&inner.draft).unwrap();
    }

    fn apply_result(value: Value) -> ApplyResultDto {
        serde_json::from_value(value).expect("apply result must deserialize")
    }

    /// Task 4.1: every apply path records its outcome into the snapshot
    /// (seq-stamped) so tray-originated applies surface in the GUI
    /// results panel; a layout-disabled apply records the inactive mark.
    #[test]
    fn profile_apply_records_last_apply_in_snapshot() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_zone(&mut inner, "zoneflow-no-such-app-xyz.exe", "", true);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ProfileApply {
                name: "Website".into(),
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        let snap = inner.state_snapshot(
            RectDto {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            &HotkeyFailures::default(),
            false,
        );
        let dto = snap.last_apply.expect("apply must be recorded");
        assert_eq!(dto.failed, 1, "unresolved zone must count as failed");
        assert!(!snap.last_apply_inactive);
        assert_eq!(snap.last_apply_seq, 1);

        // Layout-disabled apply records the inactive marker instead.
        inner.layout_enabled = false;
        handle(
            CommandPayload::ProfileApply {
                name: "Website".into(),
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        let snap = inner.state_snapshot(
            RectDto {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            &HotkeyFailures::default(),
            false,
        );
        assert!(snap.last_apply.is_none());
        assert!(snap.last_apply_inactive);
        assert_eq!(snap.last_apply_seq, 2);
    }

    /// Task 4.3-C (#44b/c/d): user-initiated failures whose replies are
    /// dropped native-side (tray apply, hotkey LaunchApp) must land in
    /// the snapshot log channel the Console tab renders, not only in
    /// `tracing` output nobody sees.
    #[test]
    fn dropped_reply_failures_are_recorded_in_snapshot_logs() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);

        // Tray-style ProfileApply of a missing profile: Err + error log.
        let err = handle(
            CommandPayload::ProfileApply {
                name: "NoSuchProfile".into(),
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap_err();
        assert!(matches!(err, ApiError::NotFound(_)));
        let messages: Vec<String> = inner
            .logs_since(0)
            .iter()
            .map(|l| l.message.clone())
            .collect();
        assert!(
            messages
                .iter()
                .any(|m| m.contains("apply profile NoSuchProfile failed")),
            "missing-profile apply must be logged: {messages:?}"
        );

        // Hotkey LaunchApp of a zone whose exe does not exist: the action
        // still answers ok() (reply dropped native-side), but the failure
        // is recorded as an error log line.
        seed_zone(&mut inner, "zoneflow-no-such-app-xyz.exe", "", false);
        handle(
            CommandPayload::Action(Action::LaunchApp(0)),
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        let messages: Vec<String> = inner
            .logs_since(0)
            .iter()
            .map(|l| l.message.clone())
            .collect();
        assert!(
            messages.iter().any(|m| m.contains("hotkey launch failed")),
            "launch failure must be logged: {messages:?}"
        );

        // Task 5.9 (#54): out-of-range LaunchApp (profile_N beyond the
        // zone count) is a safe no-op, not a panic.
        handle(
            CommandPayload::Action(Action::LaunchApp(999)),
            &mut inner,
            &mut ctx,
        )
        .unwrap();
    }

    #[test]
    fn apply_intent_is_separate_from_outcomes() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_zone(&mut inner, "", "", true); // unassigned
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let result = apply_result(
            handle(
                CommandPayload::Apply {
                    discard_dirty: false,
                },
                &mut inner,
                &mut ctx,
            )
            .unwrap(),
        );
        assert_eq!(result.intent, ApplyIntent::Apply);
        assert_eq!(result.outcomes.len(), 1);
        assert_eq!(result.outcomes[0].status, ZoneOutcomeStatus::Unassigned);
        assert_eq!(result.outcomes[0].zone_id, 1);
        assert_eq!((result.succeeded, result.failed, result.skipped), (0, 0, 1));
        assert!(result.message.contains("unassigned"));
    }

    #[test]
    fn apply_never_spawns_but_launch_arrange_does() {
        let missing = "zoneflow-no-such-app-xyz.exe";
        // Apply: no running candidate in attach mode -> unresolved, no spawn.
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_zone(&mut inner, missing, "", true);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let applied = apply_result(
            handle(
                CommandPayload::Apply {
                    discard_dirty: false,
                },
                &mut inner,
                &mut ctx,
            )
            .unwrap(),
        );
        assert_eq!(applied.intent, ApplyIntent::Apply);
        assert_eq!(applied.outcomes[0].status, ZoneOutcomeStatus::Unresolved);
        assert_eq!(
            (applied.succeeded, applied.failed, applied.skipped),
            (0, 1, 0)
        );

        // Launch & Arrange: same zone, but the verb tries to spawn and fails.
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_zone(&mut inner, missing, "", false);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let launched = apply_result(
            handle(
                CommandPayload::LaunchArrange {
                    discard_dirty: false,
                },
                &mut inner,
                &mut ctx,
            )
            .unwrap(),
        );
        assert_eq!(launched.intent, ApplyIntent::LaunchArrange);
        assert_eq!(launched.outcomes[0].status, ZoneOutcomeStatus::LaunchFailed);
        assert_eq!(
            (launched.succeeded, launched.failed, launched.skipped),
            (0, 1, 0)
        );
    }

    #[test]
    fn unassigned_zone_is_skipped_even_in_launch_mode() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_zone(&mut inner, "", "", false);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let result = apply_result(
            handle(
                CommandPayload::LaunchArrange {
                    discard_dirty: false,
                },
                &mut inner,
                &mut ctx,
            )
            .unwrap(),
        );
        assert_eq!(result.intent, ApplyIntent::LaunchArrange);
        assert_eq!(result.outcomes[0].status, ZoneOutcomeStatus::Unassigned);
        assert_eq!(result.skipped, 1);
        assert_eq!(result.failed, 0);
    }

    #[test]
    fn every_zone_failure_maps_to_a_defined_status() {
        use crate::engine::ZoneFailure;
        assert_eq!(
            outcome_status(ZoneFailure::Unassigned),
            ZoneOutcomeStatus::Unassigned
        );
        assert_eq!(
            outcome_status(ZoneFailure::Unresolved),
            ZoneOutcomeStatus::Unresolved
        );
        assert_eq!(
            outcome_status(ZoneFailure::AmbiguousPath),
            ZoneOutcomeStatus::AmbiguousPath
        );
        assert_eq!(
            outcome_status(ZoneFailure::AmbiguousWindow),
            ZoneOutcomeStatus::AmbiguousWindow
        );
        assert_eq!(
            outcome_status(ZoneFailure::NotRunning),
            ZoneOutcomeStatus::NotRunning
        );
        assert_eq!(
            outcome_status(ZoneFailure::NoEligibleWindow),
            ZoneOutcomeStatus::NoEligibleWindow
        );
        assert_eq!(
            outcome_status(ZoneFailure::LaunchFailed),
            ZoneOutcomeStatus::LaunchFailed
        );
        assert_eq!(
            outcome_status(ZoneFailure::LauncherFailed),
            ZoneOutcomeStatus::LauncherFailed
        );
    }

    #[test]
    fn no_window_and_not_running_outcomes_are_counted_as_failed() {
        let result = ApplyResultDto::new(
            "Coding".into(),
            ApplyIntent::Apply,
            vec![
                ZoneOutcomeDto {
                    zone_id: 1,
                    label: "A".into(),
                    exe: "a.exe".into(),
                    status: ZoneOutcomeStatus::NoEligibleWindow,
                    message: "a.exe has no arrangeable window (hidden/0x0)".into(),
                    launched: true, // spawned, but no window appeared
                },
                ZoneOutcomeDto {
                    zone_id: 2,
                    label: "B".into(),
                    exe: "b.exe".into(),
                    status: ZoneOutcomeStatus::NotRunning,
                    message: "b.exe is not running (attach mode)".into(),
                    launched: false,
                },
            ],
        );
        assert_eq!((result.succeeded, result.failed, result.skipped), (0, 2, 0));
        assert_eq!(result.message, "1 no eligible window, 1 not running");
        // A failed outcome still records that a process was spawned.
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["outcomes"][0]["launched"], true);
        assert_eq!(json["outcomes"][1]["launched"], false);
    }

    #[test]
    fn apply_result_wire_shape_has_no_launched_field() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_zone(&mut inner, "", "", true);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let value = handle(
            CommandPayload::Apply {
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(value["intent"], "apply");
        assert_eq!(value["outcomes"][0]["status"], "unassigned");
        assert_eq!(value["outcomes"][0]["launched"], false);
        assert_eq!(value["skipped"], 1);
        assert!(
            value.get("launched").is_none(),
            "the old top-level intent field must stay removed"
        );
    }

    /* ---------------- F5: per-profile hotkeys ---------------- */

    fn reregistered_maps(queue: &Arc<NativeQueue>) -> Vec<BTreeMap<String, String>> {
        queue
            .drain()
            .iter()
            .filter_map(|m| match m {
                NativeMessage::ReregisterHotkeys { hotkeys } => Some(hotkeys.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn set_profile_hotkey_sets_clears_and_reregisters_combined() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let path = inner.save_path.clone().unwrap();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);

        handle(
            CommandPayload::SetProfileHotkey {
                name: "Coding".into(),
                binding: "Ctrl+Alt+F9".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.profiles["Coding"].hotkey, "Ctrl+Alt+F9");
        assert!(
            !inner.is_dirty(),
            "persisted profile hotkey is the baseline"
        );
        let written: crate::config::AppConfig =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.profiles["Coding"].hotkey, "Ctrl+Alt+F9");
        let maps = reregistered_maps(&queue);
        assert!(
            maps.iter().any(|m| m
                .get("profile_switch:Coding")
                .is_some_and(|b| b == "Ctrl+Alt+F9")),
            "combined map must carry the profile switch: {maps:?}"
        );
        assert!(
            maps.iter().all(|m| m.contains_key("clear_layout")),
            "combined map must keep global bindings: {maps:?}"
        );

        // Empty binding clears.
        handle(
            CommandPayload::SetProfileHotkey {
                name: "Coding".into(),
                binding: String::new(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.draft.profiles["Coding"].hotkey, "");
        let maps = reregistered_maps(&queue);
        assert!(
            maps.iter()
                .all(|m| !m.contains_key("profile_switch:Coding")),
            "cleared profile must leave the combined map: {maps:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn set_profile_hotkey_rejects_unknown_profile_and_invalid_binding() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);

        let err = handle(
            CommandPayload::SetProfileHotkey {
                name: "NoSuchProfile".into(),
                binding: "Ctrl+Alt+F9".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap_err();
        assert!(matches!(err, ApiError::NotFound(_)), "got {err:?}");

        let err = handle(
            CommandPayload::SetProfileHotkey {
                name: "Coding".into(),
                binding: "Ctr+Alt+F9".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap_err();
        match err {
            ApiError::BadRequest(message) => {
                assert!(message.contains("invalid profile hotkey"), "{message}");
                assert!(message.contains("profile_switch:Coding"), "{message}");
            }
            other => panic!("expected BadRequest, got {other:?}"),
        }
        assert_eq!(
            inner.draft.profiles["Coding"].hotkey, "",
            "rejected binding must not mutate the draft"
        );
        assert!(
            reregistered_maps(&queue).is_empty(),
            "rejected bindings must not re-register"
        );
    }

    #[test]
    fn hotkeys_resume_reregisters_combined_map_regression() {
        // STRICT F5 regression: after a capture suspend, resume must
        // re-register global + profile-switch bindings, not global only.
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.draft.profiles.get_mut("Coding").unwrap().hotkey = "Ctrl+Alt+F9".into();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(CommandPayload::HotkeysSuspend, &mut inner, &mut ctx).unwrap();
        assert!(
            reregistered_maps(&queue).iter().any(|m| m.is_empty()),
            "suspend stays the empty map"
        );
        handle(CommandPayload::HotkeysResume, &mut inner, &mut ctx).unwrap();
        let maps = reregistered_maps(&queue);
        let expected = crate::system::combined_bindings(&inner.draft);
        assert!(
            maps.contains(&expected),
            "resume must re-register the combined map: {maps:?} vs {expected:?}"
        );
        assert!(expected.contains_key("profile_switch:Coding"));
    }

    #[test]
    fn hotkeys_set_and_profile_rename_delete_reregister_combined() {
        let _loaded_guard = crate::config::LOADED_SETTINGS_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        inner.draft.profiles.get_mut("Coding").unwrap().hotkey = "Ctrl+Alt+F9".into();

        // HotkeysSet registers combined (global + profile switch).
        let mut hotkeys = inner.draft.hotkeys.clone();
        hotkeys.insert("clear_layout".into(), "Ctrl+Alt+F8".into());
        handle(CommandPayload::HotkeysSet { hotkeys }, &mut inner, &mut ctx).unwrap();
        let maps = reregistered_maps(&queue);
        assert!(
            maps.iter().any(|m| m
                .get("profile_switch:Coding")
                .is_some_and(|b| b == "Ctrl+Alt+F9")),
            "HotkeysSet must register combined: {maps:?}"
        );

        // Rename moves the switch key to the new name.
        handle(
            CommandPayload::ProfileRename {
                name: "Coding".into(),
                new_name: "Dev".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        let maps = reregistered_maps(&queue);
        assert!(
            maps.iter().any(|m| m.contains_key("profile_switch:Dev")
                && !m.contains_key("profile_switch:Coding")),
            "rename must re-register under the new name: {maps:?}"
        );

        // Delete removes the switch key.
        handle(
            CommandPayload::ProfileDelete { name: "Dev".into() },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        let maps = reregistered_maps(&queue);
        assert!(
            maps.iter().any(|m| !m.contains_key("profile_switch:Dev")),
            "delete must drop the switch binding: {maps:?}"
        );
    }

    #[test]
    fn profile_apply_hotkey_path_shows_hud_but_gui_apply_does_not() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_zone(&mut inner, "zoneflow-no-such-app-xyz.exe", "", true);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);

        // GUI-style ProfileApply command: no HUD.
        handle(
            CommandPayload::ProfileApply {
                name: "Website".into(),
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        let gui_drained = queue.drain();
        assert!(
            !gui_drained
                .iter()
                .any(|m| matches!(m, NativeMessage::ShowProfileHud { .. })),
            "GUI Apply must not show the HUD"
        );
        assert!(
            !gui_drained
                .iter()
                .any(|m| matches!(m, NativeMessage::FlashZones)),
            "GUI Apply must not flash zones"
        );

        // Hotkey path (Action::ProfileApply): HUD after successful apply.
        handle(
            CommandPayload::Action(Action::ProfileApply("Website".into())),
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        let drained = queue.drain();
        assert!(
            drained.iter().any(|m| matches!(
                m,
                NativeMessage::ShowProfileHud { name, .. } if name == "Website"
            )),
            "hotkey profile apply must show the HUD: {drained:?}"
        );
        assert!(
            drained
                .iter()
                .any(|m| matches!(m, NativeMessage::FlashZones)),
            "hotkey profile apply must flash zones: {drained:?}"
        );
    }

    /* ---------------- F4/F6: real-window move tests ---------------- */

    unsafe extern "system" fn worker_test_wndproc(
        hwnd: windows::Win32::Foundation::HWND,
        msg: u32,
        wp: windows::Win32::Foundation::WPARAM,
        lp: windows::Win32::Foundation::LPARAM,
    ) -> windows::Win32::Foundation::LRESULT {
        // SAFETY: all arguments are the ones Windows passed to this callback.
        unsafe { windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wp, lp) }
    }

    fn create_worker_test_window(
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> windows::Win32::Foundation::HWND {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, RegisterClassW, ShowWindow, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE,
            WNDCLASSW, WS_OVERLAPPEDWINDOW,
        };
        static CLASS_ONCE: std::sync::Once = std::sync::Once::new();
        CLASS_ONCE.call_once(|| unsafe {
            let hinstance = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)
                .expect("module handle");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(worker_test_wndproc),
                hInstance: hinstance.into(),
                lpszClassName: windows::core::w!("ZoneFlow.WorkerTestWindow.7f3a9b7c"),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
        });
        // SAFETY: class registered above; all args by value; handle checked.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("ZoneFlow.WorkerTestWindow.7f3a9b7c"),
                windows::core::w!("ZoneFlow Worker Test Window"),
                WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0),
                x,
                y,
                w,
                h,
                None,
                None,
                None,
                None,
            )
        }
        .expect("worker test window creation failed");
        // SAFETY: `hwnd` is the window just created on this thread.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        pump_worker_test_messages();
        hwnd
    }

    fn pump_worker_test_messages() {
        crate::engine::pump_messages();
    }

    fn worker_window_rect(hwnd: windows::Win32::Foundation::HWND) -> (i32, i32, i32, i32) {
        let mut r = windows::Win32::Foundation::RECT::default();
        // SAFETY: `hwnd` is a live test window; `r` is a local out-param.
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut r)
                .expect("GetWindowRect on test window");
        }
        (r.left, r.top, r.right - r.left, r.bottom - r.top)
    }

    fn destroy_worker_test_window(hwnd: windows::Win32::Foundation::HWND) {
        // SAFETY: `hwnd` was created by this test on this thread.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
        }
        pump_worker_test_messages();
    }

    #[test]
    fn move_window_records_original_rect_once_and_restore_unsnap_restores_it() {
        let _guard = crate::engine::REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_two_zones(&mut inner);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let hwnd_h = create_worker_test_window(200, 200, 420, 320);
        let hwnd = hwnd_h.0 as isize;
        let (ox, oy, ow, oh) = worker_window_rect(hwnd_h);

        // Snap to zone A, then zone B: the cache must keep the ORIGINAL
        // rect (first-seen only), not the zone-A rect.
        handle(
            CommandPayload::MoveWindow {
                hwnd,
                zone_id: 1,
                from_assist: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        pump_worker_test_messages();
        assert!(inner.unsnap_cache.contains(hwnd));
        handle(
            CommandPayload::MoveWindow {
                hwnd,
                zone_id: 2,
                from_assist: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        pump_worker_test_messages();
        let cached = inner.unsnap_cache.map[&hwnd];
        assert_eq!(
            (
                cached.left,
                cached.top,
                cached.right - cached.left,
                cached.bottom - cached.top
            ),
            (ox, oy, ow, oh),
            "second snap must not overwrite the original rect"
        );
        assert!(
            crate::engine::wait_until(std::time::Duration::from_secs(5), || {
                let (_, _, bw, bh) = worker_window_rect(hwnd_h);
                (bw - ow).abs() > 40 || (bh - oh).abs() > 40
            }),
            "window must actually be snapped away from its original size"
        );

        // Drop-outside restore: size back to the original, entry cleared,
        // top-left kept from the snapped position.
        let (bx, by, _, _) = worker_window_rect(hwnd_h);
        handle(CommandPayload::RestoreUnsnap { hwnd }, &mut inner, &mut ctx).unwrap();
        pump_worker_test_messages();
        assert!(!inner.unsnap_cache.contains(hwnd), "entry consumed");
        assert!(
            crate::engine::wait_until(std::time::Duration::from_secs(5), || {
                let (_, _, rw, rh) = worker_window_rect(hwnd_h);
                (rw - ow).abs() <= 4 && (rh - oh).abs() <= 4
            }),
            "restored size must match original {ow}x{oh}"
        );
        let (rx, ry, rw, rh) = worker_window_rect(hwnd_h);
        assert!(
            crate::engine::wait_until(std::time::Duration::from_secs(5), || {
                let (rx, ry, _, _) = worker_window_rect(hwnd_h);
                (rx - bx).abs() <= 4 && (ry - by).abs() <= 4
            }),
            "top-left must be kept: snapped ({bx},{by}), restored ({rx},{ry})"
        );

        // Second restore with no entry: no-op, window unchanged.
        handle(CommandPayload::RestoreUnsnap { hwnd }, &mut inner, &mut ctx).unwrap();
        pump_worker_test_messages();
        assert_eq!(worker_window_rect(hwnd_h), (rx, ry, rw, rh));
        destroy_worker_test_window(hwnd_h);
    }

    #[test]
    fn restore_unsnap_setting_off_is_noop_and_keeps_entry() {
        let _guard = crate::engine::REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_two_zones(&mut inner);
        inner.draft.settings.restore_unsnap_size = false;
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let hwnd_h = create_worker_test_window(200, 200, 420, 320);
        let hwnd = hwnd_h.0 as isize;
        handle(
            CommandPayload::MoveWindow {
                hwnd,
                zone_id: 1,
                from_assist: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        pump_worker_test_messages();
        let before = worker_window_rect(hwnd_h);
        handle(CommandPayload::RestoreUnsnap { hwnd }, &mut inner, &mut ctx).unwrap();
        pump_worker_test_messages();
        assert_eq!(
            worker_window_rect(hwnd_h),
            before,
            "setting off must not move the window"
        );
        assert!(
            inner.unsnap_cache.contains(hwnd),
            "setting off must not consult/consume the entry"
        );
        destroy_worker_test_window(hwnd_h);
    }

    #[test]
    fn unsnap_consumed_drops_worker_entry_idempotently() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        inner.unsnap_cache.map.insert(
            4242,
            windows::Win32::Foundation::RECT {
                left: 10,
                top: 20,
                right: 410,
                bottom: 320,
            },
        );
        assert!(inner.unsnap_cache.contains(4242));
        handle(
            CommandPayload::UnsnapConsumed { hwnd: 4242 },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(
            !inner.unsnap_cache.contains(4242),
            "stale entry must be dropped from the worker cache"
        );
        // Second consume (already gone): still ok, no panic.
        handle(
            CommandPayload::UnsnapConsumed { hwnd: 4242 },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(!inner.unsnap_cache.contains(4242));
    }

    /* ---------------- F7: auto-snap (Pass 3) ---------------- */

    /// Seed one zone (left half) with the given assignment on the active
    /// profile and make it the history baseline.
    fn seed_auto_snap_zone(inner: &mut Inner, exe: &str, path: &str) {
        let mut zone = Zone::new(1, "A", exe, 0.0, 0.0, 50.0, 100.0);
        zone.path = path.to_string();
        inner.draft.active_mut().zones.push(zone);
        inner.push_history();
    }

    fn drain_auto_snap_result(queue: &NativeQueue) -> Option<(isize, bool)> {
        queue.drain().iter().find_map(|m| match m {
            NativeMessage::AutoSnapResult { hwnd, snapped } => Some((*hwnd, *snapped)),
            _ => None,
        })
    }

    #[test]
    fn auto_snap_zone_for_path_matches_path_and_exe_assignments() {
        use crate::engine_core::Rect;
        let mut cfg = default_config();
        let mut z1 = Zone::new(1, "PathZone", "a.exe", 0.0, 0.0, 50.0, 100.0);
        z1.path = r"C:\Apps\a.exe".into();
        let z2 = Zone::new(2, "ExeZone", "b.exe", 50.0, 0.0, 50.0, 100.0);
        let z3 = Zone::new(3, "ExeZoneDup", "b.exe", 50.0, 0.0, 50.0, 100.0);
        cfg.active_mut().zones = vec![z1, z2, z3];
        let area = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        // Path-assigned zone matches its exact path (case/slash-insensitive).
        let (label, _, zone_id) = auto_snap_zone_for_path(&cfg, r"c:/apps/A.EXE", area).unwrap();
        assert_eq!(label, "PathZone");
        assert_eq!(zone_id, 1);
        // Exe-only zone matches by basename; first matching zone wins.
        let (label, _, zone_id) = auto_snap_zone_for_path(&cfg, r"D:\Other\b.exe", area).unwrap();
        assert_eq!(zone_id, 2);
        assert_eq!(label, "ExeZone");
        // Path-assigned zone does NOT match a different path with the same
        // basename, and an unassigned exe matches nothing.
        assert!(auto_snap_zone_for_path(&cfg, r"C:\Elsewhere\a.exe", area).is_none());
        assert!(auto_snap_zone_for_path(&cfg, r"C:\Apps\c.exe", area).is_none());
    }

    #[test]
    fn auto_snap_window_snaps_matching_window_and_records_unsnap() {
        let _guard = crate::engine::REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let exe_path = test_exe_path();
        seed_auto_snap_zone(&mut inner, "ignored.exe", &exe_path);
        inner.draft.settings.auto_snap_new_windows = true;
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let hwnd_h = create_worker_test_window(200, 200, 420, 320);
        let hwnd = hwnd_h.0 as isize;

        handle(
            CommandPayload::AutoSnapWindow { hwnd },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        pump_worker_test_messages();

        assert_eq!(
            drain_auto_snap_result(&queue),
            Some((hwnd, true)),
            "matching window must report snapped=true"
        );
        assert!(
            inner.unsnap_cache.contains(hwnd),
            "pre-snap rect must be recorded (F4)"
        );
        // Window now sits in zone A (left half of the work area).
        let area = crate::engine::work_area();
        let zone_rect = crate::engine_core::zone_pixels(&inner.draft.active().zones[0], area);
        // Outer width includes the invisible DWM frame borders the move
        // compensates for, so allow border-scale slack (but far less than
        // the original 420px width).
        assert!(
            crate::engine::wait_until(std::time::Duration::from_secs(5), || {
                let (x, _y, w, _h) = worker_window_rect(hwnd_h);
                (x - zone_rect.x).abs() <= 8 && (w - zone_rect.w).abs() <= 24
            }),
            "window must land in zone A: x must match zone x {} and w must match zone w {}",
            zone_rect.x,
            zone_rect.w
        );
        destroy_worker_test_window(hwnd_h);
    }

    #[test]
    fn auto_snap_window_no_match_reports_false_and_does_not_move() {
        let _guard = crate::engine::REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_auto_snap_zone(&mut inner, "zoneflow-no-such-app-xyz.exe", "");
        inner.draft.settings.auto_snap_new_windows = true;
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let hwnd_h = create_worker_test_window(200, 200, 420, 320);
        let hwnd = hwnd_h.0 as isize;
        let before = worker_window_rect(hwnd_h);

        handle(
            CommandPayload::AutoSnapWindow { hwnd },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        pump_worker_test_messages();

        assert_eq!(drain_auto_snap_result(&queue), Some((hwnd, false)));
        assert_eq!(
            worker_window_rect(hwnd_h),
            before,
            "unmatched window must not move"
        );
        assert!(!inner.unsnap_cache.contains(hwnd));
        destroy_worker_test_window(hwnd_h);
    }

    #[test]
    fn auto_snap_window_disabled_or_setting_off_reports_false() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let exe_path = test_exe_path();
        seed_auto_snap_zone(&mut inner, "ignored.exe", &exe_path);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);

        // Setting off (default): false even for a matching assignment.
        handle(
            CommandPayload::AutoSnapWindow { hwnd: 424242 },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(drain_auto_snap_result(&queue), Some((424242, false)));

        // Setting on but layout disabled: false.
        inner.draft.settings.auto_snap_new_windows = true;
        inner.layout_enabled = false;
        handle(
            CommandPayload::AutoSnapWindow { hwnd: 424242 },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(drain_auto_snap_result(&queue), Some((424242, false)));
    }

    #[test]
    fn auto_snap_window_elevation_blocked_reports_false() {
        // An invalid hwnd has no resolvable owner pid, which the elevation
        // probe treats conservatively as elevated (blocked when we are
        // not); either way the outcome must be snapped=false.
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.draft.settings.auto_snap_new_windows = true;
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::AutoSnapWindow { hwnd: 0x7fff_ffff },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(
            drain_auto_snap_result(&queue),
            Some((0x7fff_ffff, false)),
            "elevation-blocked/unknown window must report snapped=false"
        );
    }

    /// Create a fixed-style test window WITHOUT WS_SIZEBOX (F7 move-only).
    fn create_fixed_test_window(
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> windows::Win32::Foundation::HWND {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, RegisterClassW, ShowWindow, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE,
            WNDCLASSW, WS_OVERLAPPED,
        };
        static CLASS_ONCE: std::sync::Once = std::sync::Once::new();
        CLASS_ONCE.call_once(|| unsafe {
            let hinstance = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)
                .expect("module handle");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(worker_test_wndproc),
                hInstance: hinstance.into(),
                lpszClassName: windows::core::w!("ZoneFlow.WorkerTestFixed.7f3a9b7c"),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
        });
        // SAFETY: class registered above; all args by value; handle checked.
        // WS_OVERLAPPED has no WS_SIZEBOX/WS_THICKFRAME bits.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("ZoneFlow.WorkerTestFixed.7f3a9b7c"),
                windows::core::w!("ZoneFlow Fixed Test Window"),
                WINDOW_STYLE(WS_OVERLAPPED.0),
                x,
                y,
                w,
                h,
                None,
                None,
                None,
                None,
            )
        }
        .expect("fixed test window creation failed");
        // SAFETY: `hwnd` is the window just created on this thread.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        pump_worker_test_messages();
        hwnd
    }

    #[test]
    fn auto_snap_window_move_only_for_non_sizebox_window() {
        let _guard = crate::engine::REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let exe_path = test_exe_path();
        seed_auto_snap_zone(&mut inner, "ignored.exe", &exe_path);
        inner.draft.settings.auto_snap_new_windows = true;
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let hwnd_h = create_fixed_test_window(200, 200, 420, 320);
        let hwnd = hwnd_h.0 as isize;
        let (_, _, ow, oh) = worker_window_rect(hwnd_h);

        handle(
            CommandPayload::AutoSnapWindow { hwnd },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        pump_worker_test_messages();

        assert_eq!(drain_auto_snap_result(&queue), Some((hwnd, true)));
        let area = crate::engine::work_area();
        let zone_rect = crate::engine_core::zone_pixels(&inner.draft.active().zones[0], area);
        assert!(
            crate::engine::wait_until(std::time::Duration::from_secs(5), || {
                let (x, y, w, h) = worker_window_rect(hwnd_h);
                (x - zone_rect.x).abs() <= 8
                    && (y - zone_rect.y).abs() <= 8
                    && (w - ow).abs() <= 4
                    && (h - oh).abs() <= 4
            }),
            "move-only must land at the zone top-left ({zone_rect:?}) keeping size {ow}x{oh}"
        );
        destroy_worker_test_window(hwnd_h);
    }

    #[test]
    fn worker_restore_action_unsnaps_snapped_window() {
        // Win+Down on a snapped, non-maximized window with a cache entry
        // restores the pre-snap size (worker-level F4 matrix row).
        let _guard = crate::engine::REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_two_zones(&mut inner);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let hwnd_h = create_worker_test_window(200, 200, 420, 320);
        let hwnd = hwnd_h.0 as isize;
        let (_, _, ow, oh) = worker_window_rect(hwnd_h);
        handle(
            CommandPayload::MoveWindow {
                hwnd,
                zone_id: 1,
                from_assist: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        pump_worker_test_messages();
        crate::engine::focus_window_attached(hwnd_h);
        pump_worker_test_messages();
        assert!(
            crate::engine::wait_until(std::time::Duration::from_secs(5), || {
                // SAFETY: GetForegroundWindow takes no arguments and reads no
                // caller memory.
                let fg = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
                fg == hwnd_h
            }),
            "test window must be foreground for Action::Restore"
        );
        handle(
            CommandPayload::Action(Action::Restore),
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        pump_worker_test_messages();
        assert!(!inner.unsnap_cache.contains(hwnd), "entry consumed");
        assert!(
            crate::engine::wait_until(std::time::Duration::from_secs(5), || {
                let (_, _, rw, rh) = worker_window_rect(hwnd_h);
                (rw - ow).abs() <= 4 && (rh - oh).abs() <= 4
            }),
            "Win+Down must restore original size {ow}x{oh}"
        );
        destroy_worker_test_window(hwnd_h);
    }

    #[test]
    fn union_rect_matches_zones_accepts_bbox_and_rejects_others() {
        use crate::engine_core::Rect;
        use crate::native_loop::OverlayZone;
        let zones = vec![
            OverlayZone {
                id: 1,
                rect: Rect {
                    x: 0,
                    y: 0,
                    w: 100,
                    h: 100,
                },
                label: "A".into(),
            },
            OverlayZone {
                id: 2,
                rect: Rect {
                    x: 100,
                    y: 0,
                    w: 100,
                    h: 100,
                },
                label: "B".into(),
            },
            OverlayZone {
                id: 3,
                rect: Rect {
                    x: 0,
                    y: 100,
                    w: 200,
                    h: 100,
                },
                label: "C".into(),
            },
        ];
        // Exact bbox of A+B.
        assert!(union_rect_matches_zones(
            Rect {
                x: 0,
                y: 0,
                w: 200,
                h: 100
            },
            &zones
        ));
        // Within ±2px tolerance per edge (right/bottom edges exact here so
        // the rect does not spill into zone C below).
        assert!(union_rect_matches_zones(
            Rect {
                x: 1,
                y: -1,
                w: 199,
                h: 101
            },
            &zones
        ));
        // Single zone is its own bbox.
        assert!(union_rect_matches_zones(
            Rect {
                x: 100,
                y: 0,
                w: 100,
                h: 100
            },
            &zones
        ));
        // Half a zone, shifted bbox, and empty space all reject.
        assert!(!union_rect_matches_zones(
            Rect {
                x: 0,
                y: 0,
                w: 150,
                h: 100
            },
            &zones
        ));
        assert!(!union_rect_matches_zones(
            Rect {
                x: 10,
                y: 0,
                w: 200,
                h: 100
            },
            &zones
        ));
        assert!(!union_rect_matches_zones(
            Rect {
                x: 500,
                y: 500,
                w: 50,
                h: 50
            },
            &zones
        ));
    }

    #[test]
    fn move_window_union_accepts_bbox_and_rejects_bogus_rect() {
        let _guard = crate::engine::REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        seed_two_zones(&mut inner);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let hwnd_h = create_worker_test_window(200, 200, 420, 320);
        let hwnd = hwnd_h.0 as isize;
        let original = worker_window_rect(hwnd_h);

        let zones = inner.drag_zones();
        let union = crate::engine_core::zones_span_union(zones[0].rect, zones[1].rect);

        // Reject: a rect that is not the zones' bounding box (shifted).
        let bogus = RectDto {
            x: union.x + 120,
            y: union.y,
            w: union.w,
            h: union.h,
        };
        handle(
            CommandPayload::MoveWindowUnion { hwnd, rect: bogus },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        pump_worker_test_messages();
        assert_eq!(
            worker_window_rect(hwnd_h),
            original,
            "rejected span must not move the window"
        );
        assert!(
            !inner.unsnap_cache.contains(hwnd),
            "rejected span must not record an unsnap rect"
        );

        // Accept: the exact bounding box moves the window onto the union
        // and records the original rect.
        handle(
            CommandPayload::MoveWindowUnion {
                hwnd,
                rect: RectDto {
                    x: union.x,
                    y: union.y,
                    w: union.w,
                    h: union.h,
                },
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        pump_worker_test_messages();
        assert!(inner.unsnap_cache.contains(hwnd));
        assert!(
            crate::engine::wait_until(std::time::Duration::from_secs(5), || {
                let (x, y, w, h) = worker_window_rect(hwnd_h);
                (w - union.w).abs() <= 24
                    && (h - union.h).abs() <= 24
                    && (x - union.x).abs() <= 24
                    && (y - union.y).abs() <= 24
            }),
            "window must land on the union origin and size: union {union:?}"
        );
        destroy_worker_test_window(hwnd_h);
    }

    /* ---------------- last-known-zone memory + snap assist ---------------- */

    fn drain_snap_assist(
        queue: &NativeQueue,
    ) -> Option<(
        i32,
        crate::engine_core::Rect,
        Vec<crate::native_loop::AssistCandidate>,
    )> {
        queue.drain().iter().find_map(|m| match m {
            NativeMessage::ShowSnapAssist {
                target_zone,
                target_rect,
                candidates,
                ..
            } => Some((*target_zone, *target_rect, candidates.clone())),
            _ => None,
        })
    }

    fn test_exe_path() -> String {
        std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    fn test_exe_key() -> String {
        crate::api::last_zones::app_key_for_path(&test_exe_path())
    }

    fn reset_last_zones(inner: &mut Inner) {
        inner.last_zones = crate::api::last_zones::LastZoneMemory::default();
    }

    /// Unique temp directory for a last-zones integration test, so the
    /// sidecar (`last_zones.json` next to the seam config) is isolated
    /// per test instead of sharing `temp_dir()/last_zones.json` with
    /// parallel tests. The caller removes it when done.
    fn unique_last_zones_dir(stem: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("zoneflow_lz_{}_{}", stem, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn intersecting_zone_ids_and_zones_bbox() {
        use crate::engine_core::Rect;
        use crate::native_loop::OverlayZone;
        let zones = vec![
            OverlayZone {
                id: 1,
                rect: Rect {
                    x: 0,
                    y: 0,
                    w: 100,
                    h: 100,
                },
                label: "A".into(),
            },
            OverlayZone {
                id: 2,
                rect: Rect {
                    x: 100,
                    y: 0,
                    w: 100,
                    h: 100,
                },
                label: "B".into(),
            },
            OverlayZone {
                id: 3,
                rect: Rect {
                    x: 0,
                    y: 100,
                    w: 200,
                    h: 100,
                },
                label: "C".into(),
            },
        ];
        let span = Rect {
            x: 0,
            y: 0,
            w: 200,
            h: 100,
        };
        assert_eq!(intersecting_zone_ids(span, &zones), vec![1, 2]);
        assert_eq!(zones_bbox(&zones, &[1, 2]), Some(span));
        assert_eq!(
            intersecting_zone_ids(
                Rect {
                    x: 500,
                    y: 500,
                    w: 10,
                    h: 10
                },
                &zones
            ),
            Vec::<i32>::new()
        );
        assert_eq!(zones_bbox(&zones, &[99]), None);
        assert_eq!(zones_bbox(&zones, &[]), None);
        // Edge-touching does not intersect (strict overlap).
        assert_eq!(
            intersecting_zone_ids(
                Rect {
                    x: 200,
                    y: 0,
                    w: 50,
                    h: 50
                },
                &zones
            ),
            Vec::<i32>::new()
        );
    }

    fn assist_fact(
        hwnd: isize,
        pid: u32,
        rect: crate::engine_core::Rect,
        cloaked: bool,
        iconic: bool,
        elevation_blocked: bool,
    ) -> AssistWindowFact {
        AssistWindowFact {
            hwnd,
            pid,
            rect,
            title: format!("title-{hwnd}"),
            exe_name: format!("app{hwnd}.exe"),
            cloaked,
            iconic,
            elevation_blocked,
        }
    }

    fn assist_test_zones() -> Vec<crate::native_loop::OverlayZone> {
        use crate::engine_core::Rect;
        use crate::native_loop::OverlayZone;
        vec![
            OverlayZone {
                id: 1,
                rect: Rect {
                    x: 0,
                    y: 0,
                    w: 100,
                    h: 100,
                },
                label: "A".into(),
            },
            OverlayZone {
                id: 2,
                rect: Rect {
                    x: 100,
                    y: 0,
                    w: 100,
                    h: 100,
                },
                label: "B".into(),
            },
            OverlayZone {
                id: 3,
                rect: Rect {
                    x: 0,
                    y: 100,
                    w: 200,
                    h: 100,
                },
                label: "C".into(),
            },
        ]
    }

    #[test]
    fn assist_candidates_filter_and_cap() {
        use crate::engine_core::Rect;
        let own = 999u32;
        let r = Rect {
            x: 0,
            y: 0,
            w: 50,
            h: 50,
        };
        let mut facts = vec![
            assist_fact(1, 50, r, false, false, false), // just-snapped below
            assist_fact(2, 50, r, true, false, false),  // cloaked
            assist_fact(3, 50, r, false, true, false),  // iconic
            assist_fact(4, 50, r, false, false, true),  // elevation-blocked
            assist_fact(5, own, r, false, false, false), // own pid
            assist_fact(6, 0, r, false, false, false),  // unknown pid
        ];
        for hwnd in 10..18 {
            facts.push(assist_fact(hwnd, 50, r, false, false, false));
        }
        let candidates = assist_candidates(&facts, 1, own);
        let hwnds: Vec<isize> = candidates.iter().map(|c| c.hwnd).collect();
        assert_eq!(hwnds, vec![10, 11, 12, 13, 14, 15], "cap 6, Z-order kept");
        assert_eq!(candidates[0].exe_name, "app10.exe");
        assert_eq!(candidates[0].title, "title-10");
    }

    #[test]
    fn assist_occupancy_matrix() {
        use crate::engine_core::Rect;
        let own = 999u32;
        let zones = assist_test_zones();
        let z1 = zones[0].rect;
        let plain =
            |hwnd: isize, pid: u32, rect: Rect| assist_fact(hwnd, pid, rect, false, false, false);
        // Centre inside -> occupied.
        let facts = vec![plain(
            1,
            50,
            Rect {
                x: 10,
                y: 10,
                w: 20,
                h: 20,
            },
        )];
        assert!(assist_zone_occupied(z1, &facts, -1, own));
        // >50% of the ZONE area without centre inside (centre on the
        // far corner, half-open outside) -> occupied via intersection.
        let facts = vec![plain(
            1,
            50,
            Rect {
                x: -10,
                y: -10,
                w: 220,
                h: 220,
            },
        )];
        assert!(assist_zone_occupied(z1, &facts, -1, own));
        // Straddle <50% of zone area, centre outside -> not occupied.
        let facts = vec![plain(
            1,
            50,
            Rect {
                x: 60,
                y: 0,
                w: 100,
                h: 100,
            },
        )];
        assert!(!assist_zone_occupied(z1, &facts, -1, own));
        // Cloaked / iconic windows never occupy, even fully covering.
        let cover = Rect {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        };
        let facts = vec![assist_fact(1, 50, cover, true, false, false)];
        assert!(!assist_zone_occupied(z1, &facts, -1, own));
        let facts = vec![assist_fact(1, 50, cover, false, true, false)];
        assert!(!assist_zone_occupied(z1, &facts, -1, own));
        // Elevated windows DO occupy (they cover space).
        let facts = vec![assist_fact(1, 50, cover, false, false, true)];
        assert!(assist_zone_occupied(z1, &facts, -1, own));
        // Own-pid and just-snapped windows do not occupy.
        let facts = vec![plain(1, own, cover)];
        assert!(!assist_zone_occupied(z1, &facts, -1, own));
        let facts = vec![plain(7, 50, cover)];
        assert!(!assist_zone_occupied(z1, &facts, 7, own));
        // Degenerate zone (area 0): intersection test skipped, centre
        // test cannot hit -> never occupied.
        let degenerate = Rect {
            x: 0,
            y: 0,
            w: 0,
            h: 100,
        };
        let facts = vec![plain(1, 50, cover)];
        assert!(!assist_zone_occupied(degenerate, &facts, -1, own));
        // Pre-existing span window blocks both spanned zones.
        let facts = vec![plain(
            1,
            50,
            Rect {
                x: 0,
                y: 0,
                w: 200,
                h: 100,
            },
        )];
        assert!(assist_zone_occupied(zones[0].rect, &facts, -1, own));
        assert!(assist_zone_occupied(zones[1].rect, &facts, -1, own));
        assert!(!assist_zone_occupied(zones[2].rect, &facts, -1, own));
    }

    #[test]
    fn assist_shell_classes_are_excluded() {
        // The desktop shell covers the whole screen; counting it would
        // mark every zone occupied and the assist could never show.
        assert!(assist_shell_class_excluded("Progman"));
        assert!(assist_shell_class_excluded("WorkerW"));
        assert!(assist_shell_class_excluded("shell_traywnd"));
        assert!(!assist_shell_class_excluded("Notepad"));
        assert!(!assist_shell_class_excluded("Chrome_WidgetWin_1"));
    }

    #[test]
    fn assist_payload_decision_matrix() {
        use crate::engine_core::Rect;
        let own = 999u32;
        let zones = assist_test_zones();
        let candidate = assist_fact(
            10,
            50,
            Rect {
                x: 500,
                y: 500,
                w: 50,
                h: 50,
            },
            false,
            false,
            false,
        );
        let facts = vec![candidate];
        // Success: first empty zone (zone 2 excluded as just-snapped
        // target; zone 1 is first empty by zone order).
        let payload = compute_assist_payload(true, true, &zones, &facts, 99, own, &[2]);
        let (zone_id, rect, candidates) = payload.expect("payload expected");
        assert_eq!(zone_id, 1);
        assert_eq!(rect, zones[0].rect);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].hwnd, 10);
        // Setting off / layout disabled -> none.
        assert!(compute_assist_payload(false, true, &zones, &facts, 99, own, &[2]).is_none());
        assert!(compute_assist_payload(true, false, &zones, &facts, 99, own, &[2]).is_none());
        // No candidates -> none.
        assert!(compute_assist_payload(true, true, &zones, &[], 99, own, &[2]).is_none());
        // No empty zones (all excluded) -> none.
        assert!(compute_assist_payload(true, true, &zones, &facts, 99, own, &[1, 2, 3]).is_none());
        // Just-snapped exclusion: zone 2 excluded even though the
        // just-snapped window itself does not occupy it.
        let empties = empty_assist_zones(&zones, &facts, 99, own, &[2]);
        assert_eq!(empties.iter().map(|z| z.id).collect::<Vec<_>>(), vec![1, 3]);
    }

    #[test]
    fn move_window_unknown_zone_records_nothing_and_shows_no_assist() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        reset_last_zones(&mut inner);
        seed_two_zones(&mut inner);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::MoveWindow {
                hwnd: 424242,
                zone_id: 99,
                from_assist: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(
            drain_snap_assist(&queue).is_none(),
            "unknown-zone drop must not show snap assist"
        );
        assert_eq!(inner.last_zones.total_entries(), 0);
    }

    #[test]
    fn move_window_from_assist_pick_does_not_retrigger_assist() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        reset_last_zones(&mut inner);
        seed_two_zones(&mut inner);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::MoveWindow {
                hwnd: 424242,
                zone_id: 1,
                from_assist: true,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(
            drain_snap_assist(&queue).is_none(),
            "assist-originated moves must not re-trigger snap assist"
        );
    }

    #[test]
    fn move_window_union_rejected_shows_no_assist() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        reset_last_zones(&mut inner);
        seed_two_zones(&mut inner);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::MoveWindowUnion {
                hwnd: 424242,
                rect: RectDto {
                    x: 12345,
                    y: 12345,
                    w: 50,
                    h: 50,
                },
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(
            drain_snap_assist(&queue).is_none(),
            "rejected union must not show snap assist"
        );
        assert_eq!(inner.last_zones.total_entries(), 0);
    }

    #[test]
    fn move_window_records_last_zone_and_setting_off_shows_no_assist() {
        let _guard = crate::engine::REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        reset_last_zones(&mut inner);
        seed_two_zones(&mut inner);
        inner.draft.settings.snap_assist = false;
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let hwnd_h = create_worker_test_window(200, 200, 420, 320);
        let hwnd = hwnd_h.0 as isize;
        handle(
            CommandPayload::MoveWindow {
                hwnd,
                zone_id: 2,
                from_assist: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        pump_worker_test_messages();
        assert_eq!(
            inner.last_zones.lookup("Website", &test_exe_key()),
            Some(vec![2]),
            "MoveWindow success must record the zone under the selected profile"
        );
        assert!(
            drain_snap_assist(&queue).is_none(),
            "snap_assist setting off must show no assist"
        );
        destroy_worker_test_window(hwnd_h);
    }

    #[test]
    fn move_window_union_records_intersecting_set() {
        let _guard = crate::engine::REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        reset_last_zones(&mut inner);
        seed_two_zones(&mut inner);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let hwnd_h = create_worker_test_window(200, 200, 420, 320);
        let hwnd = hwnd_h.0 as isize;
        let zones = inner.drag_zones();
        let union = crate::engine_core::zones_span_union(zones[0].rect, zones[1].rect);
        handle(
            CommandPayload::MoveWindowUnion {
                hwnd,
                rect: RectDto {
                    x: union.x,
                    y: union.y,
                    w: union.w,
                    h: union.h,
                },
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        pump_worker_test_messages();
        assert_eq!(
            inner.last_zones.lookup("Website", &test_exe_key()),
            Some(vec![1, 2]),
            "MoveWindowUnion success must record the intersecting zone set"
        );
        destroy_worker_test_window(hwnd_h);
    }

    #[test]
    fn auto_snap_fallback_snaps_into_last_zone() {
        let _guard = crate::engine::REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        reset_last_zones(&mut inner);
        // Zone assigned to a DIFFERENT app: no assignment match for the
        // test window's exe, so only the memory fallback can snap it.
        seed_auto_snap_zone(&mut inner, "zoneflow-no-such-app-xyz.exe", "");
        inner.draft.settings.auto_snap_new_windows = true;
        inner.draft.settings.last_known_zone_snap = true;
        inner.last_zones.record("Website", &test_exe_key(), &[1]);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let hwnd_h = create_worker_test_window(200, 200, 420, 320);
        let hwnd = hwnd_h.0 as isize;
        handle(
            CommandPayload::AutoSnapWindow { hwnd },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        pump_worker_test_messages();
        assert_eq!(
            drain_auto_snap_result(&queue),
            Some((hwnd, true)),
            "memory fallback must snap the unassigned window"
        );
        let area = crate::engine::work_area();
        let zone_rect = crate::engine_core::zone_pixels(&inner.draft.active().zones[0], area);
        assert!(
            crate::engine::wait_until(std::time::Duration::from_secs(5), || {
                let (x, _y, _w, _h) = worker_window_rect(hwnd_h);
                (x - zone_rect.x).abs() <= 8
            }),
            "fallback must land in the remembered zone: x must match {}",
            zone_rect.x
        );
        assert_eq!(
            inner.last_zones.lookup("Website", &test_exe_key()),
            Some(vec![1])
        );
        destroy_worker_test_window(hwnd_h);
    }

    #[test]
    fn auto_snap_fallback_setting_off_and_missing_zone_do_not_snap() {
        let _guard = crate::engine::REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        reset_last_zones(&mut inner);
        seed_auto_snap_zone(&mut inner, "zoneflow-no-such-app-xyz.exe", "");
        inner.draft.settings.auto_snap_new_windows = true;
        inner.last_zones.record("Website", &test_exe_key(), &[1]);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let hwnd_h = create_worker_test_window(200, 200, 420, 320);
        let hwnd = hwnd_h.0 as isize;
        let before = worker_window_rect(hwnd_h);

        // Setting off (default): memory is not consulted.
        handle(
            CommandPayload::AutoSnapWindow { hwnd },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        pump_worker_test_messages();
        assert_eq!(drain_auto_snap_result(&queue), Some((hwnd, false)));
        assert_eq!(worker_window_rect(hwnd_h), before);

        // Setting on but the remembered zone no longer exists: skip.
        inner.draft.settings.last_known_zone_snap = true;
        inner.last_zones.record("Website", &test_exe_key(), &[99]);
        handle(
            CommandPayload::AutoSnapWindow { hwnd },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        pump_worker_test_messages();
        assert_eq!(drain_auto_snap_result(&queue), Some((hwnd, false)));
        assert_eq!(worker_window_rect(hwnd_h), before);
        destroy_worker_test_window(hwnd_h);
    }

    #[test]
    fn auto_snap_assignment_beats_memory() {
        let _guard = crate::engine::REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        reset_last_zones(&mut inner);
        let exe_path = test_exe_path();
        // Zone 1 assigned to the test exe; zone 2 unassigned. Memory
        // points at zone 2, but the assignment must win.
        seed_auto_snap_zone(&mut inner, "ignored.exe", &exe_path);
        inner
            .draft
            .active_mut()
            .zones
            .push(Zone::new(2, "B", "b.exe", 50.0, 0.0, 50.0, 100.0));
        inner.draft.settings.auto_snap_new_windows = true;
        inner.draft.settings.last_known_zone_snap = true;
        inner.last_zones.record("Website", &test_exe_key(), &[2]);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let hwnd_h = create_worker_test_window(200, 200, 420, 320);
        let hwnd = hwnd_h.0 as isize;
        handle(
            CommandPayload::AutoSnapWindow { hwnd },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        pump_worker_test_messages();
        assert_eq!(drain_auto_snap_result(&queue), Some((hwnd, true)));
        let area = crate::engine::work_area();
        let zone1 = crate::engine_core::zone_pixels(&inner.draft.active().zones[0], area);
        assert!(
            crate::engine::wait_until(std::time::Duration::from_secs(5), || {
                let (x, _y, _w, _h) = worker_window_rect(hwnd_h);
                (x - zone1.x).abs() <= 8
            }),
            "assignment zone must win over memory: x must match {}",
            zone1.x
        );
        assert_eq!(
            inner.last_zones.lookup("Website", &test_exe_key()),
            Some(vec![1]),
            "assignment success re-records the assigned zone"
        );
        destroy_worker_test_window(hwnd_h);
    }

    // Fix 4 (deferred last-zone persistence): rename/delete mutate the
    // in-memory sidecar immediately but must NOT touch disk until the
    // next successful full Save. The tests below seed memory directly
    // (existing pattern: a non-empty memory is preserved by
    // `ensure_last_zones_loaded`) and write that seed to the seam
    // sidecar explicitly, so "disk unchanged" assertions are meaningful.

    #[test]
    fn profile_rename_moves_last_zones_and_updates_sidecar() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let dir = unique_last_zones_dir("rename_deferred_save");
        inner.save_path = Some(dir.join("ScreenLayout.json"));
        reset_last_zones(&mut inner);
        inner.last_zones.record("Coding", r"c:\apps\a.exe", &[1, 2]);
        inner.last_zones.record("Coding", r"c:\apps\b.exe", &[3]);
        let sidecar = inner.last_zones_path();
        inner.last_zones.save_to(&sidecar);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ProfileRename {
                name: "Coding".into(),
                // Padded on purpose: the handler trims, and the last-zone
                // rename must use the trimmed name.
                new_name: "  AICoding  ".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(
            inner.last_zones.lookup("AICoding", r"c:\apps\a.exe"),
            Some(vec![1, 2]),
            "rename must move last-zone history to the new profile name in memory"
        );
        assert_eq!(
            inner.last_zones.lookup("AICoding", r"c:\apps\b.exe"),
            Some(vec![3])
        );
        assert_eq!(inner.last_zones.lookup("Coding", r"c:\apps\a.exe"), None);
        // Deferred: the sidecar on disk is UNCHANGED before Save.
        let text = std::fs::read_to_string(&sidecar).unwrap();
        assert!(
            text.contains("\"Coding\""),
            "sidecar must still contain the old name before Save: {text}"
        );
        assert!(
            !text.contains("\"AICoding\""),
            "sidecar must not contain the new name before Save: {text}"
        );
        // Full Save flushes the deferred rename.
        handle(CommandPayload::Save, &mut inner, &mut ctx).unwrap();
        let text = std::fs::read_to_string(&sidecar).unwrap();
        assert!(
            text.contains("\"AICoding\""),
            "sidecar must contain the new profile name after Save: {text}"
        );
        assert!(
            !text.contains("\"Coding\""),
            "sidecar must not contain the old profile name as a key after Save: {text}"
        );
        let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
        assert_eq!(
            loaded.lookup("AICoding", r"c:\apps\a.exe"),
            Some(vec![1, 2])
        );
        assert_eq!(loaded.lookup("AICoding", r"c:\apps\b.exe"), Some(vec![3]));
        assert_eq!(loaded.lookup("Coding", r"c:\apps\a.exe"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn profile_delete_purges_last_zones_and_updates_sidecar() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let dir = unique_last_zones_dir("delete_deferred_save");
        inner.save_path = Some(dir.join("ScreenLayout.json"));
        reset_last_zones(&mut inner);
        inner.last_zones.record("Coding", r"c:\apps\a.exe", &[1, 2]);
        let sidecar = inner.last_zones_path();
        inner.last_zones.save_to(&sidecar);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ProfileDelete {
                name: "Coding".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(
            inner.last_zones.lookup("Coding", r"c:\apps\a.exe"),
            None,
            "delete must purge last-zone history for the deleted profile in memory"
        );
        assert_eq!(inner.last_zones.total_entries(), 0);
        // Deferred: disk intact before Save.
        let text = std::fs::read_to_string(&sidecar).unwrap();
        assert!(
            text.contains("\"Coding\""),
            "sidecar must still contain the deleted profile before Save: {text}"
        );
        // Full Save flushes the deferred purge.
        handle(CommandPayload::Save, &mut inner, &mut ctx).unwrap();
        let text = std::fs::read_to_string(&sidecar).unwrap();
        assert!(
            !text.contains("\"Coding\""),
            "sidecar must not retain the deleted profile after Save: {text}"
        );
        let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
        assert_eq!(loaded.lookup("Coding", r"c:\apps\a.exe"), None);
        assert_eq!(loaded.total_entries(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_then_record_under_new_name_then_save_preserves_fresh_record() {
        let _guard = crate::engine::REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, queue, shutdown, mut cache) = setup();
        let dir = unique_last_zones_dir("rename_record_save");
        inner.save_path = Some(dir.join("ScreenLayout.json"));
        reset_last_zones(&mut inner);
        inner.last_zones.record("Coding", r"c:\apps\a.exe", &[1, 2]);
        let sidecar = inner.last_zones_path();
        inner.last_zones.save_to(&sidecar);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ProfileRename {
                name: "Coding".into(),
                new_name: "AICoding".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        // Fresh snap under the new name: lands in already-renamed memory
        // and must NOT persist while the rename persist is pending.
        let hwnd_h = create_worker_test_window(200, 200, 420, 320);
        let hwnd = hwnd_h.0 as isize;
        inner.record_last_zone("AICoding", hwnd, &[7]);
        assert_eq!(
            inner.last_zones.lookup("AICoding", &test_exe_key()),
            Some(vec![7]),
            "fresh record must land in memory under the new name"
        );
        let text = std::fs::read_to_string(&sidecar).unwrap();
        assert!(
            text.contains("\"Coding\"") && !text.contains("\"AICoding\""),
            "sidecar must be unchanged while pending: {text}"
        );
        destroy_worker_test_window(hwnd_h);
        // Save: fresh record preserved (no clobber), migrated keys present.
        handle(CommandPayload::Save, &mut inner, &mut ctx).unwrap();
        let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
        assert_eq!(
            loaded.lookup("AICoding", r"c:\apps\a.exe"),
            Some(vec![1, 2]),
            "migrated history must survive the save"
        );
        assert_eq!(
            loaded.lookup("AICoding", &test_exe_key()),
            Some(vec![7]),
            "fresh record under the new name must not be clobbered by the save"
        );
        assert_eq!(loaded.lookup("Coding", r"c:\apps\a.exe"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_then_revert_restores_last_zones_from_disk() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let dir = unique_last_zones_dir("rename_revert");
        inner.save_path = Some(dir.join("ScreenLayout.json"));
        reset_last_zones(&mut inner);
        inner.last_zones.record("Coding", r"c:\apps\a.exe", &[1, 2]);
        let sidecar = inner.last_zones_path();
        inner.last_zones.save_to(&sidecar);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ProfileRename {
                name: "Coding".into(),
                new_name: "AICoding".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(
            inner.last_zones.lookup("AICoding", r"c:\apps\a.exe"),
            Some(vec![1, 2])
        );
        handle(CommandPayload::Revert, &mut inner, &mut ctx).unwrap();
        assert_eq!(
            inner.last_zones.lookup("Coding", r"c:\apps\a.exe"),
            Some(vec![1, 2]),
            "revert must restore last-zone history under the old name from disk"
        );
        assert_eq!(inner.last_zones.lookup("AICoding", r"c:\apps\a.exe"), None);
        let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
        assert_eq!(loaded.lookup("Coding", r"c:\apps\a.exe"), Some(vec![1, 2]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_then_undo_then_save_leaves_no_orphan_sidecar_keys() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let dir = unique_last_zones_dir("rename_undo_save");
        inner.save_path = Some(dir.join("ScreenLayout.json"));
        reset_last_zones(&mut inner);
        inner.last_zones.record("Coding", r"c:\apps\a.exe", &[1, 2]);
        let sidecar = inner.last_zones_path();
        inner.last_zones.save_to(&sidecar);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ProfileRename {
                name: "Coding".into(),
                new_name: "AICoding".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        assert!(
            inner.draft.profiles.contains_key("Coding"),
            "undo must restore the old profile in the draft"
        );
        assert!(!inner.draft.profiles.contains_key("AICoding"));
        handle(CommandPayload::Save, &mut inner, &mut ctx).unwrap();
        let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
        assert!(
            loaded
                .map
                .keys()
                .all(|k| inner.draft.profiles.contains_key(k)),
            "sidecar keys must be a subset of saved profiles, got {:?}",
            loaded.map.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            loaded.lookup("AICoding", r"c:\apps\a.exe"),
            None,
            "no orphan new-name history may be persisted after undo+save"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_then_revert_restores_last_zones_from_disk() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let dir = unique_last_zones_dir("delete_revert");
        inner.save_path = Some(dir.join("ScreenLayout.json"));
        reset_last_zones(&mut inner);
        inner.last_zones.record("Coding", r"c:\apps\a.exe", &[1, 2]);
        let sidecar = inner.last_zones_path();
        inner.last_zones.save_to(&sidecar);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ProfileDelete {
                name: "Coding".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(inner.last_zones.lookup("Coding", r"c:\apps\a.exe"), None);
        handle(CommandPayload::Revert, &mut inner, &mut ctx).unwrap();
        assert_eq!(
            inner.last_zones.lookup("Coding", r"c:\apps\a.exe"),
            Some(vec![1, 2]),
            "revert must restore purged history from the untouched disk sidecar"
        );
        let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
        assert_eq!(loaded.lookup("Coding", r"c:\apps\a.exe"), Some(vec![1, 2]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_with_no_pending_persists_immediately() {
        let _guard = crate::engine::REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (mut inner, _queue, _shutdown, _cache) = setup();
        let dir = unique_last_zones_dir("record_immediate");
        inner.save_path = Some(dir.join("ScreenLayout.json"));
        reset_last_zones(&mut inner);
        let hwnd_h = create_worker_test_window(200, 200, 420, 320);
        let hwnd = hwnd_h.0 as isize;
        inner.record_last_zone("Coding", hwnd, &[4]);
        destroy_worker_test_window(hwnd_h);
        // No Save involved: the sidecar must already hold the record.
        let sidecar = inner.last_zones_path();
        let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
        assert_eq!(
            loaded.lookup("Coding", &test_exe_key()),
            Some(vec![4]),
            "a record with no pending rename/delete must persist immediately"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_failure_retains_pending_and_later_save_persists() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let dir = unique_last_zones_dir("save_failure_pending");
        let config_path = dir.join("ScreenLayout.json");
        inner.save_path = Some(config_path.clone());
        reset_last_zones(&mut inner);
        inner.last_zones.record("Coding", r"c:\apps\a.exe", &[1, 2]);
        let sidecar = inner.last_zones_path();
        inner.last_zones.save_to(&sidecar);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ProfileRename {
                name: "Coding".into(),
                new_name: "AICoding".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        // Point the seam at a nonexistent directory: the config write
        // fails, so the deferred sidecar persist must be retained.
        let missing = dir.join("missing_subdir").join("ScreenLayout.json");
        inner.save_path = Some(missing);
        assert!(
            handle(CommandPayload::Save, &mut inner, &mut ctx).is_err(),
            "save into a missing directory must fail"
        );
        let text = std::fs::read_to_string(&sidecar).unwrap();
        assert!(
            text.contains("\"Coding\"") && !text.contains("\"AICoding\""),
            "failed save must leave the sidecar unchanged: {text}"
        );
        assert_eq!(
            inner.last_zones.lookup("AICoding", r"c:\apps\a.exe"),
            Some(vec![1, 2]),
            "in-memory rename must survive the failed save"
        );
        // Restore the seam: the retained pending persist now flushes.
        inner.save_path = Some(config_path);
        handle(CommandPayload::Save, &mut inner, &mut ctx).unwrap();
        let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
        assert_eq!(
            loaded.lookup("AICoding", r"c:\apps\a.exe"),
            Some(vec![1, 2]),
            "later successful save must persist the retained pending rename"
        );
        assert_eq!(loaded.lookup("Coding", r"c:\apps\a.exe"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_save_does_not_flush_pending_last_zones() {
        let (mut inner, queue, shutdown, mut cache) = setup();
        let dir = unique_last_zones_dir("partial_save_pending");
        inner.save_path = Some(dir.join("ScreenLayout.json"));
        reset_last_zones(&mut inner);
        inner.last_zones.record("Coding", r"c:\apps\a.exe", &[1, 2]);
        let sidecar = inner.last_zones_path();
        inner.last_zones.save_to(&sidecar);
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        handle(
            CommandPayload::ProfileRename {
                name: "Coding".into(),
                new_name: "AICoding".into(),
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        // Partial save: must neither persist the renamed memory nor
        // clear the pending flag.
        inner.save_custom_apps_only().unwrap();
        let text = std::fs::read_to_string(&sidecar).unwrap();
        assert!(
            text.contains("\"Coding\"") && !text.contains("\"AICoding\""),
            "partial save must leave the sidecar unchanged: {text}"
        );
        // Full Save flushes (proves pending survived the partial save:
        // with pending cleared, reconcile would find nothing to drop
        // and the sidecar would stay under the old name).
        handle(CommandPayload::Save, &mut inner, &mut ctx).unwrap();
        let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
        assert_eq!(
            loaded.lookup("AICoding", r"c:\apps\a.exe"),
            Some(vec![1, 2]),
            "full save after a partial save must flush the pending rename"
        );
        assert_eq!(loaded.lookup("Coding", r"c:\apps\a.exe"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
