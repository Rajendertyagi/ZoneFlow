//! Pure Core layer (Layer 1 — OS-free, GPUI-free).
//!
//! Contains shared cross-layer contracts, persisted config schema/I/O,
//! pure layout/geometry math, and UI-core workflow helpers.
//! Must never import `platform`, `api`, `gui`, `windows::`, or `gpui_kit::`.

pub mod config;
pub mod contracts;
pub mod dock;
pub mod engine_core;
pub mod ui_core;
pub mod web_panel;
