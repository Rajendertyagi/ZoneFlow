//! Shared host utilities used by the native thread and the GUI: the
//! named-mutex single-instance guard, native→GUI event types, a timed-join
//! helper for the shutdown barrier, a fatal-error dialog and the panic hook.

use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/* ============================ UI events ================================== */

/// Which editor view a tray focus request targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Home,
    Editor,
    Hotkeys,
    Settings,
}

/// What a dirty-draft confirmation is protecting. The profile-switch,
/// exit and apply flows all offer Save / Discard / Cancel: "discard" and
/// "save first" both proceed but differ in whether the draft reaches disk
/// (Task 1.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirtyIntent {
    SwitchProfile,
    Exit,
    /// Toolbar/Home Apply or Launch & Arrange on a dirty draft (Task 4.2):
    /// offers Save / Discard / Cancel like Exit, but the guarded operation
    /// is retried instead of exiting.
    Apply,
}

/// The user's answer to a dirty-draft confirmation. `Save` means the draft
/// must be persisted before the guarded operation retries clean; `Discard`
/// retries with the draft reverted; `Cancel` aborts with no state change.
/// The tray switch consumer dispatches Save itself and only applies after
/// the Save reply succeeds (see `native_loop::poll_pending_save_for_switch`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirtyOutcome {
    Save,
    Discard,
    Cancel,
}

impl DirtyOutcome {
    /// Whether the guarded operation should proceed.
    pub fn proceed(self) -> bool {
        matches!(self, DirtyOutcome::Save | DirtyOutcome::Discard)
    }
}

/// Events from the native thread (tray, hotkeys, init lifecycle) to the UI.
/// Sent over an unbounded channel, so the native message pump never blocks.
pub enum UiEvent {
    /// Tray "Open editor…" / "Settings…" — activate the window or open it.
    FocusEditor { view: View },
    /// Native initialisation failed; the shutdown sequence is already running.
    ShutdownRequested,
    /// The native loop is constructed and about to pump; hotkey registration
    /// is complete, so a state refresh now sees the final failure list.
    NativeReady,
    /// A tray profile switch or a tray/hotkey Exit hit a dirty draft (D2).
    /// `Save` = persist first, then proceed clean; `Discard` = proceed with
    /// the draft reverted; `Cancel` (or a dropped sender) = abort.
    /// `profile` is the switch target name (empty for Exit/Apply).
    /// `worker_dirty` is the worker's own dirty flag from the exit probe:
    /// the GUI decides on it alone only in combination with its live form
    /// state, which the native side cannot see (Task 1.6).
    DirtyConfirm {
        profile: String,
        intent: DirtyIntent,
        worker_dirty: bool,
        reply: oneshot::Sender<DirtyOutcome>,
    },
}

/* ========================= single instance =============================== */

/// RAII handle for the named single-instance mutex. Held for the process
/// lifetime; dropped (closing the handle) only at process exit.
pub struct MutexGuard {
    #[cfg(windows)]
    handle: windows::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for MutexGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: the handle was created by CreateMutexW in
            // `acquire_single_instance` and is closed exactly once here.
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.handle) };
        }
        // Clean exit: remove our pid file best-effort (a stale file from
        // a crash is overwritten by the next first instance).
        remove_pid_file_best_effort();
    }
}

/// Why the single-instance mutex could not be acquired.
#[derive(Debug, PartialEq, Eq)]
pub enum SingleInstanceError {
    /// Another instance already owns the mutex.
    AlreadyRunning,
    /// `CreateMutexW` itself failed (hard failure; fail closed).
    Failed,
}

/// Acquire the named mutex `Local\ZoneFlowStudio.SingleInstance`. Must be the
/// first step of the binary entry point, before logging, config load or any
/// thread spawn.
pub fn acquire_single_instance() -> Result<MutexGuard, SingleInstanceError> {
    #[cfg(windows)]
    {
        use windows::core::w;
        use windows::Win32::Foundation::GetLastError;
        use windows::Win32::System::Threading::CreateMutexW;

        // SAFETY: the name is a 'static wide literal; no security attributes
        // or initial-owner state are requested.
        match unsafe { CreateMutexW(None, false, w!("Local\\ZoneFlowStudio.SingleInstance")) } {
            Ok(handle) => {
                // ERROR_ALREADY_EXISTS (183): CreateMutexW succeeded but a
                // previous instance owns the name.
                // SAFETY: GetLastError reads thread-local error state only.
                if unsafe { GetLastError() }.0 == 183 {
                    // SAFETY: `handle` is valid and owned by us.
                    let _ = unsafe { windows::Win32::Foundation::CloseHandle(handle) };
                    Err(SingleInstanceError::AlreadyRunning)
                } else {
                    // First instance: publish our pid so a second
                    // instance can grant us foreground rights (see
                    // `allow_running_instance_foreground`). Best-effort:
                    // failure only degrades second-instance focus.
                    write_pid_file_best_effort();
                    Ok(MutexGuard { handle })
                }
            }
            Err(_) => Err(SingleInstanceError::Failed),
        }
    }
    #[cfg(not(windows))]
    {
        Ok(MutexGuard {})
    }
}

/* ========================= show-window signal ============================ */

/// RAII handle for the named "show window" event. The first instance
/// creates it right after acquiring the single-instance mutex; a second
/// instance signals it (see [`signal_running_instance`]) instead of
/// showing the "already running" dialog, and the first instance's native
/// loop — which already waits on handles via
/// `MsgWaitForMultipleObjectsEx` — forwards a `FocusEditor` event to the
/// GUI (Task 4.4). Held for the process lifetime; dropped (closing the
/// handle) only at process exit.
pub struct ShowEventGuard {
    #[cfg(windows)]
    handle: windows::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl Drop for ShowEventGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: the handle was created by CreateEventW in
            // `create_show_event_named` and is closed exactly once here.
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.handle) };
        }
    }
}

#[cfg(windows)]
impl ShowEventGuard {
    /// The raw event handle, for the native loop's wait set.
    pub fn handle(&self) -> windows::Win32::Foundation::HANDLE {
        self.handle
    }
}

/// Create the named show-window event `Local\ZoneFlowStudio.ShowWindow`
/// (auto-reset, initially clear). If a previous instance's event somehow
/// still exists, `CreateEventW` returns a handle to it — equally usable
/// for waiting. Must be called by the instance that won the
/// single-instance mutex, before the native thread starts waiting on it.
pub fn create_show_event() -> Result<ShowEventGuard, String> {
    #[cfg(windows)]
    {
        use windows::core::w;
        create_show_event_named(w!("Local\\ZoneFlowStudio.ShowWindow"))
    }
    #[cfg(not(windows))]
    {
        Ok(ShowEventGuard {})
    }
}

#[cfg(windows)]
fn create_show_event_named(name: windows::core::PCWSTR) -> Result<ShowEventGuard, String> {
    use windows::Win32::System::Threading::CreateEventW;
    // SAFETY: no security attributes, auto-reset, initially clear. Returns
    // a valid handle or fails; an already-existing event of the same name
    // yields a usable handle to it.
    let handle = unsafe { CreateEventW(None, false, false, name) }.map_err(|e| e.to_string())?;
    Ok(ShowEventGuard { handle })
}

/// Signal the running instance to show/focus its editor window. Returns
/// `true` when the named event existed and was set (the caller should
/// then exit silently); `false` when no instance is listening (the
/// caller falls back to the "already running" dialog).
pub fn signal_running_instance() -> bool {
    #[cfg(windows)]
    {
        use windows::core::w;
        signal_show_event_named(w!("Local\\ZoneFlowStudio.ShowWindow"))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(windows)]
fn signal_show_event_named(name: windows::core::PCWSTR) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};
    // SAFETY: OpenEventW with modify-state access only; on failure there
    // is no handle to close. The opened handle is closed exactly once.
    let handle = match unsafe { OpenEventW(EVENT_MODIFY_STATE, false, name) } {
        Ok(handle) => handle,
        Err(_) => return false,
    };
    let signalled = unsafe { SetEvent(handle) }.is_ok();
    let _ = unsafe { CloseHandle(handle) };
    signalled
}

/* ===================== second-instance foreground ====================== */

/// Pid file of the first instance: `%TEMP%\zoneflow-screenlayout.pid`,
/// content = decimal PID. Written on successful
/// [`acquire_single_instance`], removed by `MutexGuard`'s `Drop` on clean
/// exit; a stale file from a crash is overwritten by the next start.
#[cfg(windows)]
fn pid_file_path() -> std::path::PathBuf {
    std::env::temp_dir().join("zoneflow-screenlayout.pid")
}

/// Best-effort pid-file write (first instance). Failure is logged and
/// startup continues; a second instance then falls back to signal-only.
#[cfg(windows)]
fn write_pid_file_best_effort() {
    let path = pid_file_path();
    if let Err(e) = std::fs::write(&path, std::process::id().to_string()) {
        tracing::warn!(
            error = %e,
            path = %path.display(),
            "failed to write single-instance pid file; second-instance foreground grant unavailable"
        );
    }
}

/// Best-effort pid-file removal (clean exit via `MutexGuard` drop).
#[cfg(windows)]
fn remove_pid_file_best_effort() {
    let path = pid_file_path();
    if let Err(e) = std::fs::remove_file(&path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                error = %e,
                path = %path.display(),
                "failed to remove single-instance pid file"
            );
        }
    }
}

/// Parse pid-file content (decimal PID, surrounding whitespace tolerated).
/// PID 0 (the idle process) is never a valid instance.
pub(crate) fn parse_pid_file_content(content: &str) -> Option<u32> {
    match content.trim().parse::<u32>() {
        Ok(pid) if pid != 0 => Some(pid),
        _ => None,
    }
}

/// Pure validation of pid-file content with injected checkers: the pid
/// must parse, the process must exist, and its exe path must match ours.
/// Any failure yields `None` (non-grantable).
pub(crate) fn validated_running_pid(
    content: Option<&str>,
    mut process_exists: impl FnMut(u32) -> bool,
    mut exe_matches: impl FnMut(u32) -> bool,
) -> Option<u32> {
    let pid = parse_pid_file_content(content?)?;
    (process_exists(pid) && exe_matches(pid)).then_some(pid)
}

/// Real existence check: `OpenProcess` with query-limited access succeeds.
/// Any error (dead pid, access denied) reads as "does not exist".
#[cfg(windows)]
fn process_exists(pid: u32) -> bool {
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: on success the handle is valid and closed exactly once here.
    match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(handle) => {
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(handle) };
            true
        }
        Err(_) => false,
    }
}

/// Real exe-match check: the target's image path (via the shared
/// `engine::process_path` implementation) must equal our own exe path,
/// compared case-insensitively with any `\\?\` prefix stripped. Any
/// lookup failure (incl. access denied) reads as a mismatch.
#[cfg(windows)]
fn exe_matches_self(pid: u32) -> bool {
    let Some(path) = crate::engine::process_path(pid) else {
        return false;
    };
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let exe = exe.to_string_lossy();
    fn strip_extended_prefix(p: &str) -> &str {
        p.strip_prefix(r"\\?\").unwrap_or(p)
    }
    strip_extended_prefix(&path).eq_ignore_ascii_case(strip_extended_prefix(&exe))
}

/// Second-instance path: grant the running first instance foreground
/// rights via `AllowSetForegroundWindow` so its `activate_window`
/// succeeds even after GPUI removes the Alt-key simulation. Call BEFORE
/// [`signal_running_instance`]; signaling itself is unchanged.
///
/// MS semantics: the caller must already be able to set the foreground
/// window (normally true for a user-launched second instance); the grant
/// lasts until the next user input or `AllowSetForegroundWindow` call.
/// TOCTOU pid reuse between validation and the call is benign (worst
/// case an unrelated process briefly holds foreground rights; the
/// exe-path match makes a collision practically impossible).
///
/// Best-effort: any failure (missing/stale/mismatched pid file, or an
/// `OpenProcess`/`QueryFullProcessImageNameW` error incl. access-denied,
/// treated as non-grantable) skips the grant, logs a warning, and the
/// caller signals anyway (degraded focus, previous behavior). Returns
/// whether the grant was made.
pub fn allow_running_instance_foreground() -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
        let content = std::fs::read_to_string(pid_file_path()).ok();
        let Some(pid) = validated_running_pid(content.as_deref(), process_exists, exe_matches_self)
        else {
            tracing::warn!(
                "no valid running-instance pid; skipping AllowSetForegroundWindow (second-instance focus may be degraded)"
            );
            return false;
        };
        // SAFETY: `pid` was just validated (exists + exe matches ours);
        // AllowSetForegroundWindow takes the pid by value, no handle.
        let granted = unsafe { AllowSetForegroundWindow(pid) }.is_ok();
        if !granted {
            tracing::warn!(
                pid,
                "AllowSetForegroundWindow refused; second-instance focus may be degraded"
            );
        }
        granted
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/* ============================ fatal error ================================ */

/// Show a fatal startup error. The GUI-subsystem binary has no console, so a
/// log-only failure would be invisible to the user.
pub fn show_fatal(title: &str, text: &str) {
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::{
            MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MESSAGEBOX_STYLE,
        };
        let mut wide_text: Vec<u16> = text.encode_utf16().collect();
        wide_text.push(0);
        let mut wide_title: Vec<u16> = title.encode_utf16().collect();
        wide_title.push(0);
        // SAFETY: both buffers are local, null-terminated UTF-16 that live for
        // the whole call; MessageBoxW copies both strings. NULL owner: no
        // window exists yet at startup-failure time.
        unsafe {
            let _ = MessageBoxW(
                None,
                PCWSTR::from_raw(wide_text.as_ptr()),
                PCWSTR::from_raw(wide_title.as_ptr()),
                MESSAGEBOX_STYLE(MB_ICONERROR.0 | MB_OK.0 | MB_SETFOREGROUND.0),
            );
        }
    }
    #[cfg(not(windows))]
    {
        eprintln!("{title}: {text}");
    }
}

/* ============================ panic hook ================================= */

/// Install a panic hook that appends to `zoneflow.log` (next to the exe)
/// before delegating to the previous hook. The binary is a
/// `windows_subsystem` app with no console, so an uncaught panic would
/// otherwise be invisible. Call early, before spawning threads.
pub fn install_panic_hook() {
    let log_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("zoneflow.log")));
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = format!("[panic] {info}\n");
        if let Some(path) = &log_path {
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                use std::io::Write;
                let _ = f.write_all(msg.as_bytes());
            }
        }
        eprintln!("{msg}");
        previous(info);
    }));
}

/* ============================ timed join ================================= */

/// Join a thread with a timeout. Std `JoinHandle` offers only a blocking
/// `join`, so poll `is_finished()` (main has no UI left to freeze at this
/// point). On timeout the handle is abandoned and the process exits anyway;
/// a panic is logged and treated as joined.
pub fn join_with_timeout(
    handle: std::thread::JoinHandle<()>,
    timeout: Duration,
    what: &str,
) -> bool {
    let start = Instant::now();
    while !handle.is_finished() {
        if start.elapsed() >= timeout {
            tracing::error!(
                thread = what,
                timeout_ms = timeout.as_millis() as u64,
                "thread did not exit within timeout; abandoning handle and exiting"
            );
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    match handle.join() {
        Ok(()) => true,
        Err(_) => {
            tracing::warn!(thread = what, "thread panicked during join");
            true
        }
    }
}

/// Query the OS reduced-motion preference (`SPI_GETCLIENTAREAANIMATION`, inverted).
/// Returns `Some(true)` if animations should be reduced, `Some(false)` if enabled,
/// or `None` if the query fails or is unavailable on this platform.
pub fn prefers_reduced_motion() -> Option<bool> {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
        };
        let mut animations_enabled = windows::core::BOOL(0);
        // SAFETY: `pv_param` points to a writable BOOL for this action;
        // `ui_param` is unused (0) and no update flags are requested.
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                Some(&mut animations_enabled as *mut _ as *mut std::ffi::c_void),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        };
        ok.is_ok().then(|| !animations_enabled.as_bool())
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Pure selection rule for the caption Restore target (Task P4):
/// a window is the target iff it is ours (`pid == current_pid`),
/// visible, and zoomed (maximized).
pub fn is_restore_target(pid: u32, current_pid: u32, visible: bool, zoomed: bool) -> bool {
    pid == current_pid && visible && zoomed
}

/// Pure selection rule for the tray-focus minimized-restore target:
/// a window is the target iff it is ours (`pid == current_pid`),
/// visible, and iconic (minimized).
pub fn is_minimized_restore_target(
    pid: u32,
    current_pid: u32,
    visible: bool,
    iconic: bool,
) -> bool {
    pid == current_pid && visible && iconic
}

/// Restore our own maximized window via `EnumWindows` scoped to our own PID.
#[cfg(windows)]
pub fn restore_own_maximized_window() {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible, IsZoomed, ShowWindow, SW_RESTORE,
    };

    struct RestoreCtx {
        current_pid: u32,
        found: Option<HWND>,
    }

    // SAFETY: `lparam` points to live stack-local `RestoreCtx` for synchronous `EnumWindows`.
    // Allocation-free and panic-free across the `extern "system"` boundary.
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut RestoreCtx);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if is_restore_target(
            pid,
            ctx.current_pid,
            IsWindowVisible(hwnd).as_bool(),
            IsZoomed(hwnd).as_bool(),
        ) {
            ctx.found = Some(hwnd);
            return BOOL(0);
        }
        BOOL(1)
    }

    // SAFETY: `GetCurrentProcessId` takes no arguments and cannot fail.
    let current_pid = unsafe { GetCurrentProcessId() };
    let mut ctx = RestoreCtx {
        current_pid,
        found: None,
    };
    // SAFETY: `ctx` is live for the full synchronous `EnumWindows` call.
    unsafe {
        if let Err(e) = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut _ as isize)) {
            if ctx.found.is_none() {
                tracing::warn!(error = %e, "EnumWindows failed during caption Restore lookup");
                return;
            }
        }
    }
    if let Some(hwnd) = ctx.found {
        if !hwnd.is_invalid() {
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
        }
    }
}

#[cfg(not(windows))]
pub fn restore_own_maximized_window() {}

/// Restore our own minimized window via `EnumWindows` scoped to our own PID.
#[cfg(windows)]
pub fn restore_own_minimized_window() {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsIconic, IsWindowVisible, ShowWindow, SW_RESTORE,
    };

    struct RestoreCtx {
        current_pid: u32,
        found: Option<HWND>,
    }

    // SAFETY: `lparam` points to live stack-local `RestoreCtx` for synchronous `EnumWindows`.
    // Allocation-free and panic-free across the `extern "system"` boundary.
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut RestoreCtx);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if is_minimized_restore_target(
            pid,
            ctx.current_pid,
            IsWindowVisible(hwnd).as_bool(),
            IsIconic(hwnd).as_bool(),
        ) {
            ctx.found = Some(hwnd);
            return BOOL(0);
        }
        BOOL(1)
    }

    // SAFETY: `GetCurrentProcessId` takes no arguments and cannot fail.
    let current_pid = unsafe { GetCurrentProcessId() };
    let mut ctx = RestoreCtx {
        current_pid,
        found: None,
    };
    // SAFETY: `ctx` is live for the full synchronous `EnumWindows` call.
    unsafe {
        if let Err(e) = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut _ as isize)) {
            if ctx.found.is_none() {
                tracing::warn!(
                    error = %e,
                    "EnumWindows failed during minimized-window restore lookup"
                );
                return;
            }
        }
    }
    if let Some(hwnd) = ctx.found {
        if !hwnd.is_invalid() {
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
        }
    }
}

#[cfg(not(windows))]
pub fn restore_own_minimized_window() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_with_timeout_returns_true_for_finished_thread() {
        let handle = std::thread::spawn(|| {});
        assert!(join_with_timeout(handle, Duration::from_secs(5), "test"));
    }

    #[test]
    fn join_with_timeout_abandons_stuck_thread() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let _ = rx.recv();
        });
        let start = Instant::now();
        assert!(!join_with_timeout(
            handle,
            Duration::from_millis(50),
            "stuck"
        ));
        assert!(start.elapsed() < Duration::from_secs(2));
        // `tx` drops here; the abandoned thread then exits on its own.
        drop(tx);
    }

    /// Task 4.4 (#47): the named show event starts clear, a signal
    /// through a second open (the second-instance path) wakes a waiter,
    /// and an unknown name reports "no listener".
    #[cfg(windows)]
    #[test]
    fn show_event_signal_wakes_waiter() {
        use std::sync::atomic::{AtomicU64, Ordering};

        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows::Win32::System::Threading::WaitForSingleObject;

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let wide: Vec<u16> = format!(
            "Local\\ZoneFlowStudio.TestShow.{}.{}",
            std::process::id(),
            unique
        )
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
        let name = PCWSTR::from_raw(wide.as_ptr());

        let guard = create_show_event_named(name).expect("create show event");
        // Initially clear: a zero-timeout wait times out.
        // SAFETY: `guard.handle()` is a valid event handle owned here.
        let wait = unsafe { WaitForSingleObject(guard.handle(), 0) };
        assert_eq!(wait, WAIT_TIMEOUT, "event must start clear");

        // Signal through a second open, exactly like a second instance.
        assert!(signal_show_event_named(name), "signal must find the event");
        // SAFETY: same valid handle; bounded wait only queries/waits.
        let wait = unsafe { WaitForSingleObject(guard.handle(), 1000) };
        assert_eq!(wait, WAIT_OBJECT_0, "signal must wake the waiter");

        // No listener under an unknown name.
        let bogus: Vec<u16> = format!("Local\\ZoneFlowStudio.TestShow.bogus.{unique}")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        assert!(
            !signal_show_event_named(PCWSTR::from_raw(bogus.as_ptr())),
            "unknown name must report no listener"
        );
    }

    #[test]
    fn pid_file_valid_content_validates() {
        assert_eq!(
            validated_running_pid(Some("1234\n"), |_| true, |_| true),
            Some(1234)
        );
        assert_eq!(parse_pid_file_content(" 42 "), Some(42));
    }

    #[test]
    fn pid_file_garbage_content_rejected() {
        assert_eq!(validated_running_pid(Some("abc"), |_| true, |_| true), None);
        assert_eq!(validated_running_pid(Some(""), |_| true, |_| true), None);
        assert_eq!(validated_running_pid(Some("0"), |_| true, |_| true), None);
        assert_eq!(parse_pid_file_content("-1"), None);
    }

    #[test]
    fn pid_file_dead_pid_rejected() {
        assert_eq!(
            validated_running_pid(Some("1234"), |_| false, |_| true),
            None
        );
    }

    #[test]
    fn pid_file_exe_mismatch_rejected() {
        assert_eq!(
            validated_running_pid(Some("1234"), |_| true, |_| false),
            None
        );
    }

    #[test]
    fn pid_file_missing_rejected() {
        assert_eq!(validated_running_pid(None, |_| true, |_| true), None);
    }
}
