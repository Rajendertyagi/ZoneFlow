use super::*;
use crate::api::dto::{
    AppOptionsDto, ApplyResultDto, AssignDto, MergeDto, RectDto, SettingsDto, SplitDto, ZoneDto,
    ZoneGeometryUpdateDto,
};
use crate::core::config::{default_config, Zone};
use crate::platform::native::{HwndSend, NativeMessage, NativeQueue, SharedEvent};
use crate::platform::system::Action;
use std::collections::BTreeMap;
use std::sync::Arc;

mod auto_snap_tests;
mod profiles_tests;
mod settings_tests;
mod zones_tests;

/// Build a context whose side effects are inert (no real window posts).
fn test_context<'a>(
    queue: &Arc<NativeQueue>,
    shutdown: &ShutdownHandle,
    cache: &'a mut Option<(Instant, Vec<AppEntry>)>,
) -> CommandContext<'a> {
    let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
    CommandContext {
        notifier: Arc::new(notifier),
        shutdown: shutdown.clone(),
        running_cache: cache,
        hotkey_failures: Arc::new(std::sync::Mutex::new(Vec::new())),
    }
}

/// Unique temp config path for a test `Inner`, so commands that persist
/// (`SettingsApply`/`HotkeysSet`) never touch the real config file and
/// parallel tests never share a path. The parent (`temp_dir`) exists; the
/// file itself is created by the save under test.
fn temp_save_path() -> std::path::PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("zoneflow_cmd_{}_{}.json", std::process::id(), n))
}

/// A save path whose parent directory does not exist: every write fails.
fn failing_save_path() -> std::path::PathBuf {
    std::env::temp_dir()
        .join(format!("zoneflow_cmd_missing_{}", std::process::id()))
        .join("ScreenLayout.json")
}

#[allow(clippy::type_complexity)]
fn setup() -> (
    Inner,
    Arc<NativeQueue>,
    ShutdownHandle,
    Option<(Instant, Vec<AppEntry>)>,
) {
    let mut inner = Inner::new(default_config());
    inner.save_path = Some(temp_save_path());
    let queue = Arc::new(NativeQueue::new());
    let event = SharedEvent::new_test();
    let hwnd = Arc::new(std::sync::OnceLock::<HwndSend>::new());
    let shutdown = ShutdownHandle::new(
        queue.clone(),
        event,
        hwnd,
        tokio::sync::watch::Sender::new(false),
    );
    (inner, queue, shutdown, None)
}

/// Every variant is listed exactly once and matched exhaustively below: if a
/// new `CommandPayload` variant is added, the exhaustive match inside this
/// test fails to compile until the new variant is classified here too.
#[test]
fn emits_state_change_classifies_every_variant() {
    use crate::core::config::{AppAnchorConfig, DockSlotConfig};
    use crate::core::contracts::commands::DockReconcileReasons;
    use crate::core::contracts::dto::{DockSlotPatchDto, WindowIdentityDto};
    use std::collections::HashSet;

    let dummy_identity = WindowIdentityDto {
        hwnd: 1,
        pid: 1,
        process_creation_time: 1,
        exe_path_normalized: "app.exe".into(),
        class_name: "Wnd".into(),
    };

    let read_only: Vec<CommandPayload> = vec![
        CommandPayload::StateGet,
        CommandPayload::StatusGet,
        CommandPayload::ProfilesList,
        CommandPayload::ZonesList,
        CommandPayload::AppsList {
            source: "installed".into(),
        },
        CommandPayload::Preview,
        CommandPayload::SettingsGet,
        CommandPayload::HotkeysGet,
        CommandPayload::HotkeysSuspend,
        CommandPayload::HotkeysResume,
        CommandPayload::RestoreUnsnap { hwnd: 1 },
        CommandPayload::UnsnapConsumed { hwnd: 1 },
        CommandPayload::AutoSnapWindow { hwnd: 1 },
        CommandPayload::DockGeometryBatch {
            gen: 1,
            updates: vec![],
        },
        CommandPayload::DockLifecycleBatch {
            gen: 1,
            events: vec![],
        },
        CommandPayload::DockWorkAreaChanged { gen: 1 },
        CommandPayload::DockReconcile {
            gen: 1,
            reasons: DockReconcileReasons::default(),
        },
        CommandPayload::DockListWindows {
            slot_id: None,
            anchor_id: None,
        },
        CommandPayload::MonitorsList { force: false },
        CommandPayload::LogsGet { since: 0 },
    ];
    let mutating: Vec<CommandPayload> = vec![
        CommandPayload::Shutdown,
        CommandPayload::ProfileCreate {
            name: "X".into(),
            discard_dirty: false,
        },
        CommandPayload::ProfileRename {
            name: "X".into(),
            new_name: "Y".into(),
        },
        CommandPayload::ProfileDelete { name: "X".into() },
        CommandPayload::ProfileDuplicate {
            name: "X".into(),
            new_name: "Y".into(),
        },
        CommandPayload::ProfileLoad {
            name: "X".into(),
            discard_dirty: false,
        },
        CommandPayload::ProfileSelect {
            name: "X".into(),
            discard_dirty: false,
        },
        CommandPayload::ProfileApply {
            name: "X".into(),
            discard_dirty: false,
        },
        CommandPayload::ZoneCreate {
            zone: ZoneDto::default(),
        },
        CommandPayload::ZoneUpdate {
            id: 1,
            zone: ZoneDto::default(),
        },
        CommandPayload::ZoneGapSetAll { gap: 8 },
        CommandPayload::ZonesBatchUpdate { updates: vec![] },
        CommandPayload::WizardApply {
            zones: vec![],
            replace: false,
        },
        CommandPayload::ZoneDelete { id: 1 },
        CommandPayload::ZoneClear,
        CommandPayload::ZoneSplit {
            id: 1,
            spec: SplitDto {
                axis: "x".into(),
                ratio: 0.5,
            },
        },
        CommandPayload::ZoneMerge {
            spec: MergeDto {
                source_id: 1,
                target_id: 2,
            },
        },
        CommandPayload::ZoneAssign {
            id: 1,
            spec: AssignDto {
                label: "L".into(),
                exe: "e.exe".into(),
                path: String::new(),
                launcher_path: String::new(),
                launcher_show_console: true,
            },
        },
        CommandPayload::ZoneUnassign { id: 1 },
        CommandPayload::Undo,
        CommandPayload::Redo,
        CommandPayload::Save,
        CommandPayload::Apply {
            discard_dirty: false,
        },
        CommandPayload::LaunchArrange {
            discard_dirty: false,
        },
        CommandPayload::Revert,
        CommandPayload::Disable,
        CommandPayload::Enable,
        CommandPayload::SettingsSet {
            settings: SettingsDto::default(),
        },
        CommandPayload::AppOptionsSet {
            options: AppOptionsDto::default(),
        },
        CommandPayload::SettingsApply {
            settings: SettingsDto::default(),
            options: AppOptionsDto::default(),
        },
        CommandPayload::HotkeysSet {
            hotkeys: BTreeMap::new(),
        },
        CommandPayload::CustomAppAdd {
            name: "App".into(),
            path: r"C:\Apps\App.exe".into(),
        },
        CommandPayload::CustomAppRemove {
            path: r"C:\Apps\App.exe".into(),
        },
        CommandPayload::Action(crate::platform::system::Action::Retile),
        CommandPayload::MoveWindow {
            hwnd: 1,
            zone_id: 1,
            from_assist: false,
        },
        CommandPayload::MoveWindowUnion {
            hwnd: 1,
            rect: RectDto {
                x: 0,
                y: 0,
                w: 100,
                h: 100,
            },
        },
        CommandPayload::SetProfileHotkey {
            name: "X".into(),
            binding: "Ctrl+Alt+F9".into(),
        },
        CommandPayload::HotkeyRegistrationFinished,
        CommandPayload::DockSettingsSet {
            enabled: true,
            auto_retile_on_dock_change: true,
            restore_on_exit: true,
            drag_undock_threshold_px: 24,
        },
        CommandPayload::DockSlotCreate {
            slot: Box::new(DockSlotConfig::default()),
        },
        CommandPayload::DockSlotPatch {
            id: "s1".into(),
            expected_draft_rev: None,
            patch: Box::new(DockSlotPatchDto::default()),
        },
        CommandPayload::DockSlotDelete { id: "s1".into() },
        CommandPayload::DockSlotReorder {
            ordered_ids: vec![],
            expected_draft_rev: None,
        },
        CommandPayload::SetDockSlotHotkey {
            slot_id: "s1".into(),
            binding: "Ctrl+Alt+D".into(),
        },
        CommandPayload::DockApply,
        CommandPayload::DockToggleAll,
        CommandPayload::DockToggleSlot {
            slot_id: "s1".into(),
        },
        CommandPayload::DockRetrySlot {
            slot_id: "s1".into(),
        },
        CommandPayload::DockReleaseSlot {
            slot_id: "s1".into(),
        },
        CommandPayload::DockAttachWindow {
            slot_id: "s1".into(),
            identity: dummy_identity.clone(),
        },
        CommandPayload::DockAttachAnchor {
            anchor_id: "a1".into(),
            identity: dummy_identity.clone(),
        },
        CommandPayload::DockAnchorCreate {
            anchor: Box::new(AppAnchorConfig::default()),
        },
        CommandPayload::DockAnchorUpdate {
            anchor: Box::new(AppAnchorConfig::default()),
            expected_draft_rev: None,
        },
        CommandPayload::DockAnchorDelete {
            anchor_id: "a1".into(),
            reassign_to_anchor_id: None,
            expected_draft_rev: None,
        },
        CommandPayload::DockCaptureCurrentPosition {
            slot_id: "s1".into(),
            expected_draft_rev: None,
            identity: dummy_identity,
        },
    ];

    // Exhaustive variant tagger: forces a compile error if any CommandPayload variant is added.
    let variant_tag = |p: &CommandPayload| -> &'static str {
        match p {
            CommandPayload::StateGet => "StateGet",
            CommandPayload::StatusGet => "StatusGet",
            CommandPayload::ProfilesList => "ProfilesList",
            CommandPayload::ZonesList => "ZonesList",
            CommandPayload::AppsList { .. } => "AppsList",
            CommandPayload::Preview => "Preview",
            CommandPayload::SettingsGet => "SettingsGet",
            CommandPayload::HotkeysGet => "HotkeysGet",
            CommandPayload::HotkeysSuspend => "HotkeysSuspend",
            CommandPayload::HotkeysResume => "HotkeysResume",
            CommandPayload::RestoreUnsnap { .. } => "RestoreUnsnap",
            CommandPayload::UnsnapConsumed { .. } => "UnsnapConsumed",
            CommandPayload::AutoSnapWindow { .. } => "AutoSnapWindow",
            CommandPayload::DockGeometryBatch { .. } => "DockGeometryBatch",
            CommandPayload::DockLifecycleBatch { .. } => "DockLifecycleBatch",
            CommandPayload::DockWorkAreaChanged { .. } => "DockWorkAreaChanged",
            CommandPayload::DockReconcile { .. } => "DockReconcile",
            CommandPayload::DockListWindows { .. } => "DockListWindows",
            CommandPayload::MonitorsList { .. } => "MonitorsList",
            CommandPayload::LogsGet { .. } => "LogsGet",
            CommandPayload::Shutdown => "Shutdown",
            CommandPayload::ProfileCreate { .. } => "ProfileCreate",
            CommandPayload::ProfileRename { .. } => "ProfileRename",
            CommandPayload::ProfileDelete { .. } => "ProfileDelete",
            CommandPayload::ProfileDuplicate { .. } => "ProfileDuplicate",
            CommandPayload::ProfileLoad { .. } => "ProfileLoad",
            CommandPayload::ProfileSelect { .. } => "ProfileSelect",
            CommandPayload::ProfileApply { .. } => "ProfileApply",
            CommandPayload::ZoneCreate { .. } => "ZoneCreate",
            CommandPayload::ZoneUpdate { .. } => "ZoneUpdate",
            CommandPayload::ZoneGapSetAll { .. } => "ZoneGapSetAll",
            CommandPayload::ZonesBatchUpdate { .. } => "ZonesBatchUpdate",
            CommandPayload::WizardApply { .. } => "WizardApply",
            CommandPayload::ZoneDelete { .. } => "ZoneDelete",
            CommandPayload::ZoneClear => "ZoneClear",
            CommandPayload::ZoneSplit { .. } => "ZoneSplit",
            CommandPayload::ZoneMerge { .. } => "ZoneMerge",
            CommandPayload::ZoneAssign { .. } => "ZoneAssign",
            CommandPayload::ZoneUnassign { .. } => "ZoneUnassign",
            CommandPayload::Undo => "Undo",
            CommandPayload::Redo => "Redo",
            CommandPayload::Save => "Save",
            CommandPayload::Apply { .. } => "Apply",
            CommandPayload::LaunchArrange { .. } => "LaunchArrange",
            CommandPayload::Revert => "Revert",
            CommandPayload::Disable => "Disable",
            CommandPayload::Enable => "Enable",
            CommandPayload::SettingsSet { .. } => "SettingsSet",
            CommandPayload::AppOptionsSet { .. } => "AppOptionsSet",
            CommandPayload::SettingsApply { .. } => "SettingsApply",
            CommandPayload::HotkeysSet { .. } => "HotkeysSet",
            CommandPayload::CustomAppAdd { .. } => "CustomAppAdd",
            CommandPayload::CustomAppRemove { .. } => "CustomAppRemove",
            CommandPayload::Action(_) => "Action",
            CommandPayload::MoveWindow { .. } => "MoveWindow",
            CommandPayload::MoveWindowUnion { .. } => "MoveWindowUnion",
            CommandPayload::SetProfileHotkey { .. } => "SetProfileHotkey",
            CommandPayload::HotkeyRegistrationFinished => "HotkeyRegistrationFinished",
            CommandPayload::DockSettingsSet { .. } => "DockSettingsSet",
            CommandPayload::DockSlotCreate { .. } => "DockSlotCreate",
            CommandPayload::DockSlotPatch { .. } => "DockSlotPatch",
            CommandPayload::DockSlotDelete { .. } => "DockSlotDelete",
            CommandPayload::DockSlotReorder { .. } => "DockSlotReorder",
            CommandPayload::SetDockSlotHotkey { .. } => "SetDockSlotHotkey",
            CommandPayload::DockApply => "DockApply",
            CommandPayload::DockToggleAll => "DockToggleAll",
            CommandPayload::DockToggleSlot { .. } => "DockToggleSlot",
            CommandPayload::DockRetrySlot { .. } => "DockRetrySlot",
            CommandPayload::DockReleaseSlot { .. } => "DockReleaseSlot",
            CommandPayload::DockAttachWindow { .. } => "DockAttachWindow",
            CommandPayload::DockAttachAnchor { .. } => "DockAttachAnchor",
            CommandPayload::DockAnchorCreate { .. } => "DockAnchorCreate",
            CommandPayload::DockAnchorUpdate { .. } => "DockAnchorUpdate",
            CommandPayload::DockAnchorDelete { .. } => "DockAnchorDelete",
            CommandPayload::DockCaptureCurrentPosition { .. } => "DockCaptureCurrentPosition",
        }
    };

    let mut seen = HashSet::new();
    for payload in &read_only {
        assert!(
            seen.insert(variant_tag(payload)),
            "duplicate variant in read_only: {payload:?}"
        );
        assert!(
            !payload.emits_state_change(),
            "read-only command must not emit state-changed: {payload:?}"
        );
    }
    for payload in &mutating {
        assert!(
            seen.insert(variant_tag(payload)),
            "duplicate variant in mutating: {payload:?}"
        );
        assert!(
            payload.emits_state_change(),
            "mutation must emit state-changed: {payload:?}"
        );
    }
    // 20 read-only + 55 mutations = all 75 variants listed here.
    assert_eq!(read_only.len(), 20);
    assert_eq!(mutating.len(), 55);
    assert_eq!(seen.len(), 75);
}

/// The native completion ack must be classified as emitting so the worker
/// broadcasts the post-registration `state-changed` (U-03).
#[test]
fn hotkey_registration_finished_emits_state_change() {
    assert!(CommandPayload::HotkeyRegistrationFinished.emits_state_change());
}

/// Seed the active profile with two adjacent zones (a vertical divider).
/// The seeded state becomes the undo baseline for the batch tests.
fn seed_two_zones(inner: &mut Inner) {
    let zones = &mut inner.draft.active_mut().zones;
    zones.push(Zone::new(1, "A", "a.exe", 0.0, 0.0, 50.0, 100.0));
    zones.push(Zone::new(2, "B", "b.exe", 50.0, 0.0, 50.0, 100.0));
    inner.push_history();
}

/// Every runtime profile name must either be empty (Applied after a delete)
/// or name a profile that actually exists in the restored draft. This is the
/// invariant that broke when Snapshot captured only the draft config.
fn assert_profile_dimensions_coherent(inner: &Inner) {
    assert!(
        inner
            .draft
            .profiles
            .contains_key(&inner.draft.active_profile),
        "active_profile '{}' must exist in draft",
        inner.draft.active_profile
    );
    if !inner.selected_profile.is_empty() {
        assert!(
            inner.draft.profiles.contains_key(&inner.selected_profile),
            "selected_profile '{}' must exist in draft",
            inner.selected_profile
        );
    }
    if !inner.applied_profile.is_empty() {
        assert!(
            inner.draft.profiles.contains_key(&inner.applied_profile),
            "applied_profile '{}' must exist in draft",
            inner.applied_profile
        );
    }
}

/// Seed one zone in the active profile and keep the draft clean so the
/// D2 guard lets Apply / LaunchArrange through.
fn seed_zone(inner: &mut Inner, exe: &str, path: &str, attach: bool) {
    let mut zone = Zone::new(1, "Zone 1", exe, 0.0, 0.0, 100.0, 100.0);
    zone.path = path.to_string();
    if attach {
        zone.launch_mode = crate::core::config::LaunchMode::Attach;
    }
    inner.draft.active_mut().zones.push(zone);
    inner.last_saved_json = serde_json::to_string(&inner.draft).unwrap();
}

fn apply_result(value: Value) -> ApplyResultDto {
    serde_json::from_value(value).expect("apply result must deserialize")
}

/// Task 4.3-C (#44b/c/d): user-initiated failures whose replies are
/// dropped native-side (tray apply, hotkey LaunchApp) must land in
/// the snapshot log channel the Console tab renders, not only in
/// `tracing` output nobody sees.
#[test]
fn dropped_reply_failures_are_recorded_in_snapshot_logs() {
    let (mut inner, queue, shutdown, mut cache) = setup();
    let mut ctx = test_context(&queue, &shutdown, &mut cache);

    // Tray-style ProfileApply of a missing profile: Err + error log.
    let err = handle(
        CommandPayload::ProfileApply {
            name: "NoSuchProfile".into(),
            discard_dirty: false,
        },
        &mut inner,
        &mut ctx,
    )
    .unwrap_err();
    assert!(matches!(err, ApiError::NotFound(_)));
    let messages: Vec<String> = inner
        .logs_since(0)
        .iter()
        .map(|l| l.message.clone())
        .collect();
    assert!(
        messages
            .iter()
            .any(|m| m.contains("apply profile NoSuchProfile failed")),
        "missing-profile apply must be logged: {messages:?}"
    );

    // Hotkey LaunchApp of a zone whose exe does not exist: the action
    // still answers ok() (reply dropped native-side), but the failure
    // is recorded as an error log line.
    seed_zone(&mut inner, "zoneflow-no-such-app-xyz.exe", "", false);
    handle(
        CommandPayload::Action(Action::LaunchApp(0)),
        &mut inner,
        &mut ctx,
    )
    .unwrap();
    let messages: Vec<String> = inner
        .logs_since(0)
        .iter()
        .map(|l| l.message.clone())
        .collect();
    assert!(
        messages.iter().any(|m| m.contains("hotkey launch failed")),
        "launch failure must be logged: {messages:?}"
    );

    // Task 5.9 (#54): out-of-range LaunchApp (profile_N beyond the
    // zone count) is a safe no-op, not a panic.
    handle(
        CommandPayload::Action(Action::LaunchApp(999)),
        &mut inner,
        &mut ctx,
    )
    .unwrap();
}

fn reregistered_maps(queue: &Arc<NativeQueue>) -> Vec<BTreeMap<String, String>> {
    queue
        .drain()
        .iter()
        .filter_map(|m| match m {
            NativeMessage::ReregisterHotkeys { hotkeys } => Some(hotkeys.clone()),
            _ => None,
        })
        .collect()
}

fn test_exe_path() -> String {
    std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn test_exe_key() -> String {
    crate::api::last_zones::app_key_for_path(&test_exe_path())
}

fn reset_last_zones(inner: &mut Inner) {
    inner.last_zones = crate::api::last_zones::LastZoneMemory::default();
}

/// Unique temp directory for a last-zones integration test, so the
/// sidecar (`last_zones.json` next to the seam config) is isolated
/// per test instead of sharing `temp_dir()/last_zones.json` with
/// parallel tests. The caller removes it when done.
fn unique_last_zones_dir(stem: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("zoneflow_lz_{}_{}", stem, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn create_worker_test_window(x: i32, y: i32, w: i32, h: i32) -> windows::Win32::Foundation::HWND {
    crate::platform::win32::tests::create_silent_test_window(x, y, w, h)
}

fn destroy_worker_test_window(hwnd: windows::Win32::Foundation::HWND) {
    crate::platform::win32::tests::destroy_silent_test_window(hwnd);
}

fn pump_worker_test_messages() {
    crate::platform::win32::pump_messages();
}
