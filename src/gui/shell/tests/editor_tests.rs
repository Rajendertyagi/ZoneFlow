// Explicit imports only (see `tests/mod.rs`).
use crate::gui::services::AppServices;
use crate::gui::shell::RootView;
use crate::gui::state::{
    AppStore, ApplyResultsStore, CanvasMode, CanvasStore, DialogService, EditorStore,
};
use gpui_kit::test::{TestQueryExt, TestWindowExt};
use gpui_kit::AppContext;

/// Task 4.5 (#34): wizard cols/rows steppers update the live preview
/// grid, Esc closes the wizard, and a scrim click closes it too.
#[gpui_kit::test]
fn wizard_steppers_preview_and_dismiss(cx: &mut gpui_kit::TestAppContext) {
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let (_root, mut window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        cx.spawn(async move |_this, _cx| {
            while let Some(req) = cmd_requests_rx.recv().await {
                let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
            }
        })
        .detach();
        let app_store = cx.new(|_| AppStore::new());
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
        app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
        let editor_store = cx.new(|_| EditorStore::new());
        editor_store.update(cx, |e, cx| {
            e.wizard_open = true;
            e.wizard_template = crate::core::ui_core::templates::TemplateId::Grid;
            e.wizard_cols = 2;
            e.wizard_rows = 2;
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

    let wizard_state = |window: &mut gpui_kit::VisualTestContext| {
        window.update(|_, app| {
            let e = app.global::<AppServices>().editor_store.read(app);
            (e.wizard_open, e.wizard_cols, e.wizard_rows)
        })
    };
    assert_eq!(wizard_state(&mut window), (true, 2, 2));

    // Stepper: cols 2 → 3 (preview grid becomes 3×2 = 6 cells).
    window.update(|window, app| {
        window.click("wiz-cols-plus", app);
    });
    window.run_until_parked();
    assert_eq!(wizard_state(&mut window), (true, 3, 2));
    // Preview cells derive directly from cols/rows in wizard_card
    // (template_rects(Grid, 3, 2) = 6 cells); the store values above
    // are the observable stepper contract.

    // Task F9: non-Grid templates disable the steppers (fixed
    // layouts ignore cols/rows) with a hint; Grid re-enables.
    window.update(|_, app| {
        let store = app.global::<AppServices>().editor_store.clone();
        store.update(app, |e, cx| {
            e.wizard_template = crate::core::ui_core::templates::TemplateId::Duo;
            cx.notify();
        });
    });
    window.run_until_parked();
    let cols_plus_disabled = window.update(|window, _app| window.find("wiz-cols-plus").disabled());
    assert_eq!(
        cols_plus_disabled,
        Some(true),
        "steppers must disable for Duo"
    );
    assert!(
        window.update(|window, _app| window
            .elements()
            .iter()
            .any(|e| e.value() == Some("Columns/Rows apply to the Grid template"))),
        "hint must show for non-Grid templates"
    );
    window.update(|_, app| {
        let store = app.global::<AppServices>().editor_store.clone();
        store.update(app, |e, cx| {
            e.wizard_template = crate::core::ui_core::templates::TemplateId::Grid;
            cx.notify();
        });
    });
    window.run_until_parked();
    let cols_plus_disabled = window.update(|window, _app| window.find("wiz-cols-plus").disabled());
    assert_ne!(
        cols_plus_disabled,
        Some(true),
        "steppers must enable for Grid"
    );
    assert!(
        window.debug_bounds("wiz-cell-5").is_some(),
        "Grid 3x2 preview must render 6 cells"
    );

    // Esc closes the wizard.
    window.simulate_keystrokes("escape");
    window.run_until_parked();
    assert_eq!(wizard_state(&mut window).0, false, "Esc must close wizard");

    // Reopen, then a scrim click (window corner, outside the card)
    // closes it too.
    window.update(|_, app| {
        let store = app.global::<AppServices>().editor_store.clone();
        store.update(app, |e, cx| {
            e.wizard_open = true;
            cx.notify();
        });
    });
    window.run_until_parked();
    assert!(wizard_state(&mut window).0);
    window.simulate_click(
        gpui_kit::point(gpui_kit::px(5.0), gpui_kit::px(5.0)),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    assert_eq!(
        wizard_state(&mut window).0,
        false,
        "scrim click must close wizard"
    );
}

/// Task 4.6 (#35): picker dismisses on Esc and on scrim click, but
/// not on clicks inside the card.
#[gpui_kit::test]
fn picker_esc_and_scrim_dismiss(cx: &mut gpui_kit::TestAppContext) {
    let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
    inner
        .draft
        .active_mut()
        .zones
        .push(crate::core::config::Zone::new(
            1, "Zone 1", "", 0.0, 0.0, 100.0, 100.0,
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
    let zone_id = snap.zones.first().expect("seeded zone must snapshot").id;
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let (_root, mut window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        let apps_json = serde_json::json!((0..30)
            .map(|i| serde_json::json!({
                "id": i.to_string(),
                "label": format!("App{i}"),
                "exe": format!("app{i}.exe"),
                "path": format!(r"C:\Apps\app{i}.exe"),
            }))
            .collect::<Vec<_>>());
        cx.spawn(async move |_this, _cx| {
            while let Some(req) = cmd_requests_rx.recv().await {
                let _ = req.reply.send(Ok(apps_json.clone()));
            }
        })
        .detach();
        let app_store = cx.new(|_| AppStore::new());
        app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
        let editor_store = cx.new(|_| EditorStore::new());
        editor_store.update(cx, |e, cx| {
            e.picker_zone = Some(zone_id);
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

    let picker_open = |window: &mut gpui_kit::VisualTestContext| {
        window.update(|_, app| {
            app.global::<AppServices>()
                .editor_store
                .read(app)
                .picker_zone
                .is_some()
        })
    };
    assert!(picker_open(&mut window), "picker must start open");

    // Click inside the card (window centre, over the picker panel):
    // must NOT dismiss — the card stops propagation to the scrim.
    let viewport = window.update(|window, _app| window.viewport_size());
    window.simulate_click(
        gpui_kit::point(viewport.width / 2.0, viewport.height / 2.0),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    assert!(picker_open(&mut window), "card click must not dismiss");

    // Esc closes the picker.
    window.simulate_keystrokes("escape");
    window.run_until_parked();
    assert!(!picker_open(&mut window), "Esc must close picker");

    // Reopen, then a scrim click (window corner) closes it.
    window.update(|_, app| {
        let store = app.global::<AppServices>().editor_store.clone();
        store.update(app, |e, cx| {
            e.picker_zone = Some(zone_id);
            cx.notify();
        });
    });
    window.run_until_parked();
    assert!(picker_open(&mut window), "picker must reopen");

    // Task F9: at 600px height the Assign footer stays on-card
    // and the list shrinks/scrolls internally (cap 320px).
    window.simulate_resize(gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(600.0)));
    window.run_until_parked();
    let assign = window.update(|window, _app| window.find("picker-assign").bounds());
    assert!(
        assign.origin.y + assign.size.height <= gpui_kit::px(600.0),
        "Assign footer must be inside the 600px window: {assign:?}"
    );
    let list = window
        .debug_bounds("picker-list")
        .expect("picker list renders");
    assert!(
        list.size.height <= gpui_kit::px(320.0),
        "picker list must respect its 320px cap: {list:?}"
    );

    window.simulate_click(
        gpui_kit::point(gpui_kit::px(5.0), gpui_kit::px(5.0)),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    assert!(!picker_open(&mut window), "scrim click must close picker");
}

// ---- Task 4.7 (#36) inspector freshness helpers/tests ----

/// F2 regression: canvas mouse paths must reach the canvas div
/// handlers (BlockMouse hitbox truncated the hit path before the
/// parent div — right-click menu and edge drag were both dead).
/// Right-down opens the menu at the click point; left-dragging the
/// shared edge previews and commits a ZoneUpdate on release.
#[gpui_kit::test]
fn canvas_mouse_menu_and_edge_drag(cx: &mut gpui_kit::TestAppContext) {
    let inner = crate::api::state::Inner::new(crate::core::config::default_config());
    let mut snap = inner.state_snapshot(
        crate::api::dto::RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        },
        &crate::platform::system::HotkeyFailures::default(),
        false,
    );
    snap.zones = vec![
        serde_json::from_value(serde_json::json!({
            "id": 1, "label": "One", "x": 0.0, "y": 0.0, "w": 50.0, "h": 100.0
        }))
        .unwrap(),
        serde_json::from_value(serde_json::json!({
            "id": 2, "label": "Two", "x": 50.0, "y": 0.0, "w": 50.0, "h": 100.0
        }))
        .unwrap(),
    ];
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
    window.update(|_, app| {
        let store = app.global::<AppServices>().app_store.clone();
        store.update(app, |s, cx| {
            s.snapshot = Some(snap.clone());
            cx.notify();
        });
    });
    window.simulate_resize(gpui_kit::size(gpui_kit::px(1920.0), gpui_kit::px(1080.0)));
    window.run_until_parked();

    let canvas = window.debug_bounds("zone-canvas").expect("canvas renders");
    // Stage geometry (mirrors stage_of): 8px inset, fit 1920x1040.
    let inner_w = f32::from(canvas.size.width) - 16.0;
    let inner_h = f32::from(canvas.size.height) - 16.0;
    let scale = (inner_w / 1920.0).min(inner_h / 1040.0);
    let stage_x = f32::from(canvas.origin.x) + 8.0 + (inner_w - 1920.0 * scale) / 2.0;
    let stage_y = f32::from(canvas.origin.y) + 8.0 + (inner_h - 1040.0 * scale) / 2.0;
    let stage_w = 1920.0 * scale;
    let stage_h = 1040.0 * scale;
    let pt = |fx: f32, fy: f32| {
        gpui_kit::point(
            gpui_kit::px(stage_x + stage_w * fx),
            gpui_kit::px(stage_y + stage_h * fy),
        )
    };

    // Right-click zone 1 centre: menu opens anchored inside canvas.
    window.simulate_mouse_down(
        pt(0.25, 0.5),
        gpui_kit::MouseButton::Right,
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    let menu = window.update(|_, app| {
        app.global::<AppServices>()
            .canvas_store
            .read(app)
            .context_menu
    });
    let menu = menu.expect("right-click must open the context menu");
    assert_eq!(menu.zone_id, Some(1), "menu targets zone 1");
    assert!(
        menu.x >= 0.0 && menu.x < f32::from(canvas.size.width),
        "menu x inside canvas: {}",
        menu.x
    );
    assert!(
        menu.y >= 0.0 && menu.y < f32::from(canvas.size.height),
        "menu y inside canvas: {}",
        menu.y
    );
    window.simulate_mouse_up(
        pt(0.25, 0.5),
        gpui_kit::MouseButton::Right,
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    // Click "Split right": mouse-down must not dismiss the menu
    // before mouse-up (F5 overlay guard), and the item must
    // dispatch ZoneSplit and close the menu.
    recorded.lock().unwrap().clear();
    let item = window.update(|window, _app| window.find("ctx-split-x").bounds());
    let item_pt = gpui_kit::point(
        item.origin.x + item.size.width / 2.0,
        item.origin.y + item.size.height / 2.0,
    );
    window.simulate_mouse_down(
        item_pt,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    window.simulate_mouse_up(
        item_pt,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    let menu_after = window.update(|_, app| {
        app.global::<AppServices>()
            .canvas_store
            .read(app)
            .context_menu
    });
    assert!(menu_after.is_none(), "item click must close the menu");
    let payloads = recorded.lock().unwrap().clone();
    assert!(
        payloads.iter().any(|p| p.contains("ZoneSplit")),
        "menu Split item must dispatch ZoneSplit, got: {payloads:?}"
    );

    // Left-drag the shared edge (50%) rightward: preview, then commit.
    recorded.lock().unwrap().clear();
    window.simulate_mouse_down(
        pt(0.5, 0.5),
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    let interaction = window.update(|_, app| {
        app.global::<AppServices>()
            .canvas_store
            .read(app)
            .interaction
            .clone()
    });
    assert!(
        matches!(
            interaction,
            Some(crate::gui::state::Interaction::EdgeResize { .. })
                | Some(crate::gui::state::Interaction::SharedResize { .. })
        ),
        "edge down must start a resize interaction, got {interaction:?}"
    );
    window.simulate_mouse_move(
        pt(0.55, 0.5),
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    window.simulate_mouse_up(
        pt(0.55, 0.5),
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    window.run_until_parked();
    let payloads = recorded.lock().unwrap().clone();
    assert!(
        payloads
            .iter()
            .any(|p| p.contains("ZoneUpdate") || p.contains("ZonesBatchUpdate")),
        "edge drag release must dispatch a geometry update, got: {payloads:?}"
    );
}

/// Task 4.8 (#33): unparsable split-ratio text restores the
/// last-good ratio text on blur instead of silently lingering.
#[gpui_kit::test]
fn ratio_input_unparsable_restores_last_good(cx: &mut gpui_kit::TestAppContext) {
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
    let root_view = captured
        .lock()
        .unwrap()
        .clone()
        .expect("root view captured");
    let ratio_input = window.update(|_, app| root_view.read(app).ratio_input.clone());
    let initial = window.update(|_, app| ratio_input.read(app).value().to_string());
    assert_eq!(initial, "0.50");

    // Focus, type garbage, blur: text must restore to last-good.
    window.update(|window, app| {
        let handle = ratio_input.read(app).focus_handle(app);
        window.focus(&handle, app);
        ratio_input.update(app, |input, cx| {
            input.set_value("abc".to_string(), window, cx);
        });
    });
    // Enter commits (same branch as blur): unparsable text restores.
    window.simulate_keystrokes("enter");
    window.run_until_parked();
    let restored = window.update(|_, app| ratio_input.read(app).value().to_string());
    assert_eq!(
        restored, "0.50",
        "unparsable ratio text must restore last-good"
    );
    let split_ratio = window.update(|_, app| {
        app.global::<AppServices>()
            .canvas_store
            .read(app)
            .split_ratio
    });
    assert_eq!(split_ratio, 0.5, "rejected text must not change the ratio");
}

// ---- Fix 2: toolbar Gap input (pending-state mechanism) ----

/// Fix 2 harness: RootView over a two-zone snapshot (zone 1 gap 8,
/// zone 2 gap 0) with a recording command pump. Returns the window,
/// the root view, and the recorded payload debug strings.
fn toolbar_gap_harness(
    cx: &mut gpui_kit::TestAppContext,
) -> (
    &mut gpui_kit::VisualTestContext,
    gpui_kit::Entity<RootView>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorded_pump = recorded.clone();
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let (root_view, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        cx.spawn(async move |_this, _cx| {
            while let Some(req) = cmd_requests_rx.recv().await {
                recorded_pump
                    .lock()
                    .unwrap()
                    .push(format!("{:?}", req.payload));
                let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
            }
        })
        .detach();
        let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
        let zone1 = crate::api::dto::ZoneDto {
            id: 1,
            label: "Alpha".into(),
            x: 0.0,
            y: 0.0,
            w: 50.0,
            h: 100.0,
            gap: 8,
            ..Default::default()
        };
        let zone2 = crate::api::dto::ZoneDto {
            id: 2,
            label: "Beta".into(),
            x: 50.0,
            y: 0.0,
            w: 50.0,
            h: 100.0,
            gap: 0,
            ..Default::default()
        };
        inner.draft.active_mut().zones = vec![zone1.into(), zone2.into()];
        inner.push_history();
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
        let app_store = cx.new(|_| AppStore::new());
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
    window.simulate_resize(gpui_kit::size(gpui_kit::px(1280.0), gpui_kit::px(800.0)));
    window.run_until_parked();
    (window, root_view, recorded)
}

fn toolbar_gap_select(window: &mut gpui_kit::VisualTestContext, zone_id: Option<i32>) {
    window.update(|_, app| {
        let canvas = app.global::<AppServices>().canvas_store.clone();
        canvas.update(app, |c, cx| {
            c.selected_zone = zone_id;
            cx.notify();
        });
    });
    window.run_until_parked();
}

/// Focus the toolbar Gap input, clear it, then type real keystrokes
/// (so `InputEvent::Change` mirrors the text into pending state —
/// `set_value` alone emits no Change).
fn toolbar_gap_type(
    window: &mut gpui_kit::VisualTestContext,
    root: &gpui_kit::Entity<RootView>,
    text: &str,
) {
    use gpui_kit::Focusable;

    window.update(|window, app| {
        let gap_input = root.read(app).gap_input.clone();
        let handle = gap_input.read(app).focus_handle(app);
        window.focus(&handle, app);
        gap_input.update(app, |i, cx| i.set_value("".to_string(), window, cx));
        window.input(text, app);
    });
    window.run_until_parked();
}

/// `(input text, pending text, input disabled)` for the toolbar Gap.
fn toolbar_gap_state(
    window: &mut gpui_kit::VisualTestContext,
    root: &gpui_kit::Entity<RootView>,
) -> (String, String, bool) {
    window.update(|_, app| {
        let root = root.read(app);
        (
            root.gap_input.read(app).value().to_string(),
            root.gap_input_text.clone(),
            root.gap_input.read(app).presentation().is_disabled(),
        )
    })
}

fn toolbar_gap_drain(recorded: &std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Vec<String> {
    std::mem::take(&mut *recorded.lock().unwrap())
}

/// Fix 2: the toolbar Gap input seeds from the selected zone (8 then
/// 0), is disabled with no selection (mirroring Split/Remove), and
/// the Inspector no longer renders a Gap field or Apply-to-all button.
#[gpui_kit::test]
fn toolbar_gap_seeded_per_selected_zone_and_disabled_without_selection(
    cx: &mut gpui_kit::TestAppContext,
) {
    let (window, root, _recorded) = toolbar_gap_harness(cx);

    // No selection: input + Apply-to-all disabled.
    let (_text, _pending, disabled) = toolbar_gap_state(window, &root);
    assert!(disabled, "gap input must be disabled with no selection");
    let apply_disabled =
        window.update(|window, _app| window.find("toolbar-gap-apply-all").disabled());
    assert_eq!(
        apply_disabled,
        Some(true),
        "Apply to all must be disabled with no selection"
    );

    // Zone 1 (gap 8): seeded, enabled.
    toolbar_gap_select(window, Some(1));
    let (text, pending, disabled) = toolbar_gap_state(window, &root);
    assert_eq!(text, "8", "gap input must seed from zone 1");
    assert_eq!(pending, "8", "pending must seed from zone 1");
    assert!(!disabled, "gap input must enable with a selection");
    let apply_disabled =
        window.update(|window, _app| window.find("toolbar-gap-apply-all").disabled());
    assert_ne!(
        apply_disabled,
        Some(true),
        "Apply to all must enable with a selection"
    );

    // Inspector (Process tab, zone selected) renders no Gap field
    // and no "Apply to all zones" button; the toolbar controls do.
    let has_value = |window: &mut gpui_kit::VisualTestContext, value: &str| {
        window.update(|window, _app| window.elements().iter().any(|e| e.value() == Some(value)))
    };
    assert!(
        !has_value(window, "Gap (0–20 px)"),
        "Inspector must no longer render the Gap field"
    );
    assert!(
        !has_value(window, "Apply to all zones"),
        "Inspector must no longer render Apply to all zones"
    );
    // Positive control: the Inspector Process tab did render.
    assert!(
        has_value(window, "Label"),
        "Inspector Process tab must render (positive control)"
    );
    let has_label = |window: &mut gpui_kit::VisualTestContext, label: &str| {
        window.update(|window, _app| window.try_find_by_label(label).is_some())
    };
    assert!(
        has_label(window, "Apply to all"),
        "toolbar Apply to all must render"
    );
    assert!(
        has_label(window, "Show gaps"),
        "preview toggle must be labelled Show gaps"
    );

    // Zone 2 (gap 0): reseeds.
    toolbar_gap_select(window, Some(2));
    let (text, pending, _disabled) = toolbar_gap_state(window, &root);
    assert_eq!(text, "0", "gap input must reseed from zone 2");
    assert_eq!(pending, "0", "pending must reseed from zone 2");

    // Deselect: disabled again.
    toolbar_gap_select(window, None);
    let (_text, _pending, disabled) = toolbar_gap_state(window, &root);
    assert!(disabled, "gap input must disable again with no selection");
}

/// Fix 2 double-undo proof: type "5" then a REAL click on Apply to
/// all (mousedown blurs the input first) dispatches exactly one
/// ZoneGapSetAll(5) and zero ZoneUpdate; one Undo restores all gaps.
#[gpui_kit::test]
fn toolbar_gap_type_and_apply_to_all_dispatches_single_zone_gap_set_all(
    cx: &mut gpui_kit::TestAppContext,
) {
    let (window, root, recorded) = toolbar_gap_harness(cx);
    toolbar_gap_select(window, Some(1));
    toolbar_gap_type(window, &root, "5");
    let (text, pending, _disabled) = toolbar_gap_state(window, &root);
    assert_eq!(text, "5");
    assert_eq!(pending, "5", "Change must mirror typed text into pending");
    let _ = toolbar_gap_drain(&recorded);

    // Real click sequence (includes blur of the gap input).
    window.update(|window, app| window.click("toolbar-gap-apply-all", app));
    window.run_until_parked();
    let payloads = toolbar_gap_drain(&recorded);
    assert_eq!(
        payloads.len(),
        1,
        "type + Apply to all must dispatch exactly once: {payloads:?}"
    );
    assert!(
        payloads[0].contains("ZoneGapSetAll") && payloads[0].contains("gap: 5"),
        "must dispatch ZoneGapSetAll(5): {}",
        payloads[0]
    );
    assert!(
        !payloads.iter().any(|p| p.contains("ZoneUpdate")),
        "must dispatch zero ZoneUpdate (no double undo): {payloads:?}"
    );

    // One Undo (toolbar button) is the single undo step for the action
    // (run_history also refreshes with a StateGet afterwards).
    window.update(|window, app| window.click("undo", app));
    window.run_until_parked();
    let payloads = toolbar_gap_drain(&recorded);
    assert_eq!(
        payloads.iter().filter(|p| p.contains("Undo")).count(),
        1,
        "one Undo click must dispatch exactly one Undo: {payloads:?}"
    );

    // Worker proof: ZoneGapSetAll(5) on gaps (8, 0) is one history
    // entry; a single Undo restores both gaps.
    {
        use crate::api::commands::{handle, CommandContext, CommandPayload};
        let queue = std::sync::Arc::new(crate::platform::native::NativeQueue::new());
        let shutdown = crate::platform::native::ShutdownHandle::new(
            queue.clone(),
            crate::platform::native::SharedEvent::new_test(),
            std::sync::Arc::new(std::sync::OnceLock::new()),
            tokio::sync::watch::Sender::new(false),
        );
        let notifier = crate::platform::native::NativeNotifier::new(
            queue.clone(),
            std::sync::Arc::new(std::sync::OnceLock::new()),
        );
        let mut cache = None;
        let mut ctx = CommandContext {
            notifier: std::sync::Arc::new(notifier),
            shutdown: shutdown.clone(),
            running_cache: &mut cache,
            hotkey_failures: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
        let zone = |id: i32, gap: i32| {
            crate::api::dto::ZoneDto {
                id,
                gap,
                ..Default::default()
            }
            .into()
        };
        inner.draft.active_mut().zones = vec![zone(1, 8), zone(2, 0)];
        inner.push_history();
        handle(
            CommandPayload::ZoneGapSetAll { gap: 5 },
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert!(
            inner.draft.active().zones.iter().all(|z| z.gap == 5),
            "ZoneGapSetAll(5) must set every gap to 5"
        );
        handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
        let gaps: Vec<i32> = inner.draft.active().zones.iter().map(|z| z.gap).collect();
        assert_eq!(gaps, vec![8, 0], "one Undo must restore all gaps");
    }
}

/// Fix 2: type + Enter commits the pending text as exactly one
/// ZoneUpdate for the selected zone.
#[gpui_kit::test]
fn toolbar_gap_type_and_enter_dispatches_single_zone_update(cx: &mut gpui_kit::TestAppContext) {
    let (window, root, recorded) = toolbar_gap_harness(cx);
    toolbar_gap_select(window, Some(1));
    toolbar_gap_type(window, &root, "12");
    let (_text, pending, _disabled) = toolbar_gap_state(window, &root);
    assert_eq!(pending, "12");
    let _ = toolbar_gap_drain(&recorded);

    window.simulate_keystrokes("enter");
    window.run_until_parked();
    let payloads = toolbar_gap_drain(&recorded);
    assert_eq!(
        payloads.len(),
        1,
        "type + Enter must dispatch exactly once: {payloads:?}"
    );
    assert!(
        payloads[0].contains("ZoneUpdate") && payloads[0].contains("gap: 12"),
        "Enter must dispatch ZoneUpdate with gap 12: {}",
        payloads[0]
    );
    assert!(
        !payloads.iter().any(|p| p.contains("ZoneGapSetAll")),
        "Enter must not dispatch ZoneGapSetAll: {payloads:?}"
    );
}

/// Fix 2: type, then select another zone — zero dispatches and the
/// pending text reseeds to the new zone's gap (edit discarded).
#[gpui_kit::test]
fn toolbar_gap_type_and_select_other_zone_discards_pending_without_dispatch(
    cx: &mut gpui_kit::TestAppContext,
) {
    let (window, root, recorded) = toolbar_gap_harness(cx);
    toolbar_gap_select(window, Some(1));
    toolbar_gap_type(window, &root, "5");
    let (_text, pending, _disabled) = toolbar_gap_state(window, &root);
    assert_eq!(pending, "5");
    let _ = toolbar_gap_drain(&recorded);

    toolbar_gap_select(window, Some(2));
    let payloads = toolbar_gap_drain(&recorded);
    assert!(
        payloads.is_empty(),
        "selection change must dispatch nothing: {payloads:?}"
    );
    let (text, pending, _disabled) = toolbar_gap_state(window, &root);
    assert_eq!(text, "0", "input must reseed to zone 2 gap");
    assert_eq!(pending, "0", "pending must reseed to zone 2 gap");
}

/// Fix 2: invalid pending text + Apply to all dispatches nothing.
#[gpui_kit::test]
fn toolbar_gap_invalid_apply_to_all_dispatches_nothing(cx: &mut gpui_kit::TestAppContext) {
    let (window, root, recorded) = toolbar_gap_harness(cx);
    toolbar_gap_select(window, Some(1));
    for invalid in ["99", "abc"] {
        toolbar_gap_type(window, &root, invalid);
        let (_text, pending, _disabled) = toolbar_gap_state(window, &root);
        assert_eq!(pending, invalid, "pending must mirror typed text");
        let _ = toolbar_gap_drain(&recorded);
        window.update(|window, app| window.click("toolbar-gap-apply-all", app));
        window.run_until_parked();
        let payloads = toolbar_gap_drain(&recorded);
        assert!(
            payloads.is_empty(),
            "invalid {invalid:?} + Apply to all must dispatch nothing: {payloads:?}"
        );
    }
}

/// Fix 2: invalid text + Enter restores the previous value in both
/// the input and pending state, with zero dispatches.
#[gpui_kit::test]
fn toolbar_gap_invalid_enter_restores_previous_value(cx: &mut gpui_kit::TestAppContext) {
    let (window, root, recorded) = toolbar_gap_harness(cx);
    toolbar_gap_select(window, Some(1));
    for invalid in ["99", "abc"] {
        toolbar_gap_type(window, &root, invalid);
        let _ = toolbar_gap_drain(&recorded);
        window.simulate_keystrokes("enter");
        window.run_until_parked();
        let payloads = toolbar_gap_drain(&recorded);
        assert!(
            payloads.is_empty(),
            "invalid {invalid:?} + Enter must dispatch nothing: {payloads:?}"
        );
        let (text, pending, _disabled) = toolbar_gap_state(window, &root);
        assert_eq!(text, "8", "invalid Enter must restore input text");
        assert_eq!(pending, "8", "invalid Enter must restore pending text");
    }
}

/// Two-row toolbar: at minimum window size every always-visible
/// control is present inside the window (wrapping allowed) with
/// row 2 below row 1; at wide width each row shares one band and
/// the right groups pin to the right edge. Preview/Revert/Disable
/// layout sit directly on row 2 and dispatch from there;
/// the segmented mode control switches CanvasMode.
#[gpui_kit::test]
fn toolbar_controls_visible_and_wrap(cx: &mut gpui_kit::TestAppContext) {
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let (_root, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        let app_store = cx.new(|_| AppStore::new());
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
        app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
        let editor_store = cx.new(|_| EditorStore::new());
        let dialog_service = cx.new(|_| DialogService::new());
        let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
        let canvas_store = cx.new(|cx| CanvasStore::new(cx));
        let apply_results = cx.new(|_| ApplyResultsStore::default());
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
    window.simulate_resize(gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(600.0)));
    window.run_until_parked();
    while cmd_requests_rx.try_recv().is_ok() {}

    // Every always-visible toolbar control is inside the WINDOW
    // at minimum size (wrapping allowed); Preview/Revert/Disable
    // layout sit directly on row 2 (asserted below).
    let row1_labels = [
        "Layout",
        "Draw",
        "＋ Add",
        "Wizard",
        "Undo",
        "Redo",
        "Save",
        "Apply",
        "Launch & Arrange",
    ];
    let row2_labels = [
        "Split ↔",
        "Split ↕",
        "Merge",
        "Remove",
        "Apply to all",
        "Show gaps",
        "Preview",
        "Revert",
        "Disable layout",
    ];
    for label in row1_labels.iter().chain(row2_labels.iter()) {
        let b = window.update(|window, _app| window.find_by_label(label).bounds());
        assert!(
            b.origin.x >= gpui_kit::px(0.0)
                && b.origin.y >= gpui_kit::px(0.0)
                && b.origin.x + b.size.width <= gpui_kit::px(960.0)
                && b.origin.y + b.size.height <= gpui_kit::px(600.0),
            "{label} bounds {b:?} must be inside the 960x600 window"
        );
    }
    // Two-row structure at 960px: every row-2 control sits below
    // every row-1 control.
    let cy_of = |window: &mut gpui_kit::VisualTestContext, label: &str| {
        let b = window.update(|window, _app| window.find_by_label(label).bounds());
        f32::from(b.origin.y + b.size.height / 2.0)
    };
    let row1_max_cy = row1_labels
        .iter()
        .map(|l| cy_of(window, l))
        .fold(f32::MIN, f32::max);
    let row2_min_cy = row2_labels
        .iter()
        .map(|l| cy_of(window, l))
        .fold(f32::MAX, f32::min);
    assert!(
        row2_min_cy > row1_max_cy,
        "row 2 must sit below row 1 at 960px: row1 max cy {row1_max_cy:.1} row2 min cy {row2_min_cy:.1}"
    );
    let ratio = window
        .debug_bounds("toolbar-ratio")
        .expect("ratio input bounds must be recorded");
    assert!(
        ratio.origin.x >= gpui_kit::px(0.0)
            && ratio.origin.y >= gpui_kit::px(0.0)
            && ratio.origin.x + ratio.size.width <= gpui_kit::px(960.0)
            && ratio.origin.y + ratio.size.height <= gpui_kit::px(600.0),
        "ratio input bounds {ratio:?} must be inside the 960x600 window"
    );

    let ratio_label = window
        .debug_bounds("toolbar-ratio-label")
        .expect("ratio label must render");
    assert!(
        ratio_label.origin.x >= gpui_kit::px(0.0)
            && ratio_label.origin.x + ratio_label.size.width <= gpui_kit::px(960.0),
        "ratio label bounds {ratio_label:?} must be inside the 960x600 window"
    );

    // Fix 2: the toolbar Gap input renders inside the window too.
    let gap_bounds = window
        .debug_bounds("toolbar-gap")
        .expect("gap input bounds must be recorded");
    assert!(
        gap_bounds.origin.x >= gpui_kit::px(0.0)
            && gap_bounds.origin.y >= gpui_kit::px(0.0)
            && gap_bounds.origin.x + gap_bounds.size.width <= gpui_kit::px(960.0)
            && gap_bounds.origin.y + gap_bounds.size.height <= gpui_kit::px(600.0),
        "gap input bounds {gap_bounds:?} must be inside the 960x600 window"
    );

    // Ratio chevron reads as attached to the input: same line,
    // box edge within 1px of the input's right edge (no group
    // gap), and a still-usable hit target (tightened from the
    // loose 24px-square Small icon button, but not unclickable).
    let dropdown_bounds =
        window.update(|window, _app| window.find("toolbar-ratio-dropdown").bounds());
    let ratio_right = ratio.origin.x + ratio.size.width;
    let gap = f32::from(dropdown_bounds.origin.x - ratio_right);
    assert!(
        (-1.0..=1.0).contains(&gap),
        "ratio chevron must sit snug against the input (gap {gap}px): dropdown {dropdown_bounds:?} ratio {ratio:?}"
    );
    assert!(
        dropdown_bounds.size.width >= gpui_kit::px(16.0)
            && dropdown_bounds.size.width <= gpui_kit::px(21.0)
            && dropdown_bounds.size.height >= gpui_kit::px(20.0),
        "ratio chevron hit target must stay usable but tight: {dropdown_bounds:?}"
    );
    let ratio_cy = ratio.origin.y + ratio.size.height / 2.0;
    let dropdown_cy = dropdown_bounds.origin.y + dropdown_bounds.size.height / 2.0;
    assert!(
        f32::from(dropdown_cy - ratio_cy).abs() <= 4.0,
        "ratio chevron must share the input's line: dropdown {dropdown_bounds:?} ratio {ratio:?}"
    );

    // Task F9: ratio presets dropdown — open, pick 0.75, input
    // text and split_ratio state follow the typed-commit path.
    window.update(|window, app| {
        window.click("toolbar-ratio-dropdown", app);
    });
    window.run_until_parked();
    let preset = window.update(|window, _app| window.find_by_label("0.75").bounds());
    window.simulate_click(
        gpui_kit::point(
            preset.origin.x + preset.size.width / 2.0,
            preset.origin.y + preset.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    let (text, ratio) = window.update(|_, app| {
        let text = _root.read(app).ratio_input.read(app).value().to_string();
        let ratio = app
            .global::<AppServices>()
            .canvas_store
            .read(app)
            .split_ratio;
        (text, ratio)
    });
    assert_eq!(text, "0.75", "preset pick must set the ratio input text");
    assert!(
        (ratio - 0.75).abs() < 0.001,
        "preset pick must set split_ratio, got {ratio}"
    );

    // Task F9: preview diagram renders placements + header pill.
    window.update(|_, app| {
        let results = app.global::<AppServices>().apply_results.clone();
        results.update(app, |s, cx| {
            s.preview = Some(crate::api::dto::PreviewDto {
                profile: "Coding".to_string(),
                steps: vec![
                    "launch/attach a.exe -> 0,0 50x100".to_string(),
                    "launch/attach b.exe -> 50,0 50x100".to_string(),
                ],
                executed: false,
                placements: vec![
                    crate::api::dto::PreviewPlacement {
                        label: "A".to_string(),
                        x: 0.0,
                        y: 0.0,
                        w: 50.0,
                        h: 100.0,
                        text: "launch/attach a.exe -> 0,0 50x100".to_string(),
                    },
                    crate::api::dto::PreviewPlacement {
                        label: "B".to_string(),
                        x: 50.0,
                        y: 0.0,
                        w: 50.0,
                        h: 100.0,
                        text: "launch/attach b.exe -> 50,0 50x100".to_string(),
                    },
                ],
            });
            cx.notify();
        });
    });
    window.run_until_parked();
    let canvas = window
        .debug_bounds("preview-canvas")
        .expect("preview diagram must render");
    assert!(
        window.debug_bounds("preview-not-executed").is_some(),
        "not-executed pill must render"
    );
    for i in 0..2 {
        let zone = window
            .debug_bounds(format!("preview-zone-{i}").leak())
            .unwrap_or_else(|| panic!("preview zone {i} must render"));
        assert!(
            zone.origin.x >= canvas.origin.x
                && zone.origin.y >= canvas.origin.y
                && zone.origin.x + zone.size.width
                    <= canvas.origin.x + canvas.size.width + gpui_kit::px(1.0)
                && zone.origin.y + zone.size.height
                    <= canvas.origin.y + canvas.size.height + gpui_kit::px(1.0),
            "preview zone {i} must sit inside the canvas: {zone:?} vs {canvas:?}"
        );
    }

    // Wide width: row 1 shares one y band, row 2 sits below it on
    // its own band, and the right groups pin to the right edge
    // (⋯ after Launch & Arrange on row 1; Show gaps on row 2).
    window.simulate_resize(gpui_kit::size(gpui_kit::px(1920.0), gpui_kit::px(1080.0)));
    window.run_until_parked();
    let spread = |values: &[f32]| {
        values.iter().cloned().fold(f32::MIN, f32::max)
            - values.iter().cloned().fold(f32::MAX, f32::min)
    };
    let row1_cys: Vec<f32> = row1_labels.iter().map(|l| cy_of(window, l)).collect();
    let row2_cys: Vec<f32> = row2_labels.iter().map(|l| cy_of(window, l)).collect();
    assert!(
        spread(&row1_cys) < 40.0,
        "row 1 must share one band at 1920px (center-y spread {:.1}px)",
        spread(&row1_cys)
    );
    assert!(
        spread(&row2_cys) < 40.0,
        "row 2 must share one band at 1920px (center-y spread {:.1}px)",
        spread(&row2_cys)
    );
    assert!(
        row2_cys.iter().cloned().fold(f32::MAX, f32::min)
            > row1_cys.iter().cloned().fold(f32::MIN, f32::max),
        "row 2 must sit below row 1 at 1920px"
    );

    // The wrapper keeps the `editor-toolbar` debug selector, and
    // the right-edge controls pin to it (within wrapper padding).
    let toolbar_bounds = window
        .debug_bounds("editor-toolbar")
        .expect("editor-toolbar debug selector must resolve");
    assert!(
        toolbar_bounds.origin.x >= gpui_kit::px(0.0)
            && toolbar_bounds.origin.x + toolbar_bounds.size.width <= gpui_kit::px(1920.0),
        "editor-toolbar bounds {toolbar_bounds:?} must be inside the window"
    );
    let toolbar_right = f32::from(toolbar_bounds.origin.x + toolbar_bounds.size.width);
    let launch_bounds =
        window.update(|window, _app| window.find_by_label("Launch & Arrange").bounds());
    let launch_right = f32::from(launch_bounds.origin.x + launch_bounds.size.width);
    assert!(
        (0.0..=16.0).contains(&(toolbar_right - launch_right)),
        "Launch & Arrange must pin to the row-1 right edge: launch {launch_bounds:?} toolbar {toolbar_bounds:?}"
    );
    let toggle_bounds =
        window.update(|window, _app| window.find_by_label("Disable layout").bounds());
    let toggle_right = f32::from(toggle_bounds.origin.x + toggle_bounds.size.width);
    assert!(
        (0.0..=16.0).contains(&(toolbar_right - toggle_right)),
        "Disable layout must pin to the row-2 right edge: toggle {toggle_bounds:?} toolbar {toolbar_bounds:?}"
    );
    // At a narrow width (below the real 960px window minimum, to
    // stress the wrapping rows) every always-visible control
    // still wraps inside the window — no group overflows as an
    // atomic unit.
    window.simulate_resize(gpui_kit::size(gpui_kit::px(640.0), gpui_kit::px(600.0)));
    window.run_until_parked();
    for label in row1_labels.iter().chain(row2_labels.iter()) {
        let b = window.update(|window, _app| window.find_by_label(label).bounds());
        assert!(
            b.origin.x >= gpui_kit::px(0.0)
                && b.origin.y >= gpui_kit::px(0.0)
                && b.origin.x + b.size.width <= gpui_kit::px(640.0)
                && b.origin.y + b.size.height <= gpui_kit::px(600.0),
            "{label} bounds {b:?} must be inside the 640x600 window (wrapping)"
        );
    }
    // Wrapping is real, not just in-bounds: at 640px the controls
    // occupy more than one row band (each row's center-y spread
    // is below 40px at 1920px, as asserted above).
    let all_cys: Vec<f32> = row1_labels
        .iter()
        .chain(row2_labels.iter())
        .map(|l| cy_of(window, l))
        .collect();
    assert!(
        spread(&all_cys) > 40.0,
        "toolbar must wrap at 640px (center-y spread {:.1}px)",
        spread(&all_cys)
    );
    let ratio_narrow = window
        .debug_bounds("toolbar-ratio")
        .expect("ratio input bounds must be recorded at narrow width");
    assert!(
        ratio_narrow.origin.x >= gpui_kit::px(0.0)
            && ratio_narrow.origin.x + ratio_narrow.size.width <= gpui_kit::px(640.0),
        "ratio input bounds {ratio_narrow:?} must be inside the 640px window"
    );

    // Preview/Revert/Disable layout sit directly on row 2; each
    // dispatches its exact former command.
    window.simulate_resize(gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(600.0)));
    window.run_until_parked();
    while cmd_requests_rx.try_recv().is_ok() {}
    let mut dispatch_button = |window: &mut gpui_kit::VisualTestContext, id: &'static str| {
        window.update(|window, app| {
            window.click(id, app);
        });
        window.run_until_parked();
        let mut payloads = Vec::new();
        while let Ok(req) = cmd_requests_rx.try_recv() {
            payloads.push(format!("{:?}", req.payload));
        }
        payloads
    };
    let payloads = dispatch_button(window, "revert");
    assert!(
        payloads.iter().any(|p| p.contains("Revert")),
        "Revert button must dispatch Revert, got: {payloads:?}"
    );
    let payloads = dispatch_button(window, "preview");
    assert!(
        payloads.iter().any(|p| p.contains("Preview")),
        "Preview button must dispatch Preview, got: {payloads:?}"
    );
    let payloads = dispatch_button(window, "toggle-layout");
    assert!(
        payloads.iter().any(|p| p.contains("Disable")),
        "Disable layout button must dispatch Disable, got: {payloads:?}"
    );

    // Segmented mode control: the Draw tab sets CanvasMode::Draw
    // and the Layout tab restores CanvasMode::Layout.
    let draw_bounds = window
        .debug_bounds("toolbar-mode-draw")
        .expect("Draw tab must render");
    window.simulate_click(
        gpui_kit::point(
            draw_bounds.origin.x + draw_bounds.size.width / 2.0,
            draw_bounds.origin.y + draw_bounds.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    let mode = window.update(|_, app| app.global::<AppServices>().canvas_store.read(app).mode);
    assert_eq!(mode, CanvasMode::Draw, "Draw tab click must set Draw mode");
    let layout_bounds = window
        .debug_bounds("toolbar-mode-layout")
        .expect("Layout tab must render");
    window.simulate_click(
        gpui_kit::point(
            layout_bounds.origin.x + layout_bounds.size.width / 2.0,
            layout_bounds.origin.y + layout_bounds.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    let mode = window.update(|_, app| app.global::<AppServices>().canvas_store.read(app).mode);
    assert_eq!(
        mode,
        CanvasMode::Layout,
        "Layout tab click must set Layout mode"
    );

    // Toolbar roving focus is disabled, so Right on a focused
    // toolbar button must not move focus to the next button
    // (Left/Right stay the focus-independent Editor nudge keys,
    // Task 3.3; this test binds no nudge keys, so the keystroke
    // is a no-op and focus must stay put).
    window.update(|window, app| {
        window.click("save", app);
    });
    window.run_until_parked();
    let focused_before = window.update(|window, app| window.focused(app));
    assert!(
        focused_before.is_some(),
        "precondition: save button must hold focus after click"
    );
    window.simulate_keystrokes("right");
    window.run_until_parked();
    let focused_after = window.update(|window, app| window.focused(app));
    assert_eq!(
        focused_after, focused_before,
        "Right must not rove toolbar focus (roving disabled, Task F13b)"
    );
}

/// Task 3.9 (#32): the canvas context menu opens via Shift+F10 with
/// its items inside the window, an outside click (header area)
/// dismisses it via the root mouse-down handler, and Esc dismisses
/// it even after focus moves off the canvas.
#[gpui_kit::test]
fn context_menu_outside_click_and_escape_dismiss(cx: &mut gpui_kit::TestAppContext) {
    let (cmd_requests_tx, _cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let (_root, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        let app_store = cx.new(|_| AppStore::new());
        let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
        inner
            .draft
            .active_mut()
            .zones
            .push(crate::core::config::Zone::new(
                1, "Edge", "edge.exe", 90.0, 0.0, 10.0, 100.0,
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

    let focus_canvas_and_select = |window: &mut gpui_kit::VisualTestContext| {
        window.update(|window, app| {
            let canvas_store = app.global::<AppServices>().canvas_store.clone();
            let focus = canvas_store.read(app).focus.clone();
            window.focus(&focus, app);
            canvas_store.update(app, |c, cx| {
                c.selected_zone = Some(1);
                cx.notify();
            });
        });
    };
    let menu_open = |window: &mut gpui_kit::VisualTestContext| {
        window.update(|window, _app| window.try_find_by_label("Split right").is_some())
    };

    // Open via Shift+F10 (canvas focused, zone at the right edge).
    focus_canvas_and_select(window);
    window.simulate_keystrokes("shift-f10");
    window.run_until_parked();
    assert!(menu_open(window), "Shift+F10 must open the context menu");
    let item_bounds = window.update(|window, _app| window.find_by_label("Split right").bounds());
    let win_w = window.update(|window, _app| match window.window_bounds() {
        gpui_kit::WindowBounds::Windowed(b)
        | gpui_kit::WindowBounds::Maximized(b)
        | gpui_kit::WindowBounds::Fullscreen(b) => b.size.width,
    });
    assert!(
        item_bounds.origin.x + item_bounds.size.width <= win_w,
        "menu item must stay inside the window: bounds {item_bounds:?}, window width {win_w:?}"
    );

    // Outside click (top-left header area) dismisses via root handler.
    window.simulate_click(
        gpui_kit::point(gpui_kit::px(5.0), gpui_kit::px(5.0)),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    assert!(!menu_open(window), "outside click must dismiss the menu");

    // Reopen (back to Editor first if the outside click hit nav),
    // move focus off the canvas, then Esc dismisses from the root.
    let editor_tab = window
        .debug_bounds("nav-tab-editor")
        .expect("Editor tab must render");
    window.simulate_click(
        gpui_kit::point(
            editor_tab.origin.x + editor_tab.size.width / 2.0,
            editor_tab.origin.y + editor_tab.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    focus_canvas_and_select(window);
    window.simulate_keystrokes("shift-f10");
    window.run_until_parked();
    assert!(menu_open(window), "menu must reopen via Shift+F10");
    window.update(|window, app| {
        window.focus_next(app);
    });
    window.simulate_keystrokes("escape");
    window.run_until_parked();
    assert!(
        !menu_open(window),
        "Esc with focus off the canvas must dismiss the menu"
    );
}

/// "Remove all zones": the canvas context menu shows the item when
/// the active profile has zones, clicking it dispatches ZoneClear
/// (and clears canvas selection/merge state), and the item is
/// absent from the background menu when the profile has no zones.
#[gpui_kit::test]
fn context_menu_remove_all_zones_dispatches_zone_clear(cx: &mut gpui_kit::TestAppContext) {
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
        let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
        inner.draft.active_mut().zones = vec![
            crate::core::config::Zone::new(1, "One", "one.exe", 0.0, 0.0, 50.0, 100.0),
            crate::core::config::Zone::new(2, "Two", "two.exe", 50.0, 0.0, 50.0, 100.0),
        ];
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

    // Focus the canvas, select zone 1 and arm a merge source, then
    // open the keyboard context menu on that zone.
    window.update(|window, app| {
        let canvas_store = app.global::<AppServices>().canvas_store.clone();
        let focus = canvas_store.read(app).focus.clone();
        window.focus(&focus, app);
        canvas_store.update(app, |c, cx| {
            c.selected_zone = Some(1);
            c.merge_source = Some(1);
            c.merge_armed = true;
            cx.notify();
        });
    });
    window.simulate_keystrokes("shift-f10");
    window.run_until_parked();
    assert!(
        window.update(|window, _app| window.try_find_by_label("Remove all zones").is_some()),
        "context menu must show Remove all zones when zones exist"
    );
    let item = window.update(|window, _app| window.find("ctx-clear-zones").bounds());
    let item_pt = gpui_kit::point(
        item.origin.x + item.size.width / 2.0,
        item.origin.y + item.size.height / 2.0,
    );

    recorded.lock().unwrap().clear();
    window.simulate_mouse_down(
        item_pt,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    window.simulate_mouse_up(
        item_pt,
        gpui_kit::MouseButton::Left,
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    window.run_until_parked();

    let payloads = recorded.lock().unwrap().clone();
    assert!(
        payloads.iter().any(|p| p.contains("ZoneClear")),
        "Remove all zones must dispatch ZoneClear, got: {payloads:?}"
    );
    let (selected, merge_source, merge_armed, menu) = window.update(|_, app| {
        let c = app.global::<AppServices>().canvas_store.read(app);
        (
            c.selected_zone,
            c.merge_source,
            c.merge_armed,
            c.context_menu,
        )
    });
    assert_eq!(selected, None, "clear must reset canvas selection");
    assert_eq!(merge_source, None, "clear must reset merge source");
    assert!(!merge_armed, "clear must disarm merge");
    assert!(menu.is_none(), "item click must close the menu");

    // With no zones left, the background menu must not offer it.
    window.update(|_, app| {
        let store = app.global::<AppServices>().app_store.clone();
        store.update(app, |s, cx| {
            if let Some(snap) = s.snapshot.as_mut() {
                snap.zones.clear();
            }
            cx.notify();
        });
        let canvas_store = app.global::<AppServices>().canvas_store.clone();
        let focus = canvas_store.read(app).focus.clone();
        // Re-focus the canvas for the keyboard menu.
        canvas_store.update(app, |c, cx| {
            c.selected_zone = None;
            cx.notify();
        });
        let _ = focus;
    });
    window.update(|window, app| {
        let canvas_store = app.global::<AppServices>().canvas_store.clone();
        let focus = canvas_store.read(app).focus.clone();
        window.focus(&focus, app);
    });
    window.run_until_parked();
    window.simulate_keystrokes("shift-f10");
    window.run_until_parked();
    assert!(
        window.update(|window, _app| window.try_find_by_label("Add zone").is_some()),
        "background menu must show Add zone"
    );
    assert!(
        window.update(|window, _app| window.try_find_by_label("Remove all zones").is_none()),
        "Remove all zones must be absent when the profile has no zones"
    );
}

/// Task F13a: dragging a panel divider (the gpui-kit `h_resizable`
/// resize handle between the fixed panels) moves the layout live
/// but persists to `panels.json` only on drag end; the
/// hidden-inspector save guard keeps the stored inspector width
/// while the inspector is auto-collapsed below the breakpoint,
/// and the caption force-open override re-enables inspector
/// drags at that size. The sidecar is seeded with the metrics
/// defaults (so a concurrent reader sees default widths) and the
/// original bytes are restored afterwards.
#[gpui_kit::test]
fn editor_panel_drag_persists_on_drag_end_only(cx: &mut gpui_kit::TestAppContext) {
    let panels_path = {
        let mut p = crate::core::config::config_path();
        p.pop();
        p.push("panels.json");
        p
    };
    let backup = std::fs::read(&panels_path).ok();
    // This test mutates the real config dir, so restore the
    // sidecar on every exit path - including a panic mid-test.
    struct RestorePanels {
        path: std::path::PathBuf,
        backup: Option<Vec<u8>>,
    }
    impl Drop for RestorePanels {
        fn drop(&mut self) {
            match &self.backup {
                Some(bytes) => {
                    let _ = std::fs::write(&self.path, bytes);
                }
                None => {
                    let _ = std::fs::remove_file(&self.path);
                }
            }
            let _ = std::fs::remove_file(self.path.with_extension("json.tmp"));
        }
    }
    let _restore_panels = RestorePanels {
        path: panels_path.clone(),
        backup: backup.clone(),
    };
    crate::gui::panel_prefs::PanelWidths::save_to(
        &panels_path,
        &crate::gui::panel_prefs::PanelWidths {
            sidebar_w: Some(crate::gui::metrics::SIDEBAR_W),
            inspector_w: Some(crate::gui::metrics::INSPECTOR_W),
        },
    );

    let (cmd_requests_tx, _cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let (_root, window) = cx.add_window_view(move |window, cx| {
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
    window.simulate_resize(gpui_kit::size(gpui_kit::px(1280.0), gpui_kit::px(800.0)));
    window.run_until_parked();

    let saved = |path: &std::path::Path| crate::gui::panel_prefs::PanelWidths::load_from(path);
    let centre_bounds = |window: &mut gpui_kit::VisualTestContext| {
        window
            .debug_bounds("editor-centre-panel")
            .expect("centre panel renders")
    };
    // Drag the handle at `boundary_x` to `to_x`, asserting the
    // layout already moved live mid-drag while the sidecar still
    // holds `before`, and only updates after mouse-up.
    // `left_handle` picks which centre edge the handle owns.
    let drag = |window: &mut gpui_kit::VisualTestContext,
                boundary_x: f32,
                to_x: f32,
                before: crate::gui::panel_prefs::PanelWidths,
                left_handle: bool| {
        let centre = centre_bounds(window);
        let y = f32::from(centre.origin.y) + f32::from(centre.size.height) / 2.0;
        let pt = |x: f32| gpui_kit::point(gpui_kit::px(x), gpui_kit::px(y));
        window.simulate_mouse_down(
            pt(boundary_x - 2.0),
            gpui_kit::MouseButton::Left,
            gpui_kit::Modifiers::default(),
        );
        window.simulate_mouse_move(
            pt(to_x),
            gpui_kit::MouseButton::Left,
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        let moved = centre_bounds(window);
        let boundary_now = if left_handle {
            f32::from(moved.origin.x)
        } else {
            f32::from(moved.origin.x) + f32::from(moved.size.width)
        };
        assert!(
            (boundary_now - to_x).abs() < 1.5,
            "layout must move live with the drag: boundary {boundary_now} vs {to_x}"
        );
        assert_eq!(
            saved(&panels_path),
            before,
            "panels.json must not change mid-drag"
        );
        window.simulate_mouse_up(
            pt(to_x),
            gpui_kit::MouseButton::Left,
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
    };

    // Seeded defaults are the restored widths at 1280px.
    let sidebar = window
        .debug_bounds("editor-sidebar")
        .expect("sidebar renders");
    assert!(
        (f32::from(sidebar.size.width) - crate::gui::metrics::SIDEBAR_W).abs() < 1.5,
        "sidebar restores at the seeded width, got {:?}",
        sidebar.size.width
    );

    // Sidebar drag +40px: persists sidebar 300 on release only.
    let seeded = saved(&panels_path);
    let boundary = f32::from(centre_bounds(window).origin.x);
    drag(window, boundary, boundary + 40.0, seeded, true);
    let after = saved(&panels_path);
    assert!(
        (after.sidebar_w.unwrap_or_default() - 300.0).abs() < 1.5,
        "sidebar width persists on drag end, got {:?}",
        after.sidebar_w
    );
    assert_eq!(after.inspector_w, Some(crate::gui::metrics::INSPECTOR_W));

    // Inspector drag -40px (wider): persists inspector 360.
    let centre = centre_bounds(window);
    let boundary = f32::from(centre.origin.x) + f32::from(centre.size.width);
    drag(window, boundary, boundary - 40.0, after.clone(), false);
    let after = saved(&panels_path);
    assert!(
        (after.inspector_w.unwrap_or_default() - 360.0).abs() < 1.5,
        "inspector width persists on drag end, got {:?}",
        after.inspector_w
    );
    assert!(
        (after.sidebar_w.unwrap_or_default() - 300.0).abs() < 1.5,
        "sidebar width untouched by inspector drag, got {:?}",
        after.sidebar_w
    );

    // Below the breakpoint the inspector auto-collapses; a
    // sidebar drag there must not overwrite the stored
    // inspector width (hidden-inspector save guard).
    window.simulate_resize(gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(600.0)));
    window.run_until_parked();
    assert!(
        window.debug_bounds("insp-console-scroll").is_none(),
        "inspector auto-collapses below the breakpoint"
    );
    let boundary = f32::from(centre_bounds(window).origin.x);
    drag(window, boundary, boundary + 20.0, after.clone(), true);
    let after = saved(&panels_path);
    assert!(
        (after.sidebar_w.unwrap_or_default() - 320.0).abs() < 1.5,
        "sidebar drag persists below the breakpoint, got {:?}",
        after.sidebar_w
    );
    assert!(
        (after.inspector_w.unwrap_or_default() - 360.0).abs() < 1.5,
        "hidden inspector width must be preserved, got {:?}",
        after.inspector_w
    );

    // Caption toggle force-opens the inspector at 960px; its
    // divider drags and persists again.
    window.update(|window, app| {
        window.click("caption-inspector", app);
    });
    window.run_until_parked();
    assert!(
        window.debug_bounds("insp-console-scroll").is_some(),
        "caption toggle force-opens the inspector below the breakpoint"
    );
    let centre = centre_bounds(window);
    let boundary = f32::from(centre.origin.x) + f32::from(centre.size.width);
    drag(window, boundary, boundary - 20.0, after, false);
    let after = saved(&panels_path);
    assert!(
        (after.inspector_w.unwrap_or_default() - 380.0).abs() < 1.5,
        "force-opened inspector drag persists, got {:?}",
        after.inspector_w
    );
}
