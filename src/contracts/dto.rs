//! Pure shared data-transfer structs (Layer 1).
//!
//! Kept in `contracts` so `ui_core`, `native_loop`, `api`, and `gui` share
//! wire/UI shapes without upward imports into `api/`.

use crate::config::{LaunchMode, TabBehavior, Zone};
use serde::{Deserialize, Serialize};

/* ------------------------------- geometry -------------------------------- */

/// Wire form of `engine_core::Rect` (screen pixels).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RectDto {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl From<&crate::engine_core::Rect> for RectDto {
    fn from(r: &crate::engine_core::Rect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        }
    }
}

/* --------------------------------- zone ---------------------------------- */

/// Wire form of a zone. Mirrors every persisted field so the inspector can
/// round-trip a zone without losing rules.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ZoneDto {
    pub id: i32,
    pub label: String,
    pub exe: String,
    /// Full path used for strict window matching. With a launcher set this is
    /// only an identification override — never a launch target.
    pub path: String,
    /// Optional `.bat`/`.cmd` script executed instead of the executable.
    #[serde(default)]
    pub launcher_path: String,
    /// Whether the script's console is visible (default true).
    #[serde(default = "crate::config::default_launcher_show_console")]
    pub launcher_show_console: bool,
    pub launch_mode: LaunchMode,
    pub title_match: String,
    pub url: String,
    pub tab_behavior: TabBehavior,
    pub macro_enabled: bool,
    pub trigger_title: String,
    pub macro_text: String,
    pub notes: String,
    pub key_delay: u32,
    /// Per-zone gap in pixels (0..=20). Missing in old payloads — defaults 0.
    #[serde(default)]
    pub gap: i32,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Default for ZoneDto {
    fn default() -> Self {
        Self::from(&Zone::default())
    }
}

impl From<&Zone> for ZoneDto {
    fn from(z: &Zone) -> Self {
        Self {
            id: z.id,
            label: z.label.clone(),
            exe: z.exe.clone(),
            path: z.path.clone(),
            launcher_path: z.launcher_path.clone(),
            launcher_show_console: z.launcher_show_console,
            launch_mode: z.launch_mode,
            title_match: z.title_match.clone(),
            url: z.url.clone(),
            tab_behavior: z.tab_behavior,
            macro_enabled: z.macro_enabled,
            trigger_title: z.trigger_title.clone(),
            macro_text: z.macro_text.clone(),
            notes: z.notes.clone(),
            key_delay: z.key_delay,
            gap: z.gap,
            x: z.x,
            y: z.y,
            w: z.w,
            h: z.h,
        }
    }
}

impl From<ZoneDto> for Zone {
    fn from(d: ZoneDto) -> Self {
        Self {
            id: d.id,
            label: d.label,
            exe: d.exe,
            path: d.path,
            launcher_path: d.launcher_path,
            launcher_show_console: d.launcher_show_console,
            launch_mode: d.launch_mode,
            title_match: d.title_match,
            url: d.url,
            tab_behavior: d.tab_behavior,
            macro_enabled: d.macro_enabled,
            trigger_title: d.trigger_title,
            macro_text: d.macro_text,
            notes: d.notes,
            key_delay: d.key_delay,
            gap: d.gap,
            x: d.x,
            y: d.y,
            w: d.w,
            h: d.h,
        }
    }
}
