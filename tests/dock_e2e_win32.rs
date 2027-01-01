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
    default_config, AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, DockAnchorRef,
    DockAnchorTargetSpec, DockConfig, DockLength, DockOffset, DockPlacement, DockSizeUnit,
    DockSlotConfig, DockTargetSpec, EdgeAlignment, EdgeRelation, EdgeSpan, LaunchMode,
    MakeRoomSplitPrecedence, MonitorSelector, RelativeDestination, RelativeGeometry,
};
use screenlayout::core::contracts::commands::{ApiError, Command, CommandPayload};
use screenlayout::core::contracts::dto::{
    DockAnchorStatusDto, DockSlotStatusDto, DockWindowCandidateDto,
};
use screenlayout::core::contracts::ui::UiEvent;
use screenlayout::core::dock::DockSide;
use screenlayout::core::engine_core::Rect;
use screenlayout::platform::native::{
    HwndSend, NativeLoop, NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle,
};
use screenlayout::platform::system::HotkeyFailures;
use screenlayout::platform::win32::{
    ensure_per_monitor_v2_awareness, enumerate_monitors, verify_thread_per_monitor_v2_awareness,
    window_dpi, work_area,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Once, OnceLock};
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
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetWindowRect, IsIconic, IsWindow,
    IsWindowVisible, PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassW, SetWindowPos,
    ShowWindow, TranslateMessage, MINMAXINFO, MSG, PM_REMOVE, SWP_NOACTIVATE, SWP_NOZORDER,
    SW_MINIMIZE, SW_RESTORE, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY,
    WM_GETMINMAXINFO, WM_QUIT, WNDCLASSW, WS_OVERLAPPEDWINDOW,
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
static E2E_PMV2_ONCE: Once = Once::new();

fn ensure_e2e_pmv2() {
    E2E_PMV2_ONCE.call_once(|| {
        let _ = ensure_per_monitor_v2_awareness();
    });
}

fn is_window_iconic(hwnd: isize) -> bool {
    unsafe { IsIconic(HWND(hwnd as *mut _)).as_bool() }
}

fn is_window_visible(hwnd: isize) -> bool {
    unsafe { IsWindowVisible(HWND(hwnd as *mut _)).as_bool() }
}

fn move_fixture_window(hwnd: isize, r: Rect) {
    unsafe {
        let _ = SetWindowPos(
            HWND(hwnd as *mut _),
            None,
            r.x,
            r.y,
            r.w,
            r.h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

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

    // Ensure Per-Monitor V2 awareness BEFORE CreateWindowExW so window_dpi(hwnd)
    // and DWMWA_EXTENDED_FRAME_BOUNDS reflect physical monitor coordinates/DPI.
    let _ = ensure_per_monitor_v2_awareness();

    let title = std::env::var("ZONEFLOW_FIXTURE_TITLE")
        .unwrap_or_else(|_| "ZoneFlow E2E Fixture".to_string());
    let class_name = std::env::var("ZONEFLOW_FIXTURE_CLASS")
        .unwrap_or_else(|_| "ZoneFlowE2EFixtureClass".to_string());
    let init_x: i32 = std::env::var("ZONEFLOW_FIXTURE_X")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(240);
    let init_y: i32 = std::env::var("ZONEFLOW_FIXTURE_Y")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(140);
    let req_w: i32 = std::env::var("ZONEFLOW_FIXTURE_W")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(640);
    let req_h: i32 = std::env::var("ZONEFLOW_FIXTURE_H")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(480);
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

        let init_w = req_w.max(min_w);
        let init_h = req_h.max(min_h);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WS_OVERLAPPEDWINDOW,
            init_x,
            init_y,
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
        self.spawn_at(title, class_name, None, min_w, min_h, with_freeze_event)
    }

    fn spawn_at(
        &mut self,
        title: &str,
        class_name: &str,
        initial_rect: Option<Rect>,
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
        if let Some(r) = initial_rect {
            cmd.env("ZONEFLOW_FIXTURE_X", r.x.to_string())
                .env("ZONEFLOW_FIXTURE_Y", r.y.to_string())
                .env("ZONEFLOW_FIXTURE_W", r.w.to_string())
                .env("ZONEFLOW_FIXTURE_H", r.h.to_string());
        }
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
        ensure_e2e_pmv2();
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
    ensure_e2e_pmv2();
    assert!(
        verify_thread_per_monitor_v2_awareness().is_verified(),
        "Parent E2E thread must be verified Per-Monitor V2 DPI aware"
    );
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

/* ===================== Stage 2 Live Windows 11 E2E Tests (M3-C) ==================== */

fn make_app_anchor(
    id: &str,
    name: &str,
    mode: AppAnchorMode,
    exe_path: &str,
    title_contains: &str,
    class_name: &str,
) -> AppAnchorConfig {
    AppAnchorConfig {
        id: id.to_string(),
        name: name.to_string(),
        matcher: DockAnchorTargetSpec {
            exe_path: exe_path.to_string(),
            title_contains: Some(title_contains.to_string()),
            class_name: Some(class_name.to_string()),
        },
        mode,
        split_precedence: MakeRoomSplitPrecedence::TopBottomFirst,
        min_target_width_px: 360,
        min_target_height_px: 260,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_relative_edge_slot(
    id: &str,
    name: &str,
    anchor: DockAnchorRef,
    side: DockSide,
    relation: EdgeRelation,
    thickness_px: i32,
    hide_with_target: bool,
    exe_path: &str,
    title_contains: &str,
    class_name: &str,
) -> DockSlotConfig {
    DockSlotConfig {
        id: id.to_string(),
        name: name.to_string(),
        enabled: true,
        reserve_space: false,
        always_on_top: false,
        allow_min_size_expand: true,
        drag_to_undock: true,
        learn_size_on_drag: true,
        remember_floating_rect: true,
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
        placement: DockPlacement::Relative {
            anchor,
            geometry: RelativeGeometry::Edge {
                side,
                relation,
                thickness: DockLength::Px(thickness_px),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 140,
            min_height_px: 140,
            hide_with_target,
            on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    }
}

#[test]
#[ignore]
fn e2e_stage2_observe_and_makeroom_waves_release_and_shutdown() {
    let raw_wa = preflight_check("e2e_stage2_observe_and_makeroom_waves_release_and_shutdown");
    let temp = TempConfigDir::new("s2-waves");
    let exe_str = std::env::current_exe()
        .expect("current_exe")
        .to_string_lossy()
        .into_owned();

    // Lay out an Observe anchor in the upper-left quadrant and a MakeRoom anchor in the lower-right.
    let obs_rect = Rect {
        x: raw_wa.x + 40,
        y: raw_wa.y + 40,
        w: 440,
        h: 320,
    };
    let mr_w = (raw_wa.w - 160).clamp(760, 1040);
    let mr_h = (raw_wa.h / 2).clamp(320, 440);
    let mr_rect = Rect {
        x: raw_wa.x + (raw_wa.w - mr_w) / 2,
        y: raw_wa.y + raw_wa.h - mr_h - 40,
        w: mr_w,
        h: mr_h,
    };

    let mut guard = FixtureGuard::new();
    let obs_a = guard.spawn_at(
        "ZF-S2-ObsAnchor",
        "ZFS2ObsAnchorCls",
        Some(obs_rect),
        None,
        None,
        false,
    );
    let obs_c1 = guard.spawn("ZF-S2-ObsCompR", "ZFS2ObsCompRCls", None, None, false);
    let mr_a = guard.spawn_at(
        "ZF-S2-MrAnchor",
        "ZFS2MrAnchorCls",
        Some(mr_rect),
        None,
        None,
        false,
    );
    let mr_c1 = guard.spawn("ZF-S2-MrCompL", "ZFS2MrCompLCls", None, None, false);
    let mr_c2 = guard.spawn("ZF-S2-MrCompR", "ZFS2MrCompRCls", None, None, false);

    let obs_a_hwnd = guard.fixtures[obs_a].hwnd;
    let obs_a_orig = guard.fixtures[obs_a].initial_rect;
    let obs_c1_hwnd = guard.fixtures[obs_c1].hwnd;
    let mr_a_hwnd = guard.fixtures[mr_a].hwnd;
    let mr_a_orig = guard.fixtures[mr_a].initial_rect;
    let mr_c1_hwnd = guard.fixtures[mr_c1].hwnd;
    let mr_c1_orig = guard.fixtures[mr_c1].initial_rect;
    let mr_c2_hwnd = guard.fixtures[mr_c2].hwnd;
    let pids = guard.pids();

    let mut cfg = default_config();
    cfg.dock = DockConfig {
        enabled: true,
        restore_on_exit: true,
        app_anchors: vec![
            make_app_anchor(
                "obs_a",
                "Observe Anchor",
                AppAnchorMode::Observe,
                &exe_str,
                "ZF-S2-ObsAnchor",
                "ZFS2ObsAnchorCls",
            ),
            make_app_anchor(
                "mr_a",
                "MakeRoom Anchor",
                AppAnchorMode::MakeRoom,
                &exe_str,
                "ZF-S2-MrAnchor",
                "ZFS2MrAnchorCls",
            ),
        ],
        slots: vec![
            make_relative_edge_slot(
                "obs_r",
                "Observe Right",
                DockAnchorRef::App {
                    anchor_id: "obs_a".into(),
                },
                DockSide::Right,
                EdgeRelation::Outside,
                220,
                false,
                &exe_str,
                "ZF-S2-ObsCompR",
                "ZFS2ObsCompRCls",
            ),
            make_relative_edge_slot(
                "mr_l",
                "MakeRoom Left",
                DockAnchorRef::App {
                    anchor_id: "mr_a".into(),
                },
                DockSide::Left,
                EdgeRelation::Inside,
                180,
                false,
                &exe_str,
                "ZF-S2-MrCompL",
                "ZFS2MrCompLCls",
            ),
            make_relative_edge_slot(
                "mr_r",
                "MakeRoom Right",
                DockAnchorRef::App {
                    anchor_id: "mr_a".into(),
                },
                DockSide::Right,
                EdgeRelation::Inside,
                180,
                false,
                &exe_str,
                "ZF-S2-MrCompR",
                "ZFS2MrCompRCls",
            ),
        ],
        ..DockConfig::default()
    };

    let worker = E2EWorker::spawn(cfg, temp.config_path());
    worker.send(CommandPayload::DockApply).expect("DockApply");

    let snap = worker.wait_for_state(Duration::from_secs(5), |s| {
        s.dock.dpi_awareness_verified
            && s.dock.anchors.len() == 2
            && s.dock
                .anchors
                .iter()
                .all(|a| a.status == DockAnchorStatusDto::Bound)
            && s.dock.slots.len() == 3
            && s.dock
                .slots
                .iter()
                .all(|r| r.status == DockSlotStatusDto::Attached)
    });
    assert!(
        snap.dock.dpi_awareness_verified,
        "Expected verified Per-Monitor V2 DPI awareness on both worker & native threads"
    );
    assert!(
        snap.dock
            .anchors
            .iter()
            .all(|a| a.status == DockAnchorStatusDto::Bound),
        "Both Observe and MakeRoom anchors must bind; got: {:?}",
        snap.dock.anchors
    );
    assert!(
        snap.dock
            .slots
            .iter()
            .all(|r| r.status == DockSlotStatusDto::Attached),
        "All 3 relative companions must attach; got: {:?}",
        snap.dock.slots
    );

    // Observe anchor must remain untouched; its right companion must sit outside its right edge.
    let obs_a_now = window_frame_rect(obs_a_hwnd).expect("obs_a rect");
    let obs_c1_now = window_frame_rect(obs_c1_hwnd).expect("obs_c1 rect");
    assert!(
        rects_close(obs_a_now, obs_a_orig, 16),
        "Observe anchor must not be resized: now={obs_a_now:?} orig={obs_a_orig:?}"
    );
    let exp_obs_c1 = Rect {
        x: obs_a_orig.x + obs_a_orig.w,
        y: obs_a_orig.y,
        w: 220,
        h: obs_a_orig.h,
    };
    assert!(
        rects_close(obs_c1_now, exp_obs_c1, 16),
        "Observe right companion mismatch: landed={obs_c1_now:?} expected={exp_obs_c1:?}"
    );

    // MakeRoom anchor must carve 180px left + 180px right strips inside its original envelope.
    let mr_a_now = window_frame_rect(mr_a_hwnd).expect("mr_a rect");
    let mr_c1_now = window_frame_rect(mr_c1_hwnd).expect("mr_c1 rect");
    let mr_c2_now = window_frame_rect(mr_c2_hwnd).expect("mr_c2 rect");
    let exp_mr_interior = Rect {
        x: mr_a_orig.x + 180,
        y: mr_a_orig.y,
        w: mr_a_orig.w - 360,
        h: mr_a_orig.h,
    };
    let exp_mr_l = Rect {
        x: mr_a_orig.x,
        y: mr_a_orig.y,
        w: 180,
        h: mr_a_orig.h,
    };
    let exp_mr_r = Rect {
        x: mr_a_orig.x + mr_a_orig.w - 180,
        y: mr_a_orig.y,
        w: 180,
        h: mr_a_orig.h,
    };
    assert!(
        rects_close(mr_a_now, exp_mr_interior, 16),
        "MakeRoom anchor interior mismatch: landed={mr_a_now:?} expected={exp_mr_interior:?}"
    );
    assert!(
        rects_close(mr_c1_now, exp_mr_l, 16),
        "MakeRoom left companion mismatch: landed={mr_c1_now:?} expected={exp_mr_l:?}"
    );
    assert!(
        rects_close(mr_c2_now, exp_mr_r, 16),
        "MakeRoom right companion mismatch: landed={mr_c2_now:?} expected={exp_mr_r:?}"
    );

    // Release one MakeRoom companion and verify the anchor reclaims the left 180px strip.
    worker
        .send(CommandPayload::DockReleaseSlot {
            slot_id: "mr_l".into(),
        })
        .expect("DockReleaseSlot mr_l");
    let snap_rel = worker.wait_for_state(Duration::from_secs(4), |s| {
        s.dock
            .slots
            .iter()
            .find(|r| r.slot_id == "mr_l")
            .is_some_and(|r| r.is_manually_detached && r.attached_hwnd.is_none())
    });
    assert!(
        snap_rel
            .dock
            .slots
            .iter()
            .find(|r| r.slot_id == "mr_l")
            .is_some_and(|r| r.is_manually_detached),
        "mr_l must transition to manually detached"
    );
    std::thread::sleep(Duration::from_millis(200));
    let mr_a_reclaimed = window_frame_rect(mr_a_hwnd).expect("mr_a reclaimed rect");
    let exp_mr_reclaimed = Rect {
        x: mr_a_orig.x,
        y: mr_a_orig.y,
        w: mr_a_orig.w - 180,
        h: mr_a_orig.h,
    };
    assert!(
        rects_close(mr_a_reclaimed, exp_mr_reclaimed, 16),
        "MakeRoom anchor should reclaim left strip after release: landed={mr_a_reclaimed:?} expected={exp_mr_reclaimed:?}"
    );
    let mr_c1_restored = window_frame_rect(mr_c1_hwnd).expect("mr_c1 restored rect");
    assert!(
        rects_close(mr_c1_restored, mr_c1_orig, 16),
        "Released companion should restore floating rect: after={mr_c1_restored:?} orig={mr_c1_orig:?}"
    );

    let (elapsed, final_inner) = worker.shutdown_and_join();
    println!(
        "[E2E Stage 2] Observe+MakeRoom waves & release shutdown in {} ms",
        elapsed.as_millis()
    );
    assert!(elapsed <= Duration::from_millis(1500));
    assert!(final_inner.dock_ownership.is_empty());
    assert!(!final_inner.dock_runtime.queue.has_any_pending());

    std::thread::sleep(Duration::from_millis(150));
    let mr_a_after = window_frame_rect(mr_a_hwnd).expect("mr_a final restored rect");
    assert!(
        rects_close(mr_a_after, mr_a_orig, 16),
        "MakeRoom anchor must restore full original rect on shutdown: after={mr_a_after:?} orig={mr_a_orig:?}"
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
fn e2e_stage2_anchor_ambiguity_retained_identity_and_capture_roundtrip() {
    let raw_wa =
        preflight_check("e2e_stage2_anchor_ambiguity_retained_identity_and_capture_roundtrip");
    let temp = TempConfigDir::new("s2-ambig-cap");
    let exe_str = std::env::current_exe()
        .expect("current_exe")
        .to_string_lossy()
        .into_owned();

    let a1_rect = Rect {
        x: raw_wa.x + 80,
        y: raw_wa.y + 80,
        w: 440,
        h: 320,
    };
    let a2_rect = Rect {
        x: raw_wa.x + 80,
        y: raw_wa.y + 440,
        w: 440,
        h: 320,
    };

    let mut guard = FixtureGuard::new();
    let a1 = guard.spawn_at(
        "ZF-S2-DupAnchor-One",
        "ZFS2DupAnchorCls",
        Some(a1_rect),
        None,
        None,
        false,
    );
    let _a2 = guard.spawn_at(
        "ZF-S2-DupAnchor-Two",
        "ZFS2DupAnchorCls",
        Some(a2_rect),
        None,
        None,
        false,
    );
    let comp = guard.spawn("ZF-S2-DupComp", "ZFS2DupCompCls", None, None, false);
    let a1_hwnd = guard.fixtures[a1].hwnd;
    let a1_orig = guard.fixtures[a1].initial_rect;
    let comp_hwnd = guard.fixtures[comp].hwnd;
    let pids = guard.pids();

    let mut cfg = default_config();
    cfg.dock = DockConfig {
        enabled: true,
        restore_on_exit: true,
        app_anchors: vec![make_app_anchor(
            "dup_a",
            "Duplicate Anchor",
            AppAnchorMode::Observe,
            &exe_str,
            "ZF-S2-DupAnchor",
            "ZFS2DupAnchorCls",
        )],
        slots: vec![make_relative_edge_slot(
            "dup_c",
            "Duplicate Companion",
            DockAnchorRef::App {
                anchor_id: "dup_a".into(),
            },
            DockSide::Right,
            EdgeRelation::Outside,
            220,
            false,
            &exe_str,
            "ZF-S2-DupComp",
            "ZFS2DupCompCls",
        )],
        ..DockConfig::default()
    };

    let worker = E2EWorker::spawn(cfg, temp.config_path());
    worker.send(CommandPayload::DockApply).expect("DockApply");

    // 1. Two matching anchor windows must surface Ambiguous status.
    let snap_ambig = worker.wait_for_state(Duration::from_secs(4), |s| {
        s.dock
            .anchors
            .iter()
            .find(|a| a.anchor_id == "dup_a")
            .is_some_and(|a| a.status == DockAnchorStatusDto::Ambiguous)
    });
    assert_eq!(
        snap_ambig.dock.anchors[0].status,
        DockAnchorStatusDto::Ambiguous,
        "Expected Ambiguous anchor status when 2 identical fixtures match"
    );

    // 2. Resolve via DockListWindows + DockAttachAnchor using full 5-field identity.
    let list_val = worker
        .send(CommandPayload::DockListWindows {
            slot_id: None,
            anchor_id: Some("dup_a".into()),
        })
        .expect("DockListWindows for anchor");
    let candidates: Vec<DockWindowCandidateDto> =
        serde_json::from_value(list_val).expect("parse anchor candidates");
    let picked_anchor = candidates
        .into_iter()
        .find(|c| c.identity.hwnd == a1_hwnd)
        .expect("a1 should appear in DockListWindows");

    worker
        .send(CommandPayload::DockAttachAnchor {
            anchor_id: "dup_a".into(),
            identity: picked_anchor.identity,
        })
        .expect("DockAttachAnchor");

    let snap_bound = worker.wait_for_state(Duration::from_secs(4), |s| {
        s.dock
            .anchors
            .iter()
            .find(|a| a.anchor_id == "dup_a")
            .is_some_and(|a| {
                a.status == DockAnchorStatusDto::Bound && a.bound_hwnd == Some(a1_hwnd)
            })
            && s.dock
                .slots
                .iter()
                .find(|r| r.slot_id == "dup_c")
                .is_some_and(|r| {
                    r.status == DockSlotStatusDto::Attached && r.attached_identity.is_some()
                })
    });
    assert_eq!(snap_bound.dock.anchors[0].bound_hwnd, Some(a1_hwnd));
    let attached_comp_id = snap_bound.dock.slots[0]
        .attached_identity
        .clone()
        .expect("Attached relative slot must expose 5-field attached_identity");

    // 3. Subsequent reconciliation while second anchor window is STILL open must retain a1.
    worker
        .send(CommandPayload::DockRetrySlot {
            slot_id: "dup_c".into(),
        })
        .expect("DockRetrySlot");
    std::thread::sleep(Duration::from_millis(250));
    let snap_after_reconcile = worker.state();
    assert_eq!(
        snap_after_reconcile.dock.anchors[0].status,
        DockAnchorStatusDto::Bound,
        "Retained 5-field anchor identity must survive subsequent reconciliations"
    );
    assert_eq!(
        snap_after_reconcile.dock.anchors[0].bound_hwnd,
        Some(a1_hwnd)
    );

    // 4. Capture Current Position roundtrip succeeds for valid docked rect and updates Draft only.
    let rev_before = snap_after_reconcile.draft_rev;
    worker
        .send(CommandPayload::DockCaptureCurrentPosition {
            slot_id: "dup_c".into(),
            expected_draft_rev: Some(rev_before),
            identity: attached_comp_id.clone(),
        })
        .expect("DockCaptureCurrentPosition valid roundtrip");
    let snap_after_cap = worker.state();
    assert!(
        snap_after_cap.draft_rev > rev_before,
        "Valid capture should advance draft_rev"
    );

    // 5. Move companion onto the Observe anchor (overlapping while allow_overlap=false) ->
    //    Capture Current Position must reject non-representable rect without mutating Draft.
    worker
        .send(CommandPayload::DockReleaseSlot {
            slot_id: "dup_c".into(),
        })
        .expect("DockReleaseSlot before overlap test");
    let _ = worker.wait_for_state(Duration::from_secs(3), |s| {
        s.dock.slots[0].is_manually_detached
    });
    move_fixture_window(comp_hwnd, a1_orig);
    std::thread::sleep(Duration::from_millis(120));
    let rev_pre_reject = worker.state().draft_rev;
    let cap_err = worker.send(CommandPayload::DockCaptureCurrentPosition {
        slot_id: "dup_c".into(),
        expected_draft_rev: Some(rev_pre_reject),
        identity: attached_comp_id,
    });
    assert!(
        cap_err.is_err(),
        "Non-representable overlapping rect must be rejected by DockCaptureCurrentPosition"
    );
    assert_eq!(
        worker.state().draft_rev,
        rev_pre_reject,
        "Rejected capture must not mutate Draft"
    );

    let (elapsed, final_inner) = worker.shutdown_and_join();
    println!(
        "[E2E Stage 2] Ambiguity + retained identity + Capture roundtrip shutdown in {} ms",
        elapsed.as_millis()
    );
    assert!(elapsed <= Duration::from_millis(1500));
    assert!(final_inner.dock_ownership.is_empty());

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
fn e2e_stage2_hide_with_target_bidirectional_occupancy_and_anchor_epoch_isolation() {
    let raw_wa = preflight_check(
        "e2e_stage2_hide_with_target_bidirectional_occupancy_and_anchor_epoch_isolation",
    );
    let temp = TempConfigDir::new("s2-hide-occ");
    let exe_str = std::env::current_exe()
        .expect("current_exe")
        .to_string_lossy()
        .into_owned();

    // ScreenEdge Left reserves 260px. Place Observe anchor at x = raw_wa.x + 280 so its
    // right-side companion fits cleanly while a left-side companion would collide with ScreenEdge.
    let anchor_rect = Rect {
        x: raw_wa.x + 280,
        y: raw_wa.y + 80,
        w: 420,
        h: 320,
    };

    let mut guard = FixtureGuard::new();
    let edge_f = guard.spawn("ZF-S2-EdgeLeft", "ZFS2EdgeLeftCls", None, None, false);
    let anchor_f = guard.spawn_at(
        "ZF-S2-HideAnchor",
        "ZFS2HideAnchorCls",
        Some(anchor_rect),
        None,
        None,
        false,
    );
    let comp_f = guard.spawn("ZF-S2-HideComp", "ZFS2HideCompCls", None, None, false);
    let _blocked_f = guard.spawn("ZF-S2-BlockedComp", "ZFS2BlockedCompCls", None, None, false);

    let _edge_hwnd = guard.fixtures[edge_f].hwnd;
    let anchor_hwnd = guard.fixtures[anchor_f].hwnd;
    let comp_hwnd = guard.fixtures[comp_f].hwnd;
    let pids = guard.pids();

    let mut cfg = default_config();
    cfg.dock = DockConfig {
        enabled: true,
        restore_on_exit: true,
        app_anchors: vec![make_app_anchor(
            "hide_a",
            "Hide Anchor",
            AppAnchorMode::Observe,
            &exe_str,
            "ZF-S2-HideAnchor",
            "ZFS2HideAnchorCls",
        )],
        slots: vec![
            make_fixture_slot(
                "edge_l",
                "ScreenEdge Left",
                DockSide::Left,
                260.0,
                &exe_str,
                "ZF-S2-EdgeLeft",
                "ZFS2EdgeLeftCls",
            ),
            make_relative_edge_slot(
                "hide_r",
                "Hide Companion Right",
                DockAnchorRef::App {
                    anchor_id: "hide_a".into(),
                },
                DockSide::Right,
                EdgeRelation::Outside,
                220,
                true,
                &exe_str,
                "ZF-S2-HideComp",
                "ZFS2HideCompCls",
            ),
            // Left outside of anchor at x=280 with width=220 would land at x=60..280,
            // colliding with ScreenEdge Left reservation (0..260).
            make_relative_edge_slot(
                "blocked_l",
                "Blocked Companion Left",
                DockAnchorRef::App {
                    anchor_id: "hide_a".into(),
                },
                DockSide::Left,
                EdgeRelation::Outside,
                220,
                false,
                &exe_str,
                "ZF-S2-BlockedComp",
                "ZFS2BlockedCompCls",
            ),
        ],
        ..DockConfig::default()
    };

    let worker = E2EWorker::spawn(cfg, temp.config_path());
    worker.send(CommandPayload::DockApply).expect("DockApply");

    let snap = worker.wait_for_state(Duration::from_secs(5), |s| {
        let edge_ok = s
            .dock
            .slots
            .iter()
            .find(|r| r.slot_id == "edge_l")
            .is_some_and(|r| r.status == DockSlotStatusDto::Attached);
        let hide_ok = s
            .dock
            .slots
            .iter()
            .find(|r| r.slot_id == "hide_r")
            .is_some_and(|r| r.status == DockSlotStatusDto::Attached);
        let blocked_ok = s
            .dock
            .slots
            .iter()
            .find(|r| r.slot_id == "blocked_l")
            .is_some_and(|r| r.status != DockSlotStatusDto::Attached);
        edge_ok && hide_ok && blocked_ok
    });
    let blocked_rt = snap
        .dock
        .slots
        .iter()
        .find(|r| r.slot_id == "blocked_l")
        .expect("blocked_l slot");
    assert_ne!(
        blocked_rt.status,
        DockSlotStatusDto::Attached,
        "Relative slot colliding with ScreenEdge reservation must not attach; got: {blocked_rt:?}"
    );
    let comp_docked_rect = window_frame_rect(comp_hwnd).expect("comp docked rect");

    // 1. Minimize the Observe anchor -> hide_with_target companion must minimize (assert IsIconic, NOT rect!).
    unsafe {
        let _ = ShowWindow(HWND(anchor_hwnd as *mut _), SW_MINIMIZE);
    }
    let min_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < min_deadline && !is_window_iconic(comp_hwnd) {
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(
        is_window_iconic(comp_hwnd),
        "hide_with_target companion must become iconic when anchor minimizes"
    );

    // 2. Restore the Observe anchor -> companion must restore visibly and reconcile to its docked rect.
    unsafe {
        let _ = ShowWindow(HWND(anchor_hwnd as *mut _), SW_RESTORE);
    }
    let rest_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < rest_deadline
        && (is_window_iconic(comp_hwnd) || !is_window_visible(comp_hwnd))
    {
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(
        !is_window_iconic(comp_hwnd) && is_window_visible(comp_hwnd),
        "hide_with_target companion must restore visibly when anchor restores"
    );
    std::thread::sleep(Duration::from_millis(200));
    let comp_restored_rect = window_frame_rect(comp_hwnd).expect("comp restored rect");
    assert!(
        rects_close(comp_restored_rect, comp_docked_rect, 16),
        "Companion should reconcile back to docked rect: after={comp_restored_rect:?} expected={comp_docked_rect:?}"
    );

    // 3. Committed vs. pending anchor isolation: updating Draft anchor matcher without Apply
    //    must NOT mutate applied_anchors or break the live binding.
    let pre_edit = worker.state();
    let mut edited_anchor = pre_edit.draft.dock.app_anchors[0].clone();
    edited_anchor.matcher.title_contains = Some("ZF-S2-Unapplied-Matcher".into());
    worker
        .send(CommandPayload::DockAnchorUpdate {
            anchor: Box::new(edited_anchor),
            expected_draft_rev: Some(pre_edit.draft_rev),
        })
        .expect("DockAnchorUpdate draft-only");
    let post_edit = worker.state();
    assert_eq!(
        post_edit
            .dock
            .applied_anchors
            .get("hide_a")
            .and_then(|a| a.matcher.title_contains.as_deref()),
        Some("ZF-S2-HideAnchor"),
        "Unapplied Draft anchor edit must not mutate committed applied_anchors"
    );
    assert_eq!(
        post_edit.dock.anchors[0].status,
        DockAnchorStatusDto::Bound,
        "Unapplied Draft anchor edit must not detach live bound anchor"
    );

    let (elapsed, final_inner) = worker.shutdown_and_join();
    println!(
        "[E2E Stage 2] hide_with_target + occupancy + anchor epoch isolation shutdown in {} ms",
        elapsed.as_millis()
    );
    assert!(elapsed <= Duration::from_millis(1500));
    assert!(final_inner.dock_ownership.is_empty());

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
fn e2e_stage2_hung_relative_anchor_quarantine_and_bounded_shutdown() {
    let raw_wa = preflight_check("e2e_stage2_hung_relative_anchor_quarantine_and_bounded_shutdown");
    let temp = TempConfigDir::new("s2-hung-rel");
    let exe_str = std::env::current_exe()
        .expect("current_exe")
        .to_string_lossy()
        .into_owned();

    let mr_rect = Rect {
        x: raw_wa.x + 120,
        y: raw_wa.y + 80,
        w: 760,
        h: 420,
    };

    let mut guard = FixtureGuard::new();
    let hung_anchor = guard.spawn_at(
        "ZF-S2-HungAnchor",
        "ZFS2HungAnchorCls",
        Some(mr_rect),
        None,
        None,
        true,
    );
    let healthy_init_rect = Rect {
        x: raw_wa.x + 1100,
        y: raw_wa.y + 80,
        w: 480,
        h: 360,
    };
    let healthy_comp = guard.spawn_at(
        "ZF-S2-HealthyComp",
        "ZFS2HealthyCompCls",
        Some(healthy_init_rect),
        None,
        None,
        false,
    );
    let healthy_hwnd = guard.fixtures[healthy_comp].hwnd;
    let healthy_orig = guard.fixtures[healthy_comp].initial_rect;
    let pids = guard.pids();

    let mut cfg = default_config();
    cfg.dock = DockConfig {
        enabled: true,
        restore_on_exit: true,
        app_anchors: vec![make_app_anchor(
            "hung_a",
            "Hung MakeRoom Anchor",
            AppAnchorMode::MakeRoom,
            &exe_str,
            "ZF-S2-HungAnchor",
            "ZFS2HungAnchorCls",
        )],
        slots: vec![make_relative_edge_slot(
            "healthy_c",
            "Healthy Companion",
            DockAnchorRef::App {
                anchor_id: "hung_a".into(),
            },
            DockSide::Right,
            EdgeRelation::Inside,
            200,
            false,
            &exe_str,
            "ZF-S2-HealthyComp",
            "ZFS2HealthyCompCls",
        )],
        ..DockConfig::default()
    };

    let worker = E2EWorker::spawn(cfg, temp.config_path());
    worker.send(CommandPayload::DockApply).expect("DockApply");

    let snap = worker.wait_for_state(Duration::from_secs(5), |s| {
        s.dock
            .slots
            .first()
            .is_some_and(|r| r.status == DockSlotStatusDto::Attached)
    });
    assert_eq!(
        snap.dock.slots[0].status,
        DockSlotStatusDto::Attached,
        "Expected healthy_c attached; anchors={:?} slots={:?}",
        snap.dock.anchors,
        snap.dock.slots
    );

    // Freeze the MakeRoom anchor message pump deterministically.
    guard.fixtures[hung_anchor].freeze_pump();
    std::thread::sleep(Duration::from_millis(80));

    let (elapsed, _final_inner) = worker.shutdown_and_join();
    println!(
        "[E2E Stage 2] Bounded shutdown with hung MakeRoom anchor completed in {} ms",
        elapsed.as_millis()
    );
    assert!(
        elapsed <= Duration::from_millis(1500),
        "Bounded shutdown with hung relative anchor exceeded 1,500 ms: {elapsed:?}"
    );

    std::thread::sleep(Duration::from_millis(120));
    let healthy_after = window_frame_rect(healthy_hwnd).expect("healthy companion restored rect");
    assert!(
        rects_close(healthy_after, healthy_orig, 16),
        "Healthy relative companion was not restored during bounded shutdown: after={healthy_after:?} orig={healthy_orig:?}"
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
fn e2e_stage2_multimonitor_and_mixed_dpi_hardware_gate() {
    let _raw_wa = preflight_check("e2e_stage2_multimonitor_and_mixed_dpi_hardware_gate");
    let monitors = enumerate_monitors();
    let mut guard = FixtureGuard::new();
    let mut observed_dpis: Vec<(String, Option<u32>)> = Vec::new();
    let mut distinct_dpis = BTreeSet::new();

    for (idx, m) in monitors.iter().enumerate() {
        let r = Rect {
            x: m.work_area.x + 60,
            y: m.work_area.y + 60,
            w: 420.min(m.work_area.w.saturating_sub(80)).max(240),
            h: 320.min(m.work_area.h.saturating_sub(80)).max(200),
        };
        let f_idx = guard.spawn_at(
            &format!("ZF-S2-MonProbe-{idx}"),
            &format!("ZFS2MonProbeCls{idx}"),
            Some(r),
            None,
            None,
            false,
        );
        let dpi = window_dpi(guard.fixtures[f_idx].hwnd);
        if let Some(d) = dpi {
            distinct_dpis.insert(d);
        }
        observed_dpis.push((m.display_name.clone(), dpi));
    }

    if monitors.len() < 2 {
        println!(
            "[E2E Stage 2] PENDING_HARDWARE: multi-monitor & mixed-DPI hardware gate requires >= 2 active monitors (observed monitors={}, window_dpi={observed_dpis:?})",
            monitors.len()
        );
        let pids = guard.pids();
        drop(guard);
        for pid in pids {
            assert!(
                !process_alive(pid),
                "Orphan fixture process {pid} still alive!"
            );
        }
        return;
    }

    // >= 2 monitors present: verify secondary-monitor Fixed relative docking live.
    let secondary = monitors
        .iter()
        .find(|m| !m.is_primary)
        .unwrap_or(&monitors[1]);
    let temp = TempConfigDir::new("s2-multimon");
    let exe_str = std::env::current_exe()
        .expect("current_exe")
        .to_string_lossy()
        .into_owned();
    let sec_comp = guard.spawn("ZF-S2-SecMonComp", "ZFS2SecMonCompCls", None, None, false);
    let sec_hwnd = guard.fixtures[sec_comp].hwnd;
    let pids = guard.pids();

    let mut cfg = default_config();
    cfg.dock = DockConfig {
        enabled: true,
        restore_on_exit: true,
        slots: vec![make_relative_edge_slot(
            "sec_mon",
            "Secondary Monitor Dock",
            DockAnchorRef::Monitor {
                selector: MonitorSelector::Fixed {
                    display_name: secondary.display_name.clone(),
                },
            },
            DockSide::Right,
            EdgeRelation::Inside,
            260,
            false,
            &exe_str,
            "ZF-S2-SecMonComp",
            "ZFS2SecMonCompCls",
        )],
        ..DockConfig::default()
    };

    let worker = E2EWorker::spawn(cfg, temp.config_path());
    worker.send(CommandPayload::DockApply).expect("DockApply");
    let snap = worker.wait_for_state(Duration::from_secs(5), |s| {
        s.dock
            .slots
            .first()
            .is_some_and(|r| r.status == DockSlotStatusDto::Attached)
    });
    assert_eq!(snap.dock.slots[0].status, DockSlotStatusDto::Attached);
    let landed = window_frame_rect(sec_hwnd).expect("secondary monitor landed rect");
    let exp_sec = Rect {
        x: secondary.work_area.x + secondary.work_area.w - 260,
        y: secondary.work_area.y,
        w: 260,
        h: secondary.work_area.h,
    };
    assert!(
        rects_close(landed, exp_sec, 16),
        "Secondary monitor Fixed relative rect mismatch: landed={landed:?} expected={exp_sec:?}"
    );

    if distinct_dpis.len() < 2 {
        println!(
            "[E2E Stage 2] PENDING_HARDWARE: mixed-DPI hardware gate requires >= 2 distinct window_dpi values (observed monitors={}, window_dpi={observed_dpis:?})",
            monitors.len()
        );
    } else {
        let target_dpi = observed_dpis
            .iter()
            .find(|(name, _)| *name == secondary.display_name)
            .and_then(|(_, d)| *d);
        let settled_dpi = window_dpi(sec_hwnd);
        println!(
            "[E2E Stage 2] Mixed-DPI verified: monitors={} distinct_dpis={distinct_dpis:?} settled_dpi={settled_dpi:?} target_dpi={target_dpi:?}",
            monitors.len()
        );
        assert_eq!(
            settled_dpi, target_dpi,
            "Cross-DPI moved fixture must settle at target monitor DPI"
        );
    }

    let (elapsed, final_inner) = worker.shutdown_and_join();
    assert!(elapsed <= Duration::from_millis(1500));
    assert!(final_inner.dock_ownership.is_empty());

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
