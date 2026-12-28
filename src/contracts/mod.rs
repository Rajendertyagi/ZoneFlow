//! Pure shared contracts and OS-free helper types (Layer 1).
//!
//! Modules here must never import `platform`, `api`, `gui`, `windows::`,
//! or `gpui_kit::`. Upper layers depend downward on `contracts`.

pub mod app_text;
pub mod commands;
pub mod dto;
pub mod host_ops;
pub mod hotkeys;
pub mod shutdown;
pub mod ui;
