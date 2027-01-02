//! Parent-side supervisor for the single `--web-panel-host` child process.
//!
//! Spawns `screenlayout.exe --web-panel-host` with:
//! 1. `CreateJobObjectW` + `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
//! 2. Two inherited one-way anonymous pipes (`STARTUPINFOEXW` + `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` + `PROC_THREAD_ATTRIBUTE_JOB_LIST`)
//! 3. `CreateProcessW(..., CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT)` (atomic job assignment at creation)
//! 4. `IsProcessInJob` verification while suspended before `ResumeThread`
//! 5. Dedicated background reader/writer threads (never blocking `zoneflow-native` or worker)
//! 6. Authoritative 5-field `WindowIdentity` verification via `capture_window_identity`
//! 7. Bounded 3 s graceful IPC shutdown + Job Object close

use super::ipc_pipe::{create_one_way_pipe, write_all_pipe, BoundedPipeLineReader, OwnedHandle};
use super::{clear_active_web_panel_child_pid, set_active_web_panel_child_pid};
use crate::core::engine_core::Rect;
use crate::core::web_panel::{
    decode_ipc_line, encode_ipc_line, HostCommand, HostEvent, WebPanelRuntimeRecord,
    WebPanelRuntimeRegistry, WEB_PANEL_HOST_CLASS,
};
use crate::platform::win32::{capture_window_identity, WindowIdentity};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::{c_void, OsString};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, WAIT_OBJECT_0};
use windows::Win32::System::JobObjects::{
    CreateJobObjectW, IsProcessInJob, JobObjectExtendedLimitInformation, SetInformationJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, InitializeProcThreadAttributeList, ResumeThread,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject, CREATE_NO_WINDOW,
    CREATE_SUSPENDED, EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
    STARTUPINFOEXW,
};

/// Result of bounded [`WebPanelSupervisor::shutdown`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShutdownOutcome {
    pub was_running: bool,
    pub graceful_ipc_ack: bool,
    pub child_exited_before_job_close: bool,
    pub timed_out: bool,
}

#[derive(Default)]
struct SharedState {
    host_generation: u64,
    registry: WebPanelRuntimeRegistry,
    verified_identities: BTreeMap<String, WindowIdentity>,
    panel_controls: BTreeMap<String, (isize, isize)>,
    host_ready: Option<(u32, Option<String>, bool)>,
    recent_events: VecDeque<HostEvent>,
    diagnostics: BTreeMap<(String, u64), HostEvent>,
    shutdown_complete: Option<(bool, bool)>,
    shutting_down: bool,
    child_exited: bool,
}

struct RunningChild {
    host_generation: u64,
    pid: u32,
    job: Option<OwnedHandle>,
    process: OwnedHandle,
    cmd_tx: Option<mpsc::Sender<HostCommand>>,
    writer_thread: Option<JoinHandle<()>>,
    reader_thread: Option<JoinHandle<()>>,
}

/// Pure policy check deciding whether a timed-out/failed `ensure_started` caller for
/// `expected_host_gen` may tear down the currently stored child process.
///
/// Never tears down a newer host generation or a host that has already reported `HostReady`.
fn should_teardown_child_for_generation(
    current_child_gen: Option<u64>,
    shared_host_gen: u64,
    host_ready_present: bool,
    expected_host_gen: u64,
) -> bool {
    current_child_gen == Some(expected_host_gen)
        && shared_host_gen == expected_host_gen
        && !host_ready_present
}

/// Parent-owned supervisor for the single `--web-panel-host` child process.
///
/// Owned by `main()` in `src/bin/screenlayout.rs` (shared with `worker` via `Arc`),
/// guaranteeing deterministic Step-3 shutdown after `worker` join and before `native` join.
pub struct WebPanelSupervisor {
    exe_override: Option<PathBuf>,
    udf_override: Option<PathBuf>,
    extra_args: Vec<String>,
    child: Mutex<Option<RunningChild>>,
    shared: Arc<(Mutex<SharedState>, Condvar)>,
}

impl Default for WebPanelSupervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl WebPanelSupervisor {
    pub fn new() -> Self {
        Self {
            exe_override: None,
            udf_override: None,
            extra_args: Vec::new(),
            child: Mutex::new(None),
            shared: Arc::new((Mutex::new(SharedState::default()), Condvar::new())),
        }
    }

    pub fn with_options(
        exe_override: Option<PathBuf>,
        udf_override: Option<PathBuf>,
        extra_args: Vec<String>,
    ) -> Self {
        Self {
            exe_override,
            udf_override,
            extra_args,
            child: Mutex::new(None),
            shared: Arc::new((Mutex::new(SharedState::default()), Condvar::new())),
        }
    }

    /// PID of the currently running `--web-panel-host` child, if any.
    pub fn child_pid(&self) -> Option<u32> {
        self.child
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|c| c.pid))
    }

    /// `(pid, diagnostic_runtime_version, comctl_v6_active)` once `HostReady` has arrived.
    pub fn host_ready_info(&self) -> Option<(u32, Option<String>, bool)> {
        self.shared.0.lock().ok().and_then(|s| s.host_ready.clone())
    }

    /// Authoritative 5-field `WindowIdentity` freshly captured & verified by the parent.
    pub fn verified_identity(&self, panel_id: &str) -> Option<WindowIdentity> {
        self.shared
            .0
            .lock()
            .ok()
            .and_then(|s| s.verified_identities.get(panel_id).cloned())
    }

    /// Child native control HWNDs `(edit_hwnd, go_button_hwnd)` for a live panel.
    pub fn panel_controls(&self, panel_id: &str) -> Option<(isize, isize)> {
        self.shared
            .0
            .lock()
            .ok()
            .and_then(|s| s.panel_controls.get(panel_id).copied())
    }

    /// Current runtime state record for `panel_id`.
    pub fn panel_record(&self, panel_id: &str) -> Option<WebPanelRuntimeRecord> {
        self.shared
            .0
            .lock()
            .ok()
            .and_then(|s| s.registry.get(panel_id).cloned())
    }

    /// Snapshot of all recent IPC events (bounded ring buffer for diagnostics/tests).
    pub fn recent_events(&self) -> Vec<HostEvent> {
        self.shared
            .0
            .lock()
            .map(|s| s.recent_events.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Close pipes/Job Object, wait briefly if needed, clear active PID, and join IPC threads
    /// so no old reader/writer thread can outlive child teardown.
    fn finish_old_child(mut running: RunningChild, wait_ms: u32) {
        drop(running.cmd_tx.take());
        drop(running.job.take());
        if wait_ms > 0 {
            // SAFETY: `running.process.raw()` is a valid owned process handle.
            let _ = unsafe { WaitForSingleObject(running.process.raw(), wait_ms) };
        }
        clear_active_web_panel_child_pid(running.pid);
        if let Some(w) = running.writer_thread.take() {
            let _ = w.join();
        }
        if let Some(r) = running.reader_thread.take() {
            let _ = r.join();
        }
        drop(running.process);
    }

    /// Tear down an unready or dead child process ONLY if it still belongs to `expected_host_gen`
    /// and has not yet reported `HostReady`.
    fn teardown_unready_child(&self, expected_host_gen: u64) {
        let old = self.child.lock().ok().and_then(|mut g| {
            let current_child_gen = g.as_ref().map(|c| c.host_generation);
            let (shared_host_gen, host_ready_present) = self
                .shared
                .0
                .lock()
                .ok()
                .map(|s| (s.host_generation, s.host_ready.is_some()))
                .unwrap_or((0, true));
            if should_teardown_child_for_generation(
                current_child_gen,
                shared_host_gen,
                host_ready_present,
                expected_host_gen,
            ) {
                g.take()
            } else {
                None
            }
        });
        if let Some(running) = old {
            Self::finish_old_child(running, 1_000);
        }
    }

    /// Lazily start `--web-panel-host` if not running and wait up to `timeout` for `HostReady`.
    pub fn ensure_started(&self, timeout: Duration) -> Result<u32, String> {
        let target_host_gen =
            {
                let mut guard = self
                    .child
                    .lock()
                    .map_err(|_| "WebPanelSupervisor lock poisoned".to_string())?;
                let mut existing_gen = None;
                if let Some(ref existing) = *guard {
                    // Check if still alive.
                    // SAFETY: `existing.process.raw()` is a valid process handle.
                    let exited =
                        unsafe { WaitForSingleObject(existing.process.raw(), 0) == WAIT_OBJECT_0 };
                    if !exited {
                        // Only return early if `HostReady` has already been received for this
                        // generation; otherwise fall through to wait on `cv` so concurrent/retried
                        // callers never observe an unready child as started.
                        let ready_pid = self.shared.0.lock().ok().and_then(|s| {
                            (s.host_generation == existing.host_generation)
                                .then(|| s.host_ready.as_ref().map(|(pid, _, _)| *pid))
                                .flatten()
                        });
                        if let Some(pid) = ready_pid {
                            return Ok(pid);
                        }
                        existing_gen = Some(existing.host_generation);
                    } else if let Some(old) = guard.take() {
                        // Dead child: close handles and join old IPC threads BEFORE spawning a new
                        // host so lagging events/disconnects cannot race with fresh state.
                        Self::finish_old_child(old, 0);
                    }
                }

                if let Some(gen) = existing_gen {
                    gen
                } else {
                    // Bump `host_generation` and reset shared readiness state for the fresh child.
                    let host_gen = {
                        let mut st =
                            self.shared.0.lock().map_err(|_| {
                                "WebPanelSupervisor shared lock poisoned".to_string()
                            })?;
                        st.host_generation = st.host_generation.wrapping_add(1);
                        st.host_ready = None;
                        st.shutdown_complete = None;
                        st.shutting_down = false;
                        st.child_exited = false;
                        st.verified_identities.clear();
                        st.panel_controls.clear();
                        st.host_generation
                    };

                    let exe_path = match &self.exe_override {
                        Some(p) => p.clone(),
                        None => std::env::current_exe()
                            .map_err(|e| format!("current_exe failed: {e}"))?,
                    };
                    if !exe_path.is_file() {
                        return Err(format!(
                            "web-panel-host executable not found: {}",
                            exe_path.display()
                        ));
                    }

                    let running = spawn_child_process(
                        host_gen,
                        &exe_path,
                        self.udf_override.as_deref(),
                        &self.extra_args,
                        self.shared.clone(),
                    )?;
                    *guard = Some(running);
                    host_gen
                }
            };

        // Wait for `HostReady` (or unexpected child exit) for `target_host_gen` up to `timeout`.
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.shared;
        let mut st = lock
            .lock()
            .map_err(|_| "WebPanelSupervisor shared lock poisoned".to_string())?;
        while st.host_generation == target_host_gen && st.host_ready.is_none() && !st.child_exited {
            let now = Instant::now();
            if now >= deadline {
                drop(st);
                self.teardown_unready_child(target_host_gen);
                return Err(format!(
                    "timed out after {}ms waiting for --web-panel-host HostReady",
                    timeout.as_millis()
                ));
            }
            let (next_st, _) = cv
                .wait_timeout(st, deadline - now)
                .map_err(|_| "WebPanelSupervisor condvar poisoned".to_string())?;
            st = next_st;
        }
        if st.host_generation != target_host_gen {
            if let Some((pid, _, _)) = st.host_ready {
                return Ok(pid);
            }
            return Err("--web-panel-host was superseded by a newer startup attempt".to_string());
        }
        if let Some((pid, _, _)) = st.host_ready {
            Ok(pid)
        } else {
            drop(st);
            self.teardown_unready_child(target_host_gen);
            Err("--web-panel-host exited before reporting HostReady".to_string())
        }
    }

    fn send_command(&self, cmd: HostCommand) -> Result<(), String> {
        let guard = self
            .child
            .lock()
            .map_err(|_| "WebPanelSupervisor lock poisoned".to_string())?;
        let Some(ref child) = *guard else {
            return Err("--web-panel-host is not running".to_string());
        };
        let Some(ref tx) = child.cmd_tx else {
            return Err("--web-panel-host command pipe is closed".to_string());
        };
        tx.send(cmd)
            .map_err(|_| "--web-panel-host writer thread stopped".to_string())
    }

    /// Open (or reopen) a Web panel, returning its new monotonic generation.
    pub fn open_panel(
        &self,
        panel_id: &str,
        title: &str,
        url: &str,
        show_address_bar: bool,
        initial_rect: Option<Rect>,
    ) -> Result<u64, String> {
        self.ensure_started(Duration::from_secs(5))?;
        let gen = {
            let mut st = self
                .shared
                .0
                .lock()
                .map_err(|_| "shared lock poisoned".to_string())?;
            st.verified_identities.remove(panel_id);
            st.panel_controls.remove(panel_id);
            st.registry
                .begin_open(panel_id, title, url, show_address_bar)
        };
        if let Err(e) = self.send_command(HostCommand::CreatePanel {
            panel_id: panel_id.to_string(),
            generation: gen,
            title: title.to_string(),
            url: url.to_string(),
            show_address_bar,
            initial_rect,
        }) {
            if let Ok(mut st) = self.shared.0.lock() {
                let _ = st.registry.apply_event(&HostEvent::PanelStateChanged {
                    panel_id: panel_id.to_string(),
                    generation: gen,
                    state: crate::core::web_panel::WebPanelState::Failed,
                    current_url: None,
                    error_kind: Some(crate::core::web_panel::WebPanelErrorKind::HostError),
                    error: Some(e.clone()),
                });
            }
            return Err(e);
        }
        Ok(gen)
    }

    pub fn navigate_panel(&self, panel_id: &str, url: &str) -> Result<(), String> {
        let gen = self
            .panel_record(panel_id)
            .map(|r| r.generation)
            .ok_or_else(|| format!("unknown panel '{panel_id}'"))?;
        self.send_command(HostCommand::Navigate {
            panel_id: panel_id.to_string(),
            generation: gen,
            url: url.to_string(),
        })
    }

    pub fn reload_panel(&self, panel_id: &str) -> Result<(), String> {
        let gen = self
            .panel_record(panel_id)
            .map(|r| r.generation)
            .ok_or_else(|| format!("unknown panel '{panel_id}'"))?;
        self.send_command(HostCommand::Reload {
            panel_id: panel_id.to_string(),
            generation: gen,
        })
    }

    pub fn set_title(&self, panel_id: &str, title: &str) -> Result<(), String> {
        let gen = self
            .panel_record(panel_id)
            .map(|r| r.generation)
            .ok_or_else(|| format!("unknown panel '{panel_id}'"))?;
        self.send_command(HostCommand::SetTitle {
            panel_id: panel_id.to_string(),
            generation: gen,
            title: title.to_string(),
        })
    }

    pub fn set_address_bar_visible(&self, panel_id: &str, visible: bool) -> Result<(), String> {
        let gen = self
            .panel_record(panel_id)
            .map(|r| r.generation)
            .ok_or_else(|| format!("unknown panel '{panel_id}'"))?;
        self.send_command(HostCommand::SetAddressBarVisible {
            panel_id: panel_id.to_string(),
            generation: gen,
            visible,
        })
    }

    pub fn close_panel(&self, panel_id: &str) -> Result<(), String> {
        let gen = self
            .panel_record(panel_id)
            .map(|r| r.generation)
            .ok_or_else(|| format!("unknown panel '{panel_id}'"))?;
        self.send_command(HostCommand::ClosePanel {
            panel_id: panel_id.to_string(),
            generation: gen,
        })
    }

    /// Query live COM/Win32 diagnostics for `panel_id` from the child STA thread.
    pub fn query_diagnostics(
        &self,
        panel_id: &str,
        timeout: Duration,
    ) -> Result<HostEvent, String> {
        let gen = self
            .panel_record(panel_id)
            .map(|r| r.generation)
            .ok_or_else(|| format!("unknown panel '{panel_id}'"))?;
        let key = (panel_id.to_string(), gen);
        if let Ok(mut st) = self.shared.0.lock() {
            st.diagnostics.remove(&key);
        }
        self.send_command(HostCommand::QueryDiagnostics {
            panel_id: panel_id.to_string(),
            generation: gen,
        })?;
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.shared;
        let mut st = lock
            .lock()
            .map_err(|_| "shared lock poisoned".to_string())?;
        loop {
            if let Some(ev) = st.diagnostics.remove(&key) {
                return Ok(ev);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!(
                    "timed out waiting for diagnostics on panel '{panel_id}'"
                ));
            }
            let (next_st, _) = cv
                .wait_timeout(st, deadline - now)
                .map_err(|_| "condvar poisoned".to_string())?;
            st = next_st;
        }
    }

    /// Wait until `pred` holds on the panel record (or `timeout` expires).
    pub fn wait_for_panel_record<F>(
        &self,
        panel_id: &str,
        timeout: Duration,
        mut pred: F,
    ) -> Option<WebPanelRuntimeRecord>
    where
        F: FnMut(&WebPanelRuntimeRecord) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().ok()?;
        loop {
            if let Some(rec) = st.registry.get(panel_id) {
                if pred(rec) {
                    return Some(rec.clone());
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (next_st, _) = cv.wait_timeout(st, deadline - now).ok()?;
            st = next_st;
        }
    }

    /// Wait until `panel_id` has a parent-verified 5-field `WindowIdentity`.
    pub fn wait_for_verified_identity(
        &self,
        panel_id: &str,
        timeout: Duration,
    ) -> Option<WindowIdentity> {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().ok()?;
        loop {
            if let Some(id) = st.verified_identities.get(panel_id) {
                return Some(id.clone());
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (next_st, _) = cv.wait_timeout(st, deadline - now).ok()?;
            st = next_st;
        }
    }

    /// Step-3 ordered shutdown:
    /// 1. Send `HostCommand::Shutdown` and close the parent→child command pipe (EOF signal).
    /// 2. Wait up to `timeout` (3 s in production) for `HostShutdownComplete` and child exit.
    /// 3. Close/drop the Job Object handle (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), guaranteeing
    ///    termination even if the child is hung.
    pub fn shutdown(&self, timeout: Duration) -> ShutdownOutcome {
        let mut running = {
            let Ok(mut guard) = self.child.lock() else {
                return ShutdownOutcome::default();
            };
            let Some(child) = guard.take() else {
                return ShutdownOutcome::default();
            };
            child
        };

        if let Ok(mut st) = self.shared.0.lock() {
            st.shutting_down = true;
        }

        // Send explicit Shutdown command and close `cmd_tx` so writer exits and closes pipe (EOF).
        if let Some(tx) = running.cmd_tx.take() {
            let _ = tx.send(HostCommand::Shutdown);
            drop(tx);
        }

        let deadline = Instant::now() + timeout;
        let remaining_ms = || {
            let now = Instant::now();
            if now >= deadline {
                0u32
            } else {
                (deadline - now).as_millis().min(u32::MAX as u128) as u32
            }
        };

        // Wait for child process exit up to the bounded timeout.
        let wait_ms = remaining_ms();
        // SAFETY: `running.process.raw()` is a valid owned process handle.
        let child_exited =
            unsafe { WaitForSingleObject(running.process.raw(), wait_ms) == WAIT_OBJECT_0 };

        let graceful_ipc_ack = self
            .shared
            .0
            .lock()
            .ok()
            .is_some_and(|s| s.shutdown_complete.is_some());

        // Close/drop Job Object handle (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` kills hung child).
        drop(running.job.take());

        // If the child had not exited before job close, give the OS a short moment to reap it.
        if !child_exited {
            // SAFETY: `running.process.raw()` is still valid until dropped below.
            let _ = unsafe { WaitForSingleObject(running.process.raw(), 1_000) };
        }

        clear_active_web_panel_child_pid(running.pid);
        if let Some(w) = running.writer_thread.take() {
            let _ = w.join();
        }
        if let Some(r) = running.reader_thread.take() {
            let _ = r.join();
        }
        drop(running.process);

        if let Ok(mut st) = self.shared.0.lock() {
            st.registry.mark_all_stopped();
            st.verified_identities.clear();
            st.panel_controls.clear();
            st.child_exited = true;
        }

        ShutdownOutcome {
            was_running: true,
            graceful_ipc_ack,
            child_exited_before_job_close: child_exited,
            timed_out: !child_exited,
        }
    }

    /// Crash-cleanup test helper: close ONLY the Job Object handle without sending
    /// `HostCommand::Shutdown`, simulating an unexpected parent crash so tests can
    /// verify `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` terminates `--web-panel-host`.
    pub fn close_job_object_without_graceful_shutdown(&self) -> Option<u32> {
        let mut guard = self.child.lock().ok()?;
        let child = guard.as_mut()?;
        let pid = child.pid;
        drop(child.job.take());
        Some(pid)
    }
}

impl Drop for WebPanelSupervisor {
    fn drop(&mut self) {
        let _ = self.shutdown(Duration::from_secs(3));
    }
}

fn spawn_child_process(
    host_gen: u64,
    exe_path: &std::path::Path,
    udf_override: Option<&std::path::Path>,
    extra_args: &[String],
    shared: Arc<(Mutex<SharedState>, Condvar)>,
) -> Result<RunningChild, String> {
    // Two one-way anonymous pipes:
    //   parent -> child commands: `cmd_read` (inherited), `cmd_write` (non-inherited)
    //   child -> parent events:   `evt_read` (non-inherited), `evt_write` (inherited)
    let (cmd_read, cmd_write) = create_one_way_pipe(true, false)?;
    let (evt_read, evt_write) = create_one_way_pipe(false, true)?;

    // Build command line using Win32 CommandLineToArgvW quoting rules:
    // <exe> --web-panel-host --ipc-in <h> --ipc-out <h> [--udf <path>] ...
    let mut cmdline = format!(
        "{} --web-panel-host --ipc-in {} --ipc-out {}",
        quote_win32_arg(&exe_path.to_string_lossy()),
        cmd_read.as_usize(),
        evt_write.as_usize()
    );
    if let Some(udf) = udf_override {
        cmdline.push_str(" --udf ");
        cmdline.push_str(&quote_win32_arg(&udf.to_string_lossy()));
    }
    for arg in extra_args {
        cmdline.push(' ');
        cmdline.push_str(&quote_win32_arg(arg));
    }

    let app_wide: Vec<u16> = exe_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut cmdline_wide: Vec<u16> = OsString::from(&cmdline)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    // Job Object with JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
    // SAFETY: `CreateJobObjectW` and `SetInformationJobObject` use valid local structs.
    let job = unsafe {
        let h = CreateJobObjectW(None, PCWSTR::null())
            .map_err(|e| format!("CreateJobObjectW failed: {e}"))?;
        let job_owned = OwnedHandle::new(h);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job_owned.raw(),
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .map_err(|e| format!("SetInformationJobObject(KILL_ON_JOB_CLOSE) failed: {e}"))?;
        job_owned
    };

    // Build STARTUPINFOEXW with TWO attributes:
    // 1. PROC_THREAD_ATTRIBUTE_HANDLE_LIST whitelisting ONLY the two child pipe ends.
    // 2. PROC_THREAD_ATTRIBUTE_JOB_LIST assigning the child to the Job Object atomically
    //    at process creation (closing the parent-crash window before AssignProcessToJobObject).
    let mut inherited_handles = [cmd_read.raw(), evt_write.raw()];
    let mut job_handles = [job.raw()];
    let mut attr_size = 0usize;
    // SAFETY: First call with None queries required buffer size for 2 attributes.
    let _ = unsafe { InitializeProcThreadAttributeList(None, 2, None, &mut attr_size) };
    if attr_size == 0 {
        return Err("InitializeProcThreadAttributeList returned 0 size".to_string());
    }
    // Allocate aligned buffer for the attribute list.
    let words = attr_size.div_ceil(std::mem::size_of::<usize>());
    let mut attr_buf = vec![0usize; words];
    let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(attr_buf.as_mut_ptr() as *mut c_void);

    // SAFETY: `attr_buf` has at least `attr_size` bytes and usize alignment.
    unsafe {
        InitializeProcThreadAttributeList(Some(attr_list), 2, None, &mut attr_size)
            .map_err(|e| format!("InitializeProcThreadAttributeList failed: {e}"))?;
    }

    let update_handles_res = unsafe {
        UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            Some(inherited_handles.as_mut_ptr() as *const c_void),
            std::mem::size_of_val(&inherited_handles),
            None,
            None,
        )
    };
    if let Err(e) = update_handles_res {
        unsafe { DeleteProcThreadAttributeList(attr_list) };
        return Err(format!(
            "UpdateProcThreadAttribute(HANDLE_LIST) failed: {e}"
        ));
    }

    let update_job_res = unsafe {
        UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
            Some(job_handles.as_mut_ptr() as *const c_void),
            std::mem::size_of_val(&job_handles),
            None,
            None,
        )
    };
    if let Err(e) = update_job_res {
        unsafe { DeleteProcThreadAttributeList(attr_list) };
        return Err(format!("UpdateProcThreadAttribute(JOB_LIST) failed: {e}"));
    }

    let mut startup_ex: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup_ex.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    startup_ex.lpAttributeList = attr_list;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_NO_WINDOW;
    // SAFETY: `app_wide`, `cmdline_wide`, `startup_ex`, `attr_buf`, `inherited_handles`,
    // and `job_handles` remain alive for the entire synchronous `CreateProcessW` call.
    let created = unsafe {
        CreateProcessW(
            PCWSTR(app_wide.as_ptr()),
            Some(PWSTR(cmdline_wide.as_mut_ptr())),
            None,
            None,
            true, // inherit ONLY handles listed in PROC_THREAD_ATTRIBUTE_HANDLE_LIST
            flags,
            None,
            PCWSTR::null(),
            &startup_ex.StartupInfo,
            &mut pi,
        )
    };
    // Always clean up attribute list and close parent's copies of child pipe ends immediately.
    unsafe { DeleteProcThreadAttributeList(attr_list) };
    drop(cmd_read);
    drop(evt_write);

    if let Err(e) = created {
        return Err(format!("CreateProcessW(--web-panel-host) failed: {e}"));
    }

    // Verify the suspended child is in our Job Object BEFORE resuming so zero child code
    // can ever execute outside job supervision.
    let mut in_job = windows::core::BOOL(0);
    // SAFETY: `pi.hProcess` and `job` are valid handles.
    let job_check = unsafe { IsProcessInJob(pi.hProcess, Some(job.raw()), &mut in_job) };
    if job_check.is_err() || !in_job.as_bool() {
        unsafe {
            let _ = TerminateProcess(pi.hProcess, 1);
            let _ = CloseHandle(pi.hThread);
            let _ = CloseHandle(pi.hProcess);
        }
        return Err(match job_check {
            Err(e) => format!("IsProcessInJob verification failed: {e}"),
            Ok(()) => "child process was not in expected Job Object before resume".to_string(),
        });
    }

    let child_pid = pi.dwProcessId;
    // Publish the child PID BEFORE resuming the child thread so neither exclusion checks nor
    // an immediate reader-EOF `clear_active_web_panel_child_pid` can race ahead of publication.
    set_active_web_panel_child_pid(child_pid);

    // SAFETY: `pi.hThread` is the suspended main thread of the newly assigned child.
    let resume_res = unsafe { ResumeThread(pi.hThread) };
    if resume_res == u32::MAX {
        clear_active_web_panel_child_pid(child_pid);
        unsafe {
            let _ = TerminateProcess(pi.hProcess, 1);
            let _ = CloseHandle(pi.hThread);
            let _ = CloseHandle(pi.hProcess);
        }
        return Err("ResumeThread(--web-panel-host) failed".to_string());
    }
    unsafe {
        let _ = CloseHandle(pi.hThread);
    }

    let process = OwnedHandle::new(pi.hProcess);

    // Spawn dedicated non-blocking writer thread (parent -> child commands).
    let (cmd_tx, cmd_rx) = mpsc::channel::<HostCommand>();
    let writer_thread = std::thread::Builder::new()
        .name("web-panel-ipc-writer".into())
        .spawn(move || {
            let cmd_write = cmd_write;
            while let Ok(cmd) = cmd_rx.recv() {
                match encode_ipc_line(&cmd) {
                    Ok(bytes) => {
                        if let Err(e) = write_all_pipe(cmd_write.raw(), &bytes) {
                            tracing::debug!(error = %e, "web-panel-ipc-writer pipe closed");
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "dropping invalid/oversized web-panel IPC command");
                    }
                }
            }
            // Dropping `cmd_write` here closes the pipe write end -> child sees EOF!
            drop(cmd_write);
        })
        .map_err(|e| {
            clear_active_web_panel_child_pid(child_pid);
            format!("failed to spawn web-panel-ipc-writer: {e}")
        })?;

    // Spawn dedicated non-blocking reader thread (child -> parent events).
    let reader_shared = shared.clone();
    let reader_thread = std::thread::Builder::new()
        .name("web-panel-ipc-reader".into())
        .spawn(move || {
            let mut reader = BoundedPipeLineReader::new(evt_read);
            loop {
                match reader.read_line() {
                    Ok(Some(line)) => match decode_ipc_line::<HostEvent>(&line) {
                        Ok(event) => handle_child_event(host_gen, child_pid, event, &reader_shared),
                        Err(e) => {
                            tracing::warn!(error = %e, "ignoring malformed web-panel IPC event");
                        }
                    },
                    Ok(None) => {
                        // Pipe EOF: child exited.
                        handle_reader_disconnect(host_gen, child_pid, &reader_shared);
                        break;
                    }
                    Err(e @ crate::core::web_panel::IpcFrameError::FrameTooLarge { .. }) => {
                        // Oversized frame was drained to `\n`/EOF by `BoundedPipeLineReader`;
                        // log and keep reading so a live child is never misclassified as exited.
                        tracing::warn!(error = %e, "dropping oversized web-panel IPC event frame");
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "web-panel-ipc-reader error; stopping");
                        handle_reader_disconnect(host_gen, child_pid, &reader_shared);
                        break;
                    }
                }
            }
        })
        .map_err(|e| {
            clear_active_web_panel_child_pid(child_pid);
            format!("failed to spawn web-panel-ipc-reader: {e}")
        })?;

    Ok(RunningChild {
        host_generation: host_gen,
        pid: child_pid,
        job: Some(job),
        process,
        cmd_tx: Some(cmd_tx),
        writer_thread: Some(writer_thread),
        reader_thread: Some(reader_thread),
    })
}

fn handle_reader_disconnect(
    host_gen: u64,
    child_pid: u32,
    shared: &Arc<(Mutex<SharedState>, Condvar)>,
) {
    let (lock, cv) = &**shared;
    if let Ok(mut st) = lock.lock() {
        if st.host_generation != host_gen {
            // Stale reader from a superseded child generation: never corrupt the new host's state.
            clear_active_web_panel_child_pid(child_pid);
            return;
        }
        st.child_exited = true;
        if !st.shutting_down {
            st.registry
                .mark_child_crashed("Web panel host process exited unexpectedly.");
            st.verified_identities.clear();
            st.panel_controls.clear();
        }
        cv.notify_all();
    }
    clear_active_web_panel_child_pid(child_pid);
}

fn handle_child_event(
    host_gen: u64,
    child_pid: u32,
    event: HostEvent,
    shared: &Arc<(Mutex<SharedState>, Condvar)>,
) {
    // Capture & verify 5-field `WindowIdentity` outside the mutex when a panel window is created.
    let verified_id = match &event {
        HostEvent::PanelWindowCreated { hwnd, .. } if *hwnd != 0 => {
            capture_window_identity(HWND(*hwnd as *mut _)).filter(|id| {
                id.pid == child_pid && id.class_name.eq_ignore_ascii_case(WEB_PANEL_HOST_CLASS)
            })
        }
        _ => None,
    };

    let (lock, cv) = &**shared;
    if let Ok(mut st) = lock.lock() {
        if st.host_generation != host_gen {
            // Ignore late IPC events from a previous host generation.
            return;
        }
        if st.recent_events.len() >= 256 {
            st.recent_events.pop_front();
        }
        st.recent_events.push_back(event.clone());

        match &event {
            HostEvent::HostReady {
                pid,
                runtime_version,
                comctl_v6,
            } => {
                st.host_ready = Some((*pid, runtime_version.clone(), *comctl_v6));
            }
            HostEvent::PanelWindowCreated {
                panel_id,
                generation,
                edit_hwnd,
                go_button_hwnd,
                ..
            } => {
                if let Some(id) = verified_id {
                    if st.registry.apply_event(&event) {
                        st.verified_identities.insert(panel_id.clone(), id);
                        st.panel_controls
                            .insert(panel_id.clone(), (*edit_hwnd, *go_button_hwnd));
                    }
                } else {
                    tracing::warn!(
                        panel_id = %panel_id,
                        generation = *generation,
                        "rejecting PanelWindowCreated: failed to verify 5-field WindowIdentity for Web panel HWND"
                    );
                }
            }
            HostEvent::PanelClosed {
                panel_id,
                generation,
            } => {
                if st.registry.apply_event(&event) {
                    st.verified_identities.remove(panel_id);
                    st.panel_controls.remove(panel_id);
                    st.diagnostics.remove(&(panel_id.clone(), *generation));
                }
            }
            HostEvent::PanelDiagnostics {
                panel_id,
                generation,
                ..
            } => {
                st.diagnostics
                    .insert((panel_id.clone(), *generation), event.clone());
            }
            HostEvent::HostShutdownComplete {
                waited_for_browser_exit,
                browser_exited,
            } => {
                st.shutdown_complete = Some((*waited_for_browser_exit, *browser_exited));
            }
            HostEvent::PanelStateChanged { .. } | HostEvent::PanelUrlChanged { .. } => {
                let _ = st.registry.apply_event(&event);
            }
            HostEvent::HostError { message } => {
                tracing::warn!(message = %message, "web-panel-host error");
            }
        }
        cv.notify_all();
    }
}

/// Quote a single command-line argument according to standard Win32 `CommandLineToArgvW`
/// rules so spaces, embedded quotes, and trailing backslashes (e.g. `C:\Temp\udf\`) can
/// never escape a closing quote or swallow subsequent arguments.
pub(crate) fn quote_win32_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.bytes().any(|b| matches!(b, b' ' | b'\t' | b'"')) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            backslashes = 0;
            out.push('"');
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reference implementation of Win32 `CommandLineToArgvW` argv splitting (for args after argv[0]).
    fn split_win32_cmdline(cmdline: &str) -> Vec<String> {
        let mut args = Vec::new();
        let chars: Vec<char> = cmdline.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
                i += 1;
            }
            if i >= chars.len() {
                break;
            }
            let mut cur = String::new();
            let mut in_quotes = false;
            while i < chars.len() {
                if !in_quotes && (chars[i] == ' ' || chars[i] == '\t') {
                    break;
                }
                if chars[i] == '\\' {
                    let mut bs = 0;
                    while i < chars.len() && chars[i] == '\\' {
                        bs += 1;
                        i += 1;
                    }
                    if i < chars.len() && chars[i] == '"' {
                        for _ in 0..(bs / 2) {
                            cur.push('\\');
                        }
                        if bs % 2 == 1 {
                            cur.push('"');
                        } else {
                            in_quotes = !in_quotes;
                        }
                        i += 1;
                    } else {
                        for _ in 0..bs {
                            cur.push('\\');
                        }
                    }
                } else if chars[i] == '"' {
                    in_quotes = !in_quotes;
                    i += 1;
                } else {
                    cur.push(chars[i]);
                    i += 1;
                }
            }
            args.push(cur);
        }
        args
    }

    #[test]
    fn win32_cmdline_quoting_handles_spaces_trailing_backslashes_and_quotes() {
        let cases = [
            r"C:\Temp\udf\",
            r"C:\My Folder\udf\",
            r"C:\My Folder\udf\\",
            r#"C:\My "Quoted" Folder\udf\"#,
            r"C:\Program Files\ZoneFlow\screenlayout.exe",
            "",
        ];
        for raw in cases {
            let cmdline = format!(
                "{} --web-panel-host --udf {} --test-hang-on-shutdown",
                quote_win32_arg(r"C:\Program Files\ZoneFlow\screenlayout.exe"),
                quote_win32_arg(raw)
            );
            let parsed = split_win32_cmdline(&cmdline);
            assert_eq!(
                parsed,
                vec![
                    r"C:\Program Files\ZoneFlow\screenlayout.exe".to_string(),
                    "--web-panel-host".to_string(),
                    "--udf".to_string(),
                    raw.to_string(),
                    "--test-hang-on-shutdown".to_string(),
                ],
                "round-trip failed for raw={raw:?}, cmdline={cmdline:?}"
            );
        }
    }

    #[test]
    fn handle_child_event_rejects_unverified_panel_window_created() {
        let shared = Arc::new((Mutex::new(SharedState::default()), Condvar::new()));
        let gen = {
            let mut st = shared.0.lock().unwrap();
            st.registry
                .begin_open("p1", "Panel 1", "https://example.com", false)
        };
        // Pass a bogus HWND (0x1234) that cannot verify against child_pid=999999.
        handle_child_event(
            0,
            999_999,
            HostEvent::PanelWindowCreated {
                panel_id: "p1".into(),
                generation: gen,
                hwnd: 0x1234,
                edit_hwnd: 0x5678,
                go_button_hwnd: 0x9abc,
            },
            &shared,
        );
        let st = shared.0.lock().unwrap();
        let rec = st.registry.get("p1").expect("panel record exists");
        assert_eq!(
            rec.hwnd, None,
            "unverified HWND must not be stored in registry"
        );
        assert!(!st.verified_identities.contains_key("p1"));
        assert!(!st.panel_controls.contains_key("p1"));
    }

    #[test]
    fn handle_reader_disconnect_marks_open_panels_crashed_and_clears_identities() {
        let shared = Arc::new((Mutex::new(SharedState::default()), Condvar::new()));
        {
            let mut st = shared.0.lock().unwrap();
            st.registry
                .begin_open("p1", "Panel 1", "https://example.com", false);
            st.panel_controls.insert("p1".into(), (11, 22));
            st.verified_identities.insert(
                "p1".into(),
                WindowIdentity {
                    hwnd: 1,
                    pid: 4242,
                    process_creation_time: 100,
                    exe_path_normalized: "c:/screenlayout.exe".into(),
                    class_name: WEB_PANEL_HOST_CLASS.into(),
                },
            );
        }
        handle_reader_disconnect(0, 4242, &shared);
        let st = shared.0.lock().unwrap();
        assert!(st.child_exited);
        assert!(st.verified_identities.is_empty());
        assert!(st.panel_controls.is_empty());
        let rec = st.registry.get("p1").expect("panel record exists");
        assert_eq!(rec.state, crate::core::web_panel::WebPanelState::Failed);
    }

    #[test]
    fn stale_host_generation_events_and_disconnect_do_not_corrupt_new_host_state() {
        let shared = Arc::new((Mutex::new(SharedState::default()), Condvar::new()));
        let gen = {
            let mut st = shared.0.lock().unwrap();
            st.host_generation = 2;
            st.host_ready = Some((2002, Some("130.0.0.0".into()), true));
            let g = st
                .registry
                .begin_open("p1", "Panel 1", "https://example.com", false);
            st.panel_controls.insert("p1".into(), (11, 22));
            st.verified_identities.insert(
                "p1".into(),
                WindowIdentity {
                    hwnd: 1,
                    pid: 2002,
                    process_creation_time: 200,
                    exe_path_normalized: "c:/screenlayout.exe".into(),
                    class_name: WEB_PANEL_HOST_CLASS.into(),
                },
            );
            g
        };

        // Late event from superseded host generation 1 must be completely ignored.
        handle_child_event(
            1,
            1001,
            HostEvent::HostReady {
                pid: 1001,
                runtime_version: Some("120.0.0.0".into()),
                comctl_v6: false,
            },
            &shared,
        );
        handle_child_event(
            1,
            1001,
            HostEvent::PanelStateChanged {
                panel_id: "p1".into(),
                generation: gen,
                state: crate::core::web_panel::WebPanelState::Failed,
                current_url: None,
                error_kind: Some(crate::core::web_panel::WebPanelErrorKind::HostError),
                error: Some("stale crash".into()),
            },
            &shared,
        );
        // Late reader disconnect from superseded host generation 1 must not mark gen 2 exited.
        handle_reader_disconnect(1, 1001, &shared);

        let st = shared.0.lock().unwrap();
        assert_eq!(st.host_generation, 2);
        assert!(!st.child_exited);
        assert_eq!(st.host_ready.as_ref().map(|(pid, _, _)| *pid), Some(2002));
        assert!(st.verified_identities.contains_key("p1"));
        assert!(st.panel_controls.contains_key("p1"));
        assert!(st.recent_events.is_empty());
        let rec = st.registry.get("p1").expect("panel record exists");
        assert_eq!(rec.state, crate::core::web_panel::WebPanelState::Starting);
    }

    #[test]
    fn teardown_unready_child_policy_never_kills_newer_or_ready_host() {
        // Matching generation, not ready -> allowed to tear down.
        assert!(should_teardown_child_for_generation(Some(1), 1, false, 1));
        // Older caller (gen 1) timing out after gen 2 already started -> must NOT tear down.
        assert!(!should_teardown_child_for_generation(Some(2), 2, false, 1));
        assert!(!should_teardown_child_for_generation(Some(2), 2, true, 1));
        // Shared generation already bumped ahead of child slot -> must NOT tear down.
        assert!(!should_teardown_child_for_generation(Some(1), 2, false, 1));
        // Host just became ready before teardown lock acquired -> must NOT tear down.
        assert!(!should_teardown_child_for_generation(Some(1), 1, true, 1));
        // No child present -> nothing to tear down.
        assert!(!should_teardown_child_for_generation(None, 1, false, 1));
    }
}
