//! Cross-layer shutdown signal interface (Layer 1).
//!
//! Allows the GUI layer to trigger and query application shutdown without
//! importing the Win32 `native_loop` implementation (`ShutdownHandle`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Idempotent, thread-safe shutdown signal.
pub trait ShutdownSignal: Send + Sync {
    /// Initiate application shutdown. Safe to call multiple times from any thread.
    fn trigger(&self);

    /// Returns `true` once shutdown has been triggered.
    fn is_shutting_down(&self) -> bool;
}

/// Lightweight in-memory [`ShutdownSignal`] for tests and headless contexts.
#[derive(Debug, Default)]
pub struct AtomicShutdownSignal {
    triggered: AtomicBool,
}

impl AtomicShutdownSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn arc() -> Arc<dyn ShutdownSignal> {
        Arc::new(Self::new())
    }
}

impl ShutdownSignal for AtomicShutdownSignal {
    fn trigger(&self) {
        self.triggered.store(true, Ordering::SeqCst);
    }

    fn is_shutting_down(&self) -> bool {
        self.triggered.load(Ordering::SeqCst)
    }
}
