use super::*;
use crate::core::config::{default_config, CustomApp, Profile, Zone};
use std::sync::{Arc, Mutex};

fn cfg() -> AppConfig {
    default_config()
}

#[test]
fn new_state_starts_clean_and_enabled() {
    let s = Inner::new(cfg());
    assert!(!s.is_dirty());
    assert!(s.layout_enabled);
    assert_eq!(s.applied_profile, "Website");
    assert_eq!(s.selected_profile, "Website");
    assert_eq!(s.selected_zone, -1);
    assert!(!s.can_undo());
    assert!(!s.can_redo());
}

#[test]
fn dirty_check_detects_any_draft_change() {
    let mut s = Inner::new(cfg());
    assert!(!s.is_dirty());
    s.draft.gap = 99;
    s.bump_draft_rev();
    assert!(s.is_dirty());
    s.revert_draft();
    assert!(!s.is_dirty());
    assert_eq!(s.draft.gap, 8);
}

/// Perf H3: a clean draft stays clean across repeated snapshots (the
/// cached serialization must not drift from the baseline).
#[test]
fn clean_stays_clean_across_snapshots() {
    let s = Inner::new(cfg());
    for _ in 0..3 {
        assert!(!s.is_dirty());
        let snap = s.state_snapshot(
            RectDto {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            &HotkeyFailures::default(),
            false,
        );
        assert!(!snap.dirty);
    }
}

/// Perf H3: a dirty draft stays dirty across an unrelated snapshot
/// (StateGet must not "clean" it by refreshing the cache baseline).
#[test]
fn dirty_preserved_across_unrelated_snapshot() {
    let mut s = Inner::new(cfg());
    s.draft.gap = 42;
    s.bump_draft_rev();
    assert!(s.is_dirty());
    let snap = s.state_snapshot(
        RectDto {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        },
        &HotkeyFailures::default(),
        false,
    );
    assert!(snap.dirty);
    assert!(s.is_dirty(), "snapshot must not clear the dirty flag");
}

/// Perf H3: a revision bump invalidates the cached serialization, so a
/// mutation after the cache was populated flips the dirty answer — and
/// mutating back to the baseline value flips it clean again.
#[test]
fn mutation_invalidates_cached_serialization() {
    let mut s = Inner::new(cfg());
    assert!(!s.is_dirty(), "populates the cache with the clean draft");
    s.draft.gap = 99;
    s.bump_draft_rev();
    assert!(s.is_dirty());
    s.draft.gap = 8;
    s.bump_draft_rev();
    assert!(!s.is_dirty(), "back at the baseline value means clean");
}

/// Perf H3: `push_history` bumps the revision before snapshotting, so a
/// handler that mutated the draft without an explicit bump is still
/// reflected correctly by the next dirty check.
#[test]
fn push_history_invalidates_cached_serialization() {
    let mut s = Inner::new(cfg());
    assert!(!s.is_dirty(), "populates the cache with the clean draft");
    s.draft.gap = 33; // no explicit bump — push_history must cover it
    s.push_history();
    assert!(s.is_dirty());
    assert_eq!(s.history.len(), 2);
}

#[test]
fn save_clears_dirty_baseline() {
    let mut s = Inner::new(cfg());
    s.draft.gap = 12;
    assert!(s.is_dirty());
    // Avoid touching the real config file: update the baseline directly the
    // same way `save` does after a successful disk write.
    s.last_saved_json = serde_json::to_string(&s.draft).unwrap();
    assert!(!s.is_dirty());
}

/// Unique temp config path per test (atomic counter, mirroring
/// `api::commands` tests) so parallel runs cannot collide on one file.
fn temp_save_path(stem: &str) -> std::path::PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "zoneflow_state_{}_{}_{}.json",
        stem,
        std::process::id(),
        n
    ))
}

/// A save path inside a nonexistent directory: every write fails.
fn failing_save_path() -> std::path::PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir()
        .join(format!(
            "zoneflow_state_missing_{}_{}",
            std::process::id(),
            n
        ))
        .join("ScreenLayout.json")
}

#[test]
fn save_to_writes_config_file_and_clears_dirty() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let path = temp_save_path("save");
    let mut s = Inner::new(cfg());
    s.draft.gap = 12;
    s.draft.settings.grid_cols = 9;
    assert!(s.is_dirty());

    s.save_to(&path).unwrap();

    assert!(
        !s.is_dirty(),
        "a successful save updates the dirty baseline"
    );
    let written: AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written.gap, 12);
    assert_eq!(written.settings.grid_cols, 9);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn save_failure_keeps_dirty_baseline() {
    // A path inside a nonexistent directory makes the atomic write fail
    // before anything touches disk beyond the temp attempt.
    let path = failing_save_path();
    let mut s = Inner::new(cfg());
    s.draft.gap = 12;
    s.save_path = Some(path);
    assert!(s.is_dirty());

    assert!(s.save().is_err(), "the write must fail");
    assert!(
        s.is_dirty(),
        "a failed save must not move the dirty baseline"
    );
    assert_eq!(
        s.draft.gap, 12,
        "the draft edit itself is retained for retry"
    );
}

#[test]
fn save_custom_apps_only_persists_only_custom_apps_and_keeps_other_edits_dirty() {
    let path = temp_save_path("custom_only_dirty");
    let mut s = Inner::new(cfg());
    s.save_path = Some(path.clone());
    // Unsaved edit that must NOT be persisted by the custom-apps save.
    s.draft.gap = 15;
    s.draft.custom_apps.push(CustomApp {
        name: "Portable".into(),
        path: r"C:\Portable\app.exe".into(),
    });
    assert!(s.is_dirty());

    s.save_custom_apps_only().unwrap();

    assert_eq!(s.draft.gap, 15, "draft edit is retained in memory");
    assert!(s.is_dirty(), "other unsaved edits stay dirty");
    let written: AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written.gap, 8, "on-disk gap must be the OLD saved value");
    assert_eq!(written.custom_apps.len(), 1);
    assert_eq!(written.custom_apps[0].name, "Portable");
    let baseline: AppConfig = serde_json::from_str(&s.last_saved_json).unwrap();
    assert_eq!(
        baseline.gap, 8,
        "baseline reflects only the custom_apps change"
    );
    assert_eq!(baseline.custom_apps.len(), 1);
    assert_eq!(baseline.custom_apps[0].path, r"C:\Portable\app.exe");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn save_custom_apps_only_on_clean_draft_stays_clean() {
    let path = temp_save_path("custom_only_clean");
    let mut s = Inner::new(cfg());
    s.save_path = Some(path.clone());
    assert!(!s.is_dirty());
    s.draft.custom_apps.push(CustomApp {
        name: "Portable".into(),
        path: r"C:\Portable\app.exe".into(),
    });
    s.bump_draft_rev();

    s.save_custom_apps_only().unwrap();

    assert!(!s.is_dirty(), "a clean draft stays clean after the patch");
    let written: AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written.custom_apps.len(), 1);
    assert_eq!(written.gap, 8);

    // Removal on a clean draft also stays clean.
    s.draft.custom_apps.clear();
    s.bump_draft_rev();
    s.save_custom_apps_only().unwrap();
    assert!(!s.is_dirty());
    let written: AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(written.custom_apps.is_empty());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn save_custom_apps_only_failure_keeps_baseline_unchanged() {
    let mut s = Inner::new(cfg());
    s.save_path = Some(failing_save_path());
    s.draft.gap = 15;
    s.draft.custom_apps.push(CustomApp {
        name: "Portable".into(),
        path: r"C:\Portable\app.exe".into(),
    });
    let baseline_before = s.last_saved_json.clone();
    assert!(s.is_dirty());

    assert!(s.save_custom_apps_only().is_err(), "the write must fail");
    assert_eq!(
        s.last_saved_json, baseline_before,
        "a failed patch must not move the baseline"
    );
    assert!(s.is_dirty());
    assert_eq!(s.draft.gap, 15);
    assert_eq!(s.draft.custom_apps.len(), 1);
}

#[test]
fn save_custom_apps_only_falls_back_to_config_file_when_baseline_invalid() {
    let path = temp_save_path("custom_only_fallback");
    // On-disk saved config: old gap, no custom apps.
    let mut on_disk = cfg();
    on_disk.gap = 8;
    crate::core::config::save_config_to(&path, &on_disk).unwrap();

    let mut s = Inner::new(cfg());
    s.save_path = Some(path.clone());
    s.last_saved_json = "not valid json".into();
    s.draft.gap = 15;
    s.draft.custom_apps.push(CustomApp {
        name: "Portable".into(),
        path: r"C:\Portable\app.exe".into(),
    });

    s.save_custom_apps_only().unwrap();

    let written: AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written.gap, 8, "fallback must patch the file's old gap");
    assert_eq!(written.custom_apps.len(), 1);
    assert_eq!(s.draft.gap, 15);
    assert!(s.is_dirty(), "the unsaved gap edit stays dirty");
    let baseline: AppConfig = serde_json::from_str(&s.last_saved_json).unwrap();
    assert_eq!(baseline.gap, 8);
    assert_eq!(baseline.custom_apps.len(), 1);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn save_custom_apps_only_errors_when_baseline_and_file_both_invalid() {
    let path = temp_save_path("custom_only_both_invalid");
    std::fs::write(&path, "{ not json").unwrap();
    let mut s = Inner::new(cfg());
    s.save_path = Some(path.clone());
    s.last_saved_json = String::new();
    s.draft.gap = 15;
    s.draft.custom_apps.push(CustomApp {
        name: "Portable".into(),
        path: r"C:\Portable\app.exe".into(),
    });
    let baseline_before = s.last_saved_json.clone();

    assert!(
        s.save_custom_apps_only().is_err(),
        "must never fall back to saving the full draft"
    );
    assert_eq!(s.last_saved_json, baseline_before);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{ not json",
        "the config file must be unchanged on failure"
    );
    assert_eq!(s.draft.gap, 15);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn save_hotkey_bindings_only_persists_only_hotkeys_and_keeps_other_edits_dirty() {
    let path = temp_save_path("hotkey_only_dirty");
    let mut s = Inner::new(cfg());
    s.save_path = Some(path.clone());
    // Unsaved edit that must NOT be persisted by the hotkey save.
    s.draft.gap = 15;
    s.draft
        .hotkeys
        .insert("clear_layout".into(), "Ctrl+Alt+F9".into());
    s.draft.profiles.get_mut("Coding").unwrap().hotkey = "Ctrl+Alt+F8".into();
    assert!(s.is_dirty());

    s.save_hotkey_bindings_only().unwrap();

    assert_eq!(s.draft.gap, 15, "draft edit is retained in memory");
    assert!(s.is_dirty(), "other unsaved edits stay dirty");
    let written: AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written.gap, 8, "on-disk gap must be the OLD saved value");
    assert_eq!(
        written.hotkeys.get("clear_layout").map(String::as_str),
        Some("Ctrl+Alt+F9")
    );
    assert_eq!(written.profiles["Coding"].hotkey, "Ctrl+Alt+F8");
    let baseline: AppConfig = serde_json::from_str(&s.last_saved_json).unwrap();
    assert_eq!(baseline.gap, 8, "baseline reflects only the hotkey changes");
    assert_eq!(
        baseline.hotkeys.get("clear_layout").map(String::as_str),
        Some("Ctrl+Alt+F9")
    );
    assert_eq!(baseline.profiles["Coding"].hotkey, "Ctrl+Alt+F8");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn save_hotkey_bindings_only_on_clean_draft_stays_clean() {
    let path = temp_save_path("hotkey_only_clean");
    let mut s = Inner::new(cfg());
    s.save_path = Some(path.clone());
    assert!(!s.is_dirty());
    s.draft
        .hotkeys
        .insert("clear_layout".into(), "Ctrl+Alt+F9".into());
    s.draft.profiles.get_mut("Coding").unwrap().hotkey = "Ctrl+Alt+F8".into();
    s.bump_draft_rev();

    s.save_hotkey_bindings_only().unwrap();

    assert!(!s.is_dirty(), "a clean draft stays clean after the patch");
    let written: AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        written.hotkeys.get("clear_layout").map(String::as_str),
        Some("Ctrl+Alt+F9")
    );
    assert_eq!(written.profiles["Coding"].hotkey, "Ctrl+Alt+F8");
    assert_eq!(written.gap, 8);

    // Clearing a profile hotkey on a clean draft also stays clean.
    s.draft.profiles.get_mut("Coding").unwrap().hotkey.clear();
    s.bump_draft_rev();
    s.save_hotkey_bindings_only().unwrap();
    assert!(!s.is_dirty());
    let written: AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written.profiles["Coding"].hotkey, "");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn save_hotkey_bindings_only_failure_keeps_baseline_unchanged() {
    let mut s = Inner::new(cfg());
    s.save_path = Some(failing_save_path());
    s.draft.gap = 15;
    s.draft
        .hotkeys
        .insert("clear_layout".into(), "Ctrl+Alt+F9".into());
    s.draft.profiles.get_mut("Coding").unwrap().hotkey = "Ctrl+Alt+F8".into();
    let baseline_before = s.last_saved_json.clone();
    assert!(s.is_dirty());

    assert!(
        s.save_hotkey_bindings_only().is_err(),
        "the write must fail"
    );
    assert_eq!(
        s.last_saved_json, baseline_before,
        "a failed patch must not move the baseline"
    );
    assert!(s.is_dirty());
    assert_eq!(s.draft.gap, 15);
    assert_eq!(
        s.draft.hotkeys.get("clear_layout").map(String::as_str),
        Some("Ctrl+Alt+F9")
    );
    assert_eq!(s.draft.profiles["Coding"].hotkey, "Ctrl+Alt+F8");
}

#[test]
fn save_hotkey_bindings_only_falls_back_to_config_file_when_baseline_invalid() {
    let path = temp_save_path("hotkey_only_fallback");
    // On-disk saved config: old gap, old hotkeys.
    let mut on_disk = cfg();
    on_disk.gap = 8;
    crate::core::config::save_config_to(&path, &on_disk).unwrap();

    let mut s = Inner::new(cfg());
    s.save_path = Some(path.clone());
    s.last_saved_json = "not valid json".into();
    s.draft.gap = 15;
    s.draft
        .hotkeys
        .insert("clear_layout".into(), "Ctrl+Alt+F9".into());
    s.draft.profiles.get_mut("Coding").unwrap().hotkey = "Ctrl+Alt+F8".into();

    s.save_hotkey_bindings_only().unwrap();

    let written: AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written.gap, 8, "fallback must patch the file's old gap");
    assert_eq!(
        written.hotkeys.get("clear_layout").map(String::as_str),
        Some("Ctrl+Alt+F9")
    );
    assert_eq!(written.profiles["Coding"].hotkey, "Ctrl+Alt+F8");
    assert_eq!(s.draft.gap, 15);
    assert!(s.is_dirty(), "the unsaved gap edit stays dirty");
    let baseline: AppConfig = serde_json::from_str(&s.last_saved_json).unwrap();
    assert_eq!(baseline.gap, 8);
    assert_eq!(
        baseline.hotkeys.get("clear_layout").map(String::as_str),
        Some("Ctrl+Alt+F9")
    );
    assert_eq!(baseline.profiles["Coding"].hotkey, "Ctrl+Alt+F8");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn save_hotkey_bindings_only_errors_when_baseline_and_file_both_invalid() {
    let path = temp_save_path("hotkey_only_both_invalid");
    std::fs::write(&path, "{ not json").unwrap();
    let mut s = Inner::new(cfg());
    s.save_path = Some(path.clone());
    s.last_saved_json = String::new();
    s.draft.gap = 15;
    s.draft
        .hotkeys
        .insert("clear_layout".into(), "Ctrl+Alt+F9".into());
    let baseline_before = s.last_saved_json.clone();

    assert!(
        s.save_hotkey_bindings_only().is_err(),
        "must never fall back to saving the full draft"
    );
    assert_eq!(s.last_saved_json, baseline_before);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{ not json",
        "the config file must be unchanged on failure"
    );
    assert_eq!(s.draft.gap, 15);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn save_hotkey_bindings_only_skips_profiles_missing_from_saved() {
    let path = temp_save_path("hotkey_only_missing_profile");
    let mut s = Inner::new(cfg());
    s.save_path = Some(path.clone());
    // A draft-only profile (itself an unsaved edit) with a hotkey: the
    // hotkey save must not invent it in the saved config.
    s.draft.profiles.insert(
        "DraftOnly".into(),
        Profile {
            name: "DraftOnly".into(),
            hotkey: "Ctrl+Alt+F7".into(),
            zones: Vec::new(),
        },
    );
    s.draft
        .hotkeys
        .insert("clear_layout".into(), "Ctrl+Alt+F9".into());
    assert!(s.is_dirty());

    s.save_hotkey_bindings_only().unwrap();

    let written: AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(
        !written.profiles.contains_key("DraftOnly"),
        "a profile missing from the saved config is skipped, not inserted"
    );
    assert_eq!(
        written.hotkeys.get("clear_layout").map(String::as_str),
        Some("Ctrl+Alt+F9")
    );
    assert!(
        s.is_dirty(),
        "the unsaved new profile keeps the draft dirty"
    );
    let baseline: AppConfig = serde_json::from_str(&s.last_saved_json).unwrap();
    assert!(!baseline.profiles.contains_key("DraftOnly"));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn history_undo_redo_round_trip() {
    let mut s = Inner::new(cfg());
    s.draft.gap = 10;
    s.push_history();
    s.draft.gap = 20;
    s.push_history();
    assert_eq!(s.draft.gap, 20);
    assert!(s.undo());
    assert_eq!(s.draft.gap, 10);
    assert!(s.undo());
    assert_eq!(s.draft.gap, 8);
    assert!(!s.undo());
    assert!(s.redo());
    assert_eq!(s.draft.gap, 10);
    assert!(s.redo());
    assert_eq!(s.draft.gap, 20);
    assert!(!s.redo());
}

#[test]
fn push_history_ignores_unchanged_state() {
    let mut s = Inner::new(cfg());
    s.push_history();
    assert_eq!(s.history.len(), 1);
    s.draft.gap = 5;
    s.push_history();
    s.push_history(); // no change since last push
    assert_eq!(s.history.len(), 2);
}

#[test]
fn reload_resets_history_so_undo_cannot_restore_a_stale_draft() {
    let mut s = Inner::new(cfg());
    s.draft.gap = 10;
    s.push_history();
    s.draft.gap = 20;
    s.push_history();
    assert!(s.can_undo());
    assert!(s.undo()); // step back so both undo and redo are available
    assert!(s.can_undo());
    assert!(s.can_redo());
    s.selected_zone = 0; // no zones in the default config -> stale

    let mut reloaded = cfg();
    reloaded.gap = 77;
    s.apply_reloaded_config(reloaded);

    assert_eq!(s.draft.gap, 77);
    assert!(!s.can_undo());
    assert!(!s.can_redo());
    assert_eq!(s.history.len(), 1);
    assert_eq!(s.hindex, 0);
    assert_eq!(s.selected_zone, -1);
    assert!(!s.undo(), "undo must not restore the pre-reload draft");
    assert_eq!(
        s.draft.gap, 77,
        "the reloaded draft must remain authoritative"
    );
}

#[test]
fn reload_keeps_a_still_valid_zone_selection() {
    let mut s = Inner::new(cfg());
    let mut reloaded = cfg();
    reloaded
        .active_mut()
        .zones
        .push(Zone::new(0, "A", "a.exe", 0.0, 0.0, 50.0, 100.0));
    s.selected_zone = 0;

    s.apply_reloaded_config(reloaded);

    assert_eq!(s.selected_zone, 0);
    assert_eq!(s.draft.active().zones.len(), 1);
}

#[test]
fn logs_are_bounded_and_since_filtered() {
    let mut s = Inner::new(cfg());
    for i in 0..(LOG_CAP + 10) {
        s.log("info", format!("line {i}"));
    }
    assert_eq!(s.logs.len(), LOG_CAP);
    let all = s.logs_since(0);
    assert_eq!(all.len(), LOG_CAP);
    let first_seq = all[0].seq;
    let tail = s.logs_since(first_seq);
    assert_eq!(tail.len(), LOG_CAP - 1);
}

#[test]
fn state_snapshot_reports_independent_dimensions() {
    let mut s = Inner::new(cfg());
    s.applied_profile = "Coding".into();
    s.selected_profile = "Trading".into();
    s.layout_enabled = false;
    s.draft.gap = 3;
    let snap = s.state_snapshot(
        RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        },
        &HotkeyFailures::default(),
        false,
    );
    assert!(snap.dirty);
    assert_eq!(snap.applied, "Coding");
    assert_eq!(snap.selected, "Trading");
    assert!(!snap.enabled);
    assert_eq!(snap.profiles.len(), 3);
    assert!(snap
        .profiles
        .iter()
        .any(|p| p.name == "Coding" && p.applied));
    assert!(snap
        .profiles
        .iter()
        .any(|p| p.name == "Trading" && p.selected));
}

#[test]
fn state_snapshot_includes_hotkey_failures_from_shared_slot() {
    let s = Inner::new(cfg());
    let slot: HotkeyFailures = Arc::new(Mutex::new(vec![
        "clear_layout (Ctr+Shift+0)".into(),
        "move_left (Ctrl+Alt+Left)".into(),
    ]));
    let snap = s.state_snapshot(
        RectDto {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        },
        &slot,
        false,
    );
    assert_eq!(
        snap.hotkey_failures,
        vec!["clear_layout (Ctr+Shift+0)", "move_left (Ctrl+Alt+Left)"]
    );
    // The snapshot is a copy: later native writes must not mutate it.
    slot.lock().unwrap().push("later (X)".into());
    assert_eq!(snap.hotkey_failures.len(), 2);
}

#[test]
fn state_snapshot_zones_come_from_active_profile() {
    let mut s = Inner::new(cfg());
    s.draft
        .active_mut()
        .zones
        .push(Zone::new(1, "A", "a.exe", 0.0, 0.0, 50.0, 100.0));
    let snap = s.state_snapshot(
        RectDto {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        },
        &HotkeyFailures::default(),
        false,
    );
    assert_eq!(snap.zones.len(), 1);
    assert_eq!(snap.zones[0].exe, "a.exe");
    assert_eq!(snap.status.zone_count, 1);
}

#[test]
fn profile_summary_helper_handles_empty_profiles() {
    let p = Profile {
        name: "Empty".into(),
        hotkey: String::new(),
        zones: Vec::new(),
    };
    let s = ProfileSummary::new(&p, "Empty", "Other");
    assert_eq!(s.zone_count, 0);
    assert!(s.applied);
    assert!(!s.selected);
}

#[test]
fn drag_zones_follow_selected_profile_not_draft() {
    let mut s = Inner::new(cfg());
    // The draft's active profile and the selected profile have different
    // zone ids. A Home `select` changes only `selected_profile`, so the
    // overlay cache and the drag-release snap must both follow the selected
    // profile — otherwise the drop lands in a rectangle the user never saw.
    s.draft
        .profiles
        .get_mut("Website")
        .unwrap()
        .zones
        .push(Zone::new(1, "Web", "web.exe", 0.0, 0.0, 100.0, 100.0));
    s.draft
        .profiles
        .get_mut("Coding")
        .unwrap()
        .zones
        .push(Zone::new(2, "Code", "code.exe", 0.0, 0.0, 50.0, 50.0));
    s.selected_profile = "Coding".into();
    assert_eq!(s.draft.active_profile, "Website");
    let zones = s.drag_zones();
    assert_eq!(zones.len(), 1);
    assert_eq!(
        zones[0].id, 2,
        "drag zones must come from the selected profile"
    );
}

#[test]
fn overlay_zones_carry_labels_from_selected_profile() {
    let mut s = Inner::new(cfg());
    s.draft
        .profiles
        .get_mut("Coding")
        .unwrap()
        .zones
        .push(Zone::new(2, "Code", "code.exe", 0.0, 0.0, 50.0, 50.0));
    s.selected_profile = "Coding".into();
    let zones = s.overlay_zones();
    assert_eq!(zones.len(), 1);
    assert_eq!(zones[0].id, 2);
    assert_eq!(zones[0].label, "Code");
    // Same geometry source as the authoritative drag zones.
    assert_eq!(zones[0].rect, s.drag_zones()[0].rect);
}

#[test]
fn applied_zone_rects_follow_applied_not_selected_profile() {
    // N1: windows were snapped into the APPLIED profile's zones, so
    // the applied rects must track `applied_profile` even when a
    // Home select moved `selected_profile` elsewhere.
    let mut s = Inner::new(cfg());
    s.draft
        .profiles
        .get_mut("Website")
        .unwrap()
        .zones
        .push(Zone::new(1, "Web", "web.exe", 0.0, 0.0, 100.0, 100.0));
    s.draft
        .profiles
        .get_mut("Coding")
        .unwrap()
        .zones
        .push(Zone::new(2, "Code", "code.exe", 0.0, 0.0, 50.0, 50.0));
    s.applied_profile = "Website".into();
    s.selected_profile = "Coding".into();
    let applied = s.applied_zone_rects();
    assert_eq!(applied.len(), 1);
    // Website zone covers the whole work area; Coding's is a quarter.
    let area = crate::platform::win32::work_area();
    let zone_gap = s.draft.profiles.get("Website").unwrap().zones[0].gap;
    assert_eq!(applied[0].w, area.w - 2 * zone_gap);
    assert_ne!(applied[0].w, s.drag_zones()[0].rect.w);
    // Unknown applied name: no rects (fallback profile has no zones).
    s.applied_profile = "Ghost".into();
    assert!(s.applied_zone_rects().is_empty());
}

#[test]
fn snapshot_captures_all_four_dimensions() {
    let mut s = Inner::new(cfg());
    s.selected_zone = 4;
    s.selected_profile = "Trading".into();
    s.applied_profile = "Coding".into();
    s.draft.gap = 12;
    let snap = s.snapshot();
    assert_eq!(snap.selected_zone, 4);
    assert_eq!(snap.selected_profile, "Trading");
    assert_eq!(snap.applied_profile, "Coding");
    assert!(snap.cfg_json.contains("\"gap\":12"));
}

#[test]
fn apply_snapshot_keeps_valid_current_names() {
    let mut s = Inner::new(cfg());
    // Both current names are valid in the restored draft. Apply/Select are
    // operational actions, so undo/redo must not rewind them even though the
    // snapshot records different (also valid) names.
    s.selected_profile = "Trading".into();
    s.applied_profile = "Coding".into();
    let snap = Snapshot {
        cfg_json: serde_json::to_string(&cfg()).unwrap(),
        selected_zone: 2,
        selected_profile: "Website".into(),
        applied_profile: "Website".into(),
    };
    s.apply_snapshot(&snap);
    assert_eq!(s.selected_zone, 2);
    assert_eq!(s.selected_profile, "Trading");
    assert_eq!(s.applied_profile, "Coding");
}

#[test]
fn apply_snapshot_repairs_stale_profile_names() {
    let mut s = Inner::new(cfg());
    // Both current AND snapshot names are absent from the restored draft:
    // selected falls back to the draft's active profile, applied is cleared
    // (ProfileDelete D-rule).
    s.selected_profile = "Ghost".into();
    s.applied_profile = "Phantom".into();
    let snap = Snapshot {
        cfg_json: serde_json::to_string(&cfg()).unwrap(),
        selected_zone: 7,
        selected_profile: "Ghost".into(),
        applied_profile: "Phantom".into(),
    };
    s.apply_snapshot(&snap);
    assert_eq!(s.selected_zone, 7);
    assert_eq!(s.selected_profile, "Website");
    assert_eq!(s.applied_profile, "");
    assert!(s.draft.profiles.contains_key(&s.selected_profile));
}

#[test]
fn apply_snapshot_restores_valid_names_and_repairs_only_stale_ones() {
    let mut s = Inner::new(cfg());
    // Current names are stale (e.g. after undoing a rename/delete). The
    // snapshot's selected name is valid in the restored draft -> restore it;
    // its applied name is stale -> clear it (ProfileDelete D-rule).
    s.selected_profile = "Ghost".into();
    s.applied_profile = "Phantom".into();
    let snap = Snapshot {
        cfg_json: serde_json::to_string(&cfg()).unwrap(),
        selected_zone: 2,
        selected_profile: "Coding".into(),
        applied_profile: "Phantom".into(),
    };
    s.apply_snapshot(&snap);
    assert_eq!(s.selected_profile, "Coding");
    assert_eq!(s.applied_profile, "");
    assert!(s.draft.profiles.contains_key(&s.selected_profile));
}

#[test]
fn apply_snapshot_invalid_json_leaves_all_dimensions_unchanged() {
    let mut s = Inner::new(cfg());
    s.selected_zone = 3;
    s.selected_profile = "Coding".into();
    s.applied_profile = "Trading".into();
    s.draft.gap = 99;
    let snap = Snapshot {
        cfg_json: "not valid json".into(),
        selected_zone: 99,
        selected_profile: "Ghost".into(),
        applied_profile: "Phantom".into(),
    };
    s.apply_snapshot(&snap);
    assert_eq!(s.selected_zone, 3);
    assert_eq!(s.selected_profile, "Coding");
    assert_eq!(s.applied_profile, "Trading");
    assert_eq!(s.draft.gap, 99);
}

#[test]
fn undo_of_zone_create_restores_prior_selected_zone() {
    let mut s = Inner::new(cfg());
    // Baseline snapshot has selected_zone = -1.
    s.draft
        .active_mut()
        .zones
        .push(Zone::new(1, "A", "a.exe", 0.0, 0.0, 100.0, 100.0));
    s.selected_zone = 1;
    s.push_history();
    assert_eq!(s.selected_zone, 1);
    assert!(s.undo());
    assert_eq!(s.selected_zone, -1);
    assert!(s.draft.active().zones.is_empty());
    assert!(s.redo());
    assert_eq!(s.selected_zone, 1);
    assert_eq!(s.draft.active().zones.len(), 1);
}

/// The registry flag is injected through a pure seam (a bool argument), so
/// this test proves the snapshot carries it without touching the real
/// registry. Both `true` and `false` must round-trip verbatim.
#[test]
fn state_snapshot_carries_registry_autostart_flag() {
    let s = Inner::new(cfg());
    let area = RectDto {
        x: 0,
        y: 0,
        w: 1,
        h: 1,
    };
    let registered = s.state_snapshot(area, &HotkeyFailures::default(), true);
    assert!(registered.auto_start_registered);
    let not_registered = s.state_snapshot(area, &HotkeyFailures::default(), false);
    assert!(!not_registered.auto_start_registered);
    // The flag is independent of the draft's target value.
    assert!(!registered.draft.auto_start);
}

#[test]
fn effective_work_area_and_dock_ownership_foundation() {
    use crate::core::dock::DockSide;

    let mut s = Inner::new(cfg());
    let raw = s.raw_work_area();
    // With 0 docks configured, effective_work_area() is identical to raw_work_area().
    assert_eq!(s.effective_work_area(), raw);
    assert!(s.dock_protected_hwnds().is_empty());

    // Adding a committed right reservation reduces effective width.
    s.dock_runtime
        .committed_reservations
        .push(crate::core::dock::SlotDockReservation {
            slot_id: "right-1".into(),
            side: DockSide::Right,
            extent_px: 200,
            gap_px: 0,
        });
    let eff = s.effective_work_area();
    assert_eq!(eff.x, raw.x);
    assert_eq!(eff.y, raw.y);
    assert_eq!(eff.h, raw.h);
    assert!(eff.w <= raw.w);

    // Ownership registry protects both docked windows and Make Room targets.
    assert!(s
        .dock_ownership
        .claim_tentative(101, "right-1", false)
        .is_ok());
    assert!(s
        .dock_ownership
        .claim_tentative(202, "right-1", true)
        .is_ok());
    s.dock_ownership.commit_slot("right-1");
    let protected = s.dock_protected_hwnds();
    assert!(protected.contains(&101));
    assert!(protected.contains(&202));
    assert!(!protected.contains(&303));
}
