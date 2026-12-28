//! Settings, app options, autostart, hotkeys, logs, and app library commands.

use super::{bad_request, not_found, ok, CommandContext};
use crate::api::dto::{AppOptionsDto, SettingsDto};
use crate::api::state::Inner;
use crate::api::ApiError;
use crate::platform::apps::{self, AppEntry};
use crate::platform::system::validate_binding;
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Instant;

/// TTL for the installed-apps enumeration cache. Deliberately longer than
/// the running-apps TTL (the `running_apps_ttl_secs` setting, 2s by
/// default): the installed set changes only on install/uninstall, while
/// running processes change constantly. 60s keeps window reopen instant
/// (the enumeration itself takes seconds) while bounding staleness —
/// a newly installed app appears in the list within a minute.
pub(super) const INSTALLED_APPS_TTL_SECS: u64 = 60;

/// Whether the installed-apps cache may be served for `cap`: present, not
/// expired, and enumerated with the same app-list cap. The cap is part of
/// the validity key because enumeration applies it and SettingsApply
/// refreshes `loaded_settings` live — a cap change must re-enumerate
/// instead of serving the stale-capped list until expiry. Pure so the
/// hit/miss/expiry decision is testable without enumerating anything.
pub(super) fn installed_cache_fresh(
    cached: &Option<(Instant, usize, Vec<AppEntry>)>,
    cap: usize,
) -> bool {
    cached.as_ref().is_some_and(|(at, cached_cap, _)| {
        *cached_cap == cap && at.elapsed() < std::time::Duration::from_secs(INSTALLED_APPS_TTL_SECS)
    })
}

/// Normalised comparison key for Windows paths (Task F9): trimmed,
/// forward slashes folded to backslashes, lowercased.
pub(super) fn normalize_path_key(path: &str) -> String {
    path.trim().replace('/', "\\").to_lowercase()
}

/// Validate a custom library entry (Task F9): extension must be
/// exe/lnk/bat/cmd (case-insensitive), the file must exist, and the
/// name falls back to the file stem when blank.
fn validate_custom_app(name: &str, path: &str) -> Result<crate::core::config::CustomApp, ApiError> {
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
    Ok(crate::core::config::CustomApp {
        name,
        path: path.to_string(),
    })
}

/// Map an autostart registry failure to the API error the UI surfaces. Kept as
/// a pure function so the mapping is testable without touching the registry.
pub(super) fn autostart_api_error(message: String) -> ApiError {
    ApiError::Internal(message)
}

/// Convert a settings DTO into the authoritative config and repair any
/// out-of-range values. Infallible by design — validation clamps rather than
/// rejects, so a crafted PUT can never poison the editor.
fn apply_settings_dto(inner: &mut Inner, settings: crate::api::dto::SettingsDto) {
    let mut settings: crate::core::config::Settings = settings.into();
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
            if !crate::core::config::validate_app_shortstroke(key) {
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
    options: crate::api::dto::AppOptionsDto,
) -> Result<(), ApiError> {
    validate_app_shortcuts(&options.app_shortcuts)?;
    // Only touch the registry when the value actually changes — avoids a
    // redundant HKCU write on every Settings save (R-01). A registry failure is
    // surfaced to the UI as an Internal error instead of a false success.
    if inner.draft.auto_start != options.auto_start {
        crate::platform::autostart::set_auto_start(options.auto_start)
            .map_err(autostart_api_error)?;
    }
    apply_options_fields(inner, options);
    Ok(())
}

/// Write the draft-level option fields only (no registry access, infallible).
/// `SettingsApply` uses this plus [`commit_autostart`] so the registry write
/// can be deferred until after the disk persist succeeds.
fn apply_options_fields(inner: &mut Inner, options: crate::api::dto::AppOptionsDto) {
    inner.draft.auto_start = options.auto_start;
    inner.draft.close_action = options.close_action;
    inner.draft.app_shortcuts = options.app_shortcuts;
}

/// Whether the registry must be written to reach the target autostart state.
/// Pure so the commit decision is testable without touching the registry.
pub(super) fn autostart_needs_write(registered: bool, target: bool) -> bool {
    registered != target
}

/// Commit the autostart preference to the registry, comparing against the
/// *registered* truth rather than the draft. That makes a retry converge
/// after a partial failure (save succeeded but the registry write failed, or
/// an external change flipped the registry): the next call re-derives the
/// write from reality instead of assuming draft == registry.
fn commit_autostart(target: bool) -> Result<(), ApiError> {
    if autostart_needs_write(crate::platform::autostart::is_auto_start(), target) {
        crate::platform::autostart::set_auto_start(target).map_err(autostart_api_error)?;
    }
    Ok(())
}

pub(super) fn apps_list(
    source: String,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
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
        let cap = crate::core::config::loaded_settings().app_list_cap;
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
            dtos.push(crate::api::dto::AppEntryDto {
                id: format!("custom:{}", ca.path),
                label: ca.name.clone(),
                exe,
                path: ca.path.clone(),
            });
        }
    }
    serde_json::to_value(dtos).map_err(|e| ApiError::Internal(e.to_string()))
}

pub(super) fn custom_app_add(
    name: String,
    path: String,
    inner: &mut Inner,
) -> Result<Value, ApiError> {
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

pub(super) fn custom_app_remove(path: String, inner: &mut Inner) -> Result<Value, ApiError> {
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

pub(super) fn settings_get(inner: &Inner) -> Result<Value, ApiError> {
    let dto = crate::api::dto::SettingsDto::from(&inner.draft.settings);
    serde_json::to_value(dto).map_err(|e| ApiError::Internal(e.to_string()))
}

pub(super) fn settings_set(
    settings: SettingsDto,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    apply_settings_dto(inner, settings);
    // No save on this path, so refresh the free-function settings
    // snapshot explicitly: app enumeration reads app-list cap /
    // min-window from it and must see the new values immediately.
    // (`SettingsApply` gets this via `save()` instead.)
    crate::core::config::refresh_loaded_settings(&inner.draft.settings);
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

pub(super) fn app_options_set(
    options: AppOptionsDto,
    inner: &mut Inner,
) -> Result<Value, ApiError> {
    apply_options_dto(inner, options)?;
    inner.push_history();
    inner.log("info", "Application options updated");
    ok()
}

pub(super) fn settings_apply(
    settings: SettingsDto,
    options: AppOptionsDto,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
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
    crate::core::config::refresh_loaded_settings(&inner.draft.settings);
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
            .reregister_hotkeys(&crate::platform::system::combined_bindings(&inner.draft));
    }
    inner.log("info", "Settings and application options updated");
    ok()
}

pub(super) fn hotkeys_get(inner: &Inner) -> Result<Value, ApiError> {
    let rows: Vec<crate::api::dto::HotkeyDto> = inner
        .draft
        .hotkeys
        .iter()
        .map(|(name, binding)| crate::api::dto::HotkeyDto {
            name: name.clone(),
            binding: binding.clone(),
        })
        .collect();
    serde_json::to_value(rows).map_err(|e| ApiError::Internal(e.to_string()))
}

pub(super) fn hotkeys_set(
    hotkeys: BTreeMap<String, String>,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    {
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
            .reregister_hotkeys(&crate::platform::system::combined_bindings(&inner.draft));
        inner.log("info", "Hotkeys updated");
        ok()
    }
    // Capture-time registration suspend/resume (Task F11/D1): no
    // draft/config mutation, no history — only the live OS-level
    // registrations change, via the same native-thread path as
    // HotkeysSet. The Finished ack bumps the sequence and
    // republishes failures for both directions.
}

pub(super) fn hotkeys_suspend(ctx: &mut CommandContext<'_>) -> Result<Value, ApiError> {
    ctx.notifier.reregister_hotkeys(&BTreeMap::new());
    ok()
}

pub(super) fn hotkeys_resume(
    inner: &Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    // STRICT (F5): resume re-registers the combined global +
    // profile-switch map, never the global map alone — a capture
    // suspend must not silently drop profile hotkeys.
    ctx.notifier
        .reregister_hotkeys(&crate::platform::system::combined_bindings(&inner.draft));
    ok()
}

pub(super) fn set_profile_hotkey(
    name: String,
    binding: String,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    // F5: one profile's switch hotkey. Unknown profile →
    // not_found; invalid grammar → bad_request (validated via
    // the same classifier registration uses); empty = clear.
    if !inner.draft.profiles.contains_key(&name) {
        return Err(not_found("profile"));
    }
    let binding = binding.trim().to_string();
    if !binding.is_empty() {
        let key = format!("profile_switch:{name}");
        match crate::platform::system::classify_binding(&key, &binding) {
            crate::platform::system::BindingClass::Register(..) => {}
            crate::platform::system::BindingClass::Failure(entry) => {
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
        .reregister_hotkeys(&crate::platform::system::combined_bindings(&inner.draft));
    if binding.is_empty() {
        inner.log("info", format!("Cleared hotkey for profile {name}"));
    } else {
        inner.log("info", format!("Set hotkey {binding} for profile {name}"));
    }
    ok()
}

pub(super) fn logs_get(since: u64, inner: &Inner) -> Result<Value, ApiError> {
    let rows = inner.logs_since(since);
    serde_json::to_value(rows).map_err(|e| ApiError::Internal(e.to_string()))
}
