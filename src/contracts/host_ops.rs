//! Cross-layer OS window/accessibility helpers (Layer 1).
//!
//! Keeps `gui/` independent of `host.rs` (Layer 2 / Win32). The binary injects
//! the real Windows implementation at startup via `GuiDeps`.

use std::sync::Arc;

/// OS-level window and accessibility hooks required by the GPUI shell.
pub trait HostWindowOps: Send + Sync {
    /// Query the OS reduced-motion preference (`None` if unavailable).
    fn prefers_reduced_motion(&self) -> Option<bool>;

    /// Restore this process's own visible maximized window (`SW_RESTORE`).
    fn restore_own_maximized_window(&self);

    /// Restore this process's own visible minimized (iconic) window (`SW_RESTORE`).
    fn restore_own_minimized_window(&self);
}

/// No-op implementation for headless tests.
#[derive(Debug, Default)]
pub struct NoopHostWindowOps;

impl NoopHostWindowOps {
    pub fn arc() -> Arc<dyn HostWindowOps> {
        Arc::new(Self)
    }
}

impl HostWindowOps for NoopHostWindowOps {
    fn prefers_reduced_motion(&self) -> Option<bool> {
        None
    }

    fn restore_own_maximized_window(&self) {}

    fn restore_own_minimized_window(&self) {}
}
