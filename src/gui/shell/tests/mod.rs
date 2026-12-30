// Explicit imports only: `use super::*` would glob gpui-kit's `test`
// macro over the builtin and recurse (see gui/mod.rs gui_tests).
use super::modal::{exit_save_steps, run_exit_save_steps};
use crate::api::commands::CommandPayload;
use crate::api::dto::{AppOptionsDto, SettingsDto};
use crate::core::config::CloseAction;
use crate::core::contracts::ui::DirtyIntent;
use crate::gui::services::AppServices;
use crate::gui::settings::PendingCloseValues;
use crate::gui::state::{
    AppStore, ApplyResultsStore, CanvasStore, DialogService, DialogState, EditorStore,
};
use gpui_kit::AppContext;
use std::collections::BTreeMap;

mod chrome_tests;
mod editor_tests;
mod hotkeys_tests;
mod inspector_tests;
mod profiles_tests;
mod settings_tests;

fn pending_values() -> PendingCloseValues {
    PendingCloseValues {
        settings: Some((
            SettingsDto::default(),
            AppOptionsDto {
                auto_start: false,
                close_action: CloseAction::Ask,
                ..Default::default()
            },
        )),
        hotkeys: Some(BTreeMap::from([(
            "clear_layout".to_string(),
            "Ctrl+Alt+F9".to_string(),
        )])),
        profile_hotkeys: Vec::new(),
        dock_slot_hotkeys: Vec::new(),
    }
}

/// Install services whose command channel is answered by a recording
/// pump (Ok, or Err when `fail` is set), plus an Exit dirty-confirm
/// dialog awaiting its answer. Returns the recording and the answer
/// receiver.
fn setup_exit_save_harness(
    window: &mut gpui_kit::Window,
    app: &mut gpui_kit::App,
    fail: bool,
) -> (
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    tokio::sync::oneshot::Receiver<crate::core::contracts::ui::DirtyOutcome>,
) {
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
            let result = if fail {
                Err(crate::api::ApiError::Internal("boom".into()))
            } else {
                Ok(serde_json::json!({ "ok": true }))
            };
            let _ = req.reply.send(result);
        }
    })
    .detach();

    let dialog_service = app.new(|_| DialogService::new());
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    dialog_service.update(app, |d, cx| {
        d.show_dirty(String::new(), DirtyIntent::Exit, reply_tx, cx)
    });
    let app_store = app.new(|_| AppStore::new());
    let editor_store = app.new(|_| EditorStore::new());
    let canvas_store = app.new(|cx| CanvasStore::new(cx));
    let apply_results = app.new(|_| ApplyResultsStore::default());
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
        close_in_progress: false,
        exiting: false,
        last_window_bounds: None,
        settings_form: None,
        window_opening: false,
        open_generation: 0,
        open_task: None,
        open_waiters: Vec::new(),
    });
    let _ = window;
    (recorded, reply_rx)
}

fn dialog_service(app: &mut gpui_kit::App) -> gpui_kit::Entity<DialogService> {
    app.global::<AppServices>().dialog_service.clone()
}

/// Task 1.6: Save & exit applies pending form values (SettingsApply,
/// then HotkeysSet) before Save, and only then answers proceed.
#[gpui_kit::test]
fn exit_save_applies_pending_form_values_before_save(cx: &mut gpui_kit::TestAppContext) {
    // Pure sequence shape: no pending values is exactly the old [Save].
    let bare: Vec<_> = exit_save_steps(None).into_iter().collect();
    assert!(matches!(bare.as_slice(), [CommandPayload::Save]));

    let window = cx.add_empty_window();
    let (recorded, mut reply_rx) = window.update(|window, app| {
        gpui_kit::init(app);
        let (recorded, reply_rx) = setup_exit_save_harness(window, app, false);
        let svc = dialog_service(app);
        run_exit_save_steps(app, exit_save_steps(Some(pending_values())), svc);
        (recorded, reply_rx)
    });
    window.run_until_parked();
    let recorded = recorded.lock().unwrap();
    assert_eq!(recorded.len(), 3, "got: {recorded:?}");
    assert!(recorded[0].contains("SettingsApply"), "{}", recorded[0]);
    assert!(recorded[1].contains("HotkeysSet"), "{}", recorded[1]);
    assert!(recorded[2].contains("Save"), "{}", recorded[2]);
    assert_eq!(
        reply_rx.try_recv(),
        Ok(crate::core::contracts::ui::DirtyOutcome::Discard)
    );
    window.update(|_, app| {
        assert!(dialog_service(app).read(app).current.is_none());
    });
}

/// Task 1.6: a failing apply step answers Cancel (app stays alive) and
/// no later step is dispatched.
#[gpui_kit::test]
fn exit_save_failure_answers_cancel_without_later_steps(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    let (recorded, mut reply_rx) = window.update(|window, app| {
        gpui_kit::init(app);
        let (recorded, reply_rx) = setup_exit_save_harness(window, app, true);
        let svc = dialog_service(app);
        run_exit_save_steps(app, exit_save_steps(Some(pending_values())), svc);
        (recorded, reply_rx)
    });
    window.run_until_parked();
    let recorded = recorded.lock().unwrap();
    assert_eq!(recorded.len(), 1, "got: {recorded:?}");
    assert!(recorded[0].contains("SettingsApply"), "{}", recorded[0]);
    assert_eq!(
        reply_rx.try_recv(),
        Ok(crate::core::contracts::ui::DirtyOutcome::Cancel)
    );
    window.update(|_, app| {
        assert!(dialog_service(app).read(app).current.is_none());
    });
}

/// The guarded resolver must not answer a replacement dialog: after
/// the Exit dialog is replaced, a late Save & exit completion is a
/// no-op for the new dialog.
#[gpui_kit::test]
fn exit_confirm_resolution_does_not_steal_replacement_dialog(cx: &mut gpui_kit::TestAppContext) {
    let window = cx.add_empty_window();
    window.update(|_, app| {
        gpui_kit::init(app);
        let svc = app.new(|_| DialogService::new());
        let (exit_tx, mut exit_rx) = tokio::sync::oneshot::channel();
        svc.update(app, |d, cx| {
            d.show_dirty(String::new(), DirtyIntent::Exit, exit_tx, cx)
        });
        // Replacement dialog (profile switch) resolves the exit one
        // with its default Cancel answer.
        let (switch_tx, mut switch_rx) = tokio::sync::oneshot::channel();
        svc.update(app, |d, cx| {
            d.show_dirty(
                "Coding".to_string(),
                DirtyIntent::SwitchProfile,
                switch_tx,
                cx,
            )
        });
        assert_eq!(
            exit_rx.try_recv(),
            Ok(crate::core::contracts::ui::DirtyOutcome::Cancel)
        );
        // Late completion of the exit save sequence must not answer
        // (or dismiss) the replacement dialog.
        svc.update(app, |d, cx| d.resolve_exit_confirm(true, cx));
        assert_eq!(
            switch_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        assert!(matches!(
            svc.read(app).current,
            Some(DialogState::DirtyConfirm {
                intent: DirtyIntent::SwitchProfile,
                ..
            })
        ));
    });
}

/// Task 4.6 (#35): destructive confirms render the danger variant;
/// non-destructive confirms keep primary.
#[test]
fn confirm_ok_variant_maps_destructive_to_danger() {
    use gpui_kit::component::button::ButtonVariant;

    use super::confirm_ok_variant;
    assert!(matches!(confirm_ok_variant(true), ButtonVariant::Danger));
    assert!(matches!(confirm_ok_variant(false), ButtonVariant::Primary));
}

/// Task F9: window bounds restore from the sidecar — a seeded
/// `window.json` is clamped into the test display work area and
/// used by `open_editor_window`.
#[gpui_kit::test]
fn window_bounds_restore_from_sidecar(cx: &mut gpui_kit::TestAppContext) {
    let path = crate::gui::window_prefs::window_prefs_path();
    let seeded = cx.update(|app| {
        let areas: Vec<gpui_kit::Bounds<gpui_kit::Pixels>> =
            app.displays().iter().map(|d| d.visible_bounds()).collect();
        let area = areas.first().copied().unwrap_or(gpui_kit::Bounds::new(
            gpui_kit::point(gpui_kit::px(0.0), gpui_kit::px(0.0)),
            gpui_kit::size(gpui_kit::px(800.0), gpui_kit::px(600.0)),
        ));
        let prefs = crate::gui::window_prefs::WindowPrefs {
            x: f32::from(area.origin.x) + 10.0,
            y: f32::from(area.origin.y) + 10.0,
            w: 400.0,
            h: 300.0,
            maximized: false,
        };
        crate::gui::window_prefs::WindowPrefs::save_to(&path, &prefs);
        crate::gui::window_prefs::clamp_window_bounds(prefs.to_window_bounds(), &areas)
            .expect("seeded bounds must clamp")
    });
    let (cmd_tx, _cmd_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
    let (to_ui_tx, _to_ui_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
    cx.update(|app| {
        gpui_kit::init(app);
        let app_store = app.new(|_| AppStore::new());
        let editor_store = app.new(|_| EditorStore::new());
        let dialog_service = app.new(|_| DialogService::new());
        let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
        let canvas_store = app.new(|cx| CanvasStore::new(cx));
        let apply_results = app.new(|_| ApplyResultsStore::default());
        let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
        app.set_global(AppServices {
            app_store,
            editor_store,
            dialog_service,
            resizable_state,
            canvas_store,
            apply_results,
            cmd_requests_tx: cmd_tx,
            to_ui_tx,
            shutdown,
            startup_failed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            bridge_task: None,
            shutdown_task: None,
            exit_task: None,
            quit_subscription: None,
            window_closed_sub: None,
            appearance_sub: None,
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
        // Phase 1 contract: Ok = spawn started; the handle lands in
        // AppServices when the completion task runs.
        crate::gui::window::open_editor_window(app, crate::gui::window::OpenMode::Normal)
            .expect("window opens")
    });
    cx.run_until_parked();
    let handle = cx.update(|app| {
        let s = app.global::<AppServices>();
        assert!(s.window_open, "completion must mark the window open");
        assert!(!s.window_opening, "completion must clear opening");
        s.window_handle.expect("completion must store the handle")
    });
    let opened = cx.update(|app| {
        handle
            .update(app, |_, window, _| window.window_bounds())
            .expect("handle alive")
    });
    let _ = std::fs::remove_file(&path);
    assert_eq!(
        opened, seeded,
        "opened bounds must match the clamped sidecar"
    );
}
