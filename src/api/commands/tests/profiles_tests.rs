use super::*;
use crate::api::commands::profiles::outcome_status;
use crate::api::dto::{ApplyIntent, PreviewDto, ZoneOutcomeDto, ZoneOutcomeStatus};

#[test]
fn d2_dirty_guard_blocks_without_discard_and_leaves_state_unchanged() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.draft.gap = 99; // make dirty
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let err = handle(
        CommandPayload::Apply {
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap_err();
    assert!(matches!(err, ApiError::DirtyState));
    assert!(inner.is_dirty());
    assert_eq!(inner.draft.gap, 99);
}

/// Task 4.2 (#41): Apply with `discard_dirty=true` (the toolbar
/// Discard-&-apply retry) reverts the draft worker-side, then applies
/// the last saved state and records the outcome like any apply.
#[test]
fn apply_with_discard_dirty_reverts_then_applies() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.draft.gap = 99; // make dirty
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let value = handle(
        CommandPayload::Apply {
            discard_dirty: true,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.gap, 8, "discard must revert the dirty edit");
    assert!(!inner.is_dirty());
    let result = apply_result(value);
    assert_eq!(result.profile, inner.selected_profile);
    assert!(
        inner.last_apply.is_some(),
        "discard-retry apply must record last_apply (Task 4.1)"
    );
    // The DirtyState Display text is what the GUI toast shows.
    assert_eq!(
        ApiError::DirtyState.to_string(),
        "unsaved changes — save or discard first"
    );
}

#[test]
fn d2_discard_reverts_then_executes() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.draft.gap = 99;
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ProfileLoad {
            name: "Coding".into(),
            discard_dirty: true,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    // The dirty gap edit was discarded; loading the profile then makes the
    // draft dirty again by design (active_profile changed).
    assert_eq!(inner.draft.gap, 8);
    assert_eq!(inner.draft.active_profile, "Coding");
}

#[test]
fn d2_all_three_profile_ops_are_guarded() {
    for payload in [
        CommandPayload::ProfileLoad {
            name: "Coding".into(),
            discard_dirty: false,
        },
        CommandPayload::ProfileSelect {
            name: "Coding".into(),
            discard_dirty: false,
        },
        CommandPayload::ProfileApply {
            name: "Coding".into(),
            discard_dirty: false,
        },
        CommandPayload::Apply {
            discard_dirty: false,
        },
        CommandPayload::LaunchArrange {
            discard_dirty: false,
        },
    ] {
        let (mut inner, queue, shutdown, mut cache) = setup();
        inner.draft.gap = 42;
        let mut ctx = test_context(&queue, &shutdown, &mut cache);
        let err = handle(payload, &mut inner, &mut ctx).unwrap_err();
        assert!(
            matches!(err, ApiError::DirtyState),
            "payload was not guarded"
        );
    }
}

#[test]
fn profile_create_switches_active_and_selected_to_empty_profile() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    // Seed a zone in the current active profile so we can prove the new
    // profile starts with a genuinely blank canvas.
    inner
        .draft
        .active_mut()
        .zones
        .push(Zone::new(1, "Old", "old.exe", 0.0, 0.0, 100.0, 100.0));
    // Keep the draft clean so the create guard passes; the seeded zone
    // remains in the old profile while the new one starts empty.
    inner.last_saved_json = serde_json::to_string(&inner.draft).unwrap();
    handle(
        CommandPayload::ProfileCreate {
            name: "Gaming".into(),
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.active_profile, "Gaming");
    assert_eq!(inner.selected_profile, "Gaming");
    assert_eq!(inner.selected_zone, -1);
    // D6: creating a profile never changes the Applied dimension.
    assert_eq!(inner.applied_profile, "Website");
    assert!(
        inner.draft.profiles.get("Gaming").unwrap().zones.is_empty(),
        "a new profile must have zero zones"
    );
    assert!(inner.draft.active().zones.is_empty());
    let snap = inner.state_snapshot(
        RectDto {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        },
        &HotkeyFailures::default(),
        false,
    );
    assert!(snap.zones.is_empty());
    assert_eq!(snap.selected, "Gaming");
}

#[test]
fn profile_create_dirty_without_discard_returns_409_unchanged() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.draft.gap = 99; // make dirty
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let err = handle(
        CommandPayload::ProfileCreate {
            name: "Gaming".into(),
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap_err();
    assert!(matches!(err, ApiError::DirtyState));
    assert!(!inner.draft.profiles.contains_key("Gaming"));
    assert_eq!(inner.draft.active_profile, "Website");
    assert_eq!(inner.selected_profile, "Website");
    assert_eq!(inner.draft.gap, 99);
    assert!(inner.is_dirty());
}

#[test]
fn profile_create_dirty_with_discard_reverts_then_switches() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.draft.gap = 99; // make dirty
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ProfileCreate {
            name: "Gaming".into(),
            discard_dirty: true,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.gap, 8, "the dirty edit was discarded first");
    assert_eq!(inner.draft.active_profile, "Gaming");
    assert_eq!(inner.selected_profile, "Gaming");
    assert_eq!(inner.applied_profile, "Website");
    assert!(inner.draft.active().zones.is_empty());
}

#[test]
fn d4_disable_guards_apply_and_launch() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.layout_enabled = false;
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let v = handle(
        CommandPayload::Apply {
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(v["inactive"], true);
    assert_eq!(v["reason"], "layout_disabled");
    let v = handle(
        CommandPayload::LaunchArrange {
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(v["inactive"], true);
}

/// F2: StartupAutoApply is a silent no-op when the opt-in is off, when
/// the layout is disabled, or when the draft is dirty at startup; with
/// the opt-in on + enabled + clean it takes the LaunchArrange path.
#[test]
fn startup_auto_apply_gating() {
    // Opt-in off (default): no-op ok, nothing applied.
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let v = handle(
        CommandPayload::Action(Action::StartupAutoApply),
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(v["ok"], true);
    assert!(inner.last_apply.is_none(), "opt-in off must not apply");

    // Opt-in on but layout disabled: no-op ok (not inactive_result).
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.draft.settings.auto_launch_on_startup = true;
    inner.layout_enabled = false;
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let v = handle(
        CommandPayload::Action(Action::StartupAutoApply),
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(v["ok"], true);
    assert!(
        v.get("inactive").is_none(),
        "disabled startup apply is a plain no-op"
    );
    assert!(inner.last_apply.is_none());

    // Opt-in on + enabled but dirty draft: info log + no-op, draft kept.
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.draft.settings.auto_launch_on_startup = true;
    inner.draft.gap = 99; // dirty
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let v = handle(
        CommandPayload::Action(Action::StartupAutoApply),
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(v["ok"], true);
    assert!(inner.last_apply.is_none(), "dirty startup must not apply");
    assert_eq!(inner.draft.gap, 99, "dirty draft must be left untouched");
    assert!(inner.is_dirty());

    // Opt-in on + enabled + clean: LaunchArrange path records an apply.
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.draft.settings.auto_launch_on_startup = true;
    // Refresh the saved baseline so the opt-in itself is not "dirty".
    inner.last_saved_json = serde_json::to_string(&inner.draft).unwrap();
    assert!(!inner.is_dirty());
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let v = handle(
        CommandPayload::Action(Action::StartupAutoApply),
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    let result: ApplyResultDto = serde_json::from_value(v).unwrap();
    assert_eq!(result.intent, ApplyIntent::LaunchArrange);
    assert!(
        inner.last_apply.is_some(),
        "startup apply must record last_apply"
    );
    assert_eq!(inner.applied_profile, inner.selected_profile);
}

/// F3: CycleWindowInZone mirrors Retile — inactive ok() while disabled.
#[test]
fn cycle_window_in_zone_disabled_is_inactive_noop() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.layout_enabled = false;
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    for delta in [1, -1] {
        let v = handle(
            CommandPayload::Action(Action::CycleWindowInZone(delta)),
            &mut inner,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(v["inactive"], true);
        assert_eq!(v["reason"], "layout_disabled");
    }
}

#[test]
fn d6_select_only_does_not_change_applied_or_draft() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ProfileSelect {
            name: "Trading".into(),
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.selected_profile, "Trading");
    assert_eq!(inner.applied_profile, "Website");
    assert_eq!(inner.draft.active_profile, "Website");
    assert!(!inner.is_dirty());
}

#[test]
fn d6_load_changes_draft_but_not_applied() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ProfileLoad {
            name: "Coding".into(),
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.active_profile, "Coding");
    assert_eq!(inner.applied_profile, "Website");
    assert!(inner.is_dirty());
}

#[test]
fn d5_preview_never_executes() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner
        .draft
        .active_mut()
        .zones
        .push(Zone::new(1, "A", "a.exe", 0.0, 0.0, 50.0, 100.0));
    inner
        .draft
        .active_mut()
        .zones
        .push(Zone::new(2, "B", "b.exe", 50.0, 0.0, 50.0, 100.0));
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let v = handle(CommandPayload::Preview, &mut inner, &mut ctx).unwrap();
    let dto: PreviewDto = serde_json::from_value(v).unwrap();
    assert!(!dto.executed);
    assert_eq!(dto.steps.len(), 2);
    // Task F9: structured placements mirror the steps.
    assert_eq!(dto.placements.len(), 2);
    assert_eq!(dto.placements[0].label, "A");
    assert_eq!(
        (
            dto.placements[0].x,
            dto.placements[0].y,
            dto.placements[0].w,
            dto.placements[0].h
        ),
        (0.0, 0.0, 50.0, 100.0)
    );
    assert_eq!(dto.placements[1].label, "B");
    assert_eq!(
        (
            dto.placements[1].x,
            dto.placements[1].y,
            dto.placements[1].w,
            dto.placements[1].h
        ),
        (50.0, 0.0, 50.0, 100.0)
    );
    assert_eq!(dto.placements[0].text, dto.steps[0]);
    assert_eq!(dto.placements[1].text, dto.steps[1]);
}

#[test]
fn d5_preview_names_the_launcher_not_the_exe() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut zone = Zone::new(1, "A", "a.exe", 0.0, 0.0, 50.0, 100.0);
    zone.launcher_path = r"C:\Scripts\run.bat".into();
    inner.draft.active_mut().zones.push(zone);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let v = handle(CommandPayload::Preview, &mut inner, &mut ctx).unwrap();
    let dto: PreviewDto = serde_json::from_value(v).unwrap();
    assert!(!dto.executed);
    assert_eq!(dto.steps.len(), 1);
    assert!(dto.steps[0].contains(r"C:\Scripts\run.bat"));
    assert!(
        !dto.steps[0].contains("launch/attach a.exe"),
        "preview must not claim the EXE will be launched"
    );
}

#[test]
fn profile_crud_updates_all_three_name_references() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ProfileRename {
            name: "Website".into(),
            new_name: "Home".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(inner.draft.profiles.contains_key("Home"));
    assert_eq!(inner.applied_profile, "Home");
    assert_eq!(inner.selected_profile, "Home");
    assert_eq!(inner.draft.active_profile, "Home");
    handle(
        CommandPayload::ProfileDuplicate {
            name: "Home".into(),
            new_name: "Copy".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(inner.draft.profiles.contains_key("Copy"));
    handle(
        CommandPayload::ProfileDelete {
            name: "Copy".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(!inner.draft.profiles.contains_key("Copy"));
}

/// Rename / Duplicate / Delete carry no `guard_dirty`: while the draft
/// is dirty they succeed directly, preserve the active profile's
/// unsaved edits, and Duplicate copies those unsaved edits into the
/// copy (the draft is the source of truth).
#[test]
fn profile_rename_duplicate_delete_while_dirty_preserve_unsaved_edits() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    // Unsaved edit in the active profile (Website): a zone that exists
    // only in the draft, never saved.
    inner.draft.active_mut().zones.push(Zone::new(
        77,
        "Unsaved",
        "unsaved.exe",
        0.0,
        0.0,
        10.0,
        10.0,
    ));
    assert!(inner.is_dirty(), "seeded zone must make the draft dirty");
    let mut ctx = test_context(&queue, &shutdown, &mut cache);

    // Rename a non-active profile while dirty: succeeds, edits kept.
    handle(
        CommandPayload::ProfileRename {
            name: "Coding".into(),
            new_name: "Dev".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(inner.draft.profiles.contains_key("Dev"));
    assert!(
        inner
            .draft
            .profiles
            .get("Website")
            .unwrap()
            .zones
            .iter()
            .any(|z| z.id == 77),
        "rename must preserve the active profile's unsaved zone"
    );
    assert!(inner.is_dirty(), "rename must not clean the draft");

    // Duplicate the active profile while dirty: the copy inherits the
    // unsaved zone.
    handle(
        CommandPayload::ProfileDuplicate {
            name: "Website".into(),
            new_name: "Website copy".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(
        inner
            .draft
            .profiles
            .get("Website copy")
            .unwrap()
            .zones
            .iter()
            .any(|z| z.id == 77),
        "duplicate while dirty must copy the unsaved edits"
    );

    // Delete a non-active profile while dirty: succeeds, active edits
    // preserved, draft still dirty.
    handle(
        CommandPayload::ProfileDelete { name: "Dev".into() },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(!inner.draft.profiles.contains_key("Dev"));
    assert!(
        inner
            .draft
            .profiles
            .get("Website")
            .unwrap()
            .zones
            .iter()
            .any(|z| z.id == 77),
        "deleting another profile must preserve the active unsaved zone"
    );
    assert!(inner.is_dirty());
}

/// Deleting the ACTIVE profile while dirty succeeds directly (no
/// DirtyState), falls back coherently, and one Undo restores the
/// profile together with its unsaved zone.
#[test]
fn profile_delete_active_while_dirty_succeeds_and_undoes() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.draft.active_mut().zones.push(Zone::new(
        77,
        "Unsaved",
        "unsaved.exe",
        0.0,
        0.0,
        10.0,
        10.0,
    ));
    // A real zone edit records a history point; mirror that so Undo
    // lands on the seeded state.
    inner.push_history();
    assert!(inner.is_dirty());
    assert_eq!(inner.draft.active_profile, "Website");
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ProfileDelete {
            name: "Website".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(!inner.draft.profiles.contains_key("Website"));
    assert_profile_dimensions_coherent(&inner);

    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    assert!(
        inner
            .draft
            .profiles
            .get("Website")
            .unwrap()
            .zones
            .iter()
            .any(|z| z.id == 77),
        "undo must restore the deleted profile with its unsaved zone"
    );
    assert_profile_dimensions_coherent(&inner);
}

#[test]
fn undo_rename_restores_profile_dimensions_and_apply_succeeds() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    // Rename the active/applied/selected profile in one atomic command.
    handle(
        CommandPayload::ProfileRename {
            name: "Website".into(),
            new_name: "Home".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.selected_profile, "Home");
    assert_eq!(inner.applied_profile, "Home");
    assert_eq!(inner.draft.active_profile, "Home");

    // Undo must restore the old name in all three dimensions, not leave
    // selected/applied pointing at "Home" (absent from the restored draft).
    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    assert_eq!(inner.selected_profile, "Website");
    assert_eq!(inner.applied_profile, "Website");
    assert_eq!(inner.draft.active_profile, "Website");
    assert!(inner.draft.profiles.contains_key("Website"));
    assert!(!inner.draft.profiles.contains_key("Home"));
    assert_profile_dimensions_coherent(&inner);

    // The original failure mode: Apply on the selected profile returned
    // not_found because selected_profile named a profile absent from draft.
    let applied = handle(
        CommandPayload::Apply {
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    let result: ApplyResultDto = serde_json::from_value(applied).unwrap();
    assert_eq!(result.profile, "Website");
    assert_profile_dimensions_coherent(&inner);

    // Redo restores the renamed state coherently.
    handle(CommandPayload::Redo, &mut inner, &mut ctx).unwrap();
    assert_eq!(inner.selected_profile, "Home");
    assert_eq!(inner.applied_profile, "Home");
    assert_profile_dimensions_coherent(&inner);
}

#[test]
fn undo_delete_restores_deleted_profile_dimensions() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    // Delete the active/applied/selected profile. Applied is cleared (D-rule),
    // Selected falls back to the first remaining profile.
    handle(
        CommandPayload::ProfileDelete {
            name: "Website".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.applied_profile, "");
    assert_eq!(inner.selected_profile, "Coding");
    assert!(!inner.draft.profiles.contains_key("Website"));
    assert_profile_dimensions_coherent(&inner);

    // Undo restores the deleted profile. Applied was cleared by the delete
    // (stale in the restored draft), so it is repaired from the snapshot.
    // Selected "Coding" is still a valid profile in the restored draft, so
    // the operational selection is kept rather than rewound to "Website".
    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    assert!(inner.draft.profiles.contains_key("Website"));
    assert_eq!(inner.selected_profile, "Coding");
    assert_eq!(inner.applied_profile, "Website");
    assert_eq!(inner.draft.active_profile, "Website");
    assert_profile_dimensions_coherent(&inner);

    // Redo re-applies the delete coherently (Applied cleared, Selected valid).
    handle(CommandPayload::Redo, &mut inner, &mut ctx).unwrap();
    assert!(!inner.draft.profiles.contains_key("Website"));
    assert_eq!(inner.applied_profile, "");
    assert_eq!(inner.selected_profile, "Coding");
    assert_profile_dimensions_coherent(&inner);
}

#[test]
fn undo_create_reverts_selected_and_applied_and_removes_new_profile() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ProfileCreate {
            name: "Gaming".into(),
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.selected_profile, "Gaming");
    assert_eq!(inner.applied_profile, "Website"); // D6: create never applies
    assert!(inner.draft.profiles.contains_key("Gaming"));
    assert_profile_dimensions_coherent(&inner);

    // Undo removes the new profile and reverts Selected to the prior profile.
    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    assert!(!inner.draft.profiles.contains_key("Gaming"));
    assert_eq!(inner.selected_profile, "Website");
    assert_eq!(inner.applied_profile, "Website");
    assert_eq!(inner.draft.active_profile, "Website");
    assert_profile_dimensions_coherent(&inner);

    // Redo re-creates it coherently. The current selection "Website" is
    // still valid in the redone draft, so it is kept (operational state is
    // never rewound) rather than being forced back to "Gaming".
    handle(CommandPayload::Redo, &mut inner, &mut ctx).unwrap();
    assert!(inner.draft.profiles.contains_key("Gaming"));
    assert_eq!(inner.selected_profile, "Website");
    assert_eq!(inner.applied_profile, "Website");
    assert_profile_dimensions_coherent(&inner);
}

#[test]
fn undo_after_profile_load_and_select_keeps_selected_coherent() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);

    // ProfileLoad pushes a history point and changes both Selected and the
    // draft's active profile.
    handle(
        CommandPayload::ProfileLoad {
            name: "Coding".into(),
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.selected_profile, "Coding");
    assert_eq!(inner.draft.active_profile, "Coding");
    assert_profile_dimensions_coherent(&inner);

    // Undo restores the pre-load draft. Selected "Coding" is still a valid
    // profile there, so the operational selection is kept rather than being
    // rewound to "Website"; both dimensions remain coherent.
    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    assert_eq!(inner.selected_profile, "Coding");
    assert_eq!(inner.applied_profile, "Website");
    assert_profile_dimensions_coherent(&inner);

    // ProfileSelect changes only Selected (no history point). A subsequent
    // undo of a later history entry must still leave a coherent Selected.
    handle(
        CommandPayload::ProfileSelect {
            name: "Trading".into(),
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.selected_profile, "Trading");
    assert_profile_dimensions_coherent(&inner);
    handle(
        CommandPayload::ProfileCreate {
            name: "Fresh".into(),
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.selected_profile, "Fresh");
    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    assert_eq!(inner.selected_profile, "Website");
    assert_profile_dimensions_coherent(&inner);
    handle(CommandPayload::Redo, &mut inner, &mut ctx).unwrap();
    // "Website" is still valid in the redone draft, so the current selection
    // is kept; the newly re-created "Fresh" profile is not force-selected.
    assert_eq!(inner.selected_profile, "Website");
    assert_profile_dimensions_coherent(&inner);
}

#[test]
fn undo_after_apply_keeps_applied_and_selected_profiles() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);

    // A history point recorded while Website was applied/selected. Update
    // the dirty baseline so Apply's D2 guard does not reject the command.
    inner.draft.gap = 12;
    inner.push_history();
    inner.last_saved_json = serde_json::to_string(&inner.draft).unwrap();
    assert_eq!(inner.applied_profile, "Website");
    assert_eq!(inner.selected_profile, "Website");

    // Apply a different profile. Apply is operational: it changes Applied
    // and Selected WITHOUT creating a history point.
    let applied = handle(
        CommandPayload::ProfileApply {
            name: "Coding".into(),
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    let result: ApplyResultDto = serde_json::from_value(applied).unwrap();
    assert_eq!(result.profile, "Coding", "Apply must not return not_found");
    assert_eq!(inner.applied_profile, "Coding");
    assert_eq!(inner.selected_profile, "Coding");

    // Undo the earlier edit. The operational Apply must survive it: the old
    // code rewound Applied to Website while Windows were still arranged per
    // Coding, so the UI lied about which profile was actually applied.
    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    assert_eq!(inner.draft.gap, 8);
    assert_eq!(inner.applied_profile, "Coding");
    assert_eq!(inner.selected_profile, "Coding");
    assert_profile_dimensions_coherent(&inner);
}

#[test]
fn undo_after_profile_select_keeps_valid_selection() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);

    // A history point recorded while Website was selected.
    inner.draft.gap = 12;
    inner.push_history();
    inner.last_saved_json = serde_json::to_string(&inner.draft).unwrap();

    // ProfileSelect is operational (no history point).
    handle(
        CommandPayload::ProfileSelect {
            name: "Trading".into(),
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.selected_profile, "Trading");

    // Undo the edit: Trading is still a valid profile in the restored draft,
    // so the current selection must survive rather than being rewound.
    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    assert_eq!(inner.draft.gap, 8);
    assert_eq!(inner.selected_profile, "Trading");
    assert_profile_dimensions_coherent(&inner);
}

#[test]
fn apply_refreshes_tray_menu_after_applied_changes() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    // Select a different profile so Apply actually changes Applied.
    handle(
        CommandPayload::ProfileSelect {
            name: "Coding".into(),
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    queue.drain(); // discard the rebuild emitted by Select
    handle(
        CommandPayload::Apply {
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.applied_profile, "Coding");
    assert!(
        queue
            .drain()
            .iter()
            .any(|m| matches!(m, NativeMessage::RebuildMenu { .. })),
        "Apply must refresh the tray checkmark/header"
    );
}

#[test]
fn disable_then_enable_toggles_runtime_flag() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(CommandPayload::Disable, &mut inner, &mut ctx).unwrap();
    assert!(!inner.layout_enabled);
    handle(CommandPayload::Enable, &mut inner, &mut ctx).unwrap();
    assert!(inner.layout_enabled);
}

/// F6: the tray toggle's disabled→enabled transition must re-apply the
/// selected profile exactly like the UI Enable command (D4).
#[test]
fn tray_enable_on_clean_draft_reapplies_selected_profile() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.layout_enabled = false;
    inner.selected_profile = "Coding".into();
    inner.applied_profile = "Website".into();
    assert!(!inner.is_dirty(), "default draft must be clean");
    let mut ctx = test_context(&queue, &shutdown, &mut cache);

    handle(
        CommandPayload::Action(Action::ToggleEnabled),
        &mut inner,
        &mut ctx,
    )
    .unwrap();

    assert!(inner.layout_enabled, "tray toggle must enable the layout");
    assert_eq!(
        inner.applied_profile, "Coding",
        "clean enable must re-apply the selected profile"
    );
    assert_eq!(inner.selected_profile, "Coding");
}

/// F6 + D2: a dirty draft is never applied, even when the tray enables.
#[test]
fn tray_enable_on_dirty_draft_does_not_reapply() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.layout_enabled = false;
    inner.selected_profile = "Coding".into();
    inner.applied_profile = "Website".into();
    inner.draft.gap = 99; // make the draft dirty
    assert!(inner.is_dirty());
    let mut ctx = test_context(&queue, &shutdown, &mut cache);

    handle(
        CommandPayload::Action(Action::ToggleEnabled),
        &mut inner,
        &mut ctx,
    )
    .unwrap();

    assert!(inner.layout_enabled, "the runtime flag still flips");
    assert_eq!(
        inner.applied_profile, "Website",
        "dirty draft must never be applied (D2)"
    );
    assert_eq!(inner.selected_profile, "Coding", "selection is untouched");
}

/// F6: the enabled→disabled transition only flips the flag and notifies;
/// it must not apply anything or change the applied/selected dimensions.
#[test]
fn tray_disable_just_flips_without_apply() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.selected_profile = "Coding".into();
    inner.applied_profile = "Website".into();
    assert!(inner.layout_enabled);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);

    handle(
        CommandPayload::Action(Action::ToggleEnabled),
        &mut inner,
        &mut ctx,
    )
    .unwrap();

    assert!(!inner.layout_enabled, "tray toggle must disable the layout");
    assert_eq!(inner.applied_profile, "Website", "disable must not apply");
    assert_eq!(inner.selected_profile, "Coding", "selection is untouched");
}

/// Task 4.1: every apply path records its outcome into the snapshot
/// (seq-stamped) so tray-originated applies surface in the GUI
/// results panel; a layout-disabled apply records the inactive mark.
#[test]
fn profile_apply_records_last_apply_in_snapshot() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_zone(&mut inner, "zoneflow-no-such-app-xyz.exe", "", true);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ProfileApply {
            name: "Website".into(),
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    let snap = inner.state_snapshot(
        RectDto {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        },
        &HotkeyFailures::default(),
        false,
    );
    let dto = snap.last_apply.expect("apply must be recorded");
    assert_eq!(dto.failed, 1, "unresolved zone must count as failed");
    assert!(!snap.last_apply_inactive);
    assert_eq!(snap.last_apply_seq, 1);

    // Layout-disabled apply records the inactive marker instead.
    inner.layout_enabled = false;
    handle(
        CommandPayload::ProfileApply {
            name: "Website".into(),
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    let snap = inner.state_snapshot(
        RectDto {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        },
        &HotkeyFailures::default(),
        false,
    );
    assert!(snap.last_apply.is_none());
    assert!(snap.last_apply_inactive);
    assert_eq!(snap.last_apply_seq, 2);
}

#[test]
fn apply_intent_is_separate_from_outcomes() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_zone(&mut inner, "", "", true); // unassigned
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let result = apply_result(
        handle(
            CommandPayload::Apply {
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap(),
    );
    assert_eq!(result.intent, ApplyIntent::Apply);
    assert_eq!(result.outcomes.len(), 1);
    assert_eq!(result.outcomes[0].status, ZoneOutcomeStatus::Unassigned);
    assert_eq!(result.outcomes[0].zone_id, 1);
    assert_eq!((result.succeeded, result.failed, result.skipped), (0, 0, 1));
    assert!(result.message.contains("unassigned"));
}

#[test]
fn apply_never_spawns_but_launch_arrange_does() {
    let missing = "zoneflow-no-such-app-xyz.exe";
    // Apply: no running candidate in attach mode -> unresolved, no spawn.
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_zone(&mut inner, missing, "", true);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let applied = apply_result(
        handle(
            CommandPayload::Apply {
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap(),
    );
    assert_eq!(applied.intent, ApplyIntent::Apply);
    assert_eq!(applied.outcomes[0].status, ZoneOutcomeStatus::Unresolved);
    assert_eq!(
        (applied.succeeded, applied.failed, applied.skipped),
        (0, 1, 0)
    );

    // Launch & Arrange: same zone, but the verb tries to spawn and fails.
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_zone(&mut inner, missing, "", false);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let launched = apply_result(
        handle(
            CommandPayload::LaunchArrange {
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap(),
    );
    assert_eq!(launched.intent, ApplyIntent::LaunchArrange);
    assert_eq!(launched.outcomes[0].status, ZoneOutcomeStatus::LaunchFailed);
    assert_eq!(
        (launched.succeeded, launched.failed, launched.skipped),
        (0, 1, 0)
    );
}

#[test]
fn unassigned_zone_is_skipped_even_in_launch_mode() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_zone(&mut inner, "", "", false);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let result = apply_result(
        handle(
            CommandPayload::LaunchArrange {
                discard_dirty: false,
            },
            &mut inner,
            &mut ctx,
        )
        .unwrap(),
    );
    assert_eq!(result.intent, ApplyIntent::LaunchArrange);
    assert_eq!(result.outcomes[0].status, ZoneOutcomeStatus::Unassigned);
    assert_eq!(result.skipped, 1);
    assert_eq!(result.failed, 0);
}

#[test]
fn every_zone_failure_maps_to_a_defined_status() {
    use crate::platform::win32::ZoneFailure;
    assert_eq!(
        outcome_status(ZoneFailure::Unassigned),
        ZoneOutcomeStatus::Unassigned
    );
    assert_eq!(
        outcome_status(ZoneFailure::Unresolved),
        ZoneOutcomeStatus::Unresolved
    );
    assert_eq!(
        outcome_status(ZoneFailure::AmbiguousPath),
        ZoneOutcomeStatus::AmbiguousPath
    );
    assert_eq!(
        outcome_status(ZoneFailure::AmbiguousWindow),
        ZoneOutcomeStatus::AmbiguousWindow
    );
    assert_eq!(
        outcome_status(ZoneFailure::NotRunning),
        ZoneOutcomeStatus::NotRunning
    );
    assert_eq!(
        outcome_status(ZoneFailure::NoEligibleWindow),
        ZoneOutcomeStatus::NoEligibleWindow
    );
    assert_eq!(
        outcome_status(ZoneFailure::LaunchFailed),
        ZoneOutcomeStatus::LaunchFailed
    );
    assert_eq!(
        outcome_status(ZoneFailure::LauncherFailed),
        ZoneOutcomeStatus::LauncherFailed
    );
}

#[test]
fn no_window_and_not_running_outcomes_are_counted_as_failed() {
    let result = ApplyResultDto::new(
        "Coding".into(),
        ApplyIntent::Apply,
        vec![
            ZoneOutcomeDto {
                zone_id: 1,
                label: "A".into(),
                exe: "a.exe".into(),
                status: ZoneOutcomeStatus::NoEligibleWindow,
                message: "a.exe has no arrangeable window (hidden/0x0)".into(),
                launched: true, // spawned, but no window appeared
            },
            ZoneOutcomeDto {
                zone_id: 2,
                label: "B".into(),
                exe: "b.exe".into(),
                status: ZoneOutcomeStatus::NotRunning,
                message: "b.exe is not running (attach mode)".into(),
                launched: false,
            },
        ],
    );
    assert_eq!((result.succeeded, result.failed, result.skipped), (0, 2, 0));
    assert_eq!(result.message, "1 no eligible window, 1 not running");
    // A failed outcome still records that a process was spawned.
    let json = serde_json::to_value(&result).unwrap();
    assert_eq!(json["outcomes"][0]["launched"], true);
    assert_eq!(json["outcomes"][1]["launched"], false);
}

#[test]
fn apply_result_wire_shape_has_no_launched_field() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_zone(&mut inner, "", "", true);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let value = handle(
        CommandPayload::Apply {
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(value["intent"], "apply");
    assert_eq!(value["outcomes"][0]["status"], "unassigned");
    assert_eq!(value["outcomes"][0]["launched"], false);
    assert_eq!(value["skipped"], 1);
    assert!(
        value.get("launched").is_none(),
        "the old top-level intent field must stay removed"
    );
}

/* ---------------- F5: per-profile hotkeys ---------------- */

#[test]
fn profile_apply_hotkey_path_shows_hud_but_gui_apply_does_not() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    seed_zone(&mut inner, "zoneflow-no-such-app-xyz.exe", "", true);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);

    // GUI-style ProfileApply command: no HUD.
    handle(
        CommandPayload::ProfileApply {
            name: "Website".into(),
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    let gui_drained = queue.drain();
    assert!(
        !gui_drained
            .iter()
            .any(|m| matches!(m, NativeMessage::ShowProfileHud { .. })),
        "GUI Apply must not show the HUD"
    );
    assert!(
        !gui_drained
            .iter()
            .any(|m| matches!(m, NativeMessage::FlashZones)),
        "GUI Apply must not flash zones"
    );

    // Hotkey path (Action::ProfileApply): HUD after successful apply.
    handle(
        CommandPayload::Action(Action::ProfileApply("Website".into())),
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    let drained = queue.drain();
    assert!(
        drained.iter().any(|m| matches!(
            m,
            NativeMessage::ShowProfileHud { name, .. } if name == "Website"
        )),
        "hotkey profile apply must show the HUD: {drained:?}"
    );
    assert!(
        drained
            .iter()
            .any(|m| matches!(m, NativeMessage::FlashZones)),
        "hotkey profile apply must flash zones: {drained:?}"
    );
}

/* ---------------- F4/F6: real-window move tests ---------------- */

#[test]
fn profile_rename_moves_last_zones_and_updates_sidecar() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let dir = unique_last_zones_dir("rename_deferred_save");
    inner.save_path = Some(dir.join("ScreenLayout.json"));
    reset_last_zones(&mut inner);
    inner.last_zones.record("Coding", r"c:\apps\a.exe", &[1, 2]);
    inner.last_zones.record("Coding", r"c:\apps\b.exe", &[3]);
    let sidecar = inner.last_zones_path();
    inner.last_zones.save_to(&sidecar);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ProfileRename {
            name: "Coding".into(),
            // Padded on purpose: the handler trims, and the last-zone
            // rename must use the trimmed name.
            new_name: "  AICoding  ".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(
        inner.last_zones.lookup("AICoding", r"c:\apps\a.exe"),
        Some(vec![1, 2]),
        "rename must move last-zone history to the new profile name in memory"
    );
    assert_eq!(
        inner.last_zones.lookup("AICoding", r"c:\apps\b.exe"),
        Some(vec![3])
    );
    assert_eq!(inner.last_zones.lookup("Coding", r"c:\apps\a.exe"), None);
    // Deferred: the sidecar on disk is UNCHANGED before Save.
    let text = std::fs::read_to_string(&sidecar).unwrap();
    assert!(
        text.contains("\"Coding\""),
        "sidecar must still contain the old name before Save: {text}"
    );
    assert!(
        !text.contains("\"AICoding\""),
        "sidecar must not contain the new name before Save: {text}"
    );
    // Full Save flushes the deferred rename.
    handle(CommandPayload::Save, &mut inner, &mut ctx).unwrap();
    let text = std::fs::read_to_string(&sidecar).unwrap();
    assert!(
        text.contains("\"AICoding\""),
        "sidecar must contain the new profile name after Save: {text}"
    );
    assert!(
        !text.contains("\"Coding\""),
        "sidecar must not contain the old profile name as a key after Save: {text}"
    );
    let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
    assert_eq!(
        loaded.lookup("AICoding", r"c:\apps\a.exe"),
        Some(vec![1, 2])
    );
    assert_eq!(loaded.lookup("AICoding", r"c:\apps\b.exe"), Some(vec![3]));
    assert_eq!(loaded.lookup("Coding", r"c:\apps\a.exe"), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn profile_delete_purges_last_zones_and_updates_sidecar() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let dir = unique_last_zones_dir("delete_deferred_save");
    inner.save_path = Some(dir.join("ScreenLayout.json"));
    reset_last_zones(&mut inner);
    inner.last_zones.record("Coding", r"c:\apps\a.exe", &[1, 2]);
    let sidecar = inner.last_zones_path();
    inner.last_zones.save_to(&sidecar);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ProfileDelete {
            name: "Coding".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(
        inner.last_zones.lookup("Coding", r"c:\apps\a.exe"),
        None,
        "delete must purge last-zone history for the deleted profile in memory"
    );
    assert_eq!(inner.last_zones.total_entries(), 0);
    // Deferred: disk intact before Save.
    let text = std::fs::read_to_string(&sidecar).unwrap();
    assert!(
        text.contains("\"Coding\""),
        "sidecar must still contain the deleted profile before Save: {text}"
    );
    // Full Save flushes the deferred purge.
    handle(CommandPayload::Save, &mut inner, &mut ctx).unwrap();
    let text = std::fs::read_to_string(&sidecar).unwrap();
    assert!(
        !text.contains("\"Coding\""),
        "sidecar must not retain the deleted profile after Save: {text}"
    );
    let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
    assert_eq!(loaded.lookup("Coding", r"c:\apps\a.exe"), None);
    assert_eq!(loaded.total_entries(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_then_record_under_new_name_then_save_preserves_fresh_record() {
    let _guard = crate::platform::win32::REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let dir = unique_last_zones_dir("rename_record_save");
    inner.save_path = Some(dir.join("ScreenLayout.json"));
    reset_last_zones(&mut inner);
    inner.last_zones.record("Coding", r"c:\apps\a.exe", &[1, 2]);
    let sidecar = inner.last_zones_path();
    inner.last_zones.save_to(&sidecar);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ProfileRename {
            name: "Coding".into(),
            new_name: "AICoding".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    // Fresh snap under the new name: lands in already-renamed memory
    // and must NOT persist while the rename persist is pending.
    let hwnd_h = create_worker_test_window(200, 200, 420, 320);
    let hwnd = hwnd_h.0 as isize;
    inner.record_last_zone("AICoding", hwnd, &[7]);
    assert_eq!(
        inner.last_zones.lookup("AICoding", &test_exe_key()),
        Some(vec![7]),
        "fresh record must land in memory under the new name"
    );
    let text = std::fs::read_to_string(&sidecar).unwrap();
    assert!(
        text.contains("\"Coding\"") && !text.contains("\"AICoding\""),
        "sidecar must be unchanged while pending: {text}"
    );
    destroy_worker_test_window(hwnd_h);
    // Save: fresh record preserved (no clobber), migrated keys present.
    handle(CommandPayload::Save, &mut inner, &mut ctx).unwrap();
    let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
    assert_eq!(
        loaded.lookup("AICoding", r"c:\apps\a.exe"),
        Some(vec![1, 2]),
        "migrated history must survive the save"
    );
    assert_eq!(
        loaded.lookup("AICoding", &test_exe_key()),
        Some(vec![7]),
        "fresh record under the new name must not be clobbered by the save"
    );
    assert_eq!(loaded.lookup("Coding", r"c:\apps\a.exe"), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_then_revert_restores_last_zones_from_disk() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let dir = unique_last_zones_dir("rename_revert");
    inner.save_path = Some(dir.join("ScreenLayout.json"));
    reset_last_zones(&mut inner);
    inner.last_zones.record("Coding", r"c:\apps\a.exe", &[1, 2]);
    let sidecar = inner.last_zones_path();
    inner.last_zones.save_to(&sidecar);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ProfileRename {
            name: "Coding".into(),
            new_name: "AICoding".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(
        inner.last_zones.lookup("AICoding", r"c:\apps\a.exe"),
        Some(vec![1, 2])
    );
    handle(CommandPayload::Revert, &mut inner, &mut ctx).unwrap();
    assert_eq!(
        inner.last_zones.lookup("Coding", r"c:\apps\a.exe"),
        Some(vec![1, 2]),
        "revert must restore last-zone history under the old name from disk"
    );
    assert_eq!(inner.last_zones.lookup("AICoding", r"c:\apps\a.exe"), None);
    let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
    assert_eq!(loaded.lookup("Coding", r"c:\apps\a.exe"), Some(vec![1, 2]));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_then_undo_then_save_leaves_no_orphan_sidecar_keys() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let dir = unique_last_zones_dir("rename_undo_save");
    inner.save_path = Some(dir.join("ScreenLayout.json"));
    reset_last_zones(&mut inner);
    inner.last_zones.record("Coding", r"c:\apps\a.exe", &[1, 2]);
    let sidecar = inner.last_zones_path();
    inner.last_zones.save_to(&sidecar);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ProfileRename {
            name: "Coding".into(),
            new_name: "AICoding".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    assert!(
        inner.draft.profiles.contains_key("Coding"),
        "undo must restore the old profile in the draft"
    );
    assert!(!inner.draft.profiles.contains_key("AICoding"));
    handle(CommandPayload::Save, &mut inner, &mut ctx).unwrap();
    let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
    assert!(
        loaded
            .map
            .keys()
            .all(|k| inner.draft.profiles.contains_key(k)),
        "sidecar keys must be a subset of saved profiles, got {:?}",
        loaded.map.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        loaded.lookup("AICoding", r"c:\apps\a.exe"),
        None,
        "no orphan new-name history may be persisted after undo+save"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn delete_then_revert_restores_last_zones_from_disk() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let dir = unique_last_zones_dir("delete_revert");
    inner.save_path = Some(dir.join("ScreenLayout.json"));
    reset_last_zones(&mut inner);
    inner.last_zones.record("Coding", r"c:\apps\a.exe", &[1, 2]);
    let sidecar = inner.last_zones_path();
    inner.last_zones.save_to(&sidecar);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ProfileDelete {
            name: "Coding".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.last_zones.lookup("Coding", r"c:\apps\a.exe"), None);
    handle(CommandPayload::Revert, &mut inner, &mut ctx).unwrap();
    assert_eq!(
        inner.last_zones.lookup("Coding", r"c:\apps\a.exe"),
        Some(vec![1, 2]),
        "revert must restore purged history from the untouched disk sidecar"
    );
    let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
    assert_eq!(loaded.lookup("Coding", r"c:\apps\a.exe"), Some(vec![1, 2]));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn record_with_no_pending_persists_immediately() {
    let _guard = crate::platform::win32::REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, _queue, _shutdown, _cache) = setup();
    let dir = unique_last_zones_dir("record_immediate");
    inner.save_path = Some(dir.join("ScreenLayout.json"));
    reset_last_zones(&mut inner);
    let hwnd_h = create_worker_test_window(200, 200, 420, 320);
    let hwnd = hwnd_h.0 as isize;
    inner.record_last_zone("Coding", hwnd, &[4]);
    destroy_worker_test_window(hwnd_h);
    // No Save involved: the sidecar must already hold the record.
    let sidecar = inner.last_zones_path();
    let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
    assert_eq!(
        loaded.lookup("Coding", &test_exe_key()),
        Some(vec![4]),
        "a record with no pending rename/delete must persist immediately"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn save_failure_retains_pending_and_later_save_persists() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let dir = unique_last_zones_dir("save_failure_pending");
    let config_path = dir.join("ScreenLayout.json");
    inner.save_path = Some(config_path.clone());
    reset_last_zones(&mut inner);
    inner.last_zones.record("Coding", r"c:\apps\a.exe", &[1, 2]);
    let sidecar = inner.last_zones_path();
    inner.last_zones.save_to(&sidecar);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ProfileRename {
            name: "Coding".into(),
            new_name: "AICoding".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    // Point the seam at a nonexistent directory: the config write
    // fails, so the deferred sidecar persist must be retained.
    let missing = dir.join("missing_subdir").join("ScreenLayout.json");
    inner.save_path = Some(missing);
    assert!(
        handle(CommandPayload::Save, &mut inner, &mut ctx).is_err(),
        "save into a missing directory must fail"
    );
    let text = std::fs::read_to_string(&sidecar).unwrap();
    assert!(
        text.contains("\"Coding\"") && !text.contains("\"AICoding\""),
        "failed save must leave the sidecar unchanged: {text}"
    );
    assert_eq!(
        inner.last_zones.lookup("AICoding", r"c:\apps\a.exe"),
        Some(vec![1, 2]),
        "in-memory rename must survive the failed save"
    );
    // Restore the seam: the retained pending persist now flushes.
    inner.save_path = Some(config_path);
    handle(CommandPayload::Save, &mut inner, &mut ctx).unwrap();
    let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
    assert_eq!(
        loaded.lookup("AICoding", r"c:\apps\a.exe"),
        Some(vec![1, 2]),
        "later successful save must persist the retained pending rename"
    );
    assert_eq!(loaded.lookup("Coding", r"c:\apps\a.exe"), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn partial_save_does_not_flush_pending_last_zones() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let dir = unique_last_zones_dir("partial_save_pending");
    inner.save_path = Some(dir.join("ScreenLayout.json"));
    reset_last_zones(&mut inner);
    inner.last_zones.record("Coding", r"c:\apps\a.exe", &[1, 2]);
    let sidecar = inner.last_zones_path();
    inner.last_zones.save_to(&sidecar);
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::ProfileRename {
            name: "Coding".into(),
            new_name: "AICoding".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    // Partial save: must neither persist the renamed memory nor
    // clear the pending flag.
    inner.save_custom_apps_only().unwrap();
    let text = std::fs::read_to_string(&sidecar).unwrap();
    assert!(
        text.contains("\"Coding\"") && !text.contains("\"AICoding\""),
        "partial save must leave the sidecar unchanged: {text}"
    );
    // Full Save flushes (proves pending survived the partial save:
    // with pending cleared, reconcile would find nothing to drop
    // and the sidecar would stay under the old name).
    handle(CommandPayload::Save, &mut inner, &mut ctx).unwrap();
    let loaded = crate::api::last_zones::LastZoneMemory::load_from(&sidecar);
    assert_eq!(
        loaded.lookup("AICoding", r"c:\apps\a.exe"),
        Some(vec![1, 2]),
        "full save after a partial save must flush the pending rename"
    );
    assert_eq!(loaded.lookup("Coding", r"c:\apps\a.exe"), None);
    let _ = std::fs::remove_dir_all(&dir);
}
