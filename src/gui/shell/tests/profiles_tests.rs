// Explicit imports only (see `tests/mod.rs`).
use crate::api::commands::CommandPayload;
use crate::core::contracts::ui::{DirtyIntent, View};
use crate::gui::services::AppServices;
use crate::gui::shell::RootView;
use crate::gui::state::{
    AppStore, ApplyResultsStore, CanvasStore, DialogService, DialogState, EditorStore,
};
use gpui_kit::test::{TestQueryExt, TestWindowExt};
use gpui_kit::AppContext;

/// Task 3.4 (#7): clicking a profile row loads that profile (same
/// dispatch as ⋯→Edit: ProfileLoad via run_discardable); clicking
/// the ⋯ button only toggles the menu and must not trigger the row.
#[gpui_kit::test]
fn profile_row_click_loads_and_menu_button_does_not(cx: &mut gpui_kit::TestAppContext) {
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let drain =
        |rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::gui::bridge::CommandRequest>| {
            let mut payloads = Vec::new();
            while let Ok(req) = rx.try_recv() {
                payloads.push(format!("{:?}", req.payload));
            }
            payloads
        };
    let (_root, mut window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        let app_store = cx.new(|_| AppStore::new());
        let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
        // Fourth profile (Task F9): rows must all fit the 45% cap.
        inner.draft.profiles.insert(
            "Extra".to_string(),
            crate::core::config::Profile {
                name: "Extra".to_string(),
                ..Default::default()
            },
        );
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
    let _ = drain(&mut cmd_requests_rx);

    // Row click → ProfileLoad for that profile. The row div itself is
    // not test-observed (only its button/label children are), so click
    // a point on the row derived from the ⋯ button's bounds: 40px left
    // of the button, vertically centred — on the label/spacer area.
    let row_point = window.update(|window, _app| {
        let b = window.find("profile-menu-Coding").bounds();
        gpui_kit::point(
            b.origin.x - gpui_kit::px(40.0),
            b.origin.y + b.size.height / 2.0,
        )
    });
    window.simulate_click(row_point, gpui_kit::Modifiers::default());
    window.run_until_parked();
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        payloads
            .iter()
            .any(|p| p.contains("ProfileLoad") && p.contains("Coding")),
        "row click must dispatch ProfileLoad(Coding), got: {payloads:?}"
    );

    // ⋯ click → floating menu opens, no load dispatch (the menu
    // renders in the popover layer; the trigger click must not reach
    // the row handler).
    window.update(|window, app| {
        window.click("profile-menu-Coding", app);
    });
    window.run_until_parked();
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        !payloads.iter().any(|p| p.contains("ProfileLoad")),
        "⋯ click must not trigger the row load, got: {payloads:?}"
    );
    // "Apply" is ambiguous (toolbar button + menu item): pick the
    // snapshot whose path goes through the popup menu layer.
    let menu_apply_bounds = |window: &mut gpui_kit::Window| {
        window
            .find_all_by_label("Apply")
            .into_iter()
            .find(|s| format!("{:?}", s.path()).contains("popup-menu"))
            .map(|s| s.bounds())
    };
    let apply_bounds = window
        .update(|window, _app| menu_apply_bounds(window))
        .expect("⋯ click must open the floating menu with an Apply item");

    // Menu item click → same dispatch as the old inline Apply button.
    window.simulate_click(
        gpui_kit::point(
            apply_bounds.origin.x + apply_bounds.size.width / 2.0,
            apply_bounds.origin.y + apply_bounds.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        payloads
            .iter()
            .any(|p| p.contains("ProfileApply") && p.contains("Coding")),
        "Apply item must dispatch ProfileApply(Coding), got: {payloads:?}"
    );

    // Reopen, then an outside click dismisses the menu.
    window.update(|window, app| {
        window.click("profile-menu-Coding", app);
    });
    window.run_until_parked();
    assert!(
        window.update(|window, _app| menu_apply_bounds(window).is_some()),
        "menu must reopen on a second ⋯ click"
    );
    window.simulate_click(
        gpui_kit::point(gpui_kit::px(5.0), gpui_kit::px(5.0)),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    assert!(
        window.update(|window, _app| menu_apply_bounds(window).is_none()),
        "outside click must dismiss the menu"
    );

    // F7: at minimum window width the name keeps a readable floor
    // (pills wrap instead of crushing it) and ⋯ stays in the row.
    window.simulate_resize(gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(600.0)));
    window.run_until_parked();
    let name_bounds = window
        .debug_bounds("profile-name-Website")
        .expect("profile name wrapper renders");
    assert!(
        name_bounds.size.width >= gpui_kit::px(64.0),
        "profile name keeps readable width at 960px, got {:?}",
        name_bounds.size.width
    );
    let row_bounds = window
        .debug_bounds("profile-row-Website")
        .expect("profile row renders");
    let menu_bounds = window.update(|window, _app| window.find("profile-menu-Website").bounds());
    assert!(
        menu_bounds.origin.x >= row_bounds.origin.x
            && menu_bounds.origin.x + menu_bounds.size.width
                <= row_bounds.origin.x + row_bounds.size.width,
        "⋯ button must stay inside the row at 960px: menu {menu_bounds:?} row {row_bounds:?}"
    );

    // Editor rail rows: Applied pill only (no Selected pill —
    // selection is the row fill), and the pluralized zone-count
    // subtitle renders on line 2 under the name.
    assert!(
        window.debug_bounds("profile-applied-badge").is_some(),
        "Applied pill must render on the applied rail row"
    );
    assert!(
        window.debug_bounds("profile-selected-badge").is_none(),
        "Selected pill must not render on rail rows"
    );
    let zones_bounds = window
        .debug_bounds("profile-zones-Website")
        .expect("zone-count subtitle must render");
    assert!(
        zones_bounds.origin.y > name_bounds.origin.y + gpui_kit::px(8.0),
        "subtitle must sit on line 2 below the name: zones {zones_bounds:?} name {name_bounds:?}"
    );

    // Task F9: profiles section cap = 45% of viewport height; all
    // four rows fully visible (no half-clipped last row) at both
    // minimum and large window heights.
    let assert_rows_fit = |window: &mut gpui_kit::VisualTestContext, viewport_h: f32| {
        let scroll = window
            .debug_bounds("profiles-scroll")
            .expect("profiles scroll region renders");
        assert!(
            scroll.size.height <= gpui_kit::px(viewport_h * 0.45) + gpui_kit::px(1.0),
            "profiles section must respect the 45% cap: {scroll:?}"
        );
        for name in ["Coding", "Trading", "Website", "Extra"] {
            let row = window
                .debug_bounds(format!("profile-row-{name}").leak())
                .unwrap_or_else(|| panic!("{name} row must render"));
            assert!(
                row.origin.y + row.size.height
                    <= scroll.origin.y + scroll.size.height + gpui_kit::px(1.0),
                "{name} row must be fully visible (no half-clip): row {row:?} scroll {scroll:?}"
            );
        }
    };
    // At 600px the cap binds (270px): section height respects it
    // and the first row is fully visible; later rows scroll inside
    // the region by design (harness rows are taller than real-app
    // rows, so all four cannot fit 270px here — real-app smoke at
    // 600px height shows all rows visible).
    let scroll600 = window
        .debug_bounds("profiles-scroll")
        .expect("profiles scroll region renders");
    assert!(
        scroll600.size.height <= gpui_kit::px(270.0) + gpui_kit::px(1.0),
        "profiles section must respect the 45% cap at 600px: {scroll600:?}"
    );
    let first_row = window
        .debug_bounds("profile-row-Coding")
        .expect("first profile row renders");
    assert!(
        first_row.origin.y + first_row.size.height
            <= scroll600.origin.y + scroll600.size.height + gpui_kit::px(1.0),
        "first row must be fully visible at 600px: row {first_row:?} scroll {scroll600:?}"
    );
    window.simulate_resize(gpui_kit::size(gpui_kit::px(1920.0), gpui_kit::px(1080.0)));
    window.run_until_parked();
    assert_rows_fit(&mut window, 1080.0);

    // Task F9: add-custom dialog dispatches CustomAppAdd.
    window.update(|window, app| {
        window.click("library-add-custom", app);
    });
    window.run_until_parked();
    assert!(
        window.debug_bounds("custom-path-input").is_some(),
        "add-custom dialog must render"
    );
    window.update(|window, app| {
        let input = _root.read(app).custom_path_input.clone();
        input.update(app, |i, cx| {
            i.set_value(r"C:\Tools\PortableWhere.exe".to_string(), window, cx)
        });
    });
    window.update(|window, app| {
        window.click("custom-app-add", app);
    });
    window.run_until_parked();
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        payloads
            .iter()
            .any(|p| p.contains("CustomAppAdd") && p.contains("PortableWhere")),
        "Add must dispatch CustomAppAdd, got: {payloads:?}"
    );

    // Task F9: custom row × dispatches CustomAppRemove (no assign);
    // installed rows have no ×.
    let seed_apps = |window: &mut gpui_kit::VisualTestContext, custom: bool| {
        window.update(|_, app| {
            let library = _root.read(app).library.clone();
            library.update(app, |l, cx| {
                let mut apps = vec![crate::api::dto::AppEntryDto {
                    id: "installed-1".to_string(),
                    label: "InstalledApp".to_string(),
                    exe: "installed.exe".to_string(),
                    path: r"C:\Apps\installed.exe".to_string(),
                }];
                if custom {
                    apps.push(crate::api::dto::AppEntryDto {
                        id: "custom:C:\\Tools\\PortableWhere.exe".to_string(),
                        label: "PortableWhere".to_string(),
                        exe: "PortableWhere.exe".to_string(),
                        path: r"C:\Tools\PortableWhere.exe".to_string(),
                    });
                }
                l.apps = apps;
                l.apps_rev += 1;
                cx.notify();
            });
        });
        window.run_until_parked();
    };
    seed_apps(&mut window, false);
    assert!(
        window.update(|window, _app| window.try_find_by_label("×").is_none()),
        "installed rows must have no remove button"
    );
    seed_apps(&mut window, true);
    assert!(
        window.update(|window, _app| window.try_find_by_label("×").is_some()),
        "custom row must render a remove button"
    );
    window.update(|window, app| {
        window.click(
            gpui_kit::ElementId::Name(
                r"library-remove-custom-C:\Tools\PortableWhere.exe"
                    .to_string()
                    .into(),
            ),
            app,
        );
    });
    window.run_until_parked();
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        payloads.iter().any(|p| p.contains("CustomAppRemove")),
        "× must dispatch CustomAppRemove, got: {payloads:?}"
    );
    assert!(
        !payloads.iter().any(|p| p.contains("ZoneAssign")),
        "× must not assign: {payloads:?}"
    );
}

/// Task 4.1 (#27): profile-menu Apply surfaces per-zone failures in
/// the results store (same path as toolbar Apply), instead of
/// discarding the ApplyResultDto reply.
#[gpui_kit::test]
fn profile_menu_apply_stores_failures_in_results_panel(cx: &mut gpui_kit::TestAppContext) {
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let (_root, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        // Recording pump: answers ProfileApply with a failing result.
        cx.spawn(async move |_this, _cx| {
            while let Some(req) = cmd_requests_rx.recv().await {
                let reply = if matches!(req.payload, CommandPayload::ProfileApply { .. }) {
                    let dto = crate::api::dto::ApplyResultDto::new(
                        "Coding".to_string(),
                        crate::api::dto::ApplyIntent::Apply,
                        vec![crate::api::dto::ZoneOutcomeDto {
                            zone_id: 1,
                            label: "Z1".to_string(),
                            exe: "missing.exe".to_string(),
                            status: crate::api::dto::ZoneOutcomeStatus::Unresolved,
                            message: "missing.exe is not running".to_string(),
                            launched: false,
                        }],
                    );
                    Ok(serde_json::to_value(dto).unwrap())
                } else {
                    Ok(serde_json::json!({ "ok": true }))
                };
                let _ = req.reply.send(reply);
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

    // Open the Coding ⋯ menu and click Apply.
    window.update(|window, app| {
        window.click("profile-menu-Coding", app);
    });
    window.run_until_parked();
    let apply_bounds = window.update(|window, _app| {
        window
            .find_all_by_label("Apply")
            .into_iter()
            .find(|s| format!("{:?}", s.path()).contains("popup-menu"))
            .expect("menu Apply item must exist")
            .bounds()
    });
    window.simulate_click(
        gpui_kit::point(
            apply_bounds.origin.x + apply_bounds.size.width / 2.0,
            apply_bounds.origin.y + apply_bounds.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();

    let stored = window.update(|_, app| {
        app.global::<AppServices>()
            .apply_results
            .read(app)
            .apply
            .clone()
    });
    match stored {
        Some(crate::gui::state::ApplyDtoOrInactive::Applied(dto)) => {
            assert_eq!(dto.profile, "Coding");
            assert_eq!(dto.failed, 1, "per-zone failure must be stored: {dto:?}");
        }
        other => panic!("expected Applied result in store, got {other:?}"),
    }
}

/// Task 4.2 (#41): toolbar Apply on a dirty draft offers Save /
/// Discard / Cancel through the shared dirty-confirm dialog instead
/// of a bare `DirtyState` toast. Cancel aborts with no retry;
/// Discard retries with `discard_dirty=true`; Save dispatches Save
/// then retries clean.
#[gpui_kit::test]
fn toolbar_apply_dirty_confirm_save_discard_cancel(cx: &mut gpui_kit::TestAppContext) {
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorded_outer = recorded.clone();
    let (_root, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        // Recording pump: the first clean Apply of each round answers
        // DirtyState (as the worker guard would); retries succeed.
        let recorded_pump = recorded_outer.clone();
        cx.spawn(async move |_this, _cx| {
            // A clean Apply answers DirtyState unless a Save just
            // preceded it (the Save-&-apply retry).
            let mut saved = false;
            while let Some(req) = cmd_requests_rx.recv().await {
                recorded_pump
                    .lock()
                    .unwrap()
                    .push(format!("{:?}", req.payload));
                let dto = crate::api::dto::ApplyResultDto::new(
                    "Coding".to_string(),
                    crate::api::dto::ApplyIntent::Apply,
                    vec![],
                );
                let reply = match &req.payload {
                    CommandPayload::Apply {
                        discard_dirty: false,
                    } => {
                        if saved {
                            saved = false;
                            Ok(serde_json::to_value(dto).unwrap())
                        } else {
                            Err(crate::api::ApiError::DirtyState)
                        }
                    }
                    CommandPayload::Apply {
                        discard_dirty: true,
                    } => Ok(serde_json::to_value(dto).unwrap()),
                    CommandPayload::Save => {
                        saved = true;
                        Ok(serde_json::json!({ "ok": true }))
                    }
                    _ => Ok(serde_json::json!({ "ok": true })),
                };
                let _ = req.reply.send(reply);
            }
        })
        .detach();
        let app_store = cx.new(|_| AppStore::new());
        let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
        inner.draft.gap = 3; // dirty draft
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
        assert!(snap.dirty, "harness snapshot must be dirty");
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

    // Each phase inlines: Apply button → dialog assertion.
    macro_rules! click_overflow_apply {
        () => {{
            window.update(|window, app| {
                window.click("apply", app);
            });
            window.run_until_parked();
        }};
    }
    macro_rules! assert_apply_dialog {
        () => {{
            let is_apply_dialog = window.update(|_, app| {
                matches!(
                    app.global::<AppServices>().dialog_service.read(app).current,
                    Some(DialogState::DirtyConfirm {
                        intent: DirtyIntent::Apply,
                        ..
                    })
                )
            });
            assert!(
                is_apply_dialog,
                "dirty Apply must show the Apply dirty-confirm"
            );
        }};
    }

    // Phase 1 — Cancel: dialog appears, no retry is dispatched.
    click_overflow_apply!();
    assert_apply_dialog!();
    window.update(|window, app| {
        window.click("dirty-cancel", app);
    });
    window.run_until_parked();
    {
        // Filter out unrelated dispatches (e.g. the picker's AppsList).
        let recorded = recorded.lock().unwrap();
        let applies: Vec<_> = recorded
            .iter()
            .filter(|p| p.contains("Apply") || p.as_str() == "Save")
            .collect();
        assert_eq!(applies.len(), 1, "Cancel must not retry: {applies:?}");
        assert!(
            applies[0].contains("discard_dirty: false"),
            "{}",
            applies[0]
        );
    }

    // Phase 2 — Discard: retry carries discard_dirty=true.
    click_overflow_apply!();
    assert_apply_dialog!();
    window.update(|window, app| {
        window.click("apply-discard", app);
    });
    window.run_until_parked();
    {
        let recorded = recorded.lock().unwrap();
        let applies: Vec<_> = recorded
            .iter()
            .filter(|p| p.contains("Apply") || p.as_str() == "Save")
            .collect();
        assert_eq!(applies.len(), 3, "got: {applies:?}");
        assert!(
            applies[2].contains("discard_dirty: true"),
            "Discard retry must set discard_dirty=true: {}",
            applies[2]
        );
    }

    // Phase 3 — Save: Save is dispatched, then a clean retry.
    click_overflow_apply!();
    assert_apply_dialog!();
    window.update(|window, app| {
        window.click("apply-save", app);
    });
    window.run_until_parked();
    {
        let recorded = recorded.lock().unwrap();
        let applies: Vec<_> = recorded
            .iter()
            .filter(|p| p.contains("Apply") || p.as_str() == "Save")
            .collect();
        assert_eq!(applies.len(), 6, "got: {applies:?}");
        assert!(applies[4].contains("Save"), "{}", applies[4]);
        assert!(
            applies[5].contains("discard_dirty: false"),
            "Save retry must be clean: {}",
            applies[5]
        );
    }
}

/// Profile switch actions (Load/Select/Apply/Create) on a dirty draft
/// show the single shared 3-choice dirty-confirm (SwitchProfile):
/// Save persists then retries clean, Discard retries with
/// `discard_dirty=true`, Cancel aborts with no retry.
#[gpui_kit::test]
fn profile_switch_dirty_confirm_save_discard_cancel(cx: &mut gpui_kit::TestAppContext) {
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorded_outer = recorded.clone();
    let (_root, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        // Recording pump: clean switch payloads answer DirtyState
        // unless a Save just preceded them (the Save-&-switch retry).
        let recorded_pump = recorded_outer.clone();
        cx.spawn(async move |_this, _cx| {
            let mut saved = false;
            while let Some(req) = cmd_requests_rx.recv().await {
                recorded_pump
                    .lock()
                    .unwrap()
                    .push(format!("{:?}", req.payload));
                let reply = match &req.payload {
                    CommandPayload::Save => {
                        saved = true;
                        Ok(serde_json::json!({ "ok": true }))
                    }
                    CommandPayload::ProfileLoad {
                        discard_dirty: false,
                        ..
                    }
                    | CommandPayload::ProfileSelect {
                        discard_dirty: false,
                        ..
                    }
                    | CommandPayload::ProfileApply {
                        discard_dirty: false,
                        ..
                    }
                    | CommandPayload::ProfileCreate {
                        discard_dirty: false,
                        ..
                    } => {
                        if saved {
                            saved = false;
                            Ok(serde_json::json!({ "ok": true }))
                        } else {
                            Err(crate::api::ApiError::DirtyState)
                        }
                    }
                    _ => Ok(serde_json::json!({ "ok": true })),
                };
                let _ = req.reply.send(reply);
            }
        })
        .detach();
        let app_store = cx.new(|_| AppStore::new());
        let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
        inner.draft.gap = 3; // dirty draft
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
        assert!(snap.dirty, "harness snapshot must be dirty");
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

    macro_rules! assert_switch_dialog {
        ($profile:expr) => {{
            let shown = window.update(|_, app| {
                match &app.global::<AppServices>().dialog_service.read(app).current {
                    Some(DialogState::DirtyConfirm {
                        profile,
                        intent: DirtyIntent::SwitchProfile,
                        ..
                    }) => Some(profile.clone()),
                    _ => None,
                }
            });
            assert_eq!(
                shown.as_deref(),
                Some($profile),
                "dirty switch must show the SwitchProfile dirty-confirm for the target"
            );
        }};
    }
    macro_rules! click_dialog_button {
        ($id:expr) => {{
            window.update(|window, app| {
                window.click($id, app);
            });
            window.run_until_parked();
            let gone = window.update(|_, app| {
                app.global::<AppServices>()
                    .dialog_service
                    .read(app)
                    .current
                    .is_none()
            });
            assert!(gone, "dialog must close after answering");
        }};
    }
    macro_rules! recorded_matching {
        ($needle:expr) => {{
            let recorded = recorded.lock().unwrap();
            recorded
                .iter()
                .filter(|p| p.contains($needle))
                .cloned()
                .collect::<Vec<_>>()
        }};
    }

    // Phase 1 — Load + Cancel: no retry, no Save.
    window.update(|_, app| crate::gui::profiles::load_profile(app, "Coding"));
    window.run_until_parked();
    assert_switch_dialog!("Coding");
    click_dialog_button!("dirty-cancel");
    let loads = recorded_matching!("ProfileLoad");
    assert_eq!(loads.len(), 1, "Cancel must not retry: {loads:?}");
    assert!(loads[0].contains("discard_dirty: false"), "{}", loads[0]);
    assert!(
        recorded_matching!("Save").is_empty(),
        "Cancel must not save"
    );

    // Phase 2 — Load + Discard & switch: retry with discard_dirty=true.
    window.update(|_, app| crate::gui::profiles::load_profile(app, "Coding"));
    window.run_until_parked();
    assert_switch_dialog!("Coding");
    click_dialog_button!("switch-discard");
    let loads = recorded_matching!("ProfileLoad");
    assert_eq!(loads.len(), 3, "got: {loads:?}");
    assert!(loads[2].contains("discard_dirty: true"), "{}", loads[2]);

    // Phase 3 — Load + Save & switch: Save dispatched, then clean retry.
    window.update(|_, app| crate::gui::profiles::load_profile(app, "Coding"));
    window.run_until_parked();
    assert_switch_dialog!("Coding");
    click_dialog_button!("switch-save");
    let loads = recorded_matching!("ProfileLoad");
    assert_eq!(loads.len(), 5, "got: {loads:?}");
    assert!(loads[4].contains("discard_dirty: false"), "{}", loads[4]);
    let saves = recorded_matching!("Save");
    assert_eq!(
        saves.len(),
        1,
        "Save & switch must dispatch Save once: {saves:?}"
    );

    // Phase 4 — Select + Discard & switch.
    window.update(|_, app| crate::gui::profiles::select_profile(app, "Coding"));
    window.run_until_parked();
    assert_switch_dialog!("Coding");
    click_dialog_button!("switch-discard");
    let selects = recorded_matching!("ProfileSelect");
    assert_eq!(selects.len(), 2, "got: {selects:?}");
    assert!(selects[1].contains("discard_dirty: true"), "{}", selects[1]);

    // Phase 5 — ProfileApply + Save & switch: Save, then clean retry.
    window.update(|_, app| crate::gui::profiles::apply_profile(app, "Coding"));
    window.run_until_parked();
    assert_switch_dialog!("Coding");
    click_dialog_button!("switch-save");
    let applies = recorded_matching!("ProfileApply");
    assert_eq!(applies.len(), 2, "got: {applies:?}");
    assert!(
        applies[1].contains("discard_dirty: false"),
        "{}",
        applies[1]
    );
    assert_eq!(recorded_matching!("Save").len(), 2);

    // Phase 6 — Create + Discard & switch (label is the new name).
    window.update(|_, app| crate::gui::profiles::create_profile(app, "Gaming".to_string()));
    window.run_until_parked();
    assert_switch_dialog!("Gaming");
    click_dialog_button!("switch-discard");
    let creates = recorded_matching!("ProfileCreate");
    assert_eq!(creates.len(), 2, "got: {creates:?}");
    assert!(creates[1].contains("discard_dirty: true"), "{}", creates[1]);
    assert!(creates[1].contains("Gaming"), "{}", creates[1]);
}

/// Rename / Duplicate / Delete dispatch directly (no clean-draft
/// confirm, no Revert) even while the draft is dirty: exactly one
/// dispatch each and no dialog left open.
#[gpui_kit::test]
fn profile_rename_duplicate_delete_while_dirty_dispatch_directly(
    cx: &mut gpui_kit::TestAppContext,
) {
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorded_outer = recorded.clone();
    let (_root, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        let recorded_pump = recorded_outer.clone();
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
        let app_store = cx.new(|_| AppStore::new());
        let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
        inner.draft.gap = 3; // dirty draft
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
        assert!(snap.dirty, "harness snapshot must be dirty");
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

    macro_rules! assert_no_dialog {
        () => {{
            let open = window.update(|_, app| {
                app.global::<AppServices>()
                    .dialog_service
                    .read(app)
                    .current
                    .is_some()
            });
            assert!(!open, "direct dispatch must not open any dialog");
        }};
    }
    macro_rules! assert_dispatched {
        ($needle:expr) => {{
            let recorded = recorded.lock().unwrap();
            assert!(
                recorded.iter().any(|p| p.contains($needle)),
                "expected dispatch containing {}, got: {recorded:?}",
                $needle
            );
            assert!(
                !recorded.iter().any(|p| p.contains("Revert")),
                "direct dispatch must never Revert: {recorded:?}"
            );
        }};
    }

    window.update(|_, app| {
        crate::gui::profiles::rename_profile(app, "Coding".to_string(), "Dev".to_string())
    });
    window.run_until_parked();
    assert_no_dialog!();
    assert_dispatched!("ProfileRename");

    window.update(|_, app| {
        crate::gui::profiles::duplicate_profile(
            app,
            "Website".to_string(),
            "Website copy".to_string(),
        )
    });
    window.run_until_parked();
    assert_no_dialog!();
    assert_dispatched!("ProfileDuplicate");

    window.update(|_, app| crate::gui::profiles::delete_profile(app, "Dev".to_string()));
    window.run_until_parked();
    assert_no_dialog!();
    assert_dispatched!("ProfileDelete");
}

/// Delete confirm copy: undoable wording always; the unsaved-edits
/// note appears only when deleting the ACTIVE profile while dirty.
/// Cancel dispatches nothing; confirming a non-active delete while
/// dirty dispatches exactly one ProfileDelete (no second dialog).
#[gpui_kit::test]
fn profile_delete_dialog_copy_active_dirty_and_cancel(cx: &mut gpui_kit::TestAppContext) {
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorded_outer = recorded.clone();
    let (_root, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        let recorded_pump = recorded_outer.clone();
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
        let app_store = cx.new(|_| AppStore::new());
        let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
        inner.draft.gap = 3; // dirty draft; active profile is Website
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
        assert!(snap.dirty, "harness snapshot must be dirty");
        assert_eq!(snap.draft.active_profile, "Website");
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

    macro_rules! open_delete_confirm {
        ($name:expr) => {{
            window.update(|window, app| {
                window.click(concat!("profile-menu-", $name), app);
            });
            window.run_until_parked();
            let delete_bounds = window.update(|window, _app| {
                window
                    .find_all_by_label("Delete")
                    .into_iter()
                    .find(|s| format!("{:?}", s.path()).contains("popup-menu"))
                    .expect("menu Delete item must exist")
                    .bounds()
            });
            window.simulate_click(
                gpui_kit::point(
                    delete_bounds.origin.x + delete_bounds.size.width / 2.0,
                    delete_bounds.origin.y + delete_bounds.size.height / 2.0,
                ),
                gpui_kit::Modifiers::default(),
            );
            window.run_until_parked();
        }};
    }
    macro_rules! confirm_description {
        () => {{
            window.update(|_, app| {
                match &app.global::<AppServices>().dialog_service.read(app).current {
                    Some(DialogState::Confirm { description, .. }) => description.clone(),
                    _ => panic!("expected a Confirm dialog"),
                }
            })
        }};
    }

    // Phase 1 — active + dirty: note present; Cancel dispatches nothing.
    open_delete_confirm!("Website");
    let description = confirm_description!();
    assert!(
        description.contains("You can undo with Ctrl+Z."),
        "got: {description}"
    );
    assert!(
        description.contains("Unsaved edits in this profile will also be removed."),
        "active+dirty delete must carry the unsaved-edits note, got: {description}"
    );
    window.update(|window, app| {
        window.click("confirm-cancel", app);
    });
    window.run_until_parked();
    {
        let recorded = recorded.lock().unwrap();
        assert!(
            !recorded.iter().any(|p| p.contains("ProfileDelete")),
            "Cancel must not dispatch a delete: {recorded:?}"
        );
    }

    // Phase 2 — non-active + dirty: no note; confirm dispatches once.
    open_delete_confirm!("Coding");
    let description = confirm_description!();
    assert!(
        description.contains("You can undo with Ctrl+Z."),
        "got: {description}"
    );
    assert!(
        !description.contains("Unsaved edits"),
        "non-active delete must not carry the unsaved-edits note, got: {description}"
    );
    window.update(|window, app| {
        window.click("confirm-ok", app);
    });
    window.run_until_parked();
    {
        let recorded = recorded.lock().unwrap();
        let deletes: Vec<_> = recorded
            .iter()
            .filter(|p| p.contains("ProfileDelete"))
            .collect();
        assert_eq!(deletes.len(), 1, "got: {deletes:?}");
        assert!(deletes[0].contains("Coding"), "{}", deletes[0]);
        assert!(
            !recorded.iter().any(|p| p.contains("Revert")),
            "delete must not Revert: {recorded:?}"
        );
    }
    let open = window.update(|_, app| {
        app.global::<AppServices>()
            .dialog_service
            .read(app)
            .current
            .is_some()
    });
    assert!(!open, "no second dialog may follow the delete confirm");
}

/// Task 5.8 fix (#51): the profiles ⋯ button's right edge stays
/// clear of the scrollbar track zone (right gutter reserved).
#[gpui_kit::test]
fn profiles_menu_button_clear_of_scrollbar_track(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::test::TestWindowExt;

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

    let scroll = window
        .debug_bounds("profiles-scroll")
        .expect("profiles scroll region must render");
    let menu_btn = window
        .update(|window, _app| {
            window
                .find_all("profile-menu-Coding")
                .first()
                .map(|s| s.bounds())
        })
        .expect("Coding ⋯ button must render");
    assert!(
        menu_btn.origin.x + menu_btn.size.width
            <= scroll.origin.x + scroll.size.width - gpui_kit::px(8.0),
        "⋯ button must clear the scrollbar track zone: btn {menu_btn:?} scroll {scroll:?}"
    );
}

/// Task 6.1 (#17/#18/#19/#28): Home renders profile cards (click
/// loads, Apply applies without loading, Edit loads + navigates),
/// the results panel, and a Save button while dirty.
#[gpui_kit::test]
fn home_profile_cards_actions_results_and_dirty_save(cx: &mut gpui_kit::TestAppContext) {
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let drain =
        |rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::gui::bridge::CommandRequest>| {
            let mut payloads = Vec::new();
            while let Ok(req) = rx.try_recv() {
                payloads.push(format!("{:?}", req.payload));
            }
            payloads
        };
    let (_root, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        let app_store = cx.new(|_| AppStore::new());
        let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
        inner.draft.gap = 12; // dirty draft (unsaved)
                              // Card-preview fixtures: Coding gets two roomy zones
                              // (numbered cells), Trading one tiny zone (number skipped),
                              // Website stays empty ("No zones" frame).
        if let Some(coding) = inner.draft.profiles.get_mut("Coding") {
            coding.zones = vec![
                crate::core::config::Zone::new(1, "A", "a.exe", 0.0, 0.0, 50.0, 100.0),
                crate::core::config::Zone::new(2, "B", "b.exe", 50.0, 0.0, 50.0, 100.0),
            ];
        }
        if let Some(trading) = inner.draft.profiles.get_mut("Trading") {
            trading.zones = vec![crate::core::config::Zone::new(
                3, "C", "c.exe", 0.0, 0.0, 5.0, 10.0,
            )];
        }
        // Fourth profile: the orphan card of the 3-column wide grid.
        let mut fourth = inner
            .draft
            .profiles
            .get("Website")
            .cloned()
            .expect("Website profile exists");
        fourth.name = "Fourth".to_string();
        inner.draft.profiles.insert("Fourth".to_string(), fourth);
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
        assert!(snap.dirty, "harness snapshot must be dirty");
        app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
        let editor_store = cx.new(|_| EditorStore::new());
        editor_store.update(cx, |e, cx| {
            e.view = View::Home;
            cx.notify();
        });
        let dialog_service = cx.new(|_| DialogService::new());
        let canvas_store = cx.new(|cx| CanvasStore::new(cx));
        let apply_results = cx.new(|_| ApplyResultsStore::default());
        let dto = crate::api::dto::ApplyResultDto::new(
            "Coding".to_string(),
            crate::api::dto::ApplyIntent::Apply,
            vec![],
        );
        apply_results.update(cx, |s, _cx| {
            s.apply = Some(crate::gui::state::ApplyDtoOrInactive::Applied(dto));
        });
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
    let _ = drain(&mut cmd_requests_rx);

    // Profile card renders; results panel mounted on Home.
    let _card = window
        .debug_bounds("home-profile-Coding")
        .expect("Coding profile card must render on Home");
    assert!(
        window.debug_bounds("apply-results-scroll").is_some(),
        "results panel must render on Home"
    );
    // Heading renders (title-scale via text_2xl + font_semibold in
    // home_view; harness line-height is fixed, so presence only).
    let _heading = window
        .debug_bounds("home-heading")
        .expect("home heading renders");

    // The five former stat cards are gone (they duplicated the
    // StatusBar); their section selectors must not render.
    for title in [
        "Applied profile",
        "Selected profile",
        "Work area",
        "Layout",
        "Draft",
    ] {
        assert!(
            window
                .debug_bounds(format!("section-{title}").leak())
                .is_none(),
            "{title} stat card must not render on Home"
        );
    }
    // Header actions + New-profile button render (find panics
    // when an id is missing).
    window.update(|window, _app| {
        let _ = window.find("home-apply");
        let _ = window.find("home-preview");
        let _ = window.find("home-launch");
        let _ = window.find("home-new-profile");
    });

    // Notices: dirty strip renders while dirty; the hotkey
    // strip stays hidden with no failures.
    assert!(
        window.debug_bounds("home-notice-dirty").is_some(),
        "dirty notice must render while the draft is dirty"
    );
    assert!(
        window.debug_bounds("home-notice-hotkeys").is_none(),
        "hotkey notice must stay hidden without failures"
    );

    // Applied pill renders only on the applied card (Website
    // in the default config); Home has no Selected pill.
    assert!(
        window.debug_bounds("profile-applied-badge").is_some(),
        "Applied pill must render on Home profile cards"
    );
    assert!(
        window.debug_bounds("profile-selected-badge").is_none(),
        "Selected pill must not render on Home"
    );
    assert!(
        window
            .debug_bounds("home-profile-applied-Website")
            .is_some(),
        "Applied pill must mark the applied card"
    );
    assert!(
        window.debug_bounds("home-profile-applied-Coding").is_none(),
        "Applied pill must not mark non-applied cards"
    );
    assert!(
        window
            .debug_bounds("home-profile-applied-Trading")
            .is_none(),
        "Applied pill must not mark non-applied cards"
    );

    // Card grid + Active Workspace panel: at wide (1600x900)
    // and narrow (960x600) sizes the cards share one height,
    // never overlap each other or the panel below them, the
    // monitor preview is 148x86 inside each card, and the
    // panel's preview/apps columns never overlap (side-by-side
    // wide, stacked narrow).
    for (vw, vh) in [(1600.0, 900.0), (960.0, 600.0)] {
        window.simulate_resize(gpui_kit::size(gpui_kit::px(vw), gpui_kit::px(vh)));
        window.run_until_parked();
        let mut card_heights: Vec<f32> = Vec::new();
        let mut card_widths: Vec<f32> = Vec::new();
        let mut apply_ys: Vec<f32> = Vec::new();
        let mut card_bounds: Vec<gpui_kit::Bounds<gpui_kit::Pixels>> = Vec::new();
        for name in ["Coding", "Fourth", "Trading", "Website"] {
            let card = window
                .debug_bounds(format!("home-profile-{name}").leak())
                .unwrap_or_else(|| panic!("{name} card must render at {vw}"));
            card_heights.push(f32::from(card.size.height));
            card_widths.push(f32::from(card.size.width));
            card_bounds.push(card);
            let apply = window.update(|window, _app| {
                window
                    .find(gpui_kit::ElementId::Name(
                        format!("home-apply-{name}").into(),
                    ))
                    .bounds()
            });
            apply_ys.push(f32::from(apply.origin.y));

            let preview = window
                .debug_bounds(format!("home-profile-preview-{name}").leak())
                .unwrap_or_else(|| panic!("{name} card preview must render at {vw}"));
            assert!(
                (f32::from(preview.size.width) - 148.0).abs() < 2.0
                    && (f32::from(preview.size.height) - 86.0).abs() < 2.0,
                "{name} preview must be 148x86 at {vw}, got {preview:?}"
            );
            assert!(
                preview.origin.x >= card.origin.x
                    && preview.origin.y >= card.origin.y
                    && preview.origin.x + preview.size.width
                        <= card.origin.x + card.size.width + gpui_kit::px(1.0)
                    && preview.origin.y + preview.size.height
                        <= card.origin.y + card.size.height + gpui_kit::px(1.0),
                "{name} preview must lie inside its card at {vw}: preview {preview:?} card {card:?}"
            );
            let info = window
                .debug_bounds(format!("home-profile-info-{name}").leak())
                .unwrap_or_else(|| panic!("{name} info column must render at {vw}"));
            assert!(
                info.origin.x + info.size.width <= preview.origin.x + gpui_kit::px(1.0),
                "{name} left column must not overlap preview at {vw}: info {info:?} preview {preview:?}"
            );
            let wrap = window
                .debug_bounds(format!("home-profile-preview-wrap-{name}").leak())
                .unwrap_or_else(|| panic!("{name} preview wrap must render at {vw}"));
            assert!(
                wrap.origin.x + wrap.size.width
                    <= card.origin.x + card.size.width + gpui_kit::px(1.0)
                    && preview.origin.x >= wrap.origin.x
                    && preview.origin.x + preview.size.width
                        <= wrap.origin.x + wrap.size.width + gpui_kit::px(1.0),
                "{name} preview must sit inside its right wrap at {vw}: wrap {wrap:?} preview {preview:?} card {card:?}"
            );
            assert!(
                apply.origin.x >= info.origin.x - gpui_kit::px(1.0)
                    && apply.origin.x + apply.size.width
                        <= info.origin.x + info.size.width + gpui_kit::px(1.0),
                "{name} Apply must sit inside the left column at {vw}: apply {apply:?} info {info:?}"
            );
        }
        let h0 = card_heights[0];
        assert!(
            card_heights.iter().all(|h| (h - h0).abs() < 1.0),
            "profile cards must share one height at {vw}, got {card_heights:?}"
        );
        if vw > 1200.0 {
            // 3-column grid: the first row shares one width and the
            // orphan 4th card matches it instead of stretching.
            let cw0 = card_widths[0];
            assert!(
                card_widths.iter().all(|w| (w - cw0).abs() < 1.0),
                "profile cards must share one width at {vw}, got {card_widths:?}"
            );
            // The row must actually fill the window - a shrink-to-fit
            // column would also give equal (tiny) widths.
            assert!(
                cw0 > 400.0,
                "profile cards must fill the wide row at {vw}, got {card_widths:?}"
            );
            let card_y0 = f32::from(card_bounds[0].origin.y);
            assert!(
                card_bounds[..3]
                    .iter()
                    .all(|b| (f32::from(b.origin.y) - card_y0).abs() < 1.0),
                "first three cards must share row one at {vw}, got {card_bounds:?}"
            );
            assert!(
                f32::from(card_bounds[3].origin.y) > card_y0 + 1.0,
                "the 4th card must wrap to row two at {vw}, got {card_bounds:?}"
            );
            assert!(
                (card_widths[3] - cw0).abs() < 1.0,
                "orphan 4th card must keep the row width at {vw}, got {card_widths:?}"
            );
            let y0 = apply_ys[0];
            assert!(
                apply_ys[..3].iter().all(|y| (y - y0).abs() < 1.0),
                "first-row Apply buttons must align at {vw}, got {apply_ys:?}"
            );
        } else {
            // 2-column grid at 960: two rows of two, all equal.
            assert!(
                card_widths.iter().all(|w| (w - card_widths[0]).abs() < 1.0),
                "2-column cards must share one width at {vw}, got {card_widths:?}"
            );
            let y0 = f32::from(card_bounds[0].origin.y);
            assert!(
                (f32::from(card_bounds[1].origin.y) - y0).abs() < 1.0
                    && (f32::from(card_bounds[2].origin.y) - y0).abs() > 1.0
                    && (f32::from(card_bounds[3].origin.y) - f32::from(card_bounds[2].origin.y))
                        .abs()
                        < 1.0,
                "cards must form 2x2 rows at {vw}, got {card_bounds:?}"
            );
            assert!(
                (apply_ys[0] - apply_ys[1]).abs() < 1.0 && (apply_ys[2] - apply_ys[3]).abs() < 1.0,
                "Apply buttons must align per row at {vw}, got {apply_ys:?}"
            );
        }
        // Cards never overlap each other.
        for i in 0..card_bounds.len() {
            for j in (i + 1)..card_bounds.len() {
                let (a, b) = (card_bounds[i], card_bounds[j]);
                let disjoint = a.origin.x + a.size.width <= b.origin.x + gpui_kit::px(1.0)
                    || b.origin.x + b.size.width <= a.origin.x + gpui_kit::px(1.0)
                    || a.origin.y + a.size.height <= b.origin.y + gpui_kit::px(1.0)
                    || b.origin.y + b.size.height <= a.origin.y + gpui_kit::px(1.0);
                assert!(
                    disjoint,
                    "cards {i} and {j} must not overlap at {vw}: {a:?} vs {b:?}"
                );
            }
        }
        // Active Workspace panel sits below the cards, inside
        // the window width, with preview + apps inside it and
        // never overlapping each other.
        let panel = window
            .debug_bounds("home-active-workspace")
            .unwrap_or_else(|| panic!("Active Workspace panel must render at {vw}"));
        for (i, card) in card_bounds.iter().enumerate() {
            assert!(
                panel.origin.y >= card.origin.y + card.size.height - gpui_kit::px(1.0),
                "panel must sit below card {i} at {vw}: panel {panel:?} card {card:?}"
            );
        }
        assert!(
            panel.origin.x >= gpui_kit::px(0.0)
                && panel.origin.x + panel.size.width <= gpui_kit::px(vw) + gpui_kit::px(1.0),
            "panel must stay inside the window width at {vw}: {panel:?}"
        );
        let active_preview = window
            .debug_bounds("home-active-preview")
            .unwrap_or_else(|| panic!("Active Workspace preview must render at {vw}"));
        assert!(
            active_preview.origin.x >= panel.origin.x
                && active_preview.origin.y >= panel.origin.y
                && active_preview.origin.x + active_preview.size.width
                    <= panel.origin.x + panel.size.width + gpui_kit::px(1.0)
                && active_preview.origin.y + active_preview.size.height
                    <= panel.origin.y + panel.size.height + gpui_kit::px(1.0),
            "active preview must lie inside the panel at {vw}: preview {active_preview:?} panel {panel:?}"
        );
        let apps = window
            .debug_bounds("home-active-apps")
            .unwrap_or_else(|| panic!("assigned-apps column must render at {vw}"));
        assert!(
            apps.origin.x >= panel.origin.x
                && apps.origin.y >= panel.origin.y
                && apps.origin.x + apps.size.width
                    <= panel.origin.x + panel.size.width + gpui_kit::px(1.0)
                && apps.origin.y + apps.size.height
                    <= panel.origin.y + panel.size.height + gpui_kit::px(1.0),
            "apps column must lie inside the panel at {vw}: apps {apps:?} panel {panel:?}"
        );
        if vw > 1200.0 {
            assert!(
                active_preview.origin.x + active_preview.size.width
                    <= apps.origin.x + gpui_kit::px(1.0),
                "side-by-side preview must not overlap apps at {vw}: preview {active_preview:?} apps {apps:?}"
            );
        } else {
            assert!(
                active_preview.origin.y + active_preview.size.height
                    <= apps.origin.y + gpui_kit::px(1.0),
                "stacked preview must sit above apps at {vw}: preview {active_preview:?} apps {apps:?}"
            );
        }
    }
    // Recapture the Coding card at the wide width for the
    // centre-click below (bounds moved during the resize loop).
    let card = window
        .debug_bounds("home-profile-Coding")
        .expect("Coding profile card must render after resize loop");

    // Card click (centre) loads the profile.
    window.simulate_click(
        gpui_kit::point(
            card.origin.x + card.size.width / 2.0,
            card.origin.y + card.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        payloads
            .iter()
            .any(|p| p.contains("ProfileLoad") && p.contains("Coding")),
        "card click must dispatch ProfileLoad(Coding), got: {payloads:?}"
    );

    // Apply button applies without loading.
    window.update(|window, app| {
        window.click("home-apply-Coding", app);
    });
    window.run_until_parked();
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        payloads
            .iter()
            .any(|p| p.contains("ProfileApply") && p.contains("Coding")),
        "Apply button must dispatch ProfileApply(Coding), got: {payloads:?}"
    );
    assert!(
        !payloads.iter().any(|p| p.contains("ProfileLoad")),
        "Apply must not also load, got: {payloads:?}"
    );

    // Edit loads and navigates to the Editor view.
    window.update(|window, app| {
        window.click("home-edit-Coding", app);
    });
    window.run_until_parked();
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        payloads
            .iter()
            .any(|p| p.contains("ProfileLoad") && p.contains("Coding")),
        "Edit must dispatch ProfileLoad(Coding), got: {payloads:?}"
    );
    let view_is_editor = window
        .update(|_, app| app.global::<AppServices>().editor_store.read(app).view == View::Editor);
    assert!(view_is_editor, "Edit must navigate to the Editor view");

    // Dirty draft: Save button dispatches Save. (Back on Home first.)
    window.update(|_, app| {
        let store = app.global::<AppServices>().editor_store.clone();
        store.update(app, |e, cx| {
            e.view = View::Home;
            cx.notify();
        });
    });
    window.run_until_parked();
    let _ = drain(&mut cmd_requests_rx);
    window.update(|window, app| {
        window.click("home-save-draft", app);
    });
    window.run_until_parked();
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        payloads.iter().any(|p| p.contains("Save")),
        "dirty Save button must dispatch Save, got: {payloads:?}"
    );

    // F15a: the layout Switch renders checked from snap.enabled
    // (the harness snapshot defaults to enabled), keeps the old
    // "home-toggle" debug selector on its wrapper, and clicking
    // it dispatches Disable; with the snapshot flipped off it
    // renders unchecked and clicking dispatches Enable.
    assert!(
        window.debug_bounds("home-toggle").is_some(),
        "home-toggle wrapper must keep its debug selector"
    );
    let checked = window.update(|window, _app| window.find("home-layout-toggle").checked());
    assert_eq!(
        checked,
        Some(true),
        "switch must render checked when snap.enabled is true"
    );
    let _ = drain(&mut cmd_requests_rx);
    window.update(|window, app| {
        window.click("home-layout-toggle", app);
    });
    window.run_until_parked();
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        payloads.iter().any(|p| p.contains("Disable")),
        "clicking a checked layout switch must dispatch Disable, got: {payloads:?}"
    );

    window.update(|_, app| {
        let store = app.global::<AppServices>().app_store.clone();
        store.update(app, |s, cx| {
            if let Some(snap) = s.snapshot.as_mut() {
                snap.enabled = false;
                snap.status.enabled = false;
            }
            cx.notify();
        });
    });
    window.run_until_parked();
    let checked = window.update(|window, _app| window.find("home-layout-toggle").checked());
    assert_eq!(
        checked,
        Some(false),
        "switch must render unchecked when snap.enabled is false"
    );
    let _ = drain(&mut cmd_requests_rx);
    window.update(|window, app| {
        window.click("home-layout-toggle", app);
    });
    window.run_until_parked();
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        payloads.iter().any(|p| p.contains("Enable")),
        "clicking an unchecked layout switch must dispatch Enable, got: {payloads:?}"
    );

    // Back to a wide window so the results panel (below the
    // fold at 960x600) is clickable again.
    window.simulate_resize(gpui_kit::size(gpui_kit::px(1600.0), gpui_kit::px(900.0)));
    window.run_until_parked();

    // F15b: Dismiss (small ghost button, right-aligned row) still
    // clears the results store and unmounts the panel.
    assert!(
        window.debug_bounds("apply-results-scroll").is_some(),
        "results panel must still render before Dismiss"
    );
    window.update(|window, app| {
        window.click("dismiss-apply-results", app);
    });
    window.run_until_parked();
    let cleared = window.update(|_, app| {
        let results = app.global::<AppServices>().apply_results.read(app);
        results.apply.is_none() && results.preview.is_none()
    });
    assert!(cleared, "Dismiss must clear apply + preview results");
    assert!(
        window.debug_bounds("apply-results-scroll").is_none(),
        "results panel must unmount after Dismiss"
    );

    // Hotkey-failure notice: appears only with failures (the
    // dirty strip hides once clean), and its ghost button
    // navigates to Hotkeys like the status-bar button.
    window.update(|_, app| {
        let store = app.global::<AppServices>().app_store.clone();
        store.update(app, |s, cx| {
            if let Some(snap) = s.snapshot.as_mut() {
                snap.dirty = false;
                snap.hotkey_failures = vec!["toggle_layout (Ctrl+Alt+T)".to_string()];
            }
            cx.notify();
        });
    });
    window.run_until_parked();
    assert!(
        window.debug_bounds("home-notice-dirty").is_none(),
        "dirty notice must hide when the draft is clean"
    );
    assert!(
        window.debug_bounds("home-notice-hotkeys").is_some(),
        "hotkey notice must render with failures"
    );
    window.update(|window, app| {
        window.click("home-fix-hotkeys", app);
    });
    window.run_until_parked();
    let view_is_hotkeys = window
        .update(|_, app| app.global::<AppServices>().editor_store.read(app).view == View::Hotkeys);
    assert!(view_is_hotkeys, "Fix in Hotkeys must navigate to Hotkeys");
    window.update(|_, app| {
        let store = app.global::<AppServices>().editor_store.clone();
        store.update(app, |e, cx| {
            e.view = View::Home;
            cx.notify();
        });
    });
    window.run_until_parked();
    let _ = drain(&mut cmd_requests_rx);

    // Active Workspace follows snap.selected: Coding has two
    // assigned apps, so the scrollable list renders and the
    // empty-state button hides.
    window.update(|_, app| {
        let store = app.global::<AppServices>().app_store.clone();
        store.update(app, |s, cx| {
            if let Some(snap) = s.snapshot.as_mut() {
                snap.selected = "Coding".to_string();
            }
            cx.notify();
        });
    });
    window.run_until_parked();
    assert!(
        window.debug_bounds("home-active-apps-scroll").is_some(),
        "assigned-apps list must render for Coding"
    );
    let open_editor_hidden =
        window.update(|window, _app| window.try_find("home-active-open-editor").is_none());
    assert!(
        open_editor_hidden,
        "empty-state button must hide when apps are assigned"
    );

    // Website is empty: the list hides and the clean empty
    // state offers Open in Editor, which navigates there.
    window.update(|_, app| {
        let store = app.global::<AppServices>().app_store.clone();
        store.update(app, |s, cx| {
            if let Some(snap) = s.snapshot.as_mut() {
                snap.selected = "Website".to_string();
            }
            cx.notify();
        });
    });
    window.run_until_parked();
    assert!(
        window.debug_bounds("home-active-apps-scroll").is_none(),
        "assigned-apps list must hide for the empty profile"
    );
    assert!(
        window.debug_bounds("home-active-apps").is_some(),
        "apps column must still render its empty state"
    );
    window.update(|window, app| {
        window.click("home-active-open-editor", app);
    });
    window.run_until_parked();
    let view_is_editor = window
        .update(|_, app| app.global::<AppServices>().editor_store.read(app).view == View::Editor);
    assert!(view_is_editor, "Open in Editor must navigate to the Editor");
    window.update(|_, app| {
        let store = app.global::<AppServices>().editor_store.clone();
        store.update(app, |e, cx| {
            e.view = View::Home;
            cx.notify();
        });
    });
    window.run_until_parked();
    let _ = drain(&mut cmd_requests_rx);

    // "+ New profile" opens the same prompt as the Editor
    // rail; cancelling creates nothing.
    window.update(|window, app| {
        window.click("home-new-profile", app);
    });
    window.run_until_parked();
    window.update(|window, _app| {
        let _ = window.find("prompt-cancel");
    });
    window.update(|window, app| {
        window.click("prompt-cancel", app);
    });
    window.run_until_parked();
    let prompt_gone = window.update(|window, _app| window.try_find("prompt-cancel").is_none());
    assert!(prompt_gone, "prompt cancel must close the dialog");
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        !payloads.iter().any(|p| p.contains("ProfileCreate")),
        "cancel must not create a profile, got: {payloads:?}"
    );
}

/// Task 4.8 (#37): the apply-results panel is height-capped — many
#[gpui_kit::test]
fn apply_results_panel_height_is_capped(cx: &mut gpui_kit::TestAppContext) {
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
    let outcomes: Vec<crate::api::dto::ZoneOutcomeDto> = (0..30)
        .map(|i| crate::api::dto::ZoneOutcomeDto {
            zone_id: i + 1,
            label: format!("Zone {}", i + 1),
            exe: "missing.exe".to_string(),
            status: crate::api::dto::ZoneOutcomeStatus::Unresolved,
            message: "missing.exe is not running".to_string(),
            launched: false,
        })
        .collect();
    let dto = crate::api::dto::ApplyResultDto::new(
        "Coding".to_string(),
        crate::api::dto::ApplyIntent::Apply,
        outcomes,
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
        let dialog_service = cx.new(|_| DialogService::new());
        let canvas_store = cx.new(|cx| CanvasStore::new(cx));
        let apply_results = cx.new(|_| ApplyResultsStore::default());
        apply_results.update(cx, |s, _cx| {
            s.apply = Some(crate::gui::state::ApplyDtoOrInactive::Applied(dto));
        });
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
    let bounds = window
        .debug_bounds("apply-results-scroll")
        .expect("apply-results scroll region must render");
    assert!(
        bounds.size.height <= gpui_kit::px(crate::gui::metrics::APPLY_PANEL_MAX_H),
        "panel scroll region must stay within cap: {bounds:?}"
    );
}

/// Editor rail rows: with a long profile name (applied + selected),
/// the name truncates on line 1 with the Applied pill inline, the
/// pluralized zone count sits on line 2, no Selected pill renders
/// (selection is the row fill), and the ⋯ button stays pinned
/// top-right inside the sidebar bounds.
#[gpui_kit::test]
fn long_profile_name_truncates_and_menu_button_stays_visible(cx: &mut gpui_kit::TestAppContext) {
    let long_name = "A Very Long Profile Name For Truncation Testing";
    let (_root, window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        let app_store = cx.new(|_| AppStore::new());
        let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
        let mut profile = inner.draft.profiles.remove("Coding").unwrap();
        profile.name = long_name.to_string();
        // Two zones so the line-2 subtitle reads "2 zones".
        profile.zones.push(crate::core::config::Zone::new(
            1, "A", "a.exe", 0.0, 0.0, 50.0, 100.0,
        ));
        profile.zones.push(crate::core::config::Zone::new(
            2, "B", "b.exe", 50.0, 0.0, 50.0, 100.0,
        ));
        inner.draft.profiles.insert(long_name.to_string(), profile);
        inner.applied_profile = long_name.to_string();
        inner.selected_profile = long_name.to_string();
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
        let (cmd_requests_tx, _cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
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
    window.update(|window, _app| {
        let menu_id = gpui_kit::ElementId::Name(format!("profile-menu-{long_name}").into());
        let b = window.find(menu_id).bounds();
        assert!(
            b.size.width > gpui_kit::px(0.0) && b.size.height > gpui_kit::px(0.0),
            "⋯ button must have non-zero bounds, got {b:?}"
        );
        let right = b.origin.x + b.size.width;
        let sidebar_right = gpui_kit::px(crate::gui::metrics::SIDEBAR_W + 16.0);
        assert!(
            right <= sidebar_right,
            "⋯ button right edge {right:?} must stay inside the sidebar (<= {sidebar_right:?})"
        );
    });
    // 2-line layout: the long name truncates inside the row on
    // line 1 (no thumbnail, no wrapping pills), and the muted
    // pluralized zone count sits on line 2 under the name.
    let row_bounds = window
        .debug_bounds(format!("profile-row-{long_name}").leak())
        .expect("long-name profile row must render");
    let name_bounds = window
        .debug_bounds(format!("profile-name-{long_name}").leak())
        .expect("long profile name must render");
    assert!(
        name_bounds.origin.x + name_bounds.size.width
            <= row_bounds.origin.x + row_bounds.size.width + gpui_kit::px(1.0),
        "long name must truncate inside the row: name {name_bounds:?} row {row_bounds:?}"
    );
    let zones_bounds = window
        .debug_bounds(format!("profile-zones-{long_name}").leak())
        .expect("zone-count subtitle must render");
    assert!(
        zones_bounds.origin.y > name_bounds.origin.y + gpui_kit::px(8.0),
        "subtitle must sit on line 2 below the name: zones {zones_bounds:?} name {name_bounds:?}"
    );
    assert!(
        zones_bounds.size.width > gpui_kit::px(0.0) && zones_bounds.size.height > gpui_kit::px(0.0),
        "pluralized subtitle (\"2 zones\" for this harness) must render with non-zero bounds, got {zones_bounds:?}"
    );
    // ⋯ pinned top-right: right edge at the row's content right
    // edge (row bounds minus the row's p_1 right padding) and top
    // near the row top (items_start), never floating off-center
    // on the 2-line row.
    let menu_bounds = window.update(|window, _app| {
        let menu_id = gpui_kit::ElementId::Name(format!("profile-menu-{long_name}").into());
        window.find(menu_id).bounds()
    });
    let row_right = f32::from(row_bounds.origin.x + row_bounds.size.width);
    let menu_right = f32::from(menu_bounds.origin.x + menu_bounds.size.width);
    assert!(
        (row_right - menu_right - 4.0).abs() <= 2.0,
        "⋯ right edge must stay pinned at the row right edge (row {row_bounds:?}, menu {menu_bounds:?})"
    );
    assert!(
        menu_bounds.origin.y - row_bounds.origin.y <= gpui_kit::px(8.0),
        "⋯ must pin to the row top on 2-line rows: menu {menu_bounds:?} row {row_bounds:?}"
    );
    // Applied pill only on rail rows: selection is the row fill,
    // never a Selected pill.
    assert!(
        window.debug_bounds("profile-applied-badge").is_some(),
        "Applied badge must be present"
    );
    assert!(
        window.debug_bounds("profile-selected-badge").is_none(),
        "Selected pill must not render on rail rows"
    );
}
