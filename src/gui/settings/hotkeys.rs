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
            if crate::contracts::hotkeys::validate_binding(text).is_err() {
                errors.insert(error_key.to_string(), "Invalid binding syntax".to_string());
                return;
            }
            let normalized = crate::contracts::hotkeys::normalize_binding(text);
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
            let key = crate::contracts::hotkeys::canonical_binding_key(text);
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
            let known = crate::contracts::hotkeys::action_for_name(name).is_some();
            check(name, name, &text, known, &mut errors, &mut seen);
        }
        // F5: profile rows share the duplicate space with global rows
        // (and each other); errors are keyed by profile_error_key.
        for (name, input) in &self.profile_hotkey_rows {
            let text = input.read(cx).value().trim().to_string();
            let known =
                crate::contracts::hotkeys::action_for_name(&format!("profile_switch:{name}"))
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
        errors
    }

    pub(crate) fn capture_input(&self, target: &CaptureTarget) -> Option<&Entity<InputState>> {
        match target {
            CaptureTarget::Global(name) => self.hotkey_input(name),
            CaptureTarget::App(name) => self.app_input(name),
            CaptureTarget::Profile(name) => self.profile_hotkey_input(name),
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
                    CaptureTarget::Global(_) | CaptureTarget::Profile(_) => combo,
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
        self.hotkey_rows = crate::contracts::hotkeys::hotkey_defs(profile_count)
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
        // In-app rows reset to config defaults too (Task 5.10).
        let app_defaults = crate::config::default_app_shortcuts();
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
mod tests {
    use super::super::{CaptureTarget, SettingsForm};
    use crate::api::dto::{RectDto, StateSnapshot};
    use crate::api::state::Inner;
    use crate::config::default_config;
    use crate::gui::state::AppStore;
    use crate::system::HotkeyFailures;
    use gpui_kit::AppContext;

    use super::super::tests::snapshot;

    /// Task 5.6 (#39): captured keystrokes format into the stored
    /// binding grammar; modifier-only presses keep waiting.
    #[test]
    fn format_key_combo_matches_stored_grammar() {
        use super::format_key_combo;

        assert_eq!(
            format_key_combo("1", true, false, true, false).as_deref(),
            Some("Ctrl+Shift+1")
        );
        assert_eq!(
            format_key_combo("up", false, false, false, true).as_deref(),
            Some("Win+Up")
        );
        assert_eq!(
            format_key_combo("left", true, true, false, false).as_deref(),
            Some("Ctrl+Alt+Left")
        );
        assert_eq!(
            format_key_combo("a", false, false, false, false).as_deref(),
            Some("A")
        );
        assert_eq!(
            format_key_combo("f9", true, false, false, false).as_deref(),
            Some("Ctrl+F9")
        );
        // GPUI Windows reports Shift+digit as the shifted char with
        // Shift cleared (Task F11/D1): unshift back to the stored key.
        assert_eq!(
            format_key_combo("(", true, false, false, false).as_deref(),
            Some("Ctrl+Shift+9")
        );
        assert_eq!(
            format_key_combo("$", true, false, false, false).as_deref(),
            Some("Ctrl+Shift+4")
        );
        assert_eq!(
            format_key_combo("?", false, false, false, true).as_deref(),
            Some("Shift+Win+/")
        );
        // Modifier-only presses and empty keys: keep capturing.
        assert_eq!(format_key_combo("control", true, false, false, false), None);
        assert_eq!(format_key_combo("shift", false, false, true, false), None);
        assert_eq!(format_key_combo("", false, false, false, false), None);
    }

    /// Task 5.6 (#39): per-row validation — syntax, modifier
    /// requirement, duplicates on both rows; empty = valid unbound
    /// and excluded from the saved map.
    #[gpui_kit::test]
    fn hotkey_row_validation_and_clear_semantics(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let snap = snapshot(false, false);
        window.update(|window, app| {
            gpui_kit::init(app);
            let store = app.new(|_| AppStore::new());
            store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
            let form = app.new(|cx| SettingsForm::new(window, cx, store));
            form.update(app, |f, cx| f.sync(Some(&snap), window, cx));
            let rows: Vec<(
                String,
                gpui_kit::Entity<gpui_kit::component::input::InputState>,
            )> = form.read(app).hotkey_rows.clone();
            assert!(rows.len() >= 2, "defaults must seed rows");
            let mut set_row = |idx: usize, text: &str, app: &mut gpui_kit::App| {
                rows[idx]
                    .1
                    .update(app, |i, cx| i.set_value(text.to_string(), window, cx));
            };

            // Duplicate normalized combo on two rows: both flagged.
            // N10: reversed modifier order is still the same combo.
            set_row(0, "Ctrl+Shift+9", app);
            set_row(1, "Shift+Ctrl+9", app);
            let errors = form.read(app).validate_hotkey_rows(app);
            assert!(
                errors.contains_key(&rows[0].0),
                "row0 duplicate: {errors:?}"
            );
            assert!(
                errors.contains_key(&rows[1].0),
                "row1 duplicate: {errors:?}"
            );

            // Syntax error + modifier-less: flagged per row.
            set_row(0, "Ctr+Shift+0", app);
            set_row(1, "A", app);
            let errors = form.read(app).validate_hotkey_rows(app);
            assert!(errors.contains_key(&rows[0].0), "syntax: {errors:?}");
            assert!(
                errors
                    .get(&rows[1].0)
                    .is_some_and(|m| m.contains("Ctrl, Alt or Win")),
                "modifier-less must be flagged: {errors:?}"
            );

            // Empty row: valid unbound, excluded from the saved map.
            set_row(0, "", app);
            set_row(1, "Ctrl+Alt+R", app);
            let errors = form.read(app).validate_hotkey_rows(app);
            assert!(
                !errors.contains_key(&rows[0].0),
                "empty must be valid: {errors:?}"
            );
            let map = form.read(app).hotkey_map(app);
            assert!(
                !map.contains_key(&rows[0].0),
                "cleared row excluded from map"
            );
            assert_eq!(map.get(&rows[1].0).map(String::as_str), Some("Ctrl+Alt+R"));
        });
    }

    /// Snapshot with `count` profiles (plus optional extra hotkey
    /// bindings) for row-set tests.
    fn snapshot_with_profiles(count: usize, extra_hotkeys: &[(&str, &str)]) -> StateSnapshot {
        let mut inner = Inner::new(default_config());
        while inner.draft.profiles.len() < count {
            let n = inner.draft.profiles.len() + 1;
            let name = format!("Extra{n}");
            inner.draft.profiles.insert(
                name.clone(),
                crate::config::Profile {
                    name,
                    hotkey: String::new(),
                    zones: vec![],
                },
            );
        }
        while inner.draft.profiles.len() > count {
            let last = inner.draft.profiles.keys().last().cloned().unwrap();
            inner.draft.profiles.remove(&last);
        }
        for (k, v) in extra_hotkeys {
            inner.draft.hotkeys.insert(k.to_string(), v.to_string());
        }
        inner.state_snapshot(
            RectDto {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            &HotkeyFailures::default(),
            false,
        )
    }

    /// Task 5.9 fix: profile-count changes alone (bindings unchanged)
    /// add/remove profile_N rows via diff — surviving rows keep edited
    /// texts, bound slots beyond the count survive as extra rows, and
    /// an active capture is cleared safely. Reset rebuilds the
    /// registry shape (unknown rows dropped).
    #[gpui_kit::test]
    fn hotkey_rows_follow_profile_count_without_clobbering_edits(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let window = cx.add_empty_window();
        window.update(|window, app| {
            gpui_kit::init(app);
            let store = app.new(|_| AppStore::new());
            let form = app.new(|cx| SettingsForm::new(window, cx, store.clone()));
            let row_value = |form: &gpui_kit::Entity<SettingsForm>,
                             app: &gpui_kit::App,
                             name: &str|
             -> Option<String> {
                form.read(app)
                    .hotkey_input(name)
                    .map(|i| i.read(app).value().to_string())
            };

            // 3 profiles: slots 1..=9 only.
            let snap3 = snapshot_with_profiles(3, &[]);
            store.update(app, |s, _cx| s.snapshot = Some(snap3.clone()));
            form.update(app, |f, cx| f.sync(Some(&snap3), window, cx));
            assert!(row_value(&form, app, "profile_9").is_some());
            assert!(row_value(&form, app, "profile_10").is_none());

            // Edit profile_1, then a ≤9 count-only change (3→4 profiles,
            // same max(9,count) row set, bindings unchanged): the edit
            // must survive (no reseed on count-only changes).
            let p1 = form.read(app).hotkey_input("profile_1").unwrap().clone();
            p1.update(app, |i, cx| {
                i.set_value("Ctrl+Alt+Z".to_string(), window, cx)
            });
            let snap4 = snapshot_with_profiles(4, &[]);
            store.update(app, |s, _cx| s.snapshot = Some(snap4.clone()));
            form.update(app, |f, cx| f.sync(Some(&snap4), window, cx));
            assert_eq!(
                row_value(&form, app, "profile_1").as_deref(),
                Some("Ctrl+Alt+Z"),
                "≤9 count-only change must not clobber edits"
            );

            // Capture survives a ≤9 count-only change (row set unchanged).
            form.update(app, |f, cx| {
                f.start_capture(CaptureTarget::Global("profile_1".to_string()), window, cx)
            });
            assert!(form.read(app).is_capturing());
            assert_eq!(
                window.focused(app),
                Some(form.read(app).capture_focus.clone()),
                "start_capture must focus the capture handle so real keydowns \
                 dispatch through the row to the root handler (Task F11/D1)"
            );
            let snap5 = snapshot_with_profiles(5, &[]);
            store.update(app, |s, _cx| s.snapshot = Some(snap5.clone()));
            form.update(app, |f, cx| f.sync(Some(&snap5), window, cx));
            assert!(
                form.read(app).is_capturing(),
                "capture must survive a ≤9 count-only change"
            );
            assert_eq!(
                row_value(&form, app, "profile_1").as_deref(),
                Some("Press keys…"),
                "capture placeholder must be untouched"
            );

            // Grow to 11 profiles (bindings unchanged): rows added,
            // capture cleared by the row-set change, edit restored.
            let snap11 = snapshot_with_profiles(11, &[]);
            store.update(app, |s, _cx| s.snapshot = Some(snap11.clone()));
            form.update(app, |f, cx| f.sync(Some(&snap11), window, cx));
            assert_eq!(row_value(&form, app, "profile_10").as_deref(), Some(""));
            assert_eq!(row_value(&form, app, "profile_11").as_deref(), Some(""));
            assert_eq!(
                row_value(&form, app, "profile_1").as_deref(),
                Some("Ctrl+Alt+Z"),
                "surviving row edit must survive a count-only change"
            );
            assert!(
                !form.read(app).is_capturing(),
                "row-set change (5→11) clears capture and restores text"
            );

            // Capture again, then a further row-set change (11→12)
            // clears it and restores the text.
            form.update(app, |f, cx| {
                f.start_capture(CaptureTarget::Global("profile_1".to_string()), window, cx)
            });
            assert!(form.read(app).is_capturing());
            let snap12 = snapshot_with_profiles(12, &[]);
            store.update(app, |s, _cx| s.snapshot = Some(snap12.clone()));
            form.update(app, |f, cx| f.sync(Some(&snap12), window, cx));
            assert!(
                !form.read(app).is_capturing(),
                "capture cleared on row-set change"
            );
            assert_eq!(
                row_value(&form, app, "profile_1").as_deref(),
                Some("Ctrl+Alt+Z"),
                "capture restore must keep the pre-capture edited text"
            );

            // Bound profile_11 in snapshot, count drops to 10: row stays
            // as an extra row with its binding intact.
            let snap11_bound = snapshot_with_profiles(11, &[("profile_11", "Ctrl+Shift+9")]);
            store.update(app, |s, _cx| s.snapshot = Some(snap11_bound.clone()));
            form.update(app, |f, cx| f.sync(Some(&snap11_bound), window, cx));
            let snap10_bound = snapshot_with_profiles(10, &[("profile_11", "Ctrl+Shift+9")]);
            store.update(app, |s, _cx| s.snapshot = Some(snap10_bound.clone()));
            form.update(app, |f, cx| f.sync(Some(&snap10_bound), window, cx));
            assert_eq!(
                row_value(&form, app, "profile_11").as_deref(),
                Some("Ctrl+Shift+9"),
                "bound slot beyond count must survive as extra row"
            );

            // Reset rebuilds registry shape at current count (10):
            // profile_11 (bound in snapshot, beyond registry slots) is
            // dropped from the UI rows.
            form.update(app, |f, cx| f.reset_hotkey_defaults(window, cx));
            assert_eq!(
                row_value(&form, app, "profile_1").as_deref(),
                Some("Ctrl+Shift+1")
            );
            assert!(row_value(&form, app, "profile_11").is_none());
            assert!(row_value(&form, app, "profile_10").is_some());
        });
    }

    /// Task P2: `resume_hotkeys_if_capturing` (the no-Window helper
    /// used by the window-closed observer and the close flow) sends
    /// `HotkeysResume` exactly once per capture and is a no-op when
    /// not capturing; the window-taking wrapper restores the row
    /// text and likewise resumes exactly once.
    #[gpui_kit::test]
    fn resume_hotkeys_if_capturing_resumes_exactly_once(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let (recorded, form) = window.update(|window, app| {
            gpui_kit::init(app);
            let snap = snapshot(false, false);

            let (cmd_requests_tx, mut cmd_requests_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorded_pump = recorded.clone();
            app.spawn(async move |_cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    recorded_pump
                        .lock()
                        .unwrap()
                        .push(format!("{:?}", req.payload));
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();

            let store = app.new(|_| AppStore::new());
            store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
            let form = app.new(|cx| SettingsForm::new(window, cx, store.clone()));
            form.update(app, |f, cx| f.sync(Some(&snap), window, cx));

            let dialog_service = app.new(|_| crate::gui::state::DialogService::new());
            let editor_store = app.new(|_| crate::gui::state::EditorStore::new());
            let canvas_store = app.new(|cx| crate::gui::state::CanvasStore::new(cx));
            let apply_results = app.new(|_| crate::gui::state::ApplyResultsStore::default());
            let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
            app.set_global(crate::gui::services::AppServices {
                app_store: store,
                editor_store,
                dialog_service,
                canvas_store,
                apply_results,
                resizable_state,
                cmd_requests_tx,
                to_ui_tx,
                shutdown,
                startup_failed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                bridge_task: None,
                shutdown_task: None,
                exit_task: None,
                quit_subscription: None,
                window_closed_sub: None,
                appearance_sub: None,
                window_open: true,
                window_handle: None,
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: Some(form.clone()),
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });

            (recorded, form)
        });
        window.run_until_parked();
        let resumes = |recorded: &std::sync::Arc<std::sync::Mutex<Vec<String>>>| {
            recorded
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.contains("HotkeysResume"))
                .count()
        };

        // Arm, then resume twice: exactly one Resume, capture gone.
        window.update(|window, app| {
            form.update(app, |f, cx| {
                f.start_capture(CaptureTarget::Global("profile_1".to_string()), window, cx)
            });
            assert!(form.read(app).is_capturing());
            form.update(app, |f, cx| f.resume_hotkeys_if_capturing(cx));
            form.update(app, |f, cx| f.resume_hotkeys_if_capturing(cx));
            assert!(!form.read(app).is_capturing());
        });
        window.run_until_parked();
        assert_eq!(resumes(&recorded), 1, "double resume must fire once");

        // Arm again, cancel via the window wrapper twice: row text
        // restored, exactly one more Resume. (The resume-only phase
        // above left the placeholder in the row, so reset the row
        // text first — that is the pre-capture text this arm saves.)
        window.update(|window, app| {
            let input = form
                .read(app)
                .hotkey_input("profile_1")
                .expect("profile_1 row")
                .clone();
            input.update(app, |i, cx| {
                i.set_value("Ctrl+Shift+1".to_string(), window, cx)
            });
            form.update(app, |f, cx| {
                f.start_capture(CaptureTarget::Global("profile_1".to_string()), window, cx)
            });
            assert!(form.read(app).is_capturing());
            form.update(app, |f, cx| f.cancel_capture_if_capturing(window, cx));
            form.update(app, |f, cx| f.cancel_capture_if_capturing(window, cx));
            assert!(!form.read(app).is_capturing());
            let value = form
                .read(app)
                .hotkey_input("profile_1")
                .map(|i| i.read(app).value().to_string());
            assert_eq!(
                value.as_deref(),
                Some("Ctrl+Shift+1"),
                "window cancel must restore the pre-capture text"
            );
        });
        window.run_until_parked();
        assert_eq!(resumes(&recorded), 2, "second capture resumes once more");
        let recorded = recorded.lock().unwrap();
        assert_eq!(
            recorded
                .iter()
                .filter(|p| p.contains("HotkeysSuspend"))
                .count(),
            2,
            "each arm suspends once: {recorded:?}"
        );
        assert_eq!(
            recorded
                .iter()
                .filter(|p| p.contains("HotkeysResume"))
                .count(),
            2,
            "each capture end resumes once: {recorded:?}"
        );
    }

    /// F5: profile hotkey rows sync from the snapshot draft, capture into
    /// AHK grammar, validate duplicates across global+profile rows, and
    /// dispatch SetProfileHotkey on Save for changed rows.
    #[gpui_kit::test]
    fn profile_hotkey_rows_sync_capture_validate_and_save(cx: &mut gpui_kit::TestAppContext) {
        use super::profile_error_key;
        let window = cx.add_empty_window();
        let (recorded, form, snap) = window.update(|window, app| {
            gpui_kit::init(app);
            let mut inner = Inner::new(default_config());
            inner.draft.profiles.get_mut("Coding").unwrap().hotkey = "Ctrl+Alt+F9".into();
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

            let (cmd_requests_tx, mut cmd_requests_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorded_pump = recorded.clone();
            app.spawn(async move |_cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    recorded_pump
                        .lock()
                        .unwrap()
                        .push(format!("{:?}", req.payload));
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();

            let store = app.new(|_| AppStore::new());
            store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
            let form = app.new(|cx| SettingsForm::new(window, cx, store.clone()));
            form.update(app, |f, cx| f.sync(Some(&snap), window, cx));

            let dialog_service = app.new(|_| crate::gui::state::DialogService::new());
            let editor_store = app.new(|_| crate::gui::state::EditorStore::new());
            let canvas_store = app.new(|cx| crate::gui::state::CanvasStore::new(cx));
            let apply_results = app.new(|_| crate::gui::state::ApplyResultsStore::default());
            let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
            app.set_global(crate::gui::services::AppServices {
                app_store: store,
                editor_store,
                dialog_service,
                canvas_store,
                apply_results,
                resizable_state,
                cmd_requests_tx,
                to_ui_tx,
                shutdown,
                startup_failed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                bridge_task: None,
                shutdown_task: None,
                exit_task: None,
                quit_subscription: None,
                window_closed_sub: None,
                appearance_sub: None,
                window_open: true,
                window_handle: None,
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: Some(form.clone()),
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });

            (recorded, form, snap)
        });
        window.run_until_parked();

        let row_text = |form: &gpui_kit::Entity<SettingsForm>,
                        app: &gpui_kit::App,
                        name: &str|
         -> Option<String> {
            form.read(app)
                .profile_hotkey_input(name)
                .map(|i| i.read(app).value().to_string())
        };

        window.update(|window, app| {
            // Synced from the snapshot draft profile hotkeys.
            assert_eq!(
                row_text(&form, app, "Coding").as_deref(),
                Some("Ctrl+Alt+F9")
            );
            assert_eq!(row_text(&form, app, "Trading").as_deref(), Some(""));
            assert!(
                !form.read(app).are_hotkeys_dirty(app, &snap),
                "freshly synced profile rows must be clean"
            );

            // Edit: dirty + changed list carries the new binding.
            let coding = form
                .read(app)
                .profile_hotkey_input("Coding")
                .unwrap()
                .clone();
            coding.update(app, |i, cx| {
                i.set_value("Ctrl+Alt+F8".to_string(), window, cx)
            });
            assert!(form.read(app).are_hotkeys_dirty(app, &snap));
            assert_eq!(
                form.read(app).changed_profile_hotkeys(app, &snap),
                vec![("Coding".to_string(), "Ctrl+Alt+F8".to_string())]
            );

            // Duplicate across global+profile: Trading set to profile_1's
            // default combo flags BOTH rows.
            let trading = form
                .read(app)
                .profile_hotkey_input("Trading")
                .unwrap()
                .clone();
            trading.update(app, |i, cx| {
                i.set_value("Ctrl+Shift+1".to_string(), window, cx)
            });
            let errors = form.read(app).validate_hotkey_rows(app);
            assert!(
                errors.contains_key(&profile_error_key("Trading")),
                "profile duplicate must be flagged: {errors:?}"
            );
            assert!(
                errors.contains_key("profile_1"),
                "global duplicate counterpart must be flagged: {errors:?}"
            );
            trading.update(app, |i, cx| i.set_value(String::new(), window, cx));

            // Invalid grammar on a profile row is flagged too.
            trading.update(app, |i, cx| {
                i.set_value("Ctr+Alt+F9".to_string(), window, cx)
            });
            let errors = form.read(app).validate_hotkey_rows(app);
            assert!(
                errors.contains_key(&profile_error_key("Trading")),
                "invalid profile binding must be flagged: {errors:?}"
            );
            trading.update(app, |i, cx| i.set_value(String::new(), window, cx));

            // Capture into the profile row (F11 flow): Ctrl+Alt+F10.
            form.update(app, |f, cx| {
                f.start_capture(CaptureTarget::Profile("Coding".to_string()), window, cx)
            });
            assert!(form.read(app).is_capturing());
            let event = gpui_kit::KeyDownEvent {
                keystroke: gpui_kit::Keystroke::parse("ctrl-alt-f10").expect("keystroke parses"),
                is_held: false,
                prefer_character_input: false,
            };
            let consumed = form.update(app, |f, cx| f.handle_capture_key(&event, window, cx));
            assert!(consumed);
            assert!(!form.read(app).is_capturing());
            assert_eq!(
                row_text(&form, app, "Coding").as_deref(),
                Some("Ctrl+Alt+F10")
            );

            // Save dispatches SetProfileHotkey for the changed row.
            form.update(app, |f, cx| f.apply_hotkeys(window, cx));
        });
        window.run_until_parked();
        let recorded = recorded.lock().unwrap();
        assert!(
            recorded.iter().any(|p| p.contains("SetProfileHotkey")
                && p.contains("Coding")
                && p.contains("Ctrl+Alt+F10")),
            "save must dispatch SetProfileHotkey for the changed row: {recorded:?}"
        );
        assert!(
            recorded.iter().any(|p| p.contains("HotkeysSet")),
            "save must still dispatch the global HotkeysSet: {recorded:?}"
        );
    }
}
