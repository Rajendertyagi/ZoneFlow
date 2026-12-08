use super::canvas_tokens::canvas_tokens_for;
use super::presets::{build_theme_set_value, preset_json};
use super::*;

/// User appearance mode, persisted independently of the workspace draft.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppearanceMode {
    #[default]
    System,
    Light,
    Dark,
}

/// Persisted appearance preference (`appearance.json` next to the config).
/// Changing it never dirties the workspace draft and never creates undo
/// history — it is not a backend command at all.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppearancePreference {
    #[serde(default)]
    pub mode: AppearanceMode,
    #[serde(default = "default_preset")]
    pub preset: String,
}

fn default_preset() -> String {
    "zoneflow-amber".to_string()
}

impl Default for AppearancePreference {
    fn default() -> Self {
        Self {
            mode: AppearanceMode::System,
            preset: default_preset(),
        }
    }
}

fn appearance_path() -> PathBuf {
    let mut p = crate::config::config_path();
    p.pop();
    p.push("appearance.json");
    p
}

/// Load the preference. Missing file → defaults; corrupt file → renamed to
/// `appearance.json.bad` (never silently wiped) + defaults. An unknown
/// preset name is normalized back to the default (with a warning) so a bad
/// value can never persist or partially apply.
pub fn load_preference() -> AppearancePreference {
    let path = appearance_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<AppearancePreference>(&text) {
            Ok(mut pref) => {
                let normalized = normalize_preset(&pref.preset);
                if normalized != pref.preset {
                    tracing::warn!(
                        preset = %pref.preset,
                        "unknown appearance preset; falling back to {normalized}"
                    );
                    pref.preset = normalized.to_string();
                    // Persist the correction so the warning does not repeat
                    // on every startup.
                    save_preference(&pref);
                }
                pref
            }
            Err(e) => {
                tracing::warn!(error = %e, "appearance.json corrupt; preserving as .bad and using defaults");
                let bad = path.with_extension("json.bad");
                let _ = std::fs::rename(&path, &bad);
                AppearancePreference::default()
            }
        },
        Err(_) => AppearancePreference::default(),
    }
}

/// Map any stored preset name onto a shipped one.
fn normalize_preset(preset: &str) -> &'static str {
    match preset {
        "caffeine" => "caffeine",
        _ => "zoneflow-amber",
    }
}

/// Persist the preference atomically (tmp + rename). Failures are logged
/// only — appearance is cosmetic and must never break the app.
pub fn save_preference(pref: &AppearancePreference) {
    let path = appearance_path();
    let tmp = path.with_extension("json.tmp");
    let text = match serde_json::to_string_pretty(pref) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "failed to serialize appearance preference");
            return;
        }
    };
    if let Err(e) = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &path)) {
        tracing::warn!(error = %e, "failed to save appearance preference");
    }
}

/// Register a preset's light/dark configs in the ThemeRegistry (idempotent;
/// checks both modes so a partial registry still heals).
fn register_preset(cx: &mut App, preset: &str) {
    let preset = normalize_preset(preset);
    let light_name = format!("{preset}-light");
    let dark_name = format!("{preset}-dark");
    let registry = ThemeRegistry::global(cx);
    if registry.themes().contains_key(light_name.as_str())
        && registry.themes().contains_key(dark_name.as_str())
    {
        return;
    }
    let Some(text) = preset_json(preset) else {
        tracing::warn!(preset, "unknown appearance preset; keeping current theme");
        return;
    };
    let value: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, preset, "embedded preset failed to parse");
            return;
        }
    };
    let theme_set = build_theme_set_value(preset, &value);
    if let Err(e) = ThemeRegistry::global_mut(cx).load_themes_from_str(&theme_set.to_string()) {
        tracing::warn!(error = %e, preset, "failed to register appearance preset");
    }
}

fn resolve_mode(window: Option<&mut Window>, mode: AppearanceMode) -> ThemeMode {
    match mode {
        AppearanceMode::Light => ThemeMode::Light,
        AppearanceMode::Dark => ThemeMode::Dark,
        AppearanceMode::System => window
            .map(|w| ThemeMode::from(w.appearance()))
            .unwrap_or(ThemeMode::Light),
    }
}

/// Apply a preference: register the preset, swap the Theme global's
/// light/dark configs, switch mode, and refresh canvas tokens. Unknown
/// preset names normalize to the default so colors and tokens never
/// disagree with the UI state.
pub fn apply_appearance(
    cx: &mut App,
    mut window: Option<&mut Window>,
    pref: &AppearancePreference,
) {
    let preset = normalize_preset(&pref.preset);
    register_preset(cx, preset);
    let mode = resolve_mode(window.as_deref_mut(), pref.mode);

    let (light_cfg, dark_cfg) = {
        let registry = ThemeRegistry::global(cx);
        (
            registry
                .themes()
                .get(format!("{preset}-light").as_str())
                .cloned(),
            registry
                .themes()
                .get(format!("{preset}-dark").as_str())
                .cloned(),
        )
    };
    {
        let theme = Theme::global_mut(cx);
        if let Some(cfg) = light_cfg {
            theme.light_theme = cfg;
        }
        if let Some(cfg) = dark_cfg {
            theme.dark_theme = cfg;
        }
    }
    Theme::change(mode, window, cx);

    if let Some(text) = preset_json(preset) {
        if let Ok(value) = serde_json::from_str::<Value>(text) {
            cx.set_global(canvas_tokens_for(&value, mode.is_dark()));
        }
    }
}

#[cfg(all(test, feature = "gui-test"))]
mod tests {
    // Explicit imports only: glob-importing `gpui_kit::*` here shadows the
    // builtin `#[test]` inside the gpui test macro's own expansion and
    // recurses forever (gpui-kit lib.rs warns about exactly this).
    use super::normalize_preset;

    #[gpui_kit::test]
    fn unknown_preset_normalizes_to_default() {
        assert_eq!(normalize_preset("bogus"), "zoneflow-amber");
        assert_eq!(normalize_preset("caffeine"), "caffeine");
        assert_eq!(normalize_preset(""), "zoneflow-amber");
        assert_eq!(normalize_preset("zoneflow-amber"), "zoneflow-amber");
    }
}
