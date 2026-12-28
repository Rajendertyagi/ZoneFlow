//! Application-level services stored in a GPUI global.
//!
//! Survives window minimize/recreate: stores, bridge/watcher tasks,
//! subscriptions and window bookkeeping live here, not in the root view.
//! Stored **only** via `cx.set_global` — never inside a task that
//! AppServices itself holds (that cycle would leak the bridge's `cmd_tx`
//! clone and hang the worker join).

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use gpui_kit::*;
use tokio::sync::mpsc::UnboundedSender;

use crate::core::contracts::shutdown::ShutdownSignal;
use crate::core::contracts::ui::UiEvent;
use crate::gui::bridge::CommandRequest;
use crate::gui::settings::SettingsForm;
use crate::gui::state::{AppStore, ApplyResultsStore, CanvasStore, DialogService, EditorStore};

pub struct AppServices {
    pub app_store: Entity<AppStore>,
    pub editor_store: Entity<EditorStore>,
    pub dialog_service: Entity<DialogService>,
    pub canvas_store: Entity<CanvasStore>,
    pub apply_results: Entity<ApplyResultsStore>,
    /// Panel layout state for the resizable shell; app-level so pane sizes
    /// survive window minimize/recreate.
    pub resizable_state: Entity<gpui_kit::component::ResizableState>,

    /// View → bridge command requests.
    pub cmd_requests_tx: UnboundedSender<CommandRequest>,
    /// Keeps the native→UI channel open after the native thread exists;
    /// the sender half lives here so the channel only closes with the app.
    pub to_ui_tx: UnboundedSender<UiEvent>,

    /// Direct shutdown trigger for the close flow (after persist + save).
    pub shutdown: Arc<dyn ShutdownSignal>,
    /// Set (before triggering anything) on native-init, window-open,
    /// thread-spawn and GPU-panic failures. Read by main after `run`
    /// returns for the exit code and fatal dialog.
    pub startup_failed: Arc<AtomicBool>,

    pub bridge_task: Option<Task<()>>,
    pub shutdown_task: Option<Task<()>>,
    pub exit_task: Option<Task<()>>,
    pub quit_subscription: Option<Subscription>,
    /// Registered once at app level; clears window bookkeeping and resolves
    /// dialogs when a window goes away.
    pub window_closed_sub: Option<Subscription>,
    /// Per-window appearance observer; re-registered on each window open
    /// (filled in Phase 2 with theme handling).
    pub appearance_sub: Option<Subscription>,

    pub window_open: bool,
    pub window_handle: Option<AnyWindowHandle>,
    /// Async `open_window` in flight (Phase 1 gpui-kit 1.0 migration):
    /// set synchronously before spawn, cleared by the completion task or
    /// by `cleanup_closed_window` / `on_app_quit`. While set (and
    /// `window_open` false) `window_handle` holds the provisional handle
    /// captured in the builder.
    pub window_opening: bool,
    /// Monotonic generation of the current open attempt; bumped on every
    /// spawn and on every cancellation cleanup so a stale completion can
    /// be recognized (belt-and-braces: dropping `open_task` is the sole
    /// cancellation mechanism).
    pub open_generation: u64,
    /// Completion task awaiting the kit's async `open_window`; stored so
    /// dropping it (cleanup/quit) cancels the pending open. Never
    /// replaced mid-flight (the `window_opening` guard prevents a second
    /// spawn).
    pub open_task: Option<Task<()>>,
    /// `show_dirty_confirm` waiters blocked on an in-flight open;
    /// drained with Ok/Err by the completion task, with Err by the
    /// window-closed cleanup and by `on_app_quit`.
    pub open_waiters: Vec<tokio::sync::oneshot::Sender<Result<(), String>>>,
    pub close_in_progress: bool,
    pub exiting: bool,
    pub last_window_bounds: Option<WindowBounds>,
    /// The live SettingsForm of the open window, registered by `RootView`
    /// so the close flow can apply unsaved form edits before persisting
    /// (Task 1.5-B). `None` whenever no window is open (cleared by the
    /// window-closed observer; a recreated window re-registers its form).
    pub settings_form: Option<Entity<SettingsForm>>,
}

impl Global for AppServices {}
