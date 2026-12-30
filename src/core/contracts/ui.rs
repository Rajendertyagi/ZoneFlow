//! Pure native->GUI event and navigation contract types (Layer 1).

use tokio::sync::oneshot;

/* ============================ UI events ================================== */

/// Which editor view a tray focus request targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Home,
    Editor,
    Dock,
    Hotkeys,
    Settings,
}

/// What a dirty-draft confirmation is protecting. The profile-switch,
/// exit and apply flows all offer Save / Discard / Cancel: "discard" and
/// "save first" both proceed but differ in whether the draft reaches disk
/// (Task 1.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirtyIntent {
    SwitchProfile,
    Exit,
    /// Toolbar/Home Apply or Launch & Arrange on a dirty draft (Task 4.2):
    /// offers Save / Discard / Cancel like Exit, but the guarded operation
    /// is retried instead of exiting.
    Apply,
}

/// The user's answer to a dirty-draft confirmation. `Save` means the draft
/// must be persisted before the guarded operation retries clean; `Discard`
/// retries with the draft reverted; `Cancel` aborts with no state change.
/// The tray switch consumer dispatches Save itself and only applies after
/// the Save reply succeeds (see `native_loop::poll_pending_save_for_switch`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirtyOutcome {
    Save,
    Discard,
    Cancel,
}

impl DirtyOutcome {
    /// Whether the guarded operation should proceed.
    pub fn proceed(self) -> bool {
        matches!(self, DirtyOutcome::Save | DirtyOutcome::Discard)
    }
}

/// Events from the native thread (tray, hotkeys, init lifecycle) to the UI.
/// Sent over an unbounded channel, so the native message pump never blocks.
pub enum UiEvent {
    /// Tray "Open editor…" / "Settings…" — activate the window or open it.
    FocusEditor { view: View },
    /// Native initialisation failed; the shutdown sequence is already running.
    ShutdownRequested,
    /// The native loop is constructed and about to pump; hotkey registration
    /// is complete, so a state refresh now sees the final failure list.
    NativeReady,
    /// A tray profile switch or a tray/hotkey Exit hit a dirty draft (D2).
    /// `Save` = persist first, then proceed clean; `Discard` = proceed with
    /// the draft reverted; `Cancel` (or a dropped sender) = abort.
    /// `profile` is the switch target name (empty for Exit/Apply).
    /// `worker_dirty` is the worker's own dirty flag from the exit probe:
    /// the GUI decides on it alone only in combination with its live form
    /// state, which the native side cannot see (Task 1.6).
    DirtyConfirm {
        profile: String,
        intent: DirtyIntent,
        worker_dirty: bool,
        reply: oneshot::Sender<DirtyOutcome>,
    },
}
