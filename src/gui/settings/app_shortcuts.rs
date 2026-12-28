use super::*;

impl SettingsForm {
    /// Current bindings by name. Empty rows are unbound and excluded
    /// (Task 5.6 Clear semantics: missing key = action unregistered).
    /// Parse + validate the in-app shortcut rows (Task 5.10): grammar
    /// via the shared config validator, duplicates across actions
    /// flagged on both rows. Empty rows are unbound (excluded).
    pub(crate) fn collect_app_shortcuts(
        &self,
        cx: &App,
    ) -> Result<BTreeMap<String, Vec<String>>, FieldErrors> {
        let mut errors: FieldErrors = BTreeMap::new();
        let mut shortcuts: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        for (name, input) in &self.app_rows {
            let text = input.read(cx).value().to_string();
            let keys: Vec<String> = text
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if keys.is_empty() {
                continue;
            }
            if !crate::gui::APP_SHORTCUT_DEFS
                .iter()
                .any(|d| d.name == name.as_str())
            {
                errors.insert(name.clone(), "Unknown action".to_string());
                continue;
            }
            let mut valid = true;
            for key in &keys {
                if !crate::core::config::validate_app_shortstroke(key) {
                    errors.insert(name.clone(), format!("Invalid shortcut '{key}'"));
                    valid = false;
                    break;
                }
                let norm = key.to_ascii_lowercase();
                if let Some(other) = seen.get(&norm) {
                    errors.insert(name.clone(), format!("Duplicate of {other}"));
                    errors
                        .entry(other.clone())
                        .or_insert_with(|| format!("Duplicate of {name}"));
                    valid = false;
                } else {
                    seen.insert(norm, name.clone());
                }
            }
            if valid {
                shortcuts.insert(name.clone(), keys);
            }
        }
        if errors.is_empty() {
            Ok(shortcuts)
        } else {
            Err(errors)
        }
    }

    pub(crate) fn app_input(&self, name: &str) -> Option<&Entity<InputState>> {
        self.app_rows
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, input)| input)
    }
}

/// Convert a captured combo in stored global-hotkey grammar
/// (`Ctrl+Shift+9`, `Win+Up`) to GPUI keystroke grammar
/// (`ctrl-shift-9`, `cmd-up`) (Task 5.10). Pure; round-trips through
/// `format_key_combo` output.
pub(crate) fn to_gpui_keystroke(combo: &str) -> String {
    combo
        .split('+')
        .map(|token| match token.trim().to_ascii_lowercase().as_str() {
            "ctrl" => "ctrl".to_string(),
            "alt" => "alt".to_string(),
            "shift" => "shift".to_string(),
            "win" | "meta" | "super" | "cmd" => "cmd".to_string(),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join("-")
}

#[cfg(all(test, feature = "gui-test"))]
mod tests {
    use super::super::tests::snapshot;
    use super::super::SettingsForm;
    use crate::gui::state::AppStore;
    use gpui_kit::AppContext;

    /// Task 5.10 (#54): captured combos convert to GPUI grammar and
    /// parse back through GPUI's own keystroke parser.
    #[test]
    fn to_gpui_keystroke_converts_and_parses() {
        use super::to_gpui_keystroke;

        assert_eq!(to_gpui_keystroke("Ctrl+Shift+9"), "ctrl-shift-9");
        assert_eq!(to_gpui_keystroke("Win+Up"), "cmd-up");
        assert_eq!(to_gpui_keystroke("Ctrl+Alt+Left"), "ctrl-alt-left");
        assert_eq!(to_gpui_keystroke("A"), "a");
        for converted in ["ctrl-shift-9", "cmd-up", "ctrl-alt-left", "a", "shift-left"] {
            assert!(
                gpui_kit::Keystroke::parse(converted).is_ok(),
                "'{converted}' must parse as a GPUI keystroke"
            );
        }
    }

    /// Task 5.10 (#54): duplicate in-app keystrokes across actions are
    /// flagged on both rows; invalid grammar is flagged per row.
    #[gpui_kit::test]
    fn app_shortcut_validation_flags_duplicates_and_bad_grammar(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let snap = snapshot(false, false);
        window.update(|window, app| {
            gpui_kit::init(app);
            let store = app.new(|_| AppStore::new());
            store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
            let form = app.new(|cx| SettingsForm::new(window, cx, store));
            form.update(app, |f, cx| f.sync(Some(&snap), window, cx));

            let mut set_app = |name: &str, text: &str, app: &mut gpui_kit::App| {
                let input = form.read(app).app_input(name).expect("app row").clone();
                input.update(app, |i, cx| i.set_value(text.to_string(), window, cx));
            };

            // Same keystroke on undo + redo: both flagged.
            set_app("undo", "ctrl-z", app);
            set_app("redo", "ctrl-z", app);
            let errors = form
                .read(app)
                .collect_app_shortcuts(app)
                .expect_err("dup must fail");
            assert!(errors.contains_key("undo"), "undo dup: {errors:?}");
            assert!(errors.contains_key("redo"), "redo dup: {errors:?}");

            // Bad grammar token.
            set_app("redo", "ctrl-shift-z", app);
            set_app("save", "ctrl-", app);
            let errors = form
                .read(app)
                .collect_app_shortcuts(app)
                .expect_err("bad grammar must fail");
            assert!(errors.contains_key("save"), "save grammar: {errors:?}");
        });
    }
}
