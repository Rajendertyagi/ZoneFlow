use super::canvas_tokens::preset_mode_map;
use super::*;

pub(crate) const AMBER_JSON: &str = include_str!("../themes/zoneflow-amber.json");
pub(crate) const CAFFEINE_JSON: &str = include_str!("../themes/caffeine.json");

pub(crate) fn preset_json(preset: &str) -> Option<&'static str> {
    match preset {
        "caffeine" => Some(CAFFEINE_JSON),
        "zoneflow-amber" => Some(AMBER_JSON),
        _ => None,
    }
}

/// Map one preset mode's tokens onto gpui `ThemeConfig` color keys.
/// Tokens with no GPUI equivalent (`canvas-*`, `muted-foreground-faint`,
/// `primary-hover` states beyond the mapped ones) are handled by
/// [`CanvasTokens`] or dropped (documented in the plan §6.8).
fn convert_colors(src: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let mut set = |key: &str, preset_key: &str| {
        if let Some(v) = src.get(preset_key) {
            out.insert(key.to_string(), v.clone());
        }
    };

    set("background", "background");
    set("foreground", "foreground");
    set("group_box.background", "card");
    set("group_box.foreground", "card-foreground");
    set("group_box.title.foreground", "foreground");
    set("popover.background", "popover");
    set("popover.foreground", "popover-foreground");

    set("primary.background", "primary");
    set("primary.hover.background", "primary-hover");
    set("primary.foreground", "primary-foreground");
    set("button.primary.background", "primary");
    set("button.primary.hover.background", "primary-hover");
    set("button.primary.foreground", "primary-foreground");
    // The *generic* button (the default variant) is a subtle control, not the
    // primary action: mapping it to `primary` painted every button orange.
    // `muted` keeps it quiet; toggle groups mark their active button via
    // `selected()` (accent active bg below), distinct from muted in every
    // preset/mode (#9/#13).
    set("button.background", "muted");
    set("button.hover.background", "accent");
    set("button.active.background", "accent");
    set("button.foreground", "foreground");

    set("secondary.background", "secondary");
    set("secondary.hover.background", "accent");
    set("secondary.active.background", "accent");
    set("secondary.foreground", "secondary-foreground");
    set("button.secondary.background", "secondary");
    // Hover/active must differ from the normal secondary bg (accent), or
    // selected/hovered secondary buttons are indistinguishable (#9/#13).
    set("button.secondary.hover.background", "accent");
    set("button.secondary.active.background", "accent");
    set("button.secondary.foreground", "secondary-foreground");

    set("muted.background", "muted");
    set("muted.foreground", "muted-foreground");
    set("accent.background", "accent");
    set("accent.foreground", "accent-foreground");

    set("danger.background", "destructive");
    set("danger.hover.background", "destructive");
    set("danger.foreground", "destructive-foreground");
    set("button.danger.background", "destructive");
    set("button.danger.hover.background", "destructive");
    set("button.danger.foreground", "destructive-foreground");

    set("success.background", "success");
    set("success.foreground", "success-foreground");
    set("button.success.background", "success");
    set("button.success.foreground", "success-foreground");
    set("warning.background", "warning");
    set("warning.foreground", "warning-foreground");
    set("button.warning.background", "warning");
    set("button.warning.foreground", "warning-foreground");

    set("border", "border");
    set("input.border", "input");
    set("ring", "ring");
    set("caret", "foreground");
    set("link", "foreground");
    set("link.hover", "primary");
    set("link.active", "primary");
    set("overlay", "scrim");
    set("selection.background", "accent");

    set("sidebar.background", "card");
    set("sidebar.foreground", "foreground");
    set("sidebar.border", "border");
    set("sidebar.accent.background", "accent");
    set("sidebar.accent.foreground", "accent-foreground");
    set("sidebar.primary.background", "primary");
    set("sidebar.primary.foreground", "primary-foreground");

    set("list.background", "background");
    set("list.head.background", "muted");
    set("list.even.background", "muted");
    set("list.hover.background", "secondary");
    set("list.active.background", "accent");
    set("list.active.border", "ring");

    set("table.background", "background");
    set("table.head.background", "muted");
    set("table.even.background", "muted");
    set("table.hover.background", "secondary");
    set("table.active.background", "accent");
    set("table.active.border", "ring");
    set("table.row.border", "border");
    set("table.foot.background", "muted");
    set("table.foot.foreground", "muted-foreground");

    set("tab.background", "background");
    set("tab.foreground", "muted-foreground");
    set("tab.active.background", "card");
    set("tab.active.foreground", "foreground");
    set("tab_bar.background", "background");
    set("tab_bar.segmented.background", "secondary");

    set("status_bar.background", "card");
    set("status_bar.border", "border");
    set("title_bar.background", "background");
    set("title_bar.border", "border");
    set("window.border", "border");

    set("drag.border", "primary");
    set("drop_target.background", "accent");
    set("progress.bar.background", "primary");
    set("slider.background", "secondary");
    set("slider.thumb.background", "primary");
    // Switch contrast (Task 5.3): muted == card in both dark presets,
    // which made the unchecked thumb vanish against its track. Track
    // takes `border` (distinct from card in all four combos); thumb
    // takes `foreground` (distinct from both track and checked
    // primary track in all four combos).
    set("switch.background", "border");
    set("switch.thumb.background", "foreground");
    set("skeleton.background", "muted");
    set("scrollbar.thumb.background", "muted-foreground");
    set("scrollbar.thumb.hover.background", "muted-foreground");
    set("description_list.label.background", "muted");
    set("description_list.label.foreground", "muted-foreground");

    set("chart.1", "chart-1");
    set("chart.2", "chart-2");
    set("chart.3", "chart-3");
    set("chart.4", "chart-4");
    set("chart.5", "chart-5");

    out
}

fn first_family(font_list: &Value) -> String {
    font_list
        .as_str()
        .map(|s| {
            s.split(',')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches(|c| c == '\'' || c == '"')
                .to_string()
        })
        .unwrap_or_default()
}

/// Build the gpui `ThemeSet` JSON for a preset value (pure; unit-tested).
pub(crate) fn build_theme_set_value(preset: &str, value: &Value) -> Value {
    let theme_vars = value.get("cssVars").and_then(|v| v.get("theme"));
    let font_family = theme_vars
        .and_then(|t| t.get("font-sans"))
        .map(first_family)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Segoe UI".to_string());
    let mono_family = theme_vars
        .and_then(|t| t.get("font-mono"))
        .map(first_family)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Cascadia Code".to_string());

    let mut themes = Vec::new();
    for mode in ["light", "dark"] {
        let Some(map) = preset_mode_map(value, mode) else {
            continue;
        };
        themes.push(serde_json::json!({
            "name": format!("{preset}-{mode}"),
            "mode": mode,
            "font.family": font_family,
            "mono_font.family": mono_family,
            "colors": convert_colors(map),
        }));
    }
    serde_json::json!({
        "name": preset,
        "themes": themes,
    })
}

#[cfg(all(test, feature = "gui-test"))]
mod tests {
    // Explicit imports only: glob-importing `gpui_kit::*` here shadows the
    // builtin `#[test]` inside the gpui test macro's own expansion and
    // recurses forever (gpui-kit lib.rs warns about exactly this).
    use super::super::canvas_tokens::{canvas_tokens_for, preset_mode_map};
    use super::{build_theme_set_value, convert_colors, AMBER_JSON, CAFFEINE_JSON};
    use gpui_kit::component::theme::{ThemeMode, ThemeSet};
    use serde_json::Value;

    /// The converted JSON must deserialize into gpui's own ThemeSet type.
    /// Spot-checks the highest-risk keys (background/primary/fonts); full
    /// per-key coverage is the manual visual smoke, since serde ignores
    /// unknown keys.
    #[gpui_kit::test]
    fn amber_converts_into_two_valid_themes() {
        let value: Value = serde_json::from_str(AMBER_JSON).expect("embedded amber parses");
        let set_value = build_theme_set_value("zoneflow-amber", &value);
        let parsed: ThemeSet =
            serde_json::from_str(&set_value.to_string()).expect("converted set parses");
        assert_eq!(parsed.themes.len(), 2);

        let light = parsed
            .themes
            .iter()
            .find(|t| t.mode == ThemeMode::Light)
            .expect("light theme");
        let dark = parsed
            .themes
            .iter()
            .find(|t| t.mode == ThemeMode::Dark)
            .expect("dark theme");
        assert_eq!(light.name.as_ref(), "zoneflow-amber-light");
        assert_eq!(dark.name.as_ref(), "zoneflow-amber-dark");
        assert_eq!(light.colors.background.as_deref(), Some("#f7f8fb"));
        assert_eq!(dark.colors.background.as_deref(), Some("#070b14"));
        assert_eq!(light.colors.primary.as_deref(), Some("#b45309"));
        assert_eq!(dark.colors.primary.as_deref(), Some("#f59e0b"));
        assert_eq!(light.font_family.as_deref(), Some("Segoe UI"));
        assert_eq!(light.mono_font_family.as_deref(), Some("Cascadia Code"));
    }

    /// Task 5.3 (#14): in every preset × mode combo the switch track,
    /// thumb and card background are pairwise distinct (muted == card
    /// in both dark presets made the unchecked thumb vanish), and the
    /// checked track (primary) also differs from the thumb.
    #[gpui_kit::test]
    fn switch_tokens_distinct_in_all_preset_combos() {
        for (preset, json) in [("zoneflow-amber", AMBER_JSON), ("caffeine", CAFFEINE_JSON)] {
            let value: Value = serde_json::from_str(json).expect("preset parses");
            let set_value = build_theme_set_value(preset, &value);
            let themes = set_value["themes"].as_array().expect("themes array");
            assert_eq!(themes.len(), 2, "{preset} must have light+dark");
            for theme in themes {
                let colors = &theme["colors"];
                let get = |key: &str| {
                    colors[key]
                        .as_str()
                        .unwrap_or_else(|| panic!("{preset} missing {key}"))
                        .to_string()
                };
                let track = get("switch.background");
                let thumb = get("switch.thumb.background");
                // No direct card.background key is emitted; group_box
                // background is mapped from the same `card` preset token.
                let card = get("group_box.background");
                let primary = get("primary.background");
                let mode = theme["mode"].as_str().unwrap_or("?");
                assert_ne!(track, thumb, "{preset}/{mode}: track vs thumb");
                assert_ne!(track, card, "{preset}/{mode}: track vs card");
                assert_ne!(thumb, card, "{preset}/{mode}: thumb vs card");
                assert_ne!(primary, thumb, "{preset}/{mode}: checked track vs thumb");
            }
        }
    }

    #[gpui_kit::test]
    fn caffeine_converts_into_two_valid_themes() {
        let value: Value = serde_json::from_str(CAFFEINE_JSON).expect("embedded caffeine parses");
        let set_value = build_theme_set_value("caffeine", &value);
        let parsed: ThemeSet =
            serde_json::from_str(&set_value.to_string()).expect("converted set parses");
        assert_eq!(parsed.themes.len(), 2);
    }

    /// Every preset × mode must map the core semantic keys and produce
    /// opaque canvas tokens (except the intentionally translucent scrim).
    #[gpui_kit::test]
    fn both_presets_and_modes_map_every_required_key() {
        const REQUIRED: &[&str] = &[
            "background",
            "foreground",
            "border",
            "ring",
            "primary.background",
            "primary.foreground",
            "secondary.background",
            "muted.background",
            "muted.foreground",
            "accent.background",
            "danger.background",
            "success.background",
            "warning.background",
            "sidebar.background",
            "list.background",
            "tab.background",
            "status_bar.background",
            "title_bar.background",
            "chart.1",
        ];
        for text in [AMBER_JSON, CAFFEINE_JSON] {
            let value: Value = serde_json::from_str(text).expect("embedded preset parses");
            for mode in ["light", "dark"] {
                let map = preset_mode_map(&value, mode).expect("mode map exists");
                let colors = convert_colors(map);
                for key in REQUIRED {
                    assert!(colors.contains_key(*key), "{mode} missing color key {key}");
                }

                let tokens = canvas_tokens_for(&value, mode == "dark");
                for (name, color) in [
                    ("bg", tokens.bg),
                    ("grid", tokens.grid),
                    ("zone_stroke", tokens.zone_stroke),
                    ("zone_selected", tokens.zone_selected),
                    ("zone_drop", tokens.zone_drop),
                    ("zone_merge", tokens.zone_merge),
                    ("handle_shared", tokens.handle_shared),
                    ("handle_outer", tokens.handle_outer),
                    ("preview", tokens.preview),
                    ("label_bg", tokens.label_bg),
                    ("label_fg", tokens.label_fg),
                ] {
                    assert_eq!(color.a, 1.0, "{mode} canvas token {name} must be opaque");
                }
                assert!(tokens.scrim.a < 1.0, "scrim stays translucent");
            }
        }
    }

    /// Task 3.10 (#9/#13): in every preset × mode, the Default button bg,
    /// Secondary button bg, and hover/active (accent) bg must all differ,
    /// so `selected()` toggle states read at a glance.
    #[gpui_kit::test]
    fn button_states_are_distinct_in_every_preset_and_mode() {
        for text in [AMBER_JSON, CAFFEINE_JSON] {
            let value: Value = serde_json::from_str(text).expect("embedded preset parses");
            for mode in ["light", "dark"] {
                let map = preset_mode_map(&value, mode).expect("mode map exists");
                let colors = convert_colors(map);
                let get = |key: &str| {
                    colors
                        .get(key)
                        .and_then(Value::as_str)
                        .unwrap_or_else(|| panic!("{mode} missing {key}"))
                        .to_string()
                };
                let default_bg = get("button.background");
                let secondary_bg = get("button.secondary.background");
                let hover_bg = get("button.hover.background");
                let active_bg = get("button.active.background");
                let secondary_hover_bg = get("button.secondary.hover.background");
                let secondary_active_bg = get("button.secondary.active.background");
                assert_ne!(default_bg, secondary_bg, "{mode}: default vs secondary");
                assert_ne!(secondary_bg, hover_bg, "{mode}: secondary vs hover");
                assert_ne!(default_bg, hover_bg, "{mode}: default vs hover");
                assert_eq!(active_bg, hover_bg, "{mode}: selected uses accent");
                assert_eq!(
                    secondary_active_bg, hover_bg,
                    "{mode}: selected secondary uses accent"
                );
                assert_eq!(
                    secondary_hover_bg, hover_bg,
                    "{mode}: secondary hover uses accent"
                );
            }
        }
    }
}
