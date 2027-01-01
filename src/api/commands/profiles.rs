//! Profile CRUD, apply/launch/preview, and save/revert/enable commands.

use super::{
    bad_request, enable_and_reapply, guard_dirty, inactive_result, not_found, ok,
    reconcile_live_docks_for_config, sync_native_after_draft_restore, CommandContext,
};
use crate::api::dto::{ApplyIntent, ApplyResultDto, PreviewDto, ZoneOutcomeDto, ZoneOutcomeStatus};
use crate::api::state::Inner;
use crate::api::ApiError;
use crate::core::config::Profile;
use serde_json::{json, Value};

/// Map an engine failure to its wire status. Kept as a pure function so every
/// edge case in Decision 7 is pinned down by a test.
pub(super) fn outcome_status(failure: crate::platform::win32::ZoneFailure) -> ZoneOutcomeStatus {
    use crate::platform::win32::ZoneFailure;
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
pub(super) fn apply_profile(
    inner: &mut Inner,
    name: &str,
    launch: bool,
) -> Result<ApplyResultDto, ApiError> {
    if !inner.draft.profiles.contains_key(name) {
        return Err(not_found("profile"));
    }
    let mut cfg = inner.draft.clone();
    cfg.active_profile = name.to_string();
    let area = match inner.effective_work_area_for_tiling() {
        Ok(area) => area,
        Err(reason) => {
            inner.dock_runtime.deferred_tiling_op =
                Some(crate::api::dock::DeferredTilingOp::ApplyProfile {
                    name: name.to_string(),
                    launch,
                });
            inner.log("warn", format!("Deferred profile apply ({name}): {reason}"));
            return Err(bad_request(format!("tiling deferred: {reason}")));
        }
    };
    let zones = crate::core::engine_core::compute_zones(cfg.active(), area);
    // One process snapshot for the whole profile — resolution is per zone but
    // enumeration is not (Decision 5). The snapshot is mutable: when a zone
    // launches an app, its resolved path is added so later zones targeting the
    // same exe/path see it as running and do not spawn a duplicate (Finding 1).
    let mut running_paths = crate::platform::apps::running_process_image_paths();
    let intent = if launch {
        ApplyIntent::LaunchArrange
    } else {
        ApplyIntent::Apply
    };

    let mut outcomes = Vec::new();
    for z in &cfg.active().zones {
        let Some(rect) = crate::core::engine_core::zone_by_id(&zones, z.id) else {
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
        let execution = crate::platform::win32::execute_zone_with_mutable_context(
            z,
            rect,
            &cfg,
            launch,
            &mut running_paths,
            inner.dock_ownership.protected_hwnds(),
            &mut inner.unsnap_cache,
        );
        let status = match &execution {
            crate::platform::win32::ZoneExecution::Snapped { launched, .. } => {
                if *launched {
                    ZoneOutcomeStatus::LaunchedAndSnapped
                } else {
                    ZoneOutcomeStatus::Snapped
                }
            }
            crate::platform::win32::ZoneExecution::Failed { failure, .. } => {
                outcome_status(*failure)
            }
        };
        // Last-known-zone memory: record per-zone successes under the
        // applied profile name (the window's actual exe via pid).
        if let crate::platform::win32::ZoneExecution::Snapped { hwnd, .. } = &execution {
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

/// Execute a previously deferred profile apply (`Apply` or `LaunchArrange`) once
/// dock relayout settles and safe effective work area is restored, preserving the
/// original operation's full semantics (launch flag, `applied_profile`, `last_apply`,
/// `record_last_zone`, and tray menu refresh).
pub(crate) fn execute_deferred_profile_apply(
    inner: &mut Inner,
    notifier: &crate::platform::native::NativeNotifier,
    name: &str,
    launch: bool,
) -> bool {
    if !inner.layout_enabled {
        return false;
    }
    match apply_profile(inner, name, launch) {
        Ok(_) => {
            notifier.rebuild_menu(inner.tray_menu_state());
            true
        }
        Err(e) => {
            inner.log(
                "error",
                format!("deferred apply profile {name} failed: {e}"),
            );
            false
        }
    }
}

pub(super) fn profiles_list(inner: &Inner) -> Result<Value, ApiError> {
    let rows: Vec<_> = inner
        .draft
        .profiles
        .values()
        .map(|p| {
            crate::api::dto::ProfileSummary::new(p, &inner.applied_profile, &inner.selected_profile)
        })
        .collect();
    serde_json::to_value(rows).map_err(|e| ApiError::Internal(e.to_string()))
}

pub(super) fn profile_create(
    name: String,
    discard_dirty: bool,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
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
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    inner.log("info", format!("Created profile {name}"));
    Ok(json!({ "name": name }))
}

pub(super) fn profile_rename(
    name: String,
    new_name: String,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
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
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    // F5: the profile_switch key embeds the profile name, so a
    // rename must re-register the combined map.
    ctx.notifier
        .reregister_hotkeys(&inner.live_hotkey_bindings());
    inner.log("info", format!("Renamed profile {name} to {new_name}"));
    ok()
}

pub(super) fn profile_delete(
    name: String,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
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
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    // F5: the deleted profile's switch binding must leave the
    // combined map.
    ctx.notifier
        .reregister_hotkeys(&inner.live_hotkey_bindings());
    inner.log("info", format!("Deleted profile {name}"));
    ok()
}

pub(super) fn profile_duplicate(
    name: String,
    new_name: String,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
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
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    ctx.notifier
        .reregister_hotkeys(&inner.live_hotkey_bindings());
    inner.log("info", format!("Duplicated profile {name} as {new_name}"));
    ok()
}

pub(super) fn profile_load(
    name: String,
    discard_dirty: bool,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    guard_dirty(inner, discard_dirty)?;
    if !inner.draft.profiles.contains_key(&name) {
        return Err(not_found("profile"));
    }
    // Rail: load the target profile's zones into the draft for editing.
    inner.draft.active_profile = name.clone();
    inner.selected_profile = name.clone();
    inner.push_history();
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    inner.log("info", format!("Loaded profile {name} into draft"));
    ok()
}

pub(super) fn profile_select(
    name: String,
    discard_dirty: bool,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    guard_dirty(inner, discard_dirty)?;
    if !inner.draft.profiles.contains_key(&name) {
        return Err(not_found("profile"));
    }
    // Home: selection only — no draft change, no apply (D6).
    inner.selected_profile = name.clone();
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    inner.log("info", format!("Selected profile {name}"));
    ok()
}

pub(super) fn profile_apply(
    name: String,
    discard_dirty: bool,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    guard_dirty(inner, discard_dirty)?;
    if !inner.draft.profiles.contains_key(&name) {
        inner.log(
            "error",
            format!("apply profile {name} failed: profile not found"),
        );
        return Err(not_found("profile"));
    }
    if !inner.layout_enabled {
        // D6: tray select-only while disabled (D4 suspends automation).
        inner.selected_profile = name.clone();
        ctx.notifier.rebuild_menu(inner.tray_menu_state());
        inner.log("info", format!("Selected profile {name} (layout disabled)"));
        inner.record_apply_inactive();
        return Ok(inactive_result(inner));
    }
    // Worker-level apply failures (tray replies are dropped
    // native-side) land in the snapshot log Console channel
    // (Task 4.3-C); per-zone failures already surface via
    // last_apply + bridge toast (Task 4.1).
    let next_dock = inner.draft.dock.clone();
    super::validate_dock_for_apply(&next_dock)?;
    inner.selected_profile = name.clone();
    reconcile_live_docks_for_config(
        inner,
        &ctx.notifier,
        &ctx.shutdown,
        &next_dock,
        false,
        std::time::Instant::now(),
        true,
    );
    let result = match apply_profile(inner, &name, false) {
        Ok(result) => result,
        Err(e) => {
            inner.log("error", format!("apply profile {name} failed: {e}"));
            return Err(e);
        }
    };
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    serde_json::to_value(result).map_err(|e| ApiError::Internal(e.to_string()))
}

pub(super) fn save(inner: &mut Inner, ctx: &mut CommandContext<'_>) -> Result<Value, ApiError> {
    inner.save().map_err(ApiError::Internal)?;
    ctx.notifier
        .reregister_hotkeys(&inner.live_hotkey_bindings());
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    inner.log("info", "Saved configuration");
    ok()
}

pub(super) fn apply(
    discard_dirty: bool,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    guard_dirty(inner, discard_dirty)?;
    if !inner.layout_enabled {
        inner.record_apply_inactive();
        return Ok(inactive_result(inner));
    }
    let next_dock = inner.draft.dock.clone();
    super::validate_dock_for_apply(&next_dock)?;
    reconcile_live_docks_for_config(
        inner,
        &ctx.notifier,
        &ctx.shutdown,
        &next_dock,
        false,
        std::time::Instant::now(),
        true,
    );
    let name = inner.selected_profile.clone();
    let result = apply_profile(inner, &name, false)?;
    // Apply changes the applied dimension; refresh the tray checkmark
    // and header so they never lag behind authoritative state.
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    serde_json::to_value(result).map_err(|e| ApiError::Internal(e.to_string()))
}

pub(super) fn launch_arrange(
    discard_dirty: bool,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    guard_dirty(inner, discard_dirty)?;
    if !inner.layout_enabled {
        inner.record_apply_inactive();
        return Ok(inactive_result(inner));
    }
    let next_dock = inner.draft.dock.clone();
    super::validate_dock_for_apply(&next_dock)?;
    reconcile_live_docks_for_config(
        inner,
        &ctx.notifier,
        &ctx.shutdown,
        &next_dock,
        true,
        std::time::Instant::now(),
        true,
    );
    let name = inner.selected_profile.clone();
    let result = apply_profile(inner, &name, true)?;
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    serde_json::to_value(result).map_err(|e| ApiError::Internal(e.to_string()))
}

pub(super) fn preview(inner: &Inner) -> Result<Value, ApiError> {
    // D5: inspect the steps without executing anything.
    let name = inner.selected_profile.clone();
    let mut cfg = inner.draft.clone();
    cfg.active_profile = name.clone();
    let area = inner
        .effective_work_area_for_tiling()
        .map_err(|reason| bad_request(format!("tiling deferred: {reason}")))?;
    let zones = crate::core::engine_core::compute_zones(cfg.active(), area);
    let mut steps: Vec<String> = Vec::new();
    let mut placements: Vec<crate::api::dto::PreviewPlacement> = Vec::new();
    for z in cfg.active().zones.iter() {
        let r = crate::core::engine_core::zone_by_id(&zones, z.id)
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
        placements.push(crate::api::dto::PreviewPlacement {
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
    serde_json::to_value(dto).map_err(|e| ApiError::Internal(e.to_string()))
}

pub(super) fn revert(inner: &mut Inner, ctx: &mut CommandContext<'_>) -> Result<Value, ApiError> {
    inner.revert_draft();
    crate::core::config::refresh_loaded_settings(&inner.draft.settings);
    // N2: re-sync native state exactly like Reload.
    sync_native_after_draft_restore(inner, &ctx.notifier);
    inner.log("info", "Reverted draft to saved state");
    ok()
}

pub(super) fn disable(inner: &mut Inner, ctx: &mut CommandContext<'_>) -> Result<Value, ApiError> {
    inner.layout_enabled = false;
    ctx.notifier.set_toggle_label(false);
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    // Snap assist must never survive a layout disable.
    ctx.notifier.hide_snap_assist();
    inner.log("info", "Layout disabled (runtime only)");
    ok()
}

pub(super) fn enable(inner: &mut Inner, ctx: &mut CommandContext<'_>) -> Result<Value, ApiError> {
    enable_and_reapply(inner, ctx);
    ok()
}
