//! API layer: DTOs, authoritative state and the command worker.
//!
//! The HTTP/SSE transport and its router are gone; the GPUI frontend talks to
//! the worker in-process over the `Command` channel plus the state-change
//! broadcast.

pub mod commands;
pub mod dto;
pub mod last_zones;
pub mod sidecar;
pub mod state;
pub mod worker;

/// Error type returned by worker commands. The GPUI UI surfaces it as
/// notification text; no HTTP status mapping remains.
#[derive(Debug)]
pub enum ApiError {
    /// Dirty draft; save or discard first.
    DirtyState,
    /// Malformed or rejected input.
    BadRequest(String),
    /// Named resource missing.
    NotFound(String),
    /// Internal failure (serialization, disk I/O, …).
    Internal(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::DirtyState => write!(f, "unsaved changes — save or discard first"),
            ApiError::BadRequest(message) => write!(f, "{message}"),
            ApiError::NotFound(what) => write!(f, "{what} not found"),
            ApiError::Internal(message) => write!(f, "{message}"),
        }
    }
}
