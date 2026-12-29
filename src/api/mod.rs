//! API layer: DTOs, authoritative state and the command worker.
//!
//! The HTTP/SSE transport and its router are gone; the GPUI frontend talks to
//! the worker in-process over the `Command` channel plus the state-change
//! broadcast.

pub mod commands;
pub mod dock;
pub mod dto;
pub mod last_zones;
pub mod sidecar;
pub mod state;
pub mod worker;

pub use crate::core::contracts::commands::ApiError;
