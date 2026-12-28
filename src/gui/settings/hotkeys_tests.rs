use super::super::{CaptureTarget, SettingsForm};
use crate::api::dto::{RectDto, StateSnapshot};
use crate::api::state::Inner;
use crate::core::config::default_config;
use crate::gui::state::AppStore;
use crate::platform::system::HotkeyFailures;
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
            crate::core::config::Profile {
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
fn hotkey_rows_follow_profile_count_without_clobbering_edits(cx: &mut gpui_kit::TestAppContext) {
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
            tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
        let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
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
            tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
        let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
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
