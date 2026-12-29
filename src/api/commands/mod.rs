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
    }
}
