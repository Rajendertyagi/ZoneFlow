//! Command payloads and their D1–D6 behavior.
//!
//! Every mutating operation is executed here, serialized on the command worker
//! thread. HTTP handlers never touch authoritative state directly — they send a
//! `Command` and await a oneshot reply.

mod actions;
mod auto_snap;
mod profiles;
pub(crate) use profiles::execute_deferred_profile_apply;
mod settings;
mod zones;

#[cfg(test)]
mod tests;

use super::dto::RectDto;
use super::state::Inner;
use super::ApiError;
use crate::platform::apps::AppEntry;
use crate::platform::native::{NativeNotifier, ShutdownHandle};
use crate::platform::system::HotkeyFailures;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Instant;

pub use crate::core::contracts::commands::CommandPayload;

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

/// D2 unified dirty contract. Clean → proceed. Dirty + discard → revert the
/// draft, then proceed. Dirty + no discard → 409 with **no state change**.
pub(super) fn guard_dirty(inner: &mut Inner, discard_dirty: bool) -> Result<(), ApiError> {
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

pub(super) fn ok() -> Result<Value, ApiError> {
    Ok(json!({ "ok": true }))
}

pub(super) fn not_found(what: &str) -> ApiError {
    ApiError::NotFound(what.to_string())
}

pub(super) fn bad_request(msg: impl Into<String>) -> ApiError {
    ApiError::BadRequest(msg.into())
}

pub(super) fn inactive_result(inner: &Inner) -> Value {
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
pub(super) fn sync_native_after_draft_restore(inner: &Inner, notifier: &NativeNotifier) {
    notifier.rebuild_menu(inner.tray_menu_state());
    notifier.set_toggle_label(inner.layout_enabled);
    notifier.reregister_hotkeys(&crate::platform::system::combined_bindings(&inner.draft));
    notifier.sync_overlay_style(&inner.draft.settings);
    notifier.sync_drag_snap_options(&inner.draft.settings);
    notifier.sync_auto_snap(&inner.draft.settings);
}

/// Shared enable path for the UI Enable command and the tray toggle (D4/F6).
/// Re-applies the selected profile with normal Apply behavior when the draft is
/// clean, but never applies a dirty draft (D2). Both surfaces must behave
/// identically for the same "Enable" verb.
pub(super) fn enable_and_reapply(inner: &mut Inner, ctx: &mut CommandContext<'_>) {
    inner.layout_enabled = true;
    ctx.notifier.set_toggle_label(true);
    ctx.notifier.rebuild_menu(inner.tray_menu_state());
    inner.log("info", "Layout enabled");
    // Restore automation: re-apply the selected profile with the normal
    // Apply behavior, but never apply a dirty draft (D2).
    if !inner.is_dirty() {
        let name = inner.selected_profile.clone();
        if !name.is_empty() {
            match profiles::apply_profile(inner, &name, false) {
                Ok(_) => {
                    // Re-apply may change Applied when Selected differed;
                    // refresh the tray after it, not just before.
                    ctx.notifier.rebuild_menu(inner.tray_menu_state());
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

/// Execute one command against authoritative state. Pure synchronous — runs on
/// the single worker thread.
pub fn handle(
    payload: CommandPayload,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    // Record dock producer acks unconditionally BEFORE any fallible check or
    // shutdown rejection so fixed global batch credits can never stall (§6.2).
    match &payload {
        CommandPayload::DockGeometryBatch { gen, .. } => {
            inner.dock_runtime.record_geometry_ack(*gen);
        }
        CommandPayload::DockLifecycleBatch { gen, .. } => {
            inner.dock_runtime.record_lifecycle_ack(*gen);
        }
        CommandPayload::DockWorkAreaChanged { gen } => {
            inner.dock_runtime.record_work_area_ack(*gen);
        }
        CommandPayload::DockReconcile { gen, .. } => {
            inner.dock_runtime.record_reconcile_ack(*gen);
        }
        _ => {}
    }

    // Immediate universal shutdown gate (§7.3): check live shutdown signal before
    // any state mutation, window placement, or process spawn.
    if !matches!(payload, CommandPayload::Shutdown)
        && (ctx.shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down())
    {
        inner.dock_runtime.begin_shutdown();
        return Err(ApiError::Internal("shutdown_in_progress".into()));
    }

    match payload {
        CommandPayload::StateGet => {
            let area = RectDto::from(&inner.effective_work_area());
            // Read the real registry state so the Settings toggle can be seeded
            // from what Windows actually has, not from the config draft.
            let auto_start_registered = crate::platform::autostart::is_auto_start();
            Ok(serde_json::to_value(inner.state_snapshot(
                area,
                &ctx.hotkey_failures,
                auto_start_registered,
            ))
            .map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::StatusGet => {
            let area = RectDto::from(&inner.effective_work_area());
            // Status-only response discards every other snapshot field, so no
            // registry read is needed here.
            let status = inner
                .state_snapshot(area, &ctx.hotkey_failures, false)
                .status;
            Ok(serde_json::to_value(status).map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        CommandPayload::Shutdown => {
            inner.dock_runtime.begin_shutdown();
            ctx.shutdown.trigger();
            ok()
        }

        // ------------------------------ profiles ---------------------------
        CommandPayload::ProfilesList => profiles::profiles_list(inner),
        CommandPayload::ProfileCreate {
            name,
            discard_dirty,
        } => profiles::profile_create(name, discard_dirty, inner, ctx),
        CommandPayload::ProfileRename { name, new_name } => {
            profiles::profile_rename(name, new_name, inner, ctx)
        }
        CommandPayload::ProfileDelete { name } => profiles::profile_delete(name, inner, ctx),
        CommandPayload::ProfileDuplicate { name, new_name } => {
            profiles::profile_duplicate(name, new_name, inner, ctx)
        }
        CommandPayload::ProfileLoad {
            name,
            discard_dirty,
        } => profiles::profile_load(name, discard_dirty, inner, ctx),
        CommandPayload::ProfileSelect {
            name,
            discard_dirty,
        } => profiles::profile_select(name, discard_dirty, inner, ctx),
        CommandPayload::ProfileApply {
            name,
            discard_dirty,
        } => profiles::profile_apply(name, discard_dirty, inner, ctx),

        // ------------------------------- zones -----------------------------
        CommandPayload::ZonesList => zones::zones_list(inner),
        CommandPayload::ZoneCreate { zone } => zones::zone_create(zone, inner),
        CommandPayload::ZoneUpdate { id, zone } => zones::zone_update(id, zone, inner),
        CommandPayload::ZoneGapSetAll { gap } => zones::zone_gap_set_all(gap, inner),
        CommandPayload::ZonesBatchUpdate { updates } => zones::zones_batch_update(updates, inner),
        CommandPayload::WizardApply { zones, replace } => {
            zones::wizard_apply(zones, replace, inner)
        }
        CommandPayload::ZoneDelete { id } => zones::zone_delete(id, inner),
        CommandPayload::ZoneClear => zones::zone_clear(inner),
        CommandPayload::ZoneSplit { id, spec } => zones::zone_split(id, spec, inner),
        CommandPayload::ZoneMerge { spec } => zones::zone_merge(spec, inner),
        CommandPayload::ZoneAssign { id, spec } => zones::zone_assign(id, spec, inner),
        CommandPayload::ZoneUnassign { id } => zones::zone_unassign(id, inner),
        CommandPayload::Undo => zones::undo(inner, ctx),
        CommandPayload::Redo => zones::redo(inner, ctx),

        // ------------------------------ apps -------------------------------
        CommandPayload::AppsList { source } => settings::apps_list(source, inner, ctx),
        CommandPayload::CustomAppAdd { name, path } => settings::custom_app_add(name, path, inner),
        CommandPayload::CustomAppRemove { path } => settings::custom_app_remove(path, inner),
        CommandPayload::Save => profiles::save(inner),
        CommandPayload::Apply { discard_dirty } => profiles::apply(discard_dirty, inner, ctx),
        CommandPayload::LaunchArrange { discard_dirty } => {
            profiles::launch_arrange(discard_dirty, inner, ctx)
        }
        CommandPayload::Preview => profiles::preview(inner),
        CommandPayload::Revert => profiles::revert(inner, ctx),
        CommandPayload::Disable => profiles::disable(inner, ctx),
        CommandPayload::Enable => profiles::enable(inner, ctx),

        // ------------------------ settings / hotkeys -----------------------
        CommandPayload::SettingsGet => settings::settings_get(inner),
        CommandPayload::SettingsSet { settings } => settings::settings_set(settings, inner, ctx),
        CommandPayload::AppOptionsSet { options } => settings::app_options_set(options, inner),
        CommandPayload::SettingsApply { settings, options } => {
            settings::settings_apply(settings, options, inner, ctx)
        }
        CommandPayload::HotkeysGet => settings::hotkeys_get(inner),
        CommandPayload::HotkeysSet { hotkeys } => settings::hotkeys_set(hotkeys, inner, ctx),
        CommandPayload::HotkeysSuspend => settings::hotkeys_suspend(ctx),
        CommandPayload::HotkeysResume => settings::hotkeys_resume(inner, ctx),
        CommandPayload::SetProfileHotkey { name, binding } => {
            settings::set_profile_hotkey(name, binding, inner, ctx)
        }
        CommandPayload::LogsGet { since } => settings::logs_get(since, inner),

        // --------------------------- native inputs -------------------------
        CommandPayload::Action(action) => actions::handle_action(action, inner, ctx),
        CommandPayload::HotkeyRegistrationFinished => {
            inner.hotkey_registration_seq = inner.hotkey_registration_seq.wrapping_add(1);
            ok()
        }
        CommandPayload::MoveWindow {
            hwnd,
            zone_id,
            from_assist,
        } => auto_snap::move_window(hwnd, zone_id, from_assist, inner, ctx),
        CommandPayload::RestoreUnsnap { hwnd } => auto_snap::restore_unsnap(hwnd, inner),
        CommandPayload::UnsnapConsumed { hwnd } => auto_snap::unsnap_consumed(hwnd, inner),
        CommandPayload::MoveWindowUnion { hwnd, rect } => {
            auto_snap::move_window_union(hwnd, rect, inner, ctx)
        }
        CommandPayload::AutoSnapWindow { hwnd } => {
            auto_snap::auto_snap_window_cmd(hwnd, inner, ctx)
        }
        CommandPayload::DockGeometryBatch { updates, .. } => {
            handle_dock_geometry_cmd(&updates, inner, ctx)
        }
        CommandPayload::DockLifecycleBatch { events, .. } => {
            handle_dock_lifecycle_cmd(&events, inner, ctx)
        }
        CommandPayload::DockWorkAreaChanged { .. } => handle_dock_work_area_changed(inner, ctx),
        CommandPayload::DockReconcile { reasons, .. } => {
            handle_dock_reconcile_cmd(reasons, inner, ctx)
        }
    }
}

fn dispatch_dock_move_prod(inner: &Inner, mv: &crate::core::dock::PendingMove) {
    let h = windows::Win32::Foundation::HWND(mv.hwnd as *mut _);
    if mv.kind.is_restore() {
        if let Some(orig) = inner
            .dock_runtime
            .original_state(mv.hwnd, mv.identity_epoch)
        {
            let _ = crate::platform::win32::restore_window_state_async(h, orig);
            return;
        }
    } else if mv.expected_zoomed == Some(false) || mv.expected_iconic == Some(false) {
        let _ = crate::platform::win32::show_window_async(
            h,
            windows::Win32::UI::WindowsAndMessaging::SW_RESTORE,
        );
    }
    let _ = crate::platform::win32::place_window_once(h, mv.last_outer, mv.expected_topmost, true);
}

fn trigger_dock_relayout_prod(inner: &mut Inner, shutdown: &ShutdownHandle) {
    if shutdown.is_shutting_down()
        || inner.dock_runtime.is_shutting_down()
        || inner.dock_runtime.last_requests.is_empty()
    {
        return;
    }
    let raw = inner.raw_work_area();
    let reqs = inner.dock_runtime.last_requests.clone();
    let now = Instant::now();
    if let Ok(dispatch) = crate::api::dock::relayout::plan_and_dispatch_relayout(
        &mut inner.dock_runtime,
        raw,
        &reqs,
        |h| {
            crate::platform::win32::observe_window_state(windows::Win32::Foundation::HWND(
                h as *mut _,
            ))
            .map(|o| o.visible)
            .unwrap_or(raw)
        },
        now,
    ) {
        for mv in dispatch.dispatched_moves {
            if shutdown.is_shutting_down() {
                break;
            }
            dispatch_dock_move_prod(inner, &mv);
        }
    }
}

fn handle_dock_geometry_cmd(
    updates: &[(isize, u64)],
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    let raw = inner.raw_work_area();
    let now = Instant::now();
    let (needs_snapback, changed) = crate::api::dock::events::handle_dock_geometry_batch(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        raw,
        updates,
        now,
        |h| {
            crate::platform::win32::observe_window_state(windows::Win32::Foundation::HWND(
                h as *mut _,
            ))
        },
    );
    if changed {
        inner.dock_runtime.mark_sse_state_dirty();
    }
    if !needs_snapback.is_empty() || changed {
        trigger_dock_relayout_prod(inner, &ctx.shutdown);
    }
    ok()
}

fn dock_slot_matches_exe(
    slot_cfg: &crate::core::config::DockSlotConfig,
    exe_norm: &str,
    exe_base: &str,
) -> bool {
    if slot_cfg.target.exe_path.trim().is_empty() || exe_base.is_empty() {
        return false;
    }
    let target = settings::normalize_path_key(&slot_cfg.target.exe_path);
    target == exe_norm || target == exe_base
}

fn claim_and_attach_dock_window(
    inner: &mut Inner,
    notifier: &crate::platform::native::NativeNotifier,
    dock_cfg: &crate::core::config::DockConfig,
    slot_id: &str,
    hwnd: isize,
    raw: crate::core::engine_core::Rect,
    now: Instant,
) -> bool {
    let Some(slot_cfg) = dock_cfg.slots.iter().find(|s| s.id == slot_id) else {
        return false;
    };
    let h = windows::Win32::Foundation::HWND(hwnd as *mut _);
    let Some(identity) = crate::platform::win32::capture_window_identity(h) else {
        return false;
    };
    let orig = crate::platform::win32::capture_window_state(h).unwrap_or_else(|| {
        crate::platform::win32::OriginalWindowState::from_visible_rect(raw, false, false, false)
    });
    match inner.claim_dock_tentative(hwnd, slot_id, false, notifier) {
        Ok(()) => {
            let strip_rect = inner.dock_runtime.ensure_slot_and_request(slot_cfg, raw);
            match crate::api::dock::coordinator::attach_slot(
                &mut inner.dock_runtime,
                &mut inner.dock_ownership,
                slot_id,
                identity,
                orig,
                strip_rect,
                strip_rect,
                None,
                now,
            ) {
                Ok(Some(mv)) => {
                    dispatch_dock_move_prod(inner, &mv);
                    inner.dock_runtime.mark_sse_state_dirty();
                    true
                }
                Ok(None) => {
                    inner.dock_runtime.mark_sse_state_dirty();
                    true
                }
                Err(e) => {
                    // Never leak tentative dock ownership if attach_slot fails.
                    inner.dock_ownership.release_hwnd(hwnd);
                    notifier.sync_dock_protected(inner.dock_protected_hwnds());
                    inner.dock_ownership.mark_synced();
                    tracing::warn!(slot_id = %slot_id, hwnd, error = %e, "dock attach_slot failed; released tentative claim");
                    false
                }
            }
        }
        Err(e) if e == "native_mutation_in_progress" => {
            let strip_rect = inner.dock_runtime.ensure_slot_and_request(slot_cfg, raw);
            crate::api::dock::events::queue_busy_claim_retry(
                &mut inner.dock_runtime,
                slot_id.to_string(),
                identity,
                orig,
                strip_rect,
                strip_rect,
                None,
                now,
            );
            false
        }
        Err(e) => {
            tracing::warn!(slot_id = %slot_id, hwnd, error = %e, "dock tentative claim failed");
            false
        }
    }
}

/// Bounded startup/reconcile scan of existing visible top-level windows against
/// armed Applied dock slots (§6.2). When `target_slot_id` is `Some(sid)`, only
/// claims matches for that specific slot (pre-timeout scan).
pub(crate) fn scan_existing_windows_for_dock(
    inner: &mut Inner,
    notifier: &crate::platform::native::NativeNotifier,
    shutdown: &ShutdownHandle,
    target_slot_id: Option<&str>,
    now: Instant,
) -> bool {
    if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
        return false;
    }
    let dock_cfg = inner.applied_dock_config();
    if !dock_cfg.enabled {
        return false;
    }
    let raw = inner.raw_work_area();
    let min_px = inner.draft.settings.min_window_px.max(1);
    let windows = crate::platform::win32::enumerate_real_windows(min_px);
    let mut claimed_any = false;

    for cand in windows {
        if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
            inner.dock_runtime.begin_shutdown();
            break;
        }
        let exe_norm = settings::normalize_path_key(&cand.process_path);
        let exe_base = exe_norm
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("")
            .to_string();
        let decision = crate::api::dock::events::evaluate_window_shown_for_dock(
            &mut inner.dock_runtime,
            &inner.dock_ownership,
            &dock_cfg,
            cand.hwnd,
            false,
            |slot_cfg| {
                if let Some(target_sid) = target_slot_id {
                    if slot_cfg.id != target_sid {
                        return false;
                    }
                }
                dock_slot_matches_exe(slot_cfg, &exe_norm, &exe_base)
            },
        );
        if let crate::api::dock::events::WindowShownDecision::ClaimSlot { slot_id } = decision {
            if claim_and_attach_dock_window(
                inner, notifier, &dock_cfg, &slot_id, cand.hwnd, raw, now,
            ) {
                claimed_any = true;
                if target_slot_id.is_some() {
                    break;
                }
            }
        }
    }

    if claimed_any
        && !shutdown.is_shutting_down()
        && !inner.dock_runtime.is_shutting_down()
        && inner.dock_runtime.last_requests.len() > 1
    {
        trigger_dock_relayout_prod(inner, shutdown);
    }
    claimed_any
}

fn handle_dock_lifecycle_cmd(
    events: &[crate::core::contracts::commands::DockLifecycleEvent],
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    let raw = inner.raw_work_area();
    let now = Instant::now();
    // Always evaluate runtime events against Applied config (isolated from unsaved Draft, §7.2).
    let dock_cfg = inner.applied_dock_config();
    let (movesize_outcomes, shown_candidates, mut relayout_needed, changed) =
        crate::api::dock::events::handle_dock_lifecycle_batch(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            &dock_cfg,
            raw,
            events,
            now,
            |h| {
                crate::platform::win32::observe_window_state(windows::Win32::Foundation::HWND(
                    h as *mut _,
                ))
            },
            crate::platform::win32::verify_window_identity_detailed,
        );
    if changed {
        inner.dock_runtime.mark_sse_state_dirty();
    }

    for outcome in movesize_outcomes {
        match outcome {
            crate::api::dock::events::UserMoveSizeOutcome::Resized {
                slot_id,
                landed_px,
                axis_extent_px,
            } => {
                if let Err(e) = inner.save_dock_geometry_only(&slot_id, landed_px, axis_extent_px) {
                    tracing::warn!(slot_id = %slot_id, error = %e, "dock drag geometry save failed");
                }
                inner
                    .dock_runtime
                    .update_slot_requested_px(&slot_id, landed_px);
                inner.dock_runtime.mark_sse_state_dirty();
                relayout_needed = true;
            }
            crate::api::dock::events::UserMoveSizeOutcome::SnapBack { .. }
            | crate::api::dock::events::UserMoveSizeOutcome::Undocked { .. } => {
                relayout_needed = true;
            }
        }
    }

    for (hwnd, auto_snap_eligible) in shown_candidates {
        if ctx.shutdown.is_shutting_down() {
            break;
        }
        let h = windows::Win32::Foundation::HWND(hwnd as *mut _);
        let pid = crate::platform::win32::window_pid(h);
        let exe_path = crate::platform::win32::process_path(pid).unwrap_or_default();
        let exe_norm = settings::normalize_path_key(&exe_path);
        let exe_base = exe_norm
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("")
            .to_string();

        let decision = crate::api::dock::events::evaluate_window_shown_for_dock(
            &mut inner.dock_runtime,
            &inner.dock_ownership,
            &dock_cfg,
            hwnd,
            auto_snap_eligible,
            |slot_cfg| dock_slot_matches_exe(slot_cfg, &exe_norm, &exe_base),
        );

        match decision {
            crate::api::dock::events::WindowShownDecision::RunAutoSnap => {
                let _ = auto_snap::auto_snap_window_cmd(hwnd, inner, ctx);
            }
            crate::api::dock::events::WindowShownDecision::ClaimSlot { slot_id } => {
                if auto_snap_eligible {
                    ctx.notifier.auto_snap_result(hwnd, false);
                }
                if claim_and_attach_dock_window(
                    inner,
                    &ctx.notifier,
                    &dock_cfg,
                    &slot_id,
                    hwnd,
                    raw,
                    now,
                ) && inner.dock_runtime.last_requests.len() > 1
                {
                    relayout_needed = true;
                }
            }
            crate::api::dock::events::WindowShownDecision::CompetingSlots { .. } => {
                inner.dock_runtime.mark_sse_state_dirty();
                if auto_snap_eligible {
                    ctx.notifier.auto_snap_result(hwnd, false);
                }
            }
            crate::api::dock::events::WindowShownDecision::NoOp => {
                if auto_snap_eligible {
                    ctx.notifier.auto_snap_result(hwnd, false);
                }
            }
        }
    }

    if relayout_needed {
        trigger_dock_relayout_prod(inner, &ctx.shutdown);
    }
    ok()
}

fn handle_dock_work_area_changed(
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    trigger_dock_relayout_prod(inner, &ctx.shutdown);
    ctx.notifier.set_zones(inner.drag_zones());
    ok()
}

fn handle_dock_reconcile_cmd(
    reasons: crate::core::contracts::commands::DockReconcileReasons,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    let raw = inner.raw_work_area();
    let now = Instant::now();
    let dock_cfg = inner.applied_dock_config();
    let (drifted, needs_startup_scan, relayout_needed, changed) =
        crate::api::dock::events::handle_dock_reconcile(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            &dock_cfg,
            raw,
            reasons,
            now,
            |h| {
                crate::platform::win32::observe_window_state(windows::Win32::Foundation::HWND(
                    h as *mut _,
                ))
            },
            crate::platform::win32::verify_window_identity_detailed,
            |h| {
                crate::platform::win32::probe_window_movesize(windows::Win32::Foundation::HWND(
                    h as *mut _,
                ))
            },
        );
    if changed {
        inner.dock_runtime.mark_sse_state_dirty();
    }
    let startup_claimed = if needs_startup_scan {
        scan_existing_windows_for_dock(inner, &ctx.notifier, &ctx.shutdown, None, now)
    } else {
        false
    };
    if relayout_needed || !drifted.is_empty() || startup_claimed {
        trigger_dock_relayout_prod(inner, &ctx.shutdown);
    }
    ok()
}
