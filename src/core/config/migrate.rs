use super::schema::{clamp_gap, AppConfig};

/// Migrate older schemas forward. v0 had no `schema_version`/`settings`; serde's
/// `#[serde(default)]` already filled those. The v2 step (single idempotent
/// block for every schema < 2) fills each zone's per-zone gap from the legacy
/// global gap — so migrated zones at gap 8 render pixel-identical — and
/// remaps the exact-default maximize/restore hotkeys off Win+Up/Win+Down
/// (customized bindings and missing keys are untouched). Never deletes user
/// data.
pub(super) fn migrate(mut cfg: AppConfig) -> AppConfig {
    if cfg.schema_version < 2 {
        let fill = clamp_gap(cfg.gap);
        for profile in cfg.profiles.values_mut() {
            for zone in &mut profile.zones {
                zone.gap = fill;
            }
        }
        if matches!(
            cfg.hotkeys.get("maximize").map(String::as_str),
            Some("Win+Up")
        ) {
            cfg.hotkeys
                .insert("maximize".to_string(), "Ctrl+Alt+Home".to_string());
        }
        if matches!(
            cfg.hotkeys.get("restore").map(String::as_str),
            Some("Win+Down")
        ) {
            cfg.hotkeys
                .insert("restore".to_string(), "Ctrl+Alt+End".to_string());
        }
        cfg.schema_version = 2;
    }
    if cfg.schema_version < 3 {
        // v3 adds `AppConfig::dock` with `#[serde(default)]` (`enabled: false`,
        // zero slots), preserving exact no-dock behavior on upgrade.
        cfg.schema_version = 3;
    }
    if cfg.schema_version < 4 {
        // v4 adds `DockConfig::app_anchors` (default empty) and
        // `DockSlotConfig::placement` (default `DockPlacement::ScreenEdge`),
        // preserving exact Stage 1 screen-edge behavior on upgrade.
        cfg.schema_version = 4;
    }
    cfg.validate();
    cfg
}
