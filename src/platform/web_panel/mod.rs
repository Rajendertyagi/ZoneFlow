//! Supervised Web panel host process, anonymous-pipe IPC, and WebView2 COM lifetime (Layer 2).
//!
//! Imports only `crate::core::*` and `crate::platform::win32::*` (never `api` or `gui`).
//! All `webview2-com` usage is gated behind `#[cfg(all(windows, feature = "gui"))]` so
//! `--no-default-features` remains 100% WebView2-free.

#[cfg(all(windows, feature = "gui"))]
pub mod host_process;
pub mod ipc_pipe;
pub mod supervisor;

pub use supervisor::{ShutdownOutcome, WebPanelSupervisor};

use crate::core::web_panel::is_web_panel_host_window_pure;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::Foundation::HWND;

/// Active PID of the supervised `--web-panel-host` child process (0 when none is running).
static ACTIVE_WEB_PANEL_CHILD_PID: AtomicU32 = AtomicU32::new(0);

/// Publish the live `--web-panel-host` child PID for lock-free parent exclusion checks.
pub(crate) fn set_active_web_panel_child_pid(pid: u32) {
    ACTIVE_WEB_PANEL_CHILD_PID.store(pid, Ordering::Release);
}

/// Clear the published child PID if it still matches `pid`.
pub(crate) fn clear_active_web_panel_child_pid(pid: u32) {
    let _ =
        ACTIVE_WEB_PANEL_CHILD_PID.compare_exchange(pid, 0, Ordering::AcqRel, Ordering::Acquire);
}

/// Currently active `--web-panel-host` child PID, if any.
pub fn active_web_panel_child_pid() -> Option<u32> {
    let pid = ACTIVE_WEB_PANEL_CHILD_PID.load(Ordering::Acquire);
    (pid != 0).then_some(pid)
}

/// Whether a window identified by `(pid, class_name)` belongs to ZoneFlow's
/// `--web-panel-host` child process and must be excluded from `auto_snap_window`,
/// `last_zones`, `enumerate_live_dock_candidates`, and `exe_path` matchers.
pub fn is_web_panel_host_window(pid: u32, class_name: &str) -> bool {
    is_web_panel_host_window_pure(pid, class_name, active_web_panel_child_pid())
}

/// Whether a live Win32 `hwnd` belongs to ZoneFlow's `--web-panel-host` child process.
pub fn is_web_panel_host_hwnd(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    let h = HWND(hwnd as *mut _);
    let pid = crate::platform::win32::window_pid(h);
    let class_name = crate::platform::win32::window_class_name(h);
    is_web_panel_host_window(pid, &class_name)
}

/// Safe entry-point dispatcher called from `src/bin/screenlayout.rs` **before**
/// `acquire_single_instance()`. Returns `Some(exit_code)` when `--web-panel-host`
/// was passed on the command line, or `None` for normal ZoneFlow startup.
#[cfg(all(windows, feature = "gui"))]
pub fn maybe_run_host_process_from_env() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--web-panel-host") {
        Some(host_process::run_host_process(&args))
    } else {
        None
    }
}
