use super::presets::AMBER_JSON;
use super::*;

/// Canvas token vocabulary (from the preset's `canvas-*`/`scrim` keys).
/// Read by the Phase 3 canvas; stored as a GPUI global so window recreate
/// does not lose it.
#[derive(Clone, Debug)]
pub struct CanvasTokens {
    pub bg: Rgba,
    pub grid: Rgba,
    pub zone_stroke: Rgba,
    pub zone_selected: Rgba,
    pub zone_drop: Rgba,
    pub zone_merge: Rgba,
    pub handle_shared: Rgba,
    pub handle_outer: Rgba,
    pub preview: Rgba,
    pub label_bg: Rgba,
    pub label_fg: Rgba,
    pub scrim: Rgba,
}

impl Default for CanvasTokens {
    /// Preset-derived fallback (amber dark), used only if the CanvasTokens
    /// global was never set (e.g. a paint before `apply_appearance` ran).
    /// Previously this was all-opaque-black, which made any such paint
    /// dark-on-dark (#1). Cached after first use; the fallback is logged
    /// once when taken.
    fn default() -> Self {
        static FALLBACK: std::sync::OnceLock<CanvasTokens> = std::sync::OnceLock::new();
        FALLBACK
            .get_or_init(|| {
                tracing::warn!(
                    "CanvasTokens global unset; using amber-dark preset fallback tokens"
                );
                let value: Value = serde_json::from_str(AMBER_JSON).expect("embedded amber parses");
                canvas_tokens_for(&value, true)
            })
            .clone()
    }
}

impl Global for CanvasTokens {}

/// Parse `#rgb`, `#rrggbb`, `#rrggbbaa`, or `rgba(r, g, b, a)` into `Rgba`.
/// Returns `None` for anything unrecognised — callers supply a meaningful
/// fallback via [`parse_color_or`] instead of silently painting black.
pub(crate) fn parse_color(value: &str) -> Option<Rgba> {
    let value = value.trim();
    if let Some(hex) = value.strip_prefix('#') {
        let channel = |s: &str| u8::from_str_radix(s, 16).ok().map(|v| v as f32 / 255.0);
        return match hex.len() {
            3 => Some(Rgba {
                r: channel(&hex[0..1].repeat(2))?,
                g: channel(&hex[1..2].repeat(2))?,
                b: channel(&hex[2..3].repeat(2))?,
                a: 1.0,
            }),
            6 => Some(Rgba {
                r: channel(&hex[0..2])?,
                g: channel(&hex[2..4])?,
                b: channel(&hex[4..6])?,
                a: 1.0,
            }),
            8 => Some(Rgba {
                r: channel(&hex[0..2])?,
                g: channel(&hex[2..4])?,
                b: channel(&hex[4..6])?,
                a: channel(&hex[6..8])?,
            }),
            _ => None,
        };
    }
    if let Some(inner) = value
        .strip_prefix("rgba(")
        .and_then(|v| v.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').collect();
        if parts.len() == 4 {
            let num = |i: usize, scale: f32| parts[i].trim().parse::<f32>().ok().map(|v| v / scale);
            return Some(Rgba {
                r: num(0, 255.0)?.clamp(0.0, 1.0),
                g: num(1, 255.0)?.clamp(0.0, 1.0),
                b: num(2, 255.0)?.clamp(0.0, 1.0),
                a: num(3, 1.0)?.clamp(0.0, 1.0),
            });
        }
    }
    None
}

/// [`parse_color`] with a caller-supplied fallback for bogus input.
/// Warns once per distinct bogus value (paint paths call this per frame).
pub(crate) fn parse_color_or(value: &str, fallback: Rgba) -> Rgba {
    if let Some(color) = parse_color(value) {
        return color;
    }
    static WARNED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let warned = WARNED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let mut seen = warned.lock().unwrap_or_else(|p| p.into_inner());
    if seen.insert(value.to_string()) {
        tracing::warn!(value, "unrecognised colour; using fallback");
    }
    fallback
}

pub(crate) fn preset_mode_map<'a>(preset: &'a Value, mode: &str) -> Option<&'a Map<String, Value>> {
    preset.get("cssVars")?.get(mode)?.as_object()
}

pub(crate) fn canvas_tokens_for(preset: &Value, dark: bool) -> CanvasTokens {
    let mode = if dark { "dark" } else { "light" };
    let Some(map) = preset_mode_map(preset, mode) else {
        return CanvasTokens::default();
    };
    // Per-token fallbacks from the same mode map: a missing/bogus canvas
    // key degrades to its closest generic token, never silent black.
    let get = |key: &str, fallback_key: &str| -> Rgba {
        let fallback = map
            .get(fallback_key)
            .and_then(Value::as_str)
            .and_then(parse_color)
            .unwrap_or(Rgba {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            });
        match map.get(key).and_then(Value::as_str) {
            Some(raw) => parse_color_or(raw, fallback),
            None => {
                tracing::warn!(key, fallback_key, "canvas token missing; using fallback");
                fallback
            }
        }
    };
    CanvasTokens {
        bg: get("canvas-bg", "background"),
        grid: get("canvas-grid", "border"),
        zone_stroke: get("canvas-zone-stroke", "border"),
        zone_selected: get("canvas-zone-selected", "primary"),
        zone_drop: get("canvas-zone-drop", "primary"),
        zone_merge: get("canvas-zone-merge", "accent"),
        handle_shared: get("canvas-handle-shared", "primary"),
        handle_outer: get("canvas-handle-outer", "primary"),
        preview: get("canvas-preview", "primary"),
        label_bg: get("canvas-label-bg", "popover"),
        label_fg: get("canvas-label-fg", "foreground"),
        scrim: get("scrim", "background"),
    }
}

#[cfg(all(test, feature = "gui-test"))]
mod tests {
    // Explicit imports only: glob-importing `gpui_kit::*` here shadows the
    // builtin `#[test]` inside the gpui test macro's own expansion and
    // recurses forever (gpui-kit lib.rs warns about exactly this).
    use super::super::presets::{AMBER_JSON, CAFFEINE_JSON};
    use super::{canvas_tokens_for, parse_color, parse_color_or, CanvasTokens};
    use serde_json::Value;

    #[gpui_kit::test]
    fn canvas_tokens_parse_dark_amber() {
        let value: Value = serde_json::from_str(AMBER_JSON).unwrap();
        let tokens = canvas_tokens_for(&value, true);
        assert_eq!(tokens.zone_selected, parse_color("#f59e0b").unwrap());
        assert_eq!(tokens.bg, parse_color("#070b14").unwrap());
        assert_eq!(tokens.label_fg, parse_color("#fbbf24").unwrap());
    }

    /// Task 3.13 (#53): the unset-global fallback is the amber-dark
    /// preset, never all-black; a missing canvas key falls back to its
    /// generic counterpart token instead of black.
    /// F4: caffeine dark resolves the designed light-tan label colour.
    #[gpui_kit::test]
    fn canvas_tokens_parse_dark_caffeine() {
        let value: Value = serde_json::from_str(CAFFEINE_JSON).unwrap();
        let tokens = canvas_tokens_for(&value, true);
        assert_eq!(tokens.label_fg, parse_color("#e6bd94").unwrap());
        assert_eq!(tokens.bg, parse_color("#181512").unwrap());
    }

    #[gpui_kit::test]
    fn canvas_tokens_default_is_amber_dark_and_missing_keys_fall_back() {
        let fallback = CanvasTokens::default();
        assert_eq!(fallback.bg, parse_color("#070b14").unwrap());
        assert_eq!(fallback.label_fg, parse_color("#fbbf24").unwrap());
        assert_ne!(fallback.bg, parse_color("#000000").unwrap());

        let mut value: Value = serde_json::from_str(AMBER_JSON).unwrap();
        value["cssVars"]["dark"]
            .as_object_mut()
            .unwrap()
            .remove("canvas-label-fg");
        let tokens = canvas_tokens_for(&value, true);
        // label_fg falls back to the mode's `foreground` (#e6edf7 dark amber).
        assert_eq!(tokens.label_fg, parse_color("#e6edf7").unwrap());
    }

    #[gpui_kit::test]
    fn parse_color_formats() {
        let hex6 = parse_color("#ff8000").unwrap();
        assert!((hex6.r - 1.0).abs() < 1e-4);
        assert!((hex6.g - 0.5019).abs() < 1e-2);
        assert_eq!(hex6.a, 1.0);

        let hex8 = parse_color("#11223344").unwrap();
        assert!((hex8.a - 0.2667).abs() < 1e-2);

        let rgba = parse_color("rgba(255, 128, 0, 0.5)").unwrap();
        assert!((rgba.r - 1.0).abs() < 1e-4);
        assert!((rgba.a - 0.5).abs() < 1e-4);

        // Bogus input is None (never silent black); parse_color_or
        // substitutes the caller-supplied fallback.
        assert_eq!(parse_color("bogus"), None);
        let fallback = parse_color("#123456").unwrap();
        assert_eq!(parse_color_or("bogus", fallback), fallback);
        assert_eq!(parse_color_or("#ff8000", fallback), hex6);
    }
}
