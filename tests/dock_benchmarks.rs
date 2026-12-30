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
    default_config, DockConfig, DockSizeUnit, DockSlotConfig, DockTargetSpec, LaunchMode,
};
use screenlayout::core::contracts::commands::{ApiError, Command, CommandPayload};
use screenlayout::core::contracts::dto::DockSlotStatusDto;
use screenlayout::core::contracts::ui::UiEvent;
use screenlayout::core::dock::{
    effective_work_area, solve_dock_layout, DockLayoutRequest, DockReservation, DockSide,
};
use screenlayout::core::engine_core::Rect;
use screenlayout::platform::native::{
    bench_clear_pending_geometry, bench_drain_location_burst,
    bench_invoke_win_event_locationchange, bench_set_tracked_hwnds, HwndSend, NativeLoop,
    NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle,
};
use screenlayout::platform::system::HotkeyFailures;
use screenlayout::platform::win32::work_area;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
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
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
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

fn working_set_bytes() -> usize {
    unsafe {
        let mut pmc = PROCESS_MEMORY_COUNTERS {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
        .expect("GetProcessMemoryInfo");
        pmc.WorkingSetSize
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

    let title = std::env::var("ZONEFLOW_FIXTURE_TITLE")
        .unwrap_or_else(|_| "ZoneFlow Bench Fixture".to_string());
    let class_name = std::env::var("ZONEFLOW_FIXTURE_CLASS")
        .unwrap_or_else(|_| "ZoneFlowBenchFixtureCls".to_string());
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
            240,
            140,
            600,
            440,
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
        if let Some(ref name) = freeze_name {
            cmd.env("ZONEFLOW_FIXTURE_FREEZE_EVENT", name);
        }

        let mut child = cmd.spawn().expect("spawn bench fixture");
        unsafe {
            AssignProcessToJobObject(self.job, HANDLE(child.as_raw_handle()))
                .expect("AssignProcessToJobObject");
        }

        let stdout = child.stdout.take().expect("stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let hwnd = loop {
            line.clear();
            let n = reader.read_line(&mut line).expect("read handshake");
            assert!(n > 0, "bench fixture exited prematurely");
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
    let wa = work_area();
    assert!(wa.w >= 1024 && wa.h >= 768);
    let logical_cpus = std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0);
    let exe = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    // --- Disabled phase: 5 s settle + 60 s idle CPU + 3 RSS snapshots @ 20 s ---
    let temp_dis = TempBenchDir::new("idle-dis");
    let rss_before_dis = working_set_bytes();
    let mut cfg_dis = default_config();
    cfg_dis.dock.enabled = false;
    let w_dis = BenchWorker::spawn(cfg_dis, temp_dis.config_path());
    std::thread::sleep(Duration::from_secs(5));
    bench_reset_verify_wakeups();
    let cpu0 = process_cpu_time_100ns();
    let wall0 = Instant::now();
    let mut rss_dis_deltas = Vec::with_capacity(3);
    for _ in 0..3 {
        std::thread::sleep(Duration::from_secs(20));
        let cur = working_set_bytes();
        rss_dis_deltas.push(cur.saturating_sub(rss_before_dis));
    }
    let wall_ns = wall0.elapsed().as_nanos() as f64;
    let cpu_ns = (process_cpu_time_100ns() - cpu0) as f64 * 100.0;
    let cpu_pct_dis = (cpu_ns / (wall_ns * logical_cpus)) * 100.0;
    let wakeups_dis = bench_verify_wakeups();
    let _ = w_dis.shutdown_and_join();

    rss_dis_deltas.sort_unstable();
    let rss_dis_med = rss_dis_deltas[1];
    let pass6a = cpu_pct_dis <= 0.05 && wakeups_dis == 0;
    let pass7a = rss_dis_med <= 256 * 1024;
    print_bench_row(
        "Idle CPU (60s, docks disabled)",
        &format!("{cpu_pct_dis:.4}%"),
        &format!("w={wakeups_dis}"),
        &format!("{cpu_pct_dis:.4}%"),
        "<=0.05%, 0 wakeups",
        pass6a,
    );
    print_bench_row(
        "RSS delta (docks disabled, median of 3)",
        &format!("{:.1} KiB", rss_dis_med as f64 / 1024.0),
        &format!("{:.1} KiB", rss_dis_deltas[2] as f64 / 1024.0),
        &format!("{:.1} KiB", rss_dis_deltas[2] as f64 / 1024.0),
        "<= +256 KiB",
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

    // --- 4 active docks RSS delta (baseline before enabling, 5 s settle + 3 snapshots @ 20 s) ---
    let temp_4 = TempBenchDir::new("rss-4");
    let mut g4 = BenchFixtureGuard::new();
    let _f1 = g4.spawn("ZF-RSS-1", "ZFRss1", false);
    let _f2 = g4.spawn("ZF-RSS-2", "ZFRss2", false);
    let _f3 = g4.spawn("ZF-RSS-3", "ZFRss3", false);
    let _f4 = g4.spawn("ZF-RSS-4", "ZFRss4", false);
    let rss_before_4 = working_set_bytes();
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
    let mut rss_4_deltas = Vec::with_capacity(3);
    for _ in 0..3 {
        std::thread::sleep(Duration::from_secs(20));
        let cur = working_set_bytes();
        rss_4_deltas.push(cur.saturating_sub(rss_before_4));
    }
    let _ = w_4.shutdown_and_join();
    drop(g4);

    rss_4_deltas.sort_unstable();
    let rss_4_med = rss_4_deltas[1];
    let pass7b = rss_4_med <= 2 * 1024 * 1024;
    print_bench_row(
        "RSS delta (4 active docks, median of 3)",
        &format!("{:.1} KiB", rss_4_med as f64 / 1024.0),
        &format!("{:.1} KiB", rss_4_deltas[2] as f64 / 1024.0),
        &format!("{:.1} KiB", rss_4_deltas[2] as f64 / 1024.0),
        "<= +2 MiB",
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
        "Disabled RSS delta exceeded 256 KiB: {rss_dis_med} bytes"
    );
    assert!(pass7b, "4-dock RSS delta exceeded 2 MiB: {rss_4_med} bytes");
}
