use super::*;
use crate::api::commands::settings::{
    autostart_api_error, autostart_needs_write, installed_cache_fresh, INSTALLED_APPS_TTL_SECS,
};

#[test]
fn app_options_update_autostart_and_close_action() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    // auto_start stays false (the default), so no registry write occurs.
    handle(
        CommandPayload::AppOptionsSet {
            options: crate::api::dto::AppOptionsDto {
                auto_start: false,
                close_action: crate::core::config::CloseAction::Exit,
                ..Default::default()
            },
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(!inner.draft.auto_start);
    assert_eq!(
        inner.draft.close_action,
        crate::core::config::CloseAction::Exit
    );
    assert_eq!(
        inner.draft.gap, 8,
        "global gap is retained/deprecated, untouched by options"
    );
}

#[test]
fn app_options_set_leaves_global_gap_untouched() {
    // Phase A: AppOptionsDto no longer carries a gap; the retained
    // AppConfig.gap (migration source / dirty sentinel) is untouched.
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(
        CommandPayload::AppOptionsSet {
            options: AppOptionsDto {
                auto_start: false,
                close_action: crate::core::config::CloseAction::Ask,
                ..Default::default()
            },
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.gap, 8);
}

#[test]
fn settings_set_clamps_out_of_range_values() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let settings = SettingsDto {
        grid_cols: 999,
        min_zone_pct: -5.0,
        snap_points: vec![],
        ..SettingsDto::default()
    };
    handle(
        CommandPayload::SettingsSet { settings },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.settings.grid_cols, 24);
    assert_eq!(inner.draft.settings.min_zone_pct, 1.0);
    assert_eq!(inner.draft.settings.snap_points, vec![25.0, 50.0, 75.0]);
}

#[test]
fn settings_apply_creates_exactly_one_history_entry() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let before = inner.history.len();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let settings = SettingsDto {
        grid_cols: 9,
        ..SettingsDto::default()
    };
    let options = AppOptionsDto {
        // Match the registered truth so the deferred registry commit is
        // a no-op on any machine (never write the real registry in tests).
        auto_start: crate::platform::autostart::is_auto_start(),
        close_action: crate::core::config::CloseAction::Exit,
        ..Default::default()
    };
    handle(
        CommandPayload::SettingsApply { settings, options },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(
        inner.history.len(),
        before + 1,
        "one Apply must create exactly one undo point"
    );
    assert_eq!(inner.draft.settings.grid_cols, 9);
    assert_eq!(
        inner.draft.close_action,
        crate::core::config::CloseAction::Exit
    );
    assert_eq!(
        inner.draft.gap, 8,
        "retained global gap untouched by options"
    );

    // A single undo reverts settings and options together.
    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    assert_eq!(inner.draft.settings.grid_cols, 12);
    assert_eq!(
        inner.draft.close_action,
        crate::core::config::CloseAction::Ask
    );
    assert_eq!(inner.draft.gap, 8);
}

#[test]
fn settings_apply_persists_to_disk_and_clears_dirty() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let path = inner.save_path.clone().unwrap();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let settings = SettingsDto {
        grid_cols: 9,
        ..SettingsDto::default()
    };
    let options = AppOptionsDto {
        // Match the registered truth so the deferred registry commit is
        // a no-op on any machine (never write the real registry in tests).
        auto_start: crate::platform::autostart::is_auto_start(),
        close_action: crate::core::config::CloseAction::Exit,
        ..Default::default()
    };
    handle(
        CommandPayload::SettingsApply { settings, options },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert!(!inner.is_dirty(), "persisted settings become the baseline");
    let written: crate::core::config::AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written.settings.grid_cols, 9);
    assert_eq!(written.gap, 8, "retained global gap persists unchanged");
    assert_eq!(written.close_action, crate::core::config::CloseAction::Exit);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn settings_apply_save_failure_returns_error_without_overlay_sync() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    // `loaded_settings()` is process-global: restore the prior snapshot
    // on drop (including assertion panic) so this test cannot leak its
    // mutated settings into parallel tests.
    struct RestoreLoadedSettings(crate::core::config::Settings);
    impl Drop for RestoreLoadedSettings {
        fn drop(&mut self) {
            crate::core::config::refresh_loaded_settings(&self.0);
        }
    }
    let _restore = RestoreLoadedSettings(crate::core::config::loaded_settings());
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.save_path = Some(failing_save_path());
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let err = handle(
        CommandPayload::SettingsApply {
            settings: SettingsDto {
                grid_cols: 9,
                ..SettingsDto::default()
            },
            options: AppOptionsDto {
                auto_start: false,
                close_action: crate::core::config::CloseAction::Ask,
                ..Default::default()
            },
        },
        &mut inner,
        &mut ctx,
    )
    .expect_err("a failed disk write must not report success");
    assert!(
        matches!(err, ApiError::Internal(_)),
        "expected Internal, got {err:?}"
    );
    assert!(
        inner.is_dirty(),
        "the unpersisted edit stays dirty for retry"
    );
    assert!(
        !queue
            .drain()
            .iter()
            .any(|m| matches!(m, NativeMessage::SetOverlayStyle { .. })),
        "the native overlay must not sync settings that failed to persist"
    );
    assert_eq!(
        crate::core::config::loaded_settings().grid_cols,
        9,
        "the loaded snapshot must mirror the mutated draft even though \
         the save failed (eager refresh, like SettingsSet)"
    );
    assert_eq!(inner.draft.settings.grid_cols, 9);
}

/// Task 2.2-A: installed-cache validity is (not expired) AND (same cap).
/// Pure decision test — no real enumeration runs.
#[test]
fn installed_cache_fresh_requires_same_cap_and_within_ttl() {
    let entry = AppEntry {
        id: "x".into(),
        label: "X".into(),
        exe: "x.exe".into(),
        path: String::new(),
    };
    let fresh = Some((Instant::now(), 200, vec![entry.clone()]));
    assert!(installed_cache_fresh(&fresh, 200), "fresh + same cap hits");
    assert!(
        !installed_cache_fresh(&fresh, 50),
        "a changed cap must miss even within the TTL"
    );
    let expired = Some((
        Instant::now() - std::time::Duration::from_secs(INSTALLED_APPS_TTL_SECS + 1),
        200,
        vec![entry],
    ));
    assert!(
        !installed_cache_fresh(&expired, 200),
        "past the TTL must miss even with the same cap"
    );
    assert!(!installed_cache_fresh(&None, 200), "empty cache misses");
}

#[test]
fn autostart_needs_write_only_when_registry_differs_from_target() {
    assert!(!autostart_needs_write(false, false));
    assert!(!autostart_needs_write(true, true));
    assert!(autostart_needs_write(false, true));
    assert!(autostart_needs_write(true, false));
}

/// Task 1.2-C: with the registry commit deferred until after the disk
/// persist, a save failure must leave the real registry value untouched
/// even when the apply flipped the autostart target. (Read-only under
/// the new code: the commit is never reached.)
#[test]
fn settings_apply_save_failure_leaves_registry_untouched() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let registered_before = crate::platform::autostart::is_auto_start();
    inner.draft.auto_start = registered_before;
    inner.save_path = Some(failing_save_path());
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let err = handle(
        CommandPayload::SettingsApply {
            settings: SettingsDto::default(),
            options: AppOptionsDto {
                auto_start: !registered_before,
                close_action: crate::core::config::CloseAction::Ask,
                ..Default::default()
            },
        },
        &mut inner,
        &mut ctx,
    )
    .expect_err("a failed disk write must not report success");
    assert!(
        matches!(err, ApiError::Internal(_)),
        "expected Internal, got {err:?}"
    );
    assert_eq!(
        crate::platform::autostart::is_auto_start(),
        registered_before,
        "the registry must not move when the save failed"
    );
    assert!(
        inner.is_dirty(),
        "the unpersisted edit stays dirty for retry"
    );
}

/// Task 1.2-B: every handler that replaces the draft's settings must
/// refresh the free-function snapshot (`loaded_settings()`, read by app
/// enumeration) — SettingsApply via its save, SettingsSet explicitly,
/// and Undo/Redo/Revert after restoring a draft. One sequential test so
/// the shared global snapshot is never raced by a second assert here.
#[test]
fn settings_mutations_refresh_loaded_settings_snapshot() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let options = AppOptionsDto {
        auto_start: crate::platform::autostart::is_auto_start(),
        close_action: crate::core::config::CloseAction::Ask,
        ..Default::default()
    };
    let grid = |cols: u32| SettingsDto {
        grid_cols: cols,
        ..SettingsDto::default()
    };

    handle(
        CommandPayload::SettingsApply {
            settings: grid(9),
            options,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(
        crate::core::config::loaded_settings().grid_cols,
        9,
        "SettingsApply's save must refresh the loaded snapshot"
    );

    handle(
        CommandPayload::SettingsSet { settings: grid(7) },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(
        crate::core::config::loaded_settings().grid_cols,
        7,
        "SettingsSet must refresh the loaded snapshot without a save"
    );
    assert!(inner.is_dirty(), "SettingsSet does not persist by itself");

    handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
    assert_eq!(
        crate::core::config::loaded_settings().grid_cols,
        9,
        "Undo restores the applied settings into the loaded snapshot"
    );

    handle(CommandPayload::Redo, &mut inner, &mut ctx).unwrap();
    assert_eq!(
        crate::core::config::loaded_settings().grid_cols,
        7,
        "Redo restores the edited settings into the loaded snapshot"
    );

    handle(CommandPayload::Revert, &mut inner, &mut ctx).unwrap();
    assert_eq!(
        crate::core::config::loaded_settings().grid_cols,
        9,
        "Revert restores the last saved settings into the loaded snapshot"
    );

    // Restore defaults so this test does not leak state into others.
    crate::core::config::refresh_loaded_settings(&crate::core::config::Settings::default());
}

#[test]
fn hotkeys_set_persists_to_disk_and_reregisters() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let path = inner.save_path.clone().unwrap();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let mut hotkeys = inner.draft.hotkeys.clone();
    hotkeys.insert("clear_layout".into(), "Ctrl+Alt+F9".into());
    handle(CommandPayload::HotkeysSet { hotkeys }, &mut inner, &mut ctx).unwrap();
    assert!(!inner.is_dirty(), "persisted hotkeys become the baseline");
    let written: crate::core::config::AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        written.hotkeys.get("clear_layout").map(String::as_str),
        Some("Ctrl+Alt+F9")
    );
    assert!(
        queue
            .drain()
            .iter()
            .any(|m| matches!(m, NativeMessage::ReregisterHotkeys { .. })),
        "a successful save must still re-register the live bindings"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn hotkeys_set_with_unsaved_gap_edit_keeps_gap_unsaved_and_stays_dirty() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let path = inner.save_path.clone().unwrap();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    // Unsaved zone-layout edit that a hotkey-only save must not persist.
    inner.draft.gap = 15;
    assert!(inner.is_dirty());
    let mut hotkeys = inner.draft.hotkeys.clone();
    hotkeys.insert("clear_layout".into(), "Ctrl+Alt+F9".into());
    handle(CommandPayload::HotkeysSet { hotkeys }, &mut inner, &mut ctx).unwrap();
    assert_eq!(inner.draft.gap, 15, "draft gap edit is retained in memory");
    assert!(
        inner.is_dirty(),
        "the unsaved gap edit must stay dirty after a hotkey-only save"
    );
    let written: crate::core::config::AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written.gap, 8, "on-disk gap must be the OLD saved value");
    assert_eq!(
        written.hotkeys.get("clear_layout").map(String::as_str),
        Some("Ctrl+Alt+F9")
    );
    let baseline: crate::core::config::AppConfig =
        serde_json::from_str(&inner.last_saved_json).unwrap();
    assert_eq!(baseline.gap, 8, "baseline gap must be unchanged");
    assert_eq!(
        baseline.hotkeys.get("clear_layout").map(String::as_str),
        Some("Ctrl+Alt+F9")
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn set_profile_hotkey_with_unsaved_gap_edit_keeps_gap_unsaved_and_stays_dirty() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let path = inner.save_path.clone().unwrap();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    inner.draft.gap = 15;
    assert!(inner.is_dirty());
    handle(
        CommandPayload::SetProfileHotkey {
            name: "Coding".into(),
            binding: "Ctrl+Alt+F9".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.gap, 15, "draft gap edit is retained in memory");
    assert!(
        inner.is_dirty(),
        "the unsaved gap edit must stay dirty after a profile-hotkey save"
    );
    let written: crate::core::config::AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written.gap, 8, "on-disk gap must be the OLD saved value");
    assert_eq!(written.profiles["Coding"].hotkey, "Ctrl+Alt+F9");
    let baseline: crate::core::config::AppConfig =
        serde_json::from_str(&inner.last_saved_json).unwrap();
    assert_eq!(baseline.gap, 8, "baseline gap must be unchanged");
    assert_eq!(baseline.profiles["Coding"].hotkey, "Ctrl+Alt+F9");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn hotkeys_set_save_failure_returns_error_without_reregistering() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.save_path = Some(failing_save_path());
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let mut hotkeys = inner.draft.hotkeys.clone();
    hotkeys.insert("clear_layout".into(), "Ctrl+Alt+F9".into());
    let err = handle(CommandPayload::HotkeysSet { hotkeys }, &mut inner, &mut ctx)
        .expect_err("a failed disk write must not report success");
    assert!(
        matches!(err, ApiError::Internal(_)),
        "expected Internal, got {err:?}"
    );
    assert!(
        inner.is_dirty(),
        "the unpersisted edit stays dirty for retry"
    );
    assert!(
        !queue
            .drain()
            .iter()
            .any(|m| matches!(m, NativeMessage::ReregisterHotkeys { .. })),
        "live bindings must not change when the save failed"
    );
}

#[test]
fn hotkey_registration_finished_bumps_snapshot_sequence() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let snap = |inner: &Inner| {
        inner
            .state_snapshot(
                RectDto {
                    x: 0,
                    y: 0,
                    w: 1,
                    h: 1,
                },
                &HotkeyFailures::default(),
                false,
            )
            .hotkey_registration_seq
    };
    assert_eq!(snap(&inner), 0);
    handle(
        CommandPayload::HotkeyRegistrationFinished,
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(snap(&inner), 1, "the ack must advance the sequence");
    handle(
        CommandPayload::HotkeyRegistrationFinished,
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(snap(&inner), 2, "each ack advances the sequence once");
}

#[test]
fn hotkeys_suspend_resume_reregister_without_touching_draft() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let before = inner.draft.hotkeys.clone();
    let before_dirty = inner.is_dirty();
    handle(CommandPayload::HotkeysSuspend, &mut inner, &mut ctx).unwrap();
    assert!(
        queue.drain().iter().any(|m| matches!(
            m,
            NativeMessage::ReregisterHotkeys { hotkeys } if hotkeys.is_empty()
        )),
        "suspend must unregister all live bindings"
    );
    handle(CommandPayload::HotkeysResume, &mut inner, &mut ctx).unwrap();
    assert!(
        queue.drain().iter().any(|m| matches!(
            m,
            NativeMessage::ReregisterHotkeys { hotkeys } if *hotkeys == before
        )),
        "resume must re-register the draft bindings"
    );
    assert_eq!(
        inner.draft.hotkeys, before,
        "suspend/resume must not touch bindings"
    );
    assert_eq!(
        inner.is_dirty(),
        before_dirty,
        "suspend/resume must not dirty the draft"
    );
}

#[test]
fn autostart_failure_maps_to_internal_api_error() {
    let err = autostart_api_error("RegSetValueExW failed".into());
    match err {
        ApiError::Internal(message) => assert_eq!(message, "RegSetValueExW failed"),
        other => panic!("expected Internal, got {other:?}"),
    }
}

#[test]
fn hotkeys_set_rejects_invalid_binding_without_state_change() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    let before = inner.draft.hotkeys.clone();
    let before_dirty = inner.is_dirty();
    let mut hotkeys = before.clone();
    hotkeys.insert("clear_layout".into(), "Ctr+Shift+0".into());

    let err = handle(CommandPayload::HotkeysSet { hotkeys }, &mut inner, &mut ctx)
        .expect_err("invalid binding must be rejected");
    match err {
        ApiError::BadRequest(message) => {
            assert!(message.contains("invalid hotkey bindings"), "{message}");
            assert!(message.contains("clear_layout (Ctr+Shift+0)"), "{message}");
        }
        other => panic!("expected BadRequest, got {other:?}"),
    }
    assert_eq!(
        inner.draft.hotkeys, before,
        "no state change on invalid binding"
    );
    assert_eq!(
        inner.is_dirty(),
        before_dirty,
        "no history/dirty change on rejection"
    );
}

#[test]
fn state_get_surfaces_hotkey_failures_from_shared_slot() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let slot: HotkeyFailures = Arc::new(std::sync::Mutex::new(vec![
        "move_left (Ctrl+Alt+Left)".into()
    ]));
    let mut ctx = CommandContext {
        notifier: Arc::new(NativeNotifier::new(
            queue.clone(),
            Arc::new(std::sync::OnceLock::new()),
        )),
        shutdown: shutdown.clone(),
        running_cache: &mut cache,
        hotkey_failures: slot,
    };
    let value = handle(CommandPayload::StateGet, &mut inner, &mut ctx).unwrap();
    let failures = value["hotkey_failures"].as_array().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].as_str().unwrap(), "move_left (Ctrl+Alt+Left)");
}

#[test]
fn set_profile_hotkey_sets_clears_and_reregisters_combined() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let path = inner.save_path.clone().unwrap();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);

    handle(
        CommandPayload::SetProfileHotkey {
            name: "Coding".into(),
            binding: "Ctrl+Alt+F9".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.profiles["Coding"].hotkey, "Ctrl+Alt+F9");
    assert!(
        !inner.is_dirty(),
        "persisted profile hotkey is the baseline"
    );
    let written: crate::core::config::AppConfig =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written.profiles["Coding"].hotkey, "Ctrl+Alt+F9");
    let maps = reregistered_maps(&queue);
    assert!(
        maps.iter().any(|m| m
            .get("profile_switch:Coding")
            .is_some_and(|b| b == "Ctrl+Alt+F9")),
        "combined map must carry the profile switch: {maps:?}"
    );
    assert!(
        maps.iter().all(|m| m.contains_key("clear_layout")),
        "combined map must keep global bindings: {maps:?}"
    );

    // Empty binding clears.
    handle(
        CommandPayload::SetProfileHotkey {
            name: "Coding".into(),
            binding: String::new(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(inner.draft.profiles["Coding"].hotkey, "");
    let maps = reregistered_maps(&queue);
    assert!(
        maps.iter()
            .all(|m| !m.contains_key("profile_switch:Coding")),
        "cleared profile must leave the combined map: {maps:?}"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn set_profile_hotkey_rejects_unknown_profile_and_invalid_binding() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);

    let err = handle(
        CommandPayload::SetProfileHotkey {
            name: "NoSuchProfile".into(),
            binding: "Ctrl+Alt+F9".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap_err();
    assert!(matches!(err, ApiError::NotFound(_)), "got {err:?}");

    let err = handle(
        CommandPayload::SetProfileHotkey {
            name: "Coding".into(),
            binding: "Ctr+Alt+F9".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap_err();
    match err {
        ApiError::BadRequest(message) => {
            assert!(message.contains("invalid profile hotkey"), "{message}");
            assert!(message.contains("profile_switch:Coding"), "{message}");
        }
        other => panic!("expected BadRequest, got {other:?}"),
    }
    assert_eq!(
        inner.draft.profiles["Coding"].hotkey, "",
        "rejected binding must not mutate the draft"
    );
    assert!(
        reregistered_maps(&queue).is_empty(),
        "rejected bindings must not re-register"
    );
}

#[test]
fn hotkeys_resume_reregisters_combined_map_regression() {
    // STRICT F5 regression: after a capture suspend, resume must
    // re-register global + profile-switch bindings, not global only.
    let (mut inner, queue, shutdown, mut cache) = setup();
    inner.draft.profiles.get_mut("Coding").unwrap().hotkey = "Ctrl+Alt+F9".into();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    handle(CommandPayload::HotkeysSuspend, &mut inner, &mut ctx).unwrap();
    assert!(
        reregistered_maps(&queue).iter().any(|m| m.is_empty()),
        "suspend stays the empty map"
    );
    handle(CommandPayload::HotkeysResume, &mut inner, &mut ctx).unwrap();
    let maps = reregistered_maps(&queue);
    let expected = crate::platform::system::combined_bindings(&inner.draft);
    assert!(
        maps.contains(&expected),
        "resume must re-register the combined map: {maps:?} vs {expected:?}"
    );
    assert!(expected.contains_key("profile_switch:Coding"));
}

#[test]
fn hotkeys_set_and_profile_rename_delete_reregister_combined() {
    let _loaded_guard = crate::core::config::LOADED_SETTINGS_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);
    inner.draft.profiles.get_mut("Coding").unwrap().hotkey = "Ctrl+Alt+F9".into();

    // HotkeysSet registers combined (global + profile switch).
    let mut hotkeys = inner.draft.hotkeys.clone();
    hotkeys.insert("clear_layout".into(), "Ctrl+Alt+F8".into());
    handle(CommandPayload::HotkeysSet { hotkeys }, &mut inner, &mut ctx).unwrap();
    let maps = reregistered_maps(&queue);
    assert!(
        maps.iter().any(|m| m
            .get("profile_switch:Coding")
            .is_some_and(|b| b == "Ctrl+Alt+F9")),
        "HotkeysSet must register combined: {maps:?}"
    );

    // Rename moves the switch key to the new name.
    handle(
        CommandPayload::ProfileRename {
            name: "Coding".into(),
            new_name: "Dev".into(),
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    let maps = reregistered_maps(&queue);
    assert!(
        maps.iter()
            .any(|m| m.contains_key("profile_switch:Dev")
                && !m.contains_key("profile_switch:Coding")),
        "rename must re-register under the new name: {maps:?}"
    );

    // Delete removes the switch key.
    handle(
        CommandPayload::ProfileDelete { name: "Dev".into() },
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    let maps = reregistered_maps(&queue);
    assert!(
        maps.iter().any(|m| !m.contains_key("profile_switch:Dev")),
        "delete must drop the switch binding: {maps:?}"
    );
}
