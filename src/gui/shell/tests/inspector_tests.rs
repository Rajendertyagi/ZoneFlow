// Explicit imports only (see `tests/mod.rs`).
use crate::core::contracts::ui::View;
use crate::gui::services::AppServices;
use crate::gui::shell::RootView;
use crate::gui::state::{AppStore, ApplyResultsStore, CanvasStore, DialogService, EditorStore};
use gpui_kit::test::{TestQueryExt, TestWindowExt};
use gpui_kit::AppContext;

fn insp_seeded_zone(label: &str) -> crate::api::dto::ZoneDto {
    crate::api::dto::ZoneDto {
        id: 1,
        label: label.to_string(),
        key_delay: 100,
        ..Default::default()
    }
}

fn insp_snapshot_with(zone: &crate::api::dto::ZoneDto) -> crate::api::dto::StateSnapshot {
    let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
    inner.draft.active_mut().zones = vec![zone.clone().into()];
    inner.state_snapshot(
        crate::api::dto::RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        },
        &crate::platform::system::HotkeyFailures::default(),
        false,
    )
}

fn insp_reseed_scenario(window: &mut gpui_kit::Window, app: &mut gpui_kit::App) {
    use gpui_kit::Focusable;

    use crate::gui::inspector::Field;

    let app_store = app.new(|_| AppStore::new());
    let editor_store = app.new(|_| EditorStore::new());
    let inspector = app.new(|cx| {
        crate::gui::inspector::InspectorState::new(
            window,
            cx,
            app_store.clone(),
            editor_store.clone(),
        )
    });
    let label_input = inspector
        .read(app)
        .input(Field::Label)
        .expect("label input")
        .clone();
    let title_input = inspector
        .read(app)
        .input(Field::TitleMatch)
        .expect("title input")
        .clone();

    let mut zone = insp_seeded_zone("Alpha");
    inspector.update(app, |i, cx| i.sync_from_selection(Some(&zone), window, cx));
    assert_eq!(label_input.read(app).value().to_string(), "Alpha");

    // External change (undo/nudge/tray): same zone, new values.
    zone.label = "Beta".into();
    zone.title_match = "T2".into();
    inspector.update(app, |i, cx| i.sync_from_selection(Some(&zone), window, cx));
    assert_eq!(label_input.read(app).value().to_string(), "Beta");
    assert_eq!(title_input.read(app).value().to_string(), "T2");

    // Focus the label and type; another external change must
    // reseed the non-focused title field but preserve typing.
    let handle = label_input.read(app).focus_handle(app);
    window.focus(&handle, app);
    label_input.update(app, |input, cx| {
        input.set_value("Typed".to_string(), window, cx);
    });
    zone.label = "Gamma".into();
    zone.title_match = "T3".into();
    inspector.update(app, |i, cx| i.sync_from_selection(Some(&zone), window, cx));
    assert_eq!(
        label_input.read(app).value().to_string(),
        "Typed",
        "focused field must not be clobbered"
    );
    assert_eq!(title_input.read(app).value().to_string(), "T3");

    // After blur, the next sync reseeds the diverged field.
    window.blur(app);
    inspector.update(app, |i, cx| i.sync_from_selection(Some(&zone), window, cx));
    assert_eq!(label_input.read(app).value().to_string(), "Gamma");
}

/// Task 4.7 (#36): snapshot changes reseed the fields (undo/nudge/
/// external edits), but the focused field's in-progress typing is
/// never clobbered; after blur the next sync reseeds it.
#[gpui_kit::test]
fn inspector_reseeds_on_snapshot_change_and_protects_focused(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    window.update(|window, app| {
        gpui_kit::init(app);
        insp_reseed_scenario(window, app);
    });
}

fn insp_setup_rejecting(
    window: &mut gpui_kit::Window,
    app: &mut gpui_kit::App,
    zone: &crate::api::dto::ZoneDto,
) -> (
    gpui_kit::Entity<crate::gui::inspector::InspectorState>,
    gpui_kit::Entity<gpui_kit::component::input::InputState>,
    gpui_kit::Entity<gpui_kit::component::input::InputState>,
) {
    use crate::gui::inspector::Field;

    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    app.spawn(async move |_cx| {
        while let Some(req) = cmd_requests_rx.recv().await {
            let _ = req
                .reply
                .send(Err(crate::api::ApiError::Internal("boom".to_string())));
        }
    })
    .detach();
    let app_store = app.new(|_| AppStore::new());
    app_store.update(app, |s, _cx| {
        s.snapshot = Some(insp_snapshot_with(zone));
    });
    let editor_store = app.new(|_| EditorStore::new());
    let dialog_service = app.new(|_| DialogService::new());
    let canvas_store = app.new(|cx| CanvasStore::new(cx));
    let apply_results = app.new(|_| ApplyResultsStore::default());
    let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
    let (to_ui_tx, _to_ui_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
    let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
    app.set_global(AppServices {
        app_store: app_store.clone(),
        editor_store: editor_store.clone(),
        dialog_service: dialog_service.clone(),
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
        settings_form: None,
        window_opening: false,
        open_generation: 0,
        open_task: None,
        open_waiters: Vec::new(),
    });
    let inspector = app.new(|cx| {
        crate::gui::inspector::InspectorState::new(
            window,
            cx,
            app_store.clone(),
            editor_store.clone(),
        )
    });
    inspector.update(app, |i, cx| i.sync_from_selection(Some(zone), window, cx));
    let label_input = inspector
        .read(app)
        .input(Field::Label)
        .expect("label input")
        .clone();
    let key_input = inspector
        .read(app)
        .input(Field::KeyDelay)
        .expect("key delay input")
        .clone();
    (inspector, label_input, key_input)
}

fn insp_rejected_scenario(
    window: &mut gpui_kit::Window,
    app: &mut gpui_kit::App,
    zone: &crate::api::dto::ZoneDto,
) -> (
    gpui_kit::Entity<crate::gui::inspector::InspectorState>,
    gpui_kit::Entity<gpui_kit::component::input::InputState>,
) {
    use crate::gui::inspector::Field;

    let (inspector, label_input, key_input) = insp_setup_rejecting(window, app, zone);

    // Validation rejection: non-numeric key delay.
    key_input.update(app, |input, cx| {
        input.set_value("abc".to_string(), window, cx);
    });
    inspector.update(app, |i, cx| {
        i.commit(Field::KeyDelay, "abc".to_string(), cx)
    });
    inspector.update(app, |i, cx| i.sync_from_selection(Some(zone), window, cx));
    assert_eq!(
        key_input.read(app).value().to_string(),
        "100",
        "validation rejection must restore last-good text"
    );

    // Worker rejection: label update answered with Err.
    label_input.update(app, |input, cx| {
        input.set_value("NewLabel".to_string(), window, cx);
    });
    inspector.update(app, |i, cx| {
        i.commit(Field::Label, "NewLabel".to_string(), cx);
    });
    (inspector, label_input)
}

/// Task 4.7 (#36): rejected commits (validation and worker error)
/// restore the field text to the last-good snapshot value.
#[gpui_kit::test]
fn rejected_commit_restores_field_text(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    let zone = insp_seeded_zone("Alpha");
    let (inspector, label_input) = window.update(|window, app| {
        gpui_kit::init(app);
        insp_rejected_scenario(window, app, &zone)
    });
    // The capture callback runs during parking (pending_restore set);
    // the next sync restores the snapshot text.
    window.run_until_parked();
    window.update(|window, app| {
        inspector.update(app, |i, cx| i.sync_from_selection(Some(&zone), window, cx));
        assert_eq!(
            label_input.read(app).value().to_string(),
            "Alpha",
            "worker rejection must restore last-good text"
        );
    });
}

/// Task 3.12 (#11) + F7: with no zone selected the inspector tab
/// bar is not rendered at all — Console content shows directly.
/// Selecting a zone brings the tabs back, and the chosen tab is
/// preserved across deselect/reselect.
#[gpui_kit::test]
fn inspector_tabs_hidden_without_selection(cx: &mut gpui_kit::TestAppContext) {
    let (cmd_requests_tx, _cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let (root, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        let app_store = cx.new(|_| AppStore::new());
        let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
        inner
            .draft
            .active_mut()
            .zones
            .push(crate::core::config::Zone::new(
                1, "Z1", "z.exe", 0.0, 0.0, 50.0, 100.0,
            ));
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
        app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
        let editor_store = cx.new(|_| EditorStore::new());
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
    window.run_until_parked();

    let tab = |window: &mut gpui_kit::VisualTestContext| {
        window.update(|_, app| root.read(app).inspector.read(app).tab)
    };
    let set_selected = |window: &mut gpui_kit::VisualTestContext, id: Option<i32>| {
        window.update(|_, app| {
            let canvas_store = app.global::<AppServices>().canvas_store.clone();
            canvas_store.update(app, |c, cx| {
                c.selected_zone = id;
                cx.notify();
            });
        });
        window.run_until_parked();
    };

    // No selection: no tab bar at all; Console content directly.
    for label in ["Process", "Browser", "Macro", "Console"] {
        assert!(
            window.update(|window, _app| window.try_find_by_label(label).is_none()),
            "{label} tab must be hidden without a selection"
        );
    }
    assert!(
        window.update(|window, _app| window.try_find_by_label("Refresh").is_some()),
        "Console content (Refresh button) must show without a selection"
    );

    // Select the zone: tabs return; Browser becomes clickable.
    set_selected(window, Some(1));
    assert!(
        window.update(|window, _app| window.try_find_by_label("Browser").is_some()),
        "tabs must return once a zone is selected"
    );
    window.update(|window, app| {
        window.click("insp-tab-browser", app);
    });
    window.run_until_parked();
    assert_eq!(
        tab(window),
        crate::gui::inspector::InspectorTab::Browser,
        "Browser tab must activate once a zone is selected"
    );

    // Deselect: tabs hide again (choice kept); reselect: Browser
    // is still the active tab (choice preserved).
    set_selected(window, None);
    assert!(
        window.update(|window, _app| window.try_find_by_label("Browser").is_none()),
        "tabs must hide again on deselect"
    );
    assert_eq!(
        tab(window),
        crate::gui::inspector::InspectorTab::Browser,
        "tab choice must be preserved while hidden"
    );
    set_selected(window, Some(1));
    assert_eq!(
        tab(window),
        crate::gui::inspector::InspectorTab::Browser,
        "tab choice must be preserved across deselect/reselect"
    );

    // Task F8 breakpoint: below 1008px the inspector panel
    // auto-collapses (Console scroll region unrendered); the
    // caption toggle force-opens it (override), and crossing back
    // above the breakpoint clears the override.
    set_selected(window, None);
    assert!(
        window.debug_bounds("insp-console-scroll").is_some(),
        "inspector visible at default wide size"
    );
    window.simulate_resize(gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(600.0)));
    window.run_until_parked();
    assert!(
        window.debug_bounds("insp-console-scroll").is_none(),
        "inspector auto-collapses below the breakpoint"
    );
    window.update(|window, app| {
        window.click("caption-inspector", app);
    });
    window.run_until_parked();
    assert!(
        window.debug_bounds("insp-console-scroll").is_some(),
        "caption toggle force-opens the inspector below the breakpoint"
    );
    window.simulate_resize(gpui_kit::size(gpui_kit::px(1280.0), gpui_kit::px(800.0)));
    window.run_until_parked();
    let override_cleared = window.update(|_, app| {
        !app.global::<AppServices>()
            .editor_store
            .read(app)
            .inspector_override
    });
    assert!(override_cleared, "override clears above the breakpoint");
    assert!(
        window.debug_bounds("insp-console-scroll").is_some(),
        "inspector visible again above the breakpoint"
    );
    // Toggle hides at wide width and re-opens.
    window.update(|window, app| {
        window.click("caption-inspector", app);
    });
    window.run_until_parked();
    assert!(
        window.debug_bounds("insp-console-scroll").is_none(),
        "caption toggle hides the inspector at wide width"
    );
    window.update(|window, app| {
        window.click("caption-inspector", app);
    });
    window.run_until_parked();
    assert!(
        window.debug_bounds("insp-console-scroll").is_some(),
        "caption toggle re-opens the inspector"
    );

    // Task F9: the Inspector toggle renders in Editor view only.
    for view in [View::Home, View::Settings, View::Hotkeys] {
        window.update(|_, app| {
            let store = app.global::<AppServices>().editor_store.clone();
            store.update(app, |e, cx| {
                e.view = view;
                cx.notify();
            });
        });
        window.run_until_parked();
        assert!(
            window.update(|window, _app| window.try_find_by_label("Inspector").is_none()),
            "Inspector toggle must be absent in {view:?}"
        );
    }
    window.update(|_, app| {
        let store = app.global::<AppServices>().editor_store.clone();
        store.update(app, |e, cx| {
            e.view = View::Editor;
            cx.notify();
        });
    });
    window.run_until_parked();
    assert!(
        window.update(|window, _app| window.try_find_by_label("Inspector").is_some()),
        "Inspector toggle must render in Editor view"
    );
}
