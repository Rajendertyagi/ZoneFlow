#![windows_subsystem = "windows"]

//! `zoneflow-gui` binary: GPUI owns the main thread, the Win32 native loop
//! (tray, hotkeys, overlay) runs on a dedicated thread, and the command
//! worker stays authoritative. There is no HTTP server in this binary.

use screenlayout::api;
use screenlayout::core::config;
use screenlayout::gui::{run_gui_application, GuiDeps};
use screenlayout::platform::host::{self, UiEvent};
use screenlayout::platform::native::{
    HwndSend, NativeLoop, NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle,
};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc as tokio_mpsc, watch};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::CreateEventW;

fn init_logging() {
    // GPUI logs through the `log` crate; bridge it into tracing first.
    let _ = tracing_log::LogTracer::init();
    let log_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("zoneflow.log")));
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_ansi(false)
        .with_writer(move || -> Box<dyn std::io::Write> {
            if let Some(ref p) = log_path {
                if let Ok(f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                {
                    return Box::new(f);
                }
            }
            Box::new(std::io::sink())
        })
        .finish();
    let _ = tracing::subscriber::set_global_default(subscriber);
}

/// Create the manual-reset shutdown event (same contract as the legacy
/// binary: created before the native thread, closed after all joins).
fn create_shutdown_event() -> Result<HANDLE, String> {
    // SAFETY: CreateEventW with no security attributes, manual-reset = true,
    // initial state = false, unnamed. Returns a valid handle or fails.
    unsafe { CreateEventW(None, true, false, None).map_err(|e| e.to_string()) }
}

fn main() {
    // Dispatch `--web-panel-host` child mode BEFORE `acquire_single_instance()` so
    // the supervised WebView2 host shares the single `screenlayout.exe` binary
    // without touching the main single-instance mutex, GPUI, tray, hotkeys, or
    // `zoneflow.log`. Zero new `unsafe` in `src/bin/screenlayout.rs`.
    if let Some(code) = screenlayout::platform::web_panel::maybe_run_host_process_from_env() {
        std::process::exit(code);
    }

    // Single instance first (before any thread spawn): a second instance
    // must never briefly create a tray icon or hotkeys.
    let _single = match host::acquire_single_instance() {
        Ok(guard) => guard,
        Err(host::SingleInstanceError::AlreadyRunning) => {
            // Forward-insurance for future GPUI (activate_window loses
            // its Alt-key simulation): grant the running instance
            // foreground rights before signalling it, best-effort.
            // Logging is initialized here (it normally runs after the
            // single-instance check) so a skipped grant lands in the log.
            init_logging();
            host::allow_running_instance_foreground();
            // Ask the running instance to show/focus its editor (Task
            // 4.4); only when nobody is listening (startup race or a very
            // old instance) fall back to the dialog. Exit code unchanged.
            if !host::signal_running_instance() {
                host::show_fatal("ZoneFlow", "ZoneFlow is already running.");
            }
            return;
        }
        Err(host::SingleInstanceError::Failed) => {
            host::show_fatal(
                "ZoneFlow — startup failed",
                "Could not create the single-instance mutex.",
            );
            std::process::exit(1);
        }
    };

    host::install_panic_hook();
    init_logging();

    // Ensure Per-Monitor V2 DPI awareness before creating any windows or
    // spawning worker/native/GPUI threads (prefers the embedded manifest,
    // falls back once to SetProcessDpiAwarenessContext if unmanifested).
    let startup_dpi = screenlayout::platform::win32::ensure_per_monitor_v2_awareness();
    if !startup_dpi.is_verified() {
        tracing::warn!(
            "startup process DPI awareness is not Per-Monitor V2; mixed-DPI relative operations will fail safely"
        );
    }
    // Second-instance show signal (Task 4.4): created before any thread
    // spawn so a racing second launch finds a listener as early as
    // possible. Ownership transfers to the native loop, whose `finish`
    // closes the handle (sole closer, like the shutdown event); the
    // guard is forgotten here so its Drop cannot double-close. Creation
    // failure only degrades to the dialog fallback — never fatal.
    let show_event = match host::create_show_event() {
        Ok(guard) => {
            let handle = guard.handle();
            std::mem::forget(guard);
            SharedEvent(handle)
        }
        Err(e) => {
            tracing::warn!(error = %e, "show-window event unavailable; second instances will show the dialog");
            SharedEvent(HANDLE::default())
        }
    };

    let cfg = config::load_config();

    // --- channels ---
    let (cmd_tx, cmd_rx) = mpsc::channel::<api::worker::Command>();
    let (sse_tx, _sse_rx) = broadcast::channel::<String>(256);
    let events_rx = sse_tx.subscribe();
    let (stop_tx, stop_rx) = watch::channel(false);
    let (to_ui_tx, to_ui_rx) = tokio_mpsc::unbounded_channel::<UiEvent>();
    let (cmd_requests_tx, cmd_requests_rx) = tokio_mpsc::unbounded_channel();

    let startup_failed = Arc::new(AtomicBool::new(false));

    let queue = Arc::new(NativeQueue::new());
    let event = match create_shutdown_event() {
        Ok(handle) => handle,
        Err(e) => {
            host::show_fatal(
                "ZoneFlow — startup failed",
                &format!("Could not create the shutdown event.\n\nDetails: {e}"),
            );
            std::process::exit(1);
        }
    };
    let hotkey_failures: screenlayout::platform::system::HotkeyFailures =
        Arc::new(Mutex::new(Vec::new()));
    // Owned by `main()` so Step 3 of the 4-step shutdown barrier runs bounded
    // 3 s IPC shutdown + Job Object close strictly after `worker` join and before
    // `native_handle` join (shared with `worker` via `Arc` as needed).
    let web_panels = Arc::new(screenlayout::platform::web_panel::WebPanelSupervisor::new());
    let hwnd_slot = Arc::new(OnceLock::<HwndSend>::new());
    let notifier = NativeNotifier::new(queue.clone(), hwnd_slot.clone());
    let shutdown = ShutdownHandle::new(
        queue.clone(),
        SharedEvent(event),
        hwnd_slot.clone(),
        stop_tx,
    );

    // --- worker thread ---
    let worker = match api::worker::spawn_worker(
        cmd_rx,
        cfg.clone(),
        sse_tx.clone(),
        notifier,
        shutdown.clone(),
        hotkey_failures.clone(),
    ) {
        Ok(handle) => handle,
        Err(e) => {
            startup_failed.store(true, Ordering::SeqCst);
            shutdown.trigger();
            drop(cmd_tx);
            host::show_fatal(
                "ZoneFlow — startup failed",
                &format!("The command worker thread could not be created.\n\nDetails: {e}"),
            );
            std::process::exit(1);
        }
    };
    // Main's broadcast sender clone goes away now (the worker holds its
    // own), so the channel can close when the worker exits.
    drop(sse_tx);

    // The bridge's worker sender lives in a shared slot so it can be
    // released deterministically from `on_app_quit` (see gui::mod).
    let bridge_cmd_tx = Arc::new(Mutex::new(Some(cmd_tx.clone())));

    // F2: deferred one-shot startup auto-apply. A short-lived thread sleeps
    // ~1s (shell/login settle) then asks the worker to Launch & Arrange the
    // active profile; the worker no-ops unless the user opted in
    // (`auto_launch_on_startup`) and the layout is enabled. Never blocks
    // startup: the send is fire-and-forget on its own thread.
    {
        let startup_cmd_tx = cmd_tx.clone();
        std::thread::Builder::new()
            .name("zoneflow-startup-apply".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_secs(1));
                let (reply, _rx) = tokio::sync::oneshot::channel();
                let _ = startup_cmd_tx.send(api::worker::Command {
                    payload: api::commands::CommandPayload::Action(
                        screenlayout::platform::system::Action::StartupAutoApply,
                    ),
                    reply,
                });
            })
            .ok();
    }

    // --- native thread (barrier: loop → wait for FinishAllowed → finish) ---
    let (finish_tx, finish_rx) = mpsc::channel::<()>();
    let native_cfg = cfg.clone();
    let native_queue = queue.clone();
    let native_shutdown = shutdown.clone();
    let native_hotkey_failures = hotkey_failures.clone();
    let native_hwnd_slot = hwnd_slot.clone();
    let native_cmd_tx = cmd_tx.clone();
    let native_to_ui_tx = to_ui_tx.clone();
    let native_startup_failed = startup_failed.clone();
    // HANDLE is not Send; SharedEvent is the existing Send wrapper.
    let event = SharedEvent(event);
    let native_handle = std::thread::Builder::new()
        .name("zoneflow-native".into())
        .spawn(move || {
            let mut native = match NativeLoop::new(
                &native_cfg,
                native_queue.clone(),
                event.handle(),
                show_event.handle(),
                native_hotkey_failures,
            ) {
                Ok(n) => n,
                Err(e) => {
                    tracing::error!(error = %e, "native initialization failed; shutting down");
                    native_startup_failed.store(true, Ordering::SeqCst);
                    native_shutdown.trigger();
                    let _ = native_to_ui_tx.send(UiEvent::ShutdownRequested);
                    return;
                }
            };
            native.publish_hwnd(&native_hwnd_slot);
            let _ = native_to_ui_tx.send(UiEvent::NativeReady);

            let run_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                native.run(native_cmd_tx, &native_shutdown, &native_to_ui_tx);
            }));
            if run_result.is_err() {
                tracing::error!("native message loop panicked");
                native_startup_failed.store(true, Ordering::SeqCst);
                native_shutdown.trigger();
            }

            // Barrier: main releases us only after the worker join, so
            // `finish` keeps its ordering guarantees on this thread. Runs
            // even after a loop panic (best-effort cleanup; the process is
            // exiting via the shutdown path above).
            let _ = finish_rx.recv();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                native.finish(&native_queue);
            }));
        });
    let native_handle = match native_handle {
        Ok(handle) => Some(handle),
        Err(e) => {
            tracing::error!(error = %e, "failed to spawn native thread");
            startup_failed.store(true, Ordering::SeqCst);
            shutdown.trigger();
            None
        }
    };

    // Dev/CI smoke hook: trigger the real shutdown path after a delay so a
    // subprocess test can assert a clean exit. Unset in normal use.
    if let Ok(ms) = std::env::var("ZONEFLOW_SMOKE_EXIT_MS") {
        if let Ok(ms) = ms.parse::<u64>() {
            let s = shutdown.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(ms));
                s.trigger();
            });
        }
    }

    // --- GPUI on the main thread ---
    let gui_panicked = if native_handle.is_some() {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_gui_application(GuiDeps {
                app_shortcuts: cfg.app_shortcuts.clone(),
                cmd_tx: bridge_cmd_tx.clone(),
                events_rx,
                to_ui_rx,
                cmd_requests_rx,
                cmd_requests_tx,
                to_ui_tx: to_ui_tx.clone(),
                stop_rx,
                shutdown: std::sync::Arc::new(shutdown.clone()),
                host_ops: screenlayout::platform::host::Win32HostWindowOps::arc(),
                startup_failed: startup_failed.clone(),
            });
        }))
        .is_err()
    } else {
        false
    };
    if gui_panicked {
        startup_failed.store(true, Ordering::SeqCst);
    }

    // --- ordered 4-step shutdown barrier ---
    // Step 1: trigger shutdown so `worker` runs `run_shutdown_release` (skipping
    //         floating-rect restore for ZoneFlow-owned Web panel HWNDs).
    shutdown.trigger();
    // Release the bridge sender unconditionally (idempotent with the
    // on_app_quit release): on startup-failure paths the app may never
    // have quit through GPUI, and a leaked sender would hang the worker.
    if let Ok(mut slot) = bridge_cmd_tx.lock() {
        let _released = slot.take();
    }
    drop(cmd_tx);
    // Step 2: join `worker` (15 s budget).
    let _worker_ok = host::join_with_timeout(worker, Duration::from_secs(15), "worker");
    // Step 3: bounded 3 s IPC shutdown of `--web-panel-host` + Job Object close.
    let _web_panel_shutdown = web_panels.shutdown(Duration::from_secs(3));
    // Step 4: release `finish_tx` and join `native_handle` (5 s budget).
    let _ = finish_tx.send(());
    if let Some(handle) = native_handle {
        let _native_ok = host::join_with_timeout(handle, Duration::from_secs(5), "native");
    }

    if startup_failed.load(Ordering::SeqCst) {
        host::show_fatal(
            "ZoneFlow — startup failed",
            "ZoneFlow could not start. See zoneflow.log for details.",
        );
        std::process::exit(1);
    }
    tracing::info!("ZoneFlow shutdown complete");
}
