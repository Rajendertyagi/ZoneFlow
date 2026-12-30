//! Zone execution, layout apply/retile, and active-window cycling.

use super::input::{send_keys, send_text};
use super::matching::{
    enumerate_real_windows, enumerate_real_windows_allow_iconic,
    find_window_by_paths_min_excluding, find_window_by_paths_min_restoring_excluding,
    no_window_execution, no_window_failure, normalize_path, record_launched_path,
    resolution_from_pid, resolve_zone_paths, zone_needs_launch, ResolutionSource, ZoneExecution,
    ZoneFailure, ZoneResolution,
};
use super::mover::{
    move_window_with_retries, restore_window_size_keep_top_left, RestoreOutcome, UnsnapCache,
};
use super::window::{
    elevation_blocks, focus_window, focus_window_attached, is_cloaked, is_elevated,
    is_real_window_min, own_is_elevated, window_frame_rect, window_title, DEFAULT_MIN_WINDOW_PX,
    DWM_SNAP_RETRIES,
};
use crate::core::config::{AppConfig, TabBehavior, Zone};
use crate::core::engine_core::{
    compute_zones, decide_attribution, describe_windows, duplicate_app_assignments,
    filter_job_windows, launch_spec, launch_target, validate_script_path, zone_by_id,
    AttributionDecision, CandidateWindow, LaunchSpec, Rect,
};
use std::collections::HashSet;
use std::os::windows::process::CommandExt;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindow, GetWindowRect, IsIconic, IsWindowVisible, IsZoomed, ShowWindow,
    GW_OWNER, SW_MAXIMIZE, SW_RESTORE,
};

/// Execute one zone with the engine defaults. Kept for callers without a config;
/// prefer [`execute_zone_with_config`] so `dwm_snap_retries`, `min_window_px` and
/// path-based matching are all driven by settings (§2.2 / T3 / T4).
///
/// Public compatibility wrapper; UI callers use [`execute_zone_with_config`].
#[allow(dead_code)]
pub fn execute_zone(zone: &Zone, rect: Rect, cache: &mut UnsnapCache) -> ZoneExecution {
    let mut running = crate::platform::apps::running_process_image_paths();
    let empty = HashSet::new();
    execute_zone_inner(
        zone,
        rect,
        DWM_SNAP_RETRIES,
        DEFAULT_MIN_WINDOW_PX,
        true,
        &mut running,
        &empty,
        cache,
    )
}

/// Execute one zone using the caller's config for DWM snap retries and the
/// minimum window size. `launch=true` is Launch & Arrange (may spawn when no
/// running candidate exists); `launch=false` is Apply (never spawns).
pub fn execute_zone_with_config(
    zone: &Zone,
    rect: Rect,
    cfg: &AppConfig,
    launch: bool,
    excluded_hwnds: &HashSet<isize>,
    cache: &mut UnsnapCache,
) -> ZoneExecution {
    let running = crate::platform::apps::running_process_image_paths();
    execute_zone_with_context(zone, rect, cfg, launch, &running, excluded_hwnds, cache)
}

/// Variant that accepts a pre-enumerated running-process path snapshot. The
/// caller's snapshot is treated as immutable: any path launched by this zone is
/// recorded in a local copy that is discarded on return, so single-zone callers
/// (hotkeys, `execute_zone`, `execute_zone_with_config`) keep their behavior.
pub fn execute_zone_with_context(
    zone: &Zone,
    rect: Rect,
    cfg: &AppConfig,
    launch: bool,
    running_paths: &[String],
    excluded_hwnds: &HashSet<isize>,
    cache: &mut UnsnapCache,
) -> ZoneExecution {
    let mut snapshot = running_paths.to_vec();
    execute_zone_with_mutable_context(
        zone,
        rect,
        cfg,
        launch,
        &mut snapshot,
        excluded_hwnds,
        cache,
    )
}

/// Variant used by `apply_profile`: the running-path snapshot is mutable and
/// evolves as zones launch. After a zone spawns a process, its resolved full
/// path is pushed into the snapshot so subsequent zones in the same operation
/// see it as running and do NOT spawn a duplicate (Finding 1).
pub fn execute_zone_with_mutable_context(
    zone: &Zone,
    rect: Rect,
    cfg: &AppConfig,
    launch: bool,
    running_paths: &mut Vec<String>,
    excluded_hwnds: &HashSet<isize>,
    cache: &mut UnsnapCache,
) -> ZoneExecution {
    execute_zone_inner(
        zone,
        rect,
        cfg.settings.dwm_snap_retries,
        cfg.settings.min_window_px,
        launch,
        running_paths,
        excluded_hwnds,
        cache,
    )
}

/// How long to poll for a launcher's application window (matches the existing
/// post-launch window poll).
pub(super) const LAUNCH_WINDOW_POLL_SECS: u64 = 8;
const POLL_INTERVAL_MS: u64 = 100;
/// Once the first app window appears, keep collecting for this long so a script
/// that opens several apps is reported as ambiguous instead of snapping the
/// first one prematurely.
pub(super) const AMBIGUITY_SETTLE_MS: u64 = 400;

/// Pure, Win32-free timing state for launcher window attribution.
///
/// The quiet period is measured from the most recent NEW unique window, not
/// from the first one. A script that opens a second app after the initial
/// settle window must keep the collection loop alive so the result is reported
/// as ambiguous instead of silently snapping the first window.
#[derive(Clone, Debug)]
pub(super) struct AttributionTracker {
    last_new_window_at: Option<std::time::Instant>,
    settle: std::time::Duration,
}

impl AttributionTracker {
    pub(super) fn new(settle_ms: u64) -> Self {
        Self {
            last_new_window_at: None,
            settle: std::time::Duration::from_millis(settle_ms),
        }
    }

    /// Record `new_count` newly discovered unique windows at `now`. A zero
    /// count (repeated enumeration of windows already seen) does not reset the
    /// quiet period.
    pub(super) fn observe(&mut self, new_count: usize, now: std::time::Instant) {
        if new_count > 0 {
            self.last_new_window_at = Some(now);
        }
    }

    /// True once at least one window has been seen and the quiet period since
    /// the most recent new window has elapsed. A `now` earlier than the last
    /// observation (e.g. probing the old break point after a later window was
    /// discovered) is never settled.
    pub(super) fn is_settled(&self, now: std::time::Instant) -> bool {
        match self.last_new_window_at {
            Some(t) => match now.checked_duration_since(t) {
                Some(elapsed) => elapsed >= self.settle,
                None => false,
            },
            None => false,
        }
    }
}

/// Pure loop-exit decision for the attribution poll. The overall `deadline`
/// always caps the wait; otherwise we stop once the quiet period has elapsed.
/// Kept Win32-free so the timeout behaviour is unit-testable without sleeping.
pub(super) fn should_stop_attribution(
    now: std::time::Instant,
    deadline: std::time::Instant,
    tracker: &AttributionTracker,
) -> bool {
    now >= deadline || tracker.is_settled(now)
}

/// Pure outcome of a Job PID query. A failed query must be a truthful error,
/// never an empty PID set that would fall through to the EXE-override fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum JobQueryOutcome {
    /// Query succeeded (possibly with an empty PID set) — proceed to window
    /// filtering and the existing no-window/EXE-override logic.
    Proceed(Vec<u32>),
    /// Query failed — report the error; do not use the EXE override.
    Failed(String),
}

impl JobQueryOutcome {
    pub(super) fn from_query_result(result: Result<Vec<u32>, String>) -> Self {
        match result {
            Ok(pids) => Self::Proceed(pids),
            Err(e) => Self::Failed(e),
        }
    }
}

/// Execute a zone that has a `.bat`/`.cmd` launcher configured.
///
/// The script is executed via `cmd.exe /c` inside a Job Object; the job's PID
/// list is the authoritative process tree used for window attribution. There is
/// no HWND snapshot, name/title matching or parent-PID heuristic. An explicit
/// `Zone.path` is only a strict window-matching fallback when the job produced
/// no eligible window — it is never launched instead of the script.
pub(super) fn execute_launcher_zone(
    zone: &Zone,
    rect: Rect,
    retries: u32,
    min_px: i32,
    launch: bool,
    excluded_hwnds: &HashSet<isize>,
    cache: &mut UnsnapCache,
) -> ZoneExecution {
    let launcher = zone.launcher_path.trim();
    let display_name = launcher.rsplit(['\\', '/']).next().unwrap_or(launcher);

    // Validate before any process is created. Rejecting CMD metacharacters here
    // (rather than trying to escape them) keeps the quoted argv element safe.
    if let Err(e) = validate_script_path(launcher) {
        return ZoneExecution::Failed {
            failure: ZoneFailure::LauncherFailed,
            message: format!("invalid launcher script '{launcher}': {}", e.message()),
            launched: false,
        };
    }

    // D1/D3: Apply and Attach mode never launch. With a launcher configured
    // that means we can only arrange via the explicit EXE override below.
    let may_launch = launch && !matches!(zone.launch_mode, crate::core::config::LaunchMode::Attach);

    let spawn = if may_launch {
        match crate::platform::launcher::spawn_script(launcher, zone.launcher_show_console) {
            Ok(s) => Some(s),
            Err(e) => {
                return ZoneExecution::Failed {
                    failure: ZoneFailure::LauncherFailed,
                    message: format!("failed to launch script '{launcher}': {e}"),
                    launched: false,
                };
            }
        }
    } else {
        None
    };
    let launched = spawn.is_some();

    // Attribute windows from the job's authoritative PID set. We keep every
    // distinct HWND seen during the poll (plus a short quiet period measured
    // from the LAST new window) so a multi-app script is reported as ambiguous
    // rather than guessed. A failed PID query is a truthful error, never an
    // empty set that would trigger the EXE-override fallback.
    let mut seen: Vec<CandidateWindow> = Vec::new();
    if let Some(ref s) = spawn {
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_secs(LAUNCH_WINDOW_POLL_SECS);
        let mut tracker = AttributionTracker::new(AMBIGUITY_SETTLE_MS);
        while std::time::Instant::now() < deadline {
            let pids = match JobQueryOutcome::from_query_result(
                crate::platform::launcher::query_job_pids(s.job_handle()),
            ) {
                JobQueryOutcome::Proceed(pids) => pids,
                JobQueryOutcome::Failed(e) => {
                    return ZoneExecution::Failed {
                        failure: ZoneFailure::LauncherFailed,
                        message: format!("could not query launcher process tree: {e}"),
                        launched,
                    };
                }
            };
            let matched = filter_job_windows(
                &enumerate_real_windows_allow_iconic(min_px),
                &pids,
                s.cmd_pid,
            );
            let before = seen.len();
            for w in matched {
                if !excluded_hwnds.contains(&w.hwnd) && !seen.iter().any(|u| u.hwnd == w.hwnd) {
                    seen.push(w);
                }
            }
            let now = std::time::Instant::now();
            tracker.observe(seen.len() - before, now);
            if !seen.is_empty() && should_stop_attribution(now, deadline, &tracker) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS));
        }
    }

    let hwnd = match decide_attribution(seen.clone()) {
        AttributionDecision::Single(w) => HWND(w.hwnd as *mut _),
        AttributionDecision::Ambiguous(windows) => {
            return ZoneExecution::Failed {
                failure: ZoneFailure::AmbiguousWindow,
                message: format!(
                    "launcher '{display_name}' produced {} eligible windows; set an EXE override to disambiguate: {}",
                    windows.len(),
                    describe_windows(&windows)
                ),
                launched,
            };
        }
        AttributionDecision::None => {
            // Optional EXE override: strict full-path window matching only.
            // It is NEVER launched in place of the script.
            if zone.path.trim().is_empty() {
                let message = if may_launch {
                    format!("launcher '{display_name}' produced no eligible window")
                } else {
                    format!(
                        "launcher '{display_name}' was not run (Apply/Attach) and no EXE override is configured to identify its window"
                    )
                };
                return ZoneExecution::Failed {
                    failure: ZoneFailure::NoEligibleWindow,
                    message,
                    launched,
                };
            }
            let candidates = vec![zone.path.trim().to_string()];
            match find_window_by_paths_min_restoring_excluding(&candidates, min_px, excluded_hwnds)
            {
                Some(h) => h,
                None => {
                    return ZoneExecution::Failed {
                        failure: ZoneFailure::NoEligibleWindow,
                        message: format!(
                            "launcher '{display_name}' produced no eligible window and EXE override '{}' has no arrangeable window",
                            zone.path.trim()
                        ),
                        launched,
                    };
                }
            }
        }
    };

    arrange_and_apply(zone, hwnd, rect, retries, launched, display_name, cache)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn execute_zone_inner(
    zone: &Zone,
    rect: Rect,
    retries: u32,
    min_px: i32,
    launch: bool,
    running_paths: &mut Vec<String>,
    excluded_hwnds: &HashSet<isize>,
    cache: &mut UnsnapCache,
) -> ZoneExecution {
    // Launch precedence: a configured launcher script is ALWAYS the thing we
    // execute. `Zone.exe` / `Zone.path` are never substituted for it — `path`
    // is used only as a strict window-identification override. Zones without a
    // launcher keep the legacy EXE behavior below, unchanged.
    if matches!(launch_spec(zone), LaunchSpec::Script(_)) {
        return execute_launcher_zone(zone, rect, retries, min_px, launch, excluded_hwnds, cache);
    }

    let mut resolution = resolve_zone_paths(zone, running_paths);
    let mut launched = false;

    // Decision 5 step 4: launch mode spawns only when there is no running
    // candidate. A zone explicitly configured as Attach never launches (the
    // UI promises exactly this), even during Launch & Arrange. `CreateProcess`
    // resolves the target (path or exe name); the spawned PID's image path is
    // the exact image it launched, by construction.
    let needs_launch = zone_needs_launch(zone, &resolution, launch, running_paths);

    if needs_launch {
        let target = launch_target(zone);
        let mut cmd = std::process::Command::new(target);
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(_) => {
                return ZoneExecution::Failed {
                    failure: ZoneFailure::LaunchFailed,
                    message: format!("failed to launch {}", target),
                    launched: false, // spawn failed — nothing was launched
                };
            }
        };
        // A process was spawned successfully. Record that immediately so every
        // later outcome (even a failed image-path lookup) reports it truthfully.
        launched = true;
        let pid = child.id();
        let Some(ZoneResolution::Resolved {
            candidates: launched_candidates,
            ..
        }) = resolution_from_pid(pid)
        else {
            return ZoneExecution::Failed {
                failure: ZoneFailure::LaunchFailed,
                message: format!("failed to resolve launched {}", target),
                launched,
            };
        };
        let path = launched_candidates
            .into_iter()
            .next()
            .expect("resolution_from_pid always yields exactly one candidate");
        // Finding 1: publish the launched path into the shared snapshot so the
        // next zone in this operation sees it as running and does not spawn a
        // duplicate. This happens immediately after a successful spawn + path
        // resolution, before any window lookup.
        record_launched_path(running_paths, path.clone());
        match &mut resolution {
            ZoneResolution::Resolved { candidates, source } => {
                if !candidates
                    .iter()
                    .any(|c| normalize_path(c) == normalize_path(&path))
                {
                    candidates.push(path);
                }
                *source = ResolutionSource::LaunchedProcess;
            }
            ZoneResolution::Unresolved => {
                resolution = ZoneResolution::Resolved {
                    candidates: vec![path],
                    source: ResolutionSource::LaunchedProcess,
                };
            }
            ZoneResolution::Unassigned | ZoneResolution::Ambiguous { .. } => {
                unreachable!("unassigned/ambiguous zones never launch")
            }
        }
    }

    let candidates = match resolution {
        ZoneResolution::Unassigned => {
            return ZoneExecution::Failed {
                failure: ZoneFailure::Unassigned,
                message: format!("zone {} has no application assigned", zone.id),
                launched,
            };
        }
        ZoneResolution::Unresolved => {
            return ZoneExecution::Failed {
                failure: ZoneFailure::Unresolved,
                message: format!("could not resolve {} to a full path", zone.exe),
                launched,
            };
        }
        ZoneResolution::Ambiguous { paths } => {
            return ZoneExecution::Failed {
                failure: ZoneFailure::AmbiguousPath,
                message: format!(
                    "{} matches multiple installations; re-assign with an exact path: {}",
                    zone.exe,
                    paths.join(", ")
                ),
                launched,
            };
        }
        ZoneResolution::Resolved { candidates, .. } => candidates,
    };

    let normalized: Vec<String> = candidates.iter().map(|c| normalize_path(c)).collect();
    let mut hwnd =
        find_window_by_paths_min_restoring_excluding(&normalized, min_px, excluded_hwnds);
    if hwnd.is_none() && launched {
        // Preserve the 8-second post-launch poll, now by resolved path only.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while std::time::Instant::now() < deadline {
            if let Some(h) =
                find_window_by_paths_min_restoring_excluding(&normalized, min_px, excluded_hwnds)
            {
                hwnd = Some(h);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    let Some(h) = hwnd else {
        // Distinguish "process not running" from "running but no arrangeable
        // window" with a fresh enumeration (the earlier snapshot may be stale
        // after a launch).
        let fresh = crate::platform::apps::running_process_image_paths();
        let still_running = fresh
            .iter()
            .any(|p| normalized.contains(&normalize_path(p)));
        let failure = no_window_failure(still_running);
        let message = match failure {
            ZoneFailure::NotRunning if launch => {
                format!("{} is not running after launch", zone.exe)
            }
            ZoneFailure::NotRunning => format!("{} is not running (attach mode)", zone.exe),
            _ => format!("{} has no arrangeable window (hidden/0x0)", zone.exe),
        };
        return no_window_execution(failure, message, launched);
    };

    arrange_and_apply(zone, h, rect, retries, launched, &zone.exe, cache)
}

/// Move `hwnd` into `rect`, focus it, then apply the zone's URL/tab and macro
/// rules. Shared by the EXE and launcher paths so both report the same honest
/// `Snapped` outcome. `display_name` is only used in the message (the launcher
/// basename for script zones, `zone.exe` otherwise); it is never an identity
/// signal.
pub(super) fn arrange_and_apply(
    zone: &Zone,
    hwnd: HWND,
    rect: Rect,
    retries: u32,
    launched: bool,
    display_name: &str,
    cache: &mut UnsnapCache,
) -> ZoneExecution {
    if launched {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    // F4: remember the pre-snap rect (first-seen only) before moving.
    cache.record(hwnd.0 as isize);
    move_window_with_retries(hwnd, rect, retries);
    focus_window(hwnd);

    let title = window_title(hwnd);
    // URL / tab rule (unchanged — `title_match` is never used for identity)
    if !zone.url.is_empty() && !matches!(zone.tab_behavior, TabBehavior::Ignore) {
        let need_tab = !zone.title_match.is_empty() && !title.contains(&zone.title_match);
        if need_tab || zone.title_match.is_empty() {
            let keys = match zone.tab_behavior {
                TabBehavior::ReuseBlank => "^l",
                _ => "^t",
            };
            send_keys(keys);
            std::thread::sleep(std::time::Duration::from_millis(150));
            send_text(&zone.url);
            send_keys("{ENTER}");
        }
    }
    // Macro (unchanged)
    if zone.macro_enabled && !zone.macro_text.is_empty() {
        let ok = zone.trigger_title.is_empty() || title.contains(&zone.trigger_title);
        if ok {
            std::thread::sleep(std::time::Duration::from_millis(zone.key_delay as u64));
            send_keys(&zone.macro_text);
        }
    }
    ZoneExecution::Snapped {
        message: format!(
            "snapped {} to {},{} {}x{}",
            display_name, rect.x, rect.y, rect.w, rect.h
        ),
        launched,
        hwnd: hwnd.0 as isize,
    }
}

pub fn retile(
    cfg: &AppConfig,
    area: Rect,
    excluded_hwnds: &HashSet<isize>,
    cache: &mut UnsnapCache,
) {
    let zones = compute_zones(cfg.active(), area);
    let retries = cfg.settings.dwm_snap_retries;
    let min_px = cfg.settings.min_window_px;
    // Report ambiguous duplicate assignments rather than silently moving the
    // same HWND twice (last zone wins). No behavior change — warning only.
    for (app, ids) in duplicate_app_assignments(cfg.active()) {
        tracing::warn!(
            app = %app,
            zone_ids = ?ids,
            "app assigned to multiple zones in one profile; only one window can be placed, last zone wins"
        );
    }
    let running = crate::platform::apps::running_process_image_paths();
    for z in cfg.active().zones.iter() {
        match resolve_zone_paths(z, &running) {
            ZoneResolution::Resolved { candidates, .. } => {
                if let Some(r) = zone_by_id(&zones, z.id) {
                    if let Some(h) = find_window_by_paths_min_restoring_excluding(
                        &candidates,
                        min_px,
                        excluded_hwnds,
                    ) {
                        cache.record(h.0 as isize);
                        move_window_with_retries(h, r, retries);
                    }
                }
            }
            // Skipping is correct: picking one of several distinct
            // installations would be arbitrary. Warn so it is observable.
            ZoneResolution::Ambiguous { paths } => {
                tracing::warn!(
                    zone_id = z.id,
                    exe = %z.exe,
                    paths = ?paths,
                    "ambiguous zone skipped during retile; re-assign with an exact path"
                );
            }
            ZoneResolution::Unassigned | ZoneResolution::Unresolved => {}
        }
    }
}

pub fn maximize_active(excluded_hwnds: &HashSet<isize>) {
    // SAFETY: `GetForegroundWindow` returns a valid `HWND` or null (checked below);
    // `ShowWindow` takes no caller pointers and the handle is used only here.
    unsafe {
        let h = GetForegroundWindow();
        if h.0.is_null() || excluded_hwnds.contains(&(h.0 as isize)) {
            return;
        }
        if !ShowWindow(h, SW_MAXIMIZE).as_bool() {
            tracing::debug!("ShowWindow(SW_MAXIMIZE) reported the window was previously hidden");
        }
    }
}

pub fn restore_active(
    cfg: &AppConfig,
    area: Rect,
    excluded_hwnds: &HashSet<isize>,
    cache: &mut UnsnapCache,
) -> RestoreOutcome {
    // SAFETY: the foreground `HWND` is null-checked before use; `compute_zones`
    // is safe Rust; `ShowWindow` takes no borrowed pointers.
    // All Win32 calls are synchronous and self-contained.
    unsafe {
        let h = GetForegroundWindow();
        if h.0.is_null() || excluded_hwnds.contains(&(h.0 as isize)) {
            return RestoreOutcome::Restored;
        }
        let zones = compute_zones(cfg.active(), area);
        // F4 Win+Down matrix: a maximized window keeps the historical
        // behaviour below (back into its zone); a snapped, non-maximized
        // window with a cached pre-snap rect unsnaps to its original size
        // (keeping its current top-left) when it still matches a zone
        // (N9: size + centre via `window_matches_zone`, not centre alone
        // — a manually resized window whose centre happens to sit in a
        // zone must not be unsnapped over the user's resize; the entry
        // is retained and the historical behaviour below runs).
        // With the setting off the cache is never consulted. An elevated
        // target (when we are not elevated) skips the unsnap restore, logs,
        // and keeps its cache entry for a later attempt.
        let mut elevation_blocked = false;
        if cfg.settings.restore_unsnap_size && !IsZoomed(h).as_bool() {
            let hwnd_id = h.0 as isize;
            if cache.contains(hwnd_id) {
                if elevation_blocks(h) {
                    elevation_blocked = true;
                    tracing::warn!(
                        hwnd = hwnd_id,
                        "skipping unsnap restore for elevated window; cached size kept"
                    );
                } else {
                    // Zone rects are visible-frame rects, so the snapped
                    // check uses the DWM frame rect (N9), not the outer
                    // rect whose invisible borders would skew the size.
                    let current = window_frame_rect(h);
                    if crate::core::engine_core::window_matches_zone(current, &zones) {
                        // Peek first: only consume the entry after a
                        // successful restore, so a failed placement
                        // keeps it for a later retry (audit Pass 2 fix 1).
                        if let Some(cached) = cache.peek(hwnd_id) {
                            if restore_window_size_keep_top_left(h, cached) {
                                cache.remove(hwnd_id);
                                return RestoreOutcome::UnsnapRestored;
                            }
                            tracing::warn!(
                                hwnd = hwnd_id,
                                "unsnap restore placement failed; cached size kept, falling back to zone restore"
                            );
                        }
                    }
                }
            }
        }
        let running = crate::platform::apps::running_process_image_paths();
        for z in cfg.active().zones.iter() {
            match resolve_zone_paths(z, &running) {
                ZoneResolution::Resolved { candidates, .. } => {
                    if find_window_by_paths_min_excluding(
                        &candidates,
                        cfg.settings.min_window_px,
                        excluded_hwnds,
                    ) == Some(h)
                    {
                        if let Some(r) = zone_by_id(&zones, z.id) {
                            cache.record(h.0 as isize);
                            move_window_with_retries(h, r, cfg.settings.dwm_snap_retries);
                            return if elevation_blocked {
                                RestoreOutcome::UnsnapBlockedElevated
                            } else {
                                RestoreOutcome::SnappedToZone
                            };
                        }
                    }
                }
                // Skipping is correct: picking one of several distinct
                // installations would be arbitrary. Warn so it is observable.
                ZoneResolution::Ambiguous { paths } => {
                    tracing::warn!(
                        zone_id = z.id,
                        exe = %z.exe,
                        paths = ?paths,
                        "ambiguous zone skipped during restore; re-assign with an exact path"
                    );
                }
                ZoneResolution::Unassigned | ZoneResolution::Unresolved => {}
            }
        }
        if !ShowWindow(h, SW_RESTORE).as_bool() {
            tracing::debug!("ShowWindow(SW_RESTORE) reported the window was previously hidden");
        }
        if elevation_blocked {
            RestoreOutcome::UnsnapBlockedElevated
        } else {
            RestoreOutcome::Restored
        }
    }
}

/// Cycle the foreground window to the next/previous zone. Returns
/// `(hwnd, target_zone_id)` when a move was issued so the worker can
/// record last-known-zone memory; `None` when nothing moved.
pub fn cycle_zone(
    cfg: &AppConfig,
    area: Rect,
    excluded_hwnds: &HashSet<isize>,
    forward: bool,
    cache: &mut UnsnapCache,
) -> Option<(isize, i32)> {
    // SAFETY: the foreground `HWND` is null-checked; `r` is a local, aligned `RECT`
    // passed by address to `GetWindowRect` and read only after a successful call.
    // `move_window`'s Win32 use is documented at its own site. No pointer escapes.
    unsafe {
        let h = GetForegroundWindow();
        if h.0.is_null() || excluded_hwnds.contains(&(h.0 as isize)) {
            return None;
        }
        let zones = compute_zones(cfg.active(), area);
        if zones.is_empty() {
            return None;
        }
        let mut r = RECT::default();
        if GetWindowRect(h, &mut r).is_err() {
            return None;
        }
        let cx = (r.left + r.right) / 2;
        let cy = (r.top + r.bottom) / 2;
        let current = zones
            .iter()
            .position(|(_, z)| cx >= z.x && cx < z.x + z.w && cy >= z.y && cy < z.y + z.h);
        let next = match current {
            Some(i) if forward => (i + 1) % zones.len(),
            Some(0) => zones.len() - 1,
            Some(i) => i - 1,
            None => 0,
        };
        cache.record(h.0 as isize);
        move_window_with_retries(h, zones[next].1, cfg.settings.dwm_snap_retries);
        Some((h.0 as isize, zones[next].0))
    }
}

/// Move the active window one zone over along `(dx, dy)` in the zone grid
/// (§2c): `(-1, 0)` left, `(1, 0)` right, `(0, -1)` up, `(0, 1)` down.
///
/// Unlike [`cycle_zone`], which walks the zone list linearly, this uses the
/// zones' percentage rectangles to find the nearest zone in the requested
/// direction, so Up/Down change rows and Left/Right change columns. The
/// foreground window must currently sit inside one of the computed zones;
/// otherwise the request is ignored. Returns `(hwnd, target_zone_id)` when
/// a move was issued so the worker can record last-known-zone memory.
pub fn cycle_zone_axis(
    cfg: &AppConfig,
    area: Rect,
    excluded_hwnds: &HashSet<isize>,
    dx: i32,
    dy: i32,
    cache: &mut UnsnapCache,
) -> Option<(isize, i32)> {
    // SAFETY: the foreground `HWND` is null-checked; `r` is a local, aligned
    // `RECT` passed by address to `GetWindowRect` and read only after a
    // successful call. `move_window`'s Win32 use is documented at its own site.
    // No pointer escapes this block.
    unsafe {
        let h = GetForegroundWindow();
        if h.0.is_null() || excluded_hwnds.contains(&(h.0 as isize)) {
            return None;
        }
        let zones = compute_zones(cfg.active(), area);
        if zones.is_empty() {
            return None;
        }
        let mut r = RECT::default();
        if GetWindowRect(h, &mut r).is_err() {
            return None;
        }
        let cx = (r.left + r.right) / 2;
        let cy = (r.top + r.bottom) / 2;
        let current = zones
            .iter()
            .position(|(_, z)| cx >= z.x && cx < z.x + z.w && cy >= z.y && cy < z.y + z.h);
        let current_idx = current?;
        // `compute_zones` maps over `profile.zones` in order, so indices align.
        let profile_zones = &cfg.active().zones;
        if let Some(next_idx) =
            crate::core::engine_core::nearest_zone_in_direction(profile_zones, current_idx, dx, dy)
        {
            if let Some((zone_id, rect)) = zones.get(next_idx).copied() {
                cache.record(h.0 as isize);
                move_window_with_retries(h, rect, cfg.settings.dwm_snap_retries);
                return Some((h.0 as isize, zone_id));
            }
        }
        None
    }
}

/// Cycle focus to the next (`delta > 0`) or previous (`delta < 0`)
/// window stacked in the foreground window's zone (F3), wrapping at
/// both ends. The foreground window's zone is found by centre test
/// (mirroring [`cycle_zone_axis`]); candidates come from
/// [`enumerate_real_windows`] filtered to visible, non-cloaked,
/// non-iconic, ownerless, non-own, non-elevated windows, ordered by
/// [`crate::core::engine_core::zone_stack_order`]. No-op when the foreground
/// window is in no zone or fewer than two windows share its zone.
pub fn cycle_window_in_zone(
    cfg: &AppConfig,
    area: Rect,
    excluded_hwnds: &HashSet<isize>,
    delta: i32,
) {
    // SAFETY: the foreground `HWND` is null-checked; `r` is a local,
    // aligned `RECT` passed by address to `GetWindowRect` and read only
    // after a successful call. All other Win32 use is documented at its
    // own site. No pointer escapes this block.
    unsafe {
        let foreground = GetForegroundWindow();
        if foreground.0.is_null() || excluded_hwnds.contains(&(foreground.0 as isize)) {
            return;
        }
        let zones = compute_zones(cfg.active(), area);
        if zones.is_empty() {
            return;
        }
        let mut r = RECT::default();
        if GetWindowRect(foreground, &mut r).is_err() {
            return;
        }
        let cx = (r.left + r.right) / 2;
        let cy = (r.top + r.bottom) / 2;
        let Some((_, zone_rect)) = zones
            .iter()
            .find(|(_, z)| cx >= z.x && cx < z.x + z.w && cy >= z.y && cy < z.y + z.h)
        else {
            return;
        };
        let zone_rect = *zone_rect;
        let foreground_id = foreground.0 as isize;
        let our_pid = std::process::id();
        let min_px = cfg.settings.min_window_px;

        let mut eligible: Vec<(isize, Rect)> = Vec::new();
        for w in enumerate_real_windows(min_px) {
            if w.pid == our_pid || excluded_hwnds.contains(&w.hwnd) {
                continue;
            }
            let hwnd = HWND(w.hwnd as *mut _);
            if !is_real_window_min(hwnd, min_px) {
                continue;
            }
            if is_cloaked(hwnd) {
                continue;
            }
            if IsIconic(hwnd).as_bool() {
                continue;
            }
            // No visible owner: owned popups/dialogs are not stack members.
            match GetWindow(hwnd, GW_OWNER) {
                Ok(owner) if !owner.0.is_null() && IsWindowVisible(owner).as_bool() => {
                    continue;
                }
                _ => {}
            }
            if is_elevated(hwnd) && !own_is_elevated() {
                tracing::warn!(
                    hwnd = w.hwnd,
                    pid = w.pid,
                    "skipping elevated window during zone cycle"
                );
                continue;
            }
            eligible.push((w.hwnd, w.rect));
        }

        let order = crate::core::engine_core::zone_stack_order(&eligible, zone_rect);
        if order.len() < 2 {
            return;
        }
        let Some(pos) = order.iter().position(|h| *h == foreground_id) else {
            return;
        };
        let len = order.len() as i32;
        let next = (pos as i32 + delta).rem_euclid(len) as usize;
        focus_window_attached(HWND(order[next] as *mut _));
    }
}

/// Non-blocking spawn of a dock slot's target executable (`auto_launch_on_startup`
/// or `LaunchArrange` dock apply). Startup window discovery is event-driven with
/// a bounded `STARTUP_MATCH_DEADLINE`, so this returns immediately after spawning.
pub fn launch_dock_target(target: &crate::core::config::DockTargetSpec) -> Result<(), String> {
    let exe = target.exe_path.trim();
    if exe.is_empty() {
        return Err("dock target exe_path is empty".to_string());
    }
    let mut cmd = std::process::Command::new(exe);
    if !target.launch_args.is_empty() {
        cmd.args(&target.launch_args);
    }
    if let Some(ref cwd) = target.working_dir {
        let cwd = cwd.trim();
        if !cwd.is_empty() {
            cmd.current_dir(cwd);
        }
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch dock target {exe}: {e}"))
}
