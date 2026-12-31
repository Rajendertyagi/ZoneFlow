//! Live Windows 11 End-to-End verification suite for ZoneFlow Dock (WP-7 §11.1, §11.3).
//!
//! Run explicitly on an interactive Windows 11 desktop session:
//!   `cargo test --release --test dock_e2e_win32 -- --ignored --test-threads=1 --nocapture`
//!
//! All tests are `#[ignore]` so standard headless `cargo test` and GitHub CI stay fast
//! and deterministic. Zero external apps are required: each test spawns self-contained
//! cross-process Win32 fixture windows by re-executing this test binary with
//! `ZONEFLOW_FIXTURE_CHILD=1`, assigned to a `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object
//! for guaranteed cleanup even on panic or `Ctrl+C`.

#![cfg(windows)]

use screenlayout::api::dto::StateSnapshot;
use screenlayout::api::state::Inner;
use screenlayout::api::worker::spawn_worker_with_config_path;
use screenlayout::core::config::{
    default_config, DockConfig, DockSizeUnit, DockSlotConfig, DockTargetSpec, LaunchMode,
};
use screenlayout::core::contracts::commands::{ApiError, Command, CommandPayload};
use screenlayout::core::contracts::dto::{DockSlotStatusDto, DockWindowCandidateDto};
use screenlayout::core::contracts::ui::UiEvent;
use screenlayout::core::dock::DockSide;
use screenlayout::core::engine_core::Rect;
use screenlayout::platform::native::{
    HwndSend, NativeLoop, NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle,
};
use screenlayout::platform::system::HotkeyFailures;
use screenlayout::platform::win32::work_area;
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, oneshot};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, HWND, LPARAM, LRESULT, RECT, STILL_ACTIVE, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentProcessId, GetExitCodeProcess, GetProcessTimes,
    OpenEventW, OpenProcess, SetEvent, WaitForSingleObject, EVENT_ALL_ACCESS, INFINITE,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetWindowRect, IsWindow, PeekMessageW,
    PostMessageW, PostQuitMessage, RegisterClassW, ShowWindow, TranslateMessage, MINMAXINFO, MSG,
    PM_REMOVE, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY, WM_GETMINMAXINFO, WM_QUIT,
    WNDCLASSW, WS_OVERLAPPEDWINDOW,
};

fn window_frame_rect(hwnd: isize) -> Option<Rect> {
    unsafe {
        let h = HWND(hwnd as *mut _);
        let mut r = RECT::default();
        if DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut r as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
        {
            return Some(Rect {
                x: r.left,
                y: r.top,
                w: r.right - r.left,
                h: r.bottom - r.top,
            });
        }
        if GetWindowRect(h, &mut r).is_ok() {
            return Some(Rect {
                x: r.left,
                y: r.top,
                w: r.right - r.left,
                h: r.bottom - r.top,
            });
        }
        None
    }
}

static FIXTURE_MIN_W: AtomicI32 = AtomicI32::new(0);
static FIXTURE_MIN_H: AtomicI32 = AtomicI32::new(0);
static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

fn to_wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn filetime_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

unsafe extern "system" fn fixture_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_GETMINMAXINFO => {
            let min_w = FIXTURE_MIN_W.load(Ordering::Relaxed);
            let min_h = FIXTURE_MIN_H.load(Ordering::Relaxed);
            if min_w > 0 || min_h > 0 {
                let info = &mut *(lparam.0 as *mut MINMAXINFO);
                if min_w > 0 {
                    info.ptMinTrackSize.x = min_w;
                }
                if min_h > 0 {
                    info.ptMinTrackSize.y = min_h;
                }
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Self-contained child fixture entry point (§11.3 #1).
/// Guarded on `ZONEFLOW_FIXTURE_CHILD` as its first statement so running the full
/// `--ignored` suite returns immediately without blocking.
#[test]
#[ignore]
fn fixture_child_entry() {
    if std::env::var_os("ZONEFLOW_FIXTURE_CHILD").is_none() {
        return;
    }

    let title = std::env::var("ZONEFLOW_FIXTURE_TITLE")
        .unwrap_or_else(|_| "ZoneFlow E2E Fixture".to_string());
    let class_name = std::env::var("ZONEFLOW_FIXTURE_CLASS")
        .unwrap_or_else(|_| "ZoneFlowE2EFixtureClass".to_string());
    let min_w: i32 = std::env::var("ZONEFLOW_FIXTURE_MIN_W")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let min_h: i32 = std::env::var("ZONEFLOW_FIXTURE_MIN_H")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    FIXTURE_MIN_W.store(min_w, Ordering::Relaxed);
    FIXTURE_MIN_H.store(min_h, Ordering::Relaxed);

    let freeze_event_name = std::env::var("ZONEFLOW_FIXTURE_FREEZE_EVENT").ok();

    unsafe {
        let hinst = GetModuleHandleW(PCWSTR::null()).expect("GetModuleHandleW");
        let class_w = to_wide(&class_name);
        let title_w = to_wide(&title);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(fixture_wndproc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(class_w.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let init_w = 640.max(min_w);
        let init_h = 480.max(min_h);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            240,
            140,
            init_w,
            init_h,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .expect("CreateWindowExW fixture");

        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

        let pid = GetCurrentProcessId();
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let _ = GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        );
        let creation_u64 = filetime_u64(creation);

        println!(
            "FIXTURE_READY hwnd={} pid={} creation={}",
            hwnd.0 as isize, pid, creation_u64
        );
        let _ = std::io::stdout().flush();

        let freeze_handle: Option<HANDLE> = freeze_event_name.and_then(|name| {
            let w = to_wide(&name);
            OpenEventW(EVENT_ALL_ACCESS, false, PCWSTR(w.as_ptr())).ok()
        });

        let mut msg = MSG::default();
        loop {
            if let Some(ev) = freeze_handle {
                if WaitForSingleObject(ev, 0) == WAIT_OBJECT_0 {
                    // Deterministic frozen-pump mode: stop pumping Win32 messages until terminated.
                    let blocker = CreateEventW(None, true, false, PCWSTR::null()).unwrap();
                    let _ = WaitForSingleObject(blocker, INFINITE);
                }
            }
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    if let Some(ev) = freeze_handle {
                        let _ = CloseHandle(ev);
                    }
                    return;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(8));
        }
    }
}

struct SpawnedFixture {
    hwnd: isize,
    pid: u32,
    #[allow(dead_code)]
    creation_time: u64,
    initial_rect: Rect,
    freeze_event: Option<HANDLE>,
    child: Child,
}

impl SpawnedFixture {
    fn freeze_pump(&self) {
        if let Some(ev) = self.freeze_event {
            unsafe {
                let _ = SetEvent(ev);
            }
        }
    }
}

struct FixtureGuard {
    job: HANDLE,
    fixtures: Vec<SpawnedFixture>,
}

impl FixtureGuard {
    fn new() -> Self {
        unsafe {
            let job = CreateJobObjectW(None, PCWSTR::null()).expect("CreateJobObjectW");
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .expect("SetInformationJobObject");
            Self {
                job,
                fixtures: Vec::new(),
            }
        }
    }

    fn spawn(
        &mut self,
        title: &str,
        class_name: &str,
        min_w: Option<i32>,
        min_h: Option<i32>,
        with_freeze_event: bool,
    ) -> usize {
        let exe = std::env::current_exe().expect("current_exe");
        let (freeze_name, freeze_handle) = if with_freeze_event {
            let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let name = format!("Local\\ZoneFlowE2EFreeze-{}-{seq}", std::process::id());
            let w = to_wide(&name);
            let h = unsafe {
                CreateEventW(None, true, false, PCWSTR(w.as_ptr())).expect("CreateEventW")
            };
            (Some(name), Some(h))
        } else {
            (None, None)
        };

        let mut cmd = ProcessCommand::new(&exe);
        cmd.args(["--exact", "fixture_child_entry", "--ignored", "--nocapture"])
            .env("ZONEFLOW_FIXTURE_CHILD", "1")
            .env("ZONEFLOW_FIXTURE_TITLE", title)
            .env("ZONEFLOW_FIXTURE_CLASS", class_name)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(w) = min_w {
            cmd.env("ZONEFLOW_FIXTURE_MIN_W", w.to_string());
        }
        if let Some(h) = min_h {
            cmd.env("ZONEFLOW_FIXTURE_MIN_H", h.to_string());
        }
        if let Some(ref name) = freeze_name {
            cmd.env("ZONEFLOW_FIXTURE_FREEZE_EVENT", name);
        }

        let mut child = cmd.spawn().expect("spawn fixture child");
        unsafe {
            let proc_handle = HANDLE(child.as_raw_handle());
            AssignProcessToJobObject(self.job, proc_handle).expect("AssignProcessToJobObject");
        }

        let stdout = child.stdout.take().expect("child stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        let (hwnd, pid, creation_time) = loop {
            line.clear();
            let n = reader.read_line(&mut line).expect("read fixture handshake");
            assert!(
                n > 0 && Instant::now() < deadline,
                "fixture child exited or timed out before FIXTURE_READY"
            );
            if let Some(rest) = line.trim().strip_prefix("FIXTURE_READY ") {
                let mut hwnd = 0isize;
                let mut pid = 0u32;
                let mut creation = 0u64;
                for part in rest.split_whitespace() {
                    if let Some(v) = part.strip_prefix("hwnd=") {
                        hwnd = v.parse().expect("hwnd");
                    } else if let Some(v) = part.strip_prefix("pid=") {
                        pid = v.parse().expect("pid");
                    } else if let Some(v) = part.strip_prefix("creation=") {
                        creation = v.parse().expect("creation");
                    }
                }
                assert!(hwnd != 0 && pid != 0, "invalid FIXTURE_READY line: {line}");
                break (hwnd, pid, creation);
            }
        };

        // Give DWM a brief settle tick so visible_frame_rect reflects the live frame.
        std::thread::sleep(Duration::from_millis(80));
        let initial_rect = window_frame_rect(hwnd).expect("initial visible_frame_rect");

        let idx = self.fixtures.len();
        self.fixtures.push(SpawnedFixture {
            hwnd,
            pid,
            creation_time,
            initial_rect,
            freeze_event: freeze_handle,
            child,
        });
        idx
    }

    fn pids(&self) -> Vec<u32> {
        self.fixtures.iter().map(|f| f.pid).collect()
    }
}

impl Drop for FixtureGuard {
    fn drop(&mut self) {
        for f in &self.fixtures {
            unsafe {
                if IsWindow(Some(HWND(f.hwnd as *mut _))).as_bool() {
                    let _ =
                        PostMessageW(Some(HWND(f.hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
        let deadline = Instant::now() + Duration::from_millis(250);
        while Instant::now() < deadline {
            let mut all_dead = true;
            for f in &mut self.fixtures {
                if matches!(f.child.try_wait(), Ok(None)) {
                    all_dead = false;
                }
            }
            if all_dead {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        unsafe {
            let _ = TerminateJobObject(self.job, 0);
            let _ = CloseHandle(self.job);
        }
        for f in &mut self.fixtures {
            let _ = f.child.wait();
            if let Some(ev) = f.freeze_event {
                unsafe {
                    let _ = CloseHandle(ev);
                }
            }
        }
    }
}

fn process_alive(pid: u32) -> bool {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code).is_ok();
        let _ = CloseHandle(h);
        ok && code == STILL_ACTIVE.0 as u32
    }
}

struct TempConfigDir {
    dir: PathBuf,
}

impl TempConfigDir {
    fn new(tag: &str) -> Self {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("zoneflow-e2e-{}-{}-{seq}", std::process::id(), tag));
        std::fs::create_dir_all(&dir).expect("create temp e2e dir");
        Self { dir }
    }

    fn config_path(&self) -> PathBuf {
        self.dir.join("config.json")
    }
}

impl Drop for TempConfigDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct E2EWorker {
    cmd_tx: Option<mpsc::Sender<Command>>,
    shutdown: ShutdownHandle,
    join: Option<std::thread::JoinHandle<Inner>>,
    finish_tx: Option<mpsc::Sender<()>>,
    native_join: Option<std::thread::JoinHandle<()>>,
    _to_ui_rx: Option<tokio::sync::mpsc::UnboundedReceiver<UiEvent>>,
}

impl E2EWorker {
    fn spawn(cfg: screenlayout::core::config::AppConfig, config_path: PathBuf) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (sse_tx, _sse_rx) = broadcast::channel(64);
        let (to_ui_tx, mut to_ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
        let (finish_tx, finish_rx) = mpsc::channel::<()>();
        let queue = Arc::new(NativeQueue::new());
        let hwnd_slot = Arc::new(OnceLock::<HwndSend>::new());
        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .expect("CreateEventW shutdown");
        let show_event =
            unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.expect("CreateEventW show");
        let notifier = NativeNotifier::new(queue.clone(), hwnd_slot.clone());
        let shutdown = ShutdownHandle::new(
            queue.clone(),
            SharedEvent(event),
            hwnd_slot.clone(),
            tokio::sync::watch::Sender::new(false),
        );
        let hotkey_failures = HotkeyFailures::default();

        let native_cfg = cfg.clone();
        let native_queue = queue.clone();
        let native_shutdown = shutdown.clone();
        let native_hotkey_failures = hotkey_failures.clone();
        let native_hwnd_slot = hwnd_slot.clone();
        let native_cmd_tx = cmd_tx.clone();
        let native_to_ui_tx = to_ui_tx.clone();
        let native_event = SharedEvent(event);
        let native_show_event = SharedEvent(show_event);
        let native_join = std::thread::Builder::new()
            .name("zoneflow-native".into())
            .spawn(move || {
                let mut native = NativeLoop::new(
                    &native_cfg,
                    native_queue.clone(),
                    native_event.handle(),
                    native_show_event.handle(),
                    native_hotkey_failures,
                )
                .expect("NativeLoop::new");
                native.publish_hwnd(&native_hwnd_slot);
                let _ = native_to_ui_tx.send(UiEvent::NativeReady);
                native.run(native_cmd_tx, &native_shutdown, &native_to_ui_tx);
                let _ = finish_rx.recv();
                native.finish(&native_queue);
            })
            .expect("spawn zoneflow-native");

        let ready_deadline = Instant::now() + Duration::from_secs(5);
        let mut native_ready = false;
        while Instant::now() < ready_deadline {
            match to_ui_rx.try_recv() {
                Ok(UiEvent::NativeReady) => {
                    native_ready = true;
                    break;
                }
                Ok(_) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        assert!(native_ready, "zoneflow-native did not signal NativeReady");

        let join = spawn_worker_with_config_path(
            cmd_rx,
            cfg,
            config_path,
            sse_tx,
            notifier,
            shutdown.clone(),
            hotkey_failures,
        )
        .expect("spawn_worker_with_config_path");
        Self {
            cmd_tx: Some(cmd_tx),
            shutdown,
            join: Some(join),
            finish_tx: Some(finish_tx),
            native_join: Some(native_join),
            _to_ui_rx: Some(to_ui_rx),
        }
    }

    fn send(&self, payload: CommandPayload) -> Result<Value, ApiError> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .as_ref()
            .expect("worker already shut down")
            .send(Command { payload, reply })
            .expect("send command to worker");
        rx.blocking_recv().expect("worker reply dropped")
    }

    fn state(&self) -> StateSnapshot {
        let v = self.send(CommandPayload::StateGet).expect("StateGet");
        serde_json::from_value(v).expect("parse StateSnapshot")
    }

    fn wait_for_state<F>(&self, timeout: Duration, mut pred: F) -> StateSnapshot
    where
        F: FnMut(&StateSnapshot) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            let snap = self.state();
            if pred(&snap) {
                return snap;
            }
            if Instant::now() >= deadline {
                return snap;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    fn shutdown_and_join(mut self) -> (Duration, Inner) {
        let t0 = Instant::now();
        self.shutdown.trigger();
        self.cmd_tx.take();
        let inner = self
            .join
            .take()
            .expect("worker already joined")
            .join()
            .expect("worker thread panicked");
        if let Some(tx) = self.finish_tx.take() {
            let _ = tx.send(());
        }
        if let Some(nh) = self.native_join.take() {
            nh.join().expect("zoneflow-native thread panicked");
        }
        (t0.elapsed(), inner)
    }
}

impl Drop for E2EWorker {
    fn drop(&mut self) {
        self.shutdown.trigger();
        self.cmd_tx.take();
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
        if let Some(tx) = self.finish_tx.take() {
            let _ = tx.send(());
        }
        if let Some(nh) = self.native_join.take() {
            let _ = nh.join();
        }
    }
}

fn preflight_check(test_name: &str) -> Rect {
    let wa = work_area();
    println!(
        "[E2E Pre-flight] {test_name} | work_area=({}, {}) {}x{} | pid={}",
        wa.x,
        wa.y,
        wa.w,
        wa.h,
        std::process::id()
    );
    assert!(
        wa.w >= 1024 && wa.h >= 768,
        "Interactive Windows 11 desktop with work area >= 1024x768 required; got {}x{}",
        wa.w,
        wa.h
    );
    wa
}

fn rects_close(a: Rect, b: Rect, tol: i32) -> bool {
    (a.x - b.x).abs() <= tol
        && (a.y - b.y).abs() <= tol
        && (a.w - b.w).abs() <= tol
        && (a.h - b.h).abs() <= tol
}

fn make_fixture_slot(
    id: &str,
    name: &str,
    side: DockSide,
    size_px: f32,
    exe_path: &str,
    title_contains: &str,
    class_name: &str,
) -> DockSlotConfig {
    DockSlotConfig {
        id: id.to_string(),
        name: name.to_string(),
        enabled: true,
        side,
        size_value: size_px,
        size_unit: DockSizeUnit::Px,
        min_size_px: 200,
        max_size_px: 800,
        gap_px: 0,
        reserve_space: true,
        always_on_top: false,
        allow_min_size_expand: true,
        drag_to_undock: true,
        learn_size_on_drag: true,
        remember_floating_rect: false,
        saved_floating_rect: None,
        auto_reattach: true,
        auto_attach_on_startup: false,
        auto_launch_on_startup: false,
        target: DockTargetSpec {
            exe_path: exe_path.to_string(),
            title_contains: Some(title_contains.to_string()),
            class_name: Some(class_name.to_string()),
            launch_mode: LaunchMode::Attach,
            ..DockTargetSpec::default()
        },
        ..DockSlotConfig::default()
    }
}

#[test]
#[ignore]
fn e2e_multi_dock_attach_reserve_and_clean_shutdown_restore() {
    let raw_wa = preflight_check("e2e_multi_dock_attach_reserve_and_clean_shutdown_restore");
    let temp = TempConfigDir::new("multi");
    let exe_str = std::env::current_exe()
        .expect("current_exe")
        .to_string_lossy()
        .into_owned();

    let mut guard = FixtureGuard::new();
    let f1 = guard.spawn("ZF-E2E-Left-Dock", "ZoneFlowE2ELeftCls", None, None, false);
    let f2 = guard.spawn(
        "ZF-E2E-Right-Dock",
        "ZoneFlowE2ERightCls",
        None,
        None,
        false,
    );
    let f1_hwnd = guard.fixtures[f1].hwnd;
    let f2_hwnd = guard.fixtures[f2].hwnd;
    let f1_orig = guard.fixtures[f1].initial_rect;
    let f2_orig = guard.fixtures[f2].initial_rect;
    let pids = guard.pids();

    let mut cfg = default_config();
    cfg.dock = DockConfig {
        enabled: true,
        auto_retile_on_dock_change: true,
        restore_on_exit: true,
        drag_undock_threshold_px: 24,
        slots: vec![
            make_fixture_slot(
                "left1",
                "Left Fixture",
                DockSide::Left,
                320.0,
                &exe_str,
                "ZF-E2E-Left-Dock",
                "ZoneFlowE2ELeftCls",
            ),
            make_fixture_slot(
                "right1",
                "Right Fixture",
                DockSide::Right,
                320.0,
                &exe_str,
                "ZF-E2E-Right-Dock",
                "ZoneFlowE2ERightCls",
            ),
        ],
        ..DockConfig::default()
    };

    let worker = E2EWorker::spawn(cfg, temp.config_path());
    worker.send(CommandPayload::DockApply).expect("DockApply");

    let snap = worker.wait_for_state(Duration::from_secs(4), |s| {
        s.dock.slots.len() == 2
            && s.dock
                .slots
                .iter()
                .all(|r| r.status == DockSlotStatusDto::Attached)
    });
    assert!(
        snap.dock
            .slots
            .iter()
            .all(|r| r.status == DockSlotStatusDto::Attached),
        "Both fixtures should reach Docked status; got: {:?}",
        snap.dock.slots
    );

    // Effective work area must shrink by both 320px reserved docks.
    let eff = snap.dock.effective_work_area;
    assert_eq!(
        eff.w,
        raw_wa.w - 640,
        "effective work area width should shrink by 640px; raw={raw_wa:?} eff={eff:?}"
    );
    assert_eq!(eff.x, raw_wa.x + 320);

    // Both live OS windows must land on their dock rects within DWM tolerance.
    let r1 = window_frame_rect(f1_hwnd).expect("f1 visible_frame_rect");
    let r2 = window_frame_rect(f2_hwnd).expect("f2 visible_frame_rect");
    let exp1 = Rect {
        x: raw_wa.x,
        y: raw_wa.y,
        w: 320,
        h: raw_wa.h,
    };
    let exp2 = Rect {
        x: raw_wa.x + raw_wa.w - 320,
        y: raw_wa.y,
        w: 320,
        h: raw_wa.h,
    };
    assert!(
        rects_close(r1, exp1, 16),
        "Left dock rect mismatch: landed={r1:?} expected={exp1:?}"
    );
    assert!(
        rects_close(r2, exp2, 16),
        "Right dock rect mismatch: landed={r2:?} expected={exp2:?}"
    );

    // Trigger clean shutdown and verify responsive restore + empty ownership & pending queue.
    let (elapsed, final_inner) = worker.shutdown_and_join();
    println!(
        "[E2E] Clean shutdown completed in {} ms",
        elapsed.as_millis()
    );
    assert!(
        elapsed <= Duration::from_millis(1500),
        "Clean shutdown exceeded 1500 ms: {elapsed:?}"
    );
    assert!(
        final_inner.dock_ownership.is_empty(),
        "DockOwnershipRegistry must be empty after clean shutdown"
    );
    assert!(
        !final_inner.dock_runtime.queue.has_any_pending(),
        "PendingMoveQueue must be empty after clean shutdown"
    );

    std::thread::sleep(Duration::from_millis(120));
    let r1_after = window_frame_rect(f1_hwnd).expect("f1 restored rect");
    let r2_after = window_frame_rect(f2_hwnd).expect("f2 restored rect");
    assert!(
        rects_close(r1_after, f1_orig, 16),
        "f1 did not restore to original rect: after={r1_after:?} orig={f1_orig:?}"
    );
    assert!(
        rects_close(r2_after, f2_orig, 16),
        "f2 did not restore to original rect: after={r2_after:?} orig={f2_orig:?}"
    );

    drop(guard);
    for pid in pids {
        assert!(
            !process_alive(pid),
            "Orphan fixture process {pid} still alive!"
        );
    }
}

#[test]
#[ignore]
fn e2e_ambiguity_manual_attach_and_runtime_toggle_isolation() {
    let _raw_wa = preflight_check("e2e_ambiguity_manual_attach_and_runtime_toggle_isolation");
    let temp = TempConfigDir::new("ambig");
    let exe_str = std::env::current_exe()
        .expect("current_exe")
        .to_string_lossy()
        .into_owned();

    let mut guard = FixtureGuard::new();
    let f1 = guard.spawn(
        "ZF-E2E-Ambig-Alpha",
        "ZoneFlowE2EAmbigCls",
        None,
        None,
        false,
    );
    let _f2 = guard.spawn(
        "ZF-E2E-Ambig-Beta",
        "ZoneFlowE2EAmbigCls",
        None,
        None,
        false,
    );
    let f1_hwnd = guard.fixtures[f1].hwnd;
    let pids = guard.pids();

    let mut cfg = default_config();
    cfg.dock = DockConfig {
        enabled: true,
        restore_on_exit: true,
        slots: vec![make_fixture_slot(
            "amb1",
            "Ambiguous Slot",
            DockSide::Right,
            340.0,
            &exe_str,
            "ZF-E2E-Ambig",
            "ZoneFlowE2EAmbigCls",
        )],
        ..DockConfig::default()
    };

    let worker = E2EWorker::spawn(cfg, temp.config_path());
    worker.send(CommandPayload::DockApply).expect("DockApply");

    let snap = worker.wait_for_state(Duration::from_secs(3), |s| {
        s.dock
            .slots
            .first()
            .is_some_and(|r| r.status == DockSlotStatusDto::Ambiguous)
    });
    assert_eq!(
        snap.dock.slots[0].status,
        DockSlotStatusDto::Ambiguous,
        "Expected Ambiguous status when 2 fixtures match"
    );

    // Enumerate live candidates via DockListWindows and manually attach f1 by full 5-field identity.
    let list_val = worker
        .send(CommandPayload::DockListWindows {
            slot_id: Some("amb1".into()),
            anchor_id: None,
        })
        .expect("DockListWindows");
    let candidates: Vec<DockWindowCandidateDto> =
        serde_json::from_value(list_val).expect("parse DockWindowCandidateDto list");
    let picked = candidates
        .into_iter()
        .find(|c| c.identity.hwnd == f1_hwnd)
        .expect("f1 fixture should appear in DockListWindows");

    worker
        .send(CommandPayload::DockAttachWindow {
            slot_id: "amb1".into(),
            identity: picked.identity,
        })
        .expect("DockAttachWindow");

    let snap_docked = worker.wait_for_state(Duration::from_secs(4), |s| {
        s.dock
            .slots
            .first()
            .is_some_and(|r| r.status == DockSlotStatusDto::Attached)
    });
    assert_eq!(
        snap_docked.dock.slots[0].status,
        DockSlotStatusDto::Attached
    );

    // Runtime toggle off must disable live slot WITHOUT mutating applied_dock_slots.
    worker
        .send(CommandPayload::DockToggleSlot {
            slot_id: "amb1".into(),
        })
        .expect("DockToggleSlot off");

    let snap_off = worker.wait_for_state(Duration::from_secs(3), |s| {
        s.dock
            .slots
            .first()
            .is_some_and(|r| !r.effective_enabled && r.status == DockSlotStatusDto::Disabled)
    });
    assert!(!snap_off.dock.slots[0].effective_enabled);
    assert!(
        snap_off
            .dock
            .applied_slots
            .get("amb1")
            .is_some_and(|a| a.enabled),
        "Runtime toggle MUST NOT mutate applied_dock_slots"
    );

    let (elapsed, final_inner) = worker.shutdown_and_join();
    assert!(elapsed <= Duration::from_millis(1500));
    assert!(final_inner.dock_ownership.is_empty());
    assert!(!final_inner.dock_runtime.queue.has_any_pending());

    drop(guard);
    for pid in pids {
        assert!(
            !process_alive(pid),
            "Orphan fixture process {pid} still alive!"
        );
    }
}

#[test]
#[ignore]
fn e2e_frozen_hung_window_bounded_shutdown_restores_healthy_sibling() {
    let _raw_wa =
        preflight_check("e2e_frozen_hung_window_bounded_shutdown_restores_healthy_sibling");
    let temp = TempConfigDir::new("hung");
    let exe_str = std::env::current_exe()
        .expect("current_exe")
        .to_string_lossy()
        .into_owned();

    let mut guard = FixtureGuard::new();
    let healthy = guard.spawn(
        "ZF-E2E-Healthy-Sib",
        "ZoneFlowE2EHealthyCls",
        None,
        None,
        false,
    );
    let frozen = guard.spawn(
        "ZF-E2E-Frozen-App",
        "ZoneFlowE2EFrozenCls",
        None,
        None,
        true,
    );
    let healthy_hwnd = guard.fixtures[healthy].hwnd;
    let healthy_orig = guard.fixtures[healthy].initial_rect;
    let pids = guard.pids();

    let mut cfg = default_config();
    cfg.dock = DockConfig {
        enabled: true,
        restore_on_exit: true,
        slots: vec![
            make_fixture_slot(
                "healthy1",
                "Healthy Sibling",
                DockSide::Left,
                300.0,
                &exe_str,
                "ZF-E2E-Healthy-Sib",
                "ZoneFlowE2EHealthyCls",
            ),
            make_fixture_slot(
                "frozen1",
                "Frozen App",
                DockSide::Right,
                300.0,
                &exe_str,
                "ZF-E2E-Frozen-App",
                "ZoneFlowE2EFrozenCls",
            ),
        ],
        ..DockConfig::default()
    };

    let worker = E2EWorker::spawn(cfg, temp.config_path());
    worker.send(CommandPayload::DockApply).expect("DockApply");

    let snap = worker.wait_for_state(Duration::from_secs(4), |s| {
        s.dock.slots.len() == 2
            && s.dock
                .slots
                .iter()
                .all(|r| r.status == DockSlotStatusDto::Attached)
    });
    assert!(
        snap.dock
            .slots
            .iter()
            .all(|r| r.status == DockSlotStatusDto::Attached),
        "Both fixtures must dock before freezing one"
    );

    // Freeze the second fixture's message pump deterministically.
    guard.fixtures[frozen].freeze_pump();
    std::thread::sleep(Duration::from_millis(80));

    // Shutdown must restore the healthy sibling and skip the hung window within <= 1,500 ms.
    let (elapsed, _final_inner) = worker.shutdown_and_join();
    println!(
        "[E2E] Bounded shutdown with frozen window completed in {} ms",
        elapsed.as_millis()
    );
    assert!(
        elapsed <= Duration::from_millis(1500),
        "Bounded shutdown exceeded 1,500 ms target: {elapsed:?}"
    );

    std::thread::sleep(Duration::from_millis(120));
    let healthy_after = window_frame_rect(healthy_hwnd).expect("healthy restored rect");
    assert!(
        rects_close(healthy_after, healthy_orig, 16),
        "Healthy sibling was not restored during bounded shutdown: after={healthy_after:?} orig={healthy_orig:?}"
    );

    drop(guard);
    for pid in pids {
        assert!(
            !process_alive(pid),
            "Orphan fixture process {pid} still alive!"
        );
    }
}
