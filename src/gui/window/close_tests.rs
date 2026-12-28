use super::{finish_close, show_dirty_confirm, CloseDecision};
use crate::core::config::CloseAction;
use crate::core::contracts::ui::DirtyIntent;
use crate::gui::services::AppServices;
use crate::gui::state::DialogState;
use gpui_kit::AppContext;
use tokio::sync::oneshot;

/// Task 1.3 regression (#23): when the close flow's persist/Save cannot
/// be dispatched (dead bridge channel here), `finish_close` must abort
/// *visibly*: clear `exiting`, keep `close_in_progress` set, and reopen
/// the close dialog so Minimize/Exit can be retried or Cancelled. The
/// old abort only re-armed flags and logged — the dialog dismissed by
/// the button handler stayed gone. (The toast itself needs a window
/// handle to deliver to and is a no-op in this harness; the reopened
/// dialog is the observable retry affordance.)
#[gpui_kit::test]
fn finish_close_abort_reopens_close_dialog(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    let dialog_service = window.update(|_, app| {
        // A command channel whose receiver is already gone: the
        // persist dispatch fails immediately, like a torn-down bridge.
        let (cmd_requests_tx, cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        drop(cmd_requests_rx);
        let (to_ui_tx, _to_ui_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
        let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
        let dialog_service = app.new(|_| crate::gui::state::DialogService::new());
        let app_store = app.new(|_| crate::gui::state::AppStore::new());
        let editor_store = app.new(|_| crate::gui::state::EditorStore::new());
        let canvas_store = app.new(|cx| crate::gui::state::CanvasStore::new(cx));
        let apply_results = app.new(|_| crate::gui::state::ApplyResultsStore::default());
        let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
        app.set_global(AppServices {
            app_store,
            editor_store,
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
            // Mid-close state as the dialog buttons leave it: exit in
            // flight, dialog already dismissed.
            close_in_progress: true,
            exiting: true,
            last_window_bounds: None,
            settings_form: None,
            window_opening: false,
            open_generation: 0,
            open_task: None,
            open_waiters: Vec::new(),
        });
        finish_close(app, CloseDecision::Exit, Some(CloseAction::Exit));
        dialog_service
    });
    window.run_until_parked();
    window.update(|_, app| {
        let s = app.global::<AppServices>();
        assert!(
            !s.exiting,
            "abort must clear exiting so a retry can re-enter"
        );
        assert!(
            s.close_in_progress,
            "the reopened dialog owns the state machine"
        );
        assert!(
            matches!(dialog_service.read(app).current, Some(DialogState::Close)),
            "abort must reopen the close dialog for retry/cancel"
        );
    });
}

/// Task 1.5-B: pending form edits are applied through the normal
/// `SettingsApply` path before the close persist+Save, and the persist
/// step carries the form's values (not the stale snapshot's), so
/// closing never silently reverts an autostart/close-action edit. The
/// form was synced at grid_cols=12; the store snapshot then moved to
/// grid_cols=9 without a resync, making the live form dirty against
/// the current snapshot.
#[gpui_kit::test]
fn finish_close_applies_pending_form_values_before_persist(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    let recorded = window.update(|window, app| {
        let snap = |grid_cols: u32| {
            let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
            inner.draft.settings.grid_cols = grid_cols;
            inner.state_snapshot(
                crate::api::dto::RectDto {
                    x: 0,
                    y: 0,
                    w: 1,
                    h: 1,
                },
                &crate::platform::system::HotkeyFailures::default(),
                false,
            )
        };
        let snap_form = snap(12);
        let snap_store = snap(9);

        // Live bridge channel with a pump that records payloads and
        // answers Ok, like the real bridge forwarding to the worker.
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

        let app_store = app.new(|_| crate::gui::state::AppStore::new());
        app_store.update(app, |s, _cx| s.snapshot = Some(snap_form.clone()));
        let form =
            app.new(|cx| crate::gui::settings::SettingsForm::new(window, cx, app_store.clone()));
        form.update(app, |f, cx| f.sync(Some(&snap_form), window, cx));
        // Snapshot moves on without the form resyncing: grid_cols 12
        // (form) vs 9 (store) makes the form dirty against the baseline.
        app_store.update(app, |s, _cx| s.snapshot = Some(snap_store));

        let dialog_service = app.new(|_| crate::gui::state::DialogService::new());
        let editor_store = app.new(|_| crate::gui::state::EditorStore::new());
        let canvas_store = app.new(|cx| crate::gui::state::CanvasStore::new(cx));
        let apply_results = app.new(|_| crate::gui::state::ApplyResultsStore::default());
        let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
        app.set_global(AppServices {
            app_store,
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
            close_in_progress: true,
            exiting: false,
            last_window_bounds: None,
            settings_form: Some(form),
            window_opening: false,
            open_generation: 0,
            open_task: None,
            open_waiters: Vec::new(),
        });
        finish_close(app, CloseDecision::Minimize, Some(CloseAction::Exit));
        recorded
    });
    window.run_until_parked();
    let recorded = recorded.lock().unwrap();
    assert_eq!(
        recorded.len(),
        3,
        "expected SettingsApply + persist + Save, got: {recorded:?}"
    );
    assert!(
        recorded[0].contains("SettingsApply") && recorded[0].contains("grid_cols: 12"),
        "pending form values must apply first, with the form's grid_cols: {}",
        recorded[0]
    );
    assert!(
        recorded[1].contains("AppOptionsSet") && recorded[1].contains("close_action: Exit"),
        "persist must carry the close action: {}",
        recorded[1]
    );
    assert!(
        recorded[2].contains("Save"),
        "Save must run last: {}",
        recorded[2]
    );
}

/// Task P2 regression: closing to the tray (the `finish_close`
/// Minimize path) while a hotkey capture is active must clear the
/// capture and resume global hotkeys exactly once — the window is
/// destroyed by the minimize, so without a resume the app would
/// keep running in the tray with every global hotkey suspended
/// until restart. The harness window has no tracked handle, so
/// this exercises the resume-only fallback (the form is dropped
/// by the window-closed observer right after a real minimize).
#[gpui_kit::test]
fn finish_close_minimize_resumes_hotkeys_when_capturing(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    let (recorded, form) = window.update(|window, app| {
        gpui_kit::init(app);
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

        let app_store = app.new(|_| crate::gui::state::AppStore::new());
        app_store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
        let form =
            app.new(|cx| crate::gui::settings::SettingsForm::new(window, cx, app_store.clone()));
        form.update(app, |f, cx| f.sync(Some(&snap), window, cx));

        let dialog_service = app.new(|_| crate::gui::state::DialogService::new());
        let editor_store = app.new(|_| crate::gui::state::EditorStore::new());
        let canvas_store = app.new(|cx| crate::gui::state::CanvasStore::new(cx));
        let apply_results = app.new(|_| crate::gui::state::ApplyResultsStore::default());
        let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
        app.set_global(AppServices {
            app_store,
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
            close_in_progress: true,
            exiting: false,
            last_window_bounds: None,
            settings_form: Some(form.clone()),
            window_opening: false,
            open_generation: 0,
            open_task: None,
            open_waiters: Vec::new(),
        });

        // Arm capture on a Hotkeys row (suspends global hotkeys).
        form.update(app, |f, cx| {
            f.start_capture(
                crate::gui::settings::CaptureTarget::Global("profile_1".to_string()),
                window,
                cx,
            )
        });
        assert!(
            form.read(app).is_capturing(),
            "capture must be active before the close"
        );
        recorded.lock().unwrap().clear();

        finish_close(app, CloseDecision::Minimize, None);
        (recorded.clone(), form)
    });
    window.run_until_parked();
    assert!(
        !window.update(|_, app| form.read(app).is_capturing()),
        "close-to-tray while capturing must clear the capture"
    );
    {
        let recorded = recorded.lock().unwrap();
        assert_eq!(
            recorded
                .iter()
                .filter(|p| p.contains("HotkeysResume"))
                .count(),
            1,
            "close-to-tray while capturing must resume global hotkeys exactly once: {recorded:?}"
        );
    }

    // Second close pass: capture is already cleared, so no second
    // resume may fire.
    window.update(|_, app| {
        finish_close(app, CloseDecision::Minimize, None);
    });
    window.run_until_parked();
    let recorded = recorded.lock().unwrap();
    assert_eq!(
        recorded
            .iter()
            .filter(|p| p.contains("HotkeysResume"))
            .count(),
        1,
        "a repeated close must not resume a second time: {recorded:?}"
    );
}

/// Task 1.6: `show_dirty_confirm` is the GUI exit decider. Both-clean
/// (worker probe clean + no pending form values) answers proceed
/// immediately with no dialog and no window open; a dirty form, a
/// dirty worker, or a form validation error falls through to the Exit
/// dialog instead of silently discarding edits.
#[gpui_kit::test]
fn exit_confirm_decides_without_dialog_only_when_both_clean(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    window.update(|window, app| {
        gpui_kit::init(app);
        let snap = |grid_cols: u32, snap_points: Vec<f32>| {
            let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
            inner.draft.settings.grid_cols = grid_cols;
            inner.draft.settings.snap_points = snap_points;
            inner.state_snapshot(
                crate::api::dto::RectDto {
                    x: 0,
                    y: 0,
                    w: 1,
                    h: 1,
                },
                &crate::platform::system::HotkeyFailures::default(),
                false,
            )
        };
        let snap8 = snap(12, vec![25.0, 50.0, 75.0]);
        let snap3 = snap(9, vec![25.0, 50.0, 75.0]);
        let snap_invalid = snap(12, vec![]);

        let (cmd_requests_tx, _cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (to_ui_tx, _to_ui_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
        let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
        let app_store = app.new(|_| crate::gui::state::AppStore::new());
        app_store.update(app, |s, _cx| s.snapshot = Some(snap8.clone()));
        let form =
            app.new(|cx| crate::gui::settings::SettingsForm::new(window, cx, app_store.clone()));
        form.update(app, |f, cx| f.sync(Some(&snap8), window, cx));
        let dialog_service = app.new(|_| crate::gui::state::DialogService::new());
        let editor_store = app.new(|_| crate::gui::state::EditorStore::new());
        let canvas_store = app.new(|cx| crate::gui::state::CanvasStore::new(cx));
        let apply_results = app.new(|_| crate::gui::state::ApplyResultsStore::default());
        let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
        app.set_global(AppServices {
            app_store: app_store.clone(),
            editor_store,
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
            // Closed-window registration state: no form, no flash allowed.
            window_open: false,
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

        // Both clean, window closed: proceed immediately, no dialog,
        // and the window must not be opened.
        let (tx, mut rx) = oneshot::channel();
        show_dirty_confirm(app, "", DirtyIntent::Exit, false, tx);
        assert_eq!(
            rx.try_recv(),
            Ok(crate::core::contracts::ui::DirtyOutcome::Discard)
        );
        assert!(dialog_service.read(app).current.is_none());
        assert!(
            !app.global::<AppServices>().window_open,
            "both-clean exit must not flash/open the window"
        );

        // Form clean but registered, worker clean: still auto-proceed.
        app.global_mut::<AppServices>().settings_form = Some(form.clone());
        let (tx, mut rx) = oneshot::channel();
        show_dirty_confirm(app, "", DirtyIntent::Exit, false, tx);
        assert_eq!(
            rx.try_recv(),
            Ok(crate::core::contracts::ui::DirtyOutcome::Discard)
        );
        assert!(dialog_service.read(app).current.is_none());

        // From here the dialog cases run with the window "open" so the
        // harness does not need to create a second real window.
        app.global_mut::<AppServices>().window_open = true;

        // Worker clean but form dirty (store moved to grid_cols=9, form at 12):
        // the Exit dialog must show and the reply must stay pending.
        app_store.update(app, |s, _cx| s.snapshot = Some(snap3.clone()));
        let (tx, mut rx) = oneshot::channel();
        show_dirty_confirm(app, "", DirtyIntent::Exit, false, tx);
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert!(matches!(
            dialog_service.read(app).current,
            Some(DialogState::DirtyConfirm {
                intent: DirtyIntent::Exit,
                ..
            })
        ));

        // Worker dirty alone (form resynced clean) also shows the dialog.
        form.update(app, |f, cx| f.sync(Some(&snap3), window, cx));
        let (tx, mut rx) = oneshot::channel();
        show_dirty_confirm(app, "", DirtyIntent::Exit, true, tx);
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert!(matches!(
            dialog_service.read(app).current,
            Some(DialogState::DirtyConfirm {
                intent: DirtyIntent::Exit,
                ..
            })
        ));

        // Form validation error (empty snap points seeded into the
        // form): not auto-proceed — the dialog shows so Save & exit
        // surfaces the validation problem instead of exiting silently.
        app_store.update(app, |s, _cx| s.snapshot = Some(snap_invalid.clone()));
        form.update(app, |f, cx| f.sync(Some(&snap_invalid), window, cx));
        let (tx, mut rx) = oneshot::channel();
        show_dirty_confirm(app, "", DirtyIntent::Exit, false, tx);
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        assert!(matches!(
            dialog_service.read(app).current,
            Some(DialogState::DirtyConfirm {
                intent: DirtyIntent::Exit,
                ..
            })
        ));
    });
}
