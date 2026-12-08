//! Appearance: mode + preset persistence, GPUI theme registration, and
//! the canvas token vocabulary.
//!
//! The two presets ship as the original registry-style JSON (embedded
//! verbatim). At startup each preset is converted to a gpui `ThemeSet`
//! (light + dark `ThemeConfig`s) and registered; applying a preset swaps
//! the Theme global's light/dark configs and switches mode. Canvas-only
//! tokens (`canvas-*`, `scrim`) have no GPUI theme key, so they live in a
//! separate [`CanvasTokens`] global read by the Phase 3 canvas.

use std::path::PathBuf;

use gpui_kit::component::theme::{Theme, ThemeMode, ThemeRegistry};
use gpui_kit::*;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

mod apply;
mod canvas_tokens;
mod presets;

pub use apply::{
    apply_appearance, load_preference, save_preference, AppearanceMode, AppearancePreference,
};
pub use canvas_tokens::CanvasTokens;
pub(crate) use canvas_tokens::{parse_color, parse_color_or};
