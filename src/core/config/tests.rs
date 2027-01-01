use super::io::load_config_from;
use super::migrate::migrate;
use super::*;
use std::collections::BTreeMap;
use std::fs;

#[test]
fn default_has_empty_starter_profiles() {
    let cfg = default_config();
    assert_eq!(cfg.schema_version, SCHEMA_VERSION);
    assert_eq!(cfg.profiles.len(), 3);
    assert!(cfg.profiles.values().all(|p| p.zones.is_empty()));
    assert!(cfg.profiles.values().all(|p| p.hotkey.is_empty()));
    assert_eq!(cfg.active_profile, "Website");
}

#[test]
fn round_trip_preserves_data() {
    let mut cfg = default_config();
    cfg.gap = 12;
    cfg.active_mut()
        .zones
        .push(Zone::new(1, "App", "app.exe", 0.0, 0.0, 50.0, 100.0));
    let json = serde_json::to_string(&cfg).unwrap();
    let back: AppConfig = serde_json::from_str(&json).unwrap();
    assert_eq!(back.gap, 12);
    assert_eq!(back.active().zones.len(), 1);
    assert_eq!(back.active().zones[0].exe, "app.exe");
}

#[test]
fn missing_fields_use_defaults() {
    // A minimal v0-style config with only a few fields.
    let json = r#"{"profiles":{},"active_profile":"","gap":5}"#;
    let cfg: AppConfig = serde_json::from_str(json).unwrap();
    assert_eq!(cfg.schema_version, 0);
    assert_eq!(cfg.gap, 5);
    assert_eq!(cfg.settings.grid_cols, 12);
    assert_eq!(cfg.settings.snap_points, vec![25.0, 50.0, 75.0]);
}

#[test]
fn v0_migrates_and_repairs() {
    let json = r#"{"profiles":{},"active_profile":"","gap":5}"#;
    let cfg: AppConfig = serde_json::from_str(json).unwrap();
    let migrated = migrate(cfg);
    assert_eq!(migrated.schema_version, SCHEMA_VERSION);
    assert!(!migrated.profiles.is_empty());
    assert!(migrated.profiles.contains_key(&migrated.active_profile));
}

#[test]
fn active_helpers_are_panic_free() {
    let mut cfg: AppConfig =
        serde_json::from_str(r#"{"profiles":{},"active_profile":"missing"}"#).unwrap();
    assert!(cfg.active().zones.is_empty()); // fallback, no panic
    cfg.active_mut().zones.push(Zone::default()); // self-heals, no panic
    assert_eq!(cfg.active().zones.len(), 1);
}

#[test]
fn auto_launch_on_startup_defaults_to_false() {
    // New installs are safe by default: no surprise app launches.
    assert!(!default_config().settings.auto_launch_on_startup);
    // Older configs that lack the field also default to false.
    let old: AppConfig = serde_json::from_str(r#"{"profiles":{},"active_profile":""}"#).unwrap();
    assert!(!old.settings.auto_launch_on_startup);
    // An explicitly enabled value survives a round trip.
    let mut cfg = default_config();
    cfg.settings.auto_launch_on_startup = true;
    let json = serde_json::to_string(&cfg).unwrap();
    let back: AppConfig = serde_json::from_str(&json).unwrap();
    assert!(back.settings.auto_launch_on_startup);
}

#[test]
fn drag_snap_defaults_reproduce_ctrl_behaviour_from_old_json() {
    // F1: old configs without the fields load as Ctrl / false / false —
    // exactly today's behaviour.
    let old: AppConfig =
        serde_json::from_str(r#"{"profiles":{},"active_profile":"","settings":{}}"#).unwrap();
    assert_eq!(old.settings.drag_snap_modifier, DragSnapModifier::Ctrl);
    assert!(!old.settings.drag_snap_right_click);
    assert!(!old.settings.drag_snap_always);
    assert!(!old.settings.drag_transparent_window);
    assert!(!Settings::default().drag_transparent_window);
    assert_eq!(
        Settings::default().drag_snap_modifier,
        DragSnapModifier::Ctrl
    );

    // Non-default values survive a round trip, wire names are snake_case.
    let mut cfg = default_config();
    cfg.settings.drag_snap_modifier = DragSnapModifier::Shift;
    cfg.settings.drag_snap_right_click = true;
    cfg.settings.drag_snap_always = true;
    cfg.settings.drag_transparent_window = true;
    let json = serde_json::to_string(&cfg).unwrap();
    assert!(json.contains("\"drag_snap_modifier\":\"shift\""), "{json}");
    let back: AppConfig = serde_json::from_str(&json).unwrap();
    assert_eq!(back.settings.drag_snap_modifier, DragSnapModifier::Shift);
    assert!(back.settings.drag_snap_right_click);
    assert!(back.settings.drag_snap_always);
    assert!(back.settings.drag_transparent_window);

    // Wire-name parsing is fail-soft to Ctrl.
    assert_eq!(
        DragSnapModifier::from_wire_name("alt"),
        DragSnapModifier::Alt
    );
    assert_eq!(
        DragSnapModifier::from_wire_name("bogus"),
        DragSnapModifier::Ctrl
    );
    assert_eq!(DragSnapModifier::Alt.wire_name(), "alt");
}

#[test]
fn restore_unsnap_size_defaults_true_from_old_json_and_round_trips() {
    // F4: old configs without the field default to true (restore on).
    let old: AppConfig =
        serde_json::from_str(r#"{"profiles":{},"active_profile":"","settings":{}}"#).unwrap();
    assert!(old.settings.restore_unsnap_size);
    assert!(Settings::default().restore_unsnap_size);
    // F7: old configs without the field default to false (opt-in).
    assert!(!old.settings.auto_snap_new_windows);
    assert!(!Settings::default().auto_snap_new_windows);
    // Last-known-zone defaults off; snap assist defaults on.
    assert!(!old.settings.last_known_zone_snap);
    assert!(!Settings::default().last_known_zone_snap);
    assert!(old.settings.snap_assist);
    assert!(Settings::default().snap_assist);
    // An explicit opt-out survives a round trip.
    let mut cfg = default_config();
    cfg.settings.restore_unsnap_size = false;
    let json = serde_json::to_string(&cfg).unwrap();
    assert!(json.contains("\"restore_unsnap_size\":false"), "{json}");
    let back: AppConfig = serde_json::from_str(&json).unwrap();
    assert!(!back.settings.restore_unsnap_size);
}

#[test]
fn last_zone_and_snap_assist_defaults_and_round_trip() {
    // Old configs without the fields: last-zone off, assist on.
    let old: AppConfig =
        serde_json::from_str(r#"{"profiles":{},"active_profile":"","settings":{}}"#).unwrap();
    assert!(!old.settings.last_known_zone_snap);
    assert!(old.settings.snap_assist);
    // Explicit non-default values survive a round trip.
    let mut cfg = default_config();
    cfg.settings.last_known_zone_snap = true;
    cfg.settings.snap_assist = false;
    let json = serde_json::to_string(&cfg).unwrap();
    assert!(json.contains("\"last_known_zone_snap\":true"), "{json}");
    assert!(json.contains("\"snap_assist\":false"), "{json}");
    let back: AppConfig = serde_json::from_str(&json).unwrap();
    assert!(back.settings.last_known_zone_snap);
    assert!(!back.settings.snap_assist);
}

/// Task 5.10 (#54): in-app shortcut defaults are exactly the
/// previously hardcoded bindings, and old configs without the
/// field deserialize to those defaults (additive, no bump).
#[test]
fn app_shortcuts_defaults_and_old_config_round_trip() {
    let mut expected: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut insert = |name: &str, keys: &[&str]| {
        expected.insert(
            name.to_string(),
            keys.iter().map(|s| s.to_string()).collect(),
        );
    };
    insert("undo", &["ctrl-z"]);
    insert("redo", &["ctrl-shift-z", "ctrl-y"]);
    insert("save", &["ctrl-s"]);
    insert("delete_zone", &["backspace", "delete"]);
    insert("nudge_left", &["left"]);
    insert("nudge_right", &["right"]);
    insert("nudge_up", &["up"]);
    insert("nudge_down", &["down"]);
    insert("resize_left", &["shift-left"]);
    insert("resize_right", &["shift-right"]);
    insert("resize_up", &["shift-up"]);
    insert("resize_down", &["shift-down"]);
    assert_eq!(default_app_shortcuts(), expected);
    assert_eq!(default_config().app_shortcuts, expected);

    // Old config without the field → defaults via serde default.
    let old: AppConfig = serde_json::from_str(r#"{"profiles":{},"active_profile":""}"#).unwrap();
    assert_eq!(old.app_shortcuts, expected);
    // Round trip preserves a customized map.
    let mut cfg = default_config();
    cfg.app_shortcuts
        .insert("undo".to_string(), vec!["ctrl-x".to_string()]);
    let json = serde_json::to_string(&cfg).unwrap();
    let back: AppConfig = serde_json::from_str(&json).unwrap();
    assert_eq!(back.app_shortcuts["undo"], vec!["ctrl-x".to_string()]);
}

#[test]
fn zone_notes_default_to_empty_and_round_trip() {
    // Old configs have no `notes` field — it must default to empty.
    let old = r#"{"id":1,"label":"A","exe":"a.exe","macro_text":"{LEFT}"}"#;
    let z: Zone = serde_json::from_str(old).unwrap();
    assert_eq!(z.notes, "");
    assert_eq!(z.macro_text, "{LEFT}");

    // New field survives a serialize/deserialize round trip.
    let mut z = Zone::new(2, "B", "b.exe", 0.0, 0.0, 50.0, 100.0);
    z.notes = "merged app: C [c.exe]".into();
    let json = serde_json::to_string(&z).unwrap();
    let back: Zone = serde_json::from_str(&json).unwrap();
    assert_eq!(back.notes, "merged app: C [c.exe]");
    assert_eq!(back.macro_text, "");
}

#[test]
fn launcher_fields_default_and_round_trip() {
    // Old zones have no launcher fields — they must load unchanged with an
    // empty path and a visible console (no schema version bump).
    let old = r#"{"id":1,"label":"A","exe":"a.exe","path":"C:\\A\\a.exe"}"#;
    let z: Zone = serde_json::from_str(old).unwrap();
    assert_eq!(z.launcher_path, "");
    assert!(z.launcher_show_console);
    assert_eq!(z.exe, "a.exe");
    assert_eq!(z.path, r"C:\A\a.exe");

    // New fields survive a serialize/deserialize round trip.
    let mut z = Zone::new(2, "B", "b.exe", 0.0, 0.0, 50.0, 100.0);
    z.launcher_path = r"C:\Scripts\run.bat".into();
    z.launcher_show_console = false;
    let json = serde_json::to_string(&z).unwrap();
    let back: Zone = serde_json::from_str(&json).unwrap();
    assert_eq!(back.launcher_path, r"C:\Scripts\run.bat");
    assert!(!back.launcher_show_console);
}

#[test]
fn old_config_without_launcher_fields_loads_unchanged() {
    // A full v1 config predating launchers must deserialize with the
    // documented defaults and keep every existing value.
    let json = r#"{"schema_version":1,"profiles":{"P":{"name":"P","zones":[{"id":3,"label":"App","exe":"app.exe","path":"C:\\App\\app.exe"}]}},"active_profile":"P"}"#;
    let cfg: AppConfig = serde_json::from_str(json).unwrap();
    let z = &cfg.active().zones[0];
    assert_eq!(z.launcher_path, "");
    assert!(z.launcher_show_console);
    assert_eq!(z.exe, "app.exe");
    assert_eq!(z.path, r"C:\App\app.exe");
}

#[test]
fn new_settings_defaults_match_legacy_constants() {
    let s = Settings::default();
    assert_eq!(s.resolutions.len(), 3);
    assert_eq!(s.resolutions[0].label, "3840 x 2160 - 4K");
    assert_eq!(s.resolutions[0].width, 3840);
    assert_eq!(s.resolutions[0].work_height, 2112);
    assert_eq!(s.resolutions[1].label, "2560 x 1440 - QHD");
    assert_eq!(s.resolutions[1].width, 2560);
    assert_eq!(s.resolutions[1].work_height, 1392);
    assert_eq!(s.resolutions[2].label, "1920 x 1080 - FHD");
    assert_eq!(s.resolutions[2].width, 1920);
    assert_eq!(s.resolutions[2].work_height, 1032);
    assert_eq!(s.app_list_cap, 200);
    assert_eq!(s.running_apps_ttl_secs, 2);
    assert_eq!(s.taskbar_h, 16.0);
    assert_eq!(s.stage_lower_h, 200.0);
}

#[test]
fn old_config_gets_new_setting_defaults() {
    // `settings` is present but predates the new fields.
    let json = r#"{"profiles":{},"active_profile":"","settings":{"grid_cols":12}}"#;
    let cfg: AppConfig = serde_json::from_str(json).unwrap();
    assert_eq!(cfg.settings.grid_cols, 12);
    assert_eq!(cfg.settings.app_list_cap, 200);
    assert_eq!(cfg.settings.running_apps_ttl_secs, 2);
    assert_eq!(cfg.settings.taskbar_h, 16.0);
    assert_eq!(cfg.settings.stage_lower_h, 200.0);
    assert_eq!(cfg.settings.resolutions.len(), 3);
    assert_eq!(cfg.settings.resolutions[2].width, 1920);
    assert_eq!(cfg.settings.resolutions[2].work_height, 1032);
}

#[test]
fn refresh_loaded_settings_propagates_runtime_edits() {
    let _loaded_guard = LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    // Bug B7: the snapshot must reflect a changed setting after refresh.
    let s = Settings {
        app_list_cap: 999,
        grid_cols: 7,
        ..Default::default()
    };
    refresh_loaded_settings(&s);
    let snap = loaded_settings();
    assert_eq!(snap.app_list_cap, 999);
    assert_eq!(snap.grid_cols, 7);
    // Restore defaults so this test does not leak state into others.
    refresh_loaded_settings(&Settings::default());
}

#[test]
fn save_config_to_replaces_existing_file_atomically() {
    // Bug B11: an existing destination must be replaced with new content
    // and no .tmp file left behind (no remove-first crash window).
    let dir = std::env::temp_dir().join(format!("zoneflow_atomic_test_{}", std::process::id()));
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("ScreenLayout.json");
    let mut cfg = default_config();
    cfg.gap = 3;
    save_config_to(&path, &cfg).unwrap();
    // Second write over an existing destination must succeed (rename replaces).
    cfg.gap = 42;
    save_config_to(&path, &cfg).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    let back: AppConfig = serde_json::from_str(&text).unwrap();
    assert_eq!(back.gap, 42);
    assert!(!path.with_extension("json.tmp").exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn load_config_from_creates_defaults_at_given_path_when_missing() {
    // The extracted loader must be fully path-isolated: for a nonexistent
    // path it writes the default config to THAT path, not to the global
    // config_path(). If it still called save_config(), the temp file below
    // would never appear and this test would fail. We deliberately do not
    // inspect the real config path; the temp file's existence is the signal.
    let dir = std::env::temp_dir().join(format!("zoneflow_missing_cfg_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("ScreenLayout.json");
    assert!(!path.exists(), "precondition: temp config must not exist");

    let cfg = load_config_from(&path);

    // Defaults are returned to the caller.
    assert_eq!(cfg.schema_version, SCHEMA_VERSION);
    assert_eq!(cfg.gap, 8);
    assert_eq!(cfg.active_profile, "Website");

    // The defaults were written to the GIVEN path as valid JSON with the
    // same values, and the atomic write left no .tmp file behind.
    assert!(path.exists(), "defaults must be written to the given path");
    let text = fs::read_to_string(&path).unwrap();
    let written: AppConfig = serde_json::from_str(&text).unwrap();
    assert_eq!(written.schema_version, SCHEMA_VERSION);
    assert_eq!(written.gap, 8);
    assert_eq!(written.active_profile, "Website");
    assert!(!path.with_extension("json.tmp").exists());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unreadable_config_is_preserved_as_bad_and_defaults_returned() {
    // R-05: an unreadable config must be renamed to `.json.bad` for
    // recovery and the loader must fall back to defaults. Uses a temp path
    // so the real config location is never touched.
    let dir = std::env::temp_dir().join(format!("zoneflow_bad_cfg_a_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("ScreenLayout.json");
    let bad = path.with_extension("json.bad");
    let invalid = "{ this is not valid json";
    fs::write(&path, invalid).unwrap();

    let cfg = load_config_from(&path);

    // Defaults are returned, not a partial/garbage config.
    assert_eq!(cfg.schema_version, SCHEMA_VERSION);
    assert_eq!(cfg.gap, 8);
    assert_eq!(cfg.active_profile, "Website");
    // The unreadable original is gone and preserved verbatim as `.bad`.
    assert!(!path.exists(), "unreadable config must be moved away");
    assert!(bad.exists(), "unreadable config must be preserved as .bad");
    assert_eq!(fs::read_to_string(&bad).unwrap(), invalid);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unreadable_config_with_existing_bad_file_still_returns_defaults() {
    // R-05: when `.json.bad` already exists, the rename may fail (or replace
    // it, depending on platform). The loader must still return defaults
    // without panicking and without losing the unreadable config content.
    let dir = std::env::temp_dir().join(format!("zoneflow_bad_cfg_b_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("ScreenLayout.json");
    let bad = path.with_extension("json.bad");
    let invalid = "{ still not json";
    fs::write(&path, invalid).unwrap();
    fs::write(&bad, "previous bad content").unwrap();

    let cfg = load_config_from(&path);

    // No panic, defaults returned.
    assert_eq!(cfg.schema_version, SCHEMA_VERSION);
    assert_eq!(cfg.gap, 8);
    assert_eq!(cfg.active_profile, "Website");
    // The unreadable config must survive somewhere: at its original path
    // (rename failed) or in the `.bad` file (rename replaced it).
    let in_original = fs::read_to_string(&path).unwrap_or_default();
    let in_bad = fs::read_to_string(&bad).unwrap_or_default();
    assert!(
        in_original == invalid || in_bad == invalid,
        "unreadable config content must not be lost"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unreadable_config_read_error_is_preserved_and_defaults_returned() {
    // B2: a config that exists but cannot be read must be preserved under a
    // distinct `.json.bad.read` suffix (not silently dropped, and not
    // colliding with the JSON-parse branch's `.json.bad`). A directory at
    // the config path is a portable way to force `read_to_string` to fail.
    let dir = std::env::temp_dir().join(format!("zoneflow_unreadable_cfg_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("ScreenLayout.json");
    fs::create_dir(&path).unwrap();
    let preserved = path.with_extension("json.bad.read");

    let cfg = load_config_from(&path);

    assert_eq!(cfg.schema_version, SCHEMA_VERSION);
    assert_eq!(cfg.gap, 8);
    assert_eq!(cfg.active_profile, "Website");
    assert!(!path.exists(), "unreadable config must be moved away");
    assert!(preserved.exists(), "unreadable config must be preserved");
    assert!(
        !path.with_extension("json.bad").exists(),
        "read-error recovery must not collide with the parse-error suffix"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn settings_validate_clamps_every_out_of_range_field() {
    let mut s = Settings {
        grid_cols: 999,
        grid_rows: 0,
        min_zone_pct: -5.0,
        boundary_tolerance_pct: 99.0,
        undo_depth: 9999,
        display_debounce_ms: 99_999,
        dwm_snap_retries: 999,
        min_window_px: -50,
        app_list_cap: 99_999,
        running_apps_ttl_secs: 99_999,
        resize_step_pct: 999.0,
        taskbar_h: -1.0,
        stage_lower_h: 999.0,
        ..Default::default()
    };
    s.validate();
    assert_eq!(s.grid_cols, 24);
    assert_eq!(s.grid_rows, 1);
    assert_eq!(s.min_zone_pct, 1.0);
    assert_eq!(s.boundary_tolerance_pct, 10.0);
    assert_eq!(s.undo_depth, 200);
    assert_eq!(s.display_debounce_ms, 5000);
    assert_eq!(s.dwm_snap_retries, 20);
    assert_eq!(s.min_window_px, 0);
    assert_eq!(s.app_list_cap, 2000);
    assert_eq!(s.running_apps_ttl_secs, 600);
    assert_eq!(s.resize_step_pct, 25.0);
    assert_eq!(s.taskbar_h, 0.0);
    assert_eq!(s.stage_lower_h, 200.0);
}

#[test]
fn settings_validate_filters_snap_points_and_repairs_empty() {
    let mut s = Settings {
        snap_points: vec![f32::NAN, f32::INFINITY, -1.0, 101.0, 25.0, 50.0],
        ..Default::default()
    };
    s.validate();
    assert_eq!(s.snap_points, vec![25.0, 50.0]);

    s.snap_points.clear();
    s.validate();
    assert_eq!(s.snap_points, vec![25.0, 50.0, 75.0]);
}

#[test]
fn settings_validate_leaves_valid_values_unchanged() {
    let mut s = Settings {
        grid_cols: 9,
        grid_rows: 6,
        min_zone_pct: 12.5,
        boundary_tolerance_pct: 2.0,
        undo_depth: 42,
        display_debounce_ms: 150,
        dwm_snap_retries: 3,
        min_window_px: 120,
        app_list_cap: 500,
        running_apps_ttl_secs: 5,
        resize_step_pct: 2.5,
        taskbar_h: 32.0,
        stage_lower_h: 180.0,
        snap_points: vec![10.0, 33.3, 90.0],
        zone_tints: vec!["#123456".into()],
        ..Default::default()
    };
    let before = serde_json::to_value(&s).unwrap();
    s.validate();
    let after = serde_json::to_value(&s).unwrap();
    assert_eq!(before, after, "valid settings must not be modified");
}

#[test]
fn migrate_repairs_corrupt_settings_on_load() {
    // A crafted/legacy config with out-of-range values must be repaired by
    // the same path `load_config` uses, without dropping any other data.
    let json = r#"{"profiles":{},"active_profile":"","gap":5,"settings":{"grid_cols":999,"min_zone_pct":-5,"snap_points":[],"app_list_cap":1}}"#;
    let cfg: AppConfig = serde_json::from_str(json).unwrap();
    let migrated = migrate(cfg);
    assert_eq!(migrated.gap, 5, "unrelated data must survive");
    assert_eq!(migrated.settings.grid_cols, 24);
    assert_eq!(migrated.settings.min_zone_pct, 1.0);
    assert_eq!(migrated.settings.app_list_cap, 10);
    assert_eq!(migrated.settings.snap_points, vec![25.0, 50.0, 75.0]);
}

#[test]
fn migrate_clamps_out_of_range_gap_on_load() {
    let json = r#"{"profiles":{},"active_profile":"","gap":999}"#;
    let cfg: AppConfig = serde_json::from_str(json).unwrap();
    assert_eq!(migrate(cfg).gap, 20);

    let json = r#"{"profiles":{},"active_profile":"","gap":-5}"#;
    let cfg: AppConfig = serde_json::from_str(json).unwrap();
    assert_eq!(migrate(cfg).gap, 0);
}

#[test]
fn migrate_v1_global_gap_fills_every_zone_and_renders_identical() {
    // v1 JSON: global gap=8, zones have no per-zone gap field.
    let json = r#"{"schema_version":1,"profiles":{"P":{"name":"P","zones":[{"id":1,"label":"A","exe":"a.exe","x":0,"y":0,"w":50,"h":100},{"id":2,"label":"B","exe":"b.exe","x":50,"y":0,"w":50,"h":100}]}},"active_profile":"P","gap":8}"#;
    let cfg: AppConfig = serde_json::from_str(json).unwrap();
    assert_eq!(cfg.schema_version, 1);
    assert_eq!(cfg.active().zones[0].gap, 0, "pre-migration serde default");
    // Pre-migration placement used the global gap for every zone.
    let area = crate::core::engine_core::Rect {
        x: 0,
        y: 0,
        w: 3840,
        h: 2160,
    };
    let pre: Vec<crate::core::engine_core::Rect> = cfg
        .active()
        .zones
        .iter()
        .map(|z| {
            // Reproduce the old global-gap math via a zone carrying gap 8.
            let mut zz = z.clone();
            zz.gap = 8;
            crate::core::engine_core::zone_pixels(&zz, area)
        })
        .collect();
    let migrated = migrate(cfg);
    assert_eq!(migrated.schema_version, SCHEMA_VERSION);
    assert!(migrated.active().zones.iter().all(|z| z.gap == 8));
    let post = crate::core::engine_core::compute_zones(migrated.active(), area);
    assert_eq!(post.len(), 2);
    assert_eq!(
        post[0].1, pre[0],
        "migrated zone must render pixel-identical"
    );
    assert_eq!(
        post[1].1, pre[1],
        "migrated zone must render pixel-identical"
    );
    // Idempotent: a second migrate leaves gaps untouched.
    let again = migrate(migrated.clone());
    assert!(again.active().zones.iter().all(|z| z.gap == 8));
}

#[test]
fn migrate_v0_global_gap_fills_zones_via_lt2_block() {
    let json = r#"{"profiles":{"P":{"name":"P","zones":[{"id":1,"label":"A","exe":"a.exe","x":0,"y":0,"w":100,"h":100}]}},"active_profile":"P","gap":6}"#;
    let cfg: AppConfig = serde_json::from_str(json).unwrap();
    assert_eq!(cfg.schema_version, 0);
    let migrated = migrate(cfg);
    assert_eq!(migrated.schema_version, SCHEMA_VERSION);
    assert_eq!(migrated.active().zones[0].gap, 6);
}

#[test]
fn migrate_remaps_only_exact_default_hotkeys() {
    // Exact defaults remap; customized bindings untouched; missing keys
    // must not panic (safe get).
    let json = r#"{"schema_version":1,"profiles":{},"active_profile":"","gap":8,"hotkeys":{"maximize":"Win+Up","restore":"Win+Down"}}"#;
    let cfg: AppConfig = serde_json::from_str(json).unwrap();
    let migrated = migrate(cfg);
    assert_eq!(
        migrated.hotkeys.get("maximize").map(String::as_str),
        Some("Ctrl+Alt+Home")
    );
    assert_eq!(
        migrated.hotkeys.get("restore").map(String::as_str),
        Some("Ctrl+Alt+End")
    );

    let json = r#"{"schema_version":1,"profiles":{},"active_profile":"","gap":8,"hotkeys":{"maximize":"Ctrl+Q","restore":"Win+Down"}}"#;
    let cfg: AppConfig = serde_json::from_str(json).unwrap();
    let migrated = migrate(cfg);
    assert_eq!(
        migrated.hotkeys.get("maximize").map(String::as_str),
        Some("Ctrl+Q"),
        "customized binding untouched"
    );
    assert_eq!(
        migrated.hotkeys.get("restore").map(String::as_str),
        Some("Ctrl+Alt+End")
    );

    let json = r#"{"schema_version":1,"profiles":{},"active_profile":"","gap":8,"hotkeys":{}}"#;
    let cfg: AppConfig = serde_json::from_str(json).unwrap();
    let migrated = migrate(cfg);
    assert!(!migrated.hotkeys.contains_key("maximize"));
    assert!(!migrated.hotkeys.contains_key("restore"));
}

#[test]
fn migrate_clamps_zone_gaps_from_global() {
    let json = r#"{"schema_version":1,"profiles":{"P":{"name":"P","zones":[{"id":1,"label":"A","exe":"a.exe","x":0,"y":0,"w":100,"h":100}]}},"active_profile":"P","gap":999}"#;
    let cfg: AppConfig = serde_json::from_str(json).unwrap();
    let migrated = migrate(cfg);
    assert_eq!(migrated.active().zones[0].gap, 20);
    assert_eq!(clamp_gap(-3), 0);
    assert_eq!(clamp_gap(25), 20);
    assert_eq!(clamp_gap(7), 7);
}

#[test]
fn validate_clamps_every_zone_gap() {
    let mut cfg = default_config();
    cfg.active_mut()
        .zones
        .push(Zone::new(1, "A", "a.exe", 0.0, 0.0, 50.0, 100.0));
    cfg.active_mut().zones[0].gap = 999;
    cfg.validate();
    assert_eq!(cfg.active().zones[0].gap, 20);
    cfg.active_mut().zones[0].gap = -4;
    cfg.validate();
    assert_eq!(cfg.active().zones[0].gap, 0);
}

#[test]
fn new_zone_defaults_gap_zero() {
    assert_eq!(Zone::default().gap, 0);
    assert_eq!(Zone::new(1, "A", "a.exe", 0.0, 0.0, 50.0, 100.0).gap, 0);
    // Old zone JSON without the field defaults to 0.
    let z: Zone = serde_json::from_str(r#"{"id":1,"label":"A","exe":"a.exe"}"#).unwrap();
    assert_eq!(z.gap, 0);
}

/* ==================== WP-1: Dock Config v3 & Backup Tests ==================== */

#[test]
fn dock_config_defaults_preserve_no_dock_parity() {
    let cfg = default_config();
    assert_eq!(cfg.schema_version, SCHEMA_VERSION);
    assert_eq!(SCHEMA_VERSION, 4);
    assert!(!cfg.dock.enabled);
    assert!(cfg.dock.auto_retile_on_dock_change);
    assert!(cfg.dock.restore_on_exit);
    assert_eq!(cfg.dock.drag_undock_threshold_px, 48);
    assert!(cfg.dock.slots.is_empty());
    assert!(cfg.dock.app_anchors.is_empty());

    let slot = DockSlotConfig::default();
    assert!(slot.enabled);
    assert_eq!(slot.side, crate::core::dock::DockSide::Right);
    assert_eq!(slot.size_value, 360.0);
    assert_eq!(slot.size_unit, DockSizeUnit::Px);
    assert_eq!(slot.min_size_px, 200);
    assert_eq!(slot.max_size_px, 800);
    assert_eq!(slot.gap_px, 0);
    assert!(slot.reserve_space);
    assert!(!slot.always_on_top);
    assert!(slot.allow_min_size_expand);
    assert!(slot.drag_to_undock);
    assert!(slot.learn_size_on_drag);
    assert!(!slot.remember_floating_rect);
    assert!(slot.saved_floating_rect.is_none());
    assert!(!slot.auto_reattach);
    assert!(!slot.auto_attach_on_startup);
    assert!(!slot.auto_launch_on_startup);
}

#[test]
fn migrate_v2_to_v3_round_trip_and_idempotency() {
    let v2_json = r#"{"schema_version":2,"profiles":{"Work":{"name":"Work","zones":[{"id":1,"label":"Code","exe":"code.exe","gap":4,"x":0,"y":0,"w":100,"h":100}]}},"active_profile":"Work","gap":8}"#;
    let parsed: AppConfig = serde_json::from_str(v2_json).unwrap();
    assert_eq!(parsed.schema_version, 2);
    assert!(!parsed.dock.enabled);

    let m1 = migrate(parsed);
    assert_eq!(m1.schema_version, SCHEMA_VERSION);
    assert!(!m1.dock.enabled);
    assert!(m1.dock.slots.is_empty());
    assert_eq!(m1.active().zones[0].gap, 4);

    // Idempotent second migration.
    let m2 = migrate(m1.clone());
    assert_eq!(m2.schema_version, SCHEMA_VERSION);
    assert_eq!(m2.dock, m1.dock);

    // Round-trip serialization preserves dock config.
    let mut with_slot = m1;
    with_slot.dock.enabled = true;
    with_slot.dock.slots.push(DockSlotConfig {
        id: "notes".into(),
        name: "Notes".into(),
        side: crate::core::dock::DockSide::Left,
        size_value: 320.0,
        ..DockSlotConfig::default()
    });
    let json = serde_json::to_string_pretty(&with_slot).unwrap();
    let roundtrip: AppConfig = serde_json::from_str(&json).unwrap();
    assert_eq!(roundtrip.dock, with_slot.dock);
}

#[test]
fn dock_config_validate_clamps_bounds_dedups_ids_and_caps_slots() {
    let mut cfg = default_config();
    cfg.dock.drag_undock_threshold_px = 999;
    for i in 0..10 {
        cfg.dock.slots.push(DockSlotConfig {
            id: if i < 2 { "dup".into() } else { String::new() },
            min_size_px: 10,
            max_size_px: 9999,
            gap_px: 99,
            size_value: -50.0,
            saved_floating_rect: Some(crate::core::contracts::dto::RectDto {
                x: 10,
                y: 10,
                w: 0,
                h: 500,
            }),
            ..DockSlotConfig::default()
        });
    }
    cfg.validate();
    assert_eq!(cfg.dock.drag_undock_threshold_px, 200);
    // Migration / load validation must NEVER silently truncate existing user slots.
    assert_eq!(cfg.dock.slots.len(), 10);
    let ids: std::collections::HashSet<&str> =
        cfg.dock.slots.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids.len(), 10, "all slot IDs must be unique");
    for s in &cfg.dock.slots {
        assert!(!s.id.is_empty());
        assert_eq!(s.min_size_px, 120);
        assert_eq!(s.max_size_px, 1600);
        assert_eq!(s.gap_px, 32);
        assert_eq!(s.size_value, 360.0);
        assert!(s.saved_floating_rect.is_none());
    }
    // Strict validation (invoked on DockApply) still enforces MAX_DOCK_SLOTS.
    assert!(cfg.dock.validate_strict().is_err());
    cfg.dock.slots.truncate(MAX_DOCK_SLOTS);
    assert!(cfg.dock.validate_strict().is_ok());
}

#[test]
fn save_config_to_creates_v2_backup_without_clobber_and_aborts_on_backup_failure() {
    let dir = std::env::temp_dir().join(format!("zoneflow_wp1_backup_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 1. First v3 write over v2 file creates `<path>.v2.backup` atomically.
    let cfg_path = dir.join("ScreenLayout.json");
    let v2_text = r#"{"schema_version":2,"profiles":{},"active_profile":"Website","gap":8}"#;
    std::fs::write(&cfg_path, v2_text).unwrap();

    let v3_cfg = default_config();
    save_config_to(&cfg_path, &v3_cfg).unwrap();
    let backup = v2_backup_path(&cfg_path);
    assert!(backup.is_file());
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), v2_text);

    // 2. Existing backup is NEVER clobbered even if a v2 file is written again.
    std::fs::write(&cfg_path, r#"{"schema_version":2,"gap":4}"#).unwrap();
    save_config_to(&cfg_path, &v3_cfg).unwrap();
    assert_eq!(
        std::fs::read_to_string(&backup).unwrap(),
        v2_text,
        "existing .v2.backup must not be clobbered"
    );

    // 3. Backup-creation failure aborts the v3 write and leaves the v2 file untouched.
    let blocked_path = dir.join("Blocked.json");
    std::fs::write(&blocked_path, v2_text).unwrap();
    let blocked_backup = v2_backup_path(&blocked_path);
    std::fs::create_dir_all(&blocked_backup).unwrap(); // directory blocks backup file creation
    let err = save_config_to(&blocked_path, &v3_cfg);
    assert!(
        err.is_err(),
        "v3 write must abort when backup creation fails"
    );
    assert_eq!(
        std::fs::read_to_string(&blocked_path).unwrap(),
        v2_text,
        "original v2 file must remain untouched on backup failure"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/* ==================== Stage 2 WP-1: Config v4, Provenance & Strict Validation ==================== */

#[test]
fn migrate_v3_to_v4_preserves_screen_edge_golden_parity_and_idempotency() {
    let v3_json = r#"{
        "schema_version": 3,
        "profiles": {
            "Work": {
                "name": "Work",
                "hotkey": "",
                "zones": [{"id": 1, "label": "Code", "exe": "code.exe", "gap": 6, "x": 0.0, "y": 0.0, "w": 100.0, "h": 100.0}]
            }
        },
        "active_profile": "Work",
        "gap": 8,
        "dock": {
            "enabled": true,
            "auto_retile_on_dock_change": true,
            "restore_on_exit": true,
            "drag_undock_threshold_px": 48,
            "slots": [{
                "id": "sidebar",
                "name": "Sidebar",
                "enabled": true,
                "side": "right",
                "size_value": 400.0,
                "size_unit": "px",
                "min_size_px": 200,
                "max_size_px": 800,
                "gap_px": 4,
                "reserve_space": true
            }]
        }
    }"#;
    let parsed: AppConfig = serde_json::from_str(v3_json).unwrap();
    assert_eq!(parsed.schema_version, 3);
    assert_eq!(parsed.dock.slots.len(), 1);
    assert_eq!(parsed.dock.slots[0].placement, DockPlacement::ScreenEdge);
    assert!(parsed.dock.app_anchors.is_empty());

    let m1 = migrate(parsed);
    assert_eq!(m1.schema_version, 4);
    assert_eq!(m1.dock.slots[0].placement, DockPlacement::ScreenEdge);
    assert_eq!(m1.dock.slots[0].side, crate::core::dock::DockSide::Right);
    assert_eq!(m1.dock.slots[0].size_value, 400.0);
    assert_eq!(m1.dock.slots[0].gap_px, 4);
    assert!(m1.dock.slots[0].reserve_space);
    assert!(m1.dock.validate_strict().is_ok());

    let m2 = migrate(m1.clone());
    assert_eq!(m2.schema_version, 4);
    assert_eq!(m2.dock, m1.dock);
}

#[test]
fn backup_provenance_distinguishes_v2_and_v3_and_aborts_on_v3_backup_failure() {
    let dir = std::env::temp_dir().join(format!("zoneflow_wp1_v4_backup_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 1. v2 on disk -> writing v4 creates ONLY `.v2.backup` (never mislabeled `.v3.backup`).
    let v2_path = dir.join("from_v2.json");
    let v2_text = r#"{"schema_version":2,"profiles":{},"active_profile":"Website","gap":8}"#;
    std::fs::write(&v2_path, v2_text).unwrap();
    let v4_cfg = default_config();
    save_config_to(&v2_path, &v4_cfg).unwrap();
    assert!(v2_backup_path(&v2_path).is_file());
    assert!(!v3_backup_path(&v2_path).exists());
    assert_eq!(
        std::fs::read_to_string(v2_backup_path(&v2_path)).unwrap(),
        v2_text
    );

    // 2. v3 on disk -> writing v4 creates ONLY `.v3.backup` atomically without clobbering.
    let v3_path = dir.join("from_v3.json");
    let v3_text = r#"{"schema_version":3,"profiles":{},"active_profile":"Website","gap":8}"#;
    std::fs::write(&v3_path, v3_text).unwrap();
    save_config_to(&v3_path, &v4_cfg).unwrap();
    assert!(v3_backup_path(&v3_path).is_file());
    assert!(!v2_backup_path(&v3_path).exists());
    assert_eq!(
        std::fs::read_to_string(v3_backup_path(&v3_path)).unwrap(),
        v3_text
    );

    // Existing `.v3.backup` is never clobbered.
    std::fs::write(&v3_path, r#"{"schema_version":3,"gap":4}"#).unwrap();
    save_config_to(&v3_path, &v4_cfg).unwrap();
    assert_eq!(
        std::fs::read_to_string(v3_backup_path(&v3_path)).unwrap(),
        v3_text
    );

    // 3. `.v3.backup` failure aborts write and leaves original v3 file intact.
    let blocked_v3 = dir.join("blocked_v3.json");
    std::fs::write(&blocked_v3, v3_text).unwrap();
    std::fs::create_dir_all(v3_backup_path(&blocked_v3)).unwrap();
    assert!(save_config_to(&blocked_v3, &v4_cfg).is_err());
    assert_eq!(std::fs::read_to_string(&blocked_v3).unwrap(), v3_text);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn future_schema_loads_readonly_and_refuses_destructive_overwrites() {
    let dir = std::env::temp_dir().join(format!("zoneflow_wp1_future_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Case A: future schema with extra unknown fields that still deserializes.
    let v5_path = dir.join("future_v5.json");
    let v5_text = r#"{"schema_version":5,"future_feature":{"flag":true},"profiles":{},"active_profile":"Website","gap":8}"#;
    std::fs::write(&v5_path, v5_text).unwrap();

    let loaded = load_config_from(&v5_path);
    assert!(loaded.future_schema_readonly);
    assert_eq!(loaded.schema_version, 5);
    assert!(save_config_to(&v5_path, &loaded).is_err());
    // Even writing a fresh v4 default_config over the v5 file is refused.
    assert!(save_config_to(&v5_path, &default_config()).is_err());
    assert_eq!(std::fs::read_to_string(&v5_path).unwrap(), v5_text);

    // Case B: future schema with an unknown enum variant that fails AppConfig deserialization
    // must NOT be renamed to `.json.bad` and must stay untouched on disk.
    let v6_path = dir.join("future_v6_variant.json");
    let v6_text = r#"{"schema_version":6,"dock":{"slots":[{"id":"s1","placement":{"mode":"holographic_3d"}}]},"profiles":{}}"#;
    std::fs::write(&v6_path, v6_text).unwrap();

    let loaded_v6 = load_config_from(&v6_path);
    assert!(loaded_v6.future_schema_readonly);
    assert_eq!(loaded_v6.schema_version, 6);
    assert!(
        v6_path.is_file(),
        "future schema file must never be renamed to .json.bad"
    );
    assert!(!v6_path.with_extension("json.bad").exists());
    assert!(save_config_to(&v6_path, &loaded_v6).is_err());
    assert_eq!(std::fs::read_to_string(&v6_path).unwrap(), v6_text);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v4_roundtrip_and_strict_validation_rules() {
    let mut cfg = default_config();
    cfg.dock.enabled = true;
    cfg.dock.app_anchors.push(AppAnchorConfig {
        id: "editor".into(),
        name: "Editor".into(),
        matcher: DockAnchorTargetSpec {
            exe_path: r"C:\Apps\editor.exe".into(),
            title_contains: Some("ZoneFlow".into()),
            class_name: None,
        },
        mode: AppAnchorMode::MakeRoom,
        split_precedence: MakeRoomSplitPrecedence::LeftRightFirst,
        min_target_width_px: 500,
        min_target_height_px: 360,
    });
    cfg.dock.app_anchors.push(AppAnchorConfig {
        id: "browser".into(),
        name: "Browser".into(),
        matcher: DockAnchorTargetSpec {
            exe_path: r"C:\Apps\browser.exe".into(),
            ..DockAnchorTargetSpec::default()
        },
        mode: AppAnchorMode::Observe,
        ..AppAnchorConfig::default()
    });
    cfg.dock.slots.push(DockSlotConfig {
        id: "chat".into(),
        name: "Chat".into(),
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "editor".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: crate::core::dock::DockSide::Right,
                relation: EdgeRelation::Inside,
                thickness: DockLength::Px(420),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(8),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 240,
            min_height_px: 200,
            hide_with_target: true,
            on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    });
    cfg.dock.slots.push(DockSlotConfig {
        id: "overlay".into(),
        name: "Overlay".into(),
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "browser".into(),
            },
            geometry: RelativeGeometry::Free {
                anchor_point: PointFraction { x: 1.0, y: 0.0 },
                self_point: PointFraction { x: 1.0, y: 0.0 },
                offset_x: DockOffset::Px(-16),
                offset_y: DockOffset::Px(16),
                width: DockLength::Px(2200), // > Stage 1 1600px clamp — must NOT be clamped!
                height: DockLength::Percent(75.0), // > Stage 1 60% clamp — must NOT be clamped!
                allow_overlap: true,
            },
            destination: RelativeDestination::AnyWorkArea,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: false,
            on_anchor_maximize: AnchorMaximizePolicy::KeepDocked,
        },
        ..DockSlotConfig::default()
    });
    cfg.dock.slots.push(DockSlotConfig {
        id: "mon_dash".into(),
        name: "Monitor Dashboard".into(),
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::Monitor {
                selector: MonitorSelector::Fixed {
                    display_name: r"\\.\DISPLAY2".into(),
                },
            },
            geometry: RelativeGeometry::Edge {
                side: crate::core::dock::DockSide::Bottom,
                relation: EdgeRelation::Inside,
                thickness: DockLength::Percent(30.0),
                span: EdgeSpan::Length(DockLength::Percent(60.0)),
                alignment: EdgeAlignment::Start,
                along_offset: DockOffset::Px(12),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: false,
            on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    });

    cfg.validate();
    assert!(cfg.dock.validate_strict().is_ok());

    let json = serde_json::to_string_pretty(&cfg).unwrap();
    let roundtrip: AppConfig = serde_json::from_str(&json).unwrap();
    assert_eq!(roundtrip.dock, cfg.dock);
    assert!(roundtrip.dock.validate_strict().is_ok());

    // Reject Monitor + Outside
    let mut bad = cfg.dock.clone();
    if let DockPlacement::Relative {
        geometry: RelativeGeometry::Edge { relation, .. },
        ..
    } = &mut bad.slots[2].placement
    {
        *relation = EdgeRelation::Outside;
    }
    assert!(bad.validate_strict().is_err());

    // Reject Monitor + hide_with_target
    let mut bad = cfg.dock.clone();
    if let DockPlacement::Relative {
        hide_with_target, ..
    } = &mut bad.slots[2].placement
    {
        *hide_with_target = true;
    }
    assert!(bad.validate_strict().is_err());

    // Reject MakeRoom + Outside
    let mut bad = cfg.dock.clone();
    if let DockPlacement::Relative {
        geometry: RelativeGeometry::Edge { relation, .. },
        ..
    } = &mut bad.slots[0].placement
    {
        *relation = EdgeRelation::Outside;
    }
    assert!(bad.validate_strict().is_err());

    // Reject MakeRoom + EdgeSpan::Length
    let mut bad = cfg.dock.clone();
    if let DockPlacement::Relative {
        geometry: RelativeGeometry::Edge { span, .. },
        ..
    } = &mut bad.slots[0].placement
    {
        *span = EdgeSpan::Length(DockLength::Percent(50.0));
    }
    assert!(bad.validate_strict().is_err());

    // Reject MakeRoom + Free
    let mut bad = cfg.dock.clone();
    if let DockPlacement::Relative { geometry, .. } = &mut bad.slots[0].placement {
        *geometry = RelativeGeometry::Free {
            anchor_point: PointFraction { x: 0.0, y: 0.0 },
            self_point: PointFraction { x: 0.0, y: 0.0 },
            offset_x: DockOffset::Px(0),
            offset_y: DockOffset::Px(0),
            width: DockLength::Px(300),
            height: DockLength::Px(300),
            allow_overlap: false,
        };
    }
    assert!(bad.validate_strict().is_err());

    // Reject MakeRoom + non-AnchorMonitor destination
    let mut bad = cfg.dock.clone();
    if let DockPlacement::Relative { destination, .. } = &mut bad.slots[0].placement {
        *destination = RelativeDestination::AnyWorkArea;
    }
    assert!(bad.validate_strict().is_err());

    // Reject Observe + EdgeRelation::Inside
    let mut bad = cfg.dock.clone();
    if let DockPlacement::Relative { geometry, .. } = &mut bad.slots[1].placement {
        *geometry = RelativeGeometry::Edge {
            side: crate::core::dock::DockSide::Left,
            relation: EdgeRelation::Inside,
            thickness: DockLength::Px(300),
            span: EdgeSpan::Stretch,
            alignment: EdgeAlignment::Center,
            along_offset: DockOffset::Px(0),
            gap: DockLength::Px(0),
        };
    }
    assert!(bad.validate_strict().is_err());

    // Reject dangling anchor_id
    let mut bad = cfg.dock.clone();
    if let DockPlacement::Relative { anchor, .. } = &mut bad.slots[0].placement {
        *anchor = DockAnchorRef::App {
            anchor_id: "missing".into(),
        };
    }
    assert!(bad.validate_strict().is_err());

    // Reject NaN / Inf / zero / negative dimensions
    let mut bad = cfg.dock.clone();
    if let DockPlacement::Relative {
        geometry: RelativeGeometry::Free { width, .. },
        ..
    } = &mut bad.slots[1].placement
    {
        *width = DockLength::Percent(f32::NAN);
    }
    assert!(bad.validate_strict().is_err());

    let mut bad = cfg.dock.clone();
    if let DockPlacement::Relative {
        geometry: RelativeGeometry::Free { height, .. },
        ..
    } = &mut bad.slots[1].placement
    {
        *height = DockLength::Px(0);
    }
    assert!(bad.validate_strict().is_err());
}

#[test]
fn utf8_bom_future_schema_and_v3_backup_guards_hold() {
    let dir = std::env::temp_dir().join(format!(
        "zoneflow_bom_guard_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    // 1. UTF-8 BOM prefixed v99 future-schema config must load in read-only mode
    //    and refuse overwrite even if a caller passes a v4 AppConfig.
    let future_path = dir.join("future_bom.json");
    let mut future_bytes = vec![0xEF, 0xBB, 0xBF];
    future_bytes.extend_from_slice(br#"{"schema_version": 99, "future_field": "keep_me"}"#);
    std::fs::write(&future_path, &future_bytes).unwrap();

    let loaded = load_config_from(&future_path);
    assert!(loaded.future_schema_readonly);
    assert_eq!(loaded.schema_version, 99);
    assert!(save_config_to(&future_path, &AppConfig::default()).is_err());
    assert_eq!(std::fs::read(&future_path).unwrap(), future_bytes);

    // 2. UTF-8 BOM prefixed v3 config must trigger .v3.backup creation on save.
    let v3_path = dir.join("v3_bom.json");
    let mut v3_bytes = vec![0xEF, 0xBB, 0xBF];
    v3_bytes.extend_from_slice(br#"{"schema_version": 3}"#);
    std::fs::write(&v3_path, &v3_bytes).unwrap();

    let mut cfg = AppConfig::default();
    cfg.schema_version = SCHEMA_VERSION;
    save_config_to(&v3_path, &cfg).unwrap();
    let v3_backup = dir.join("v3_bom.json.v3.backup");
    assert!(
        v3_backup.exists(),
        "expected .v3.backup for BOM-prefixed v3 config"
    );
    assert_eq!(std::fs::read(&v3_backup).unwrap(), v3_bytes);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dock_config_validate_remaps_relative_slots_on_anchor_slot_id_collision() {
    let mut cfg = AppConfig::default();
    cfg.schema_version = SCHEMA_VERSION;

    // Anchor #1 collides with slot ID "dock-1"; Anchor #2 already owns "anchor-1";
    // Anchor #3 is a duplicate of the colliding ID "dock-1".
    cfg.dock.app_anchors.push(AppAnchorConfig {
        id: "dock-1".into(),
        name: "Colliding Anchor".into(),
        mode: AppAnchorMode::Observe,
        ..AppAnchorConfig::default()
    });
    cfg.dock.app_anchors.push(AppAnchorConfig {
        id: "anchor-1".into(),
        name: "Existing Anchor 1".into(),
        mode: AppAnchorMode::Observe,
        ..AppAnchorConfig::default()
    });
    cfg.dock.app_anchors.push(AppAnchorConfig {
        id: "dock-1".into(),
        name: "Duplicate Colliding Anchor".into(),
        mode: AppAnchorMode::Observe,
        ..AppAnchorConfig::default()
    });

    // Slot #1 owns "dock-1" (ScreenEdge), causing the cross-kind collision.
    cfg.dock.slots.push(DockSlotConfig {
        id: "dock-1".into(),
        name: "Edge Slot".into(),
        ..DockSlotConfig::default()
    });
    // Slot #2 references the colliding anchor "dock-1".
    cfg.dock.slots.push(DockSlotConfig {
        id: "dock-2".into(),
        name: "Relative To Colliding".into(),
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "dock-1".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: crate::core::dock::DockSide::Right,
                relation: EdgeRelation::Outside,
                thickness: DockLength::Px(320),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: false,
            on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    });
    // Slot #3 references the colliding anchor with surrounding whitespace.
    cfg.dock.slots.push(DockSlotConfig {
        id: "dock-3".into(),
        name: "Relative With Whitespace".into(),
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "  dock-1  ".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: crate::core::dock::DockSide::Left,
                relation: EdgeRelation::Outside,
                thickness: DockLength::Px(280),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: false,
            on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    });
    // Slot #4 references existing "anchor-1" and must remain bound to "anchor-1".
    cfg.dock.slots.push(DockSlotConfig {
        id: "dock-4".into(),
        name: "Relative To Anchor 1".into(),
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "anchor-1".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: crate::core::dock::DockSide::Bottom,
                relation: EdgeRelation::Outside,
                thickness: DockLength::Px(240),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: false,
            on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    });

    // Before repair, strict validation rejects the cross-kind collision.
    assert!(cfg.dock.validate_strict().is_err());

    // Load-time repair renames the colliding anchor without stealing "anchor-1"
    // and updates every relative slot referencing the renamed anchor.
    cfg.validate();
    assert_eq!(cfg.dock.app_anchors[0].id, "anchor-2");
    assert_eq!(cfg.dock.app_anchors[1].id, "anchor-1");
    assert_eq!(cfg.dock.app_anchors[2].id, "anchor-3");

    let slot_anchor_id = |idx: usize| -> String {
        match &cfg.dock.slots[idx].placement {
            DockPlacement::Relative {
                anchor: DockAnchorRef::App { anchor_id },
                ..
            } => anchor_id.clone(),
            other => panic!("expected App relative placement, got {other:?}"),
        }
    };
    assert_eq!(slot_anchor_id(1), "anchor-2");
    assert_eq!(slot_anchor_id(2), "anchor-2");
    assert_eq!(slot_anchor_id(3), "anchor-1");
    assert!(
        cfg.dock.validate_strict().is_ok(),
        "repaired config must pass strict validation: {:?}",
        cfg.dock.validate_strict()
    );

    // Idempotence: validating a second time must be a no-op.
    let snapshot = cfg.dock.clone();
    cfg.validate();
    assert_eq!(cfg.dock, snapshot);

    // Persisting and reloading the repaired config stays valid.
    let json = serde_json::to_string_pretty(&cfg).unwrap();
    let mut reloaded: AppConfig = serde_json::from_str(&json).unwrap();
    reloaded.validate();
    assert_eq!(reloaded.dock, snapshot);
    assert!(reloaded.dock.validate_strict().is_ok());
}

#[test]
fn future_schema_non_u64_values_stay_readonly_and_preserve_file() {
    for raw_ver in ["5.0", "\"5\"", "18446744073709551616"] {
        let dir = std::env::temp_dir().join(format!(
            "zoneflow_future_non_u64_{}_{}",
            std::process::id(),
            raw_ver.replace(['"', '.'], "")
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("screenlayout.json");
        let raw = format!("{{\"schema_version\":{raw_ver},\"future_only_field\":true}}");
        std::fs::write(&path, &raw).expect("write fixture");

        let loaded = load_config_from(&path);
        assert!(
            loaded.future_schema_readonly,
            "raw_ver={raw_ver} must load in future_schema_readonly mode"
        );
        assert!(
            !path.with_extension("json.bad").exists(),
            "raw_ver={raw_ver} must never be renamed to .json.bad"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("read back"),
            raw,
            "raw_ver={raw_ver} bytes must remain untouched on load"
        );

        let err = save_config_to(&path, &default_config())
            .expect_err("saving over future non-u64 schema must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            std::fs::read_to_string(&path).expect("read back after refused save"),
            raw,
            "raw_ver={raw_ver} bytes must remain untouched on refused save"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
