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

/// Every variant is listed exactly once so this test is exhaustive: if a
/// new `CommandPayload` variant is added, the exhaustive match in
/// `emits_state_change` fails to compile until it is classified here too.
#[test]
fn emits_state_change_classifies_every_variant() {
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
        CommandPayload::RestoreUnsnap { hwnd: 1 },
        CommandPayload::UnsnapConsumed { hwnd: 1 },
        CommandPayload::AutoSnapWindow { hwnd: 1 },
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
        CommandPayload::ZonesBatchUpdate { updates: vec![] },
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
    ];

    for payload in &read_only {
        assert!(
            !payload.emits_state_change(),
            "read-only command must not emit state-changed: {payload:?}"
        );
    }
    for payload in &mutating {
        assert!(
            payload.emits_state_change(),
            "mutation must emit state-changed: {payload:?}"
        );
    }
    // 12 read-only + 34 mutations = all 46 variants listed here. Guards
    // against a new variant being added to the match but forgotten in
    // this test.
    assert_eq!(read_only.len() + mutating.len(), 46);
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

unsafe extern "system" fn worker_test_wndproc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wp: windows::Win32::Foundation::WPARAM,
    lp: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    // SAFETY: all arguments are the ones Windows passed to this callback.
    unsafe { windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wp, lp) }
}

fn create_worker_test_window(x: i32, y: i32, w: i32, h: i32) -> windows::Win32::Foundation::HWND {
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, RegisterClassW, ShowWindow, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE,
        WNDCLASSW, WS_OVERLAPPEDWINDOW,
    };
    static CLASS_ONCE: std::sync::Once = std::sync::Once::new();
    CLASS_ONCE.call_once(|| unsafe {
        let hinstance =
            windows::Win32::System::LibraryLoader::GetModuleHandleW(None).expect("module handle");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(worker_test_wndproc),
            hInstance: hinstance.into(),
            lpszClassName: windows::core::w!("ZoneFlow.WorkerTestWindow.7f3a9b7c"),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
    });
    // SAFETY: class registered above; all args by value; handle checked.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            windows::core::w!("ZoneFlow.WorkerTestWindow.7f3a9b7c"),
            windows::core::w!("ZoneFlow Worker Test Window"),
            WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0),
            x,
            y,
            w,
            h,
            None,
            None,
            None,
            None,
        )
    }
    .expect("worker test window creation failed");
    // SAFETY: `hwnd` is the window just created on this thread.
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
    }
    pump_worker_test_messages();
    hwnd
}

fn destroy_worker_test_window(hwnd: windows::Win32::Foundation::HWND) {
    // SAFETY: `hwnd` was created by this test on this thread.
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
    }
    pump_worker_test_messages();
}

fn pump_worker_test_messages() {
    crate::platform::win32::pump_messages();
}
