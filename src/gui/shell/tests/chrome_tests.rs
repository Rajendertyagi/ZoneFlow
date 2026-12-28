// Explicit imports only (see `tests/mod.rs`).
use crate::core::contracts::ui::View;
use crate::gui::services::AppServices;
use crate::gui::shell::RootView;
use crate::gui::state::{AppStore, ApplyResultsStore, CanvasStore, DialogService, EditorStore};
use gpui_kit::test::{TestQueryExt, TestWindowExt};
use gpui_kit::AppContext;

/// Task 3.3: keyboard actions are focus-independent (ctrl-z works
/// with focus on a toolbar button, not only the canvas), Editor-gated
/// (arrows do nothing in Settings), selection-gated (Delete with no
/// selection is a no-op), and never hijack text-field undo (ctrl-z
/// while the library search input is focused goes to the Input).
#[gpui_kit::test]
fn keyboard_actions_focus_independence_and_guards(cx: &mut gpui_kit::TestAppContext) {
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
        crate::gui::bind_editor_keys(cx, &crate::core::config::default_app_shortcuts());
        let app_store = cx.new(|_| AppStore::new());
        // Snapshot with undo available.
        let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
        inner.draft.gap = 12;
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

    // Phase 1: focus a toolbar button (not the canvas), then ctrl-z
    // must still dispatch Undo.
    window.update(|window, app| {
        window.click("save", app);
        let canvas_focus = app
            .global::<AppServices>()
            .canvas_store
            .read(app)
            .focus
            .clone();
        let focused = window.focused(app);
        assert!(
            focused.is_some() && focused.as_ref() != Some(&canvas_focus),
            "precondition: focus must be off the canvas (on the button)"
        );
    });
    window.simulate_keystrokes("ctrl-z");
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        payloads.iter().any(|p| p.contains("Undo")),
        "ctrl-z with button focus must dispatch Undo, got: {payloads:?}"
    );

    // Phase 2: Settings view — arrows and ctrl-z do nothing.
    window.update(|_, app| {
        let editor = app.global::<AppServices>().editor_store.clone();
        editor.update(app, |e, cx| {
            e.view = View::Settings;
            cx.notify();
        });
    });
    window.simulate_keystrokes("right");
    window.simulate_keystrokes("ctrl-z");
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        payloads.is_empty(),
        "Settings view must not dispatch editor actions, got: {payloads:?}"
    );

    // Phase 3: Editor view, no zone selected — Delete is a no-op.
    window.update(|_, app| {
        let editor = app.global::<AppServices>().editor_store.clone();
        editor.update(app, |e, cx| {
            e.view = View::Editor;
            cx.notify();
        });
    });
    window.simulate_keystrokes("delete");
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        payloads.is_empty(),
        "Delete with no selection must not dispatch, got: {payloads:?}"
    );

    // Phase 4: ctrl-z while the library search input is focused goes
    // to the Input's own undo, never to the worker Undo command.
    window.update(|window, app| {
        let root = _root.clone();
        let query = root.read(app).library.read(app).query.clone();
        query.update(app, |i, cx| i.focus(window, cx));
    });
    window.simulate_input("z");
    let typed = window.update(|_, app| {
        _root
            .read(app)
            .library
            .read(app)
            .query
            .read(app)
            .value()
            .to_string()
    });
    assert!(
        typed.contains('z'),
        "precondition: search input must be focused and accept text, got {typed:?}"
    );
    let _ = drain(&mut cmd_requests_rx);
    window.simulate_keystrokes("ctrl-z");
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        !payloads.iter().any(|p| p.contains("Undo")),
        "ctrl-z in a text input must not dispatch worker Undo, got: {payloads:?}"
    );
}

/// Tasks 4.3-A (#42) + 4.3-D (#45): failures must surface as toasts,
/// not silent no-ops — `refresh_state` on a dead command channel,
/// and a pre-snapshot toolbar Add click (no snapshot in the store).
#[gpui_kit::test]
fn refresh_and_add_failures_toast_instead_of_silent_noop(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::component::WindowExt;
    let (cmd_requests_tx, cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    drop(cmd_requests_rx); // dead channel: every send fails
    let (_root, mut window) = cx.add_window_view(move |window, cx| {
        gpui_kit::init(cx);
        let app_store = cx.new(|_| AppStore::new()); // snapshot stays None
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
        // Mirror production (`gpui_kit::open_window`): the component
        // Root owns the notification state `push_error` writes to.
        gpui_kit::component::Root::new(root_view, window, cx)
    });
    window.run_until_parked();
    // Register the real test-window handle for push_error (handles
    // captured from inside the build closure are not the test
    // window's registered handle).
    let test_handle = gpui_kit::VisualContext::window_handle(&*window);
    window.update(|_, app| {
        app.global_mut::<AppServices>().window_handle = Some(test_handle);
    });
    let notification_count = |window: &mut gpui_kit::VisualTestContext| {
        window.update(|window, app| window.notifications(app).len())
    };
    let baseline = notification_count(&mut window);

    // Actions run at App level (cx.update), not inside a window
    // update: gpui takes the window out of its map while updating
    // it, so the handle-based push_error would fail nested.
    window.cx.update(|app| {
        crate::gui::commands::push_error(app, "probe");
    });
    assert_eq!(
        notification_count(&mut window),
        baseline + 1,
        "probe notification must land"
    );

    // D: pre-snapshot Add click toasts instead of silently no-oping
    // (real button dispatch, exercising the deferred push path).
    window.update(|window, app| {
        window.click("add-zone", app);
    });
    window.run_until_parked();
    assert_eq!(
        notification_count(&mut window),
        baseline + 2,
        "pre-snapshot Add must toast"
    );

    // A: refresh_state against the dead channel toasts its failure.
    window.cx.update(|app| {
        crate::gui::commands::refresh_state(app);
    });
    window.run_until_parked();
    assert_eq!(
        notification_count(&mut window),
        baseline + 3,
        "failed refresh must toast"
    );
}

/// Task 4.7 (#36): Console tab renders many log lines inside its
/// bounded scroll region (Refresh header stays reachable).
#[gpui_kit::test]
fn console_tab_renders_many_logs_in_bounded_region(cx: &mut gpui_kit::TestAppContext) {
    let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
    for i in 0..50 {
        inner.log("info", format!("line {i}"));
    }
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
    assert_eq!(snap.logs.len(), 50);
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

    // No zone selected: Console renders directly (no tab bar,
    // Task F7). Confirm the log region renders (header + Refresh
    // reachable) with 50 lines present.
    window.run_until_parked();
    let refresh = window.update(|window, _app| {
        window
            .find_all_by_label("Refresh")
            .first()
            .map(|s| s.bounds())
    });
    let refresh_bounds = refresh.expect("Console Refresh button must render");
    let viewport = window.update(|window, _app| window.viewport_size());
    assert!(
        refresh_bounds.origin.y < viewport.height,
        "Refresh header must stay inside the viewport: {refresh_bounds:?} vs {viewport:?}"
    );
}

/// Task 7.2 (#49/#50): no "Connected" anywhere; the status bar shows
/// Applied/Selected/Layout/Draft/Work area/Zones segments, the
/// hotkey-failures segment only when failures exist (click →
/// Hotkeys), the last notification mirrored as the message segment,
/// and a Lost segment when the connection drops. Task F13c: the
/// segments now live in the gpui-kit `StatusBar` (left region,
/// message in the right region, failures as a ghost xsmall
/// button); selectors, texts, and order are unchanged.
#[gpui_kit::test]
fn status_bar_segments_message_and_lost(cx: &mut gpui_kit::TestAppContext) {
    let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
    // Applied/Selected differ from the draft's active profile
    // (Website, 3 zones): Coding (applied) has 2 zones, so the
    // Zones segment must show 2, not snap.zones.len() (3).
    if let Some(website) = inner.draft.profiles.get_mut("Website") {
        website.zones = vec![
            crate::core::config::Zone::new(1, "W1", "w1.exe", 0.0, 0.0, 34.0, 100.0),
            crate::core::config::Zone::new(2, "W2", "w2.exe", 34.0, 0.0, 33.0, 100.0),
            crate::core::config::Zone::new(3, "W3", "w3.exe", 67.0, 0.0, 33.0, 100.0),
        ];
    }
    if let Some(coding) = inner.draft.profiles.get_mut("Coding") {
        coding.zones = vec![
            crate::core::config::Zone::new(1, "C1", "c1.exe", 0.0, 0.0, 50.0, 100.0),
            crate::core::config::Zone::new(2, "C2", "c2.exe", 50.0, 0.0, 50.0, 100.0),
        ];
    }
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
    assert_eq!(snap.zones.len(), 3, "draft active profile is Website");
    assert_eq!(snap.draft.active_profile, "Website");
    snap.applied = "Coding".to_string();
    snap.status.applied = "Coding".to_string();
    snap.selected = "Other".to_string();
    snap.enabled = true;
    snap.dirty = false;
    snap.status.work_area = crate::api::dto::RectDto {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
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
    // Pre-snapshot: Connecting… only, no Connected anywhere.
    assert!(
        window.debug_bounds("status-connecting").is_some(),
        "pre-snapshot shows Connecting segment"
    );
    assert!(
        window.update(|window, _app| window
            .elements()
            .iter()
            .any(|e| e.value() == Some("Connecting…") || e.label() == Some("Connecting…"))),
        "pre-snapshot Connecting segment keeps its text"
    );
    assert!(
        window.update(|window, _app| window.try_find_by_label("Connected").is_none()),
        "header/status must not show Connected"
    );

    // Snapshot lands: full segment row, no failures/message yet.
    window.update(|_, app| {
        let store = app.global::<AppServices>().app_store.clone();
        store.update(app, |s, cx| {
            s.snapshot = Some(snap.clone());
            cx.notify();
        });
    });
    window.run_until_parked();
    for selector in [
        "status-applied",
        "status-selected",
        "status-layout",
        "status-draft",
        "status-work-area",
        "status-zones",
    ] {
        assert!(
            window.debug_bounds(selector).is_some(),
            "{selector} segment must render"
        );
    }
    assert!(
        window.debug_bounds("status-hotkey-failures").is_none(),
        "failures segment hidden at zero failures"
    );
    assert!(
        window.debug_bounds("status-message").is_none(),
        "no message segment before any notification"
    );
    // Task F13c: segment texts survive the move into the
    // gpui-kit StatusBar left region verbatim. Asserted via
    // painted-text snapshots matched against each segment's
    // debug bounds: the labeled segments share one `Label::new`
    // call-site id, so their accessibility registrations
    // collide and cannot be told apart by value.
    let expected_segments: Vec<(&str, String)> = vec![
        ("status-applied", "Applied: Coding".to_string()),
        ("status-selected", "Selected: Other".to_string()),
        ("status-layout", "Layout: Enabled".to_string()),
        ("status-draft", "Draft: Saved".to_string()),
        ("status-work-area", "Work area: 1920×1040".to_string()),
        // Applied profile (Coding, 2 zones), not the draft's
        // active profile (Website, snap.zones.len() == 3).
        ("status-zones", "Zones: 2".to_string()),
    ];
    for (selector, label) in &expected_segments {
        let seg = window
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} segment must render"));
        let inside = window.update(|window, _app| {
            gpui_kit::base::test_support::texts(window).iter().any(|t| {
                t.text() == label.as_str()
                    && t.bounds().origin.x >= seg.origin.x
                    && t.bounds().origin.x < seg.origin.x + seg.size.width
                    && t.bounds().origin.y >= seg.origin.y
                    && t.bounds().origin.y < seg.origin.y + seg.size.height
            })
        });
        assert!(inside, "{label} segment text must paint inside {selector}");
    }

    // push_error mirrors into the message segment.
    window.update(|_, app| crate::gui::commands::push_error(app, "boom"));
    window.run_until_parked();
    assert!(
        window.debug_bounds("status-message").is_some(),
        "push_error must surface in the status message segment"
    );
    assert!(
        window.update(|window, _app| window
            .elements()
            .iter()
            .any(|e| e.value() == Some("boom") || e.label() == Some("boom"))),
        "message segment keeps the notification text"
    );

    // Failures appear and navigate to Hotkeys on click.
    window.update(|_, app| {
        let store = app.global::<AppServices>().app_store.clone();
        store.update(app, |s, cx| {
            if let Some(snap) = s.snapshot.as_mut() {
                snap.hotkey_failures = vec!["Ctrl+Q (bad binding)".to_string()];
            }
            cx.notify();
        });
    });
    window.run_until_parked();
    let failures = window
        .debug_bounds("status-hotkey-failures")
        .expect("failures segment renders when failures exist");
    assert!(
        window.update(|window, _app| window.elements().iter().any(|e| {
            e.value() == Some("Hotkey failures: 1") || e.label() == Some("Hotkey failures: 1")
        })),
        "failures button keeps its text"
    );
    // Task F13c: segment order in the StatusBar matches the
    // former hand-rolled row, message segment last.
    let mut prev_x: Option<gpui_kit::Pixels> = None;
    for selector in [
        "status-applied",
        "status-selected",
        "status-layout",
        "status-draft",
        "status-work-area",
        "status-zones",
        "status-hotkey-failures",
        "status-message",
    ] {
        let bounds = window
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} segment must render"));
        if let Some(prev) = prev_x {
            assert!(
                bounds.origin.x > prev,
                "{selector} must follow the previous segment in the StatusBar"
            );
        }
        prev_x = Some(bounds.origin.x);
    }
    // Mirror nav semantics: leaving for Hotkeys dismisses the wizard.
    window.update(|_, app| {
        let editor = app.global::<AppServices>().editor_store.clone();
        editor.update(app, |e, cx| {
            e.wizard_open = true;
            cx.notify();
        });
    });
    window.run_until_parked();
    window.simulate_click(
        gpui_kit::point(
            failures.origin.x + failures.size.width / 2.0,
            failures.origin.y + failures.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    let view = window.update(|_, app| app.global::<AppServices>().editor_store.read(app).view);
    assert_eq!(view, View::Hotkeys, "failures segment navigates to Hotkeys");
    let wizard_open = window.update(|_, app| {
        app.global::<AppServices>()
            .editor_store
            .read(app)
            .wizard_open
    });
    assert!(
        !wizard_open,
        "failures segment must clear wizard_open like nav does"
    );

    // Lost connection surfaces its segment.
    window.update(|_, app| {
        let store = app.global::<AppServices>().app_store.clone();
        store.update(app, |s, cx| s.set_lost(cx));
    });
    window.run_until_parked();
    assert!(
        window.debug_bounds("status-connection-lost").is_some(),
        "Lost must show the connection-lost segment"
    );

    // Long profile names truncate instead of crowding out the
    // message segment (Task 7.3): Applied segment stays capped.
    window.update(|_, app| {
        let store = app.global::<AppServices>().app_store.clone();
        store.update(app, |s, cx| {
            if let Some(snap) = s.snapshot.as_mut() {
                snap.applied = "A".repeat(80);
                snap.selected = "B".repeat(80);
            }
            cx.notify();
        });
    });
    window.run_until_parked();
    let applied = window
        .debug_bounds("status-applied")
        .expect("applied segment renders");
    assert!(
        applied.size.width <= gpui_kit::px(180.0),
        "long applied name must truncate to the segment cap, got {:?}",
        applied.size.width
    );
    let message = window
        .debug_bounds("status-message")
        .expect("message segment keeps its flex space");
    assert!(
        message.size.width > gpui_kit::px(0.0),
        "message segment must retain width beside capped segments"
    );

    // Task F13c: a long trailing message truncates inside the
    // StatusBar instead of overflowing the window width.
    let long_message = "x".repeat(120);
    window.update(|_, app| crate::gui::commands::push_error(app, &long_message));
    window.run_until_parked();
    let message = window
        .debug_bounds("status-message")
        .expect("long message segment renders");
    let viewport_w = window.update(|window, _app| window.viewport_size().width);
    assert!(
        message.size.width > gpui_kit::px(0.0),
        "long message segment must retain width"
    );
    assert!(
        message.origin.x + message.size.width <= viewport_w + gpui_kit::px(1.0),
        "long message must truncate within the bar, got {message:?} viewport {viewport_w:?}"
    );
}

/// Task 7.4 (#52): custom caption bar — Minimize/Maximize/Close
/// buttons present, Min/Max clicks are safe no-ops in the harness,
/// and Close routes through the should-close veto flow (dirty
/// draft + Ask → Close dialog, window survives).
#[gpui_kit::test]
fn caption_bar_buttons_and_close_flow(cx: &mut gpui_kit::TestAppContext) {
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
    snap.dirty = true;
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
    window.run_until_parked();

    assert!(
        window.debug_bounds("caption-drag").is_some(),
        "drag region must render"
    );
    for selector in ["caption-minimize", "caption-maximize", "caption-close"] {
        assert!(
            window.debug_bounds(selector).is_some(),
            "caption button {selector} must render"
        );
    }

    // Minimize/Maximize clicks cannot run in the harness: the
    // pinned test platform's minimize()/zoom() are
    // `unimplemented!()` (platform/test/window.rs:536-542), so
    // presence is asserted above and real clicks are Phase 8.
    // The drag region itself accepts clicks harmlessly.
    let drag = window
        .debug_bounds("caption-drag")
        .expect("drag region must render");
    window.simulate_click(
        gpui_kit::point(
            drag.origin.x + drag.size.width / 2.0,
            drag.origin.y + drag.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    assert!(
        window.debug_bounds("caption-drag").is_some(),
        "drag-region click must not tear down the window"
    );

    // Close routes through handle_should_close: dirty + Ask shows
    // the Close dialog and the window survives (veto).
    let close_bounds = window
        .debug_bounds("caption-close")
        .expect("Close button must render");
    window.simulate_click(
        gpui_kit::point(
            close_bounds.origin.x + close_bounds.size.width / 2.0,
            close_bounds.origin.y + close_bounds.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    let has_open = window.update(|_, app| {
        app.global::<AppServices>()
            .dialog_service
            .read(app)
            .has_open()
    });
    assert!(
        has_open,
        "caption Close must open the Close dialog (veto flow)"
    );
    assert!(
        window.debug_bounds("caption-drag").is_some(),
        "window must survive the vetoed close"
    );
}

/// Task 7.5 (#55): caption TabBar navigation mirrors the former
/// nav buttons — click sets the view and clears wizard_open;
/// programmatic view changes re-derive the selected tab.
#[gpui_kit::test]
fn caption_tabs_navigate_views(cx: &mut gpui_kit::TestAppContext) {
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
    window.run_until_parked();

    let editor_bounds = window
        .debug_bounds("nav-tab-editor")
        .expect("Editor tab must render");
    window.simulate_click(
        gpui_kit::point(
            editor_bounds.origin.x + editor_bounds.size.width / 2.0,
            editor_bounds.origin.y + editor_bounds.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    assert_eq!(
        window.update(|_, app| app.global::<AppServices>().editor_store.read(app).view),
        View::Editor,
        "Editor tab navigates"
    );

    // Seed the wizard open, then navigate: wizard must clear.
    window.update(|_, app| {
        let editor = app.global::<AppServices>().editor_store.clone();
        editor.update(app, |e, cx| {
            e.wizard_open = true;
            cx.notify();
        });
    });
    window.run_until_parked();
    let hotkeys_bounds = window
        .debug_bounds("nav-tab-hotkeys")
        .expect("Hotkeys tab must render");
    window.simulate_click(
        gpui_kit::point(
            hotkeys_bounds.origin.x + hotkeys_bounds.size.width / 2.0,
            hotkeys_bounds.origin.y + hotkeys_bounds.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    assert_eq!(
        window.update(|_, app| app.global::<AppServices>().editor_store.read(app).view),
        View::Hotkeys,
        "Hotkeys tab navigates"
    );
    let wizard_open = window.update(|_, app| {
        app.global::<AppServices>()
            .editor_store
            .read(app)
            .wizard_open
    });
    assert!(!wizard_open, "tab navigation must clear wizard_open");

    // Programmatic view change: tabs re-render with the new
    // selection derived from the store (selected_index is computed
    // from `view` every render; the harness cannot read the pill
    // paint back, so this asserts the render smoke).
    window.update(|_, app| {
        let editor = app.global::<AppServices>().editor_store.clone();
        editor.update(app, |e, cx| {
            e.view = View::Settings;
            cx.notify();
        });
    });
    window.run_until_parked();
    assert_eq!(
        window.update(|_, app| app.global::<AppServices>().editor_store.read(app).view),
        View::Settings
    );
    assert!(
        window.debug_bounds("nav-tab-settings").is_some(),
        "Settings tab still renders after programmatic switch"
    );
}

/// F1 regression: with apps loaded, the library body and first row
/// must have real height inside the sidebar at realistic window
/// sizes (pre-fix: body 0px, row missing — block wrapper ignored
/// the entity root's flex_1).
#[gpui_kit::test]
fn library_rows_visible_at_realistic_sizes(cx: &mut gpui_kit::TestAppContext) {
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
                let payload = format!("{:?}", req.payload);
                let reply = if payload.contains("AppsList") {
                    serde_json::json!([
                        {"id": "app1", "label": "Alpha", "exe": "alpha.exe", "path": "C:\\Alpha\\alpha.exe"},
                        {"id": "app2", "label": "Beta", "exe": "beta.exe", "path": "C:\\Beta\\beta.exe"},
                        {"id": "app3", "label": "Gamma", "exe": "gamma.exe", "path": "C:\\Gamma\\gamma.exe"},
                        {"id": "app4", "label": "Delta", "exe": "delta.exe", "path": "C:\\Delta\\delta.exe"},
                        {"id": "app5", "label": "Epsilon", "exe": "epsilon.exe", "path": "C:\\Epsilon\\epsilon.exe"}
                    ])
                } else {
                    serde_json::json!({ "ok": true })
                };
                let _ = req.reply.send(Ok(reply));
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
    window.run_until_parked();
    for (w, h) in [(1920.0, 1080.0), (960.0, 600.0)] {
        window.simulate_resize(gpui_kit::size(gpui_kit::px(w), gpui_kit::px(h)));
        window.run_until_parked();
        let sidebar = window
            .debug_bounds("editor-sidebar")
            .expect("sidebar renders");
        let body = window
            .debug_bounds("library-body")
            .expect("library body renders");
        assert!(
            body.size.height > gpui_kit::px(0.0),
            "library body must have height at {w}x{h}, got {:?}",
            body.size.height
        );
        let row = window
            .debug_bounds("library-row-app1")
            .expect("first app row renders");
        assert!(
            row.size.height >= gpui_kit::px(34.0),
            "first row full height at {w}x{h}, got {:?}",
            row.size.height
        );
        assert!(
            row.origin.y >= sidebar.origin.y
                && row.origin.y + row.size.height <= sidebar.origin.y + sidebar.size.height,
            "first row within sidebar bounds at {w}x{h}"
        );
    }
}

/// F1 regression (empty case): "No applications found." must have
/// visible bounds inside the library root.
#[gpui_kit::test]
fn library_empty_state_visible(cx: &mut gpui_kit::TestAppContext) {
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
                let payload = format!("{:?}", req.payload);
                let reply = if payload.contains("AppsList") {
                    serde_json::json!([])
                } else {
                    serde_json::json!({ "ok": true })
                };
                let _ = req.reply.send(Ok(reply));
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
    window.run_until_parked();
    window.simulate_resize(gpui_kit::size(gpui_kit::px(1920.0), gpui_kit::px(1080.0)));
    window.run_until_parked();
    let root = window
        .debug_bounds("library-root")
        .expect("library root renders");
    let empty = window
        .debug_bounds("library-empty")
        .expect("empty label renders");
    assert!(
        empty.size.height > gpui_kit::px(0.0),
        "empty label must have height, got {:?}",
        empty.size.height
    );
    assert!(
        empty.origin.y >= root.origin.y
            && empty.origin.y + empty.size.height <= root.origin.y + root.size.height,
        "empty label within library root bounds"
    );
}
