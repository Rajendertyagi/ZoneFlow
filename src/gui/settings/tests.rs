use super::SettingsForm;
use crate::api::dto::{RectDto, StateSnapshot};
use crate::api::state::Inner;
use crate::core::config::default_config;
use crate::gui::state::AppStore;
use crate::platform::system::HotkeyFailures;
use gpui_kit::AppContext;

/// A snapshot whose draft target and registry truth disagree on request.
pub(crate) fn snapshot(draft_auto_start: bool, registered: bool) -> StateSnapshot {
    let mut inner = Inner::new(default_config());
    inner.draft.auto_start = draft_auto_start;
    inner.state_snapshot(
        RectDto {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        },
        &HotkeyFailures::default(),
        registered,
    )
}

/// Task 1.2-A: `sync` seeds the "Start with Windows" switch from the
/// registry truth (`auto_start_registered`), not the draft target, and
/// a later snapshot with the same signature does not clobber a pending
/// user toggle.
#[gpui_kit::test]
fn sync_seeds_autostart_switch_from_registered_truth(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    // Draft says ON, registry says OFF: the switch must show OFF.
    let diverged = snapshot(true, false);
    // Registry flipped externally: registered ON, draft ON.
    let registered_on = snapshot(true, true);
    window.update(|window, app| {
        gpui_kit::init(app);
        let store = app.new(|_| AppStore::new());
        let form = app.new(|cx| SettingsForm::new(window, cx, store));
        let auto_start = |form: &gpui_kit::Entity<SettingsForm>, app: &mut gpui_kit::App| {
            form.read(app).auto_start
        };

        form.update(app, |f, cx| f.sync(Some(&diverged), window, cx));
        assert!(
            !auto_start(&form, app),
            "switch must seed from registry truth (false), not draft (true)"
        );

        // User toggles ON (what the switch on_click writes); a repeat
        // sync of the unchanged snapshot must not fight the edit.
        form.update(app, |f, _cx| f.auto_start = true);
        form.update(app, |f, cx| f.sync(Some(&diverged), window, cx));
        assert!(
            auto_start(&form, app),
            "an unchanged snapshot must not clobber a pending user toggle"
        );

        // External registry change: signature differs via the registered
        // flag, so the switch reseeds to the new truth.
        form.update(app, |f, cx| f.sync(Some(&registered_on), window, cx));
        assert!(
            auto_start(&form, app),
            "switch must follow the registered truth after it flips"
        );
    });
}

/// Task 1.5-A/B: dirty computation tracks live field edits against the
/// synced snapshot (and only those), and `pending_close_values`
/// captures exactly the dirty parts for the close flow.
#[gpui_kit::test]
fn dirty_tracking_and_pending_close_values(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    let snap = snapshot(false, false);
    window.update(|window, app| {
        gpui_kit::init(app);
        let store = app.new(|_| AppStore::new());
        store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
        let form = app.new(|cx| SettingsForm::new(window, cx, store));
        form.update(app, |f, cx| f.sync(Some(&snap), window, cx));
        let gap_input = form.read(app).fields.grid_cols.clone();

        // Freshly seeded: clean everywhere, nothing pending for close.
        assert!(
            !form.read(app).is_settings_dirty(app, &snap),
            "seeded form must be clean"
        );
        assert!(
            !form.read(app).are_hotkeys_dirty(app, &snap),
            "seeded hotkeys must be clean"
        );
        assert!(
            matches!(form.read(app).pending_close_values(app), Ok(None)),
            "clean form must yield no pending close values"
        );

        // Edit the grid-cols field: settings dirty, close captures it.
        gap_input.update(app, |i, cx| i.set_value("15", window, cx));
        assert!(
            form.read(app).is_settings_dirty(app, &snap),
            "edited grid_cols must be dirty"
        );
        let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
        assert_eq!(pending.settings.as_ref().unwrap().0.grid_cols, 15);
        assert!(pending.hotkeys.is_none());

        // Revert the text to the baseline: clean again (an unchanged
        // snapshot alone does not fake dirty).
        gap_input.update(app, |i, cx| i.set_value("12", window, cx));
        assert!(
            !form.read(app).is_settings_dirty(app, &snap),
            "reverted grid_cols text must be clean again"
        );

        // Autostart switch toggle is a settings edit too.
        form.update(app, |f, _cx| f.auto_start = true);
        assert!(form.read(app).is_settings_dirty(app, &snap));
        let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
        assert!(pending.settings.as_ref().unwrap().1.auto_start);
        form.update(app, |f, _cx| f.auto_start = false);
        assert!(!form.read(app).is_settings_dirty(app, &snap));

        // Hotkey row edit: hotkeys dirty, settings stay clean.
        let first_row = form.read(app).hotkey_rows[0].1.clone();
        first_row.update(app, |i, cx| i.set_value("Ctrl+Alt+F9", window, cx));
        assert!(form.read(app).are_hotkeys_dirty(app, &snap));
        assert!(!form.read(app).is_settings_dirty(app, &snap));
        let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
        assert!(pending.settings.is_none());
        let hotkeys = pending.hotkeys.as_ref().unwrap();
        assert!(
            hotkeys.values().any(|b| b == "Ctrl+Alt+F9"),
            "pending hotkeys must carry the edited binding: {hotkeys:?}"
        );

        // A snapshot that now matches an edited value clears that part
        // via the normal reseed (grid_cols 12 -> 15 in the snapshot).
        gap_input.update(app, |i, cx| i.set_value("15", window, cx));
        let mut applied = snapshot(false, false);
        applied.settings.grid_cols = 15;
        form.update(app, |f, cx| f.sync(Some(&applied), window, cx));
        assert!(
            !form.read(app).is_settings_dirty(app, &applied),
            "after reseed to the applied snapshot the form is clean"
        );
        assert!(
            form.read(app).are_hotkeys_dirty(app, &applied),
            "hotkey edits survive a settings-only reseed"
        );

        // Invalid field text: counts as dirty, and the close-path
        // collection surfaces the same validation error Apply would.
        gap_input.update(app, |i, cx| i.set_value("abc", window, cx));
        assert!(form.read(app).is_settings_dirty(app, &applied));
        match form.read(app).pending_close_values(app) {
            Err(message) => assert!(
                message.contains("whole number"),
                "unexpected validation message: {message}"
            ),
            other => panic!("expected validation Err, got {other:?}"),
        }
    });
}

/// Task 5.5 (#40): collect_settings reports per-field errors —
/// non-integer text in an int field and strict rgba ranges — while a
/// valid rgba tint passes. (Phase A: the Settings gap field is gone;
/// per-zone gap lives in the Inspector.)
#[gpui_kit::test]
fn collect_settings_reports_per_field_errors(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    let snap = snapshot(false, false);
    window.update(|window, app| {
        gpui_kit::init(app);
        let store = app.new(|_| AppStore::new());
        store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
        let form = app.new(|cx| SettingsForm::new(window, cx, store));
        form.update(app, |f, cx| f.sync(Some(&snap), window, cx));

        let set = |input: &gpui_kit::Entity<gpui_kit::component::input::InputState>,
                   text: &str,
                   window: &mut gpui_kit::Window,
                   app: &mut gpui_kit::App| {
            input.update(app, |i, cx| i.set_value(text.to_string(), window, cx));
        };
        let collect = |form: &gpui_kit::Entity<SettingsForm>,
                       app: &gpui_kit::App|
         -> Result<
            (crate::api::dto::SettingsDto, crate::api::dto::AppOptionsDto),
            super::FieldErrors,
        > { form.read(app).collect_settings(app, &snap) };

        // "1.5" in an integer field: per-field error naming grid_cols.
        let grid_cols = form.read(app).fields.grid_cols.clone();
        set(&grid_cols, "1.5", window, app);
        let errors = collect(&form, app).expect_err("1.5 grid cols must fail");
        assert!(
            errors.contains_key("grid_cols"),
            "expected grid_cols error, got {errors:?}"
        );
        set(&grid_cols, "12", window, app);

        // Phase A: no Settings gap field exists any more.
        assert!(
            form.read(app).input_for_key("gap").is_none(),
            "Settings must not expose a gap field"
        );

        // Strict rgba ranges: 999/2 rejected, 255/0.5 accepted.
        let tints = form.read(app).fields.zone_tints.clone();
        set(&tints, "rgba(999,0,0,2)", window, app);
        let errors = collect(&form, app).expect_err("rgba out of range must fail");
        assert!(
            errors.contains_key("zone_tints"),
            "expected zone_tints error, got {errors:?}"
        );
        set(&tints, "rgba(255,0,0,0.5)", window, app);
        let (settings, _options) = collect(&form, app).expect("valid rgba must pass");
        assert_eq!(settings.zone_tints, vec!["rgba(255,0,0,0.5)".to_string()]);
    });
}

/// F1: Editor drag-snap controls (segmented modifier + switches) seed
/// from the snapshot, dirty the form, and collect into SettingsDto.
#[gpui_kit::test]
fn drag_snap_controls_dirty_and_collect(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    let snap = snapshot(false, false);
    window.update(|window, app| {
        gpui_kit::init(app);
        let store = app.new(|_| AppStore::new());
        store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
        let form = app.new(|cx| SettingsForm::new(window, cx, store));
        form.update(app, |f, cx| f.sync(Some(&snap), window, cx));

        // Seeded defaults: Ctrl / off / off, clean.
        assert_eq!(
            form.read(app).drag_snap_modifier,
            crate::core::config::DragSnapModifier::Ctrl
        );
        assert!(!form.read(app).drag_snap_right_click);
        assert!(!form.read(app).drag_snap_always);
        assert!(!form.read(app).is_settings_dirty(app, &snap));

        // Segmented + switches (what the Editor page controls write).
        form.update(app, |f, cx| {
            f.drag_snap_modifier = crate::core::config::DragSnapModifier::Shift;
            f.drag_snap_right_click = true;
            f.drag_snap_always = true;
            cx.notify();
        });
        assert!(
            form.read(app).is_settings_dirty(app, &snap),
            "drag-snap edits must dirty the form"
        );
        let (settings, _options) = form
            .read(app)
            .collect_settings(app, &snap)
            .expect("drag-snap values must collect");
        assert_eq!(settings.drag_snap_modifier, "shift");
        assert!(settings.drag_snap_right_click);
        assert!(settings.drag_snap_always);
        let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
        let pending_settings = pending.settings.as_ref().unwrap().0.clone();
        assert_eq!(pending_settings.drag_snap_modifier, "shift");
        assert!(pending_settings.drag_snap_right_click);
        assert!(pending_settings.drag_snap_always);

        // Reverting to the baseline cleans the form again.
        form.update(app, |f, cx| {
            f.drag_snap_modifier = crate::core::config::DragSnapModifier::Ctrl;
            f.drag_snap_right_click = false;
            f.drag_snap_always = false;
            cx.notify();
        });
        assert!(!form.read(app).is_settings_dirty(app, &snap));

        // A snapshot carrying non-defaults reseeds the controls.
        let mut applied = snapshot(false, false);
        applied.settings.drag_snap_modifier = "alt".into();
        applied.settings.drag_snap_right_click = true;
        applied.settings.drag_snap_always = true;
        form.update(app, |f, cx| f.sync(Some(&applied), window, cx));
        assert_eq!(
            form.read(app).drag_snap_modifier,
            crate::core::config::DragSnapModifier::Alt
        );
        assert!(form.read(app).drag_snap_right_click);
        assert!(form.read(app).drag_snap_always);
        assert!(!form.read(app).is_settings_dirty(app, &applied));
    });
}

/// F2: Startup & close "Apply active profile at startup" switch seeds
/// from the snapshot, dirties the form, and collects into SettingsDto.
#[gpui_kit::test]
fn startup_auto_launch_switch_dirty_and_collect(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    let snap = snapshot(false, false);
    window.update(|window, app| {
        gpui_kit::init(app);
        let store = app.new(|_| AppStore::new());
        store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
        let form = app.new(|cx| SettingsForm::new(window, cx, store));
        form.update(app, |f, cx| f.sync(Some(&snap), window, cx));
        assert!(!form.read(app).auto_launch_on_startup);
        assert!(!form.read(app).is_settings_dirty(app, &snap));

        form.update(app, |f, cx| {
            f.auto_launch_on_startup = true;
            cx.notify();
        });
        assert!(
            form.read(app).is_settings_dirty(app, &snap),
            "startup auto-apply toggle must dirty the form"
        );
        let (settings, _options) = form
            .read(app)
            .collect_settings(app, &snap)
            .expect("startup toggle must collect");
        assert!(settings.auto_launch_on_startup);
        let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
        assert!(pending.settings.as_ref().unwrap().0.auto_launch_on_startup);

        form.update(app, |f, cx| {
            f.auto_launch_on_startup = false;
            cx.notify();
        });
        assert!(!form.read(app).is_settings_dirty(app, &snap));

        // Snapshot with the opt-in on reseeds the switch.
        let mut applied = snapshot(false, false);
        applied.settings.auto_launch_on_startup = true;
        form.update(app, |f, cx| f.sync(Some(&applied), window, cx));
        assert!(form.read(app).auto_launch_on_startup);
        assert!(!form.read(app).is_settings_dirty(app, &applied));
    });
}

/// F4: Editor "Restore window size when unsnapping" switch seeds from
/// the snapshot (default on), dirties the form, and collects into
/// SettingsDto.
#[gpui_kit::test]
fn restore_unsnap_switch_dirty_and_collect(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    let snap = snapshot(false, false);
    window.update(|window, app| {
        gpui_kit::init(app);
        let store = app.new(|_| AppStore::new());
        store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
        let form = app.new(|cx| SettingsForm::new(window, cx, store));
        form.update(app, |f, cx| f.sync(Some(&snap), window, cx));
        // Default on, clean.
        assert!(form.read(app).restore_unsnap_size);
        assert!(!form.read(app).is_settings_dirty(app, &snap));

        form.update(app, |f, cx| {
            f.restore_unsnap_size = false;
            cx.notify();
        });
        assert!(
            form.read(app).is_settings_dirty(app, &snap),
            "restore-unsnap toggle must dirty the form"
        );
        let (settings, _options) = form
            .read(app)
            .collect_settings(app, &snap)
            .expect("restore-unsnap value must collect");
        assert!(!settings.restore_unsnap_size);
        let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
        assert!(!pending.settings.as_ref().unwrap().0.restore_unsnap_size);

        form.update(app, |f, cx| {
            f.restore_unsnap_size = true;
            cx.notify();
        });
        assert!(!form.read(app).is_settings_dirty(app, &snap));

        // Snapshot with the opt-out on reseeds the switch.
        let mut applied = snapshot(false, false);
        applied.settings.restore_unsnap_size = false;
        form.update(app, |f, cx| f.sync(Some(&applied), window, cx));
        assert!(!form.read(app).restore_unsnap_size);
        assert!(!form.read(app).is_settings_dirty(app, &applied));
    });
}

/// F7: Editor "Snap newly opened windows into their zone" switch seeds
/// from the snapshot (default off), dirties the form, and collects
/// into SettingsDto.
#[gpui_kit::test]
fn auto_snap_switch_dirty_and_collect(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    let snap = snapshot(false, false);
    window.update(|window, app| {
        gpui_kit::init(app);
        let store = app.new(|_| AppStore::new());
        store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
        let form = app.new(|cx| SettingsForm::new(window, cx, store));
        form.update(app, |f, cx| f.sync(Some(&snap), window, cx));
        // Default off, clean.
        assert!(!form.read(app).auto_snap_new_windows);
        assert!(!form.read(app).is_settings_dirty(app, &snap));

        form.update(app, |f, cx| {
            f.auto_snap_new_windows = true;
            cx.notify();
        });
        assert!(
            form.read(app).is_settings_dirty(app, &snap),
            "auto-snap toggle must dirty the form"
        );
        let (settings, _options) = form
            .read(app)
            .collect_settings(app, &snap)
            .expect("auto-snap value must collect");
        assert!(settings.auto_snap_new_windows);
        let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
        assert!(pending.settings.as_ref().unwrap().0.auto_snap_new_windows);

        form.update(app, |f, cx| {
            f.auto_snap_new_windows = false;
            cx.notify();
        });
        assert!(!form.read(app).is_settings_dirty(app, &snap));

        // Snapshot with the opt-in on reseeds the switch.
        let mut applied = snapshot(false, false);
        applied.settings.auto_snap_new_windows = true;
        form.update(app, |f, cx| f.sync(Some(&applied), window, cx));
        assert!(form.read(app).auto_snap_new_windows);
        assert!(!form.read(app).is_settings_dirty(app, &applied));
    });
}

/// Feature B: Editor "Make dragged window transparent" switch seeds
/// from the snapshot (default off), dirties the form, and collects
/// into SettingsDto.
#[gpui_kit::test]
fn drag_transparent_switch_dirty_and_collect(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    let snap = snapshot(false, false);
    window.update(|window, app| {
        gpui_kit::init(app);
        let store = app.new(|_| AppStore::new());
        store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
        let form = app.new(|cx| SettingsForm::new(window, cx, store));
        form.update(app, |f, cx| f.sync(Some(&snap), window, cx));
        // Default off, clean.
        assert!(!form.read(app).drag_transparent_window);
        assert!(!form.read(app).is_settings_dirty(app, &snap));

        form.update(app, |f, cx| {
            f.drag_transparent_window = true;
            cx.notify();
        });
        assert!(
            form.read(app).is_settings_dirty(app, &snap),
            "drag-transparency toggle must dirty the form"
        );
        let (settings, _options) = form
            .read(app)
            .collect_settings(app, &snap)
            .expect("drag-transparency value must collect");
        assert!(settings.drag_transparent_window);
        let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
        assert!(pending.settings.as_ref().unwrap().0.drag_transparent_window);

        form.update(app, |f, cx| {
            f.drag_transparent_window = false;
            cx.notify();
        });
        assert!(!form.read(app).is_settings_dirty(app, &snap));

        // Snapshot with the opt-in on reseeds the switch.
        let mut applied = snapshot(false, false);
        applied.settings.drag_transparent_window = true;
        form.update(app, |f, cx| f.sync(Some(&applied), window, cx));
        assert!(form.read(app).drag_transparent_window);
        assert!(!form.read(app).is_settings_dirty(app, &applied));
    });
}

/// Last-known-zone: Editor "Move newly opened windows to their last
/// zone" switch seeds from the snapshot (default off), dirties the
/// form, and collects into SettingsDto.
#[gpui_kit::test]
fn last_known_zone_switch_dirty_and_collect(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    let snap = snapshot(false, false);
    window.update(|window, app| {
        gpui_kit::init(app);
        let store = app.new(|_| AppStore::new());
        store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
        let form = app.new(|cx| SettingsForm::new(window, cx, store));
        form.update(app, |f, cx| f.sync(Some(&snap), window, cx));
        // Default off, clean.
        assert!(!form.read(app).last_known_zone_snap);
        assert!(!form.read(app).is_settings_dirty(app, &snap));

        form.update(app, |f, cx| {
            f.last_known_zone_snap = true;
            cx.notify();
        });
        assert!(
            form.read(app).is_settings_dirty(app, &snap),
            "last-known-zone toggle must dirty the form"
        );
        let (settings, _options) = form
            .read(app)
            .collect_settings(app, &snap)
            .expect("last-known-zone value must collect");
        assert!(settings.last_known_zone_snap);
        let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
        assert!(pending.settings.as_ref().unwrap().0.last_known_zone_snap);

        form.update(app, |f, cx| {
            f.last_known_zone_snap = false;
            cx.notify();
        });
        assert!(!form.read(app).is_settings_dirty(app, &snap));

        // Snapshot with the opt-in on reseeds the switch.
        let mut applied = snapshot(false, false);
        applied.settings.last_known_zone_snap = true;
        form.update(app, |f, cx| f.sync(Some(&applied), window, cx));
        assert!(form.read(app).last_known_zone_snap);
        assert!(!form.read(app).is_settings_dirty(app, &applied));
    });
}

/// Snap assist: Editor "Show snap assist after snapping" switch
/// seeds from the snapshot (default on), dirties the form, and
/// collects into SettingsDto.
#[gpui_kit::test]
fn snap_assist_switch_dirty_and_collect(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    let snap = snapshot(false, false);
    window.update(|window, app| {
        gpui_kit::init(app);
        let store = app.new(|_| AppStore::new());
        store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
        let form = app.new(|cx| SettingsForm::new(window, cx, store));
        form.update(app, |f, cx| f.sync(Some(&snap), window, cx));
        // Default on, clean.
        assert!(form.read(app).snap_assist);
        assert!(!form.read(app).is_settings_dirty(app, &snap));

        form.update(app, |f, cx| {
            f.snap_assist = false;
            cx.notify();
        });
        assert!(
            form.read(app).is_settings_dirty(app, &snap),
            "snap-assist toggle must dirty the form"
        );
        let (settings, _options) = form
            .read(app)
            .collect_settings(app, &snap)
            .expect("snap-assist value must collect");
        assert!(!settings.snap_assist);
        let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
        assert!(!pending.settings.as_ref().unwrap().0.snap_assist);

        form.update(app, |f, cx| {
            f.snap_assist = true;
            cx.notify();
        });
        assert!(!form.read(app).is_settings_dirty(app, &snap));

        // Snapshot with the opt-out on reseeds the switch.
        let mut applied = snapshot(false, false);
        applied.settings.snap_assist = false;
        form.update(app, |f, cx| f.sync(Some(&applied), window, cx));
        assert!(!form.read(app).snap_assist);
        assert!(!form.read(app).is_settings_dirty(app, &applied));
    });
}

/// Phase E: the last-known-zone draft value is preserved (not
/// cleared) while its master switch (auto-snap) is off, and still
/// collects into SettingsDto. The switch itself is gated disabled
/// in pages.rs; this pins the stored-value half of the contract.
#[gpui_kit::test]
fn last_known_zone_value_preserved_when_auto_snap_off(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    let snap = snapshot(false, false);
    window.update(|window, app| {
        gpui_kit::init(app);
        let store = app.new(|_| AppStore::new());
        store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
        let form = app.new(|cx| SettingsForm::new(window, cx, store));
        form.update(app, |f, cx| f.sync(Some(&snap), window, cx));

        // Master on + last-zone on, then master off.
        form.update(app, |f, cx| {
            f.auto_snap_new_windows = true;
            f.last_known_zone_snap = true;
            cx.notify();
        });
        form.update(app, |f, cx| {
            f.auto_snap_new_windows = false;
            cx.notify();
        });
        assert!(
            form.read(app).last_known_zone_snap,
            "stored last-zone value must survive the master switch going off"
        );
        let (settings, _options) = form
            .read(app)
            .collect_settings(app, &snap)
            .expect("last-zone value must collect with master off");
        assert!(settings.last_known_zone_snap);
        assert!(!settings.auto_snap_new_windows);
        let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
        assert!(pending.settings.as_ref().unwrap().0.last_known_zone_snap);
    });
}
