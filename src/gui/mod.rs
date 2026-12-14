//! Native GPUI UI (feature `gui`).
//!
//! GPUI owns the main thread; the Win32 native loop runs on its own thread
//! and talks to this module through `UiEvent`s and the command bridge. See
//! `docs/plans/zoneflow-gpui-native-ui-migration.md`.

pub mod assign;
pub mod bridge;
pub mod canvas;
pub mod commands;
pub mod inspector;
pub mod library;
pub mod metrics;
pub mod panel_prefs;
pub mod picker;
pub mod profiles;
pub mod services;
pub mod settings;
pub mod shell;
pub mod state;
pub mod theme;
pub mod widgets;
pub mod window;
pub mod window_prefs;
pub mod wizard;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gpui_kit::*;
use tokio::sync::{broadcast, mpsc, watch};

use crate::gui::bridge::{spawn_bridge, spawn_watcher, BridgeCmdTx, BridgeDeps, CommandRequest};
use crate::gui::services::AppServices;
use crate::host::UiEvent;
use crate::native_loop::ShutdownHandle;

// Keyboard actions (Task 3.3), handled on the RootView. Save is global;
// Undo/Redo and the zone-editing actions are gated to the "Editor" key
// context, which the root element only carries in the Editor view.
// Undo/Redo cannot be None-context: pinned keymap semantics give a
// None-context binding depth == contexts.len(), outranking every
// context-specific binding — it would hijack ctrl-z from text inputs,
// whose own "Input"-context Undo must win while typing (innermost
// context wins among context-bound bindings).
gpui_kit::actions!(
    zoneflow,
    [
        Undo,
        Redo,
        DeleteZone,
        Save,
        NudgeLeft,
        NudgeRight,
        NudgeUp,
        NudgeDown,
        ResizeLeft,
        ResizeRight,
        ResizeUp,
        ResizeDown
    ]
);

/// One configurable in-app shortcut (Task 5.10): config name, human
/// label, fixed key context (NOT user-configurable), and the GPUI
/// action name used for `Unbind` markers on rebind.
pub(crate) struct AppShortcutDef {
    pub name: &'static str,
    pub label: &'static str,
    pub context: Option<&'static str>,
    pub action_name: &'static str,
}

/// The 12 configurable in-app actions. Contexts are fixed: Save is
/// global, everything else is Editor-gated (Input precedence, Task
/// 3.3). Esc (dialog/menu dismissal) and Shift+F10 (context menu)
/// stay hardcoded — they are shell semantics, not user shortcuts.
pub(crate) const APP_SHORTCUT_DEFS: &[AppShortcutDef] = &[
    AppShortcutDef {
        name: "undo",
        label: "Undo",
        context: Some("Editor"),
        action_name: "zoneflow::Undo",
    },
    AppShortcutDef {
        name: "redo",
        label: "Redo",
        context: Some("Editor"),
        action_name: "zoneflow::Redo",
    },
    AppShortcutDef {
        name: "save",
        label: "Save",
        context: None,
        action_name: "zoneflow::Save",
    },
    AppShortcutDef {
        name: "delete_zone",
        label: "Delete zone",
        context: Some("Editor"),
        action_name: "zoneflow::DeleteZone",
    },
    AppShortcutDef {
        name: "nudge_left",
        label: "Nudge left",
        context: Some("Editor"),
        action_name: "zoneflow::NudgeLeft",
    },
    AppShortcutDef {
        name: "nudge_right",
        label: "Nudge right",
        context: Some("Editor"),
        action_name: "zoneflow::NudgeRight",
    },
    AppShortcutDef {
        name: "nudge_up",
        label: "Nudge up",
        context: Some("Editor"),
        action_name: "zoneflow::NudgeUp",
    },
    AppShortcutDef {
        name: "nudge_down",
        label: "Nudge down",
        context: Some("Editor"),
        action_name: "zoneflow::NudgeDown",
    },
    AppShortcutDef {
        name: "resize_left",
        label: "Resize left",
        context: Some("Editor"),
        action_name: "zoneflow::ResizeLeft",
    },
    AppShortcutDef {
        name: "resize_right",
        label: "Resize right",
        context: Some("Editor"),
        action_name: "zoneflow::ResizeRight",
    },
    AppShortcutDef {
        name: "resize_up",
        label: "Resize up",
        context: Some("Editor"),
        action_name: "zoneflow::ResizeUp",
    },
    AppShortcutDef {
        name: "resize_down",
        label: "Resize down",
        context: Some("Editor"),
        action_name: "zoneflow::ResizeDown",
    },
];

/// Push one binding for a concrete action type (KeyBinding::new is
/// generic over the action type, so dispatch goes through here).
fn push_binding<A: Action>(
    bindings: &mut Vec<KeyBinding>,
    key: &str,
    action: A,
    context: Option<&'static str>,
) {
    bindings.push(KeyBinding::new(leak_keystroke(key), action, context));
}

fn push_app_binding(
    bindings: &mut Vec<KeyBinding>,
    name: &str,
    key: &str,
    context: Option<&'static str>,
) {
    match name {
        "undo" => push_binding(bindings, key, Undo, context),
        "redo" => push_binding(bindings, key, Redo, context),
        "save" => push_binding(bindings, key, Save, context),
        "delete_zone" => push_binding(bindings, key, DeleteZone, context),
        "nudge_left" => push_binding(bindings, key, NudgeLeft, context),
        "nudge_right" => push_binding(bindings, key, NudgeRight, context),
        "nudge_up" => push_binding(bindings, key, NudgeUp, context),
        "nudge_down" => push_binding(bindings, key, NudgeDown, context),
        "resize_left" => push_binding(bindings, key, ResizeLeft, context),
        "resize_right" => push_binding(bindings, key, ResizeRight, context),
        "resize_up" => push_binding(bindings, key, ResizeUp, context),
        "resize_down" => push_binding(bindings, key, ResizeDown, context),
        _ => {}
    }
}

/// Bind the keyboard actions from the config map. Called from
/// bootstrap right after `gpui_kit::init` (which installs the
/// component keymaps these layer over) and from gui-tests. Actions
/// missing from the map are unbound.
/// `KeyBinding::new` requires `&'static str` keystrokes; config
/// strings are owned, so each bind leaks one small string (bounded
/// by rebind frequency — a handful of short strings per save).
fn leak_keystroke(key: &str) -> &'static str {
    Box::leak(key.to_string().into_boxed_str())
}

pub(crate) fn bind_editor_keys(
    cx: &mut App,
    shortcuts: &std::collections::BTreeMap<String, Vec<String>>,
) {
    let mut bindings: Vec<KeyBinding> = Vec::new();
    for def in APP_SHORTCUT_DEFS {
        if let Some(keys) = shortcuts.get(def.name) {
            for key in keys {
                push_app_binding(&mut bindings, def.name, key, def.context);
            }
        }
    }
    cx.bind_keys(bindings);
}

/// Rebind after a config change (Task 5.10). The pinned keymap is
/// append-only: removed keystrokes are disabled with `Unbind`
/// markers (same keystrokes + action name + context), new keystrokes
/// are appended (later bindings win at equal depth). Unbinds are
/// emitted before binds so a keystroke swapped between actions
/// resolves to the new owner.
pub(crate) fn rebind_app_shortcuts(
    cx: &mut App,
    old: &std::collections::BTreeMap<String, Vec<String>>,
    new: &std::collections::BTreeMap<String, Vec<String>>,
) {
    let mut bindings: Vec<KeyBinding> = Vec::new();
    for def in APP_SHORTCUT_DEFS {
        let old_keys: Vec<&String> = old
            .get(def.name)
            .map(|v| v.iter().collect())
            .unwrap_or_default();
        let new_keys: Vec<&String> = new
            .get(def.name)
            .map(|v| v.iter().collect())
            .unwrap_or_default();
        for key in &old_keys {
            if !new_keys.contains(key) {
                bindings.push(KeyBinding::new(
                    leak_keystroke(key),
                    Unbind(def.action_name.into()),
                    def.context,
                ));
            }
        }
    }
    for def in APP_SHORTCUT_DEFS {
        let old_keys: Vec<&String> = old
            .get(def.name)
            .map(|v| v.iter().collect())
            .unwrap_or_default();
        let new_keys: Vec<&String> = new
            .get(def.name)
            .map(|v| v.iter().collect())
            .unwrap_or_default();
        for key in &new_keys {
            if !old_keys.contains(key) {
                push_app_binding(&mut bindings, def.name, key, def.context);
            }
        }
    }
    cx.bind_keys(bindings);
}

/// Everything the GPUI bootstrap needs, created by the binary entry point
/// before `Application::run`.
pub struct GuiDeps {
    /// In-app shortcuts from the startup config (Task 5.10); rebound
    /// live when the snapshot's map changes.
    pub app_shortcuts: std::collections::BTreeMap<String, Vec<String>>,
    pub cmd_tx: BridgeCmdTx,
    pub events_rx: broadcast::Receiver<String>,
    pub to_ui_rx: mpsc::UnboundedReceiver<UiEvent>,
    pub cmd_requests_rx: mpsc::UnboundedReceiver<CommandRequest>,
    pub cmd_requests_tx: mpsc::UnboundedSender<CommandRequest>,
    pub to_ui_tx: mpsc::UnboundedSender<UiEvent>,
    pub stop_rx: watch::Receiver<bool>,
    pub shutdown: ShutdownHandle,
    pub startup_failed: Arc<AtomicBool>,
}

/// Run the GPUI application. Blocks until the app quits (explicit quit via
/// the shutdown watcher, window close → exit, or tray exit propagated
/// through `ShutdownHandle`).
pub fn run_gui_application(deps: GuiDeps) {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| bootstrap(cx, deps));
}

fn bootstrap(cx: &mut App, deps: GuiDeps) {
    gpui_kit::init(cx);
    bind_editor_keys(cx, &deps.app_shortcuts);
    apply_reduced_motion(cx);

    // Entities first: the bridge captures clones before `AppServices`
    // exists, and only touches the global after `set_global` below (the
    // callback has no yield point in between, so this is race-free).
    let app_store = cx.new(|_| state::AppStore::new());
    let editor_store = cx.new(|_| state::EditorStore::new());
    let dialog_service = cx.new(|_| state::DialogService::new());
    let canvas_store = cx.new(|cx| state::CanvasStore::new(cx));
    let apply_results = cx.new(|_| state::ApplyResultsStore::default());
    let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());

    let shutdown_task = spawn_watcher(cx, deps.stop_rx.clone());
    let bridge_task = spawn_bridge(
        cx,
        BridgeDeps {
            cmd_tx: deps.cmd_tx.clone(),
            events_rx: deps.events_rx,
            to_ui_rx: deps.to_ui_rx,
            cmd_requests_rx: deps.cmd_requests_rx,
            app_store: app_store.clone(),
            canvas_store: canvas_store.clone(),
        },
    );

    let quit_subscription = {
        let shutdown = deps.shutdown.clone();
        let bridge_cmd_tx = deps.cmd_tx.clone();
        cx.on_app_quit(move |app| {
            // Phase 1 (synchronous, before the async shutdown block):
            // cancel any in-flight async window open and answer pending
            // dirty-confirm waiters with Err("quitting") immediately, so
            // they reply Cancel instead of hanging until AppServices
            // drops at final teardown.
            if app.has_global::<AppServices>() {
                let waiters = {
                    let s = app.global_mut::<AppServices>();
                    s.window_opening = false;
                    s.open_generation = s.open_generation.wrapping_add(1);
                    s.open_task = None;
                    std::mem::take(&mut s.open_waiters)
                };
                for waiter in waiters {
                    let _ = waiter.send(Err("quitting".to_string()));
                }
            }
            // Release the bridge's worker sender NOW, while the app is
            // still alive. GPUI does not guarantee foreground-task futures
            // are dropped when the app quits, and a leaked sender would
            // keep the worker (and its timed join) waiting forever.
            if let Ok(mut slot) = bridge_cmd_tx.lock() {
                let _released = slot.take();
            }
            let shutdown = shutdown.clone();
            async move {
                shutdown.trigger();
            }
        })
    };

    cx.set_global(AppServices {
        app_store: app_store.clone(),
        editor_store: editor_store.clone(),
        dialog_service: dialog_service.clone(),
        canvas_store: canvas_store.clone(),
        apply_results,
        resizable_state,
        cmd_requests_tx: deps.cmd_requests_tx,
        to_ui_tx: deps.to_ui_tx,
        shutdown: deps.shutdown.clone(),
        startup_failed: deps.startup_failed.clone(),
        bridge_task: Some(bridge_task),
        shutdown_task: Some(shutdown_task),
        exit_task: None,
        quit_subscription: Some(quit_subscription),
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

    let closed_sub = window::register_window_closed_observer(cx);
    cx.global_mut::<AppServices>().window_closed_sub = Some(closed_sub);

    // Initial appearance (pre-window; re-applied with a window at open so
    // System mode resolves against the real appearance).
    let pref = editor_store.read(cx).appearance.clone();
    theme::apply_appearance(cx, None, &pref);

    // Shutdown may already have fired (native init failure before GPUI
    // started): do not flash a window.
    if !*deps.stop_rx.borrow() {
        if let Err(e) = window::open_editor_window(cx, window::OpenMode::Bootstrap) {
            tracing::error!(error = %e, "failed to open editor window");
            deps.startup_failed.store(true, Ordering::SeqCst);
            deps.shutdown.trigger();
            cx.quit();
        }
    }
}

/// Honour the OS animation preference: GPUI defaults to animations on, so
/// query `SPI_GETCLIENTAREAANIMATION` (inverted) at startup.
fn apply_reduced_motion(cx: &mut App) {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
        };
        let mut animations_enabled = windows::core::BOOL(0);
        // SAFETY: `pv_param` points to a writable BOOL for this action;
        // `ui_param` is unused (0) and no update flags are requested.
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                Some(&mut animations_enabled as *mut _ as *mut std::ffi::c_void),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        };
        if ok.is_ok() {
            cx.set_reduce_motion(!animations_enabled.as_bool());
        }
    }
    #[cfg(not(windows))]
    {
        let _ = cx;
    }
}

#[cfg(all(test, feature = "gui-test"))]
mod gui_tests {
    // Explicit imports only: `use super::*` would glob in `gpui_kit::*`,
    // whose `test` macro shadows the builtin inside `#[gpui_kit::test]`'s
    // expansion and recurses forever.
    use crate::gui::{shell, state};
    use gpui_kit::test::{TestInput, TestQueryExt, TestWindowExt};
    use gpui_kit::{point, px, size, AppContext, Bounds, Context, Window};

    fn build_root(window: &mut Window, cx: &mut Context<shell::RootView>) -> shell::RootView {
        // Components require the theme/global layers to be initialized.
        gpui_kit::init(cx);
        let app_store = cx.new(|_| state::AppStore::new());
        let editor_store = cx.new(|_| state::EditorStore::new());
        let dialog_service = cx.new(|_| state::DialogService::new());
        let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
        let canvas_store = cx.new(|cx| state::CanvasStore::new(cx));
        shell::RootView::new(
            window,
            cx,
            app_store,
            editor_store,
            dialog_service,
            resizable_state,
            canvas_store,
        )
    }

    /// Phase 1 harness spike: proves `#[gpui_kit::test]` + `TestAppContext`
    /// run on Windows CI before later phases rely on them.
    #[gpui_kit::test]
    fn harness_runs(cx: &mut gpui_kit::TestAppContext) {
        let _window = cx.add_empty_window();
    }

    /// 100/150/200% scale at FHD/QHD/4K must lay out and render without
    /// panicking. `VisualTestContext` exposes the window-level forms of
    /// `TestAppContext::simulate_window_resize` / `simulate_window_scale_factor_change`.
    /// Stage math is unit-tested separately in ui_core.
    #[gpui_kit::test]
    fn root_view_handles_resize_and_scale_matrix(cx: &mut gpui_kit::TestAppContext) {
        let (_root, window) = cx.add_window_view(build_root);
        for (w, h) in [(1920.0, 1080.0), (2560.0, 1440.0), (3840.0, 2160.0)] {
            for scale in [1.0_f32, 1.5, 2.0] {
                window.simulate_scale_factor_change(scale);
                window.simulate_resize(size(px(w), px(h)));
                window.update(|window, cx| window.render_frame(cx));
            }
        }
    }

    /// The nav controls must be in the accessibility tree with their labels.
    #[gpui_kit::test]
    fn nav_controls_are_accessible(cx: &mut gpui_kit::TestAppContext) {
        let (_root, window) = cx.add_window_view(build_root);
        window.update(|window, cx| window.render_frame(cx));
        for label in ["Home", "Editor", "Hotkeys", "Settings"] {
            let found = window.update(|window, _cx| window.try_find_by_label(label).is_some());
            assert!(found, "missing a11y label: {label}");
        }
    }

    /// Text composition through the real input handler (TestInput).
    #[gpui_kit::test]
    fn input_handler_commits_text(cx: &mut gpui_kit::TestAppContext) {
        let (_root, window) = cx.add_window_view(build_root);
        window.update(|window, cx| {
            let input = cx.new(|cx| gpui_kit::component::input::InputState::new(window, cx));
            let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(200.0), px(20.0)));
            let handler = gpui_kit::ElementInputHandler::new(bounds, input.clone());
            let mut test_input = TestInput::new(handler, window);
            test_input.commit_text("hello", cx);
            assert_eq!(input.read(cx).value().to_string(), "hello");
        });
    }

    /// Regression (Task 1.1 follow-up): with no `AppServices` global set,
    /// `run_command_capture` must still invoke its callback exactly once
    /// with `Err` — synchronously — instead of silently dropping it. The
    /// settings hotkey save relies on this to clear its pending state.
    #[gpui_kit::test]
    fn run_command_capture_fires_once_with_err_when_services_unavailable(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (_root, window) = cx.add_window_view(build_root);
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = calls.clone();
        window.update(|_, app| {
            crate::gui::commands::run_command_capture(
                app,
                crate::api::commands::CommandPayload::StatusGet,
                move |_app, result| {
                    recorded.lock().unwrap().push(format!("{result:?}"));
                },
            );
        });
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "callback must fire exactly once: {calls:?}");
        assert!(
            calls[0].contains("Internal"),
            "expected an Internal error, got: {}",
            calls[0]
        );
    }

    /// Regression (Task 1.1 follow-up): when the bridge sender is dead
    /// (receiver dropped), the spawned dispatch fails — the callback must
    /// still fire exactly once with `Err` so callers can settle state set
    /// up before dispatch (e.g. clear a pending hotkey save) instead of
    /// being stranded forever.
    #[gpui_kit::test]
    fn run_command_capture_fires_once_with_err_when_send_fails(cx: &mut gpui_kit::TestAppContext) {
        let (_root, window) = cx.add_window_view(build_root);
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = calls.clone();
        window.update(|_, app| {
            // A command channel whose receiver is already gone: every send
            // fails, exactly like a torn-down bridge.
            let (cmd_requests_tx, cmd_requests_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
            drop(cmd_requests_rx);
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::host::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            let app_store = app.new(|_| state::AppStore::new());
            let editor_store = app.new(|_| state::EditorStore::new());
            let dialog_service = app.new(|_| state::DialogService::new());
            let canvas_store = app.new(|cx| state::CanvasStore::new(cx));
            let apply_results = app.new(|_| state::ApplyResultsStore::default());
            let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
            app.set_global(crate::gui::services::AppServices {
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
            crate::gui::commands::run_command_capture(
                app,
                crate::api::commands::CommandPayload::StatusGet,
                move |_app, result| {
                    recorded.lock().unwrap().push(format!("{result:?}"));
                },
            );
        });
        cx.run_until_parked();
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "callback must fire exactly once: {calls:?}");
        assert!(
            calls[0].contains("Internal"),
            "expected an Internal error, got: {}",
            calls[0]
        );
    }
}
