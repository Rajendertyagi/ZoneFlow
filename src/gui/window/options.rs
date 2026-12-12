use super::close::handle_should_close;
use super::*;

/// Open the editor window (or reopen it after minimize destroyed it).
/// Idempotent in effect: callers check `window_open` first where stacking
/// matters.
pub fn open_editor_window(app: &mut App) -> Result<AnyWindowHandle, String> {
    let (app_store, editor_store, dialog_service, resizable_state, canvas_store, last_bounds) = {
        let Some(s) = app.try_global::<AppServices>() else {
            return Err("services not ready".to_string());
        };
        (
            s.app_store.clone(),
            s.editor_store.clone(),
            s.dialog_service.clone(),
            s.resizable_state.clone(),
            s.canvas_store.clone(),
            s.last_window_bounds,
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

    let (handle, _root) = gpui_kit::open_window(options, app, |window, cx| {
        window.on_window_should_close(cx, handle_should_close);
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
    })
    .map_err(|e| e.to_string())?;

    let s = app.global_mut::<AppServices>();
    s.window_open = true;
    s.window_handle = Some(handle);

    // Apply appearance against the real window (System resolution) and
    // follow OS appearance changes while in System mode.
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
        tracing::warn!("failed to apply appearance on window open; keeping bootstrap theme");
    }

    Ok(handle)
}

/// Tray focus: activate the existing window, or open it if minimized/never
/// opened. A stale handle (window died without the observer firing) clears
/// the open state and reopens instead of dead-ending.
pub fn focus_or_open(app: &mut App, view: View) {
    let (is_open, handle, editor_store) = {
        let Some(s) = app.try_global::<AppServices>() else {
            // No services (early shutdown): there is no window to toast
            // on either, so the log is the only channel left.
            tracing::warn!("tray focus ignored: app services unavailable");
            return;
        };
        (s.window_open, s.window_handle, s.editor_store.clone())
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
    if let Err(e) = open_editor_window(app) {
        tracing::error!(error = %e, "failed to open editor window");
        push_error(app, &format!("failed to open editor: {e}"));
    }
}
