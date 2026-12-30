//! Snapshot sync, reload, validation, apply, and dirty-checking for `SettingsForm`.

use super::hotkeys::{dock_slot_error_key, profile_error_key};
use super::{
    make_input, CaptureTarget, FieldErrors, PendingCloseValues, SettingsForm, FIELD_ORDER,
};
use crate::api::commands::CommandPayload;
use crate::api::dto::{AppOptionsDto, SettingsDto, StateSnapshot};
use crate::gui::commands::{push_error, push_info};
use crate::gui::services::AppServices;
use gpui_kit::component::input::InputState;
use gpui_kit::{App, Context, Entity, Focusable, Window};
use std::collections::BTreeMap;

impl SettingsForm {
    /// Reseed from a snapshot when its signature changed. Called from the
    /// root render (needs a window for `set_value`).
    pub fn sync(
        &mut self,
        snapshot: Option<&StateSnapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(snap) = snapshot else {
            return;
        };
        self.synced = true;
        // Resolve a pending hotkey save first: the post-registration
        // snapshot may differ from the previous one only in its failure list
        // and sequence, which the signature checks below would miss. The
        // bindings must still match what was submitted, so an ack for an
        // unrelated registration cannot resolve this save early.
        let resolved_failures = match &self.pending_hotkey_save {
            Some(pending)
                if snap.hotkey_registration_seq != pending.baseline_seq
                    && snap.hotkeys.len() == pending.submitted.len()
                    && snap.hotkeys.iter().all(|h| {
                        pending
                            .submitted
                            .get(&h.name)
                            .is_some_and(|binding| binding == &h.binding)
                    }) =>
            {
                Some(snap.hotkey_failures.clone())
            }
            _ => None,
        };
        if let Some(failures) = resolved_failures {
            self.pending_hotkey_save = None;
            if failures.is_empty() {
                push_info(cx, "Hotkeys saved.");
            } else {
                push_error(
                    cx,
                    &format!(
                        "Hotkeys saved, but failed to register: {}",
                        failures.join(", ")
                    ),
                );
            }
        }
        // Two independent signatures: a settings change must not clobber
        // in-progress hotkey edits, and a binding-only change must still
        // reseed the hotkey rows. The autostart segment is the *registered*
        // truth, not the draft target: an external registry change (or a
        // draft/registry divergence surfaced at load) reseeds the switch,
        // while plain draft edits leave a user's pending toggle alone
        // until they Apply.
        let settings_signature = format!(
            "{:?}|{}|{}",
            snap.settings, snap.auto_start_registered, snap.draft.close_action as u8
        );
        // Profile count is part of the signature (Task 5.9 fix): adding
        // or removing profiles changes the desired row set even when
        // bindings are unchanged.
        let bindings_signature = snap
            .hotkeys
            .iter()
            .map(|h| format!("{}={}", h.name, h.binding))
            .collect::<Vec<_>>()
            .join("|");
        let hotkeys_signature = format!("{}|profiles={}", bindings_signature, snap.profiles.len());
        let bindings_changed = bindings_signature != self.signature_hotkey_bindings;
        // F5: profile switch hotkeys signature (draft profiles carry the
        // bindings; ProfileSummary intentionally does not).
        let profile_hotkeys_signature = snap
            .draft
            .profiles
            .iter()
            .map(|(name, p)| format!("{name}={}", p.hotkey))
            .collect::<Vec<_>>()
            .join("|");
        let dock_hotkeys_signature = snap
            .draft
            .dock
            .slots
            .iter()
            .map(|s| {
                let is_saved = snap
                    .dock
                    .slots
                    .iter()
                    .find(|r| r.slot_id == s.id)
                    .map(|r| r.is_saved_slot)
                    .unwrap_or(false)
                    || snap.dock.applied_slots.contains_key(&s.id);
                let hk = snap
                    .draft
                    .hotkeys
                    .get(&format!("dock_toggle:{}", s.id))
                    .map(String::as_str)
                    .unwrap_or("");
                format!("{}={}={}={}", s.id, s.name, hk, is_saved)
            })
            .collect::<Vec<_>>()
            .join("|");

        let settings_changed = settings_signature != self.signature_settings;
        let hotkeys_changed = hotkeys_signature != self.signature_hotkeys;
        let profile_hotkeys_changed = profile_hotkeys_signature != self.signature_profile_hotkeys;
        let dock_hotkeys_changed = dock_hotkeys_signature != self.signature_dock_hotkeys;
        if !settings_changed
            && !hotkeys_changed
            && !profile_hotkeys_changed
            && !dock_hotkeys_changed
        {
            return;
        }

        if settings_changed {
            self.signature_settings = settings_signature;
            // Reseeded values supersede any inline errors (Task 5.5).
            self.field_errors.clear();
            // Seed from registry truth so the switch shows what Windows
            // actually has; `draft.auto_start` is only the saved target.
            self.auto_start = snap.auto_start_registered;
            self.close_action = snap.draft.close_action;
            // F1/F2 draft values seed from the snapshot settings (the
            // signature above already includes them via `snap.settings`).
            self.drag_snap_modifier = crate::core::config::DragSnapModifier::from_wire_name(
                &snap.settings.drag_snap_modifier,
            );
            self.drag_snap_right_click = snap.settings.drag_snap_right_click;
            self.drag_snap_always = snap.settings.drag_snap_always;
            self.auto_launch_on_startup = snap.settings.auto_launch_on_startup;
            self.restore_unsnap_size = snap.settings.restore_unsnap_size;
            self.auto_snap_new_windows = snap.settings.auto_snap_new_windows;
            self.last_known_zone_snap = snap.settings.last_known_zone_snap;
            self.snap_assist = snap.settings.snap_assist;
            self.drag_transparent_window = snap.settings.drag_transparent_window;

            let s = &snap.settings;
            let values = [
                (&self.fields.grid_cols, s.grid_cols.to_string()),
                (&self.fields.grid_rows, s.grid_rows.to_string()),
                (
                    &self.fields.snap_points,
                    s.snap_points
                        .iter()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
                (&self.fields.min_zone_pct, s.min_zone_pct.to_string()),
                (
                    &self.fields.boundary_tolerance,
                    s.boundary_tolerance_pct.to_string(),
                ),
                (&self.fields.undo_depth, s.undo_depth.to_string()),
                (
                    &self.fields.inactive_alpha,
                    s.overlay_inactive_alpha.to_string(),
                ),
                (
                    &self.fields.active_alpha,
                    s.overlay_active_alpha.to_string(),
                ),
                (&self.fields.dwm_retries, s.dwm_snap_retries.to_string()),
                (&self.fields.min_window_px, s.min_window_px.to_string()),
                (&self.fields.app_list_cap, s.app_list_cap.to_string()),
                (
                    &self.fields.running_ttl,
                    s.running_apps_ttl_secs.to_string(),
                ),
                (&self.fields.zone_tints, s.zone_tints.join(", ")),
            ];
            for (input, value) in values {
                let input = input.clone();
                input.update(cx, |input, cx| input.set_value(value, window, cx));
            }
        }

        if hotkeys_changed {
            self.signature_hotkeys = hotkeys_signature;
            self.signature_hotkey_bindings = bindings_signature;
            // Rows come from the action registry (Task 5.9): fixed
            // actions + profile slots up to the snapshot's profile
            // count, plus any unknown snapshot keys as extra rows
            // (raw name shown) so hand-edited configs stay fixable.
            let defs = crate::core::contracts::hotkeys::hotkey_defs(snap.profiles.len());
            let mut desired: Vec<String> = defs.iter().map(|d| d.name.clone()).collect();
            for dto in &snap.hotkeys {
                if !desired.contains(&dto.name) {
                    desired.push(dto.name.clone());
                }
            }
            let current: Vec<String> = self.hotkey_rows.iter().map(|(n, _)| n.clone()).collect();
            let binding_for = |name: &str| {
                snap.hotkeys
                    .iter()
                    .find(|d| d.name == name)
                    .map(|d| d.binding.clone())
                    .unwrap_or_default()
            };
            if current == desired {
                // Reseed only on an actual bindings change: a count-only
                // change (e.g. 3→4 profiles, same max(9,count) row set)
                // must not clobber in-progress edits or disturb capture.
                if bindings_changed {
                    for (name, input) in &self.hotkey_rows {
                        let input = input.clone();
                        let binding = binding_for(name);
                        input.update(cx, |input, cx| input.set_value(binding, window, cx));
                    }
                }
            } else {
                // Row-set diff (Task 5.9 fix): add missing rows seeded
                // from the snapshot, drop rows no longer desired, and
                // leave surviving rows' entities/texts untouched so
                // in-progress edits survive a profile-count change.
                // Capture is transient: restore its text if the row
                // survives, then clear capture + stale errors.
                if let Some(target) = self.capturing.clone() {
                    let survives = match &target {
                        CaptureTarget::Global(name) => desired.contains(name),
                        CaptureTarget::Profile(name) => snap.draft.profiles.contains_key(name),
                        CaptureTarget::App(name) => {
                            crate::gui::APP_SHORTCUT_DEFS
                                .iter()
                                .any(|d| d.name == name.as_str())
                                || snap.draft.app_shortcuts.contains_key(name)
                        }
                        CaptureTarget::DockSlot(slot_id) => {
                            snap.draft.dock.slots.iter().any(|s| s.id == *slot_id)
                        }
                    };
                    if survives {
                        if let (Some(prev), Some(input)) = (
                            self.capture_prev.clone(),
                            self.capture_input(&target).cloned(),
                        ) {
                            input.update(cx, |i, cx| i.set_value(prev, window, cx));
                        }
                    }
                }
                let was_capturing = self.capturing.is_some();
                self.capturing = None;
                self.capture_prev = None;
                if was_capturing {
                    self.set_hotkeys_suspended(cx, false);
                }
                self.hotkey_errors.clear();
                let mut new_rows: Vec<(String, Entity<InputState>)> = Vec::new();
                for name in &desired {
                    if let Some((_, input)) = self.hotkey_rows.iter().find(|(n, _)| n == name) {
                        // Surviving row: keep its entity (and text on a
                        // count-only change); reseed only when the
                        // bindings themselves changed.
                        if bindings_changed {
                            let binding = binding_for(name);
                            input.update(cx, |i, cx| i.set_value(binding, window, cx));
                        }
                        new_rows.push((name.clone(), input.clone()));
                    } else {
                        let input = make_input(window, cx, "Not bound");
                        let binding = binding_for(name);
                        input.update(cx, |input, cx| input.set_value(binding, window, cx));
                        new_rows.push((name.clone(), input));
                    }
                }
                self.hotkey_rows = new_rows;
            }
        }

        // Per-profile hotkey rows (F5): reseed when the snapshot's
        // profile hotkeys change; rebuild the row set when profile
        // names differ (rename/delete/create), preserving surviving
        // row entities. A capture on a vanished profile is cancelled
        // (with resume); a surviving capture keeps its pre-capture text.
        if profile_hotkeys_changed {
            self.signature_profile_hotkeys = profile_hotkeys_signature;
            let desired: Vec<String> = snap.draft.profiles.keys().cloned().collect();
            let current: Vec<String> = self
                .profile_hotkey_rows
                .iter()
                .map(|(n, _)| n.clone())
                .collect();
            if current != desired {
                if let Some(CaptureTarget::Profile(name)) = self.capturing.clone() {
                    if desired.contains(&name) {
                        if let (Some(prev), Some(input)) = (
                            self.capture_prev.clone(),
                            self.capture_input(&CaptureTarget::Profile(name.clone()))
                                .cloned(),
                        ) {
                            input.update(cx, |i, cx| i.set_value(prev, window, cx));
                        }
                    }
                    self.capturing = None;
                    self.capture_prev = None;
                    self.set_hotkeys_suspended(cx, false);
                }
                for name in &current {
                    if !desired.contains(name) {
                        self.hotkey_errors.remove(&profile_error_key(name));
                    }
                }
            }
            let mut new_rows: Vec<(String, Entity<InputState>)> = Vec::new();
            for name in &desired {
                let binding = snap
                    .draft
                    .profiles
                    .get(name)
                    .map(|p| p.hotkey.clone())
                    .unwrap_or_default();
                if let Some((_, input)) = self.profile_hotkey_rows.iter().find(|(n, _)| n == name) {
                    let input = input.clone();
                    input.update(cx, |i, cx| i.set_value(binding, window, cx));
                    new_rows.push((name.clone(), input));
                } else {
                    let input = make_input(window, cx, "Not bound");
                    input.update(cx, |i, cx| i.set_value(binding, window, cx));
                    new_rows.push((name.clone(), input));
                }
            }
            self.profile_hotkey_rows = new_rows;
        }

        if dock_hotkeys_changed {
            self.signature_dock_hotkeys = dock_hotkeys_signature;
            let desired: Vec<String> = snap.draft.dock.slots.iter().map(|s| s.id.clone()).collect();
            let current: Vec<String> = self
                .dock_hotkey_rows
                .iter()
                .map(|(id, _, _, _)| id.clone())
                .collect();
            if current != desired {
                if let Some(CaptureTarget::DockSlot(id)) = self.capturing.clone() {
                    if desired.contains(&id) {
                        if let (Some(prev), Some(input)) = (
                            self.capture_prev.clone(),
                            self.capture_input(&CaptureTarget::DockSlot(id)).cloned(),
                        ) {
                            input.update(cx, |i, cx| i.set_value(prev, window, cx));
                        }
                    }
                    self.capturing = None;
                    self.capture_prev = None;
                    self.set_hotkeys_suspended(cx, false);
                }
                for id in &current {
                    if !desired.contains(id) {
                        self.hotkey_errors.remove(&dock_slot_error_key(id));
                    }
                }
            }
            let mut new_rows: Vec<(String, String, bool, Entity<InputState>)> = Vec::new();
            for slot in &snap.draft.dock.slots {
                let is_saved = snap
                    .dock
                    .slots
                    .iter()
                    .find(|r| r.slot_id == slot.id)
                    .map(|r| r.is_saved_slot)
                    .unwrap_or(false)
                    || snap.dock.applied_slots.contains_key(&slot.id);
                let display = if slot.name.trim().is_empty() {
                    slot.id.clone()
                } else {
                    slot.name.clone()
                };
                let binding = snap
                    .draft
                    .hotkeys
                    .get(&format!("dock_toggle:{}", slot.id))
                    .cloned()
                    .unwrap_or_default();
                if let Some((_, _, _, input)) = self
                    .dock_hotkey_rows
                    .iter()
                    .find(|(id, _, _, _)| id == &slot.id)
                {
                    let input = input.clone();
                    input.update(cx, |i, cx| i.set_value(binding, window, cx));
                    new_rows.push((slot.id.clone(), display, is_saved, input));
                } else {
                    let input = make_input(window, cx, "Not bound");
                    input.update(cx, |i, cx| i.set_value(binding, window, cx));
                    new_rows.push((slot.id.clone(), display, is_saved, input));
                }
            }
            self.dock_hotkey_rows = new_rows;
        }

        // In-app shortcut rows (Task 5.10): reseed when the snapshot
        // map changes; rebuild the row set when names differ (registry
        // defs + unknown snapshot keys), preserving surviving texts.
        let app_signature = snap
            .draft
            .app_shortcuts
            .iter()
            .map(|(name, keys)| format!("{name}={}", keys.join(",")))
            .collect::<Vec<_>>()
            .join("|");
        if app_signature != self.signature_app_shortcuts {
            self.signature_app_shortcuts = app_signature;
            let mut desired: Vec<String> = crate::gui::APP_SHORTCUT_DEFS
                .iter()
                .map(|d| d.name.to_string())
                .collect();
            for name in snap.draft.app_shortcuts.keys() {
                if !desired.contains(name) {
                    desired.push(name.clone());
                }
            }
            let current: Vec<String> = self.app_rows.iter().map(|(n, _)| n.clone()).collect();
            let text_for = |name: &str| {
                snap.draft
                    .app_shortcuts
                    .get(name)
                    .map(|keys| keys.join(", "))
                    .unwrap_or_default()
            };
            if current == desired {
                for (name, input) in &self.app_rows {
                    let input = input.clone();
                    let text = text_for(name);
                    input.update(cx, |i, cx| i.set_value(text, window, cx));
                }
            } else {
                if matches!(self.capturing, Some(CaptureTarget::App(_))) {
                    self.capturing = None;
                    self.capture_prev = None;
                    self.set_hotkeys_suspended(cx, false);
                }
                let mut new_rows: Vec<(String, Entity<InputState>)> = Vec::new();
                for name in &desired {
                    if let Some((_, input)) = self.app_rows.iter().find(|(n, _)| n == name) {
                        new_rows.push((name.clone(), input.clone()));
                    } else {
                        let input = make_input(window, cx, "Not bound");
                        let text = text_for(name);
                        input.update(cx, |i, cx| i.set_value(text, window, cx));
                        new_rows.push((name.clone(), input));
                    }
                }
                self.app_rows = new_rows;
            }
        }
    }

    /// Reload discards local edits: with a dirty form, confirm first
    /// (Task 5.5 — destructive, the edits are unrecoverable); a clean
    /// form reloads immediately. The reload itself clears the
    /// signatures so the next snapshot (triggered by `refresh_state`)
    /// reseeds every field.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let dirty = self
            .app_store
            .read(cx)
            .snapshot
            .as_ref()
            .is_some_and(|s| self.is_settings_dirty(cx, s) || self.are_hotkeys_dirty(cx, s));
        if !dirty {
            self.reload_inner(cx);
            return;
        }
        let this = cx.entity();
        crate::gui::profiles::confirm_then(
            cx,
            "Discard unsaved changes?",
            "Reloading will discard your unsaved edits. Continue?",
            "Discard & reload",
            true,
            move |app| {
                this.update(app, |f, cx| f.reload_inner(cx));
            },
        );
    }

    pub(super) fn reload_inner(&mut self, cx: &mut Context<Self>) {
        self.signature_settings.clear();
        self.signature_hotkeys.clear();
        self.signature_hotkey_bindings.clear();
        self.signature_profile_hotkeys.clear();
        self.signature_dock_hotkeys.clear();
        self.field_errors.clear();
        crate::gui::commands::refresh_state(cx);
    }

    pub(super) fn apply_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(snapshot) = self.app_store.read(cx).snapshot.clone() else {
            push_error(cx, "Still loading — not connected yet.");
            return;
        };
        if cx
            .try_global::<AppServices>()
            .map(|s| s.cmd_requests_tx.clone())
            .is_none()
        {
            push_error(cx, "Still loading — not connected yet.");
            return;
        }
        match self.collect_settings(cx, &snapshot) {
            Ok((settings, options)) => {
                self.field_errors.clear();
                crate::gui::commands::run_command(
                    cx,
                    CommandPayload::SettingsApply { settings, options },
                    "apply settings",
                );
            }
            Err(errors) => {
                // Inline per-field errors + focus the first invalid
                // field + one summary toast (Task 5.5).
                let count = errors.len();
                let first_key = FIELD_ORDER
                    .iter()
                    .find(|k| errors.contains_key(**k))
                    .copied();
                self.field_errors = errors;
                push_error(cx, &format!("{count} field(s) need attention"));
                if let Some(key) = first_key {
                    if let Some(input) = self.input_for_key(key).cloned() {
                        let handle = input.read(cx).focus_handle(cx);
                        window.focus(&handle, cx);
                    }
                }
                cx.notify();
            }
        }
    }

    pub(crate) fn input_for_key(&self, key: &str) -> Option<&Entity<InputState>> {
        Some(match key {
            "grid_cols" => &self.fields.grid_cols,
            "grid_rows" => &self.fields.grid_rows,
            "snap_points" => &self.fields.snap_points,
            "min_zone_pct" => &self.fields.min_zone_pct,
            "boundary_tolerance" => &self.fields.boundary_tolerance,
            "undo_depth" => &self.fields.undo_depth,
            "inactive_alpha" => &self.fields.inactive_alpha,
            "active_alpha" => &self.fields.active_alpha,
            "dwm_retries" => &self.fields.dwm_retries,
            "min_window_px" => &self.fields.min_window_px,
            "app_list_cap" => &self.fields.app_list_cap,
            "running_ttl" => &self.fields.running_ttl,
            "zone_tints" => &self.fields.zone_tints,
            _ => return None,
        })
    }

    /// Parse and validate every settings field into DTOs, collecting a
    /// per-field error for EVERY invalid field (Task 5.5) instead of
    /// stopping at the first. This is the single validation path shared
    /// by the Apply button, the dirty computation, and the close flow's
    /// apply-pending-edits step. Integer fields parse as integers
    /// ("1.5" is rejected); float fields (min zone %, boundary
    /// tolerance, snap points) keep f32 parsing. Existing clamp
    /// semantics are preserved.
    pub(super) fn collect_settings(
        &self,
        cx: &App,
        snapshot: &StateSnapshot,
    ) -> Result<(SettingsDto, AppOptionsDto), FieldErrors> {
        fn read_int(
            input: &Entity<InputState>,
            cx: &App,
            key: &'static str,
            errors: &mut FieldErrors,
        ) -> Option<i64> {
            match input.read(cx).value().trim().parse::<i64>() {
                Ok(v) => Some(v),
                Err(_) => {
                    errors.insert(key.to_string(), "Must be a whole number".to_string());
                    None
                }
            }
        }
        fn read_f32(
            input: &Entity<InputState>,
            cx: &App,
            key: &'static str,
            errors: &mut FieldErrors,
        ) -> Option<f32> {
            match input.read(cx).value().trim().parse::<f32>() {
                Ok(v) if v.is_finite() => Some(v),
                _ => {
                    errors.insert(key.to_string(), "Must be a number".to_string());
                    None
                }
            }
        }

        let mut settings: SettingsDto = snapshot.settings.clone();
        // F1/F2 draft controls (segmented/switches, no text parsing).
        settings.drag_snap_modifier = self.drag_snap_modifier.wire_name().to_string();
        settings.drag_snap_right_click = self.drag_snap_right_click;
        settings.drag_snap_always = self.drag_snap_always;
        settings.auto_launch_on_startup = self.auto_launch_on_startup;
        settings.restore_unsnap_size = self.restore_unsnap_size;
        settings.auto_snap_new_windows = self.auto_snap_new_windows;
        settings.last_known_zone_snap = self.last_known_zone_snap;
        settings.snap_assist = self.snap_assist;
        settings.drag_transparent_window = self.drag_transparent_window;
        let mut errors: FieldErrors = BTreeMap::new();

        if let Some(v) = read_int(&self.fields.grid_cols, cx, "grid_cols", &mut errors) {
            settings.grid_cols = v.max(1) as u32;
        }
        if let Some(v) = read_int(&self.fields.grid_rows, cx, "grid_rows", &mut errors) {
            settings.grid_rows = v.max(1) as u32;
        }
        {
            let text = self.fields.snap_points.read(cx).value().to_string();
            let mut points: Vec<f32> = Vec::new();
            let mut valid = true;
            for token in text.split(',') {
                let token = token.trim();
                if token.is_empty() {
                    continue;
                }
                match token.parse::<f32>() {
                    Ok(v) if v.is_finite() && (0.0..=100.0).contains(&v) => points.push(v),
                    _ => {
                        valid = false;
                        break;
                    }
                }
            }
            if !valid || points.is_empty() {
                errors.insert(
                    "snap_points".to_string(),
                    "Snap points must be a comma-separated list (0–100)".to_string(),
                );
            } else {
                settings.snap_points = points;
            }
        }
        if let Some(v) = read_f32(&self.fields.min_zone_pct, cx, "min_zone_pct", &mut errors) {
            settings.min_zone_pct = v;
        }
        if let Some(v) = read_f32(
            &self.fields.boundary_tolerance,
            cx,
            "boundary_tolerance",
            &mut errors,
        ) {
            settings.boundary_tolerance_pct = v;
        }
        if let Some(v) = read_int(&self.fields.undo_depth, cx, "undo_depth", &mut errors) {
            settings.undo_depth = v.max(0) as usize;
        }
        if let Some(v) = read_int(
            &self.fields.inactive_alpha,
            cx,
            "inactive_alpha",
            &mut errors,
        ) {
            settings.overlay_inactive_alpha = v.clamp(0, 255) as u8;
        }
        if let Some(v) = read_int(&self.fields.active_alpha, cx, "active_alpha", &mut errors) {
            settings.overlay_active_alpha = v.clamp(0, 255) as u8;
        }
        if let Some(v) = read_int(&self.fields.dwm_retries, cx, "dwm_retries", &mut errors) {
            settings.dwm_snap_retries = v.max(0) as u32;
        }
        if let Some(v) = read_int(&self.fields.min_window_px, cx, "min_window_px", &mut errors) {
            settings.min_window_px = v.max(0) as i32;
        }
        if let Some(v) = read_int(&self.fields.app_list_cap, cx, "app_list_cap", &mut errors) {
            settings.app_list_cap = v.max(1) as usize;
        }
        if let Some(v) = read_int(&self.fields.running_ttl, cx, "running_ttl", &mut errors) {
            settings.running_apps_ttl_secs = v.max(0) as u64;
        }
        {
            let mut tints: Vec<String> = Vec::new();
            let mut valid = true;
            for token in split_tint_list(&self.fields.zone_tints.read(cx).value()) {
                let token = token.trim();
                if token.is_empty() {
                    continue;
                }
                if !is_hex_color(token) {
                    valid = false;
                    break;
                }
                tints.push(token.to_string());
            }
            if !valid || tints.is_empty() {
                errors.insert(
                    "zone_tints".to_string(),
                    "Zone tints must be hex colors (#rrggbb) or rgba(r, g, b, a)".to_string(),
                );
            } else {
                settings.zone_tints = tints;
            }
        }

        // In-app shortcuts (Task 5.10): shared with the Hotkeys-tab
        // Save path via `collect_app_shortcuts`.
        let app_shortcuts = match self.collect_app_shortcuts(cx) {
            Ok(map) => map,
            Err(app_errors) => {
                errors.extend(app_errors);
                BTreeMap::new()
            }
        };

        if !errors.is_empty() {
            return Err(errors);
        }

        let options = AppOptionsDto {
            auto_start: self.auto_start,
            close_action: self.close_action,
            app_shortcuts,
        };
        Ok((settings, options))
    }

    /// Whether the settings fields differ from the snapshot baseline: the
    /// snapshot's settings plus draft close-action and the *registered*
    /// autostart truth the switch was seeded from. Unparsable field text
    /// counts as dirty (it is certainly not the baseline).
    pub(crate) fn is_settings_dirty(&self, cx: &App, snapshot: &StateSnapshot) -> bool {
        match self.collect_settings(cx, snapshot) {
            Ok((settings, options)) => {
                settings != snapshot.settings
                    || options
                        != AppOptionsDto {
                            auto_start: snapshot.auto_start_registered,
                            close_action: snapshot.draft.close_action,
                            app_shortcuts: snapshot.draft.app_shortcuts.clone(),
                        }
            }
            Err(_) => true,
        }
    }

    /// Whether any hotkey row text differs from the snapshot bindings.
    pub(crate) fn are_hotkeys_dirty(&self, cx: &App, snapshot: &StateSnapshot) -> bool {
        let baseline: BTreeMap<String, String> = snapshot
            .hotkeys
            .iter()
            .map(|h| (h.name.clone(), h.binding.clone()))
            .collect();
        self.hotkey_map(cx) != baseline
            || !self.changed_profile_hotkeys(cx, snapshot).is_empty()
            || !self.changed_dock_hotkeys(cx, snapshot).is_empty()
    }

    /// Per-profile hotkey rows whose text differs from the snapshot draft
    /// (F5): (profile name, binding) pairs, empty binding = clear.
    pub(crate) fn changed_profile_hotkeys(
        &self,
        cx: &App,
        snapshot: &StateSnapshot,
    ) -> Vec<(String, String)> {
        self.profile_hotkey_rows
            .iter()
            .filter_map(|(name, input)| {
                let text = input.read(cx).value().trim().to_string();
                let baseline = snapshot
                    .draft
                    .profiles
                    .get(name)
                    .map(|p| p.hotkey.trim().to_string())
                    .unwrap_or_default();
                (text != baseline).then(|| (name.clone(), text))
            })
            .collect()
    }

    pub(crate) fn changed_dock_hotkeys(
        &self,
        cx: &App,
        snapshot: &StateSnapshot,
    ) -> Vec<(String, String)> {
        self.dock_hotkey_rows
            .iter()
            .filter_map(|(slot_id, _, is_saved, input)| {
                if !*is_saved {
                    return None;
                }
                let text = input.read(cx).value().trim().to_string();
                let baseline = snapshot
                    .draft
                    .hotkeys
                    .get(&format!("dock_toggle:{slot_id}"))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                (text != baseline).then(|| (slot_id.clone(), text))
            })
            .collect()
    }

    /// Live form values that differ from the last synced snapshot, for the
    /// close flow to apply before persisting (Task 1.5-B). `Ok(None)` = the
    /// form is clean (or no snapshot has landed yet) and the close flow
    /// behaves exactly as before; `Err(message)` = a dirty form field fails
    /// the same validation Apply uses.
    pub(crate) fn pending_close_values(
        &self,
        cx: &App,
    ) -> Result<Option<PendingCloseValues>, String> {
        let Some(snapshot) = self.app_store.read(cx).snapshot.clone() else {
            return Ok(None);
        };
        let settings = if self.is_settings_dirty(cx, &snapshot) {
            Some(
                self.collect_settings(cx, &snapshot)
                    .map_err(|errors| summarize_field_errors(&errors))?,
            )
        } else {
            None
        };
        let global_dirty = {
            let baseline: BTreeMap<String, String> = snapshot
                .hotkeys
                .iter()
                .map(|h| (h.name.clone(), h.binding.clone()))
                .collect();
            self.hotkey_map(cx) != baseline
        };
        let hotkeys = if global_dirty {
            let map = self.hotkey_map(cx);
            if map.is_empty() {
                None
            } else {
                Some(map)
            }
        } else {
            None
        };
        let profile_hotkeys = self.changed_profile_hotkeys(cx, &snapshot);
        let dock_slot_hotkeys = self.changed_dock_hotkeys(cx, &snapshot);
        if settings.is_none()
            && hotkeys.is_none()
            && profile_hotkeys.is_empty()
            && dock_slot_hotkeys.is_empty()
        {
            Ok(None)
        } else {
            Ok(Some(PendingCloseValues {
                settings,
                hotkeys,
                profile_hotkeys,
                dock_slot_hotkeys,
            }))
        }
    }
}

/// Split the zone-tints field on top-level commas only, so an
/// `rgba(r, g, b, a)` entry (which contains commas) stays one token
/// (Task 5.5).
fn split_tint_list(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut current = String::new();
    for ch in text.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth <= 0 => {
                out.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(ch);
    }
    out.push(current);
    out
}

/// One-line summary of per-field errors for non-inline surfaces
/// (close-flow abort message): messages joined in field order.
fn summarize_field_errors(errors: &FieldErrors) -> String {
    FIELD_ORDER
        .iter()
        .filter_map(|k| errors.get(*k))
        .cloned()
        .collect::<Vec<_>>()
        .join("; ")
}

/// `#rgb`, `#rrggbb`, `#rrggbbaa` or `rgba(r, g, b, a)` (Task 5.5):
/// mirrors `theme::parse_color`'s grammar, plus strict component
/// ranges (r/g/b 0–255, a 0–1) that the consumer would otherwise
/// silently clamp.
fn is_hex_color(value: &str) -> bool {
    let value = value.trim();
    if let Some(inner) = value
        .strip_prefix("rgba(")
        .and_then(|v| v.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').collect();
        if parts.len() != 4 {
            return false;
        }
        let channel = |i: usize| parts[i].trim().parse::<f32>().ok();
        return matches!((channel(0), channel(1), channel(2), channel(3)), (Some(r), Some(g), Some(b), Some(a))
            if r.is_finite() && g.is_finite() && b.is_finite() && a.is_finite()
                && (0.0..=255.0).contains(&r)
                && (0.0..=255.0).contains(&g)
                && (0.0..=255.0).contains(&b)
                && (0.0..=1.0).contains(&a));
    }
    let Some(hex) = value.strip_prefix('#') else {
        return false;
    };
    matches!(hex.len(), 3 | 6 | 8) && hex.chars().all(|c| c.is_ascii_hexdigit())
}
