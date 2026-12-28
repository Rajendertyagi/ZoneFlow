use super::*;
use crate::api::commands::zones::rects_overlap;

#[test]
fn d3_assignment_preserves_geometry_and_resets_rules() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    {
        let z = &mut inner.draft.active_mut().zones;
        let mut zone = Zone::new(1, "Old", "old.exe", 10.0, 20.0, 30.0, 40.0);
        zone.launch_mode = crate::core::config::LaunchMode::Attach;
        zone.url = "https://old".into();
        zone.macro_enabled = true;
        zone.macro_text = "^t".into();
        zone.notes = "keep?".into();
        zone.key_delay = 999;
        z.push(zone);
    }
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ZoneAssign {
            id: 1,
            spec: AssignDto {
                label: "New".into(),
                exe: "new.exe".into(),
                path: String::new(),
                launcher_path: String::new(),
                launcher_show_console: true,
            },
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    let z = &inner.draft.active().zones[0];
    assert_eq!(z.id, 1);
    assert_eq!((z.x, z.y, z.w, z.h), (10.0, 20.0, 30.0, 40.0));
    assert_eq!(z.exe, "new.exe");
    assert_eq!(z.launch_mode, crate::core::config::LaunchMode::Launch);
    assert!(z.url.is_empty());
    assert!(!z.macro_enabled);
    assert!(z.macro_text.is_empty());
    assert!(z.notes.is_empty());
    assert_eq!(z.key_delay, crate::core::config::Zone::default().key_delay);
}

#[test]
fn zone_assign_stores_launcher_fields() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner
        .draft
        .active_mut()
        .zones
        .push(Zone::new(1, "Old", "old.exe", 0.0, 0.0, 50.0, 100.0));
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ZoneAssign {
            id: 1,
            spec: AssignDto {
                label: "Script app".into(),
                exe: "app.exe".into(),
                path: r"C:\App\app.exe".into(),
                launcher_path: r"C:\Scripts\run.bat".into(),
                launcher_show_console: false,
            },
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    let z = &inner.draft.active().zones[0];
    assert_eq!(z.launcher_path, r"C:\Scripts\run.bat");
    assert!(!z.launcher_show_console);
    // The EXE override is stored for window identification only.
    assert_eq!(z.path, r"C:\App\app.exe");
}

#[test]
fn zone_unassign_clears_all_automation_fields_including_launcher() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner
        .draft
        .active_mut()
        .zones
        .push(Zone::new(1, "Old", "old.exe", 0.0, 0.0, 50.0, 100.0));
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    // Assign a script launcher plus non-default rules first.
    handle(
        CommandPayload::ZoneAssign {
            id: 1,
            spec: AssignDto {
                label: "Script app".into(),
                exe: "app.exe".into(),
                path: r"C:\App\app.exe".into(),
                launcher_path: r"C:\Scripts\run.bat".into(),
                launcher_show_console: false,
            },
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    {
        let z = &mut inner.draft.active_mut().zones[0];
        assert!(matches!(
            crate::core::engine_core::launch_spec(z),
            crate::core::engine_core::LaunchSpec::Script(_)
        ));
        z.launch_mode = crate::core::config::LaunchMode::Attach;
        z.tab_behavior = crate::core::config::TabBehavior::Ignore;
        z.key_delay = 999;
        z.url = "https://old".into();
        z.title_match = "Old title".into();
        z.macro_enabled = true;
        z.trigger_title = "Trigger".into();
        z.macro_text = "^t".into();
        z.notes = "note".into();
    }
    handle(CommandPayload::ZoneUnassign { id: 1 }, &mut inner, &mut ctx).unwrap();
    let z = &inner.draft.active().zones[0];
    let defaults = crate::core::config::Zone::default();
    assert_eq!(z.label, "");
    assert_eq!(z.exe, "");
    assert_eq!(z.path, "");
    assert_eq!(z.launcher_path, defaults.launcher_path);
    assert_eq!(z.launcher_show_console, defaults.launcher_show_console);
    assert_eq!(z.launch_mode, defaults.launch_mode);
    assert_eq!(z.url, "");
    assert_eq!(z.title_match, "");
    assert_eq!(z.tab_behavior, defaults.tab_behavior);
    assert!(!z.macro_enabled);
    assert_eq!(z.trigger_title, "");
    assert_eq!(z.macro_text, "");
    assert_eq!(z.notes, "");
    assert_eq!(z.key_delay, defaults.key_delay);
    // Geometry and identity are untouched (D3).
    assert_eq!((z.id, z.x, z.y, z.w, z.h), (1, 0.0, 0.0, 50.0, 100.0));
    // The decisive regression: no leftover script can execute on Apply.
    assert!(!matches!(
        crate::core::engine_core::launch_spec(z),
        crate::core::engine_core::LaunchSpec::Script(_)
    ));
}

#[test]
fn custom_app_add_merge_remove_and_persist() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let dir = std::env::temp_dir().join(format!("zoneflow-custom-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let exe_path = dir.join("PortableWhere.exe");
    std::fs::write(&exe_path, b"").unwrap();
    let exe_str = exe_path.to_string_lossy().to_string();

    // Invalid extension rejected.
    let txt_path = dir.join("notes.txt");
    std::fs::write(&txt_path, b"").unwrap();
    let err = handle(
        CommandPayload::CustomAppAdd {
            name: "Notes".into(),
            path: txt_path.to_string_lossy().to_string(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap_err();
    assert!(err.to_string().contains(".exe"), "got {err}");
    // Missing file rejected.
    assert!(handle(
        CommandPayload::CustomAppAdd {
            name: "Nope".into(),
            path: dir.join("nope.exe").to_string_lossy().to_string(),
        },
        &mut inner,
        &mut ctx,
    )
    .is_err());

    // Add with blank name → file-stem fallback.
    handle(
        CommandPayload::CustomAppAdd {
            name: String::new(),
            path: exe_str.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.custom_apps.len(), 1);
    assert_eq!(inner.draft.custom_apps[0].name, "PortableWhere");

    // Duplicate (case/slash variant) rejected.
    let dup = exe_str.replace('\\', "/").to_uppercase();
    assert!(handle(
        CommandPayload::CustomAppAdd {
            name: "Dup".into(),
            path: dup,
        },
        &mut inner,
        &mut ctx,
    )
    .is_err());

    // Merged into the installed AppsList with the custom: id.
    let v = handle(
        CommandPayload::AppsList {
            source: "installed".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    let dtos: Vec<crate::api::dto::AppEntryDto> = serde_json::from_value(v).unwrap();
    let entry = dtos
        .iter()
        .find(|d| d.id == format!("custom:{exe_str}"))
        .expect("custom entry merged into installed list");
    assert_eq!(entry.label, "PortableWhere");
    assert_eq!(entry.exe, "PortableWhere.exe");
    assert_eq!(entry.path, exe_str);

    // Persisted to the save-path config on disk.
    let saved = std::fs::read_to_string(inner.save_path.clone().unwrap()).unwrap();
    assert!(
        saved.contains("PortableWhere"),
        "config must persist custom app"
    );

    // Remove → gone from draft, list, and a second remove errors.
    handle(
        CommandPayload::CustomAppRemove {
            path: exe_str.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(inner.draft.custom_apps.is_empty());
    let v = handle(
        CommandPayload::AppsList {
            source: "installed".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    let dtos: Vec<crate::api::dto::AppEntryDto> = serde_json::from_value(v).unwrap();
    assert!(dtos.iter().all(|d| !d.id.starts_with("custom:")));
    assert!(handle(
        CommandPayload::CustomAppRemove {
            path: exe_str.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn custom_app_add_with_unsaved_gap_does_not_persist_gap() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let dir =
        std::env::temp_dir().join(format!("zoneflow-custom-add-dirty-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let exe_path = dir.join("DirtyAdd.exe");
    std::fs::write(&exe_path, b"").unwrap();
    let exe_str = exe_path.to_string_lossy().to_string();
    let save_path = inner.save_path.clone().unwrap();

    // Unsaved edit: gap 8 (saved) -> 15 (draft only).
    inner.draft.gap = 15;
    assert!(inner.is_dirty());

    handle(
        CommandPayload::CustomAppAdd {
            name: "DirtyAdd".into(),
            path: exe_str.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();

    assert_eq!(inner.draft.gap, 15, "draft keeps the edited gap");
    assert_eq!(inner.draft.custom_apps.len(), 1);
    assert!(
        inner.is_dirty(),
        "draft must remain dirty after a custom-app add"
    );
    let written: crate::core::config::AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&save_path).unwrap()).unwrap();
    assert_eq!(written.gap, 8, "on-disk config must keep the OLD gap");
    assert_eq!(written.custom_apps.len(), 1);
    assert_eq!(written.custom_apps[0].name, "DirtyAdd");
    assert_eq!(written.custom_apps[0].path, exe_str);
    let baseline: crate::core::config::AppConfig =
        serde_json::from_str(&inner.last_saved_json).unwrap();
    assert_eq!(
        baseline.gap, 8,
        "baseline reflects only the custom_apps change"
    );
    assert_eq!(baseline.custom_apps.len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&save_path);
}

#[test]
fn custom_app_remove_with_unsaved_gap_does_not_persist_gap() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let dir = std::env::temp_dir().join(format!(
        "zoneflow-custom-remove-dirty-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let exe_path = dir.join("DirtyRemove.exe");
    std::fs::write(&exe_path, b"").unwrap();
    let exe_str = exe_path.to_string_lossy().to_string();
    let save_path = inner.save_path.clone().unwrap();

    // Add on a clean draft so disk + baseline both contain the entry.
    handle(
        CommandPayload::CustomAppAdd {
            name: "DirtyRemove".into(),
            path: exe_str.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(!inner.is_dirty());

    // Unsaved edit, then remove the custom app.
    inner.draft.gap = 15;
    inner.bump_draft_rev();
    assert!(inner.is_dirty());
    handle(
        CommandPayload::CustomAppRemove {
            path: exe_str.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();

    assert_eq!(inner.draft.gap, 15, "draft keeps the edited gap");
    assert!(inner.draft.custom_apps.is_empty());
    assert!(
        inner.is_dirty(),
        "draft must remain dirty after a custom-app remove"
    );
    let written: crate::core::config::AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&save_path).unwrap()).unwrap();
    assert_eq!(written.gap, 8, "on-disk config must keep the OLD gap");
    assert!(
        written.custom_apps.is_empty(),
        "on-disk config must reflect the removal"
    );
    let baseline: crate::core::config::AppConfig =
        serde_json::from_str(&inner.last_saved_json).unwrap();
    assert_eq!(
        baseline.gap, 8,
        "baseline reflects only the custom_apps change"
    );
    assert!(baseline.custom_apps.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&save_path);
}

#[test]
fn custom_app_add_remove_on_clean_draft_stays_clean() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let dir = std::env::temp_dir().join(format!("zoneflow-custom-clean-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let exe_path = dir.join("CleanApp.exe");
    std::fs::write(&exe_path, b"").unwrap();
    let exe_str = exe_path.to_string_lossy().to_string();
    let save_path = inner.save_path.clone().unwrap();
    assert!(!inner.is_dirty());

    handle(
        CommandPayload::CustomAppAdd {
            name: "CleanApp".into(),
            path: exe_str.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(!inner.is_dirty(), "add on a clean draft stays clean");

    handle(
        CommandPayload::CustomAppRemove {
            path: exe_str.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(!inner.is_dirty(), "remove on a clean draft stays clean");
    let written: crate::core::config::AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&save_path).unwrap()).unwrap();
    assert!(written.custom_apps.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&save_path);
}

#[test]
fn custom_app_add_save_failure_rolls_back() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.save_path = Some(failing_save_path());
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let dir = std::env::temp_dir().join(format!("zoneflow-custom-add-fail-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let exe_path = dir.join("FailAdd.exe");
    std::fs::write(&exe_path, b"").unwrap();
    let exe_str = exe_path.to_string_lossy().to_string();

    inner.draft.gap = 15;
    let baseline_before = inner.last_saved_json.clone();
    let err = handle(
        CommandPayload::CustomAppAdd {
            name: "FailAdd".into(),
            path: exe_str.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap_err();
    assert!(
        matches!(err, ApiError::Internal(_)),
        "expected Internal, got {err:?}"
    );
    assert!(
        inner.draft.custom_apps.is_empty(),
        "failed add must roll the in-memory list back"
    );
    assert_eq!(inner.draft.gap, 15, "other draft edits are retained");
    assert_eq!(
        inner.last_saved_json, baseline_before,
        "baseline must not change on failure"
    );
    assert!(inner.is_dirty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn custom_app_remove_save_failure_rolls_back() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let dir = std::env::temp_dir().join(format!(
        "zoneflow-custom-remove-fail-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let exe_path = dir.join("FailRemove.exe");
    std::fs::write(&exe_path, b"").unwrap();
    let exe_str = exe_path.to_string_lossy().to_string();

    handle(
        CommandPayload::CustomAppAdd {
            name: "FailRemove".into(),
            path: exe_str.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.custom_apps.len(), 1);

    inner.draft.gap = 15;
    let baseline_before = inner.last_saved_json.clone();
    inner.save_path = Some(failing_save_path());
    let err = handle(
        CommandPayload::CustomAppRemove {
            path: exe_str.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap_err();
    assert!(
        matches!(err, ApiError::Internal(_)),
        "expected Internal, got {err:?}"
    );
    assert_eq!(
        inner.draft.custom_apps.len(),
        1,
        "failed remove must roll the in-memory list back"
    );
    assert_eq!(inner.draft.custom_apps[0].path, exe_str);
    assert_eq!(inner.draft.gap, 15);
    assert_eq!(
        inner.last_saved_json, baseline_before,
        "baseline must not change on failure"
    );
    assert!(inner.is_dirty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn undo_redo_revert_resync_native_state_like_reload() {
    // N2: Undo/Redo/Revert restore a whole draft, so they must push
    // the same full-state native syncs as Reload (menu, toggle
    // label, combined hotkeys, overlay style, drag-snap options,
    // auto-snap) — not just refresh the loaded-settings snapshot.
    fn assert_full_sync(queue: &Arc<NativeQueue>, what: &str) {
        let drained = queue.drain();
        let has = |pred: &dyn Fn(&NativeMessage) -> bool| drained.iter().any(pred);
        assert!(
            has(&|m| matches!(m, NativeMessage::RebuildMenu { .. })),
            "{what} must rebuild the menu: {drained:?}"
        );
        assert!(
            has(&|m| matches!(m, NativeMessage::SetToggleLabel { .. })),
            "{what} must set the toggle label: {drained:?}"
        );
        assert!(
            has(&|m| matches!(m, NativeMessage::ReregisterHotkeys { .. })),
            "{what} must re-register combined bindings: {drained:?}"
        );
        assert!(
            has(&|m| matches!(m, NativeMessage::SetOverlayStyle { .. })),
            "{what} must sync overlay style: {drained:?}"
        );
        assert!(
            has(&|m| matches!(m, NativeMessage::SetDragSnapOptions { .. })),
            "{what} must sync drag-snap options: {drained:?}"
        );
        assert!(
            has(&|m| matches!(m, NativeMessage::SetAutoSnap { .. })),
            "{what} must sync auto-snap: {drained:?}"
        );
    }

    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    inner.draft.gap = 10;
    inner.push_history();
    inner.draft.gap = 20;
    inner.push_history();
    queue.drain();

    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    assert_eq!(inner.draft.gap, 10);
    assert_full_sync(&queue, "Undo");

    handle(CommandPayload::Redo, &mut inner, &mut ctx).unwrap();
    assert_eq!(inner.draft.gap, 20);
    assert_full_sync(&queue, "Redo");

    // Revert: dirty edit discarded back to the saved baseline (gap 8).
    handle(CommandPayload::Revert, &mut inner, &mut ctx).unwrap();
    assert_eq!(inner.draft.gap, 8);
    assert_full_sync(&queue, "Revert");
}

#[test]
fn zone_crud_split_merge_and_last_zone_deletion() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ZoneCreate {
            zone: ZoneDto::from(&Zone::new(0, "A", "a.exe", 0.0, 0.0, 100.0, 100.0)),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.active().zones.len(), 1);

    // Deleting the last zone is allowed and leaves the profile empty.
    handle(CommandPayload::ZoneDelete { id: 1 }, &mut inner, &mut ctx).unwrap();
    assert!(
        inner.draft.active().zones.is_empty(),
        "deleting the last zone must empty the profile"
    );

    // An empty profile still serializes and applies safely.
    let json = serde_json::to_string(&inner.draft).unwrap();
    let back: crate::core::config::AppConfig = serde_json::from_str(&json).unwrap();
    assert!(
        back.active().zones.is_empty(),
        "empty profile must round-trip"
    );
    let applied = handle(
        CommandPayload::Apply {
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    let result: ApplyResultDto = serde_json::from_value(applied).unwrap();
    assert_eq!(result.message, "no zones in profile");
    assert_eq!(result.succeeded, 0);
    assert_eq!(result.failed, 0);

    // Creating a zone afterward works and reuses id 1 for an empty profile.
    handle(
        CommandPayload::ZoneCreate {
            zone: ZoneDto::from(&Zone::new(0, "B", "b.exe", 0.0, 0.0, 100.0, 100.0)),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.active().zones.len(), 1);
    assert_eq!(inner.draft.active().zones[0].id, 1);

    // Undo restores the deleted zone; Redo removes it again.
    // History: [empty, zone A, empty(after delete), zone B].
    // Undo from zone B -> empty(after delete); Undo again -> zone A.
    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    assert!(inner.draft.active().zones.is_empty());
    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    assert_eq!(
        inner.draft.active().zones.len(),
        1,
        "undo must restore the deleted zone"
    );
    assert_eq!(inner.draft.active().zones[0].label, "A");
    handle(CommandPayload::Redo, &mut inner, &mut ctx).unwrap();
    assert!(
        inner.draft.active().zones.is_empty(),
        "redo must remove the restored zone again"
    );

    // Split then merge still work on a freshly created zone.
    handle(
        CommandPayload::ZoneCreate {
            zone: ZoneDto::from(&Zone::new(0, "C", "c.exe", 0.0, 0.0, 100.0, 100.0)),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    handle(
        CommandPayload::ZoneSplit {
            id: 1,
            spec: SplitDto {
                axis: "x".into(),
                ratio: 0.5,
            },
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.active().zones.len(), 2);
    handle(
        CommandPayload::ZoneMerge {
            spec: MergeDto {
                source_id: 2,
                target_id: 1,
            },
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.active().zones.len(), 1);
}

#[test]
fn zone_clear_removes_all_zones_as_one_history_entry() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);

    // Clearing an already-empty profile is a no-op for history.
    let before_empty = inner.history.len();
    handle(CommandPayload::ZoneClear, &mut inner, &mut ctx).unwrap();
    assert!(inner.draft.active().zones.is_empty());
    assert_eq!(inner.selected_zone, -1);
    assert_eq!(
        inner.history.len(),
        before_empty,
        "clearing an empty profile must not add a history entry"
    );

    seed_two_zones(&mut inner);
    inner.selected_zone = 2;
    let before = inner.history.len();
    handle(CommandPayload::ZoneClear, &mut inner, &mut ctx).unwrap();
    assert!(
        inner.draft.active().zones.is_empty(),
        "ZoneClear must remove every zone from the active profile"
    );
    assert_eq!(inner.selected_zone, -1, "selection must be reset");
    assert_eq!(
        inner.history.len(),
        before + 1,
        "ZoneClear must push exactly one history entry"
    );
    assert!(
        inner
            .logs
            .iter()
            .any(|l| l.level == "info" && l.message == "Cleared 2 zones"),
        "ZoneClear must log the cleared count, got: {:?}",
        inner.logs.iter().map(|l| &l.message).collect::<Vec<_>>()
    );

    // One Undo restores the whole set; Redo clears it again.
    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    assert_eq!(
        inner.draft.active().zones.len(),
        2,
        "undo must restore all cleared zones"
    );
    assert_eq!(inner.draft.active().zones[0].label, "A");
    assert_eq!(inner.draft.active().zones[1].label, "B");
    handle(CommandPayload::Redo, &mut inner, &mut ctx).unwrap();
    assert!(
        inner.draft.active().zones.is_empty(),
        "redo must clear the restored zones again"
    );
}

#[test]
fn zone_create_defaults_gap_zero_and_clamps() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    // Default DTO gap (0) stays 0 for a new zone.
    let dto = ZoneDto {
        label: "New".into(),
        ..Default::default()
    };
    handle(
        CommandPayload::ZoneCreate { zone: dto },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.active().zones[0].gap, 0);
    // Out-of-range gaps are clamped by the worker.
    let dto = ZoneDto {
        label: "Huge".into(),
        gap: 999,
        ..Default::default()
    };
    handle(
        CommandPayload::ZoneCreate { zone: dto },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.active().zones[1].gap, 20);
    let dto = ZoneDto {
        label: "Neg".into(),
        gap: -7,
        ..Default::default()
    };
    handle(
        CommandPayload::ZoneCreate { zone: dto },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.active().zones[2].gap, 0);
}

#[test]
fn zone_update_clamps_gap() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_two_zones(&mut inner);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let mut dto = ZoneDto::from(&inner.draft.active().zones[0].clone());
    dto.gap = 999;
    handle(
        CommandPayload::ZoneUpdate {
            id: 1,
            zone: dto.clone(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.active().zones[0].gap, 20);
    dto.gap = -3;
    handle(
        CommandPayload::ZoneUpdate { id: 1, zone: dto },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.active().zones[0].gap, 0);
}

#[test]
fn zone_gap_set_all_clamps_and_is_single_undo() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_two_zones(&mut inner);
    inner.draft.active_mut().zones[0].gap = 3;
    inner.draft.active_mut().zones[1].gap = 5;
    inner.push_history();
    let before = inner.history.len();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ZoneGapSetAll { gap: 999 },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.active().zones[0].gap, 20, "clamped to 20");
    assert_eq!(inner.draft.active().zones[1].gap, 20);
    assert_eq!(inner.history.len(), before + 1, "exactly one history entry");
    // One Undo restores every zone's previous gap.
    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    assert_eq!(inner.draft.active().zones[0].gap, 3);
    assert_eq!(inner.draft.active().zones[1].gap, 5);
    // Negative clamps to 0.
    handle(
        CommandPayload::ZoneGapSetAll { gap: -9 },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.active().zones[0].gap, 0);
    assert_eq!(inner.draft.active().zones[1].gap, 0);
}

#[test]
fn wizard_apply_replace_uses_template_gap_for_first_zone() {
    // Fix 3: existing Zone 1 gap=8 + template gap=0 → all zones gap=0
    // (Zone 1 takes the template gap like zones 2+, not its old gap).
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_two_zones(&mut inner);
    inner.draft.active_mut().zones[0].gap = 8;
    inner.push_history();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let template = vec![
        ZoneDto {
            label: "Trio 1".into(),
            x: 0.0,
            y: 0.0,
            w: 34.0,
            h: 100.0,
            gap: 0,
            ..Default::default()
        },
        ZoneDto {
            label: "Trio 2".into(),
            x: 34.0,
            y: 0.0,
            w: 33.0,
            h: 100.0,
            gap: 0,
            ..Default::default()
        },
        ZoneDto {
            label: "Trio 3".into(),
            x: 67.0,
            y: 0.0,
            w: 33.0,
            h: 100.0,
            gap: 0,
            ..Default::default()
        },
    ];
    handle(
        CommandPayload::WizardApply {
            zones: template,
            replace: true,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.active().zones.len(), 3);
    assert!(
        inner.draft.active().zones.iter().all(|z| z.gap == 0),
        "replace with a gap=0 template must zero every zone gap, got {:?}",
        inner
            .draft
            .active()
            .zones
            .iter()
            .map(|z| z.gap)
            .collect::<Vec<_>>()
    );
    assert_eq!(inner.draft.active().zones[0].label, "Trio 1");
    assert_eq!(inner.draft.active().zones[0].w, 34.0);

    // Template first gap non-zero (6) → Zone 1 gap=6.
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_two_zones(&mut inner);
    inner.draft.active_mut().zones[0].gap = 8;
    inner.push_history();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let template = vec![ZoneDto {
        label: "Trio 1".into(),
        x: 0.0,
        y: 0.0,
        w: 34.0,
        h: 100.0,
        gap: 6,
        ..Default::default()
    }];
    handle(
        CommandPayload::WizardApply {
            zones: template,
            replace: true,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(
        inner.draft.active().zones[0].gap,
        6,
        "replace-first-slot must take the template gap"
    );
    assert_eq!(inner.draft.active().zones[0].label, "Trio 1");
    assert_eq!(inner.draft.active().zones[0].w, 34.0);
}

#[test]
fn batch_zone_update_creates_exactly_one_history_entry() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_two_zones(&mut inner);
    let before = inner.history.len();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let v = handle(
        CommandPayload::ZonesBatchUpdate {
            updates: vec![
                ZoneGeometryUpdateDto {
                    id: 1,
                    x: 0.0,
                    y: 0.0,
                    w: 40.0,
                    h: 100.0,
                },
                ZoneGeometryUpdateDto {
                    id: 2,
                    x: 40.0,
                    y: 0.0,
                    w: 60.0,
                    h: 100.0,
                },
            ],
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(
        inner.history.len(),
        before + 1,
        "a 2-zone divider drag must add exactly one undo point"
    );
    let updated: Vec<ZoneDto> = serde_json::from_value(v).unwrap();
    assert_eq!(updated.len(), 2);
    assert_eq!(updated[0].w, 40.0);
    assert_eq!(updated[1].x, 40.0);
}

#[test]
fn batch_zone_update_invalid_id_returns_error_without_partial_mutation() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_two_zones(&mut inner);
    let before = inner.history.len();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let err = handle(
        CommandPayload::ZonesBatchUpdate {
            updates: vec![
                ZoneGeometryUpdateDto {
                    id: 1,
                    x: 0.0,
                    y: 0.0,
                    w: 10.0,
                    h: 10.0,
                },
                ZoneGeometryUpdateDto {
                    id: 999,
                    x: 0.0,
                    y: 0.0,
                    w: 10.0,
                    h: 10.0,
                },
            ],
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap_err();
    assert!(matches!(err, ApiError::NotFound(_)));
    let z1 = inner
        .draft
        .active()
        .zones
        .iter()
        .find(|z| z.id == 1)
        .unwrap();
    assert_eq!(
        (z1.x, z1.y, z1.w, z1.h),
        (0.0, 0.0, 50.0, 100.0),
        "the valid zone must not be mutated when a later id is invalid"
    );
    assert_eq!(inner.history.len(), before, "no undo point on error");
}

/// Task 4.5 (#34): WizardApply replace is atomic with exactly one
/// history entry — first zone reused in place (exe preserved), the
/// rest replaced — and one Undo restores the original layout.
#[test]
fn wizard_apply_replace_is_atomic_with_one_history_entry() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_two_zones(&mut inner);
    let before = inner.history.len();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let template = vec![
        ZoneDto {
            label: "Trio 1".into(),
            x: 0.0,
            y: 0.0,
            w: 34.0,
            h: 100.0,
            ..Default::default()
        },
        ZoneDto {
            label: "Trio 2".into(),
            x: 34.0,
            y: 0.0,
            w: 33.0,
            h: 100.0,
            ..Default::default()
        },
        ZoneDto {
            label: "Trio 3".into(),
            x: 67.0,
            y: 0.0,
            w: 33.0,
            h: 100.0,
            ..Default::default()
        },
    ];
    handle(
        CommandPayload::WizardApply {
            zones: template,
            replace: true,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(
        inner.history.len(),
        before + 1,
        "whole template must be exactly one undo point"
    );
    let zones = &inner.draft.active().zones;
    assert_eq!(zones.len(), 3);
    assert_eq!(zones[0].id, 1, "first zone reused in place");
    assert_eq!(zones[0].exe, "a.exe", "reused zone keeps its assignment");
    assert_eq!(zones[0].label, "Trio 1");
    assert_eq!(zones[0].w, 34.0);
    assert_eq!(zones[1].label, "Trio 2");
    assert_eq!(zones[2].label, "Trio 3");

    // One Undo restores the exact pre-template layout.
    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    let zones = &inner.draft.active().zones;
    assert_eq!(zones.len(), 2);
    assert_eq!(zones[0].label, "A");
    assert_eq!(zones[1].label, "B");
}

/// Task 4.5 (#34): non-replace WizardApply rejects overlapping
/// template zones before mutating — zones, history and selection
/// unchanged, error logged for the Console channel.
#[test]
fn wizard_apply_non_replace_overlap_rejected_without_mutation() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_two_zones(&mut inner);
    let before = inner.history.len();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let err = handle(
        CommandPayload::WizardApply {
            zones: vec![ZoneDto {
                label: "Duo 1".into(),
                x: 0.0,
                y: 0.0,
                w: 50.0,
                h: 100.0,
                ..Default::default()
            }],
            replace: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap_err();
    assert!(
        matches!(err, ApiError::BadRequest(_)),
        "overlap must be a client error, got {err:?}"
    );
    assert!(err.to_string().contains("overlaps"), "got: {err}");
    let zones = &inner.draft.active().zones;
    assert_eq!(zones.len(), 2, "rejected template must not mutate");
    assert_eq!(zones[0].label, "A");
    assert_eq!(inner.history.len(), before, "no undo point on rejection");
    assert!(
        inner
            .logs_since(0)
            .iter()
            .any(|l| l.message.contains("wizard apply failed")),
        "rejection must be logged"
    );

    // Edge-touching (shared border) is not overlap: a template zone
    // exactly covering the gap between A and B... A is 0..50, B is
    // 50..100, so a 50-wide zone at x=50 overlaps B; use a zone in
    // the y-gap instead — none exists (full height), so verify the
    // pure predicate directly.
    assert!(!rects_overlap(
        (0.0, 0.0, 50.0, 100.0),
        (50.0, 0.0, 50.0, 100.0)
    ));
    assert!(rects_overlap(
        (0.0, 0.0, 50.0, 100.0),
        (49.0, 0.0, 50.0, 100.0)
    ));
    assert!(!rects_overlap(
        (0.0, 0.0, 50.0, 50.0),
        (0.0, 50.0, 50.0, 50.0)
    ));
}

#[test]
fn undo_after_batch_restores_all_zones_atomically() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_two_zones(&mut inner);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ZonesBatchUpdate {
            updates: vec![
                ZoneGeometryUpdateDto {
                    id: 1,
                    x: 0.0,
                    y: 0.0,
                    w: 30.0,
                    h: 100.0,
                },
                ZoneGeometryUpdateDto {
                    id: 2,
                    x: 30.0,
                    y: 0.0,
                    w: 70.0,
                    h: 100.0,
                },
            ],
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    let zones = &inner.draft.active().zones;
    let z1 = zones.iter().find(|z| z.id == 1).unwrap();
    let z2 = zones.iter().find(|z| z.id == 2).unwrap();
    assert_eq!((z1.x, z1.y, z1.w, z1.h), (0.0, 0.0, 50.0, 100.0));
    assert_eq!((z2.x, z2.y, z2.w, z2.h), (50.0, 0.0, 50.0, 100.0));
}
