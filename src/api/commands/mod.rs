//! Command payloads and their D1–D6 behavior.
//!
//! Every mutating operation is executed here, serialized on the command worker
//! thread. HTTP handlers never touch authoritative state directly — they send a
//! `Command` and await a oneshot reply.

mod actions;
mod auto_snap;
mod dock;
pub(crate) use dock::complete_pending_manual_dock_attach;
mod profiles;
pub(crate) use profiles::execute_deferred_profile_apply;
mod settings;
#[cfg(test)]
mod tests;
mod zones;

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
    notifier.reregister_hotkeys(&inner.live_hotkey_bindings());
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
            Ok(serde_json::to_value(inner.state_snapshot_with_notifier(
                area,
                &ctx.hotkey_failures,
                auto_start_registered,
                Some(&ctx.notifier),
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
        CommandPayload::Save => profiles::save(inner, ctx),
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

        // --------------------------- dock config / runtime -----------------
        CommandPayload::DockSettingsSet {
            enabled,
            auto_retile_on_dock_change,
            restore_on_exit,
            drag_undock_threshold_px,
        } => dock::dock_settings_set(
            enabled,
            auto_retile_on_dock_change,
            restore_on_exit,
            drag_undock_threshold_px,
            inner,
        ),
        CommandPayload::DockSlotCreate { slot } => dock::dock_slot_create(*slot, inner),
        CommandPayload::DockSlotPatch {
            id,
            expected_draft_rev,
            patch,
        } => dock::dock_slot_patch(id, expected_draft_rev, *patch, inner),
        CommandPayload::DockSlotDelete { id } => dock::dock_slot_delete(id, inner),
        CommandPayload::DockSlotReorder {
            ordered_ids,
            expected_draft_rev,
        } => dock::dock_slot_reorder(ordered_ids, expected_draft_rev, inner),
        CommandPayload::SetDockSlotHotkey { slot_id, binding } => {
            dock::set_dock_slot_hotkey(slot_id, binding, inner, ctx)
        }
        CommandPayload::DockApply => dock::dock_apply(inner, ctx),
        CommandPayload::DockToggleAll => dock::toggle_all_docks(None, inner, ctx),
        CommandPayload::DockToggleSlot { slot_id } => {
            dock::toggle_dock_slot(slot_id, None, inner, ctx)
        }
        CommandPayload::DockRetrySlot { slot_id } => dock::dock_retry_slot(slot_id, inner, ctx),
        CommandPayload::DockReleaseSlot { slot_id } => dock::dock_release_slot(slot_id, inner, ctx),
        CommandPayload::DockAttachWindow { slot_id, identity } => {
            dock::dock_attach_window(slot_id, identity, inner, ctx)
        }
        CommandPayload::DockAttachAnchor {
            anchor_id,
            identity,
        } => dock::dock_attach_anchor(anchor_id, identity, inner, ctx),
        CommandPayload::DockListWindows { slot_id, anchor_id } => {
            dock::dock_list_windows(slot_id, anchor_id, inner)
        }
        CommandPayload::MonitorsList { force } => dock::monitors_list(force, inner),
        CommandPayload::DockAnchorCreate { anchor } => dock::dock_anchor_create(*anchor, inner),
        CommandPayload::DockAnchorUpdate {
            anchor,
            expected_draft_rev,
        } => dock::dock_anchor_update(*anchor, expected_draft_rev, inner),
        CommandPayload::DockAnchorDelete {
            anchor_id,
            reassign_to_anchor_id,
            expected_draft_rev,
        } => dock::dock_anchor_delete(anchor_id, reassign_to_anchor_id, expected_draft_rev, inner),
        CommandPayload::DockCaptureCurrentPosition {
            slot_id,
            expected_draft_rev,
            identity,
        } => dock::dock_capture_current_position(slot_id, expected_draft_rev, identity, inner, ctx),
    }
}

fn dispatch_dock_move_prod(inner: &Inner, mv: &crate::core::dock::PendingMove) {
    let h = windows::Win32::Foundation::HWND(mv.hwnd as *mut _);
    if mv.kind == crate::core::dock::MoveKind::ClearTopmost {
        let _ = crate::platform::win32::clear_window_topmost_async(h);
        return;
    }
    if mv.kind == crate::core::dock::MoveKind::MinimizeFollow {
        let _ = crate::platform::win32::show_window_async(
            h,
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWMINNOACTIVE,
        );
        return;
    }
    if mv.kind == crate::core::dock::MoveKind::RestoreFollow {
        let _ = crate::platform::win32::show_window_async(
            h,
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE,
        );
        let _ =
            crate::platform::win32::place_window_once(h, mv.last_outer, mv.expected_topmost, true);
        return;
    }
    if mv.kind.is_restore() {
        if let Some(orig) = inner
            .dock_runtime
            .original_state(mv.hwnd, mv.identity_epoch)
        {
            let _ = crate::platform::win32::restore_window_state_async(h, orig);
            return;
        }
    } else if (mv.expected_zoomed == Some(false) || mv.expected_iconic == Some(false))
        && crate::platform::win32::observe_window_state(h)
            .is_some_and(|obs| obs.is_zoomed || obs.is_iconic)
    {
        // Non-activating restore (`SW_SHOWNOACTIVATE`) prevents focus stealing on
        // group moves and rollbacks while un-maximizing/un-minimizing when needed.
        let _ = crate::platform::win32::show_window_async(
            h,
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE,
        );
    }
    let _ = crate::platform::win32::place_window_once(h, mv.last_outer, mv.expected_topmost, true);
    if mv.kind == crate::core::dock::MoveKind::GroupRollback {
        if mv.expected_zoomed == Some(true) {
            let _ = crate::platform::win32::show_window_async(
                h,
                windows::Win32::UI::WindowsAndMessaging::SW_SHOWMAXIMIZED,
            );
        } else if mv.expected_iconic == Some(true) {
            let _ = crate::platform::win32::show_window_async(
                h,
                windows::Win32::UI::WindowsAndMessaging::SW_SHOWMINNOACTIVE,
            );
        }
    }
}

/// Enforce strict v4 dock configuration validation across every Apply entry point.
pub(super) fn validate_dock_for_apply(
    dock: &crate::core::config::DockConfig,
) -> Result<(), ApiError> {
    dock.validate_strict()
        .map_err(|e| bad_request(e.to_string()))
}

fn match_window_target(
    exe_path: &str,
    title_contains: Option<&str>,
    class_name: Option<&str>,
    cand: &crate::core::engine_core::CandidateWindow,
) -> bool {
    if exe_path.trim().is_empty() {
        return false;
    }
    let exe_norm = settings::normalize_path_key(&cand.process_path);
    let exe_base = exe_norm.rsplit(['\\', '/']).next().unwrap_or("");
    if exe_base.is_empty() {
        return false;
    }
    let target = settings::normalize_path_key(exe_path);
    if target != exe_norm && target != exe_base {
        return false;
    }
    if let Some(title_filter) = title_contains {
        let needle = title_filter.trim();
        if !needle.is_empty() && !cand.title.to_lowercase().contains(&needle.to_lowercase()) {
            return false;
        }
    }
    if let Some(class_filter) = class_name {
        let expected = class_filter.trim();
        if !expected.is_empty() && !cand.class.eq_ignore_ascii_case(expected) {
            return false;
        }
    }
    true
}

/// Outcome of resolving a relative companion or App Anchor against live windows
/// with optional runtime-only retained manual 5-field identity.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RelativeWindowResolution {
    /// Unambiguously resolved (via retained manual identity or unique auto-match).
    Resolved(crate::api::dock::group_tx::ResolvedRelativeWindow),
    /// No matching live window found, or retained manual identity had a temporary
    /// `QueryFailure` (kept retained without falling back to ambiguous auto-match).
    NotReady,
    /// `>= 2` live windows matched and no valid retained manual identity selected one.
    Ambiguous(Vec<crate::platform::win32::WindowIdentity>),
}

/// Pure, testable relative window resolver with runtime-only manual identity retention:
/// - Checks `retained` first via `verify_identity`.
/// - **Retains** `retained` on `IdentityVerification::QueryFailure` (returns `NotReady`).
/// - **Clears** `retained` deterministically on `IdentityVerification::ConfirmedGoneOrReplaced`.
/// - On `Match`, resolves that exact window even if `>= 2` windows match the target criteria.
/// - Only when `retained` is `None` does auto-matching run; `>= 2` matches return `Ambiguous`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_relative_window_with_manual_retention<FId, FBuild, FAmbig>(
    windows: &[crate::core::engine_core::CandidateWindow],
    retained: &mut Option<crate::platform::win32::WindowIdentity>,
    exe_path: &str,
    title_contains: Option<&str>,
    class_name: Option<&str>,
    mut verify_identity: FId,
    mut build_resolved: FBuild,
    build_ambiguous: FAmbig,
) -> RelativeWindowResolution
where
    FId: FnMut(
        &crate::platform::win32::WindowIdentity,
    ) -> crate::platform::win32::IdentityVerification,
    FBuild: FnMut(
        &crate::core::engine_core::CandidateWindow,
    ) -> Option<crate::api::dock::group_tx::ResolvedRelativeWindow>,
    FAmbig: FnMut(
        &crate::core::engine_core::CandidateWindow,
    ) -> Option<crate::platform::win32::WindowIdentity>,
{
    if let Some(id) = retained.clone() {
        match verify_identity(&id) {
            crate::platform::win32::IdentityVerification::Match => {
                if let Some(cand) = windows.iter().find(|c| c.hwnd == id.hwnd) {
                    if match_window_target(exe_path, title_contains, class_name, cand) {
                        return build_resolved(cand)
                            .map(RelativeWindowResolution::Resolved)
                            .unwrap_or(RelativeWindowResolution::NotReady);
                    }
                }
                // Window is temporarily minimized/hidden or its title flickered; keep retained.
                return RelativeWindowResolution::NotReady;
            }
            crate::platform::win32::IdentityVerification::QueryFailure => {
                // Mandatory audit invariant: retain manually selected identity on temporary QueryFailure.
                return RelativeWindowResolution::NotReady;
            }
            crate::platform::win32::IdentityVerification::ConfirmedGoneOrReplaced => {
                *retained = None;
            }
        }
    }

    let matched: Vec<&crate::core::engine_core::CandidateWindow> = windows
        .iter()
        .filter(|c| match_window_target(exe_path, title_contains, class_name, c))
        .collect();
    match matched.len() {
        0 => RelativeWindowResolution::NotReady,
        1 => build_resolved(matched[0])
            .map(RelativeWindowResolution::Resolved)
            .unwrap_or(RelativeWindowResolution::NotReady),
        _ => {
            let candidates = matched
                .into_iter()
                .filter_map(build_ambiguous)
                .collect::<Vec<_>>();
            if candidates.len() >= 2 {
                RelativeWindowResolution::Ambiguous(candidates)
            } else {
                RelativeWindowResolution::NotReady
            }
        }
    }
}

pub(super) fn build_prod_resolved_relative_window(
    cand: &crate::core::engine_core::CandidateWindow,
) -> Option<crate::api::dock::group_tx::ResolvedRelativeWindow> {
    let h = windows::Win32::Foundation::HWND(cand.hwnd as *mut _);
    let identity = crate::platform::win32::capture_window_identity(h)?;
    let observed = crate::platform::win32::observe_window_state(h)?;
    // Skip minimized or hidden windows so iconic sentinel rects (-32000, -32000)
    // never enter the relative geometry solver.
    if observed.is_iconic || !observed.is_visible {
        return None;
    }
    let original_state = crate::platform::win32::capture_window_state(h);
    let pre_tx_state = crate::api::dock::group_tx::PreTxWindowState {
        is_zoomed: observed.is_zoomed,
        is_iconic: observed.is_iconic,
        is_topmost: observed.is_topmost,
    };
    let origin_monitor = crate::platform::win32::monitors::monitor_display_name_for_hwnd(cand.hwnd);
    Some(crate::api::dock::group_tx::ResolvedRelativeWindow {
        identity,
        identity_epoch: 0,
        current_rect: observed.visible,
        pre_tx_state,
        original_state,
        origin_monitor,
    })
}

pub(super) fn build_prod_ambiguous_candidate(
    cand: &crate::core::engine_core::CandidateWindow,
) -> Option<crate::platform::win32::WindowIdentity> {
    let h = windows::Win32::Foundation::HWND(cand.hwnd as *mut _);
    crate::platform::win32::capture_window_identity(h)
}

pub(crate) fn reconcile_relative_groups_prod(
    inner: &mut Inner,
    notifier: &crate::platform::native::NativeNotifier,
    shutdown: &ShutdownHandle,
    next_dock: &crate::core::config::DockConfig,
    apply_epoch: u64,
    now: Instant,
) {
    if shutdown.is_shutting_down()
        || inner.dock_runtime.is_shutting_down()
        || inner.dock_runtime.is_dispatch_paused()
        || !next_dock.enabled
    {
        return;
    }
    let has_relative_or_anchors = !next_dock.app_anchors.is_empty()
        || next_dock
            .slots
            .iter()
            .any(|s| s.enabled && !s.is_screen_edge());
    if !has_relative_or_anchors {
        return;
    }
    let monitors = if !inner.dock_runtime.cached_monitors.is_empty() {
        inner.dock_runtime.cached_monitors.clone()
    } else {
        let fresh = crate::platform::win32::monitors::enumerate_monitors();
        if !fresh.is_empty() {
            inner.dock_runtime.cached_monitors = fresh.clone();
        }
        fresh
    };
    reconcile_relative_groups_prod_with_monitors(
        inner,
        notifier,
        shutdown,
        next_dock,
        apply_epoch,
        &monitors,
        now,
    );
}

/// Reconcile relative/anchor groups using a caller-supplied monitor snapshot so
/// debounced topology settle passes reuse a single `EnumDisplayMonitors` call.
pub(crate) fn reconcile_relative_groups_prod_with_monitors(
    inner: &mut Inner,
    notifier: &crate::platform::native::NativeNotifier,
    shutdown: &ShutdownHandle,
    next_dock: &crate::core::config::DockConfig,
    apply_epoch: u64,
    monitors: &[crate::core::dock::MonitorInfo],
    now: Instant,
) {
    if shutdown.is_shutting_down()
        || inner.dock_runtime.is_shutting_down()
        || inner.dock_runtime.is_dispatch_paused()
        || !next_dock.enabled
    {
        return;
    }
    let has_relative_or_anchors = !next_dock.app_anchors.is_empty()
        || next_dock
            .slots
            .iter()
            .any(|s| s.enabled && !s.is_screen_edge());
    if !has_relative_or_anchors || monitors.is_empty() {
        return;
    }
    // Safe-failure gate: refuse multi-monitor relative writes if either
    // `zoneflow-worker` or `zoneflow-native` failed Per-Monitor V2 verification.
    if monitors.len() > 1 && !inner.effective_dpi_status(notifier).is_verified() {
        tracing::warn!(
            monitor_count = monitors.len(),
            "skipping multi-monitor relative dock reconciliation: Per-Monitor V2 DPI awareness is unverified"
        );
        return;
    }
    let min_px = inner.draft.settings.min_window_px.max(1);
    let windows = crate::platform::win32::enumerate_real_windows(min_px);
    let primary_effective = inner.effective_work_area_for_tiling().ok();
    // Pre-resolve App Anchors and Relative companion slots once per pass using
    // runtime-only retained manual 5-field identities (retained on temporary QueryFailure,
    // cleared on ConfirmedGoneOrReplaced), recording `Ambiguous` candidates when >= 2 match.
    let mut resolved_anchors: std::collections::HashMap<
        String,
        crate::api::dock::group_tx::ResolvedRelativeWindow,
    > = std::collections::HashMap::new();
    let mut maximized_anchors: std::collections::HashSet<String> = std::collections::HashSet::new();
    for anchor_cfg in &next_dock.app_anchors {
        let mut retained = inner
            .dock_runtime
            .manual_anchor_identities
            .get(&anchor_cfg.id)
            .map(|(_, id)| id.clone());
        let res = resolve_relative_window_with_manual_retention(
            &windows,
            &mut retained,
            &anchor_cfg.matcher.exe_path,
            anchor_cfg.matcher.title_contains.as_deref(),
            anchor_cfg.matcher.class_name.as_deref(),
            crate::platform::win32::verify_window_identity_detailed,
            build_prod_resolved_relative_window,
            build_prod_ambiguous_candidate,
        );
        if retained.is_none() {
            inner
                .dock_runtime
                .manual_anchor_identities
                .remove(&anchor_cfg.id);
        }
        match res {
            RelativeWindowResolution::Resolved(win) => {
                inner
                    .dock_runtime
                    .anchor_ambiguous_candidates
                    .remove(&anchor_cfg.id);
                if win.pre_tx_state.is_zoomed {
                    maximized_anchors.insert(anchor_cfg.id.clone());
                }
                resolved_anchors.insert(anchor_cfg.id.clone(), win);
            }
            RelativeWindowResolution::Ambiguous(cands) => {
                inner
                    .dock_runtime
                    .anchor_ambiguous_candidates
                    .insert(anchor_cfg.id.clone(), cands);
                inner.dock_runtime.mark_sse_state_dirty();
            }
            RelativeWindowResolution::NotReady => {
                inner
                    .dock_runtime
                    .anchor_ambiguous_candidates
                    .remove(&anchor_cfg.id);
            }
        }
    }

    let mut resolved_slots: std::collections::HashMap<
        String,
        crate::api::dock::group_tx::ResolvedRelativeWindow,
    > = std::collections::HashMap::new();
    for slot_cfg in &next_dock.slots {
        if !slot_cfg.enabled || slot_cfg.is_screen_edge() {
            continue;
        }
        if let crate::core::config::DockPlacement::Relative {
            anchor: crate::core::config::DockAnchorRef::App { anchor_id },
            on_anchor_maximize: crate::core::config::AnchorMaximizePolicy::YieldWhileMaximized,
            ..
        } = &slot_cfg.placement
        {
            if maximized_anchors.contains(anchor_id) {
                continue;
            }
        }
        let mut retained = inner
            .dock_runtime
            .manual_relative_companion_identities
            .get(&slot_cfg.id)
            .map(|(_, id)| id.clone());
        let res = resolve_relative_window_with_manual_retention(
            &windows,
            &mut retained,
            &slot_cfg.target.exe_path,
            slot_cfg.target.title_contains.as_deref(),
            slot_cfg.target.class_name.as_deref(),
            crate::platform::win32::verify_window_identity_detailed,
            build_prod_resolved_relative_window,
            build_prod_ambiguous_candidate,
        );
        if retained.is_none() {
            inner
                .dock_runtime
                .manual_relative_companion_identities
                .remove(&slot_cfg.id);
        }
        match res {
            RelativeWindowResolution::Resolved(win) => {
                if let Some(rt) = inner.dock_runtime.slots.get_mut(&slot_cfg.id) {
                    if rt.status == crate::api::dock::DockSlotStatus::Ambiguous {
                        rt.status = crate::api::dock::DockSlotStatus::Watching;
                    }
                    rt.ambiguous_candidates.clear();
                    rt.ambiguous_slot_config = None;
                }
                resolved_slots.insert(slot_cfg.id.clone(), win);
            }
            RelativeWindowResolution::Ambiguous(cands) => {
                let rt = inner
                    .dock_runtime
                    .slots
                    .entry(slot_cfg.id.clone())
                    .or_insert_with(|| {
                        crate::api::dock::ManagedSlotRuntime::new(
                            slot_cfg.id.clone(),
                            slot_cfg.side,
                            slot_cfg.reserve_space,
                        )
                    });
                rt.status = crate::api::dock::DockSlotStatus::Ambiguous;
                rt.ambiguous_candidates = cands;
                rt.ambiguous_slot_config = Some(slot_cfg.clone());
                inner.dock_runtime.mark_sse_state_dirty();
            }
            RelativeWindowResolution::NotReady => {
                if let Some(rt) = inner.dock_runtime.slots.get_mut(&slot_cfg.id) {
                    if rt.status == crate::api::dock::DockSlotStatus::Ambiguous {
                        rt.status = crate::api::dock::DockSlotStatus::Watching;
                        rt.ambiguous_candidates.clear();
                        rt.ambiguous_slot_config = None;
                    }
                }
            }
        }
    }

    let moves = crate::api::dock::group_tx::reconcile_relative_groups_for_config_with_native_gate(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        next_dock,
        apply_epoch,
        monitors,
        primary_effective,
        |anchor_cfg| resolved_anchors.get(&anchor_cfg.id).cloned(),
        |slot_cfg| resolved_slots.get(&slot_cfg.id).cloned(),
        crate::platform::win32::verify_window_identity_detailed,
        |hwnd| notifier.try_claim_dock_protected(hwnd),
        now,
    );
    notifier.sync_dock_protected(inner.dock_ownership.protected_hwnds());
    for mv in moves {
        if shutdown.is_shutting_down() {
            break;
        }
        dispatch_dock_move_prod(inner, &mv);
    }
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
    flush_pending_topmost_clears(inner, now);
    if !needs_snapback.is_empty() || changed {
        trigger_dock_relayout_prod(inner, &ctx.shutdown);
    }
    if !inner.dock_runtime.is_dispatch_paused() {
        let relative_moved = updates.iter().any(|&(hwnd, epoch)| {
            inner
                .dock_runtime
                .relative_bindings
                .values()
                .any(|b| b.hwnd == hwnd && (epoch == 0 || b.identity_epoch == epoch))
                && !inner
                    .dock_runtime
                    .active_relative_movesize_hwnds
                    .contains_key(&hwnd)
                && inner.dock_runtime.queue.active(hwnd).is_none()
                && !inner.dock_runtime.queue.is_quarantined(hwnd)
        });
        if relative_moved {
            let cfg = inner.matching_dock_config();
            let apply_epoch = inner.dock_runtime.active_apply_epoch();
            reconcile_relative_groups_prod(
                inner,
                &ctx.notifier,
                &ctx.shutdown,
                &cfg,
                apply_epoch,
                now,
            );
        }
    }
    ok()
}

fn flush_pending_topmost_clears(inner: &mut Inner, now: Instant) {
    let moves = crate::api::dock::coordinator::flush_pending_topmost_clears(
        &mut inner.dock_runtime,
        crate::platform::win32::verify_window_identity_detailed,
        now,
    );
    for mv in moves {
        dispatch_dock_move_prod(inner, &mv);
    }
}

pub(crate) fn dock_slot_matches_window(
    slot_cfg: &crate::core::config::DockSlotConfig,
    exe_norm: &str,
    exe_base: &str,
    title: &str,
    class_name: &str,
) -> bool {
    if class_name.eq_ignore_ascii_case(crate::core::web_panel::WEB_PANEL_HOST_CLASS) {
        return false;
    }
    if slot_cfg.target.exe_path.trim().is_empty() || exe_base.is_empty() {
        return false;
    }
    let target = settings::normalize_path_key(&slot_cfg.target.exe_path);
    if target != exe_norm && target != exe_base {
        return false;
    }
    if let Some(title_filter) = slot_cfg.target.title_contains.as_deref() {
        let needle = title_filter.trim();
        if !needle.is_empty() && !title.to_lowercase().contains(&needle.to_lowercase()) {
            return false;
        }
    }
    if let Some(class_filter) = slot_cfg.target.class_name.as_deref() {
        let expected = class_filter.trim();
        if !expected.is_empty() && !class_name.eq_ignore_ascii_case(expected) {
            return false;
        }
    }
    true
}

pub(crate) fn app_anchor_matches_window(
    anchor_cfg: &crate::core::config::AppAnchorConfig,
    exe_norm: &str,
    exe_base: &str,
    title: &str,
    class_name: &str,
) -> bool {
    if class_name.eq_ignore_ascii_case(crate::core::web_panel::WEB_PANEL_HOST_CLASS) {
        return false;
    }
    if anchor_cfg.matcher.exe_path.trim().is_empty() || exe_base.is_empty() {
        return false;
    }
    let target = settings::normalize_path_key(&anchor_cfg.matcher.exe_path);
    if target != exe_norm && target != exe_base {
        return false;
    }
    if let Some(title_filter) = anchor_cfg.matcher.title_contains.as_deref() {
        let needle = title_filter.trim();
        if !needle.is_empty() && !title.to_lowercase().contains(&needle.to_lowercase()) {
            return false;
        }
    }
    if let Some(class_filter) = anchor_cfg.matcher.class_name.as_deref() {
        let expected = class_filter.trim();
        if !expected.is_empty() && !class_name.eq_ignore_ascii_case(expected) {
            return false;
        }
    }
    true
}

/// Validate that attaching `slot_cfg` produces a valid, non-shed coordinated dock
/// geometry and valid reservation set against all existing requests and exclusions
/// BEFORE any window is claimed or moved.
#[cfg(test)]
pub(crate) fn validate_candidate_dock_slot_attach(
    runtime: &crate::api::dock::DockRuntime,
    slot_cfg: &crate::core::config::DockSlotConfig,
    raw: crate::core::engine_core::Rect,
) -> Result<crate::core::engine_core::Rect, String> {
    runtime.validate_candidate_slot_attach(slot_cfg, raw)
}

/// Evaluate all visible candidate windows against armed dock slots in a single pass.
///
/// Outcome of scanning existing windows for a single dock slot.
///
/// Distinguishes a true `NoMatch` (zero matching candidates, safe to auto-launch)
/// from `ExistingBlocked` (ambiguous/competing/rejected existing match — MUST NOT
/// launch a duplicate application) and `BusyRetry` (native mutation in progress).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DockScanSlotOutcome {
    Claimed,
    BusyRetry,
    ExistingBlocked,
    NoMatch,
}

/// Evaluates all eligible enabled dock slots against `candidates`, marking multi-window
/// matches as `Ambiguous`, multi-slot matches as `CompetingSlots`, and returning both
/// unambiguous 1-to-1 `(slot_id, hwnd)` pairs AND the set of all slots that matched at
/// least one candidate window (including ambiguous or competing slots).
pub(crate) fn select_dock_matches_with_status(
    dock_cfg: &crate::core::config::DockConfig,
    runtime: &mut crate::api::dock::DockRuntime,
    ownership: &crate::core::dock::DockOwnershipRegistry,
    candidates: &[crate::core::engine_core::CandidateWindow],
    target_slot_id: Option<&str>,
    include_startup_only: bool,
) -> (Vec<(String, isize)>, std::collections::HashSet<String>) {
    if !dock_cfg.enabled {
        return (Vec::new(), std::collections::HashSet::new());
    }
    let mut window_to_slots: std::collections::BTreeMap<isize, Vec<String>> =
        std::collections::BTreeMap::new();
    let mut slot_to_windows: std::collections::BTreeMap<String, Vec<isize>> =
        std::collections::BTreeMap::new();

    let mut protected_matched_slots: std::collections::HashSet<String> =
        std::collections::HashSet::new();

    for cand in candidates {
        let is_protected = ownership.is_dock_protected(cand.hwnd);
        let exe_norm = settings::normalize_path_key(&cand.process_path);
        let exe_base = exe_norm
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("")
            .to_string();
        for slot_cfg in &dock_cfg.slots {
            // Always evaluate ALL eligible enabled slots globally before filtering by
            // `target_slot_id` so cross-slot `CompetingSlots` conflicts are never hidden.
            if runtime.relative_bindings.contains_key(&slot_cfg.id) {
                continue;
            }
            let slot_rt = runtime.slots.get(&slot_cfg.id);
            if !crate::api::dock::events::is_slot_match_eligible(
                slot_cfg,
                slot_rt,
                include_startup_only,
            ) {
                continue;
            }
            if dock_slot_matches_window(slot_cfg, &exe_norm, &exe_base, &cand.title, &cand.class) {
                if is_protected {
                    // Already owned by another dock slot/anchor: never steal or mark
                    // competing/ambiguous, but record as matched so callers receive
                    // `ExistingBlocked` instead of `NoMatch` and never duplicate-launch.
                    if target_slot_id.is_none_or(|t| t == slot_cfg.id.as_str()) {
                        protected_matched_slots.insert(slot_cfg.id.clone());
                    }
                } else {
                    window_to_slots
                        .entry(cand.hwnd)
                        .or_default()
                        .push(slot_cfg.id.clone());
                    slot_to_windows
                        .entry(slot_cfg.id.clone())
                        .or_default()
                        .push(cand.hwnd);
                }
            }
        }
    }

    let mut matched_slots: std::collections::HashSet<String> = slot_to_windows
        .keys()
        .filter(|sid| target_slot_id.is_none_or(|t| t == sid.as_str()))
        .cloned()
        .collect();
    matched_slots.extend(protected_matched_slots);

    let mut competing_slots = std::collections::HashSet::new();
    let mut dirty = false;
    for slots in window_to_slots.values() {
        if slots.len() > 1 {
            for sid in slots {
                competing_slots.insert(sid.clone());
                if let Some(slot) = runtime.slots.get_mut(sid) {
                    slot.status = crate::api::dock::DockSlotStatus::CompetingSlots;
                    slot.last_error = Some("competing_dock_slots".into());
                    slot.ambiguous_candidates = slot_to_windows
                        .get(sid)
                        .map(|hs| {
                            hs.iter()
                                .filter_map(|&h| {
                                    crate::platform::win32::capture_window_identity(
                                        windows::Win32::Foundation::HWND(h as *mut _),
                                    )
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    slot.ambiguous_slot_config =
                        dock_cfg.slots.iter().find(|s| s.id == *sid).cloned();
                    dirty = true;
                }
            }
        }
    }

    let mut selected = Vec::new();
    for (sid, hwnds) in &slot_to_windows {
        if competing_slots.contains(sid) {
            continue;
        }
        if hwnds.len() > 1 {
            if let Some(slot) = runtime.slots.get_mut(sid) {
                slot.status = crate::api::dock::DockSlotStatus::Ambiguous;
                slot.last_error = Some("ambiguous_window".into());
                slot.ambiguous_candidates = hwnds
                    .iter()
                    .filter_map(|&h| {
                        crate::platform::win32::capture_window_identity(
                            windows::Win32::Foundation::HWND(h as *mut _),
                        )
                    })
                    .collect();
                slot.ambiguous_slot_config = dock_cfg.slots.iter().find(|s| s.id == *sid).cloned();
                dirty = true;
            }
            continue;
        }
        if let Some(&hwnd) = hwnds.first() {
            if target_slot_id.is_none_or(|t| t == sid)
                && window_to_slots.get(&hwnd).is_some_and(|s| s.len() == 1)
            {
                selected.push((sid.clone(), hwnd));
            }
        }
    }

    if dirty {
        runtime.mark_sse_state_dirty();
    }
    (selected, matched_slots)
}

/// Marks multi-window matches as `Ambiguous`, multi-slot matches as `CompetingSlots`,
/// and returns ONLY unambiguous 1-to-1 `(slot_id, hwnd)` pairs.
pub(crate) fn select_unambiguous_dock_matches(
    dock_cfg: &crate::core::config::DockConfig,
    runtime: &mut crate::api::dock::DockRuntime,
    ownership: &crate::core::dock::DockOwnershipRegistry,
    candidates: &[crate::core::engine_core::CandidateWindow],
    target_slot_id: Option<&str>,
    include_startup_only: bool,
) -> Vec<(String, isize)> {
    select_dock_matches_with_status(
        dock_cfg,
        runtime,
        ownership,
        candidates,
        target_slot_id,
        include_startup_only,
    )
    .0
}

/// Verify that a `WindowShown` candidate `(slot_id, shown)` is globally unambiguous
/// against all visible `existing_candidates` using [`select_unambiguous_dock_matches`]
/// (detecting both multi-window `Ambiguous` and multi-slot `CompetingSlots`).
pub(crate) fn verify_window_shown_unambiguous_in_candidates(
    dock_cfg: &crate::core::config::DockConfig,
    runtime: &mut crate::api::dock::DockRuntime,
    ownership: &crate::core::dock::DockOwnershipRegistry,
    slot_id: &str,
    shown: crate::core::engine_core::CandidateWindow,
    existing_candidates: &[crate::core::engine_core::CandidateWindow],
) -> bool {
    let hwnd = shown.hwnd;
    let mut windows = existing_candidates.to_vec();
    if !windows.iter().any(|w| w.hwnd == hwnd) {
        windows.push(shown);
    }
    let selected = select_unambiguous_dock_matches(
        dock_cfg,
        runtime,
        ownership,
        &windows,
        Some(slot_id),
        false,
    );
    selected.iter().any(|(sid, h)| sid == slot_id && *h == hwnd)
}

#[allow(clippy::too_many_arguments)]
fn claim_and_attach_dock_window(
    inner: &mut Inner,
    notifier: &crate::platform::native::NativeNotifier,
    shutdown: &ShutdownHandle,
    dock_cfg: &crate::core::config::DockConfig,
    slot_id: &str,
    hwnd: isize,
    raw: crate::core::engine_core::Rect,
    now: Instant,
) -> DockScanSlotOutcome {
    let h = windows::Win32::Foundation::HWND(hwnd as *mut _);
    let Some(identity) = crate::platform::win32::capture_window_identity(h) else {
        return DockScanSlotOutcome::ExistingBlocked;
    };
    claim_and_attach_dock_identity(
        inner, notifier, shutdown, dock_cfg, slot_id, identity, raw, now,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn claim_and_attach_dock_identity(
    inner: &mut Inner,
    notifier: &crate::platform::native::NativeNotifier,
    shutdown: &ShutdownHandle,
    dock_cfg: &crate::core::config::DockConfig,
    slot_id: &str,
    identity: crate::platform::win32::WindowIdentity,
    raw: crate::core::engine_core::Rect,
    now: Instant,
) -> DockScanSlotOutcome {
    if inner
        .dock_runtime
        .relative_bindings
        .get(slot_id)
        .is_some_and(|b| inner.dock_runtime.is_hwnd_restoring(b.hwnd))
    {
        return DockScanSlotOutcome::NoMatch;
    }
    let cur_epoch = inner.dock_runtime.apply_epoch();
    let active_target = inner
        .dock_runtime
        .pending_apply_slots
        .get(slot_id)
        .filter(|e| e.apply_epoch > 0 && e.apply_epoch == cur_epoch)
        .map(|e| e.config.target.clone())
        .or_else(|| {
            dock_cfg
                .slots
                .iter()
                .find(|s| s.id == slot_id)
                .map(|s| s.target.clone())
        });
    let outcome = crate::api::dock::events::attach_validated_dock_window(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        dock_cfg,
        slot_id,
        identity.clone(),
        raw,
        now,
        crate::platform::win32::verify_window_identity_detailed,
        |target_h| {
            crate::platform::win32::capture_window_state(windows::Win32::Foundation::HWND(
                target_h as *mut _,
            ))
        },
        |ownership, target_h, sid| {
            let was_dirty = ownership.is_dirty();
            let prev_protected = ownership.is_dock_protected(target_h);
            ownership.claim_tentative(target_h, sid, false)?;
            if !notifier.try_claim_dock_protected(target_h) {
                if !prev_protected {
                    ownership.release_hwnd(target_h);
                    if !was_dirty {
                        ownership.mark_synced();
                    }
                }
                return Err("native_mutation_in_progress".to_string());
            }
            if !was_dirty {
                ownership.mark_synced();
            }
            Ok(())
        },
        |ownership, target_h| {
            ownership.release_hwnd(target_h);
            notifier.sync_dock_protected(ownership.protected_hwnds());
            ownership.mark_synced();
        },
        |target_h| {
            crate::platform::win32::observe_window_state(windows::Win32::Foundation::HWND(
                target_h as *mut _,
            ))
            .map(|o| o.visible)
            .unwrap_or(raw)
        },
    );
    match outcome {
        crate::api::dock::events::AttachAttemptOutcome::Attached(moves) => {
            for mv in moves {
                if shutdown.is_shutting_down() {
                    break;
                }
                dispatch_dock_move_prod(inner, &mv);
            }
            DockScanSlotOutcome::Claimed
        }
        crate::api::dock::events::AttachAttemptOutcome::BusyRetry
        | crate::api::dock::events::AttachAttemptOutcome::QueryFailure => {
            if let Some(target) = active_target {
                crate::api::dock::events::queue_busy_claim_retry(
                    &mut inner.dock_runtime,
                    slot_id.to_string(),
                    target,
                    identity,
                    now,
                );
                DockScanSlotOutcome::BusyRetry
            } else {
                DockScanSlotOutcome::ExistingBlocked
            }
        }
        crate::api::dock::events::AttachAttemptOutcome::Rejected => {
            DockScanSlotOutcome::ExistingBlocked
        }
    }
}

/// Bounded startup/reconcile scan of existing visible top-level windows against
/// armed dock slots (§6.2), returning per-slot [`DockScanSlotOutcome`] so callers
/// never launch duplicate applications when a matching window already exists (even
/// when ambiguous, competing, busy, or rejected).
pub(crate) fn scan_existing_windows_for_dock_detailed(
    inner: &mut Inner,
    notifier: &crate::platform::native::NativeNotifier,
    shutdown: &ShutdownHandle,
    dock_cfg: &crate::core::config::DockConfig,
    target_slot_id: Option<&str>,
    now: Instant,
    include_startup_only: bool,
) -> std::collections::HashMap<String, DockScanSlotOutcome> {
    let mut outcomes = std::collections::HashMap::new();
    if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() || !dock_cfg.enabled {
        return outcomes;
    }
    let raw = inner.raw_work_area();
    let min_px = inner.draft.settings.min_window_px.max(1);
    let windows = crate::platform::win32::enumerate_real_windows(min_px);
    let (matches, matched_slots) = select_dock_matches_with_status(
        dock_cfg,
        &mut inner.dock_runtime,
        &inner.dock_ownership,
        &windows,
        target_slot_id,
        include_startup_only,
    );
    for sid in matched_slots {
        outcomes.insert(sid, DockScanSlotOutcome::ExistingBlocked);
    }
    let mut relative_slot_ids: Vec<String> = Vec::new();
    for (slot_id, hwnd) in matches {
        if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
            inner.dock_runtime.begin_shutdown();
            break;
        }
        let is_relative = dock_cfg
            .slots
            .iter()
            .find(|s| s.id == slot_id)
            .is_some_and(|s| !s.is_screen_edge());
        if is_relative {
            relative_slot_ids.push(slot_id);
            continue;
        }
        let res = claim_and_attach_dock_window(
            inner, notifier, shutdown, dock_cfg, &slot_id, hwnd, raw, now,
        );
        outcomes.insert(slot_id, res);
        if target_slot_id.is_some() && res == DockScanSlotOutcome::Claimed {
            break;
        }
    }
    if !relative_slot_ids.is_empty()
        && !shutdown.is_shutting_down()
        && !inner.dock_runtime.is_shutting_down()
    {
        let apply_epoch = inner.dock_runtime.active_apply_epoch();
        reconcile_relative_groups_prod(inner, notifier, shutdown, dock_cfg, apply_epoch, now);
        for sid in relative_slot_ids {
            let claimed = inner.dock_runtime.relative_bindings.contains_key(&sid)
                || inner
                    .dock_runtime
                    .active_group_transactions
                    .values()
                    .any(|tx| tx.participants.iter().any(|p| p.id == sid));
            outcomes.insert(
                sid,
                if claimed {
                    DockScanSlotOutcome::Claimed
                } else {
                    DockScanSlotOutcome::ExistingBlocked
                },
            );
        }
    }
    outcomes
}

/// Scan existing windows for a single slot using the active matching dock config
/// (applied slots overlaid with current-epoch pending Apply slots actively awaiting
/// a launched window or busy-claim retry).
pub(crate) fn scan_existing_windows_for_dock_slot(
    inner: &mut Inner,
    notifier: &crate::platform::native::NativeNotifier,
    shutdown: &ShutdownHandle,
    slot_id: &str,
    now: Instant,
) -> DockScanSlotOutcome {
    let dock_cfg = inner.matching_dock_config();
    scan_existing_windows_for_dock_detailed(
        inner,
        notifier,
        shutdown,
        &dock_cfg,
        Some(slot_id),
        now,
        true,
    )
    .remove(slot_id)
    .unwrap_or(DockScanSlotOutcome::NoMatch)
}

/// Scan existing windows for unattached slots using the single authoritative
/// matching dock config (used by overflow recovery and startup-hook reconciliation).
pub(crate) fn scan_existing_windows_for_dock(
    inner: &mut Inner,
    notifier: &crate::platform::native::NativeNotifier,
    shutdown: &ShutdownHandle,
    target_slot_id: Option<&str>,
    now: Instant,
) -> bool {
    let dock_cfg = inner.matching_dock_config();
    scan_existing_windows_for_dock_detailed(
        inner,
        notifier,
        shutdown,
        &dock_cfg,
        target_slot_id,
        now,
        false,
    )
    .values()
    .any(|o| *o == DockScanSlotOutcome::Claimed)
}

/// Finalize an unattached, non-busy pending Apply slot after scanning (and optional launch).
///
/// Rejected/ambiguous/competing attachments (`ExistingBlocked`) and failed launches
/// MUST NEVER promote the candidate config into `applied_dock_slots`: they fail the
/// pending Apply entry and restore `last_requests` from the prior applied config.
pub(crate) fn finalize_unattached_apply_slot_outcome(
    runtime: &mut crate::api::dock::DockRuntime,
    slot_id: &str,
    raw: crate::core::engine_core::Rect,
    epoch: u64,
    failed_or_blocked: bool,
) {
    if failed_or_blocked {
        runtime.fail_pending_apply_slot(slot_id, epoch, 0);
        if let Some(slot) = runtime.slots.get_mut(slot_id) {
            slot.startup_match_deadline = None;
        }
        if let Some(prev_cfg) = runtime.applied_dock_slots.get(slot_id).cloned() {
            let _ = runtime.ensure_slot_and_request(&prev_cfg, raw);
        } else {
            runtime.last_requests.retain(|r| r.slot_id != slot_id);
        }
    } else {
        let _ = runtime.settle_pending_apply_slot(slot_id, epoch, 0);
    }
}

/// Reconcile live docks against `next_dock` for explicit Apply / LaunchArrange /
/// ProfileApply / Reload commands (§7.2).
///
/// - When `stage_epoch` is `true`, calls `begin_dock_apply_epoch(next_dock)`.
/// - Detaches attached slots in `pending_apply_removals` (or settles unattached removals).
/// - Ensures runtime slot state & requests for all enabled slots in `next_dock`.
/// - Scans existing windows for unattached slots, optionally launching missing
///   `auto_launch_on_startup` slots when `allow_launch` is `true`, and promotes
///   remaining unattached watching slots so `WindowShown` can match them.
/// - Dispatches coordinated relayout for all attached slots so their pending Apply
///   entries settle ONLY when their originating transactions verify.
pub(crate) fn reconcile_live_docks_for_config(
    inner: &mut Inner,
    notifier: &crate::platform::native::NativeNotifier,
    shutdown: &ShutdownHandle,
    next_dock: &crate::core::config::DockConfig,
    allow_launch: bool,
    now: Instant,
    stage_epoch: bool,
) {
    if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
        return;
    }
    let has_live_or_pending = !inner.dock_runtime.applied_dock_slots.is_empty()
        || !inner.dock_runtime.applied_dock_anchors.is_empty()
        || !inner.dock_runtime.slots.is_empty()
        || !inner.dock_runtime.pending_apply_slots.is_empty()
        || !inner.dock_runtime.pending_apply_removals.is_empty()
        || !inner.dock_runtime.pending_apply_anchors.is_empty()
        || !inner.dock_runtime.pending_apply_anchor_removals.is_empty()
        || !inner.dock_runtime.relative_bindings.is_empty()
        || (next_dock.enabled
            && (next_dock.slots.iter().any(|s| s.enabled) || !next_dock.app_anchors.is_empty()));
    if !has_live_or_pending {
        if stage_epoch {
            inner.dock_runtime.applied_dock_global = next_dock.clone();
        }
        return;
    }

    let epoch = if stage_epoch {
        inner.dock_runtime.clear_runtime_overrides();
        inner.begin_dock_apply_epoch(next_dock)
    } else {
        0
    };
    let raw = inner.raw_work_area();

    // 1. Reconcile removals (disabled/deleted slots, or all slots when dock is disabled).
    let removal_ids: Vec<String> = if stage_epoch {
        inner
            .dock_runtime
            .pending_apply_removals
            .keys()
            .cloned()
            .collect()
    } else {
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
        let mut live_ids: std::collections::BTreeSet<String> =
            inner.dock_runtime.slots.keys().cloned().collect();
        live_ids.extend(
            inner
                .dock_runtime
                .committed_reservations
                .iter()
                .map(|r| r.slot_id.clone()),
        );
        live_ids.extend(inner.dock_runtime.occupied_exclusions.keys().cloned());
        live_ids.extend(inner.dock_runtime.pending_apply_slots.keys().cloned());
        live_ids.extend(
            inner
                .dock_runtime
                .relative_bindings
                .iter()
                .filter(|(_, binding)| {
                    matches!(binding.owner_key, crate::core::dock::DockOwnerKey::Slot(_))
                })
                .map(|(id, _)| id.clone()),
        );
        live_ids
            .into_iter()
            .filter(|id| !enabled_ids.contains(id.as_str()))
            .collect()
    };
    for sid in removal_ids {
        inner
            .dock_runtime
            .last_requests
            .retain(|r| r.slot_id != sid);
        if !stage_epoch {
            // Runtime toggle-off cancels conflicting pending Apply entries, startup
            // match deadlines, busy-claim retries, and ambiguity state for `sid`
            // without mutating `applied_dock_slots` or creating an Apply epoch.
            inner.dock_runtime.pending_apply_slots.remove(&sid);
            inner.dock_runtime.busy_claims.retain(|b| b.slot_id != sid);
            if let Some(rt) = inner.dock_runtime.slots.get_mut(&sid) {
                rt.startup_match_deadline = None;
                rt.ambiguous_candidates.clear();
                rt.ambiguous_slot_config = None;
                rt.pending_manual_attach = None;
            }
        }
        let attached_hwnd = inner
            .dock_runtime
            .slots
            .get(&sid)
            .and_then(|s| s.attached_hwnd());
        if let Some(hwnd) = attached_hwnd {
            let current = crate::platform::win32::observe_window_state(
                windows::Win32::Foundation::HWND(hwnd as *mut _),
            )
            .map(|o| o.visible)
            .unwrap_or(raw);
            match crate::api::dock::coordinator::detach_slot_with_kind(
                &mut inner.dock_runtime,
                &sid,
                raw,
                current,
                crate::core::dock::MoveKind::DetachRestore,
                now,
            ) {
                Ok(Some(mv)) => dispatch_dock_move_prod(inner, &mv),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(slot_id = %sid, error = %e, "dock removal detach failed");
                }
            }
        } else if let Some(binding) = inner.dock_runtime.relative_bindings.get(&sid).cloned() {
            let current = crate::platform::win32::observe_window_state(
                windows::Win32::Foundation::HWND(binding.hwnd as *mut _),
            )
            .map(|o| o.visible)
            .unwrap_or(raw);
            let restore_override = inner
                .dock_runtime
                .applied_dock_slots
                .get(&sid)
                .or_else(|| next_dock.slots.iter().find(|s| s.id == sid))
                .or_else(|| inner.draft.dock.slots.iter().find(|s| s.id == sid))
                .filter(|c| c.remember_floating_rect)
                .and_then(|c| c.saved_floating_rect.as_ref())
                .map(|r| crate::core::engine_core::Rect {
                    x: r.x,
                    y: r.y,
                    w: r.w,
                    h: r.h,
                });
            if let Some(mv) =
                crate::api::dock::coordinator::detach_relative_binding_with_restore_rect(
                    &mut inner.dock_runtime,
                    &mut inner.dock_ownership,
                    &sid,
                    current,
                    restore_override,
                    if stage_epoch { epoch } else { 0 },
                    crate::platform::win32::verify_window_identity_detailed,
                    now,
                )
            {
                dispatch_dock_move_prod(inner, &mv);
            }
        } else {
            let has_active_or_quarantined = inner
                .dock_runtime
                .slots
                .get(&sid)
                .is_some_and(|s| s.status == crate::api::dock::DockSlotStatus::Quarantined)
                || inner
                    .dock_runtime
                    .transaction_identities
                    .values()
                    .any(|(tx_sid, _)| tx_sid == &sid);
            if !has_active_or_quarantined {
                if stage_epoch {
                    let _ = inner
                        .dock_runtime
                        .settle_pending_apply_removal(&sid, epoch, 0);
                    inner.dock_runtime.slots.remove(&sid);
                } else if let Some(rt) = inner.dock_runtime.slots.get_mut(&sid) {
                    rt.status = crate::api::dock::DockSlotStatus::Disabled;
                }
                inner.dock_runtime.relative_occupancy.remove(&sid);
                inner
                    .dock_ownership
                    .release_owner(&crate::core::dock::DockOwnerKey::Slot(sid.clone()));
                inner
                    .dock_runtime
                    .committed_reservations
                    .retain(|r| r.slot_id != sid);
                inner.dock_runtime.occupied_exclusions.remove(&sid);
            }
        }
    }

    // 1a. Reconcile removed / disabled Stage 2 app anchors: restore any bound `MakeRoomTarget`
    //     window via `PendingMoveQueue` (`DetachRestore`) before releasing ownership, occupancy,
    //     `make_room_accepted_envelopes`, or settling `pending_apply_anchor_removals`.
    let anchor_removal_ids: Vec<String> = if stage_epoch {
        inner
            .dock_runtime
            .pending_apply_anchor_removals
            .keys()
            .cloned()
            .collect()
    } else if !next_dock.enabled {
        inner
            .dock_runtime
            .applied_dock_anchors
            .keys()
            .chain(inner.dock_runtime.make_room_accepted_envelopes.keys())
            .cloned()
            .chain(
                inner
                    .dock_runtime
                    .relative_bindings
                    .iter()
                    .filter(|(_, b)| {
                        matches!(b.owner_key, crate::core::dock::DockOwnerKey::AnchorGroup(_))
                    })
                    .map(|(id, _)| id.clone()),
            )
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    } else {
        Vec::new()
    };
    for aid in anchor_removal_ids {
        if let Some(binding) = inner.dock_runtime.relative_bindings.get(&aid).cloned() {
            let current = crate::platform::win32::observe_window_state(
                windows::Win32::Foundation::HWND(binding.hwnd as *mut _),
            )
            .map(|o| o.visible)
            .unwrap_or(raw);
            if let Some(mv) = crate::api::dock::coordinator::detach_relative_binding(
                &mut inner.dock_runtime,
                &mut inner.dock_ownership,
                &aid,
                current,
                if stage_epoch { epoch } else { 0 },
                crate::platform::win32::verify_window_identity_detailed,
                now,
            ) {
                dispatch_dock_move_prod(inner, &mv);
            }
        } else {
            let has_active_tx = inner
                .dock_runtime
                .active_group_transactions
                .contains_key(&aid)
                || inner
                    .dock_runtime
                    .transaction_identities
                    .values()
                    .any(|(tx_owner, _)| tx_owner == &aid);
            if !has_active_tx {
                if stage_epoch {
                    let _ = inner
                        .dock_runtime
                        .settle_pending_apply_anchor_removal(&aid, epoch, 0);
                }
                inner.dock_runtime.relative_occupancy.remove(&aid);
                inner.dock_runtime.make_room_accepted_envelopes.remove(&aid);
                inner
                    .dock_ownership
                    .release_owner(&crate::core::dock::DockOwnerKey::AnchorGroup(aid));
            }
        }
    }
    notifier.sync_dock_protected(inner.dock_ownership.protected_hwnds());
    // 1b. Detach any already-attached enabled slot whose target identity changed
    //     in this Apply epoch BEFORE seeding/scanning, so the old window restores
    //     cleanly via PendingMoveQueue instead of remaining docked under the new target.
    if next_dock.enabled {
        for slot_cfg in &next_dock.slots {
            if !slot_cfg.enabled {
                continue;
            }
            let target_changed = inner
                .dock_runtime
                .slots
                .get(&slot_cfg.id)
                .and_then(|s| s.bound_target.as_ref())
                .is_some_and(|bt| *bt != slot_cfg.target)
                || inner
                    .dock_runtime
                    .applied_dock_slots
                    .get(&slot_cfg.id)
                    .is_some_and(|prev| prev.target != slot_cfg.target);
            let placement_mode_changed = inner
                .dock_runtime
                .applied_dock_slots
                .get(&slot_cfg.id)
                .is_some_and(|prev| prev.is_screen_edge() != slot_cfg.is_screen_edge())
                || (slot_cfg.is_screen_edge()
                    && inner
                        .dock_runtime
                        .relative_bindings
                        .contains_key(&slot_cfg.id))
                || (!slot_cfg.is_screen_edge()
                    && inner
                        .dock_runtime
                        .slots
                        .get(&slot_cfg.id)
                        .and_then(|s| s.attached_hwnd())
                        .is_some());
            if !target_changed && !placement_mode_changed {
                continue;
            }
            if let Some(rt) = inner.dock_runtime.slots.get_mut(&slot_cfg.id) {
                if rt
                    .pending_manual_attach
                    .as_ref()
                    .is_some_and(|(t, _)| *t != slot_cfg.target)
                {
                    rt.pending_manual_attach = None;
                }
            }
            if let Some(hwnd) = inner
                .dock_runtime
                .slots
                .get(&slot_cfg.id)
                .and_then(|s| s.attached_hwnd())
            {
                let current = crate::platform::win32::observe_window_state(
                    windows::Win32::Foundation::HWND(hwnd as *mut _),
                )
                .map(|o| o.visible)
                .unwrap_or(raw);
                match crate::api::dock::coordinator::detach_slot_with_kind(
                    &mut inner.dock_runtime,
                    &slot_cfg.id,
                    raw,
                    current,
                    crate::core::dock::MoveKind::DetachRestore,
                    now,
                ) {
                    Ok(Some(mv)) => dispatch_dock_move_prod(inner, &mv),
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!(
                            slot_id = %slot_cfg.id,
                            error = %e,
                            "dock target-change detach failed"
                        );
                    }
                }
            } else if let Some(binding) = inner
                .dock_runtime
                .relative_bindings
                .get(&slot_cfg.id)
                .cloned()
            {
                let current = crate::platform::win32::observe_window_state(
                    windows::Win32::Foundation::HWND(binding.hwnd as *mut _),
                )
                .map(|o| o.visible)
                .unwrap_or(raw);
                let restore_override = inner
                    .dock_runtime
                    .applied_dock_slots
                    .get(&slot_cfg.id)
                    .or(Some(slot_cfg))
                    .filter(|c| c.remember_floating_rect)
                    .and_then(|c| c.saved_floating_rect.as_ref())
                    .map(|r| crate::core::engine_core::Rect {
                        x: r.x,
                        y: r.y,
                        w: r.w,
                        h: r.h,
                    });
                if let Some(mv) =
                    crate::api::dock::coordinator::detach_relative_binding_with_restore_rect(
                        &mut inner.dock_runtime,
                        &mut inner.dock_ownership,
                        &slot_cfg.id,
                        current,
                        restore_override,
                        0,
                        crate::platform::win32::verify_window_identity_detailed,
                        now,
                    )
                {
                    dispatch_dock_move_prod(inner, &mv);
                }
            }
        }
        for anchor_cfg in &next_dock.app_anchors {
            let anchor_changed = inner
                .dock_runtime
                .applied_dock_anchors
                .get(&anchor_cfg.id)
                .is_some_and(|prev| {
                    prev.matcher != anchor_cfg.matcher || prev.mode != anchor_cfg.mode
                });
            if !anchor_changed {
                continue;
            }
            if let Some(binding) = inner
                .dock_runtime
                .relative_bindings
                .get(&anchor_cfg.id)
                .cloned()
            {
                let current = crate::platform::win32::observe_window_state(
                    windows::Win32::Foundation::HWND(binding.hwnd as *mut _),
                )
                .map(|o| o.visible)
                .unwrap_or(raw);
                if let Some(mv) = crate::api::dock::coordinator::detach_relative_binding(
                    &mut inner.dock_runtime,
                    &mut inner.dock_ownership,
                    &anchor_cfg.id,
                    current,
                    0,
                    crate::platform::win32::verify_window_identity_detailed,
                    now,
                ) {
                    dispatch_dock_move_prod(inner, &mv);
                }
            }
        }
        notifier.sync_dock_protected(inner.dock_ownership.protected_hwnds());
    }

    // 2. Seed/update enabled slots and requests.
    if next_dock.enabled {
        for slot_cfg in &next_dock.slots {
            if !slot_cfg.enabled {
                continue;
            }
            let _ = inner.dock_runtime.ensure_slot_and_request(slot_cfg, raw);
        }

        // 3. Scan existing windows against `next_dock` for unattached slots while they
        //    are still in `pending_apply_slots`, so any immediate attach binds its
        //    `apply_epoch` and `originating_tx_id`.
        let scan_outcomes = scan_existing_windows_for_dock_detailed(
            inner,
            notifier,
            shutdown,
            next_dock,
            None,
            now,
            allow_launch,
        );

        // 4. For slots that are still unattached and NOT awaiting a PendingBusyClaim
        //    retry:
        //    - NEVER promote rejected/ambiguous/competing attachments (`ExistingBlocked`)
        //      or failed launches into `applied_dock_slots`: call `fail_pending_apply_slot`
        //      and restore `last_requests` from the prior applied config instead.
        //    - Launch ONLY when `scan_outcome == NoMatch`, and immediately run a
        //      post-launch matching check so fast-starting apps attach right away.
        for slot_cfg in &next_dock.slots {
            if !slot_cfg.enabled || !slot_cfg.is_screen_edge() {
                continue;
            }
            let is_attached = inner
                .dock_runtime
                .slots
                .get(&slot_cfg.id)
                .is_some_and(|s| s.attached_hwnd().is_some());
            let has_pending_busy = inner
                .dock_runtime
                .busy_claims
                .iter()
                .any(|b| b.slot_id == slot_cfg.id);
            let scan_outcome = scan_outcomes
                .get(&slot_cfg.id)
                .copied()
                .unwrap_or(DockScanSlotOutcome::NoMatch);
            if !is_attached && !has_pending_busy {
                if scan_outcome == DockScanSlotOutcome::ExistingBlocked {
                    if stage_epoch {
                        finalize_unattached_apply_slot_outcome(
                            &mut inner.dock_runtime,
                            &slot_cfg.id,
                            raw,
                            epoch,
                            true,
                        );
                    }
                    continue;
                }
                let mut launch_failed = false;
                let mut post_launch_outcome = DockScanSlotOutcome::NoMatch;
                let suppressed_or_quarantined =
                    inner.dock_runtime.slots.get(&slot_cfg.id).is_some_and(|s| {
                        s.auto_reattach_suppressed
                            || s.status == crate::api::dock::DockSlotStatus::Quarantined
                    });
                if allow_launch
                    && slot_cfg.auto_launch_on_startup
                    && !suppressed_or_quarantined
                    && scan_outcome == DockScanSlotOutcome::NoMatch
                {
                    match crate::platform::win32::launch_dock_target(&slot_cfg.target) {
                        Ok(()) => {
                            if let Some(slot) = inner.dock_runtime.slots.get_mut(&slot_cfg.id) {
                                slot.startup_match_deadline =
                                    Some(now + crate::api::dock::STARTUP_MATCH_DEADLINE);
                                slot.last_error = None;
                            }
                            post_launch_outcome = scan_existing_windows_for_dock_detailed(
                                inner,
                                notifier,
                                shutdown,
                                next_dock,
                                Some(&slot_cfg.id),
                                now,
                                true,
                            )
                            .remove(&slot_cfg.id)
                            .unwrap_or(DockScanSlotOutcome::NoMatch);
                        }
                        Err(e) => {
                            launch_failed = true;
                            if let Some(slot) = inner.dock_runtime.slots.get_mut(&slot_cfg.id) {
                                slot.last_error = Some(e.clone());
                            }
                            tracing::warn!(slot_id = %slot_cfg.id, error = %e, "dock target launch failed");
                        }
                    }
                }
                let now_attached = inner
                    .dock_runtime
                    .slots
                    .get(&slot_cfg.id)
                    .is_some_and(|s| s.attached_hwnd().is_some());
                let now_pending_busy = inner
                    .dock_runtime
                    .busy_claims
                    .iter()
                    .any(|b| b.slot_id == slot_cfg.id);
                let awaiting_launched_window = inner
                    .dock_runtime
                    .slots
                    .get(&slot_cfg.id)
                    .is_some_and(|s| s.startup_match_deadline.is_some());
                let failed_or_blocked =
                    launch_failed || post_launch_outcome == DockScanSlotOutcome::ExistingBlocked;
                if stage_epoch
                    && !now_attached
                    && !now_pending_busy
                    && (!awaiting_launched_window || failed_or_blocked)
                {
                    finalize_unattached_apply_slot_outcome(
                        &mut inner.dock_runtime,
                        &slot_cfg.id,
                        raw,
                        epoch,
                        failed_or_blocked,
                    );
                }
            }
        }

        // 5. Trigger coordinated relayout for any attached slots whose config or sibling
        //    reservations changed in this Apply epoch or runtime toggle.
        let has_attached = inner
            .dock_runtime
            .slots
            .values()
            .any(|s| s.attached_hwnd().is_some());
        if has_attached {
            trigger_dock_relayout_prod(inner, shutdown);
        }

        // 5b. Prune stale manual ambiguity identities on Apply/Reload config changes,
        //     reconcile Stage 2 relative / Make-Room dock groups through ActiveGroupTransaction,
        //     and honor `auto_launch_on_startup` for unbound non-ambiguous Relative slots.
        if stage_epoch {
            inner
                .dock_runtime
                .prune_manual_identities_for_config(next_dock);
        }
        reconcile_relative_groups_prod(inner, notifier, shutdown, next_dock, epoch, now);
        if allow_launch {
            let mut launched_any_relative = false;
            for slot_cfg in &next_dock.slots {
                if !slot_cfg.enabled
                    || slot_cfg.is_screen_edge()
                    || !slot_cfg.auto_launch_on_startup
                {
                    continue;
                }
                let bound_or_active = inner
                    .dock_runtime
                    .relative_bindings
                    .contains_key(&slot_cfg.id)
                    || inner
                        .dock_runtime
                        .active_group_transactions
                        .values()
                        .any(|tx| tx.participants.iter().any(|p| p.id == slot_cfg.id));
                let suppressed_or_quarantined =
                    inner.dock_runtime.slots.get(&slot_cfg.id).is_some_and(|s| {
                        s.auto_reattach_suppressed
                            || s.status == crate::api::dock::DockSlotStatus::Quarantined
                    });
                if bound_or_active || suppressed_or_quarantined {
                    continue;
                }
                let scan_outcome = scan_existing_windows_for_dock_detailed(
                    inner,
                    notifier,
                    shutdown,
                    next_dock,
                    Some(&slot_cfg.id),
                    now,
                    true,
                )
                .remove(&slot_cfg.id)
                .unwrap_or(DockScanSlotOutcome::NoMatch);
                if scan_outcome == DockScanSlotOutcome::NoMatch {
                    match crate::platform::win32::launch_dock_target(&slot_cfg.target) {
                        Ok(()) => {
                            let rt = inner
                                .dock_runtime
                                .slots
                                .entry(slot_cfg.id.clone())
                                .or_insert_with(|| {
                                    crate::api::dock::ManagedSlotRuntime::new(
                                        slot_cfg.id.clone(),
                                        slot_cfg.side,
                                        slot_cfg.reserve_space,
                                    )
                                });
                            rt.startup_match_deadline =
                                Some(now + crate::api::dock::STARTUP_MATCH_DEADLINE);
                            rt.last_error = None;
                            launched_any_relative = true;
                        }
                        Err(e) => {
                            if let Some(rt) = inner.dock_runtime.slots.get_mut(&slot_cfg.id) {
                                rt.last_error = Some(e.clone());
                            }
                            tracing::warn!(slot_id = %slot_cfg.id, error = %e, "relative dock target launch failed");
                        }
                    }
                }
            }
            if launched_any_relative {
                reconcile_relative_groups_prod(inner, notifier, shutdown, next_dock, epoch, now);
            }
        }

        // 6. Settle modified Minimized attached slots that were intentionally skipped
        //    by relayout (`!is_relayout_eligible()`): their updated DockLayoutRequest
        //    is already stored in `last_requests` and will apply on restore.
        //    Only runs on explicit Apply epochs (`stage_epoch == true`).
        if stage_epoch {
            for slot_cfg in &next_dock.slots {
                if !slot_cfg.enabled {
                    continue;
                }
                let is_minimized_attached =
                    inner.dock_runtime.slots.get(&slot_cfg.id).is_some_and(|s| {
                        s.attached_hwnd().is_some()
                            && s.status == crate::api::dock::DockSlotStatus::Minimized
                    });
                if is_minimized_attached {
                    let _ = inner
                        .dock_runtime
                        .settle_pending_apply_slot(&slot_cfg.id, epoch, 0);
                }
            }
        }
    } else {
        inner.dock_runtime.last_requests.clear();
    }

    inner.dock_runtime.refresh_tiling_deferred(raw);
    inner.dock_runtime.mark_native_sync_dirty();
    inner.dock_runtime.mark_sse_state_dirty();
}

fn handle_dock_lifecycle_cmd(
    events: &[crate::core::contracts::commands::DockLifecycleEvent],
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    let raw = inner.raw_work_area();
    let now = Instant::now();
    // Always evaluate runtime events against effective runtime config (Applied + runtime overrides, isolated from unsaved Draft).
    let dock_cfg = inner.effective_runtime_dock_config();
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
    // Dispatch any newly enqueued visibility-follow moves (`MinimizeFollow` / `RestoreFollow`)
    // produced by anchor or companion visibility events (`hide_with_target`), strictly gated on
    // pause/shutdown state and fresh 5-field identity verification. If pause became active in
    // the same batch, preserve dispatch intent via `defer_undispatched_visibility_moves_on_pause`.
    if ctx.shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
        for mv in std::mem::take(&mut inner.dock_runtime.pending_visibility_dispatches) {
            inner.dock_runtime.queue.clear_for_tx(mv.hwnd, mv.tx_id);
        }
    } else if inner.dock_runtime.is_dispatch_paused() {
        if inner
            .dock_runtime
            .defer_undispatched_visibility_moves_on_pause()
        {
            inner.dock_runtime.mark_sse_state_dirty();
        }
    } else {
        let pending_vis_moves =
            std::mem::take(&mut inner.dock_runtime.pending_visibility_dispatches);
        for mv in pending_vis_moves {
            let verified = inner
                .dock_runtime
                .transaction_identities
                .get(&(mv.hwnd, mv.identity_epoch))
                .is_some_and(|(_, id)| {
                    crate::platform::win32::verify_window_identity_detailed(id)
                        == crate::platform::win32::IdentityVerification::Match
                });
            if verified {
                dispatch_dock_move_prod(inner, &mv);
            }
        }
    }
    if dock::drain_ready_pending_manual_dock_attaches(inner, &ctx.notifier, &ctx.shutdown, now) {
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
            crate::api::dock::events::UserMoveSizeOutcome::Undocked {
                slot_id,
                floating_rect,
            } => {
                if let Err(e) = inner.save_dock_floating_rect_only(&slot_id, floating_rect) {
                    tracing::warn!(slot_id = %slot_id, error = %e, "dock floating rect save failed");
                }
                inner.dock_runtime.mark_sse_state_dirty();
                relayout_needed = true;
            }
            crate::api::dock::events::UserMoveSizeOutcome::SnapBack { .. } => {
                relayout_needed = true;
            }
            crate::api::dock::events::UserMoveSizeOutcome::RelativeCompleted {
                hwnd,
                binding_epoch,
            } => {
                if !ctx.shutdown.is_shutting_down()
                    && !inner.dock_runtime.is_shutting_down()
                    && !inner.dock_runtime.is_dispatch_paused()
                {
                    let eff_work_area = inner.effective_work_area();
                    match crate::api::dock::events::stage_relative_drag_completion_with_undock(
                        &mut inner.dock_runtime,
                        Some(&mut inner.dock_ownership),
                        &dock_cfg,
                        eff_work_area,
                        hwnd,
                        binding_epoch,
                        |h| {
                            crate::platform::win32::observe_window_state(
                                windows::Win32::Foundation::HWND(h as *mut _),
                            )
                        },
                        crate::platform::win32::verify_window_identity_detailed,
                        crate::platform::win32::monitors::enumerate_monitors,
                        crate::platform::win32::monitors::monitor_display_name_for_hwnd,
                    ) {
                        crate::api::dock::events::RelativeDragOutcome::None => {}
                        crate::api::dock::events::RelativeDragOutcome::Relayout => {
                            relayout_needed = true;
                        }
                        crate::api::dock::events::RelativeDragOutcome::Undocked {
                            slot_id,
                            floating_rect,
                            save_floating_rect,
                        } => {
                            if save_floating_rect {
                                if let Err(e) =
                                    inner.save_dock_floating_rect_only(&slot_id, floating_rect)
                                {
                                    tracing::warn!(
                                        slot_id = %slot_id,
                                        error = %e,
                                        "relative dock floating rect save failed"
                                    );
                                }
                            }
                            flush_pending_topmost_clears(inner, now);
                            ctx.notifier
                                .sync_dock_protected(inner.dock_ownership.protected_hwnds());
                            inner.dock_runtime.mark_sse_state_dirty();
                            ctx.notifier.rebuild_menu(inner.tray_menu_state());
                            relayout_needed = true;
                        }
                    }
                }
            }
        }
    }

    let match_cfg = inner.matching_dock_config();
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
        let title = crate::platform::win32::window_title(h);
        let class_name = crate::platform::win32::window_class_name(h);
        if crate::platform::web_panel::is_web_panel_host_window(pid, &class_name) {
            if auto_snap_eligible {
                ctx.notifier.auto_snap_result(hwnd, false);
            }
            continue;
        }

        let decision = crate::api::dock::events::evaluate_window_shown_for_dock_with_anchors(
            &mut inner.dock_runtime,
            &inner.dock_ownership,
            &match_cfg,
            hwnd,
            auto_snap_eligible,
            |slot_cfg| {
                dock_slot_matches_window(slot_cfg, &exe_norm, &exe_base, &title, &class_name)
            },
            |anchor_cfg| {
                app_anchor_matches_window(anchor_cfg, &exe_norm, &exe_base, &title, &class_name)
            },
        );

        match decision {
            crate::api::dock::events::WindowShownDecision::RunAutoSnap => {
                let _ = auto_snap::auto_snap_window_cmd(hwnd, inner, ctx);
            }
            crate::api::dock::events::WindowShownDecision::ClaimSlot { slot_id } => {
                if auto_snap_eligible {
                    ctx.notifier.auto_snap_result(hwnd, false);
                }
                let min_px = inner.draft.settings.min_window_px.max(1);
                let existing = crate::platform::win32::enumerate_real_windows(min_px);
                let shown_cand = crate::core::engine_core::CandidateWindow {
                    hwnd,
                    pid,
                    class: class_name,
                    process_path: exe_path,
                    title,
                    rect: crate::core::engine_core::Rect::default(),
                };
                if verify_window_shown_unambiguous_in_candidates(
                    &match_cfg,
                    &mut inner.dock_runtime,
                    &inner.dock_ownership,
                    &slot_id,
                    shown_cand,
                    &existing,
                ) {
                    let is_relative = match_cfg
                        .slots
                        .iter()
                        .find(|s| s.id == slot_id)
                        .is_some_and(|s| !s.is_screen_edge());
                    if is_relative {
                        let apply_epoch = inner.dock_runtime.active_apply_epoch();
                        reconcile_relative_groups_prod(
                            inner,
                            &ctx.notifier,
                            &ctx.shutdown,
                            &match_cfg,
                            apply_epoch,
                            now,
                        );
                    } else {
                        let _ = claim_and_attach_dock_window(
                            inner,
                            &ctx.notifier,
                            &ctx.shutdown,
                            &match_cfg,
                            &slot_id,
                            hwnd,
                            raw,
                            now,
                        );
                    }
                }
            }
            crate::api::dock::events::WindowShownDecision::CompetingSlots { .. } => {
                inner.dock_runtime.mark_sse_state_dirty();
                if auto_snap_eligible {
                    ctx.notifier.auto_snap_result(hwnd, false);
                }
            }
            crate::api::dock::events::WindowShownDecision::ReconcileAnchor { .. } => {
                if auto_snap_eligible {
                    ctx.notifier.auto_snap_result(hwnd, false);
                }
                let apply_epoch = inner.dock_runtime.active_apply_epoch();
                reconcile_relative_groups_prod(
                    inner,
                    &ctx.notifier,
                    &ctx.shutdown,
                    &match_cfg,
                    apply_epoch,
                    now,
                );
            }
            crate::api::dock::events::WindowShownDecision::NoOp => {
                if auto_snap_eligible {
                    ctx.notifier.auto_snap_result(hwnd, false);
                }
            }
        }
    }

    flush_pending_topmost_clears(inner, now);
    if relayout_needed {
        trigger_dock_relayout_prod(inner, &ctx.shutdown);
        if !inner.dock_runtime.is_dispatch_paused() {
            let cfg = inner.matching_dock_config();
            if cfg.enabled
                && (!cfg.app_anchors.is_empty()
                    || cfg.slots.iter().any(|s| s.enabled && !s.is_screen_edge()))
            {
                let apply_epoch = inner.dock_runtime.active_apply_epoch();
                reconcile_relative_groups_prod(
                    inner,
                    &ctx.notifier,
                    &ctx.shutdown,
                    &cfg,
                    apply_epoch,
                    now,
                );
            }
        }
    }
    ok()
}

/// Reconcile automatic retiling whenever dock transactions have settled and
/// the effective work area changed since the last retiled baseline.
pub(crate) fn reconcile_auto_retile_if_settled(
    inner: &mut Inner,
    raw_area: crate::core::engine_core::Rect,
) -> bool {
    if inner.dock_runtime.is_shutting_down()
        || !inner.dock_runtime.in_flight_by_gen.is_empty()
        || inner.dock_runtime.queue.has_any_pending()
        || inner.dock_runtime.is_tiling_deferred(raw_area)
    {
        return false;
    }
    let Ok(current_effective) = inner.effective_work_area_checked() else {
        return false;
    };
    let last_effective = inner
        .dock_runtime
        .last_retiled_effective_area
        .unwrap_or(raw_area);
    if current_effective == last_effective {
        return false;
    }
    if !inner
        .effective_runtime_dock_config()
        .auto_retile_on_dock_change
    {
        inner.dock_runtime.last_retiled_effective_area = Some(current_effective);
        return false;
    }
    if inner.layout_enabled && inner.dock_runtime.deferred_tiling_op.is_none() {
        inner.dock_runtime.last_retiled_effective_area = Some(current_effective);
        inner.dock_runtime.deferred_tiling_op = Some(crate::api::dock::DeferredTilingOp::Retile);
        return true;
    }
    false
}

/// Authoritative work-area change reconciliation: refreshes Percent slot
/// requests for the new monitor work area, triggers coordinated dock relayout,
/// refreshes deferred tiling safety, and reconciles auto-retile if settled.
pub(crate) fn reconcile_work_area_change(inner: &mut Inner, shutdown: &ShutdownHandle) {
    let raw = inner.raw_work_area();
    let eff_cfg = inner.effective_runtime_dock_config();
    inner
        .dock_runtime
        .refresh_slot_requests_for_work_area(&eff_cfg, raw);
    trigger_dock_relayout_prod(inner, shutdown);
    inner.dock_runtime.refresh_tiling_deferred(raw);
    let _ = reconcile_auto_retile_if_settled(inner, raw);
}

fn handle_dock_work_area_changed(
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    if inner.dock_runtime.system_suspended || inner.dock_runtime.session_locked {
        inner.dock_runtime.on_topology_event(
            crate::api::dock::TopologySettleReason::DisplayChange,
            Instant::now(),
        );
        return ok();
    }
    let cfg = inner.matching_dock_config();
    let has_relative = cfg.enabled
        && (!cfg.app_anchors.is_empty()
            || cfg.slots.iter().any(|s| s.enabled && !s.is_screen_edge()));
    if has_relative {
        inner.dock_runtime.on_topology_event(
            crate::api::dock::TopologySettleReason::DisplayChange,
            Instant::now(),
        );
        return ok();
    }
    reconcile_work_area_change(inner, &ctx.shutdown);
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
    let dock_cfg = inner.effective_runtime_dock_config();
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
    if dock::drain_ready_pending_manual_dock_attaches(inner, &ctx.notifier, &ctx.shutdown, now) {
        inner.dock_runtime.mark_sse_state_dirty();
    }
    let startup_claimed = if needs_startup_scan {
        scan_existing_windows_for_dock(inner, &ctx.notifier, &ctx.shutdown, None, now)
    } else {
        false
    };
    flush_pending_topmost_clears(inner, now);
    if relayout_needed || !drifted.is_empty() || startup_claimed {
        trigger_dock_relayout_prod(inner, &ctx.shutdown);
    }
    if needs_startup_scan && !inner.dock_runtime.is_dispatch_paused() {
        let cfg = inner.matching_dock_config();
        if cfg.enabled
            && (!cfg.app_anchors.is_empty()
                || cfg.slots.iter().any(|s| s.enabled && !s.is_screen_edge()))
        {
            let apply_epoch = inner.dock_runtime.active_apply_epoch();
            reconcile_relative_groups_prod(
                inner,
                &ctx.notifier,
                &ctx.shutdown,
                &cfg,
                apply_epoch,
                now,
            );
        }
    }
    ok()
}
