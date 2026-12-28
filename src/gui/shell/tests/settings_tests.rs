// Explicit imports only (see `tests/mod.rs`).
use crate::api::commands::CommandPayload;
use crate::core::contracts::ui::View;
use crate::gui::services::AppServices;
use crate::gui::shell::RootView;
use crate::gui::state::{
    AppStore, ApplyResultsStore, CanvasStore, DialogService, DialogState, EditorStore,
};
use gpui_kit::test::{TestQueryExt, TestWindowExt};
use gpui_kit::AppContext;

/// Task 5.1 (#12/#39): at minimum window size (960×600) the Settings
/// Apply and Hotkeys Save actions sit in a fixed footer below the
/// scroll region — visible without scrolling.
#[gpui_kit::test]
fn settings_hotkeys_actions_in_fixed_footer_at_min_window(cx: &mut gpui_kit::TestAppContext) {
    use std::ops::Deref;

    let inner = crate::api::state::Inner::new(crate::core::config::default_config());
    let snap = inner.state_snapshot(
        crate::api::dto::RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        },
        &crate::platform::system::HotkeyFailures::default(),
        false,
    );
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let handle = cx.open_window(
        gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(600.0)),
        move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            editor_store.update(cx, |e, cx| {
                e.view = View::Settings;
                cx.notify();
            });
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
            let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        },
    );
    let mut window = gpui_kit::VisualTestContext::from_window(*handle.deref(), &*cx);
    window.run_until_parked();

    // Settings: footer below the scroll region, Apply inside it and
    // fully within the 600px-tall viewport.
    let scroll = window
        .debug_bounds("settings-scroll")
        .expect("settings scroll region must render");
    let footer = window
        .debug_bounds("settings-footer")
        .expect("settings footer must render");
    let apply = window
        .update(|window, _app| {
            window
                .find_all_by_label("Apply settings")
                .first()
                .map(|s| s.bounds())
        })
        .expect("Apply settings button must render");
    assert!(
        footer.origin.y >= scroll.origin.y + scroll.size.height - gpui_kit::px(1.0),
        "footer must sit below the scroll region: footer {footer:?} scroll {scroll:?}"
    );
    assert!(
        apply.origin.y + apply.size.height <= gpui_kit::px(600.0),
        "Apply must be fully visible at 960×600: {apply:?}"
    );

    // Hotkeys: same structure, Save in the fixed footer.
    window.update(|_, app| {
        let store = app.global::<AppServices>().editor_store.clone();
        store.update(app, |e, cx| {
            e.view = View::Hotkeys;
            cx.notify();
        });
    });
    window.run_until_parked();
    let hk_scroll = window
        .debug_bounds("hotkeys-scroll")
        .expect("hotkeys scroll region must render");
    let hk_footer = window
        .debug_bounds("hotkeys-footer")
        .expect("hotkeys footer must render");
    let save = window
        .update(|window, _app| {
            window
                .find_all_by_label("Save hotkeys")
                .first()
                .map(|s| s.bounds())
        })
        .expect("Save hotkeys button must render");
    assert!(
        hk_footer.origin.y >= hk_scroll.origin.y + hk_scroll.size.height - gpui_kit::px(1.0),
        "hotkeys footer must sit below the scroll region"
    );
    assert!(
        save.origin.y + save.size.height <= gpui_kit::px(600.0),
        "Save hotkeys must be fully visible at 960×600: {save:?}"
    );

    // F7: footer buttons align with the centred column's left edge.
    window.simulate_resize(gpui_kit::size(gpui_kit::px(1280.0), gpui_kit::px(800.0)));
    window.run_until_parked();
    let column = window
        .debug_bounds("hotkeys-column")
        .expect("hotkeys column must render");
    // First footer button (Reload) starts at the column's left edge.
    let reload_wide = window
        .update(|window, _app| {
            window
                .find_all_by_label("Reload")
                .first()
                .map(|s| s.bounds())
        })
        .expect("Reload button must render at 1280px");
    assert!(
        (f32::from(reload_wide.origin.x) - f32::from(column.origin.x)).abs() <= 8.0,
        "footer buttons align with column left edge: reload {:?} column {:?}",
        reload_wide,
        column
    );
}

/// Task F12 (replaces Task 5.2 centred-column test): at wide
/// window (1280px) the Settings view is the gpui-kit two-pane
/// layout — sidebar pages switch the detail pane, appearance
/// applies immediately, draft edits dirty the form and Apply
/// persists, and search filters pages.
#[gpui_kit::test]
fn settings_two_pane_pages_switch_search_and_draft_apply(cx: &mut gpui_kit::TestAppContext) {
    use std::ops::Deref;

    let inner = crate::api::state::Inner::new(crate::core::config::default_config());
    let snap = inner.state_snapshot(
        crate::api::dto::RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        },
        &crate::platform::system::HotkeyFailures::default(),
        false,
    );
    let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorded_in_pump = recorded.clone();
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let handle = cx.open_window(
        gpui_kit::size(gpui_kit::px(1280.0), gpui_kit::px(800.0)),
        move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    recorded_in_pump
                        .lock()
                        .unwrap()
                        .push(format!("{:?}", req.payload));
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            editor_store.update(cx, |e, cx| {
                e.view = View::Settings;
                cx.notify();
            });
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
            let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        },
    );
    let mut window = gpui_kit::VisualTestContext::from_window(*handle.deref(), &*cx);
    window.run_until_parked();

    let scroll = window
        .debug_bounds("settings-scroll")
        .expect("settings pane wrapper must render");
    assert!(scroll.size.width > gpui_kit::px(0.0));

    // Sidebar lists all six pages (Editor also matches the top
    // navigation tab, hence non-empty rather than unique).
    for label in [
        "Appearance",
        "Editor",
        "Snapping",
        "Startup & close",
        "Overlay",
        "Advanced",
    ] {
        let found = window.update(|window, _app| !window.find_all_by_label(label).is_empty());
        assert!(found, "sidebar page must be findable by label: {label}");
    }

    // Default page is Appearance: its segmented controls render,
    // Editor fields do not.
    assert!(
        window.debug_bounds("appearance-mode-system").is_some(),
        "Appearance page must be shown by default"
    );
    assert!(
        !window.update(|window, _app| window
            .elements()
            .iter()
            .any(|e| e.value() == Some("Grid columns"))),
        "Editor fields must not render on the Appearance page"
    );

    // Task F8: segmented appearance controls apply on click
    // (Tab accessible name = label), without dirtying the draft.
    let light = window.update(|window, _app| window.find_by_label("Light").bounds());
    window.simulate_click(
        gpui_kit::point(
            light.origin.x + light.size.width / 2.0,
            light.origin.y + light.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    let mode = window.update(|_, app| {
        app.global::<AppServices>()
            .editor_store
            .read(app)
            .appearance
            .mode
    });
    assert_eq!(
        mode,
        crate::gui::theme::AppearanceMode::Light,
        "Light tab must apply light mode"
    );

    // Helpers: page switching through the owned SettingsState,
    // dirty tracking, and direct draft-field edits.
    let select_page = |window: &mut gpui_kit::VisualTestContext, page_ix: usize| {
        window.update(|_, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("settings form registered");
            let state = form.read(app).settings_state().clone();
            state.update(app, |s, cx| {
                s.set_selected_index(
                    gpui_kit::component::setting::SelectIndex {
                        page_ix,
                        group_ix: None,
                    },
                    cx,
                )
            });
        });
        window.run_until_parked();
        // The page list rebuilds unmeasured on a switch; force
        // frames so its items are measured and painted.
        for _ in 0..3 {
            window.update(|window, cx| window.render_frame(cx));
            window.run_until_parked();
        }
    };
    let settings_dirty = |window: &mut gpui_kit::VisualTestContext| {
        window.update(|_, app| {
            let services = app.global::<AppServices>();
            let snap = services
                .app_store
                .read(app)
                .snapshot
                .clone()
                .expect("snapshot present");
            services
                .settings_form
                .as_ref()
                .expect("settings form registered")
                .read(app)
                .is_settings_dirty(app, &snap)
        })
    };
    assert!(!settings_dirty(&mut window), "form starts clean");

    // Editor page: fields render; a draft edit dirties and Apply
    // persists (recorded SettingsApply command).
    select_page(&mut window, 1);
    assert!(
        window.update(|window, _app| window
            .elements()
            .iter()
            .any(|e| e.value() == Some("Grid columns"))),
        "Editor page must show Grid columns"
    );
    window.update(|window, app| {
        let form = app
            .global::<AppServices>()
            .settings_form
            .clone()
            .expect("settings form registered");
        let input = form
            .read(app)
            .input_for_key("grid_cols")
            .expect("grid_cols input")
            .clone();
        input.update(app, |i, cx| i.set_value("13".to_string(), window, cx));
        window.click("form-apply", app);
    });
    window.run_until_parked();
    assert!(
        settings_dirty(&mut window),
        "edited grid_cols must dirty the form (snapshot unchanged in harness)"
    );
    assert!(
        recorded
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("SettingsApply")),
        "Apply must dispatch SettingsApply: {:?}",
        recorded.lock().unwrap()
    );
    // Revert to baseline: clean again.
    window.update(|window, app| {
        let form = app
            .global::<AppServices>()
            .settings_form
            .clone()
            .expect("settings form registered");
        let input = form
            .read(app)
            .input_for_key("grid_cols")
            .expect("grid_cols input")
            .clone();
        input.update(app, |i, cx| i.set_value("12".to_string(), window, cx));
    });
    window.run_until_parked();
    assert!(!settings_dirty(&mut window), "reverted edit must be clean");

    // Phase E: Editor page holds exactly the six canvas inputs; the
    // eight desktop-snapping toggles live on the Snapping page.
    let canvas_labels = [
        "Grid columns",
        "Grid rows",
        "Snap points (comma separated)",
        "Minimum zone %",
        "Boundary tolerance %",
        "Undo depth",
    ];
    let snapping_labels = [
        "Drag-snap trigger",
        "Right-click while dragging toggles snap",
        "Always snap while dragging (hold modifier to disable)",
        "Restore window size when unsnapping",
        "Snap newly opened windows into their zone",
        "Move newly opened windows to their last zone",
        "Show snap assist after snapping",
        "Make dragged window transparent",
    ];
    let has_label = |window: &mut gpui_kit::VisualTestContext, label: &str| {
        window.update(|window, _app| window.elements().iter().any(|e| e.value() == Some(label)))
    };
    for label in canvas_labels {
        assert!(
            has_label(&mut window, label),
            "Editor page must show canvas input: {label}"
        );
    }
    for label in snapping_labels {
        assert!(
            !has_label(&mut window, label),
            "Editor page must not show snapping toggle: {label}"
        );
    }

    // Snapping page (index 2): the eight toggles render, canvas
    // inputs do not.
    select_page(&mut window, 2);
    for label in snapping_labels {
        assert!(
            has_label(&mut window, label),
            "Snapping page must show toggle: {label}"
        );
    }
    for label in canvas_labels {
        assert!(
            !has_label(&mut window, label),
            "Snapping page must not show canvas input: {label}"
        );
    }

    // Phase E gating: the last-zone switch is disabled while its
    // master (auto-snap) is off, enabled when on, and its stored
    // value survives the master going off again. Driven through
    // real switch clicks (form fields are private to settings).
    let click_switch = |window: &mut gpui_kit::VisualTestContext, label: &str| {
        let bounds = window.update(|window, _app| window.find_by_label(label).bounds());
        window.simulate_click(
            gpui_kit::point(
                bounds.origin.x + bounds.size.width / 2.0,
                bounds.origin.y + bounds.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
    };
    let last_zone_disabled = |window: &mut gpui_kit::VisualTestContext| {
        window.update(|window, _app| window.find("form-last-known-zone-snap").disabled())
    };
    let pending_last_zone = |window: &mut gpui_kit::VisualTestContext| {
        window.update(|_, app| {
            let services = app.global::<AppServices>();
            let pending = services
                .settings_form
                .as_ref()
                .expect("settings form registered")
                .read(app)
                .pending_close_values(app)
                .expect("pending close values must collect")
                .expect("dirty form must yield pending values");
            pending.settings.as_ref().unwrap().0.last_known_zone_snap
        })
    };
    // Synced form, auto-snap off by default: last-zone disabled.
    assert_eq!(
        last_zone_disabled(&mut window),
        Some(true),
        "last-zone switch must be disabled while auto-snap is off"
    );
    // Master on: last-zone enables.
    click_switch(&mut window, "Snap newly opened windows into their zone");
    assert_ne!(
        last_zone_disabled(&mut window),
        Some(true),
        "last-zone switch must enable when auto-snap is on"
    );
    // Turn last-zone on, then master off: stored value preserved.
    click_switch(&mut window, "Move newly opened windows to their last zone");
    assert!(
        pending_last_zone(&mut window),
        "last-zone toggle must collect true while master is on"
    );
    click_switch(&mut window, "Snap newly opened windows into their zone");
    assert_eq!(
        last_zone_disabled(&mut window),
        Some(true),
        "last-zone switch must disable again when auto-snap goes off"
    );
    assert!(
        pending_last_zone(&mut window),
        "stored last-zone value must be preserved while master is off"
    );
    // Restore baseline (master on, last-zone off, master off) so the
    // form is clean for the sections below.
    click_switch(&mut window, "Snap newly opened windows into their zone");
    click_switch(&mut window, "Move newly opened windows to their last zone");
    click_switch(&mut window, "Snap newly opened windows into their zone");
    assert!(
        !settings_dirty(&mut window),
        "restored snapping toggles must be clean"
    );

    // Overlay page: zone tints flexes to the detail edge
    // (Task 5.4 intent, two-pane widths).
    select_page(&mut window, 4);
    let tints_width = window.update(|window, _app| {
        assert!(
            window
                .elements()
                .iter()
                .any(|e| e.value() == Some("Zone tints (hex, comma separated)")),
            "zone tints field must render on Overlay page"
        );
        window
            .elements()
            .iter()
            .filter(|e| e.value().is_some_and(|v| v.contains('#')))
            .map(|e| e.bounds().size.width)
            .max()
    });
    assert!(
        tints_width.is_some_and(|w| w >= gpui_kit::px(480.0)),
        "zone tints field must stretch to the detail edge: {tints_width:?}"
    );

    // Startup & close page: segmented close-action sets the
    // draft value (dirty) — Task F8 behaviour preserved.
    select_page(&mut window, 3);
    let exit_tab = window
        .debug_bounds("form-close-exit-tab")
        .expect("Exit row must render on Startup & close page");
    window.simulate_click(
        gpui_kit::point(
            exit_tab.origin.x + exit_tab.size.width / 2.0,
            exit_tab.origin.y + exit_tab.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    assert!(
        settings_dirty(&mut window),
        "Exit tab must dirty the settings form"
    );

    // Advanced page via a real sidebar click.
    select_page(&mut window, 0);
    let advanced = window
        .update(|window, _app| {
            window
                .find_all_by_label("Advanced")
                .first()
                .map(|s| s.bounds())
        })
        .expect("Advanced sidebar entry must render");
    window.simulate_click(
        gpui_kit::point(
            advanced.origin.x + advanced.size.width / 2.0,
            advanced.origin.y + advanced.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    assert!(
        window.update(|window, _app| window
            .elements()
            .iter()
            .any(|e| e.value() == Some("DWM snap retries"))),
        "sidebar click must switch to the Advanced page"
    );

    // Search filters pages: a matching query shows its page, a
    // non-matching query shows the component empty state.
    window.update(|window, app| {
        let form = app
            .global::<AppServices>()
            .settings_form
            .clone()
            .expect("settings form registered");
        let state = form.read(app).settings_state().clone();
        state.update(app, |s, cx| s.set_query("overlay", window, cx));
    });
    window.run_until_parked();
    assert!(
        window.update(|window, _app| window
            .elements()
            .iter()
            .any(|e| e.value() == Some("Zone tints (hex, comma separated)"))),
        "search 'overlay' must show the Overlay page"
    );
    // Fix 5: snapping items are found by the "snapping" keyword;
    // searching "editor" shows the Editor canvas inputs but no
    // longer surfaces the snapping toggles.
    window.update(|window, app| {
        let form = app
            .global::<AppServices>()
            .settings_form
            .clone()
            .expect("settings form registered");
        let state = form.read(app).settings_state().clone();
        state.update(app, |s, cx| s.set_query("snapping", window, cx));
    });
    window.run_until_parked();
    assert!(
        window.update(|window, _app| window
            .elements()
            .iter()
            .any(|e| e.value() == Some("Drag-snap trigger"))),
        "search 'snapping' must show the snapping items"
    );
    window.update(|window, app| {
        let form = app
            .global::<AppServices>()
            .settings_form
            .clone()
            .expect("settings form registered");
        let state = form.read(app).settings_state().clone();
        state.update(app, |s, cx| s.set_query("editor", window, cx));
    });
    window.run_until_parked();
    assert!(
        window.update(|window, _app| window
            .elements()
            .iter()
            .any(|e| e.value() == Some("Grid columns"))),
        "search 'editor' must show the Editor canvas inputs"
    );
    assert!(
        !window.update(|window, _app| window
            .elements()
            .iter()
            .any(|e| e.value() == Some("Drag-snap trigger"))),
        "search 'editor' must not show snapping items (Fix 5 keywords)"
    );
    window.update(|window, app| {
        let form = app
            .global::<AppServices>()
            .settings_form
            .clone()
            .expect("settings form registered");
        let state = form.read(app).settings_state().clone();
        state.update(app, |s, cx| s.set_query("zzzz-no-match", window, cx));
    });
    window.run_until_parked();
    assert!(
        window.debug_bounds("settings-no-results").is_some(),
        "non-matching search must show the empty state"
    );
}

/// Task 5.3 (#14): the "Start with Windows" switch carries an
/// accessible name (findable by label) even though its visible text
/// is a sibling row label.
#[gpui_kit::test]
fn autostart_switch_has_accessible_name(cx: &mut gpui_kit::TestAppContext) {
    let inner = crate::api::state::Inner::new(crate::core::config::default_config());
    let snap = inner.state_snapshot(
        crate::api::dto::RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        },
        &crate::platform::system::HotkeyFailures::default(),
        false,
    );
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let (_root, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        cx.spawn(async move |_this, _cx| {
            while let Some(req) = cmd_requests_rx.recv().await {
                let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
            }
        })
        .detach();
        let app_store = cx.new(|_| AppStore::new());
        app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
        let editor_store = cx.new(|_| EditorStore::new());
        editor_store.update(cx, |e, cx| {
            e.view = View::Settings;
            cx.notify();
        });
        let dialog_service = cx.new(|_| DialogService::new());
        let canvas_store = cx.new(|cx| CanvasStore::new(cx));
        let apply_results = cx.new(|_| ApplyResultsStore::default());
        let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
        let (to_ui_tx, _to_ui_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
        let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
        cx.set_global(AppServices {
            app_store: app_store.clone(),
            editor_store: editor_store.clone(),
            dialog_service: dialog_service.clone(),
            canvas_store: canvas_store.clone(),
            apply_results,
            resizable_state: resizable_state.clone(),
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
            settings_form: None,
            window_opening: false,
            open_generation: 0,
            open_task: None,
            open_waiters: Vec::new(),
        });
        let root_view = cx.new(|cx| {
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        gpui_kit::component::Root::new(root_view, window, cx)
    });
    window.run_until_parked();
    // Task F12: the switch lives on the Startup & close page.
    window.update(|_, app| {
        let form = app
            .global::<AppServices>()
            .settings_form
            .clone()
            .expect("settings form registered");
        let state = form.read(app).settings_state().clone();
        state.update(app, |s, cx| {
            s.set_selected_index(
                gpui_kit::component::setting::SelectIndex {
                    page_ix: 3,
                    group_ix: None,
                },
                cx,
            )
        });
    });
    window.run_until_parked();
    let found =
        window.update(|window, _app| !window.find_all_by_label("Start with Windows").is_empty());
    assert!(
        found,
        "autostart switch must be findable by accessible name"
    );
}

/// Task 5.5 (#40): Apply with an invalid field shows the inline
/// per-field error and moves focus to the first invalid field.
#[gpui_kit::test]
fn apply_shows_inline_error_and_focuses_first_invalid(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::Focusable;

    let inner = crate::api::state::Inner::new(crate::core::config::default_config());
    let snap = inner.state_snapshot(
        crate::api::dto::RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        },
        &crate::platform::system::HotkeyFailures::default(),
        false,
    );
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let (_root, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        cx.spawn(async move |_this, _cx| {
            while let Some(req) = cmd_requests_rx.recv().await {
                let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
            }
        })
        .detach();
        let app_store = cx.new(|_| AppStore::new());
        app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
        let editor_store = cx.new(|_| EditorStore::new());
        editor_store.update(cx, |e, cx| {
            e.view = View::Settings;
            cx.notify();
        });
        let dialog_service = cx.new(|_| DialogService::new());
        let canvas_store = cx.new(|cx| CanvasStore::new(cx));
        let apply_results = cx.new(|_| ApplyResultsStore::default());
        let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
        let (to_ui_tx, _to_ui_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
        let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
        cx.set_global(AppServices {
            app_store: app_store.clone(),
            editor_store: editor_store.clone(),
            dialog_service: dialog_service.clone(),
            canvas_store: canvas_store.clone(),
            apply_results,
            resizable_state: resizable_state.clone(),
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
            settings_form: None,
            window_opening: false,
            open_generation: 0,
            open_task: None,
            open_waiters: Vec::new(),
        });
        let root_view = cx.new(|cx| {
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        gpui_kit::component::Root::new(root_view, window, cx)
    });
    window.run_until_parked();

    // Task F12: Grid columns lives on the Editor page; show it so
    // the inline error renders there.
    window.update(|_, app| {
        let form = app
            .global::<AppServices>()
            .settings_form
            .clone()
            .expect("settings form registered");
        let state = form.read(app).settings_state().clone();
        state.update(app, |s, cx| {
            s.set_selected_index(
                gpui_kit::component::setting::SelectIndex {
                    page_ix: 1,
                    group_ix: None,
                },
                cx,
            )
        });
    });
    window.run_until_parked();

    // Type a non-integer into Grid columns, then Apply.
    window.update(|window, app| {
        let form = app
            .global::<AppServices>()
            .settings_form
            .clone()
            .expect("RootView registers the settings form");
        let input = form
            .read(app)
            .input_for_key("grid_cols")
            .expect("grid_cols input")
            .clone();
        input.update(app, |i, cx| i.set_value("1.5".to_string(), window, cx));
        window.click("form-apply", app);
    });
    window.run_until_parked();

    assert!(
        window.debug_bounds("field-error-grid_cols").is_some(),
        "inline error for grid_cols must render"
    );
    let focused_is_grid_cols = window.update(|window, app| {
        let form = app
            .global::<AppServices>()
            .settings_form
            .clone()
            .expect("settings form registered");
        let input = form
            .read(app)
            .input_for_key("grid_cols")
            .expect("grid_cols input")
            .clone();
        window.focused(app) == Some(input.read(app).focus_handle(app))
    });
    assert!(focused_is_grid_cols, "focus must move to the invalid field");
}

/// Task 5.5 (#40): Reload with a dirty form asks for confirmation
/// (destructive); Cancel keeps edits, Confirm reloads to baseline.
#[gpui_kit::test]
fn reload_dirty_form_confirms_before_discarding(cx: &mut gpui_kit::TestAppContext) {
    let inner = crate::api::state::Inner::new(crate::core::config::default_config());
    let snap = inner.state_snapshot(
        crate::api::dto::RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        },
        &crate::platform::system::HotkeyFailures::default(),
        false,
    );
    let snap_value = serde_json::to_value(&snap).expect("snapshot serializes");
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let (_root, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        let snap_reply = snap_value.clone();
        cx.spawn(async move |_this, _cx| {
            while let Some(req) = cmd_requests_rx.recv().await {
                let reply = if matches!(req.payload, CommandPayload::StateGet) {
                    Ok(snap_reply.clone())
                } else {
                    Ok(serde_json::json!({ "ok": true }))
                };
                let _ = req.reply.send(reply);
            }
        })
        .detach();
        let app_store = cx.new(|_| AppStore::new());
        app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
        let editor_store = cx.new(|_| EditorStore::new());
        editor_store.update(cx, |e, cx| {
            e.view = View::Settings;
            cx.notify();
        });
        let dialog_service = cx.new(|_| DialogService::new());
        let canvas_store = cx.new(|cx| CanvasStore::new(cx));
        let apply_results = cx.new(|_| ApplyResultsStore::default());
        let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
        let (to_ui_tx, _to_ui_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
        let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
        cx.set_global(AppServices {
            app_store: app_store.clone(),
            editor_store: editor_store.clone(),
            dialog_service: dialog_service.clone(),
            canvas_store: canvas_store.clone(),
            apply_results,
            resizable_state: resizable_state.clone(),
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
            settings_form: None,
            window_opening: false,
            open_generation: 0,
            open_task: None,
            open_waiters: Vec::new(),
        });
        let root_view = cx.new(|cx| {
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        gpui_kit::component::Root::new(root_view, window, cx)
    });
    window.run_until_parked();

    let gap_value = |window: &mut gpui_kit::VisualTestContext| {
        window.update(|_, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("settings form registered");
            let input = form
                .read(app)
                .input_for_key("grid_cols")
                .expect("grid_cols input")
                .clone();
            input.read(app).value().to_string()
        })
    };
    let confirm_open = |window: &mut gpui_kit::VisualTestContext| {
        window.update(|_, app| {
            matches!(
                app.global::<AppServices>().dialog_service.read(app).current,
                Some(DialogState::Confirm {
                    destructive: true,
                    ..
                })
            )
        })
    };

    // Dirty the grid_cols field (baseline 12), then Reload → confirm.
    window.update(|window, app| {
        let form = app
            .global::<AppServices>()
            .settings_form
            .clone()
            .expect("settings form registered");
        let input = form
            .read(app)
            .input_for_key("grid_cols")
            .expect("grid_cols input")
            .clone();
        input.update(app, |i, cx| i.set_value("15".to_string(), window, cx));
        window.click("form-reload", app);
    });
    window.run_until_parked();
    assert!(confirm_open(window), "dirty Reload must ask first");

    // Cancel: edits kept, dialog gone.
    window.update(|window, app| {
        window.click("confirm-cancel", app);
    });
    window.run_until_parked();
    assert!(!confirm_open(window));
    assert_eq!(gap_value(&mut *window), "15", "Cancel must keep edits");

    // Reload again + Confirm: form reseeds to the baseline.
    window.update(|window, app| {
        window.click("form-reload", app);
    });
    window.run_until_parked();
    assert!(confirm_open(window));
    window.update(|window, app| {
        window.click("confirm-ok", app);
    });
    window.run_until_parked();
    assert_eq!(
        gap_value(&mut *window),
        "12",
        "Confirm must reload to baseline"
    );
}

/// Task 5.5 (#40): pre-snapshot the settings form shows the loading
/// note (fields render disabled); it disappears after first sync.
#[gpui_kit::test]
fn settings_form_shows_loading_until_first_sync(cx: &mut gpui_kit::TestAppContext) {
    let inner = crate::api::state::Inner::new(crate::core::config::default_config());
    let snap = inner.state_snapshot(
        crate::api::dto::RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        },
        &crate::platform::system::HotkeyFailures::default(),
        false,
    );
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let (_root, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        cx.spawn(async move |_this, _cx| {
            while let Some(req) = cmd_requests_rx.recv().await {
                let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
            }
        })
        .detach();
        let app_store = cx.new(|_| AppStore::new()); // snapshot stays None
        let editor_store = cx.new(|_| EditorStore::new());
        editor_store.update(cx, |e, cx| {
            e.view = View::Settings;
            cx.notify();
        });
        let dialog_service = cx.new(|_| DialogService::new());
        let canvas_store = cx.new(|cx| CanvasStore::new(cx));
        let apply_results = cx.new(|_| ApplyResultsStore::default());
        let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
        let (to_ui_tx, _to_ui_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
        let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
        cx.set_global(AppServices {
            app_store: app_store.clone(),
            editor_store: editor_store.clone(),
            dialog_service: dialog_service.clone(),
            canvas_store: canvas_store.clone(),
            apply_results,
            resizable_state: resizable_state.clone(),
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
            settings_form: None,
            window_opening: false,
            open_generation: 0,
            open_task: None,
            open_waiters: Vec::new(),
        });
        let root_view = cx.new(|cx| {
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        gpui_kit::component::Root::new(root_view, window, cx)
    });
    window.run_until_parked();
    assert!(
        window.debug_bounds("settings-loading").is_some(),
        "loading note must show pre-snapshot"
    );
    // Task F12: the two-pane Settings component renders behind
    // the loading note (no separate heading any more).
    let _pane = window
        .debug_bounds("settings-scroll")
        .expect("settings pane renders pre-sync");

    // First snapshot lands: note gone, form synced.
    window.update(|_, app| {
        let store = app.global::<AppServices>().app_store.clone();
        store.update(app, |s, cx| {
            s.snapshot = Some(snap);
            cx.notify();
        });
    });
    window.run_until_parked();
    assert!(
        window.debug_bounds("settings-loading").is_none(),
        "loading note must disappear after first sync"
    );
}

/// Task 7.3: Ctrl+S applies pending Settings form edits (the same
/// values the close flow applies) before Save, instead of saving
/// the worker draft only.
#[gpui_kit::test]
fn ctrl_s_applies_pending_form_edits_before_save(cx: &mut gpui_kit::TestAppContext) {
    let inner = crate::api::state::Inner::new(crate::core::config::default_config());
    let snap = inner.state_snapshot(
        crate::api::dto::RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        },
        &crate::platform::system::HotkeyFailures::default(),
        false,
    );
    let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let recorded_in_responder = recorded.clone();
    let (_root, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        cx.spawn(async move |_this, _cx| {
            while let Some(req) = cmd_requests_rx.recv().await {
                recorded_in_responder
                    .lock()
                    .unwrap()
                    .push(format!("{:?}", req.payload));
                let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
            }
        })
        .detach();
        let app_store = cx.new(|_| AppStore::new());
        let editor_store = cx.new(|_| EditorStore::new());
        editor_store.update(cx, |e, cx| {
            e.view = View::Settings;
            cx.notify();
        });
        let dialog_service = cx.new(|_| DialogService::new());
        let canvas_store = cx.new(|cx| CanvasStore::new(cx));
        let apply_results = cx.new(|_| ApplyResultsStore::default());
        let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
        let (to_ui_tx, _to_ui_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
        let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
        cx.set_global(AppServices {
            app_store: app_store.clone(),
            editor_store: editor_store.clone(),
            dialog_service: dialog_service.clone(),
            canvas_store: canvas_store.clone(),
            apply_results,
            resizable_state: resizable_state.clone(),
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
            settings_form: None,
            window_opening: false,
            open_generation: 0,
            open_task: None,
            open_waiters: Vec::new(),
        });
        let root_view = cx.new(|cx| {
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        gpui_kit::component::Root::new(root_view, window, cx)
    });
    // Snapshot lands: form syncs (and registers in AppServices).
    window.update(|_, app| {
        let store = app.global::<AppServices>().app_store.clone();
        store.update(app, |s, cx| {
            s.snapshot = Some(snap);
            cx.notify();
        });
    });
    window.run_until_parked();
    // Dirty the grid_cols field (baseline 12 -> 9): pending settings exist.
    window.update(|window, app| {
        let form = app
            .global::<AppServices>()
            .settings_form
            .clone()
            .expect("settings form registered after sync");
        let input = form.read(app).input_for_key("grid_cols").unwrap().clone();
        input.update(app, |state, cx| state.set_value("9", window, cx));
    });
    window.run_until_parked();
    // Clear anything the sync itself dispatched, then Ctrl+S.
    recorded.lock().unwrap().clear();
    window.simulate_keystrokes("ctrl-s");
    window.run_until_parked();
    window.run_until_parked();
    let payloads = recorded.lock().unwrap().clone();
    let settings_at = payloads
        .iter()
        .position(|p| p.contains("SettingsApply"))
        .expect("Ctrl+S must dispatch SettingsApply for pending edits");
    let save_at = payloads
        .iter()
        .position(|p| p.contains("Save"))
        .expect("Ctrl+S must dispatch Save after the apply");
    assert!(
        settings_at < save_at,
        "SettingsApply must precede Save, got: {payloads:?}"
    );
}

/// Task 5.8 (#51), updated for Task F12: the settings scroll
/// region is now internal to the gpui-kit Settings component
/// (its page list owns the scroll state), so the shell handle
/// assertion is replaced by rendering assertions: the pane
/// wrapper and the default page's fields render.
#[gpui_kit::test]
fn settings_pane_wrapper_and_default_page_render(cx: &mut gpui_kit::TestAppContext) {
    let inner = crate::api::state::Inner::new(crate::core::config::default_config());
    let snap = inner.state_snapshot(
        crate::api::dto::RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        },
        &crate::platform::system::HotkeyFailures::default(),
        false,
    );
    let captured: std::sync::Arc<std::sync::Mutex<Option<gpui_kit::Entity<RootView>>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let captured_in = captured.clone();
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let (_root, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        cx.spawn(async move |_this, _cx| {
            while let Some(req) = cmd_requests_rx.recv().await {
                let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
            }
        })
        .detach();
        let app_store = cx.new(|_| AppStore::new());
        app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
        let editor_store = cx.new(|_| EditorStore::new());
        editor_store.update(cx, |e, cx| {
            e.view = View::Settings;
            cx.notify();
        });
        let dialog_service = cx.new(|_| DialogService::new());
        let canvas_store = cx.new(|cx| CanvasStore::new(cx));
        let apply_results = cx.new(|_| ApplyResultsStore::default());
        let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
        let (to_ui_tx, _to_ui_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
        let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
        cx.set_global(AppServices {
            app_store: app_store.clone(),
            editor_store: editor_store.clone(),
            dialog_service: dialog_service.clone(),
            canvas_store: canvas_store.clone(),
            apply_results,
            resizable_state: resizable_state.clone(),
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
            settings_form: None,
            window_opening: false,
            open_generation: 0,
            open_task: None,
            open_waiters: Vec::new(),
        });
        let root_view = cx.new(|cx| {
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        *captured_in.lock().unwrap() = Some(root_view.clone());
        gpui_kit::component::Root::new(root_view, window, cx)
    });
    window.run_until_parked();

    // The Settings component owns its detail scroll internally
    // (page list state keyed inside the component), so presence
    // is proven by the pane wrapper rendering with the default
    // Appearance page's controls inside it.
    let _root_view = captured
        .lock()
        .unwrap()
        .clone()
        .expect("root view captured");
    let scroll = window
        .debug_bounds("settings-scroll")
        .expect("settings pane wrapper must render");
    assert!(
        scroll.size.height > gpui_kit::px(0.0),
        "settings pane must have height: {scroll:?}"
    );
    assert!(
        window.debug_bounds("appearance-mode-system").is_some(),
        "default Appearance page must render inside the pane"
    );
}
