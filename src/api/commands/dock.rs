//! Dock configuration, runtime toggle, manual attachment, and hotkey commands (Layer 3).
//!
//! Preserves strict separation between:
//! - **Draft** (`inner.draft.dock`): edited by `DockSettingsSet`, `DockSlotCreate`,
//!   `DockSlotPatch`, `DockSlotDelete`, `DockSlotReorder` (never mutates live docks).
//! - **Saved** (disk / `last_saved_json`): updated only by `Save` (full draft) or
//!   partial hotkey/geometry saves (`save_hotkey_bindings_only`, `save_dock_geometry_only`).
//! - **Applied** (`dock_runtime.applied_dock_global` / `applied_dock_slots`): updated only
//!   via explicit `DockApply` / `Apply` / `Reload` (`stage_epoch = true`).
//! - **Live runtime overrides** (`runtime_enabled_override` / `runtime_slot_enabled_overrides`):
//!   mutated by `DockToggleAll` and `DockToggleSlot` (shared by GUI, tray, and hotkeys)
//!   with `stage_epoch = false`, never mutating Draft, Saved, or Applied.

use super::{
    bad_request, claim_and_attach_dock_identity, dispatch_dock_move_prod, dock_slot_matches_window,
    not_found, ok, reconcile_live_docks_for_config, scan_existing_windows_for_dock_detailed,
    settings, CommandContext, DockScanSlotOutcome,
};
use crate::api::state::Inner;
use crate::api::ApiError;
use crate::core::config::{DockSizeUnit, DockSlotConfig, DockTargetSpec};
use crate::core::contracts::dto::{DockSlotPatchDto, DockWindowCandidateDto, WindowIdentityDto};
use crate::platform::native::{NativeNotifier, ShutdownHandle};
use crate::platform::win32::{
    enumerate_live_dock_candidates, verify_window_identity_detailed, IdentityVerification,
    WindowIdentity,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Instant;

fn sanitize_slot_bounds(slot: &mut DockSlotConfig) {
    slot.min_size_px = slot.min_size_px.clamp(120, 1200);
    slot.max_size_px = slot.max_size_px.clamp(slot.min_size_px, 1600);
    slot.gap_px = slot.gap_px.clamp(0, 32);
    if !slot.size_value.is_finite() {
        slot.size_value = match slot.size_unit {
            DockSizeUnit::Px => 360.0,
            DockSizeUnit::Percent => 22.0,
        };
    }
    match slot.size_unit {
        DockSizeUnit::Px => {
            slot.size_value = slot
                .size_value
                .clamp(slot.min_size_px as f32, slot.max_size_px as f32);
        }
        DockSizeUnit::Percent => {
            slot.size_value = slot.size_value.clamp(5.0, 60.0);
        }
    }
}

fn generate_unique_slot_id(inner: &Inner) -> String {
    let mut used: HashSet<String> = inner
        .draft
        .dock
        .slots
        .iter()
        .map(|s| s.id.clone())
        .collect();
    used.extend(inner.saved_dock_slot_ids());
    used.extend(inner.dock_runtime.applied_dock_slots.keys().cloned());
    used.extend(inner.dock_runtime.slots.keys().cloned());
    let mut n = 1usize;
    loop {
        let candidate = format!("slot-{n}");
        if !used.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

fn dock_target_is_empty(t: &DockTargetSpec) -> bool {
    t.exe_path.trim().is_empty()
        && t.class_name.as_deref().is_none_or(|s| s.trim().is_empty())
        && t.title_contains
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
}

pub(super) fn dock_settings_set(
    enabled: bool,
    auto_retile_on_dock_change: bool,
    restore_on_exit: bool,
    drag_undock_threshold_px: i32,
    inner: &mut Inner,
) -> Result<Value, ApiError> {
    inner.draft.dock.enabled = enabled;
    inner.draft.dock.auto_retile_on_dock_change = auto_retile_on_dock_change;
    inner.draft.dock.restore_on_exit = restore_on_exit;
    inner.draft.dock.drag_undock_threshold_px = drag_undock_threshold_px.clamp(8, 200);
    inner.push_history();
    ok()
}

pub(super) fn dock_slot_create(
    mut slot: DockSlotConfig,
    inner: &mut Inner,
) -> Result<Value, ApiError> {
    if inner.draft.dock.slots.len() >= crate::core::config::MAX_DOCK_SLOTS {
        return Err(bad_request(format!(
            "maximum of {} dock slots reached",
            crate::core::config::MAX_DOCK_SLOTS
        )));
    }
    let trimmed = slot.id.trim().to_string();
    if trimmed.is_empty() {
        slot.id = generate_unique_slot_id(inner);
    } else {
        if inner.draft.dock.slots.iter().any(|s| s.id == trimmed) {
            return Err(bad_request(format!(
                "dock slot id '{trimmed}' already exists"
            )));
        }
        slot.id = trimmed;
    }
    if slot.name.trim().is_empty() {
        slot.name = format!("Dock {}", inner.draft.dock.slots.len() + 1);
    }
    sanitize_slot_bounds(&mut slot);
    let created = slot.clone();
    inner.draft.dock.slots.push(slot);
    inner.push_history();
    Ok(json!({ "ok": true, "slot": created }))
}

pub(super) fn dock_slot_patch(
    slot_id: String,
    expected_draft_rev: Option<u64>,
    patch: DockSlotPatchDto,
    inner: &mut Inner,
) -> Result<Value, ApiError> {
    if patch.touches_geometry() {
        if let Some(expected) = expected_draft_rev {
            if expected != inner.draft_rev() {
                return Err(bad_request(format!(
                    "stale_draft_rev: expected {expected}, current {}",
                    inner.draft_rev()
                )));
            }
        }
    }
    let Some(slot) = inner.draft.dock.slots.iter_mut().find(|s| s.id == slot_id) else {
        return Err(not_found("dock_slot"));
    };

    if let Some(v) = patch.name {
        slot.name = v;
    }
    if let Some(v) = patch.enabled {
        slot.enabled = v;
    }
    if let Some(v) = patch.side {
        slot.side = v;
    }
    if let Some(v) = patch.size_unit {
        slot.size_unit = v;
    }
    if let Some(v) = patch.size_value {
        slot.size_value = v;
    }
    if let Some(v) = patch.min_size_px {
        slot.min_size_px = v;
    }
    if let Some(v) = patch.max_size_px {
        slot.max_size_px = v;
    }
    if let Some(v) = patch.gap_px {
        slot.gap_px = v;
    }
    if let Some(v) = patch.reserve_space {
        slot.reserve_space = v;
    }
    if let Some(v) = patch.always_on_top {
        slot.always_on_top = v;
    }
    if let Some(v) = patch.allow_min_size_expand {
        slot.allow_min_size_expand = v;
    }
    if let Some(v) = patch.drag_to_undock {
        slot.drag_to_undock = v;
    }
    if let Some(v) = patch.learn_size_on_drag {
        slot.learn_size_on_drag = v;
    }
    if let Some(v) = patch.remember_floating_rect {
        slot.remember_floating_rect = v;
    }
    if patch.clear_saved_floating_rect {
        slot.saved_floating_rect = None;
    }
    if let Some(v) = patch.saved_floating_rect {
        slot.saved_floating_rect = Some(v);
    }
    if let Some(v) = patch.auto_reattach {
        slot.auto_reattach = v;
    }
    if let Some(v) = patch.auto_attach_on_startup {
        slot.auto_attach_on_startup = v;
    }
    if let Some(v) = patch.auto_launch_on_startup {
        slot.auto_launch_on_startup = v;
    }
    if let Some(t) = patch.target {
        if let Some(v) = t.exe_path {
            slot.target.exe_path = v;
        }
        if let Some(v) = t.launch_args {
            slot.target.launch_args = v;
        }
        if let Some(v) = t.working_dir {
            slot.target.working_dir = v;
        }
        if let Some(v) = t.title_contains {
            slot.target.title_contains = v;
        }
        if let Some(v) = t.class_name {
            slot.target.class_name = v;
        }
        if let Some(v) = t.launch_mode {
            slot.target.launch_mode = v;
        }
    }

    sanitize_slot_bounds(slot);
    let updated = slot.clone();
    inner.push_history();
    Ok(json!({ "ok": true, "slot": updated, "draft_rev": inner.draft_rev() }))
}

pub(super) fn dock_slot_delete(slot_id: String, inner: &mut Inner) -> Result<Value, ApiError> {
    let before = inner.draft.dock.slots.len();
    inner.draft.dock.slots.retain(|s| s.id != slot_id);
    if inner.draft.dock.slots.len() == before {
        return Err(not_found("dock_slot"));
    }
    // Note: intentionally do NOT remove `dock_toggle:<slot_id>` from Saved or live OS
    // registrations here — unsaved Draft slot deletions must not alter live hotkeys
    // until `Save` (which prunes orphaned `dock_toggle:*` keys and re-registers).
    inner.push_history();
    ok()
}

pub(super) fn dock_slot_reorder(
    slot_ids: Vec<String>,
    inner: &mut Inner,
) -> Result<Value, ApiError> {
    if slot_ids.len() != inner.draft.dock.slots.len() {
        return Err(bad_request(
            "slot_ids must contain every draft dock slot exactly once",
        ));
    }
    let mut seen = HashSet::with_capacity(slot_ids.len());
    let mut reordered = Vec::with_capacity(slot_ids.len());
    for id in &slot_ids {
        if !seen.insert(id.as_str()) {
            return Err(bad_request(format!("duplicate slot_id '{id}' in reorder")));
        }
        let Some(slot) = inner.draft.dock.slots.iter().find(|s| s.id == *id) else {
            return Err(not_found("dock_slot"));
        };
        reordered.push(slot.clone());
    }
    inner.draft.dock.slots = reordered;
    inner.push_history();
    ok()
}

pub(super) fn set_dock_slot_hotkey(
    slot_id: String,
    binding: String,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    // Anchored strictly to Saved slot IDs so registration (`live_hotkey_bindings`)
    // and persistence (`save_hotkey_bindings_only`) share one authoritative source.
    let allowed = inner.saved_dock_slot_ids();
    if !allowed.contains(&slot_id) {
        return Err(bad_request(
            "Save this dock slot before assigning a global hotkey",
        ));
    }
    let key = format!("dock_toggle:{slot_id}");
    let binding = binding.trim().to_string();
    if !binding.is_empty() {
        match crate::platform::system::classify_binding(&key, &binding) {
            crate::platform::system::BindingClass::Register(..) => {}
            crate::platform::system::BindingClass::Failure(entry) => {
                return Err(bad_request(format!("invalid dock hotkey: {entry}")));
            }
        }
        let canon = crate::core::contracts::hotkeys::canonical_binding_key(&binding);
        for (other_name, other_bind) in &inner.draft.hotkeys {
            if other_name != &key
                && !other_bind.trim().is_empty()
                && crate::core::contracts::hotkeys::canonical_binding_key(other_bind) == canon
            {
                return Err(bad_request(format!(
                    "hotkey '{binding}' is already assigned to '{other_name}'"
                )));
            }
        }
        for (prof_name, prof) in &inner.draft.profiles {
            if !prof.hotkey.trim().is_empty()
                && crate::core::contracts::hotkeys::canonical_binding_key(&prof.hotkey) == canon
            {
                return Err(bad_request(format!(
                    "hotkey '{binding}' is already assigned to profile '{prof_name}'"
                )));
            }
        }
        for (other_name, other_bind) in inner.live_hotkey_bindings() {
            if other_name != key
                && !other_bind.trim().is_empty()
                && crate::core::contracts::hotkeys::canonical_binding_key(&other_bind) == canon
            {
                return Err(bad_request(format!(
                    "hotkey '{binding}' is already assigned to '{other_name}'"
                )));
            }
        }
    }

    let prev = inner.draft.hotkeys.clone();
    if binding.is_empty() {
        inner.draft.hotkeys.remove(&key);
    } else {
        inner.draft.hotkeys.insert(key.clone(), binding.clone());
    }
    if let Err(e) = inner.save_hotkey_bindings_only() {
        inner.draft.hotkeys = prev;
        return Err(ApiError::Internal(e));
    }
    inner.push_history();
    ctx.notifier
        .reregister_hotkeys(&inner.live_hotkey_bindings());
    if binding.is_empty() {
        inner.log("info", format!("Cleared hotkey for dock slot {slot_id}"));
    } else {
        inner.log(
            "info",
            format!("Set hotkey {binding} for dock slot {slot_id}"),
        );
    }
    ok()
}

pub(super) fn dock_apply(
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    let next_dock = inner.draft.dock.clone();
    if let Err(e) = next_dock.validate_strict() {
        return Err(bad_request(e.to_string()));
    }
    // Explicit Apply clears runtime-only toggle overrides and stages a new Apply epoch.
    inner.dock_runtime.clear_runtime_overrides();
    reconcile_live_docks_for_config(
        inner,
        &ctx.notifier,
        &ctx.shutdown,
        &next_dock,
        false,
        Instant::now(),
        true,
    );
    ctx.notifier
        .reregister_hotkeys(&inner.live_hotkey_bindings());
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    inner.log("info", "Applied dock configuration");
    ok()
}

/// Shared runtime-only global dock toggle (GUI, tray, and `dock_toggle_all` hotkey).
/// Never mutates Draft, Saved, or Applied configuration and never creates an Apply epoch.
pub(super) fn toggle_all_docks(
    enabled: Option<bool>,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    let current = inner.effective_runtime_dock_config().enabled;
    let next = enabled.unwrap_or(!current);
    inner.dock_runtime.runtime_enabled_override = Some(next);
    if !next {
        // Drop queued busy-claim retries immediately when docking is toggled off.
        inner.dock_runtime.busy_claims.clear();
    } else {
        // Global toggle-on cancels conflicting pending removals for all docks.
        inner.dock_runtime.pending_apply_removals.clear();
    }
    let eff = inner.matching_dock_config();
    reconcile_live_docks_for_config(
        inner,
        &ctx.notifier,
        &ctx.shutdown,
        &eff,
        false,
        Instant::now(),
        false,
    );
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    inner.log(
        "info",
        if next {
            "Docking enabled (runtime override)"
        } else {
            "Docking disabled (runtime override)"
        },
    );
    Ok(json!({ "ok": true, "effective_enabled": next }))
}

/// Shared runtime-only per-slot dock toggle (GUI, tray `dock:<id>`, and `dock_toggle:<id>` hotkey).
/// Never mutates Draft, Saved, or Applied configuration and never creates an Apply epoch.
pub(super) fn toggle_dock_slot(
    slot_id: String,
    enabled: Option<bool>,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    let Some(base_slot) = inner
        .dock_runtime
        .applied_dock_slots
        .get(&slot_id)
        .cloned()
        .or_else(|| {
            inner
                .dock_runtime
                .pending_apply_slots
                .get(&slot_id)
                .map(|p| p.config.clone())
        })
    else {
        return Err(not_found("applied_dock_slot"));
    };
    let current = inner
        .dock_runtime
        .runtime_slot_enabled_overrides
        .get(&slot_id)
        .copied()
        .unwrap_or(base_slot.enabled);
    let next = enabled.unwrap_or(!current);
    inner
        .dock_runtime
        .runtime_slot_enabled_overrides
        .insert(slot_id.clone(), next);
    if let Some(rt) = inner.dock_runtime.slots.get_mut(&slot_id) {
        rt.auto_reattach_suppressed = !next;
        if next {
            rt.last_error = None;
            rt.ambiguous_candidates.clear();
            rt.ambiguous_slot_config = None;
        }
    }
    if !next {
        inner
            .dock_runtime
            .busy_claims
            .retain(|b| b.slot_id != slot_id);
        inner.dock_runtime.pending_apply_slots.remove(&slot_id);
        if let Some(rt) = inner.dock_runtime.slots.get_mut(&slot_id) {
            rt.startup_match_deadline = None;
            rt.ambiguous_candidates.clear();
            rt.ambiguous_slot_config = None;
            rt.pending_manual_attach = None;
        }
    } else {
        inner.dock_runtime.pending_apply_removals.remove(&slot_id);
    }
    let eff = inner.matching_dock_config();
    reconcile_live_docks_for_config(
        inner,
        &ctx.notifier,
        &ctx.shutdown,
        &eff,
        false,
        Instant::now(),
        false,
    );
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    inner.log(
        "info",
        format!(
            "Dock slot {slot_id} {} (runtime override)",
            if next { "enabled" } else { "disabled" }
        ),
    );
    Ok(json!({
        "ok": true,
        "slot_id": slot_id,
        "effective_enabled": eff.enabled && next
    }))
}

pub(super) fn dock_retry_slot(
    slot_id: String,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    let match_cfg = inner.matching_dock_config();
    if !match_cfg.enabled {
        return Err(bad_request("Docking is currently disabled"));
    }
    let Some(slot_cfg) = match_cfg
        .slots
        .iter()
        .find(|s| s.id == slot_id && s.enabled)
        .cloned()
    else {
        return Err(not_found("enabled_dock_slot"));
    };
    if let Some(rt) = inner.dock_runtime.slots.get(&slot_id) {
        if rt.attached_hwnd().is_some() {
            return ok();
        }
        if rt.status == crate::api::dock::DockSlotStatus::Quarantined {
            return Err(bad_request(
                "Dock slot is quarantined while awaiting unresponsive window settlement",
            ));
        }
    }
    let raw = inner.raw_work_area();
    let _ = inner.dock_runtime.ensure_slot_and_request(&slot_cfg, raw);
    if let Some(rt) = inner.dock_runtime.slots.get_mut(&slot_id) {
        rt.auto_reattach_suppressed = false;
        rt.last_error = None;
        rt.ambiguous_candidates.clear();
        rt.ambiguous_slot_config = None;
        rt.pending_manual_attach = None;
        rt.status = crate::api::dock::DockSlotStatus::Watching;
    }
    inner.dock_runtime.mark_native_sync_dirty();
    inner.dock_runtime.mark_sse_state_dirty();

    let now = Instant::now();
    let outcomes = scan_existing_windows_for_dock_detailed(
        inner,
        &ctx.notifier,
        &ctx.shutdown,
        &match_cfg,
        Some(&slot_id),
        now,
        true,
    );
    let outcome = outcomes
        .get(&slot_id)
        .copied()
        .unwrap_or(DockScanSlotOutcome::NoMatch);
    if outcome == DockScanSlotOutcome::NoMatch && slot_cfg.auto_launch_on_startup {
        match crate::platform::win32::launch_dock_target(&slot_cfg.target) {
            Ok(()) => {
                if let Some(rt) = inner.dock_runtime.slots.get_mut(&slot_id) {
                    rt.startup_match_deadline =
                        Some(now + crate::api::dock::STARTUP_MATCH_DEADLINE);
                }
                let _ = scan_existing_windows_for_dock_detailed(
                    inner,
                    &ctx.notifier,
                    &ctx.shutdown,
                    &match_cfg,
                    Some(&slot_id),
                    now,
                    true,
                );
            }
            Err(e) => {
                if let Some(rt) = inner.dock_runtime.slots.get_mut(&slot_id) {
                    rt.last_error = Some(e.clone());
                }
                return Err(bad_request(format!("launch failed: {e}")));
            }
        }
    }
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    ok()
}

pub(super) fn dock_release_slot(
    slot_id: String,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    let raw = inner.raw_work_area();
    let now = Instant::now();
    inner
        .dock_runtime
        .busy_claims
        .retain(|b| b.slot_id != slot_id);
    let attached_hwnd = if let Some(rt) = inner.dock_runtime.slots.get_mut(&slot_id) {
        rt.auto_reattach_suppressed = true;
        rt.startup_match_deadline = None;
        rt.ambiguous_candidates.clear();
        rt.ambiguous_slot_config = None;
        rt.pending_manual_attach = None;
        rt.attached_hwnd()
    } else {
        return Err(not_found("dock_slot"));
    };
    if let Some(hwnd) = attached_hwnd {
        let current = crate::platform::win32::observe_window_state(
            windows::Win32::Foundation::HWND(hwnd as *mut _),
        )
        .map(|o| o.visible)
        .unwrap_or(raw);
        match crate::api::dock::coordinator::detach_slot_with_kind(
            &mut inner.dock_runtime,
            &slot_id,
            raw,
            current,
            crate::core::dock::MoveKind::DetachRestore,
            now,
        ) {
            Ok(Some(mv)) => dispatch_dock_move_prod(inner, &mv),
            Ok(None) => {}
            Err(e) => return Err(ApiError::Internal(e)),
        }
    } else if let Some(rt) = inner.dock_runtime.slots.get_mut(&slot_id) {
        rt.status = crate::api::dock::DockSlotStatus::Disabled;
    }
    inner.dock_runtime.mark_native_sync_dirty();
    inner.dock_runtime.mark_sse_state_dirty();
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    inner.log("info", format!("Released dock slot {slot_id}"));
    ok()
}

/// Manual window attachment: validates the complete 5-field `WindowIdentity`,
/// enforces target agreement when the slot has target criteria, and delegates
/// single-claim attachment directly to `attach_validated_dock_window` (never pre-claiming).
pub(super) fn dock_attach_window(
    slot_id: String,
    identity_dto: WindowIdentityDto,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    let match_cfg = inner.matching_dock_config();
    if !match_cfg.enabled {
        return Err(bad_request("Docking is currently disabled"));
    }
    if inner
        .dock_runtime
        .runtime_slot_enabled_overrides
        .get(&slot_id)
        == Some(&false)
    {
        return Err(not_found("enabled_dock_slot"));
    }
    // Prioritize an active ambiguous candidate config over a stale previously-applied
    // config so resolving ambiguity on a retargeted slot validates against the new target.
    let ambiguous_cfg = inner.dock_runtime.slots.get(&slot_id).and_then(|rt| {
        if matches!(
            rt.status,
            crate::api::dock::DockSlotStatus::Ambiguous
                | crate::api::dock::DockSlotStatus::CompetingSlots
        ) {
            rt.ambiguous_slot_config.clone().filter(|c| c.enabled)
        } else {
            None
        }
    });
    let mut staged_from_ambiguity = false;
    let slot_cfg = if let Some(cand_cfg) = ambiguous_cfg {
        staged_from_ambiguity = true;
        cand_cfg
    } else if let Some(cfg) = match_cfg
        .slots
        .iter()
        .find(|s| s.id == slot_id && s.enabled)
        .cloned()
    {
        cfg
    } else {
        return Err(not_found("enabled_dock_slot"));
    };

    let identity = WindowIdentity {
        hwnd: identity_dto.hwnd,
        pid: identity_dto.pid,
        process_creation_time: identity_dto.process_creation_time,
        exe_path_normalized: identity_dto.exe_path_normalized,
        class_name: identity_dto.class_name,
    };

    // Revalidate complete 5-field live identity before target check.
    match verify_window_identity_detailed(&identity) {
        IdentityVerification::Match => {}
        IdentityVerification::ConfirmedGoneOrReplaced => {
            return Err(bad_request(
                "Selected window is no longer available or its identity changed",
            ));
        }
        IdentityVerification::QueryFailure => {
            return Err(bad_request(
                "Could not verify selected window identity (may be elevated)",
            ));
        }
    }

    // Enforce target agreement when the slot specifies target criteria.
    if !dock_target_is_empty(&slot_cfg.target) {
        let h = windows::Win32::Foundation::HWND(identity.hwnd as *mut _);
        let exe_norm = settings::normalize_path_key(&identity.exe_path_normalized);
        let exe_base = exe_norm
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("")
            .to_string();
        let title = crate::platform::win32::window_title(h);
        if !dock_slot_matches_window(
            &slot_cfg,
            &exe_norm,
            &exe_base,
            &title,
            &identity.class_name,
        ) {
            return Err(bad_request(
                "Selected window does not match this dock slot's configured target",
            ));
        }
    }

    if let Some(rt) = inner.dock_runtime.slots.get(&slot_id) {
        if rt.status == crate::api::dock::DockSlotStatus::Quarantined {
            return Err(bad_request(
                "Dock slot is quarantined while awaiting unresponsive window settlement",
            ));
        }
        if let Some(attached_hwnd) = rt.attached_hwnd() {
            if attached_hwnd == identity.hwnd {
                // Idempotent success when `DockApply` already auto-attached the selected window.
                if let Some(rt_mut) = inner.dock_runtime.slots.get_mut(&slot_id) {
                    rt_mut.pending_manual_attach = None;
                    rt_mut.ambiguous_candidates.clear();
                    rt_mut.ambiguous_slot_config = None;
                    rt_mut.last_error = None;
                }
                return ok();
            }
            let is_detaching = inner
                .dock_runtime
                .queue
                .active(attached_hwnd)
                .is_some_and(|m| m.kind.is_restore())
                || inner
                    .dock_runtime
                    .queue
                    .queued(attached_hwnd)
                    .is_some_and(|m| m.kind.is_restore());
            if is_detaching {
                if let Some(rt_mut) = inner.dock_runtime.slots.get_mut(&slot_id) {
                    rt_mut.pending_manual_attach = Some((slot_cfg.target.clone(), identity));
                }
                return Ok(json!({ "ok": true, "queued_after_detach": true }));
            }
            return Err(bad_request("Dock slot already has an attached window"));
        }
    }

    let raw = inner.raw_work_area();
    let now = Instant::now();

    let prev_pending_apply = if staged_from_ambiguity {
        if inner.dock_runtime.apply_epoch == 0 {
            inner.dock_runtime.apply_epoch = 1;
        }
        let epoch = inner.dock_runtime.apply_epoch;
        inner.dock_runtime.pending_apply_slots.insert(
            slot_id.clone(),
            crate::api::dock::PendingApplySlot {
                apply_epoch: epoch,
                originating_tx_id: 0,
                config: slot_cfg.clone(),
            },
        )
    } else {
        None
    };
    let effective_match_cfg = if staged_from_ambiguity {
        inner.matching_dock_config()
    } else {
        match_cfg
    };

    // Delegate single ownership claim + capture + request seeding + relayout to the
    // authoritative path so failed claims never leave mutated requests or wipe ambiguity state.
    let outcome = claim_and_attach_dock_identity(
        inner,
        &ctx.notifier,
        &ctx.shutdown,
        &effective_match_cfg,
        &slot_id,
        identity,
        raw,
        now,
    );
    if matches!(
        outcome,
        DockScanSlotOutcome::Claimed | DockScanSlotOutcome::BusyRetry
    ) {
        if let Some(rt) = inner.dock_runtime.slots.get_mut(&slot_id) {
            rt.auto_reattach_suppressed = false;
            rt.ambiguous_candidates.clear();
            rt.ambiguous_slot_config = None;
            rt.pending_manual_attach = None;
            rt.last_error = None;
        }
    } else if staged_from_ambiguity {
        if let Some(prev) = prev_pending_apply {
            inner
                .dock_runtime
                .pending_apply_slots
                .insert(slot_id.clone(), prev);
        } else {
            inner.dock_runtime.pending_apply_slots.remove(&slot_id);
        }
    }
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    match outcome {
        DockScanSlotOutcome::Claimed => ok(),
        DockScanSlotOutcome::BusyRetry => Ok(json!({ "ok": true, "queued_retry": true })),
        DockScanSlotOutcome::ExistingBlocked | DockScanSlotOutcome::NoMatch => {
            Err(bad_request("Window could not be attached to dock slot"))
        }
    }
}

/// Complete a deferred manual window attachment after the slot's previous window
/// finishes `DetachRestore` (`DockDispatchAction::DetachCompleted`).
/// Revalidates live slot config, 5-field `WindowIdentity`, target agreement, and
/// delegates single-claim attachment through `claim_and_attach_dock_identity`.
pub(crate) fn complete_pending_manual_dock_attach(
    inner: &mut Inner,
    notifier: &NativeNotifier,
    shutdown: &ShutdownHandle,
    slot_id: &str,
    expected_target: &DockTargetSpec,
    identity: WindowIdentity,
    now: Instant,
) -> bool {
    if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
        return false;
    }
    let match_cfg = inner.matching_dock_config();
    if !match_cfg.enabled {
        return false;
    }
    let Some(slot_cfg) = match_cfg
        .slots
        .iter()
        .find(|s| s.id == slot_id && s.enabled && s.target == *expected_target)
        .cloned()
    else {
        return false;
    };
    if let Some(rt) = inner.dock_runtime.slots.get(slot_id) {
        if rt.attached_hwnd().is_some()
            || rt.status == crate::api::dock::DockSlotStatus::Quarantined
        {
            return false;
        }
    }
    if verify_window_identity_detailed(&identity) != IdentityVerification::Match {
        return false;
    }
    if !dock_target_is_empty(&slot_cfg.target) {
        let h = windows::Win32::Foundation::HWND(identity.hwnd as *mut _);
        let exe_norm = settings::normalize_path_key(&identity.exe_path_normalized);
        let exe_base = exe_norm
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("")
            .to_string();
        let title = crate::platform::win32::window_title(h);
        if !dock_slot_matches_window(
            &slot_cfg,
            &exe_norm,
            &exe_base,
            &title,
            &identity.class_name,
        ) {
            return false;
        }
    }
    let raw = inner.raw_work_area();
    let outcome = claim_and_attach_dock_identity(
        inner, notifier, shutdown, &match_cfg, slot_id, identity, raw, now,
    );
    if matches!(
        outcome,
        DockScanSlotOutcome::Claimed | DockScanSlotOutcome::BusyRetry
    ) {
        if let Some(rt) = inner.dock_runtime.slots.get_mut(slot_id) {
            rt.auto_reattach_suppressed = false;
            rt.ambiguous_candidates.clear();
            rt.ambiguous_slot_config = None;
            rt.pending_manual_attach = None;
            rt.last_error = None;
        }
        notifier.rebuild_menu(inner.tray_menu_state());
        return true;
    }
    false
}

/// Drain any deferred manual window attachments whose slot is now unattached and
/// not quarantined (e.g. after `OBJECT_DESTROY` in `DockLifecycleBatch` or `DockReconcile`
/// cleared a previous window that closed mid-detachment).
pub(crate) fn drain_ready_pending_manual_dock_attaches(
    inner: &mut Inner,
    notifier: &NativeNotifier,
    shutdown: &ShutdownHandle,
    now: Instant,
) -> bool {
    if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
        return false;
    }
    let ready: Vec<(String, DockTargetSpec, WindowIdentity)> = inner
        .dock_runtime
        .slots
        .values_mut()
        .filter_map(|rt| {
            if rt.attached_hwnd().is_none()
                && rt.status != crate::api::dock::DockSlotStatus::Quarantined
            {
                rt.pending_manual_attach
                    .take()
                    .map(|(target, id)| (rt.slot_id.clone(), target, id))
            } else {
                None
            }
        })
        .collect();
    let mut attached_any = false;
    for (slot_id, expected_target, identity) in ready {
        if complete_pending_manual_dock_attach(
            inner,
            notifier,
            shutdown,
            &slot_id,
            &expected_target,
            identity,
            now,
        ) {
            attached_any = true;
        }
    }
    attached_any
}

/// On-demand live window enumeration for the Dock window picker (never called per render).
/// Evaluates `matches_slot_target` strictly against the authoritative runtime target
/// (matching `dock_attach_window` precedence: active `ambiguous_slot_config`, then
/// `matching_dock_config()`), never unsaved Draft edits.
pub(super) fn dock_list_windows(slot_id: Option<String>, inner: &Inner) -> Result<Value, ApiError> {
    let min_px = inner.draft.settings.min_window_px.max(1);
    let match_cfg = inner.matching_dock_config();
    let slot_cfg = slot_id.as_deref().and_then(|sid| {
        if !match_cfg.enabled
            || inner.dock_runtime.runtime_slot_enabled_overrides.get(sid) == Some(&false)
        {
            return None;
        }
        inner
            .dock_runtime
            .slots
            .get(sid)
            .and_then(|rt| {
                if matches!(
                    rt.status,
                    crate::api::dock::DockSlotStatus::Ambiguous
                        | crate::api::dock::DockSlotStatus::CompetingSlots
                ) {
                    rt.ambiguous_slot_config.clone().filter(|c| c.enabled)
                } else {
                    None
                }
            })
            .or_else(|| {
                match_cfg
                    .slots
                    .iter()
                    .find(|s| s.id == sid && s.enabled)
                    .cloned()
            })
    });
    let candidates: Vec<DockWindowCandidateDto> = enumerate_live_dock_candidates(min_px)
        .into_iter()
        .map(|c| {
            let exe_norm = settings::normalize_path_key(&c.exe_path);
            let exe_base = exe_norm
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or("")
                .to_string();
            let already_docked_slot = inner
                .dock_ownership
                .owner(c.identity.hwnd)
                .slot_id()
                .map(str::to_string);
            let matches_slot_target = slot_cfg.as_ref().is_some_and(|slot| {
                dock_target_is_empty(&slot.target)
                    || dock_slot_matches_window(
                        slot,
                        &exe_norm,
                        &exe_base,
                        &c.title,
                        &c.identity.class_name,
                    )
            });
            DockWindowCandidateDto {
                identity: WindowIdentityDto {
                    hwnd: c.identity.hwnd,
                    pid: c.identity.pid,
                    process_creation_time: c.identity.process_creation_time,
                    exe_path_normalized: c.identity.exe_path_normalized,
                    class_name: c.identity.class_name,
                },
                exe_path: c.exe_path,
                title: c.title,
                is_elevated: c.is_elevated,
                is_minimized: c.is_minimized,
                already_docked_slot_id: already_docked_slot,
                matches_slot_target,
            }
        })
        .collect();
    serde_json::to_value(candidates).map_err(|e| ApiError::Internal(e.to_string()))
}
