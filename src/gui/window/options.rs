use super::close::handle_should_close;
use super::*;

/// Failure-handling mode for [`open_editor_window`] (Phase 1 gpui-kit 1.0
/// async migration): a Bootstrap failure is fatal (startup_failed +
/// shutdown + quit); a Normal failure only logs/toasts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    Bootstrap,
    Normal,
}

/// Open the editor window (or reopen it after minimize destroyed it).
///
/// Phase 1 contract (gpui-kit 1.0 async `open_window`): `Ok(())` means the
/// window is open OR opening (spawn started); `Err` means services not
/// ready / preflight failure only. Idempotent: when a window is already
/// open or an open is in flight this returns `Ok(())` immediately without
/// spawning a second window. The actual open completes asynchronously in
/// the stored `open_task`; `window_open`/`window_handle` are finalized
/// there (see `complete_open`).
pub fn open_editor_window(app: &mut App, mode: OpenMode) -> Result<(), String> {
    let (
        app_store,
        editor_store,
        dialog_service,
        resizable_state,
        canvas_store,
        last_bounds,
        startup_failed,
        shutdown,
    ) = {
        let Some(s) = app.try_global::<AppServices>() else {
            return Err("services not ready".to_string());
        };
        // Synchronous guard: never spawn a second open over an open or
        // in-flight window.
        if s.window_open || s.window_opening {
            return Ok(());
        }
        (
            s.app_store.clone(),
            s.editor_store.clone(),
            s.dialog_service.clone(),
            s.resizable_state.clone(),
            s.canvas_store.clone(),
            s.last_window_bounds,
            s.startup_failed.clone(),
            s.shutdown.clone(),
        )
    };

    // Restore precedence (Task F9): persisted sidecar (clamped into a
    // current display work area) → in-memory last bounds (same-session
    // reopen) → default centred.
    let sidecar = crate::gui::window_prefs::WindowPrefs::load().map(|p| p.to_window_bounds());
    let work_areas: Vec<Bounds<Pixels>> =
        app.displays().iter().map(|d| d.visible_bounds()).collect();
    let bounds = sidecar
        .and_then(|b| crate::gui::window_prefs::clamp_window_bounds(b, &work_areas))
        .or(last_bounds)
        .unwrap_or_else(|| {
            WindowBounds::Windowed(Bounds::centered(
                None,
                size(
                    px(crate::gui::metrics::WINDOW_DEFAULT_W),
                    px(crate::gui::metrics::WINDOW_DEFAULT_H),
                ),
                app,
            ))
        });
    let options = WindowOptions {
        window_bounds: Some(bounds),
        window_min_size: Some(size(
            px(crate::gui::metrics::WINDOW_MIN_W),
            px(crate::gui::metrics::WINDOW_MIN_H),
        )),
        titlebar: Some(TitlebarOptions {
            title: Some("ZoneFlow Studio".into()),
            // Custom-drawn title bar (Task 7.4 #52): hides the native
            // caption frame; GPUI hit-tests resize edges + caption
            // drag areas itself (WM_NCHITTEST), WS_THICKFRAME stays
            // for OS resize/Aero snap.
            appears_transparent: true,
            ..Default::default()
        }),
        ..Default::default()
    };

    // Mark opening synchronously and capture the generation before spawn,
    // so the guard above is effective for any re-entrant caller in this
    // same turn.
    let generation = {
        let s = app.global_mut::<AppServices>();
        s.window_opening = true;
        s.open_generation = s.open_generation.wrapping_add(1);
        s.open_generation
    };

    let editor_for_completion = editor_store.clone();
    let inner = gpui_kit::open_window(options, app, move |window, cx| {
        window.on_window_should_close(cx, handle_should_close);
        // Provisional handle: stored synchronously in the builder, which
        // runs in the same synchronous turn that creates the platform
        // window (gpui `open_window_sync`), before any close event for
        // this window can be dispatched. `window_open` stays false until
        // the completion task confirms the open; the provisional handle
        // gives the window-closed observer and the minimize paths an
        // identity to match during opening.
        let provisional = window.window_handle();
        cx.global_mut::<AppServices>().window_handle = Some(provisional);
        cx.new(|cx| {
            RootView::new(
                window,
                cx,
                app_store.clone(),
                editor_store.clone(),
                dialog_service.clone(),
                resizable_state.clone(),
                canvas_store.clone(),
            )
        })
    });

    let task = app.spawn(async move |cx| {
        let result = inner.await;
        cx.update(|app| {
            complete_open(
                app,
                generation,
                mode,
                result,
                &editor_for_completion,
                &startup_failed,
                &shutdown,
            );
        });
    });
    app.global_mut::<AppServices>().open_task = Some(task);
    Ok(())
}

/// Completion tail of the async open (runs inside `open_task` via
/// `cx.update`). Current-generation and exiting paths clear `open_task`;
/// stale paths clear it only when the slot still belongs to this
/// completion (generation match), leaving a newer open's task untouched
/// on mismatch. See the Phase 1 plan for the exiting / Ok / stale / Err
/// matrix.
fn complete_open<E: std::fmt::Display>(
    app: &mut App,
    generation: u64,
    mode: OpenMode,
    result: Result<(AnyWindowHandle, Entity<RootView>), E>,
    editor_store: &Entity<crate::gui::state::EditorStore>,
    startup_failed: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    shutdown: &crate::native_loop::ShutdownHandle,
) {
    // Exiting first (belt-and-braces for an already-resumed completion):
    // terminal cleanup only — capture the handle, clear opening state,
    // drain waiters, destroy the window, mutate nothing else.
    let exiting = app
        .try_global::<AppServices>()
        .map(|s| s.exiting)
        .unwrap_or(false);
    if exiting {
        let result_handle = match &result {
            Ok((handle, _)) => Some(*handle),
            Err(_) => None,
        };
        let (stored_handle, waiters) = {
            let s = app.global_mut::<AppServices>();
            let stored = s.window_handle.take();
            s.window_opening = false;
            s.open_generation = s.open_generation.wrapping_add(1);
            s.open_task = None;
            (stored, std::mem::take(&mut s.open_waiters))
        };
        for waiter in waiters {
            let _ = waiter.send(Err("exiting".to_string()));
        }
        if let Some(handle) = stored_handle.or(result_handle) {
            let _ = handle.update(app, |_, window, _| window.remove_window());
        }
        return;
    }

    match result {
        Ok((handle, _root)) => {
            let (current_generation, provisional_id) = {
                let s = app.global::<AppServices>();
                (s.open_generation, s.window_handle.map(|h| h.window_id()))
            };
            if generation != current_generation || provisional_id != Some(handle.window_id()) {
                // Stale completion (assert-unreachable belt-and-braces):
                // dropping `open_task` is the sole cancellation mechanism
                // and the observer/completion cannot interleave mid-poll
                // on the single GPUI thread, so this should never fire.
                // Close the just-opened window and clear our own task
                // slot only when the generation still matches; mutate no
                // other AppServices opening state.
                tracing::warn!(
                    generation,
                    current_generation,
                    "stale window-open completion; closing just-opened window"
                );
                let _ = handle.update(app, |_, window, _| window.remove_window());
                // Clear the slot only if it still belongs to this
                // completion; on generation mismatch a newer open owns
                // it and dropping it would cancel that newer task.
                let s = app.global_mut::<AppServices>();
                if s.open_generation == generation {
                    s.open_task = None;
                }
                return;
            }
            let waiters = {
                let s = app.global_mut::<AppServices>();
                s.window_open = true;
                s.window_handle = Some(handle);
                s.window_opening = false;
                std::mem::take(&mut s.open_waiters)
            };

            // Apply appearance against the real window (System resolution)
            // and follow OS appearance changes while in System mode.
            let pref = editor_store.read(app).appearance.clone();
            let editor_for_observer = editor_store.clone();
            if let Ok(sub) = handle.update(app, |_, window, cx| {
                crate::gui::theme::apply_appearance(cx, Some(window), &pref);
                window.observe_window_appearance(move |window, cx| {
                    let pref = editor_for_observer.read(cx).appearance.clone();
                    if pref.mode == crate::gui::theme::AppearanceMode::System {
                        crate::gui::theme::apply_appearance(cx, Some(window), &pref);
                    }
                })
            }) {
                app.global_mut::<AppServices>().appearance_sub = Some(sub);
            } else {
                tracing::warn!(
                    "failed to apply appearance on window open; keeping bootstrap theme"
                );
            }

            for waiter in waiters {
                let _ = waiter.send(Ok(()));
            }
            app.global_mut::<AppServices>().open_task = None;
        }
        Err(error) => {
            let message = error.to_string();
            let current_generation = app.global::<AppServices>().open_generation;
            if generation != current_generation {
                // Stale failure (unreachable, see the Ok branch): a newer
                // open owns the opening state now; leave its slot alone.
                tracing::warn!(
                    generation,
                    current_generation,
                    error = %message,
                    "stale window-open failure"
                );
                // Clear the slot only if it still belongs to this
                // completion; here the generation mismatched, so a newer
                // open owns the slot and it must be left untouched
                // (dropping it would cancel the newer task).
                let s = app.global_mut::<AppServices>();
                if s.open_generation == generation {
                    s.open_task = None;
                }
                return;
            }
            let waiters = {
                let s = app.global_mut::<AppServices>();
                s.window_opening = false;
                // Provisional handle belongs to this failed generation
                // (generation verified current above): clear it.
                s.window_handle = None;
                std::mem::take(&mut s.open_waiters)
            };
            for waiter in waiters {
                let _ = waiter.send(Err(message.clone()));
            }
            tracing::error!(error = %message, "failed to open editor window");
            push_error(app, &format!("failed to open editor: {message}"));
            app.global_mut::<AppServices>().open_task = None;
            if mode == OpenMode::Bootstrap {
                startup_failed.store(true, std::sync::atomic::Ordering::SeqCst);
                shutdown.trigger();
                app.quit();
            }
        }
    }
}

/// Tray focus: activate the existing window, or open it if minimized/never
/// opened. A stale handle (window died without the observer firing) clears
/// the open state and reopens instead of dead-ending.
pub fn focus_or_open(app: &mut App, view: View) {
    let (is_open, is_opening, handle, editor_store) = {
        let Some(s) = app.try_global::<AppServices>() else {
            // No services (early shutdown): there is no window to toast
            // on either, so the log is the only channel left.
            tracing::warn!("tray focus ignored: app services unavailable");
            return;
        };
        (
            s.window_open,
            s.window_opening,
            s.window_handle,
            s.editor_store.clone(),
        )
    };
    // Task P2: tray/second-instance focus switching away from the
    // Hotkeys view must not leave a capture (and its hotkey
    // suspension) behind.
    if view != View::Hotkeys {
        cancel_capture_for_close(app);
    }
    editor_store.update(app, |e, cx| {
        e.view = view;
        cx.notify();
    });

    // (a) Open in flight: the window is imminent and the builder reads
    // the stored view at construction, so the requested view is already
    // honored. Never touch the provisional handle here — stale-handle
    // recovery or activate-clearing against an in-flight open would
    // corrupt observer identity and completion verification.
    if is_opening && !is_open {
        return;
    }
    if is_open {
        match handle {
            Some(handle) => {
                // `activate_window` alone does not un-minimize on
                // Windows: restore our own window first when it is
                // iconic (a visible maximized window is left alone).
                crate::gui::shell::restore_own_minimized_window();
                if handle
                    .update(app, |_, window, _| window.activate_window())
                    .is_ok()
                {
                    return;
                }
                let s = app.global_mut::<AppServices>();
                s.window_open = false;
                s.window_handle = None;
            }
            // Inconsistent state (open without a handle): do not double-open.
            None => return,
        }
    }
    if let Err(e) = open_editor_window(app, OpenMode::Normal) {
        tracing::error!(error = %e, "failed to open editor window");
        push_error(app, &format!("failed to open editor: {e}"));
    }
}

#[cfg(all(test, feature = "gui-test"))]
mod tests {
    use super::{complete_open, OpenMode};
    use crate::gui::services::AppServices;
    use gpui_kit::AppContext;

    /// Stale Err completion (generation mismatch): the `open_task` slot
    /// belongs to a newer open, so the stale path must leave it untouched
    /// (dropping it would cancel the newer task). The Ok stale branch
    /// needs a real window handle/root and shares the same guard; it is
    /// covered by code inspection + the existing completion tests.
    #[gpui_kit::test]
    fn stale_err_completion_leaves_newer_open_task_untouched(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        window.update(|_, app| {
            let (cmd_requests_tx, _cmd_requests_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            let editor_store = app.new(|_| crate::gui::state::EditorStore::new());
            let app_store = app.new(|_| crate::gui::state::AppStore::new());
            let dialog_service = app.new(|_| crate::gui::state::DialogService::new());
            let canvas_store = app.new(|cx| crate::gui::state::CanvasStore::new(cx));
            let apply_results = app.new(|_| crate::gui::state::ApplyResultsStore::default());
            let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
            let startup_failed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            // A newer open (generation 2) owns the slot with a pending task.
            let newer_task = app.spawn(async move |_cx| {
                std::future::pending::<()>().await;
            });
            app.set_global(AppServices {
                app_store,
                editor_store: editor_store.clone(),
                dialog_service,
                canvas_store,
                apply_results,
                resizable_state,
                cmd_requests_tx,
                to_ui_tx,
                shutdown: shutdown.clone(),
                startup_failed: startup_failed.clone(),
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
                window_opening: true,
                open_generation: 2,
                open_task: Some(newer_task),
                open_waiters: Vec::new(),
            });
            // Stale completion from generation 1 fails.
            complete_open(
                app,
                1,
                OpenMode::Normal,
                Err("boom".to_string()),
                &editor_store,
                &startup_failed,
                &shutdown,
            );
            let s = app.global::<AppServices>();
            assert!(
                s.open_task.is_some(),
                "stale Err completion must not drop the newer open_task"
            );
            assert_eq!(s.open_generation, 2, "newer generation must be untouched");
            // Release the pending task explicitly for harness teardown.
            app.global_mut::<AppServices>().open_task = None;
        });
    }
}
