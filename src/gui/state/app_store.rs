use super::*;

/// Bridge health from the UI's point of view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    /// No snapshot received yet.
    Connecting,
    /// Bridge alive; snapshots flowing.
    Connected,
    /// Worker unreachable (channel closed / reply lost). The last snapshot
    /// stays on screen and exit still works (force-exit path).
    Lost,
}

/// Tone of the last status-bar message (mirrors the last notification).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusTone {
    Neutral,
    Error,
}

/// Mirror of the worker's authoritative state, for rendering.
pub struct AppStore {
    pub snapshot: Option<StateSnapshot>,
    pub connection: ConnectionState,
    /// Latest notification mirrored into the status bar (Task 7.2):
    /// shown until the next notification replaces it (no auto-expire).
    pub last_status_message: Option<(String, StatusTone)>,
}

impl AppStore {
    pub fn new() -> Self {
        Self {
            snapshot: None,
            connection: ConnectionState::Connecting,
            last_status_message: None,
        }
    }

    pub fn apply_snapshot(&mut self, snapshot: StateSnapshot, cx: &mut Context<Self>) {
        self.snapshot = Some(snapshot);
        self.connection = ConnectionState::Connected;
        cx.notify();
    }

    pub fn set_lost(&mut self, cx: &mut Context<Self>) {
        if self.connection != ConnectionState::Lost {
            self.connection = ConnectionState::Lost;
            cx.notify();
        }
    }

    pub fn is_lost(&self) -> bool {
        self.connection == ConnectionState::Lost
    }

    /// The persisted close behaviour, defaulting to `Ask` before any
    /// snapshot has arrived.
    pub fn close_action(&self) -> CloseAction {
        self.snapshot
            .as_ref()
            .map(|s| s.draft.close_action)
            .unwrap_or(CloseAction::Ask)
    }
}

impl Default for AppStore {
    fn default() -> Self {
        Self::new()
    }
}
