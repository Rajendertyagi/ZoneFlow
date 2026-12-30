use super::app_shortcuts::to_gpui_keystroke;
use super::*;

impl SettingsForm {
    pub(crate) fn hotkey_map(&self, cx: &App) -> BTreeMap<String, String> {
        self.hotkey_rows
            .iter()
            .filter_map(|(name, input)| {
                let binding = input.read(cx).value().trim().to_string();
                (!binding.is_empty()).then(|| (name.clone(), binding))
            })
            .collect()
    }

    pub(crate) fn hotkey_input(&self, name: &str) -> Option<&Entity<InputState>> {
        self.hotkey_rows
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, input)| input)
    }

    pub(crate) fn profile_hotkey_input(&self, name: &str) -> Option<&Entity<InputState>> {
        self.profile_hotkey_rows
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, input)| input)
    }

    pub(crate) fn dock_hotkey_input(&self, slot_id: &str) -> Option<&Entity<InputState>> {
        self.dock_hotkey_rows
            .iter()
            .find(|(id, _, _, _)| id == slot_id)
            .map(|(_, _, _, input)| input)
    }

    /// Current per-profile hotkey texts (F5): profile name -> binding,
    /// empty rows excluded (empty = unbound/clear).
    #[allow(dead_code)] // exercised by tests; changed-row detection iterates rows directly
    pub(crate) fn profile_hotkey_map(&self, cx: &App) -> BTreeMap<String, String> {
        self.profile_hotkey_rows
            .iter()
            .filter_map(|(name, input)| {
                let binding = input.read(cx).value().trim().to_string();
                (!binding.is_empty()).then(|| (name.clone(), binding))
            })
            .collect()
    }

    /// Per-row validation before dispatch (Task 5.6): syntax via the
    /// worker's own parser (`system::validate_binding`, no grammar
    /// duplication), at least one of Ctrl/Alt/Win (stricter than the
    /// worker, which accepts modifier-less — a plain key would steal
    /// typing everywhere), and no duplicate normalized combos. Empty
    /// rows are valid-unbound. Returns errors keyed by row name.
    pub(crate) fn validate_hotkey_rows(&self, cx: &App) -> BTreeMap<String, String> {
        let mut errors: BTreeMap<String, String> = BTreeMap::new();
        // normalized combo -> (error key, display name) of the first row
        // using it, across global AND profile rows (F5).
        let mut seen: BTreeMap<String, (String, String)> = BTreeMap::new();
        let check = |error_key: &str,
                     display: &str,
                     text: &str,
                     known_action: bool,
                     errors: &mut BTreeMap<String, String>,
                     seen: &mut BTreeMap<String, (String, String)>| {
            if text.is_empty() {
                return;
            }
            if !known_action {
                errors.insert(error_key.to_string(), "Unknown action".to_string());
                return;
            }
            if crate::core::contracts::hotkeys::validate_binding(text).is_err() {
                errors.insert(error_key.to_string(), "Invalid binding syntax".to_string());
                return;
            }
            let normalized = crate::core::contracts::hotkeys::normalize_binding(text);
            let has_modifier = normalized.split('+').any(|part| {
                matches!(
                    part.trim().to_ascii_lowercase().as_str(),
                    "ctrl" | "alt" | "meta" | "win"
                )
            });
            if !has_modifier {
                errors.insert(
                    error_key.to_string(),
                    "Needs at least one of Ctrl, Alt or Win".to_string(),
                );
                return;
            }
            // N10: canonical key sorts modifiers (Ctrl, Alt, Shift,
            // Win/Meta) so `Shift+Ctrl+1` duplicates `Ctrl+Shift+1`.
            let key = crate::core::contracts::hotkeys::canonical_binding_key(text);
            if let Some((other_key, other_display)) = seen.get(&key) {
                errors.insert(
                    error_key.to_string(),
                    format!("Duplicate of {other_display}"),
                );
                errors.insert(other_key.clone(), format!("Duplicate of {display}"));
            } else {
                seen.insert(key, (error_key.to_string(), display.to_string()));
            }
        };
        for (name, input) in &self.hotkey_rows {
            let text = input.read(cx).value().trim().to_string();
            let known = crate::core::contracts::hotkeys::action_for_name(name).is_some();
            check(name, name, &text, known, &mut errors, &mut seen);
        }
        // F5: profile rows share the duplicate space with global rows
        // (and each other); errors are keyed by profile_error_key.
        for (name, input) in &self.profile_hotkey_rows {
            let text = input.read(cx).value().trim().to_string();
            let known =
                crate::core::contracts::hotkeys::action_for_name(&format!("profile_switch:{name}"))
                    .is_some();
            check(
                &profile_error_key(name),
                name,
                &text,
                known,
                &mut errors,
                &mut seen,
            );
        }
        // WP-6: saved/applied dock slot rows share the duplicate space with global + profile rows.
        for (slot_id, display_name, is_saved, input) in &self.dock_hotkey_rows {
            if !*is_saved {
                continue;
            }
            let text = input.read(cx).value().trim().to_string();
            let known =
                crate::core::contracts::hotkeys::action_for_name(&format!("dock_toggle:{slot_id}"))
                    .is_some();
            check(
                &dock_slot_error_key(slot_id),
                display_name,
                &text,
                known,
                &mut errors,
                &mut seen,
            );
        }
        errors
    }

    pub(crate) fn capture_input(&self, target: &CaptureTarget) -> Option<&Entity<InputState>> {
        match target {
            CaptureTarget::Global(name) => self.hotkey_input(name),
            CaptureTarget::App(name) => self.app_input(name),
            CaptureTarget::Profile(name) => self.profile_hotkey_input(name),
            CaptureTarget::DockSlot(slot_id) => self.dock_hotkey_input(slot_id),
        }
    }

    /// Begin capturing a combo for `target` (Task 5.6/5.10): any
    /// in-flight capture on another row is cancelled first
    /// (restoring its text).
    pub(crate) fn start_capture(
        &mut self,
        target: CaptureTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.capturing.as_ref() == Some(&target) {
            self.cancel_capture(window, cx);
            return;
        }
        if self.capturing.is_some() {
            self.cancel_capture(window, cx);
        }
        let Some(input) = self.capture_input(&target).cloned() else {
            return;
        };
        self.capture_prev = Some(input.read(cx).value().to_string());
        self.capturing = Some(target);
        input.update(cx, |i, cx| {
            i.set_value("Press keys…".to_string(), window, cx)
        });
        // Focus the row-tracked handle so real keydowns dispatch
        // through the row and bubble to the root capture handler
        // (Task F11/D1). The capture input is disabled and cannot
        // take focus itself; without a focused element the root
        // `on_key_down` never fires in the real app.
        window.focus(&self.capture_focus, cx);
        // Suspend global registration so combos that are currently
        // registered reach the window as keydowns instead of being
        // eaten by the OS as WM_HOTKEY (Task F11/D1).
        self.set_hotkeys_suspended(cx, true);
        cx.notify();
    }

    /// Suspend/resume global hotkey registration around capture
    /// (Task F11/D1). Fire-and-forget: the worker's
    /// registration-finished ack republishes state either way, and
    /// the services-unavailable path is a silent no-op.
    pub(crate) fn set_hotkeys_suspended(&self, cx: &mut Context<Self>, suspended: bool) {
        let payload = if suspended {
            CommandPayload::HotkeysSuspend
        } else {
            CommandPayload::HotkeysResume
        };
        crate::gui::commands::run_command_capture(cx, payload, |_, _| {});
    }

    pub(crate) fn is_capturing(&self) -> bool {
        self.capturing.is_some()
    }

    /// Resume global hotkeys if a capture is active, exactly once
    /// (Task P2): clears the capture state and sends `HotkeysResume`
    /// without touching row inputs, for paths that have no `Window`
    /// (window-closed observer, close flow without a handle). The
    /// capturing row keeps its "Press keys…" text; callers that drop
    /// the form right after (minimize-to-tray) never render it again.
    /// Idempotent: a second call with no active capture is a no-op,
    /// so overlapping exit paths cannot double-resume.
    pub(crate) fn resume_hotkeys_if_capturing(&mut self, cx: &mut Context<Self>) {
        if self.capturing.is_none() {
            return;
        }
        self.capturing = None;
        self.capture_prev = None;
        self.set_hotkeys_suspended(cx, false);
        cx.notify();
    }

    /// Window-taking counterpart of `resume_hotkeys_if_capturing`:
    /// cancels an active capture via `cancel_capture`, restoring the
    /// row's pre-capture text as well as resuming global hotkeys.
    /// Idempotent for the same reason.
    pub(crate) fn cancel_capture_if_capturing(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.capturing.is_some() {
            self.cancel_capture(window, cx);
        }
    }

    /// Cancel capture, restoring the row's pre-capture text.
    pub(crate) fn cancel_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.capturing.take() else {
            return;
        };
        if let (Some(prev), Some(input)) = (
            self.capture_prev.take(),
            self.capture_input(&target).cloned(),
        ) {
            input.update(cx, |i, cx| i.set_value(prev, window, cx));
        }
        self.set_hotkeys_suspended(cx, false);
        cx.notify();
    }

    /// Route a keydown into the active capture (Task 5.6/5.10).
    /// Returns true when capturing consumed the event. Esc cancels; a
    /// modifier-only press keeps waiting; any other combo becomes the
    /// binding text (GPUI grammar for in-app rows, appended to the
    /// row's keystroke list when not already present).
    pub(crate) fn handle_capture_key(
        &mut self,
        event: &gpui_kit::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(target) = self.capturing.clone() else {
            return false;
        };
        if event.keystroke.key == "escape" {
            self.cancel_capture(window, cx);
            return true;
        }
        let m = &event.keystroke.modifiers;
        if let Some(combo) =
            format_key_combo(&event.keystroke.key, m.control, m.alt, m.shift, m.platform)
        {
            if let Some(input) = self.capture_input(&target).cloned() {
                let text = match &target {
                    CaptureTarget::Global(_)
                    | CaptureTarget::Profile(_)
                    | CaptureTarget::DockSlot(_) => combo,
                    CaptureTarget::App(_) => {
                        let gpui_combo = to_gpui_keystroke(&combo);
                        let current = self.capture_prev.clone().unwrap_or_default();
                        let existing: Vec<&str> = current
                            .split(',')
                            .map(|s| s.trim())
                            .filter(|s| !s.is_empty())
                            .collect();
                        if existing.contains(&gpui_combo.as_str()) {
                            current
                        } else if current.trim().is_empty() {
                            gpui_combo
                        } else {
                            format!("{current}, {gpui_combo}")
                        }
                    }
                };
                input.update(cx, |i, cx| i.set_value(text, window, cx));
            }
            self.capturing = None;
            self.capture_prev = None;
            self.set_hotkeys_suspended(cx, false);
            cx.notify();
        }
        true
    }

    /// Restore every row to its registry default binding (Task 5.6),
    /// rebuilding the row set from the registry at the current profile
    /// count (Task 5.9 fix): unknown rows are dropped (excluded from
    /// the saved map), capture/errors cleared. Dirty until Save.
    pub(crate) fn reset_hotkey_defaults(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let profile_count = self
            .app_store
            .read(cx)
            .snapshot
            .as_ref()
            .map(|s| s.profiles.len())
            .unwrap_or(9);
        let was_capturing = self.capturing.is_some();
        self.capturing = None;
        self.capture_prev = None;
        if was_capturing {
            self.set_hotkeys_suspended(cx, false);
        }
        self.hotkey_errors.clear();
        self.hotkey_rows = crate::core::contracts::hotkeys::hotkey_defs(profile_count)
            .iter()
            .map(|def| {
                let input = make_input(window, cx, "Not bound");
                let value = def.default_binding.clone().unwrap_or_default();
                input.update(cx, |i, cx| i.set_value(value, window, cx));
                (def.name.clone(), input)
            })
            .collect();
        // F5: profile switch hotkeys have no registry defaults — reset
        // clears every profile row (dirty until Save).
        for (name, input) in &self.profile_hotkey_rows {
            self.hotkey_errors.remove(&profile_error_key(name));
            let input = input.clone();
            input.update(cx, |i, cx| i.set_value(String::new(), window, cx));
        }
        for (slot_id, _, is_saved, input) in &self.dock_hotkey_rows {
            if !*is_saved {
                continue;
            }
            self.hotkey_errors.remove(&dock_slot_error_key(slot_id));
            let input = input.clone();
            input.update(cx, |i, cx| i.set_value(String::new(), window, cx));
        }
        // In-app rows reset to config defaults too (Task 5.10).
        let app_defaults = crate::core::config::default_app_shortcuts();
        for def in crate::gui::APP_SHORTCUT_DEFS {
            self.field_errors.remove(def.name);
        }
        self.app_rows = crate::gui::APP_SHORTCUT_DEFS
            .iter()
            .map(|def| {
                let input = make_input(window, cx, "Not bound");
                let value = app_defaults
                    .get(def.name)
                    .map(|keys| keys.join(", "))
                    .unwrap_or_default();
                input.update(cx, |i, cx| i.set_value(value, window, cx));
                (def.name.to_string(), input)
            })
            .collect();
        cx.notify();
    }

    pub(crate) fn apply_hotkeys(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if cx
            .try_global::<AppServices>()
            .map(|s| s.cmd_requests_tx.clone())
            .is_none()
        {
            push_error(cx, "Still loading — not connected yet.");
            return;
        }
        // Per-row validation first (Task 5.6): block dispatch while any
        // row is invalid, highlight rows inline, focus the first one.
        // An all-cleared map is valid (unbind everything).
        let errors = self.validate_hotkey_rows(cx);
        if !errors.is_empty() {
            let count = errors.len();
            let first = self
                .hotkey_rows
                .iter()
                .find(|(name, _)| errors.contains_key(name))
                .map(|(_, input)| input.clone())
                .or_else(|| {
                    self.profile_hotkey_rows
                        .iter()
                        .find(|(name, _)| errors.contains_key(&profile_error_key(name)))
                        .map(|(_, input)| input.clone())
                })
                .or_else(|| {
                    self.dock_hotkey_rows
                        .iter()
                        .find(|(id, _, _, _)| errors.contains_key(&dock_slot_error_key(id)))
                        .map(|(_, _, _, input)| input.clone())
                });
            self.hotkey_errors = errors;
            push_error(cx, &format!("{count} hotkey row(s) need attention"));
            if let Some(input) = first {
                let handle = input.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
            }
            cx.notify();
            return;
        }
        self.hotkey_errors.clear();
        // F5: persist changed per-profile hotkeys (one SetProfileHotkey
        // per changed row; the worker validates, saves, and re-registers
        // the combined map). Dispatched before HotkeysSet; the worker
        // serializes both saves over the whole draft.
        if let Some(snapshot) = self.app_store.read(cx).snapshot.clone() {
            for (name, binding) in self.changed_profile_hotkeys(cx, &snapshot) {
                crate::gui::commands::run_command_capture(
                    cx,
                    CommandPayload::SetProfileHotkey { name, binding },
                    move |app, result| {
                        if let Err(e) = result {
                            push_error(app, &format!("save profile hotkey failed: {e}"));
                        }
                    },
                );
            }
            for (slot_id, binding) in self.changed_dock_hotkeys(cx, &snapshot) {
                crate::gui::commands::run_command_capture(
                    cx,
                    CommandPayload::SetDockSlotHotkey { slot_id, binding },
                    move |app, result| {
                        if let Err(e) = result {
                            push_error(app, &format!("save dock hotkey failed: {e}"));
                        }
                    },
                );
            }
        }
        // In-app shortcuts persist through the same Save (Task 5.10):
        // validate, then dispatch SettingsApply with the snapshot's
        // settings unchanged and the form's options + parsed map.
        match self.collect_app_shortcuts(cx) {
            Ok(app_shortcuts) => {
                if let Some(snapshot) = self.app_store.read(cx).snapshot.clone() {
                    let options = AppOptionsDto {
                        auto_start: self.auto_start,
                        close_action: self.close_action,
                        app_shortcuts,
                    };
                    crate::gui::commands::run_command_capture(
                        cx,
                        CommandPayload::SettingsApply {
                            settings: snapshot.settings.clone(),
                            options,
                        },
                        move |app, result| {
                            if let Err(e) = result {
                                push_error(app, &format!("save shortcuts failed: {e}"));
                            }
                        },
                    );
                }
            }
            Err(errors) => {
                let count = errors.len();
                let first = self
                    .app_rows
                    .iter()
                    .find(|(name, _)| errors.contains_key(name))
                    .map(|(_, input)| input.clone());
                self.field_errors = errors;
                push_error(cx, &format!("{count} shortcut row(s) need attention"));
                if let Some(input) = first {
                    let handle = input.read(cx).focus_handle(cx);
                    window.focus(&handle, cx);
                }
                cx.notify();
                return;
            }
        }
        let map = self.hotkey_map(cx);
        // The command reply only proves the bindings were validated,
        // persisted and queued for re-registration. Defer the "saved"
        // feedback until the post-registration snapshot lands (see
        // `sync`); an error reply clears the pending save immediately.
        let baseline_seq = self
            .app_store
            .read(cx)
            .snapshot
            .as_ref()
            .map(|s| s.hotkey_registration_seq)
            .unwrap_or(0);
        self.pending_hotkey_save = Some(PendingHotkeySave {
            submitted: map.clone(),
            baseline_seq,
        });
        let this = cx.entity();
        crate::gui::commands::run_command_capture(
            cx,
            CommandPayload::HotkeysSet { hotkeys: map },
            move |app, result| match result {
                Ok(_) => {}
                Err(e) => {
                    this.update(app, |f, _cx| f.pending_hotkey_save = None);
                    push_error(app, &format!("save hotkeys failed: {e}"));
                }
            },
        );
    }
}

/// Error-map key for a per-profile hotkey row (F5): namespaced so a
/// profile named like a global action can never collide in the shared
/// `hotkey_errors` map.
pub(crate) fn profile_error_key(name: &str) -> String {
    format!("profile:{name}")
}

pub(crate) fn dock_slot_error_key(slot_id: &str) -> String {
    format!("dock_slot:{slot_id}")
}

/// Format a captured keystroke as a binding string in the stored
/// grammar (`Ctrl+Shift+1`, `Win+Up`, `Ctrl+Alt+Left`): modifiers in
/// Ctrl/Alt/Shift/Win order (platform renders as `Win`, matching
/// stored defaults), key names capitalized (`Up`, `F9`, letters
/// uppercase). Returns `None` for modifier-only presses (keep
/// capturing) and empty keys. Pure so the grammar is unit-testable.
pub(crate) fn format_key_combo(
    key: &str,
    control: bool,
    alt: bool,
    shift: bool,
    platform: bool,
) -> Option<String> {
    // GPUI's Windows keyboard layer converts Shift+digit/punctuation
    // presses to the shifted character and clears the Shift modifier
    // (gpui-pre-windows `get_keystroke_key`), so Ctrl+Shift+9 arrives
    // as key="(" with shift=false. Map the US-layout shifted char
    // back to its unshifted key and restore Shift (Task F11/D1) —
    // the stored grammar names the unshifted key (`Ctrl+Shift+9`).
    let (key, shift) = match (key, shift) {
        ("~", false) => ("`", true),
        ("!", false) => ("1", true),
        ("@", false) => ("2", true),
        ("#", false) => ("3", true),
        ("$", false) => ("4", true),
        ("%", false) => ("5", true),
        ("^", false) => ("6", true),
        ("&", false) => ("7", true),
        ("*", false) => ("8", true),
        ("(", false) => ("9", true),
        (")", false) => ("0", true),
        ("_", false) => ("-", true),
        ("+", false) => ("=", true),
        ("{", false) => ("[", true),
        ("}", false) => ("]", true),
        ("|", false) => ("\\", true),
        (":", false) => (";", true),
        ("\"", false) => ("'", true),
        ("<", false) => (",", true),
        (">", false) => (".", true),
        ("?", false) => ("/", true),
        (other, shift) => (other, shift),
    };
    let key_name = normalize_key_name(key)?;
    let mut parts: Vec<String> = Vec::new();
    if control {
        parts.push("Ctrl".to_string());
    }
    if alt {
        parts.push("Alt".to_string());
    }
    if shift {
        parts.push("Shift".to_string());
    }
    if platform {
        parts.push("Win".to_string());
    }
    parts.push(key_name);
    Some(parts.join("+"))
}

fn normalize_key_name(key: &str) -> Option<String> {
    let k = key.trim();
    if k.is_empty() {
        return None;
    }
    let lower = k.to_ascii_lowercase();
    match lower.as_str() {
        // Modifier-only presses: keep waiting for the actual key.
        "control" | "ctrl" | "alt" | "shift" | "meta" | "super" | "win" | "cmd" | "command"
        | "option" => None,
        "up" => Some("Up".to_string()),
        "down" => Some("Down".to_string()),
        "left" => Some("Left".to_string()),
        "right" => Some("Right".to_string()),
        "home" => Some("Home".to_string()),
        "end" => Some("End".to_string()),
        "pageup" => Some("PageUp".to_string()),
        "pagedown" => Some("PageDown".to_string()),
        "insert" => Some("Insert".to_string()),
        "delete" => Some("Delete".to_string()),
        "space" => Some("Space".to_string()),
        "enter" => Some("Enter".to_string()),
        "tab" => Some("Tab".to_string()),
        "backspace" => Some("Backspace".to_string()),
        "escape" => Some("Escape".to_string()),
        _ => {
            if lower.len() > 1
                && lower.starts_with('f')
                && lower[1..].chars().all(|c| c.is_ascii_digit())
            {
                // F1..F24 (gpui names them lowercase).
                Some(format!("F{}", &lower[1..]))
            } else if k.chars().count() == 1 {
                // Letters uppercase; digits/punctuation unchanged.
                Some(k.to_uppercase())
            } else {
                Some(k.to_string())
            }
        }
    }
}

#[cfg(all(test, feature = "gui-test"))]
#[path = "hotkeys_tests.rs"]
mod tests;
