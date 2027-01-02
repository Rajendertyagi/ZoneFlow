//! Platform / OS layer (Layer 2 — Win32, tray, hotkeys, process & window ops).
//!
//! All `unsafe` Win32 FFI lives inside this layer. Must never import `api` or `gui`.

pub mod apps;
pub mod autostart;
pub mod host;
pub mod launcher;
pub mod native;
pub mod system;
pub mod web_panel;
pub mod win32;
