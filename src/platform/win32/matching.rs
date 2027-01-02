//! Window enumeration, path matching, and zone-to-process resolution.

use super::window::{is_real_window_min_inner, process_path, window_title};
use crate::core::config::Zone;
use crate::core::engine_core::{CandidateWindow, Rect};
use std::collections::HashSet;
use windows::core::BOOL;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, HWND, LPARAM, RECT,
};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow,
};

/// Normalize a Windows path for case-insensitive comparison: trim surrounding
/// whitespace, convert `/` separators to `\`, and lowercase. Used for the AHK
/// `matchType: path` parity (§2c / T3).
pub(super) fn normalize_path(path: &str) -> String {
    path.trim().replace('/', "\\").to_lowercase()
}

/// Context for `EnumWindows`: strict full-path candidates only. There is no
/// exe-name or title comparison here — window identity is established solely
/// by the owning process's full image path (Decision 4).
struct FindCtx<'a> {
    /// Normalized candidate full paths (case/separator normalized once).
    candidates: Vec<String>,
    /// Minimum real-window size in pixels (from `settings.min_window_px`).
    min_px: i32,
    /// When true, minimized (iconic) windows are eligible via their normal
    /// rect (see [`is_real_window_min_allow_iconic`]); arrange sites only.
    allow_iconic: bool,
    /// HWNDs excluded from tiling (docked windows and Make-Room targets).
    excluded_hwnds: &'a HashSet<isize>,
    /// First matching window handle.
    found: Option<HWND>,
}

// SAFETY: this callback is only ever handed to `EnumWindows` by
// `find_window_by_paths_min_inner`, which invokes it on the calling thread with a valid
// `HWND` and with `lparam` set to the address of a live `FindCtx`. We dereference
// that pointer only while the callback runs, before the caller returns and drops
// the context. Returning `BOOL(1)` continues enumeration; `BOOL(0)` stops it.
// Any other caller must uphold the same `lparam` contract.
unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut FindCtx<'_>);
    if ctx.excluded_hwnds.contains(&(hwnd.0 as isize)) {
        return BOOL(1);
    }
    if !is_real_window_min_inner(hwnd, ctx.min_px, ctx.allow_iconic) {
        return BOOL(1);
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    let mut class_buf = [0u16; 257];
    let cn = GetClassNameW(hwnd, &mut class_buf);
    let class_name = String::from_utf16_lossy(&class_buf[..(cn as usize).min(class_buf.len())]);
    if crate::platform::web_panel::is_web_panel_host_window(pid, &class_name) {
        return BOOL(1);
    }
    let Some(path) = process_path(pid) else {
        return BOOL(1);
    };
    if path_matches(&path, &ctx.candidates) {
        ctx.found = Some(hwnd);
        return BOOL(0);
    }
    BOOL(1)
}

/// Pure strict-path predicate: does `process_path` equal any normalized
/// candidate? No exe-name or title fallback exists by design (Decision 4).
pub(super) fn path_matches(process_path: &str, normalized_candidates: &[String]) -> bool {
    let normalized = normalize_path(process_path);
    normalized_candidates.iter().any(|c| c == &normalized)
}

/// Find a window whose owning process image path exactly matches one of
/// `candidates` (case-insensitive, `/` and `\` normalized). `min_px` is the
/// minimum real-window size from `settings.min_window_px`.
pub fn find_window_by_paths_min(candidates: &[String], min_px: i32) -> Option<HWND> {
    let empty = HashSet::new();
    find_window_by_paths_min_inner(candidates, min_px, false, &empty)
}

/// Like [`find_window_by_paths_min`], skipping any HWND in `excluded_hwnds`.
pub fn find_window_by_paths_min_excluding(
    candidates: &[String],
    min_px: i32,
    excluded_hwnds: &HashSet<isize>,
) -> Option<HWND> {
    find_window_by_paths_min_inner(candidates, min_px, false, excluded_hwnds)
}

/// Like [`find_window_by_paths_min`], but minimized (iconic) windows are
/// also eligible via their normal rect (see
/// [`is_real_window_min_allow_iconic`]). Arrange sites only: a minimized
/// window found here is restored by the mover before placement.
pub fn find_window_by_paths_min_restoring(candidates: &[String], min_px: i32) -> Option<HWND> {
    let empty = HashSet::new();
    find_window_by_paths_min_inner(candidates, min_px, true, &empty)
}

/// Like [`find_window_by_paths_min_restoring`], skipping any HWND in `excluded_hwnds`.
pub fn find_window_by_paths_min_restoring_excluding(
    candidates: &[String],
    min_px: i32,
    excluded_hwnds: &HashSet<isize>,
) -> Option<HWND> {
    find_window_by_paths_min_inner(candidates, min_px, true, excluded_hwnds)
}

fn find_window_by_paths_min_inner(
    candidates: &[String],
    min_px: i32,
    allow_iconic: bool,
    excluded_hwnds: &HashSet<isize>,
) -> Option<HWND> {
    if candidates.is_empty() {
        return None;
    }
    let normalized: Vec<String> = candidates.iter().map(|c| normalize_path(c)).collect();
    let mut ctx = FindCtx {
        candidates: normalized,
        min_px,
        allow_iconic,
        excluded_hwnds,
        found: None,
    };
    // SAFETY: `ctx` is a live stack local for the whole call. Its address is
    // passed as `LPARAM` to `EnumWindows`, whose callback casts it back to
    // `&mut FindCtx`. `EnumWindows` is synchronous, so the pointer is valid for
    // every callback invocation and `ctx` is not moved or dropped until it returns.
    unsafe {
        if let Err(e) = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut _ as isize)) {
            tracing::warn!(error = %e, "EnumWindows failed during window lookup");
        }
    }
    ctx.found
}

/// Context for `EnumWindows` when collecting every eligible top-level window
/// for launcher attribution. No job filtering happens in the callback — the
/// pure [`filter_job_windows`] applies the authoritative PID set afterwards so
/// that rule is unit-testable with an injected PID→windows map.
struct JobWindowCtx {
    min_px: i32,
    /// When true, minimized (iconic) windows are eligible via their normal
    /// rect (see [`is_real_window_min_allow_iconic`]); launcher attribution
    /// only — rect/iconic consumers keep the strict enumeration.
    allow_iconic: bool,
    windows: Vec<CandidateWindow>,
}

// SAFETY: this callback is only handed to `EnumWindows` by
// `enumerate_real_windows_inner`, which passes the address of a live
// `JobWindowCtx` as `lparam`. The pointer is dereferenced only while the
// synchronous callback runs, before the caller drops the context. Returning
// `BOOL(1)` continues enumeration.
unsafe extern "system" fn enum_job_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut JobWindowCtx);
    if !is_real_window_min_inner(hwnd, ctx.min_px, ctx.allow_iconic) {
        return BOOL(1);
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));

    let mut class_buf = [0u16; 256];
    let n = GetClassNameW(hwnd, &mut class_buf);
    let class = String::from_utf16_lossy(&class_buf[..(n as usize).min(class_buf.len())]);
    if crate::platform::web_panel::is_web_panel_host_window(pid, &class) {
        return BOOL(1);
    }
    let process_path = process_path(pid).unwrap_or_default();

    // F3: capture the outer rect so zone-stack membership can be decided
    // without a second enumeration. Failure leaves a zero rect (the
    // centre test then uses the top-left point; the window still passed
    // the real-window size filter above, so this is only a race guard).
    let mut wr = RECT::default();
    let rect = if GetWindowRect(hwnd, &mut wr).is_ok() {
        Rect {
            x: wr.left,
            y: wr.top,
            w: wr.right - wr.left,
            h: wr.bottom - wr.top,
        }
    } else {
        Rect::default()
    };

    ctx.windows.push(CandidateWindow {
        hwnd: hwnd.0 as isize,
        pid,
        class,
        process_path,
        title: window_title(hwnd),
        rect,
    });
    BOOL(1)
}

/// Enumerate every eligible top-level window with the facts needed for job
/// attribution (PID, class, process path, title). Filtering by the job's PID
/// set is deliberately left to the pure [`filter_job_windows`] helper.
///
/// Strict variant: minimized (iconic) windows are missed (their
/// `GetWindowRect` is the small minimized rect). This is the variant for
/// rect/iconic consumers (zone cycle, snap-assist facts), which apply their
/// own explicit iconic/cloaked filters.
pub fn enumerate_real_windows(min_px: i32) -> Vec<CandidateWindow> {
    enumerate_real_windows_inner(min_px, false)
}

/// Like [`enumerate_real_windows`], but minimized (iconic) windows are also
/// eligible via their normal rect (see [`is_real_window_min_allow_iconic`]);
/// cloaked-minimized windows remain ineligible. Launcher attribution only:
/// the attribution path (`filter_job_windows` / `decide_attribution` /
/// `describe_windows`) decides on PID/class/path/title only, never on the
/// rect, so an iconic candidate's minimized `GetWindowRect` is harmless
/// there, and the mover restores the window before placement. Rect/iconic
/// consumers must keep using the strict [`enumerate_real_windows`].
pub fn enumerate_real_windows_allow_iconic(min_px: i32) -> Vec<CandidateWindow> {
    enumerate_real_windows_inner(min_px, true)
}

fn enumerate_real_windows_inner(min_px: i32, allow_iconic: bool) -> Vec<CandidateWindow> {
    let mut ctx = JobWindowCtx {
        min_px,
        allow_iconic,
        windows: Vec::new(),
    };
    // SAFETY: `ctx` is a live stack local for the whole call. Its address is
    // passed as `LPARAM` to `EnumWindows`, whose callback casts it back to
    // `&mut JobWindowCtx`. `EnumWindows` is synchronous, so the pointer is valid
    // for every callback invocation and `ctx` is not dropped until it returns.
    unsafe {
        if let Err(e) = EnumWindows(
            Some(enum_job_window_proc),
            LPARAM(&mut ctx as *mut _ as isize),
        ) {
            tracing::warn!(error = %e, "EnumWindows failed during launcher attribution");
        }
    }
    ctx.windows
}

/// Where a resolved candidate path came from. Recorded for diagnostics and
/// tests; it never affects window matching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolutionSource {
    ExactConfig,
    RunningProcess,
    LaunchedProcess,
}

/// Resolution of a zone's assignment to candidate full paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ZoneResolution {
    /// Both `exe` and `path` are empty — nothing assigned.
    Unassigned,
    /// `exe` is set but no full path could be obtained in attach mode.
    Unresolved,
    /// A pathless legacy assignment matched MORE THAN ONE distinct full path.
    /// We refuse to pick an arbitrary installation (Finding 2). This is a
    /// resolution-time ambiguity, not a window-matching fallback: strict
    /// full-path matching is unchanged.
    Ambiguous { paths: Vec<String> },
    /// One or more candidate full paths, with the source they came from.
    Resolved {
        candidates: Vec<String>,
        source: ResolutionSource,
    },
}

/// Why a zone could not be arranged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoneFailure {
    Unassigned,
    Unresolved,
    /// A pathless legacy assignment resolved to multiple distinct installations.
    AmbiguousPath,
    /// A launcher script produced more than one eligible application window.
    AmbiguousWindow,
    NotRunning,
    NoEligibleWindow,
    LaunchFailed,
    /// Invalid launcher script path / command interpreter / job setup.
    LauncherFailed,
}

/// Outcome of executing one zone. `launched` is true only when this call
/// actually spawned a process — never a statement of intent. It is carried on
/// **both** variants so a launch that produced no eligible window is still
/// recorded as having launched (Decision 6/7: accurate per-zone outcomes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ZoneExecution {
    Snapped {
        message: String,
        launched: bool,
        /// The window that was snapped (raw HWND value), set at the sole
        /// construction site in `arrange_and_apply` so callers can record
        /// last-known-zone memory for the window's actual exe.
        hwnd: isize,
    },
    Failed {
        failure: ZoneFailure,
        message: String,
        launched: bool,
    },
}

impl ZoneExecution {
    pub fn message(&self) -> &str {
        match self {
            Self::Snapped { message, .. } | Self::Failed { message, .. } => message,
        }
    }

    pub fn is_success(&self) -> bool {
        matches!(self, Self::Snapped { .. })
    }

    /// Whether this zone's execution actually spawned a process, regardless of
    /// whether it ended in success or failure.
    pub fn launched(&self) -> bool {
        match self {
            Self::Snapped { launched, .. } | Self::Failed { launched, .. } => *launched,
        }
    }

    /// Test-only accessor so outcome assertions can name the failure variant
    /// without destructuring the whole enum in every test.
    #[cfg(test)]
    pub fn failure_for_test(&self) -> Option<ZoneFailure> {
        match self {
            Self::Failed { failure, .. } => Some(*failure),
            Self::Snapped { .. } => None,
        }
    }
}

/// Build the failure outcome for "no eligible window found". Pure so the
/// `launched` flag can be pinned down by a test without spawning a real process.
pub(super) fn no_window_execution(
    failure: ZoneFailure,
    message: String,
    launched: bool,
) -> ZoneExecution {
    ZoneExecution::Failed {
        failure,
        message,
        launched,
    }
}

/// Resolve a zone's assignment to candidate full paths from config and the
/// supplied running-process paths. **This is resolution, not window matching:**
/// the exe basename is compared only to obtain candidate full paths from
/// process identity. Window identity is always established by strict full-path
/// comparison in [`find_window_by_paths_min`]. No `SearchPathW` is used — its
/// registry-dependent search order can disagree with `CreateProcess`.
pub fn resolve_zone_paths(zone: &Zone, running_paths: &[String]) -> ZoneResolution {
    if !zone.path.trim().is_empty() {
        return ZoneResolution::Resolved {
            candidates: vec![zone.path.trim().to_string()],
            source: ResolutionSource::ExactConfig,
        };
    }
    if zone.exe.trim().is_empty() {
        return ZoneResolution::Unassigned;
    }
    let target = zone.exe.trim();
    // Collect distinct full paths (case/separator normalized) whose exe
    // basename matches. The basename comparison is only used to obtain
    // candidate paths from process identity — window identity is still decided
    // by strict full-path comparison in `find_window_by_paths_min`.
    let mut seen: Vec<String> = Vec::new();
    let mut candidates: Vec<String> = Vec::new();
    for path in running_paths.iter().filter(|p| {
        p.rsplit(['\\', '/'])
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case(target))
    }) {
        let normalized = normalize_path(path);
        if !seen.contains(&normalized) {
            seen.push(normalized);
            candidates.push(path.clone());
        }
    }
    match candidates.len() {
        0 => ZoneResolution::Unresolved,
        // A pathless legacy assignment with several distinct installations is
        // ambiguous. Do NOT silently pick the first one — report the paths so
        // the user can re-assign with an exact path (Finding 2).
        _ if candidates.len() > 1 => ZoneResolution::Ambiguous { paths: candidates },
        _ => ZoneResolution::Resolved {
            candidates,
            source: ResolutionSource::RunningProcess,
        },
    }
}

/// Build a `LaunchedProcess` resolution from a spawned child's PID. The path
/// returned by `QueryFullProcessImageNameW` is the exact image `CreateProcess`
/// launched, by construction (Decision 3).
pub fn resolution_from_pid(pid: u32) -> Option<ZoneResolution> {
    process_path(pid).map(|path| ZoneResolution::Resolved {
        candidates: vec![path],
        source: ResolutionSource::LaunchedProcess,
    })
}

/// Decide the failure when no eligible window was found for resolved paths.
pub(super) fn no_window_failure(process_still_running: bool) -> ZoneFailure {
    if process_still_running {
        ZoneFailure::NoEligibleWindow
    } else {
        ZoneFailure::NotRunning
    }
}

/// Pure launch gate for one zone, given the current running-path snapshot.
///
/// Launch mode spawns only when there is no running candidate. A zone explicitly
/// configured as Attach never launches (the UI promises exactly this), even
/// during Launch & Arrange. An ambiguous pathless assignment is never launched —
/// it is reported so the user can re-assign with an exact path.
///
/// Kept pure so the "two zones, one launch" behavior (Finding 1) is testable
/// without spawning a real process: callers simulate a spawn by feeding the
/// recorded path back into the snapshot via [`record_launched_path`].
pub(super) fn zone_needs_launch(
    zone: &Zone,
    resolution: &ZoneResolution,
    launch: bool,
    running_paths: &[String],
) -> bool {
    if !launch || matches!(zone.launch_mode, crate::core::config::LaunchMode::Attach) {
        return false;
    }
    match resolution {
        ZoneResolution::Unassigned | ZoneResolution::Ambiguous { .. } => false,
        ZoneResolution::Unresolved => true,
        ZoneResolution::Resolved { candidates, .. } => {
            let normalized: Vec<String> = candidates.iter().map(|c| normalize_path(c)).collect();
            !running_paths
                .iter()
                .any(|p| normalized.contains(&normalize_path(p)))
        }
    }
}

/// Record a successfully launched process path in the running snapshot so
/// later zones in the same Launch & Arrange operation see it as running and do
/// not spawn a duplicate. Pure and idempotent (dedup by normalized path).
pub(super) fn record_launched_path(snapshot: &mut Vec<String>, path: String) {
    let normalized = normalize_path(&path);
    if !snapshot.iter().any(|p| normalize_path(p) == normalized) {
        snapshot.push(path);
    }
}

/* ==================== defensive live window identity ===================== */

/// Defensive 5-field identity for a live top-level window.
///
/// Defeats cross-process `HWND` and `PID` reuse via `process_creation_time`.
/// **Known OS limitation:** same-process `HWND` reuse (where one long-lived
/// process destroys a window and immediately creates another with the same
/// class name and recycled handle) remains theoretically possible on Windows,
/// so this struct serves as defensive validation rather than an absolute guarantee.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowIdentity {
    pub hwnd: isize,
    pub pid: u32,
    pub process_creation_time: u64,
    pub exe_path_normalized: String,
    pub class_name: String,
}

/// Process creation timestamp (100-ns intervals since 1601-01-01 UTC) for `pid`.
pub fn process_creation_time(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    // SAFETY: `h` is opened with limited query rights and closed exactly once;
    // all `FILETIME` outputs are stack locals.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let res = GetProcessTimes(h, &mut creation, &mut exit, &mut kernel, &mut user);
        let _ = CloseHandle(h);
        res.ok()?;
        Some(((creation.dwHighDateTime as u64) << 32) | (creation.dwLowDateTime as u64))
    }
}

/// Capture a defensive [`WindowIdentity`] for a live `hwnd`.
pub fn capture_window_identity(hwnd: HWND) -> Option<WindowIdentity> {
    if hwnd.0.is_null() {
        return None;
    }
    // SAFETY: `hwnd` is null-checked; `IsWindow`, `GetWindowThreadProcessId`,
    // and `GetClassNameW` write only into local stack buffers.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let creation_time = process_creation_time(pid)?;
        let exe_path = process_path(pid)?;
        let mut class_buf = [0u16; 257];
        let n = GetClassNameW(hwnd, &mut class_buf);
        if n == 0 {
            return None;
        }
        let class_name = String::from_utf16_lossy(&class_buf[..(n as usize).min(class_buf.len())]);
        Some(WindowIdentity {
            hwnd: hwnd.0 as isize,
            pid,
            process_creation_time: creation_time,
            exe_path_normalized: normalize_path(&exe_path),
            class_name,
        })
    }
}

/// Three-way result of verifying a [`WindowIdentity`] against live Win32 state.
///
/// Distinguishes a confirmed gone/replaced HWND (`ConfirmedGoneOrReplaced`) from
/// a transient or permission-limited Win32 query failure (`QueryFailure`) so
/// quarantine / ownership logic never misclassifies transient query errors as
/// window destruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityVerification {
    /// HWND is alive and all 5 captured identity fields match.
    Match,
    /// HWND is dead (`!IsWindow`), null, or alive with at least one mismatched
    /// identity field (e.g. recycled HWND belonging to a different process/class).
    ConfirmedGoneOrReplaced,
    /// HWND is alive (`IsWindow == true`) but one or more Win32 metadata queries
    /// failed (e.g. elevated process access denied or transient error).
    QueryFailure,
}

/// Query process creation time, distinguishing a dead PID (`ERROR_INVALID_PARAMETER`)
/// from an access-denied or transient query failure.
fn process_creation_time_detailed(pid: u32) -> Result<u64, IdentityVerification> {
    if pid == 0 {
        return Err(IdentityVerification::QueryFailure);
    }
    // SAFETY: `h` is opened with limited query rights and closed exactly once;
    // all `FILETIME` outputs are stack locals.
    unsafe {
        let h = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            Err(e) if e.code() == ERROR_INVALID_PARAMETER.to_hresult() => {
                return Err(IdentityVerification::ConfirmedGoneOrReplaced);
            }
            Err(_) => return Err(IdentityVerification::QueryFailure),
        };
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let res = GetProcessTimes(h, &mut creation, &mut exit, &mut kernel, &mut user);
        let _ = CloseHandle(h);
        if res.is_err() {
            return Err(IdentityVerification::QueryFailure);
        }
        Ok(((creation.dwHighDateTime as u64) << 32) | (creation.dwLowDateTime as u64))
    }
}

/// Three-way verification of `id` against live Win32 window/process metadata.
pub fn verify_window_identity_detailed(id: &WindowIdentity) -> IdentityVerification {
    let hwnd = HWND(id.hwnd as *mut _);
    if hwnd.0.is_null() {
        return IdentityVerification::ConfirmedGoneOrReplaced;
    }
    // SAFETY: `hwnd` is null-checked; `IsWindow`, `GetWindowThreadProcessId`,
    // and `GetClassNameW` write only into local stack buffers.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return IdentityVerification::ConfirmedGoneOrReplaced;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            // Re-check IsWindow to distinguish a raced destruction from a query error.
            return if !IsWindow(Some(hwnd)).as_bool() {
                IdentityVerification::ConfirmedGoneOrReplaced
            } else {
                IdentityVerification::QueryFailure
            };
        }
        if pid != id.pid {
            return IdentityVerification::ConfirmedGoneOrReplaced;
        }
        let creation_time = match process_creation_time_detailed(pid) {
            Ok(t) => t,
            Err(status) => return status,
        };
        if creation_time != id.process_creation_time {
            return IdentityVerification::ConfirmedGoneOrReplaced;
        }
        let Some(exe_path) = process_path(pid) else {
            return if !IsWindow(Some(hwnd)).as_bool() {
                IdentityVerification::ConfirmedGoneOrReplaced
            } else {
                IdentityVerification::QueryFailure
            };
        };
        if normalize_path(&exe_path) != id.exe_path_normalized {
            return IdentityVerification::ConfirmedGoneOrReplaced;
        }
        // Per Win32 WNDCLASS docs, max class name length is 256 UTF-16 units + NUL.
        let mut class_buf = [0u16; 257];
        let n = GetClassNameW(hwnd, &mut class_buf);
        if n == 0 {
            return if !IsWindow(Some(hwnd)).as_bool() {
                IdentityVerification::ConfirmedGoneOrReplaced
            } else {
                IdentityVerification::QueryFailure
            };
        }
        let class_name = String::from_utf16_lossy(&class_buf[..(n as usize).min(class_buf.len())]);
        if class_name != id.class_name {
            return IdentityVerification::ConfirmedGoneOrReplaced;
        }
        IdentityVerification::Match
    }
}

/// Verify that `id.hwnd` is still alive and matches all 5 captured identity fields.
pub fn verify_window_identity(id: &WindowIdentity) -> bool {
    verify_window_identity_detailed(id) == IdentityVerification::Match
}

/// Snapshot of one live top-level window returned by [`enumerate_live_dock_candidates`]
/// for the Dock window picker (on-demand only; never called per render).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveDockCandidate {
    pub identity: WindowIdentity,
    pub exe_path: String,
    pub title: String,
    pub is_elevated: bool,
    pub is_minimized: bool,
}

struct DockCandidateCtx {
    min_px: i32,
    own_pid: u32,
    out: Vec<LiveDockCandidate>,
}

// SAFETY: only invoked by `enumerate_live_dock_candidates` via `EnumWindows`
// with `lparam` pointing to a live stack-allocated `DockCandidateCtx`.
unsafe extern "system" fn enum_dock_candidates_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut DockCandidateCtx);
    if !is_real_window_min_inner(hwnd, ctx.min_px, true) {
        return BOOL(1);
    }
    if super::window::is_cloaked(hwnd) {
        return BOOL(1);
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == 0 || pid == ctx.own_pid {
        return BOOL(1);
    }
    let Some(identity) = capture_window_identity(hwnd) else {
        return BOOL(1);
    };
    if crate::platform::web_panel::is_web_panel_host_window(pid, &identity.class_name) {
        return BOOL(1);
    }
    let exe_path = process_path(pid).unwrap_or_else(|| identity.exe_path_normalized.clone());
    let title = window_title(hwnd);
    let is_elevated = super::window::elevation_blocks(hwnd);
    let is_minimized = IsIconic(hwnd).as_bool();
    ctx.out.push(LiveDockCandidate {
        identity,
        exe_path,
        title,
        is_elevated,
        is_minimized,
    });
    BOOL(1)
}

/// Enumerate live top-level windows eligible for manual Dock slot attachment.
/// Captures the full 5-field [`WindowIdentity`] for each candidate so manual
/// attachment can revalidate identity and target agreement before claiming.
pub fn enumerate_live_dock_candidates(min_px: i32) -> Vec<LiveDockCandidate> {
    let mut ctx = DockCandidateCtx {
        min_px,
        own_pid: std::process::id(),
        out: Vec::new(),
    };
    // SAFETY: `enum_dock_candidates_proc` only borrows `ctx` during `EnumWindows`.
    let _ = unsafe {
        EnumWindows(
            Some(enum_dock_candidates_proc),
            LPARAM(&mut ctx as *mut DockCandidateCtx as isize),
        )
    };
    ctx.out.sort_by_cached_key(|c| {
        (
            c.identity.exe_path_normalized.clone(),
            c.title.to_lowercase(),
            c.identity.hwnd,
        )
    });
    ctx.out
}
