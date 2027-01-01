//! Live Windows 11 Benchmark Suite for ZoneFlow Dock (WP-7 §11.2, §11.3).
//!
//! Run explicitly on an interactive Windows 11 desktop session:
//!   `cargo test --release --features bench-counters --test dock_benchmarks -- --ignored --test-threads=1 --nocapture`
//!
//! Compiled only when `cfg(all(windows, feature = "bench-counters"))` so default production
//! builds and headless CI carry zero benchmark-counter overhead and zero warnings.

#![cfg(all(windows, feature = "bench-counters"))]

use screenlayout::api::dock::{bench_reset_verify_wakeups, bench_verify_wakeups};
use screenlayout::api::dto::StateSnapshot;
use screenlayout::api::state::Inner;
use screenlayout::api::worker::spawn_worker_with_config_path;
use screenlayout::core::config::{
    default_config, AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, DockAnchorRef,
    DockAnchorTargetSpec, DockConfig, DockLength, DockOffset, DockPlacement, DockSizeUnit,
    DockSlotConfig, DockTargetSpec, EdgeAlignment, EdgeRelation, EdgeSpan, LaunchMode,
    MakeRoomSplitPrecedence, RelativeDestination, RelativeGeometry,
};
use screenlayout::core::contracts::commands::{ApiError, Command, CommandPayload};
use screenlayout::core::contracts::dto::{DockAnchorStatusDto, DockSlotStatusDto};
use screenlayout::core::contracts::ui::UiEvent;
use screenlayout::core::dock::{
    effective_work_area, solve_dock_layout, solve_make_room_group, solve_relative_slot,
    DockLayoutRequest, DockReservation, DockSide, MakeRoomCompanionInput, MakeRoomGroupInput,
    MonitorInfo, RelativeSlotInput, RelativeSolveEnv, ResolvedAnchorKind,
};
use screenlayout::core::engine_core::Rect;
use screenlayout::platform::native::{
    bench_clear_pending_geometry, bench_clear_pending_lifecycle, bench_drain_location_burst,
    bench_invoke_win_event_hide, bench_invoke_win_event_locationchange, bench_set_tracked_hwnds,
    HwndSend, NativeLoop, NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle,
};
use screenlayout::platform::system::HotkeyFailures;
use screenlayout::platform::win32::{ensure_per_monitor_v2_awareness, work_area};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Once, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, oneshot};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentProcessId, GetProcessTimes, OpenEventW, SetEvent,
    WaitForSingleObject, EVENT_ALL_ACCESS, INFINITE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, IsWindow, PeekMessageW, PostMessageW,
    PostQuitMessage, RegisterClassW, ShowWindow, TranslateMessage, MSG, PM_REMOVE,
    SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY, WM_QUIT, WNDCLASSW,
    WS_OVERLAPPEDWINDOW,
};

static BENCH_SEQ: AtomicU64 = AtomicU64::new(1);
static BENCH_PMV2_ONCE: Once = Once::new();

fn ensure_bench_pmv2() {
    BENCH_PMV2_ONCE.call_once(|| {
        let _ = ensure_per_monitor_v2_awareness();
    });
}

fn to_wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn filetime_100ns(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn process_cpu_time_100ns() -> u64 {
    unsafe {
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
        .expect("GetProcessTimes");
        filetime_100ns(kernel) + filetime_100ns(user)
    }
}

/// Returns `(PrivateUsage, WorkingSetSize)` in bytes via `PROCESS_MEMORY_COUNTERS_EX`.
fn process_memory_bytes() -> (usize, usize) {
    unsafe {
        let mut pmc = PROCESS_MEMORY_COUNTERS_EX {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        )
        .expect("GetProcessMemoryInfo");
        (pmc.PrivateUsage, pmc.WorkingSetSize)
    }
}

fn percentile_dur(sorted: &[Duration], pct: f64) -> Duration {
    assert!(!sorted.is_empty());
    let n = sorted.len();
    let idx = ((pct * n as f64).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1);
    sorted[idx]
}

fn print_bench_row(metric: &str, p50: &str, p95: &str, p99: &str, target: &str, pass: bool) {
    println!(
        "{metric:<48} | {p50:>10} | {p95:>10} | {p99:>10} | {target:<22} | {}",
        if pass { "PASS" } else { "FAIL" }
    );
}

unsafe extern "system" fn bench_fixture_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Guarded child fixture entry point (§11.3 #1).
#[test]
#[ignore]
fn fixture_child_entry() {
    if std::env::var_os("ZONEFLOW_FIXTURE_CHILD").is_none() {
        return;
    }

    let _ = ensure_per_monitor_v2_awareness();

    let title = std::env::var("ZONEFLOW_FIXTURE_TITLE")
        .unwrap_or_else(|_| "ZoneFlow Bench Fixture".to_string());
    let class_name = std::env::var("ZONEFLOW_FIXTURE_CLASS")
        .unwrap_or_else(|_| "ZoneFlowBenchFixtureCls".to_string());
    let init_x: i32 = std::env::var("ZONEFLOW_FIXTURE_X")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(240);
    let init_y: i32 = std::env::var("ZONEFLOW_FIXTURE_Y")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(140);
    let init_w: i32 = std::env::var("ZONEFLOW_FIXTURE_W")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(600);
    let init_h: i32 = std::env::var("ZONEFLOW_FIXTURE_H")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(440);
    let freeze_event_name = std::env::var("ZONEFLOW_FIXTURE_FREEZE_EVENT").ok();

    unsafe {
        let hinst = GetModuleHandleW(PCWSTR::null()).expect("GetModuleHandleW");
        let class_w = to_wide(&class_name);
        let title_w = to_wide(&title);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(bench_fixture_wndproc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(class_w.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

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
        .expect("CreateWindowExW bench fixture");
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

        let pid = GetCurrentProcessId();
        println!("FIXTURE_READY hwnd={} pid={}", hwnd.0 as isize, pid);
        let _ = std::io::stdout().flush();

        let freeze_handle: Option<HANDLE> = freeze_event_name.and_then(|name| {
            let w = to_wide(&name);
            OpenEventW(EVENT_ALL_ACCESS, false, PCWSTR(w.as_ptr())).ok()
        });

        let mut msg = MSG::default();
        loop {
            if let Some(ev) = freeze_handle {
                if WaitForSingleObject(ev, 0) == WAIT_OBJECT_0 {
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

struct BenchFixture {
    hwnd: isize,
    freeze_event: Option<HANDLE>,
    child: Child,
}

impl BenchFixture {
    fn freeze(&self) {
        if let Some(ev) = self.freeze_event {
            unsafe {
                let _ = SetEvent(ev);
            }
        }
    }
}

struct BenchFixtureGuard {
    job: HANDLE,
    fixtures: Vec<BenchFixture>,
}

impl BenchFixtureGuard {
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

    fn spawn(&mut self, title: &str, class_name: &str, with_freeze: bool) -> usize {
        self.spawn_at(title, class_name, None, with_freeze)
    }

    fn spawn_at(
        &mut self,
        title: &str,
        class_name: &str,
        initial_rect: Option<Rect>,
        with_freeze: bool,
    ) -> usize {
        let exe = std::env::current_exe().expect("current_exe");
        let (freeze_name, freeze_handle) = if with_freeze {
            let seq = BENCH_SEQ.fetch_add(1, Ordering::Relaxed);
            let name = format!("Local\\ZoneFlowBenchFreeze-{}-{seq}", std::process::id());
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
        if let Some(ref name) = freeze_name {
            cmd.env("ZONEFLOW_FIXTURE_FREEZE_EVENT", name);
        }

        let mut child = cmd.spawn().expect("spawn bench fixture");
        unsafe {
            AssignProcessToJobObject(self.job, HANDLE(child.as_raw_handle()))
                .expect("AssignProcessToJobObject");
        }

        let stdout = child.stdout.take().expect("stdout");
        let (tx, rx) = std::sync::mpsc::channel::<std::io::Result<Option<String>>>();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let _ = tx.send(Ok(None));
                        break;
                    }
                    Ok(_) => {
                        if tx.send(Ok(Some(line))).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        break;
                    }
                }
            }
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut captured = String::new();
        let hwnd = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let line = match rx.recv_timeout(remaining) {
                Ok(Ok(Some(line))) => line,
                Ok(Ok(None)) => {
                    unsafe {
                        let _ = TerminateJobObject(self.job, 1);
                    }
                    panic!("bench fixture exited prematurely; stdout={captured}");
                }
                Ok(Err(e)) => {
                    unsafe {
                        let _ = TerminateJobObject(self.job, 1);
                    }
                    panic!("bench fixture stdout read error: {e}; stdout={captured}");
                }
                Err(_) => {
                    unsafe {
                        let _ = TerminateJobObject(self.job, 1);
                    }
                    panic!("bench fixture timed out before FIXTURE_READY; stdout={captured}");
                }
            };
            captured.push_str(&line);
            if let Some(rest) = line.trim().strip_prefix("FIXTURE_READY ") {
                let mut h = 0isize;
                for part in rest.split_whitespace() {
                    if let Some(v) = part.strip_prefix("hwnd=") {
                        h = v.parse().expect("hwnd");
                    }
                }
                assert!(h != 0);
                break h;
            }
        };
        std::thread::sleep(Duration::from_millis(60));
        let idx = self.fixtures.len();
        self.fixtures.push(BenchFixture {
            hwnd,
            freeze_event: freeze_handle,
            child,
        });
        idx
    }
}

impl Drop for BenchFixtureGuard {
    fn drop(&mut self) {
        for f in &self.fixtures {
            unsafe {
                if IsWindow(Some(HWND(f.hwnd as *mut _))).as_bool() {
                    let _ =
                        PostMessageW(Some(HWND(f.hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(120));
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

struct TempBenchDir(PathBuf);

impl TempBenchDir {
    fn new(tag: &str) -> Self {
        let seq = BENCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "zoneflow-bench-{}-{}-{seq}",
            std::process::id(),
            tag
        ));
        std::fs::create_dir_all(&dir).expect("create temp bench dir");
        Self(dir)
    }

    fn config_path(&self) -> PathBuf {
        self.0.join("config.json")
    }
}

impl Drop for TempBenchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct BenchWorker {
    cmd_tx: Option<mpsc::Sender<Command>>,
    shutdown: ShutdownHandle,
    join: Option<std::thread::JoinHandle<Inner>>,
    finish_tx: Option<mpsc::Sender<()>>,
    native_join: Option<std::thread::JoinHandle<()>>,
    _to_ui_rx: Option<tokio::sync::mpsc::UnboundedReceiver<UiEvent>>,
}

impl BenchWorker {
    fn spawn(cfg: screenlayout::core::config::AppConfig, config_path: PathBuf) -> Self {
        ensure_bench_pmv2();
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
            .unwrap()
            .send(Command { payload, reply })
            .unwrap();
        rx.blocking_recv().unwrap()
    }

    fn state(&self) -> StateSnapshot {
        serde_json::from_value(self.send(CommandPayload::StateGet).unwrap()).unwrap()
    }

    fn wait_docked(&self, expected_count: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let s = self.state();
            if s.dock.slots.len() == expected_count
                && s.dock
                    .slots
                    .iter()
                    .all(|r| r.status == DockSlotStatusDto::Attached)
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        panic!("Timed out waiting for {expected_count} slots to dock");
    }

    fn shutdown_and_join(mut self) -> Duration {
        let t0 = Instant::now();
        self.shutdown.trigger();
        self.cmd_tx.take();
        let _ = self.join.take().unwrap().join().unwrap();
        if let Some(tx) = self.finish_tx.take() {
            let _ = tx.send(());
        }
        if let Some(nh) = self.native_join.take() {
            nh.join().expect("zoneflow-native thread panicked");
        }
        t0.elapsed()
    }
}

impl Drop for BenchWorker {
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

fn slot_for(
    id: &str,
    side: DockSide,
    size_px: f32,
    exe: &str,
    title: &str,
    cls: &str,
) -> DockSlotConfig {
    DockSlotConfig {
        id: id.into(),
        name: id.into(),
        enabled: true,
        side,
        size_value: size_px,
        size_unit: DockSizeUnit::Px,
        min_size_px: 180,
        max_size_px: 600,
        reserve_space: true,
        auto_reattach: true,
        target: DockTargetSpec {
            exe_path: exe.into(),
            title_contains: Some(title.into()),
            class_name: Some(cls.into()),
            launch_mode: LaunchMode::Attach,
            ..DockTargetSpec::default()
        },
        ..DockSlotConfig::default()
    }
}

/// Benchmarks 1–4: Pure layout solver, `win_event_proc` fast path, untracked drain, and coalescing.
#[test]
#[ignore]
fn bench_01_to_04_microbenchmarks_and_coalescing() {
    println!(
        "\n{:<48} | {:>10} | {:>10} | {:>10} | {:<22} | RESULT",
        "METRIC", "p50", "p95", "p99", "TARGET"
    );
    println!("{}", "-".repeat(120));

    // 1. effective_work_area() + solve_dock_layout() (8 slots): 1,000 warmup / 10,000 samples -> < 5 us p50
    let raw = Rect {
        x: 0,
        y: 0,
        w: 2560,
        h: 1440,
    };
    let slots: Vec<DockLayoutRequest> = (0..8)
        .map(|i| DockLayoutRequest {
            slot_id: format!("s{i}"),
            side: match i % 4 {
                0 => DockSide::Left,
                1 => DockSide::Right,
                2 => DockSide::Top,
                _ => DockSide::Bottom,
            },
            requested_px: 160,
            min_px: 120,
            max_px: 400,
            gap_px: 4,
            reserve_space: i < 4,
            is_percent: false,
            allow_min_size_expand: true,
        })
        .collect();
    let reservations: Vec<DockReservation> = (0..4)
        .map(|i| DockReservation {
            side: match i % 4 {
                0 => DockSide::Left,
                1 => DockSide::Right,
                2 => DockSide::Top,
                _ => DockSide::Bottom,
            },
            extent_px: 164,
        })
        .collect();

    for _ in 0..1_000 {
        let _ = effective_work_area(raw, &reservations);
        let _ = solve_dock_layout(raw, &slots, &[]);
    }
    let mut samples = Vec::with_capacity(10_000);
    for _ in 0..10_000 {
        let t0 = Instant::now();
        let _ = std::hint::black_box(effective_work_area(raw, &reservations));
        let _ = std::hint::black_box(solve_dock_layout(raw, &slots, &[]));
        samples.push(t0.elapsed());
    }
    samples.sort_unstable();
    let p50 = percentile_dur(&samples, 0.50);
    let p95 = percentile_dur(&samples, 0.95);
    let p99 = percentile_dur(&samples, 0.99);
    let pass1 = p50 < Duration::from_micros(5);
    print_bench_row(
        "effective_work_area + solve_dock_layout (8)",
        &format!("{:.2} us", p50.as_secs_f64() * 1e6),
        &format!("{:.2} us", p95.as_secs_f64() * 1e6),
        &format!("{:.2} us", p99.as_secs_f64() * 1e6),
        "< 5 us p50",
        pass1,
    );
    assert!(pass1, "Layout solver p50 exceeded 5 us: {p50:?}");

    // 2. win_event_proc store-only fast path: 1,000 warmup / 10,000 samples -> < 1 us p50
    let empty_tracked: HashMap<isize, u64> = HashMap::new();
    bench_set_tracked_hwnds(&empty_tracked);
    bench_clear_pending_geometry();
    for _ in 0..1_000 {
        bench_invoke_win_event_locationchange(0x1234);
    }
    samples.clear();
    for _ in 0..10_000 {
        let t0 = Instant::now();
        bench_invoke_win_event_locationchange(0x1234);
        samples.push(t0.elapsed());
    }
    samples.sort_unstable();
    let p50 = percentile_dur(&samples, 0.50);
    let p95 = percentile_dur(&samples, 0.95);
    let p99 = percentile_dur(&samples, 0.99);
    let pass2 = p50 < Duration::from_micros(1);
    print_bench_row(
        "win_event_proc store-only fast path",
        &format!("{:.3} us", p50.as_secs_f64() * 1e6),
        &format!("{:.3} us", p95.as_secs_f64() * 1e6),
        &format!("{:.3} us", p99.as_secs_f64() * 1e6),
        "< 1 us p50",
        pass2,
    );
    assert!(pass2, "win_event_proc fast path p50 exceeded 1 us: {p50:?}");

    // 3. Untracked LOCATIONCHANGE drain (1,000 events): 100 warmup / 1,000 bursts -> < 200 us p50, 0 cmds
    for _ in 0..100 {
        assert_eq!(bench_drain_location_burst(&empty_tracked, 0x9999, 1_000), 0);
    }
    let mut burst_samples = Vec::with_capacity(1_000);
    let mut untracked_cmds = 0usize;
    for _ in 0..1_000 {
        let t0 = Instant::now();
        untracked_cmds += bench_drain_location_burst(&empty_tracked, 0x9999, 1_000);
        burst_samples.push(t0.elapsed());
    }
    burst_samples.sort_unstable();
    let p50 = percentile_dur(&burst_samples, 0.50);
    let p95 = percentile_dur(&burst_samples, 0.95);
    let p99 = percentile_dur(&burst_samples, 0.99);
    let pass3 = p50 < Duration::from_micros(200) && untracked_cmds == 0;
    print_bench_row(
        "Untracked LOCATIONCHANGE drain (1,000 ev)",
        &format!("{:.2} us", p50.as_secs_f64() * 1e6),
        &format!("{:.2} us", p95.as_secs_f64() * 1e6),
        &format!("{:.2} us", p99.as_secs_f64() * 1e6),
        "< 200 us p50, 0 cmds",
        pass3,
    );
    assert!(
        pass3,
        "Untracked drain failed: p50={p50:?} cmds={untracked_cmds}"
    );

    // 4. Tracked LOCATIONCHANGE coalescing (500 events, 1 HWND): 100 warmup / 1,000 bursts -> 1 cmd (>= 99% coalesced)
    let mut tracked_one = HashMap::new();
    tracked_one.insert(0x4242, 1);
    for _ in 0..100 {
        assert_eq!(bench_drain_location_burst(&tracked_one, 0x4242, 500), 1);
    }
    burst_samples.clear();
    let mut max_cmds = 0usize;
    for _ in 0..1_000 {
        let t0 = Instant::now();
        let cmds = bench_drain_location_burst(&tracked_one, 0x4242, 500);
        burst_samples.push(t0.elapsed());
        max_cmds = max_cmds.max(cmds);
    }
    burst_samples.sort_unstable();
    let p50 = percentile_dur(&burst_samples, 0.50);
    let p95 = percentile_dur(&burst_samples, 0.95);
    let p99 = percentile_dur(&burst_samples, 0.99);
    let pass4 = max_cmds == 1;
    print_bench_row(
        "Tracked LOCATIONCHANGE coalescing (500->1)",
        &format!("{:.2} us", p50.as_secs_f64() * 1e6),
        &format!("{:.2} us", p95.as_secs_f64() * 1e6),
        &format!("{:.2} us", p99.as_secs_f64() * 1e6),
        "1 cmd (>=99% coal.)",
        pass4,
    );
    assert!(
        pass4,
        "Expected 1 coalesced command per 500-event burst; got max={max_cmds}"
    );
}

/// Benchmarks 5 & 8: Worker command latency (active + hung) & bounded shutdown (5 trials).
#[test]
#[ignore]
fn bench_05_and_08_worker_latency_and_bounded_shutdown() {
    ensure_bench_pmv2();
    let wa = work_area();
    assert!(wa.w >= 1024 && wa.h >= 768);
    let exe = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    // Benchmark 5: Worker command latency (active docks & hung target)
    let temp = TempBenchDir::new("latency");
    let mut guard = BenchFixtureGuard::new();
    let _f1 = guard.spawn("ZF-Bench-Lat-1", "ZFBenchLat1", false);
    let f2 = guard.spawn("ZF-Bench-Lat-2", "ZFBenchLat2", true);

    let mut cfg = default_config();
    cfg.dock = DockConfig {
        enabled: true,
        restore_on_exit: true,
        slots: vec![
            slot_for(
                "l1",
                DockSide::Left,
                280.0,
                &exe,
                "ZF-Bench-Lat-1",
                "ZFBenchLat1",
            ),
            slot_for(
                "r1",
                DockSide::Right,
                280.0,
                &exe,
                "ZF-Bench-Lat-2",
                "ZFBenchLat2",
            ),
        ],
        ..DockConfig::default()
    };
    let worker = BenchWorker::spawn(cfg, temp.config_path());
    worker.send(CommandPayload::DockApply).unwrap();
    worker.wait_docked(2, Duration::from_secs(4));

    for _ in 0..20 {
        let _ = worker.send(CommandPayload::StateGet).unwrap();
    }
    let mut lat_active = Vec::with_capacity(200);
    for _ in 0..200 {
        let t0 = Instant::now();
        let _ = worker.send(CommandPayload::StateGet).unwrap();
        lat_active.push(t0.elapsed());
    }
    lat_active.sort_unstable();
    let a_p50 = percentile_dur(&lat_active, 0.50);
    let a_p95 = percentile_dur(&lat_active, 0.95);
    let a_p99 = percentile_dur(&lat_active, 0.99);
    let pass5a = a_p50 <= Duration::from_micros(500) && a_p99 <= Duration::from_millis(5);
    print_bench_row(
        "Worker cmd latency (2 active docks)",
        &format!("{:.3} ms", a_p50.as_secs_f64() * 1e3),
        &format!("{:.3} ms", a_p95.as_secs_f64() * 1e3),
        &format!("{:.3} ms", a_p99.as_secs_f64() * 1e3),
        "p50<=0.5ms p99<=5ms",
        pass5a,
    );

    // Freeze f2 and measure hung-target command latency.
    guard.fixtures[f2].freeze();
    std::thread::sleep(Duration::from_millis(60));
    for _ in 0..20 {
        let _ = worker.send(CommandPayload::StateGet).unwrap();
    }
    let mut lat_hung = Vec::with_capacity(200);
    for _ in 0..200 {
        let t0 = Instant::now();
        let _ = worker.send(CommandPayload::StateGet).unwrap();
        lat_hung.push(t0.elapsed());
    }
    lat_hung.sort_unstable();
    let h_p50 = percentile_dur(&lat_hung, 0.50);
    let h_p95 = percentile_dur(&lat_hung, 0.95);
    let h_p99 = percentile_dur(&lat_hung, 0.99);
    let pass5b = h_p99 <= Duration::from_millis(10);
    print_bench_row(
        "Worker cmd latency (with hung dock target)",
        &format!("{:.3} ms", h_p50.as_secs_f64() * 1e3),
        &format!("{:.3} ms", h_p95.as_secs_f64() * 1e3),
        &format!("{:.3} ms", h_p99.as_secs_f64() * 1e3),
        "p99 <= 10 ms",
        pass5b,
    );
    let _ = worker.shutdown_and_join();
    drop(guard);
    assert!(
        pass5a,
        "Active worker latency failed: p50={a_p50:?} p99={a_p99:?}"
    );
    assert!(pass5b, "Hung worker latency failed: p99={h_p99:?}");

    // Benchmark 8: Bounded shutdown (2 active + 1 hung), 5 consecutive trials -> <= 1,500 ms max
    let mut shutdown_trials = Vec::with_capacity(5);
    for trial in 0..5 {
        let tdir = TempBenchDir::new(&format!("shut-{trial}"));
        let mut g = BenchFixtureGuard::new();
        let _a = g.spawn(
            &format!("ZF-Shut-A-{trial}"),
            &format!("ZFShutA{trial}"),
            false,
        );
        let _b = g.spawn(
            &format!("ZF-Shut-B-{trial}"),
            &format!("ZFShutB{trial}"),
            false,
        );
        let c = g.spawn(
            &format!("ZF-Shut-C-{trial}"),
            &format!("ZFShutC{trial}"),
            true,
        );
        let mut c_cfg = default_config();
        c_cfg.dock = DockConfig {
            enabled: true,
            restore_on_exit: true,
            slots: vec![
                slot_for(
                    "sa",
                    DockSide::Left,
                    240.0,
                    &exe,
                    &format!("ZF-Shut-A-{trial}"),
                    &format!("ZFShutA{trial}"),
                ),
                slot_for(
                    "sb",
                    DockSide::Right,
                    240.0,
                    &exe,
                    &format!("ZF-Shut-B-{trial}"),
                    &format!("ZFShutB{trial}"),
                ),
                slot_for(
                    "sc",
                    DockSide::Bottom,
                    180.0,
                    &exe,
                    &format!("ZF-Shut-C-{trial}"),
                    &format!("ZFShutC{trial}"),
                ),
            ],
            ..DockConfig::default()
        };
        let w = BenchWorker::spawn(c_cfg, tdir.config_path());
        w.send(CommandPayload::DockApply).unwrap();
        w.wait_docked(3, Duration::from_secs(4));
        g.fixtures[c].freeze();
        std::thread::sleep(Duration::from_millis(60));
        let elapsed = w.shutdown_and_join();
        shutdown_trials.push(elapsed);
        drop(g);
    }
    shutdown_trials.sort_unstable();
    let s_p50 = percentile_dur(&shutdown_trials, 0.50);
    let s_max = *shutdown_trials.last().unwrap();
    let pass8 = s_max <= Duration::from_millis(1500);
    print_bench_row(
        "Bounded shutdown (2 active + 1 hung, 5x)",
        &format!("{:.1} ms", s_p50.as_secs_f64() * 1e3),
        &format!("{:.1} ms", s_max.as_secs_f64() * 1e3),
        &format!("{:.1} ms", s_max.as_secs_f64() * 1e3),
        "<= 1,500 ms max",
        pass8,
    );
    assert!(pass8, "Bounded shutdown max exceeded 1,500 ms: {s_max:?}");
}

/// Benchmarks 6 & 7: Idle CPU (60 s GetProcessTimes, 0 verify wakeups) & Working-set RSS delta.
#[test]
#[ignore]
fn bench_06_and_07_idle_cpu_and_rss_delta() {
    ensure_bench_pmv2();
    let wa = work_area();
    assert!(wa.w >= 1024 && wa.h >= 768);
    let logical_cpus = std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0);
    let exe = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    // --- Disabled phase: 5 s settle + 60 s idle CPU + 3 memory snapshots @ 20 s ---
    let temp_dis = TempBenchDir::new("idle-dis");
    let mut cfg_dis = default_config();
    cfg_dis.dock.enabled = false;
    let w_dis = BenchWorker::spawn(cfg_dis, temp_dis.config_path());
    std::thread::sleep(Duration::from_secs(5));
    let (priv_before_dis, ws_before_dis) = process_memory_bytes();
    bench_reset_verify_wakeups();
    let cpu0 = process_cpu_time_100ns();
    let wall0 = Instant::now();
    let mut priv_dis_deltas = Vec::with_capacity(3);
    let mut ws_dis_deltas = Vec::with_capacity(3);
    for _ in 0..3 {
        std::thread::sleep(Duration::from_secs(20));
        let (cur_priv, cur_ws) = process_memory_bytes();
        priv_dis_deltas.push(cur_priv.saturating_sub(priv_before_dis));
        ws_dis_deltas.push(cur_ws.saturating_sub(ws_before_dis));
    }
    let wall_ns = wall0.elapsed().as_nanos() as f64;
    let cpu_ns = (process_cpu_time_100ns() - cpu0) as f64 * 100.0;
    let cpu_pct_dis = (cpu_ns / (wall_ns * logical_cpus)) * 100.0;
    let wakeups_dis = bench_verify_wakeups();
    let _ = w_dis.shutdown_and_join();

    priv_dis_deltas.sort_unstable();
    ws_dis_deltas.sort_unstable();
    let priv_dis_med = priv_dis_deltas[1];
    let ws_dis_med = ws_dis_deltas[1];
    let pass6a = cpu_pct_dis <= 0.05 && wakeups_dis == 0;
    let pass7a = priv_dis_med <= 256 * 1024;
    print_bench_row(
        "Idle CPU (60s, docks disabled)",
        &format!("{cpu_pct_dis:.4}%"),
        &format!("w={wakeups_dis}"),
        &format!("{cpu_pct_dis:.4}%"),
        "<=0.05%, 0 wakeups",
        pass6a,
    );
    print_bench_row(
        "PrivateUsage delta (disabled, med3 | WS logged)",
        &format!("{:.1} KiB", priv_dis_med as f64 / 1024.0),
        &format!("WS:{:.1}K", ws_dis_med as f64 / 1024.0),
        &format!("{:.1} KiB", priv_dis_deltas[2] as f64 / 1024.0),
        "<= +256 KiB Private",
        pass7a,
    );

    // --- 2 settled docks Idle CPU (5 s settle + 60 s continuous) ---
    let temp_2 = TempBenchDir::new("idle-2");
    let mut g2 = BenchFixtureGuard::new();
    let _a = g2.spawn("ZF-Idle-1", "ZFIdle1", false);
    let _b = g2.spawn("ZF-Idle-2", "ZFIdle2", false);
    let mut cfg_2 = default_config();
    cfg_2.dock = DockConfig {
        enabled: true,
        restore_on_exit: true,
        slots: vec![
            slot_for("i1", DockSide::Left, 260.0, &exe, "ZF-Idle-1", "ZFIdle1"),
            slot_for("i2", DockSide::Right, 260.0, &exe, "ZF-Idle-2", "ZFIdle2"),
        ],
        ..DockConfig::default()
    };
    let w_2 = BenchWorker::spawn(cfg_2, temp_2.config_path());
    w_2.send(CommandPayload::DockApply).unwrap();
    w_2.wait_docked(2, Duration::from_secs(4));
    std::thread::sleep(Duration::from_secs(5));
    bench_reset_verify_wakeups();
    let cpu0 = process_cpu_time_100ns();
    let wall0 = Instant::now();
    std::thread::sleep(Duration::from_secs(60));
    let wall_ns = wall0.elapsed().as_nanos() as f64;
    let cpu_ns = (process_cpu_time_100ns() - cpu0) as f64 * 100.0;
    let cpu_pct_2 = (cpu_ns / (wall_ns * logical_cpus)) * 100.0;
    let wakeups_2 = bench_verify_wakeups();
    let _ = w_2.shutdown_and_join();
    drop(g2);

    let pass6b = cpu_pct_2 <= 0.10 && wakeups_2 == 0;
    print_bench_row(
        "Idle CPU (60s, 2 settled docks)",
        &format!("{cpu_pct_2:.4}%"),
        &format!("w={wakeups_2}"),
        &format!("{cpu_pct_2:.4}%"),
        "<=0.10%, 0 wakeups",
        pass6b,
    );

    // --- 4 active docks memory delta (baseline before enabling, 5 s settle + 3 snapshots @ 20 s) ---
    let temp_4 = TempBenchDir::new("rss-4");
    let mut g4 = BenchFixtureGuard::new();
    let _f1 = g4.spawn("ZF-RSS-1", "ZFRss1", false);
    let _f2 = g4.spawn("ZF-RSS-2", "ZFRss2", false);
    let _f3 = g4.spawn("ZF-RSS-3", "ZFRss3", false);
    let _f4 = g4.spawn("ZF-RSS-4", "ZFRss4", false);
    let mut cfg_4 = default_config();
    cfg_4.dock = DockConfig {
        enabled: true,
        restore_on_exit: true,
        slots: vec![
            slot_for("r1", DockSide::Left, 220.0, &exe, "ZF-RSS-1", "ZFRss1"),
            slot_for("r2", DockSide::Right, 220.0, &exe, "ZF-RSS-2", "ZFRss2"),
            slot_for("r3", DockSide::Top, 180.0, &exe, "ZF-RSS-3", "ZFRss3"),
            slot_for("r4", DockSide::Bottom, 180.0, &exe, "ZF-RSS-4", "ZFRss4"),
        ],
        ..DockConfig::default()
    };
    let w_4 = BenchWorker::spawn(cfg_4, temp_4.config_path());
    w_4.send(CommandPayload::DockApply).unwrap();
    w_4.wait_docked(4, Duration::from_secs(5));
    std::thread::sleep(Duration::from_secs(5));
    let (priv_before_4, ws_before_4) = process_memory_bytes();
    let mut priv_4_deltas = Vec::with_capacity(3);
    let mut ws_4_deltas = Vec::with_capacity(3);
    for _ in 0..3 {
        std::thread::sleep(Duration::from_secs(20));
        let (cur_priv, cur_ws) = process_memory_bytes();
        priv_4_deltas.push(cur_priv.saturating_sub(priv_before_4));
        ws_4_deltas.push(cur_ws.saturating_sub(ws_before_4));
    }
    let _ = w_4.shutdown_and_join();
    drop(g4);

    priv_4_deltas.sort_unstable();
    ws_4_deltas.sort_unstable();
    let priv_4_med = priv_4_deltas[1];
    let ws_4_med = ws_4_deltas[1];
    let pass7b = priv_4_med <= 2 * 1024 * 1024;
    print_bench_row(
        "PrivateUsage delta (4 ScreenEdge, med3 | WS)",
        &format!("{:.1} KiB", priv_4_med as f64 / 1024.0),
        &format!("WS:{:.1}K", ws_4_med as f64 / 1024.0),
        &format!("{:.1} KiB", priv_4_deltas[2] as f64 / 1024.0),
        "<= +2 MiB Private",
        pass7b,
    );

    assert!(
        pass6a,
        "Disabled idle CPU failed: {cpu_pct_dis:.4}%, wakeups={wakeups_dis}"
    );
    assert!(
        pass6b,
        "2-dock idle CPU failed: {cpu_pct_2:.4}%, wakeups={wakeups_2}"
    );
    assert!(
        pass7a,
        "Disabled PrivateUsage delta exceeded 256 KiB: {priv_dis_med} bytes (WS={ws_dis_med})"
    );
    assert!(
        pass7b,
        "4-dock PrivateUsage delta exceeded 2 MiB: {priv_4_med} bytes (WS={ws_4_med})"
    );
}

/* ===================== Stage 2 Benchmarks (M3-C, Plan §8 item 9) ==================== */

/// Stage 2 microbenchmarks:
/// (a) 8-slot relative + MakeRoom solver (< 5 us p50)
/// (b) Untracked EVENT_OBJECT_HIDE in win_event_proc fast path (< 1 us p50)
#[test]
#[ignore]
fn bench_09_stage2_relative_solver_and_hide_fast_path() {
    let env = RelativeSolveEnv {
        monitors: vec![MonitorInfo {
            display_name: "\\\\.\\DISPLAY1".into(),
            monitor_rect: Rect {
                x: 0,
                y: 0,
                w: 3840,
                h: 2160,
            },
            work_area: Rect {
                x: 0,
                y: 0,
                w: 3840,
                h: 2112,
            },
            is_primary: true,
        }],
        primary_effective_work_area: Some(Rect {
            x: 0,
            y: 0,
            w: 3840,
            h: 2112,
        }),
        occupied_regions: Vec::new(),
    };

    let mr_group = MakeRoomGroupInput {
        anchor_id: "mr_a".into(),
        accepted_envelope: Rect {
            x: 100,
            y: 100,
            w: 1800,
            h: 1200,
        },
        split_precedence: MakeRoomSplitPrecedence::TopBottomFirst,
        min_target_width_px: 480,
        min_target_height_px: 320,
        companions: vec![
            MakeRoomCompanionInput {
                slot_id: "mr_t".into(),
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Top,
                    relation: EdgeRelation::Inside,
                    thickness: DockLength::Px(140),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Center,
                    along_offset: DockOffset::Px(0),
                    gap: DockLength::Px(4),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 120,
                min_height_px: 120,
            },
            MakeRoomCompanionInput {
                slot_id: "mr_b".into(),
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Bottom,
                    relation: EdgeRelation::Inside,
                    thickness: DockLength::Px(140),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Center,
                    along_offset: DockOffset::Px(0),
                    gap: DockLength::Px(4),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 120,
                min_height_px: 120,
            },
            MakeRoomCompanionInput {
                slot_id: "mr_l".into(),
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Left,
                    relation: EdgeRelation::Inside,
                    thickness: DockLength::Px(220),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Center,
                    along_offset: DockOffset::Px(0),
                    gap: DockLength::Px(4),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 120,
                min_height_px: 120,
            },
            MakeRoomCompanionInput {
                slot_id: "mr_r".into(),
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Right,
                    relation: EdgeRelation::Inside,
                    thickness: DockLength::Px(220),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Center,
                    along_offset: DockOffset::Px(0),
                    gap: DockLength::Px(4),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 120,
                min_height_px: 120,
            },
        ],
    };

    let obs_anchor = Rect {
        x: 2200,
        y: 300,
        w: 900,
        h: 700,
    };
    let rel_slots: Vec<RelativeSlotInput> = [
        ("obs_l", DockSide::Left, 200),
        ("obs_r", DockSide::Right, 200),
        ("obs_t", DockSide::Top, 160),
        ("obs_b", DockSide::Bottom, 160),
    ]
    .into_iter()
    .map(|(id, side, thickness)| RelativeSlotInput {
        slot_id: id.into(),
        anchor: ResolvedAnchorKind::AppObserve {
            anchor_id: "obs_a".into(),
            anchor_rect: obs_anchor,
        },
        geometry: RelativeGeometry::Edge {
            side,
            relation: EdgeRelation::Outside,
            thickness: DockLength::Px(thickness),
            span: EdgeSpan::Stretch,
            alignment: EdgeAlignment::Center,
            along_offset: DockOffset::Px(0),
            gap: DockLength::Px(4),
        },
        destination: RelativeDestination::AnchorMonitor,
        min_width_px: 120,
        min_height_px: 120,
    })
    .collect();

    for _ in 0..1_000 {
        let _ = solve_make_room_group(&mr_group, &env).expect("MakeRoom warmup");
        for s in &rel_slots {
            let _ = solve_relative_slot(s, &env).expect("Relative warmup");
        }
    }
    let mut samples = Vec::with_capacity(10_000);
    for _ in 0..10_000 {
        let t0 = Instant::now();
        let _ = std::hint::black_box(solve_make_room_group(&mr_group, &env).unwrap());
        for s in &rel_slots {
            let _ = std::hint::black_box(solve_relative_slot(s, &env).unwrap());
        }
        samples.push(t0.elapsed());
    }
    samples.sort_unstable();
    let p50 = percentile_dur(&samples, 0.50);
    let p95 = percentile_dur(&samples, 0.95);
    let p99 = percentile_dur(&samples, 0.99);
    let pass_solver = p50 < Duration::from_micros(5);
    print_bench_row(
        "Stage 2 solver: 4 MakeRoom + 4 Relative (8)",
        &format!("{:.2} us", p50.as_secs_f64() * 1e6),
        &format!("{:.2} us", p95.as_secs_f64() * 1e6),
        &format!("{:.2} us", p99.as_secs_f64() * 1e6),
        "< 5 us p50",
        pass_solver,
    );
    assert!(
        pass_solver,
        "Stage 2 8-slot relative + MakeRoom solver p50 exceeded 5 us: {p50:?}"
    );

    // (b) Untracked EVENT_OBJECT_HIDE in win_event_proc store-only fast path (< 1 us p50).
    let empty_tracked: HashMap<isize, u64> = HashMap::new();
    bench_set_tracked_hwnds(&empty_tracked);
    bench_clear_pending_lifecycle();
    for _ in 0..1_000 {
        bench_invoke_win_event_hide(0x1234);
    }
    samples.clear();
    for _ in 0..10_000 {
        let t0 = Instant::now();
        bench_invoke_win_event_hide(0x1234);
        samples.push(t0.elapsed());
    }
    samples.sort_unstable();
    let p50 = percentile_dur(&samples, 0.50);
    let p95 = percentile_dur(&samples, 0.95);
    let p99 = percentile_dur(&samples, 0.99);
    let pass_hide = p50 < Duration::from_micros(1);
    print_bench_row(
        "Stage 2 win_event_proc untracked HIDE fast path",
        &format!("{:.3} us", p50.as_secs_f64() * 1e6),
        &format!("{:.3} us", p95.as_secs_f64() * 1e6),
        &format!("{:.3} us", p99.as_secs_f64() * 1e6),
        "< 1 us p50",
        pass_hide,
    );
    assert!(
        pass_hide,
        "Untracked EVENT_OBJECT_HIDE fast path p50 exceeded 1 us: {p50:?}"
    );
}

#[allow(clippy::too_many_arguments)]
fn stage2_rel_slot(
    id: &str,
    anchor: DockAnchorRef,
    side: DockSide,
    relation: EdgeRelation,
    thickness_px: i32,
    exe: &str,
    title: &str,
    cls: &str,
) -> DockSlotConfig {
    DockSlotConfig {
        id: id.into(),
        name: id.into(),
        enabled: true,
        reserve_space: false,
        auto_reattach: true,
        target: DockTargetSpec {
            exe_path: exe.into(),
            title_contains: Some(title.into()),
            class_name: Some(cls.into()),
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
            hide_with_target: false,
            on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    }
}

/// Stage 2 live idle CPU (60s, <= 0.10%, 0 wakeups) & PrivateUsage (<= +2 MiB, WS logged)
/// with 4 active relative docks (2 anchors: 1 Observe + 1 MakeRoom, 2 companions each).
#[test]
#[ignore]
fn bench_10_stage2_relative_idle_cpu_and_memory() {
    ensure_bench_pmv2();
    let wa = work_area();
    assert!(wa.w >= 1024 && wa.h >= 768);
    let logical_cpus = std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0);
    let exe = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let obs_rect = Rect {
        x: wa.x + 240,
        y: wa.y + 40,
        w: 440,
        h: 300,
    };
    let mr_w = (wa.w - 160).clamp(760, 1040);
    let mr_h = (wa.h / 2).clamp(320, 420);
    let mr_rect = Rect {
        x: wa.x + (wa.w - mr_w) / 2,
        y: wa.y + wa.h - mr_h - 40,
        w: mr_w,
        h: mr_h,
    };

    let temp = TempBenchDir::new("s2-rel-idle");
    let mut guard = BenchFixtureGuard::new();
    let _obs_a = guard.spawn_at("ZF-B-S2-ObsA", "ZFBS2ObsA", Some(obs_rect), false);
    let _obs_c1 = guard.spawn("ZF-B-S2-ObsC1", "ZFBS2ObsC1", false);
    let _obs_c2 = guard.spawn("ZF-B-S2-ObsC2", "ZFBS2ObsC2", false);
    let _mr_a = guard.spawn_at("ZF-B-S2-MrA", "ZFBS2MrA", Some(mr_rect), false);
    let _mr_c1 = guard.spawn("ZF-B-S2-MrC1", "ZFBS2MrC1", false);
    let _mr_c2 = guard.spawn("ZF-B-S2-MrC2", "ZFBS2MrC2", false);

    let mut cfg = default_config();
    cfg.dock = DockConfig {
        enabled: true,
        restore_on_exit: true,
        app_anchors: vec![
            AppAnchorConfig {
                id: "obs_a".into(),
                name: "Bench Observe Anchor".into(),
                matcher: DockAnchorTargetSpec {
                    exe_path: exe.clone(),
                    title_contains: Some("ZF-B-S2-ObsA".into()),
                    class_name: Some("ZFBS2ObsA".into()),
                },
                mode: AppAnchorMode::Observe,
                split_precedence: MakeRoomSplitPrecedence::TopBottomFirst,
                min_target_width_px: 360,
                min_target_height_px: 240,
            },
            AppAnchorConfig {
                id: "mr_a".into(),
                name: "Bench MakeRoom Anchor".into(),
                matcher: DockAnchorTargetSpec {
                    exe_path: exe.clone(),
                    title_contains: Some("ZF-B-S2-MrA".into()),
                    class_name: Some("ZFBS2MrA".into()),
                },
                mode: AppAnchorMode::MakeRoom,
                split_precedence: MakeRoomSplitPrecedence::TopBottomFirst,
                min_target_width_px: 360,
                min_target_height_px: 240,
            },
        ],
        slots: vec![
            stage2_rel_slot(
                "s2_o1",
                DockAnchorRef::App {
                    anchor_id: "obs_a".into(),
                },
                DockSide::Left,
                EdgeRelation::Outside,
                180,
                &exe,
                "ZF-B-S2-ObsC1",
                "ZFBS2ObsC1",
            ),
            stage2_rel_slot(
                "s2_o2",
                DockAnchorRef::App {
                    anchor_id: "obs_a".into(),
                },
                DockSide::Right,
                EdgeRelation::Outside,
                180,
                &exe,
                "ZF-B-S2-ObsC2",
                "ZFBS2ObsC2",
            ),
            stage2_rel_slot(
                "s2_m1",
                DockAnchorRef::App {
                    anchor_id: "mr_a".into(),
                },
                DockSide::Left,
                EdgeRelation::Inside,
                180,
                &exe,
                "ZF-B-S2-MrC1",
                "ZFBS2MrC1",
            ),
            stage2_rel_slot(
                "s2_m2",
                DockAnchorRef::App {
                    anchor_id: "mr_a".into(),
                },
                DockSide::Right,
                EdgeRelation::Inside,
                180,
                &exe,
                "ZF-B-S2-MrC2",
                "ZFBS2MrC2",
            ),
        ],
        ..DockConfig::default()
    };

    let worker = BenchWorker::spawn(cfg, temp.config_path());
    worker.send(CommandPayload::DockApply).unwrap();

    // Wait until all 4 relative slots attach, both anchors bind, AND topology_settling == false
    // (strictly past the 300 ms topology debounce before starting measurement).
    let settle_deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let s = worker.state();
        let all_anchors = s.dock.anchors.len() == 2
            && s.dock
                .anchors
                .iter()
                .all(|a| a.status == DockAnchorStatusDto::Bound);
        let all_slots = s.dock.slots.len() == 4
            && s.dock
                .slots
                .iter()
                .all(|r| r.status == DockSlotStatusDto::Attached);
        if all_anchors && all_slots && !s.dock.topology_settling {
            break;
        }
        assert!(
            Instant::now() < settle_deadline,
            "Timed out waiting for 4 active relative docks to settle; anchors={:?} slots={:?} settling={}",
            s.dock.anchors,
            s.dock.slots,
            s.dock.topology_settling
        );
        std::thread::sleep(Duration::from_millis(40));
    }

    // Extra 5 s settle beat past 300 ms topology debounce before opening the 60 s measurement window.
    std::thread::sleep(Duration::from_secs(5));
    let (priv_before, ws_before) = process_memory_bytes();
    bench_reset_verify_wakeups();
    let cpu0 = process_cpu_time_100ns();
    let wall0 = Instant::now();
    let mut priv_deltas = Vec::with_capacity(3);
    let mut ws_deltas = Vec::with_capacity(3);
    for _ in 0..3 {
        std::thread::sleep(Duration::from_secs(20));
        let (cur_priv, cur_ws) = process_memory_bytes();
        priv_deltas.push(cur_priv.saturating_sub(priv_before));
        ws_deltas.push(cur_ws.saturating_sub(ws_before));
    }
    let wall_ns = wall0.elapsed().as_nanos() as f64;
    let cpu_ns = (process_cpu_time_100ns() - cpu0) as f64 * 100.0;
    let cpu_pct = (cpu_ns / (wall_ns * logical_cpus)) * 100.0;
    let wakeups = bench_verify_wakeups();
    let _ = worker.shutdown_and_join();
    drop(guard);

    priv_deltas.sort_unstable();
    ws_deltas.sort_unstable();
    let priv_med = priv_deltas[1];
    let ws_med = ws_deltas[1];
    let pass_cpu = cpu_pct <= 0.10 && wakeups == 0;
    let pass_mem = priv_med <= 2 * 1024 * 1024;

    print_bench_row(
        "Stage 2 Idle CPU (60s, 4 active relative docks)",
        &format!("{cpu_pct:.4}%"),
        &format!("w={wakeups}"),
        &format!("{cpu_pct:.4}%"),
        "<=0.10%, 0 wakeups",
        pass_cpu,
    );
    print_bench_row(
        "Stage 2 PrivateUsage (4 relative, med3 | WS)",
        &format!("{:.1} KiB", priv_med as f64 / 1024.0),
        &format!("WS:{:.1}K", ws_med as f64 / 1024.0),
        &format!("{:.1} KiB", priv_deltas[2] as f64 / 1024.0),
        "<= +2 MiB Private",
        pass_mem,
    );

    assert!(
        pass_cpu,
        "Stage 2 4-relative-dock idle CPU failed: {cpu_pct:.4}%, wakeups={wakeups}"
    );
    assert!(
        pass_mem,
        "Stage 2 4-relative-dock PrivateUsage delta exceeded 2 MiB: {priv_med} bytes (WS={ws_med})"
    );
}
