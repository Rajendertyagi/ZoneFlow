//! Platform / OS layer (Layer 2 — Win32, tray, hotkeys, process & window ops).
//!
//! All `unsafe` Win32 FFI lives inside this layer (plus `native_loop.rs`,
//! which moves here in Phase 4). Must never import `api` or `gui`.

pub mod apps;
pub mod autostart;
pub mod host;
pub mod launcher;
pub mod system;
pub mod win32;
