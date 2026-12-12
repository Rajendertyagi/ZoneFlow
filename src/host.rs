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
}
