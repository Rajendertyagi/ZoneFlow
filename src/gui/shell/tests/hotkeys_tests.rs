// Explicit imports only (see `tests/mod.rs`).
use crate::core::contracts::ui::View;
use crate::gui::services::AppServices;
use crate::gui::shell::RootView;
use crate::gui::state::{AppStore, ApplyResultsStore, CanvasStore, DialogService, EditorStore};
use gpui_kit::test::{TestQueryExt, TestWindowExt};
use gpui_kit::AppContext;

/// Task 5.10 (#54): changing the snapshot's app_shortcuts rebinds
/// live — the old keystroke stops firing, the new one fires.
#[gpui_kit::test]
fn app_shortcuts_rebind_on_snapshot_change(cx: &mut gpui_kit::TestAppContext) {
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
    let mut snap_rebound = snap.clone();
    snap_rebound
        .draft
        .app_shortcuts
        .insert("undo".to_string(), vec!["ctrl-x".to_string()]);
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

    // Default binding fires Undo.
    window.simulate_keystrokes("ctrl-z");
    window.run_until_parked();
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        payloads.iter().any(|p| p.contains("Undo")),
        "ctrl-z must dispatch Undo before rebind: {payloads:?}"
    );

    // Snapshot changes undo → ctrl-x: render rebinds live.
    window.update(|_, app| {
        let store = app.global::<AppServices>().app_store.clone();
        store.update(app, |s, cx| {
            s.snapshot = Some(snap_rebound);
            cx.notify();
        });
    });
    window.run_until_parked();
    let _ = drain(&mut cmd_requests_rx);

    window.simulate_keystrokes("ctrl-z");
    window.run_until_parked();
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        !payloads.iter().any(|p| p.contains("Undo")),
        "ctrl-z must NOT dispatch Undo after rebind: {payloads:?}"
    );

    window.simulate_keystrokes("ctrl-x");
    window.run_until_parked();
    let payloads = drain(&mut cmd_requests_rx);
    assert!(
        payloads.iter().any(|p| p.contains("Undo")),
        "ctrl-x must dispatch Undo after rebind: {payloads:?}"
    );
}

/// Task 5.6 (#39): key capture turns the next combo into binding
/// text, Esc cancels restoring prior text, and Reset restores
/// defaults (clean again).
#[gpui_kit::test]
fn hotkey_capture_esc_and_reset_defaults(cx: &mut gpui_kit::TestAppContext) {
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
            e.view = View::Hotkeys;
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

    let (form, input) = window.update(|window, app| {
        let form = app
            .global::<AppServices>()
            .settings_form
            .clone()
            .expect("settings form registered");
        // Rows are built by the render-time sync; run it explicitly
        // in case no frame has rendered yet in the harness.
        let snap = app
            .global::<AppServices>()
            .app_store
            .read(app)
            .snapshot
            .clone();
        form.update(app, |f, cx| f.sync(snap.as_ref(), window, cx));
        let input = form
            .read(app)
            .hotkey_input("profile_1")
            .expect("profile_1 row")
            .clone();
        (form, input)
    });
    let capturing = |window: &mut gpui_kit::VisualTestContext| {
        window.update(|_, app| form.read(app).is_capturing())
    };
    let value = |window: &mut gpui_kit::VisualTestContext| {
        window.update(|_, app| input.read(app).value().to_string())
    };
    assert_eq!(value(window), "Ctrl+Shift+1");

    // Capture: click Capture, press ctrl+shift+9 → binding text set.
    window.update(|window, app| {
        window.click("hk-capture-profile_1", app);
    });
    window.run_until_parked();
    assert!(capturing(window), "capture must be active after click");
    window.simulate_keystrokes("ctrl-shift-9");
    window.run_until_parked();
    assert_eq!(value(window), "Ctrl+Shift+9");
    assert!(!capturing(window), "capture must end after combo");

    // Esc cancels: prior text restored.
    window.update(|window, app| {
        window.click("hk-capture-profile_1", app);
    });
    window.run_until_parked();
    assert!(capturing(window));
    window.simulate_keystrokes("escape");
    window.run_until_parked();
    assert_eq!(value(window), "Ctrl+Shift+9", "Esc must restore prior text");
    assert!(!capturing(window));

    // Registry rows (Task 5.9): the unbound exit action has a row;
    // capturing on the empty row binds it.
    let exit_input = window.update(|_, app| {
        form.read(app)
            .hotkey_input("exit")
            .expect("exit registry row must exist")
            .clone()
    });
    assert_eq!(
        window.update(|_, app| exit_input.read(app).value().to_string()),
        "",
        "exit must start unbound"
    );
    window.update(|window, app| {
        window.click("hk-capture-exit", app);
    });
    window.run_until_parked();
    window.simulate_keystrokes("ctrl-shift-e");
    window.run_until_parked();
    assert_eq!(
        window.update(|_, app| exit_input.read(app).value().to_string()),
        "Ctrl+Shift+E"
    );

    // Reset to defaults: row back to Ctrl+Shift+1, form clean.
    // (Reset rebuilds row entities, so re-fetch the input.)
    window.update(|window, app| {
        window.click("hotkeys-reset", app);
    });
    window.run_until_parked();
    let reset_input = window.update(|_, app| {
        form.read(app)
            .hotkey_input("profile_1")
            .expect("profile_1 row after reset")
            .clone()
    });
    assert_eq!(
        window.update(|_, app| reset_input.read(app).value().to_string()),
        "Ctrl+Shift+1"
    );
    let dirty = window.update(|_, app| {
        let snap = app
            .global::<AppServices>()
            .app_store
            .read(app)
            .snapshot
            .clone()
            .expect("snapshot");
        form.read(app).are_hotkeys_dirty(app, &snap)
    });
    assert!(
        !dirty,
        "reset to defaults must be clean vs default snapshot"
    );

    // In-app rows (Task 5.10): undo row exists with its default
    // keystroke; capturing appends the new combo in GPUI grammar.
    let undo_input = window.update(|_, app| {
        form.read(app)
            .app_input("undo")
            .expect("undo app row must exist")
            .clone()
    });
    assert_eq!(
        window.update(|_, app| undo_input.read(app).value().to_string()),
        "ctrl-z"
    );
    // The caption bar (Task 7.4) shrank the scroll viewport by
    // 36px; grow the test window so the in-app rows are in view.
    window.simulate_resize(gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(1600.0)));
    window.run_until_parked();
    window.update(|window, app| {
        window.click("app-capture-undo", app);
    });
    window.run_until_parked();
    window.simulate_keystrokes("ctrl-shift-u");
    window.run_until_parked();
    assert_eq!(
        window.update(|_, app| undo_input.read(app).value().to_string()),
        "ctrl-z, ctrl-shift-u",
        "capture must append the GPUI-grammar combo"
    );
}

/// Task P2 regression: leaving the Hotkeys view via the caption
/// tabs must cancel an active capture (restoring the row text) and
/// resume global hotkeys exactly once — otherwise the app keeps
/// running (e.g. in the tray) with every global hotkey suspended
/// until restart.
#[gpui_kit::test]
fn leaving_hotkeys_view_via_caption_tab_cancels_capture_and_resumes(
    cx: &mut gpui_kit::TestAppContext,
) {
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
        app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
        let editor_store = cx.new(|_| EditorStore::new());
        editor_store.update(cx, |e, cx| {
            e.view = View::Hotkeys;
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

    let (form, input) = window.update(|window, app| {
        let form = app
            .global::<AppServices>()
            .settings_form
            .clone()
            .expect("settings form registered");
        let snap = app
            .global::<AppServices>()
            .app_store
            .read(app)
            .snapshot
            .clone();
        form.update(app, |f, cx| f.sync(snap.as_ref(), window, cx));
        let input = form
            .read(app)
            .hotkey_input("profile_1")
            .expect("profile_1 row")
            .clone();
        (form, input)
    });
    let _ = drain(&mut cmd_requests_rx);

    // Arm capture on a Hotkeys row: exactly one Suspend, no Resume.
    window.update(|window, app| {
        window.click("hk-capture-profile_1", app);
    });
    window.run_until_parked();
    assert!(
        window.update(|_, app| form.read(app).is_capturing()),
        "capture must be active after arming"
    );
    let payloads = drain(&mut cmd_requests_rx);
    assert_eq!(
        payloads
            .iter()
            .filter(|p| p.contains("HotkeysSuspend"))
            .count(),
        1,
        "arming capture must suspend global hotkeys once: {payloads:?}"
    );
    assert_eq!(
        payloads
            .iter()
            .filter(|p| p.contains("HotkeysResume"))
            .count(),
        0,
        "no resume may fire while capture is active: {payloads:?}"
    );

    // Switch to Home via the caption tab: capture must be cancelled
    // (row text restored) and hotkeys resumed exactly once.
    let home_bounds = window
        .debug_bounds("nav-tab-home")
        .expect("Home tab must render");
    window.simulate_click(
        gpui_kit::point(
            home_bounds.origin.x + home_bounds.size.width / 2.0,
            home_bounds.origin.y + home_bounds.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();
    assert_eq!(
        window.update(|_, app| app.global::<AppServices>().editor_store.read(app).view),
        View::Home,
        "Home tab must navigate"
    );
    assert!(
        !window.update(|_, app| form.read(app).is_capturing()),
        "leaving the Hotkeys view must clear capture"
    );
    assert_eq!(
        window.update(|_, app| input.read(app).value().to_string()),
        "Ctrl+Shift+1",
        "leaving the Hotkeys view must restore the pre-capture row text"
    );
    let payloads = drain(&mut cmd_requests_rx);
    assert_eq!(
        payloads
            .iter()
            .filter(|p| p.contains("HotkeysResume"))
            .count(),
        1,
        "leaving the Hotkeys view must resume global hotkeys exactly once: {payloads:?}"
    );

    // A further tab switch must not resume a second time.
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
    let payloads = drain(&mut cmd_requests_rx);
    assert_eq!(
        payloads
            .iter()
            .filter(|p| p.contains("HotkeysResume"))
            .count(),
        0,
        "tab switches with no active capture must not resume again: {payloads:?}"
    );
}

/// Task 5.6 (#39): a registration failure from the snapshot
/// highlights its row with inline error text.
#[gpui_kit::test]
fn hotkey_registration_failure_highlights_row(cx: &mut gpui_kit::TestAppContext) {
    let inner = crate::api::state::Inner::new(crate::core::config::default_config());
    let failures: crate::platform::system::HotkeyFailures =
        std::sync::Arc::new(std::sync::Mutex::new(vec![
            "profile_1 (Ctrl+Shift+1)".to_string()
        ]));
    let snap = inner.state_snapshot(
        crate::api::dto::RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        },
        &failures,
        false,
    );
    let (cmd_requests_tx, mut cmd_requests_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let root_slot: std::rc::Rc<std::cell::RefCell<Option<gpui_kit::Entity<RootView>>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let root_slot_in = root_slot.clone();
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
            e.view = View::Hotkeys;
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
        *root_slot_in.borrow_mut() = Some(root_view.clone());
        gpui_kit::component::Root::new(root_view, window, cx)
    });
    window.run_until_parked();
    assert!(
        window.debug_bounds("hk-error-profile_1").is_some(),
        "registration failure must highlight its row"
    );

    // F7: snapshot failures display short text; the last row's
    // error stays fully visible at max scroll (bottom spacer),
    // and the longest name label stays on one line.
    window.update(|_, app| {
        let store = app.global::<AppServices>().app_store.clone();
        store.update(app, |s, cx| {
            if let Some(snap) = s.snapshot.as_mut() {
                snap.hotkey_failures = vec!["toggle_layout (Ctrl+Alt+T)".to_string()];
            }
            cx.notify();
        });
    });
    window.simulate_resize(gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(600.0)));
    window.run_until_parked();
    // Label text is exposed as the node value, not the accessible label.
    assert!(
        window.update(|window, _app| window
            .elements()
            .iter()
            .any(|e| e.value() == Some("Failed to register"))),
        "snapshot failure must display short text"
    );
    let name_label = window.update(|window, _app| {
        window
            .elements()
            .iter()
            .find(|e| e.value() == Some("Toggle layout on/off"))
            .map(|e| e.bounds())
            .expect("toggle_layout name label renders")
    });
    assert!(
        name_label.size.height <= gpui_kit::px(20.0),
        "hotkey name label must stay on one line, got {:?}",
        name_label.size.height
    );
    // Bottom visibility: scroll the last global row's error
    // (toggle_layout) to the viewport bottom; it must be fully
    // visible, not clipped (bottom slack, Task F7).
    let scroll0 = window
        .debug_bounds("hotkeys-scroll")
        .expect("hotkeys scroll region renders");
    let err0 = window
        .debug_bounds("hk-error-toggle_layout")
        .expect("toggle_layout error renders");
    let desired = err0.origin.y + err0.size.height - scroll0.origin.y - scroll0.size.height
        + gpui_kit::px(8.0);
    let root = root_slot.borrow().clone().expect("root captured");
    window.update(|_, app| {
        root.read(app)
            .hotkeys_scroll
            .set_offset(gpui_kit::point(gpui_kit::px(0.0), -desired));
    });
    // Direct offset changes do not notify; force a frame.
    window.update(|window, cx| window.render_frame(cx));
    window.run_until_parked();
    let scroll = window
        .debug_bounds("hotkeys-scroll")
        .expect("hotkeys scroll region renders");
    let err = window
        .debug_bounds("hk-error-toggle_layout")
        .expect("toggle_layout error renders");
    assert!(
        err.origin.y >= scroll.origin.y - gpui_kit::px(1.0)
            && err.origin.y + err.size.height
                <= scroll.origin.y + scroll.size.height + gpui_kit::px(1.0),
        "last error line fully visible at max scroll: err {err:?} scroll {scroll:?}"
    );
}

/// Task 5.9 (#54): an unknown snapshot hotkey key still gets an
/// editable row (raw name) so hand-edited configs stay fixable.
#[gpui_kit::test]
fn unknown_hotkey_key_gets_editable_row(cx: &mut gpui_kit::TestAppContext) {
    let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
    inner
        .draft
        .hotkeys
        .insert("bogus_action".to_string(), "Ctrl+Q".to_string());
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
            e.view = View::Hotkeys;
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
    let bogus = window.update(|window, app| {
        let form = app
            .global::<AppServices>()
            .settings_form
            .clone()
            .expect("settings form registered");
        let snap = app
            .global::<AppServices>()
            .app_store
            .read(app)
            .snapshot
            .clone();
        form.update(app, |f, cx| f.sync(snap.as_ref(), window, cx));
        form.read(app)
            .hotkey_input("bogus_action")
            .map(|i| i.read(app).value().to_string())
    });
    assert_eq!(
        bogus.as_deref(),
        Some("Ctrl+Q"),
        "unknown key must get an editable row"
    );
}
