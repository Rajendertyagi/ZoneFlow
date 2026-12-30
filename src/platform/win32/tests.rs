use super::apply::*;
use super::matching::*;
use super::mover::*;
use super::window::*;
use super::*;
use crate::core::config::Zone;
use crate::core::engine_core::{decide_attribution, AttributionDecision, CandidateWindow};
use std::time::Duration;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowRect, IsIconic, IsZoomed, ShowWindow, SW_MAXIMIZE,
};

#[test]
fn normalize_path_is_case_insensitive_and_slash_agnostic() {
    // AHK `matchType: path` parity (T3): `/` and `\` are equivalent and
    // comparison ignores case and surrounding whitespace.
    assert_eq!(
        normalize_path(r"C:/Program Files/App/app.EXE"),
        normalize_path(r"c:\program files\app\app.exe")
    );
    assert_eq!(normalize_path("  C:\\App\\A.exe  "), "c:\\app\\a.exe");
}

#[test]
fn strict_matching_accepts_full_path_only() {
    let candidates = vec![normalize_path(r"C:\Program Files\Vendor\app.exe")];
    assert!(path_matches(
        r"C:/Program Files/Vendor/APP.EXE",
        &candidates
    ));
    assert!(path_matches(
        r"  c:\program files\vendor\app.exe  ",
        &candidates
    ));
}

#[test]
fn strict_matching_rejects_exe_name_only_and_title_only() {
    let candidates = vec![normalize_path(r"C:\Program Files\Vendor\app.exe")];
    // An exe basename is not a full path — no fallback (Decision 4).
    assert!(!path_matches("app.exe", &candidates));
    assert!(!path_matches(r"C:\Other\app.exe", &candidates));
    // A window title is never an identity signal.
    assert!(!path_matches("MarketHubTS - Helium", &candidates));
    assert!(!path_matches("", &candidates));
}

#[test]
fn find_window_by_paths_min_short_circuits_on_empty_candidates() {
    assert!(find_window_by_paths_min(&[], DEFAULT_MIN_WINDOW_PX).is_none());
    assert!(find_window_by_paths_min_restoring(&[], DEFAULT_MIN_WINDOW_PX).is_none());
}

#[test]
fn iconic_rect_eligible_rejects_cloaked_and_small_normal_rects() {
    // Cloaked-minimized (another virtual desktop) stays ineligible even
    // with a large normal rect — the branch that cannot be covered with
    // a real window without a second virtual desktop.
    assert!(!iconic_rect_eligible(true, rect(0, 0, 800, 600), 150));
    assert!(iconic_rect_eligible(false, rect(0, 0, 800, 600), 150));
    // Both axes must exceed min_px (strictly greater, matching the
    // non-iconic GetWindowRect check).
    assert!(!iconic_rect_eligible(false, rect(0, 0, 150, 600), 150));
    assert!(!iconic_rect_eligible(false, rect(0, 0, 800, 150), 150));
    assert!(!iconic_rect_eligible(false, rect(0, 0, 100, 100), 150));
    assert!(iconic_rect_eligible(false, rect(0, 0, 151, 151), 150));
    // Position is irrelevant, only size (a minimized window's normal
    // rect keeps its pre-minimize position/size).
    assert!(iconic_rect_eligible(
        false,
        rect(-32000, -32000, -31200, -31400),
        150
    ));
}

#[test]
fn resolution_prefers_exact_config_path() {
    let mut zone = Zone::new(1, "App", "app.exe", 0.0, 0.0, 50.0, 100.0);
    zone.path = r"C:\Program Files\Vendor\app.exe".into();
    let running = vec![r"D:\Elsewhere\app.exe".to_string()];
    assert_eq!(
        resolve_zone_paths(&zone, &running),
        ZoneResolution::Resolved {
            candidates: vec![r"C:\Program Files\Vendor\app.exe".to_string()],
            source: ResolutionSource::ExactConfig,
        }
    );
}

#[test]
fn resolution_is_unassigned_when_exe_and_path_are_empty() {
    let zone = Zone::new(1, "", "", 0.0, 0.0, 50.0, 100.0);
    assert_eq!(
        resolve_zone_paths(&zone, &[r"C:\App\app.exe".to_string()]),
        ZoneResolution::Unassigned
    );
}

#[test]
fn resolution_collects_running_process_paths_by_exe_basename() {
    let zone = Zone::new(1, "Chrome", "CHROME.EXE", 0.0, 0.0, 50.0, 100.0);
    // A single matching installation still resolves normally.
    let running = vec![
        r"C:\Program Files\Google\Chrome\chrome.exe".to_string(),
        r"C:\Windows\System32\notepad.exe".to_string(),
    ];
    assert_eq!(
        resolve_zone_paths(&zone, &running),
        ZoneResolution::Resolved {
            candidates: vec![r"C:\Program Files\Google\Chrome\chrome.exe".to_string()],
            source: ResolutionSource::RunningProcess,
        }
    );
}

#[test]
fn resolution_is_unresolved_without_a_running_process() {
    let zone = Zone::new(1, "Helium", "Helium.exe", 0.0, 0.0, 50.0, 100.0);
    let running = vec![r"C:\Program Files\Google\Chrome\chrome.exe".to_string()];
    assert_eq!(
        resolve_zone_paths(&zone, &running),
        ZoneResolution::Unresolved
    );
}

#[test]
fn resolution_from_pid_uses_launched_process_source() {
    let pid = std::process::id();
    let resolution = resolution_from_pid(pid).expect("own process path must resolve");
    match resolution {
        ZoneResolution::Resolved { candidates, source } => {
            assert_eq!(source, ResolutionSource::LaunchedProcess);
            assert_eq!(candidates.len(), 1);
            assert!(candidates[0].to_ascii_lowercase().contains("screenlayout"));
        }
        other => panic!("unexpected resolution: {other:?}"),
    }
}

#[test]
fn no_window_failure_distinguishes_running_from_not_running() {
    assert_eq!(no_window_failure(true), ZoneFailure::NoEligibleWindow);
    assert_eq!(no_window_failure(false), ZoneFailure::NotRunning);
}

#[test]
fn attach_zone_never_spawns_even_during_launch_arrange() {
    let mut zone = Zone::new(
        1,
        "Missing",
        "zoneflow-no-such-app-xyz.exe",
        0.0,
        0.0,
        50.0,
        100.0,
    );
    zone.launch_mode = crate::core::config::LaunchMode::Attach;
    let cfg = crate::core::config::AppConfig::default();
    let execution = execute_zone_with_context(
        &zone,
        Rect {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        },
        &cfg,
        true, // Launch & Arrange verb
        &[],  // no running processes
        &std::collections::HashSet::new(),
        &mut UnsnapCache::default(),
    );
    assert_eq!(
        execution,
        ZoneExecution::Failed {
            failure: ZoneFailure::Unresolved,
            message: "could not resolve zoneflow-no-such-app-xyz.exe to a full path".into(),
            launched: false,
        }
    );
}

#[test]
fn zone_execution_exposes_message_success_and_launched() {
    let snapped = ZoneExecution::Snapped {
        message: "snapped app.exe to 0,0 100x100".into(),
        launched: true,
        hwnd: 42,
    };
    assert!(snapped.is_success());
    assert!(snapped.launched());
    assert_eq!(snapped.message(), "snapped app.exe to 0,0 100x100");
    let failed = ZoneExecution::Failed {
        failure: ZoneFailure::Unassigned,
        message: "zone 1 has no application assigned".into(),
        launched: false,
    };
    assert!(!failed.is_success());
    assert!(!failed.launched());
    assert_eq!(failed.message(), "zone 1 has no application assigned");
}

#[test]
fn launched_then_no_window_failure_records_launched() {
    // A real spawn is impractical in a unit test; the pure constructor used
    // by execute_zone_inner pins the flag on the failure path.
    let execution = no_window_execution(
        ZoneFailure::NoEligibleWindow,
        "app.exe has no arrangeable window (hidden/0x0)".into(),
        true,
    );
    assert!(!execution.is_success());
    assert!(
        execution.launched(),
        "a spawned process must be recorded even when no window appeared"
    );
    assert_eq!(
        execution.message(),
        "app.exe has no arrangeable window (hidden/0x0)"
    );
}

/* ---------------- Finding 1: no duplicate launches in one operation --------------- */

#[test]
fn record_launched_path_is_idempotent_and_normalizes() {
    let mut snapshot = Vec::new();
    record_launched_path(&mut snapshot, r"C:\Program Files\Vendor\app.exe".into());
    // Same path with different separators/case must not be added twice.
    record_launched_path(&mut snapshot, r"c:/program files/vendor/APP.EXE".into());
    assert_eq!(snapshot.len(), 1);
}

#[test]
fn two_zones_same_exe_launch_only_once_with_evolving_snapshot() {
    // Deterministic simulation of apply_profile's loop using the exact pure
    // helpers the real execution path uses — no real process is spawned.
    let zone1 = Zone::new(1, "App", "app.exe", 0.0, 0.0, 50.0, 100.0);
    let zone2 = Zone::new(2, "App", "app.exe", 50.0, 0.0, 50.0, 100.0);
    let mut snapshot: Vec<String> = Vec::new(); // app initially not running

    // Zone 1: no running candidate -> launch.
    let r1 = resolve_zone_paths(&zone1, &snapshot);
    assert_eq!(r1, ZoneResolution::Unresolved);
    assert!(zone_needs_launch(&zone1, &r1, true, &snapshot));
    // execute_zone_inner records the launched path into the shared snapshot.
    let launched = r"C:\Program Files\Vendor\app.exe".to_string();
    record_launched_path(&mut snapshot, launched.clone());

    // Zone 2: same exe now resolves to the launched path -> no second launch.
    let r2 = resolve_zone_paths(&zone2, &snapshot);
    assert_eq!(
        r2,
        ZoneResolution::Resolved {
            candidates: vec![launched],
            source: ResolutionSource::RunningProcess,
        }
    );
    assert!(
        !zone_needs_launch(&zone2, &r2, true, &snapshot),
        "the second zone must see the launched app as running"
    );
}

#[test]
fn two_zones_same_exact_path_launch_only_once_with_evolving_snapshot() {
    let path = r"C:\Program Files\Vendor\app.exe".to_string();
    let mut zone1 = Zone::new(1, "App", "app.exe", 0.0, 0.0, 50.0, 100.0);
    zone1.path = path.clone();
    let mut zone2 = Zone::new(2, "App", "app.exe", 50.0, 0.0, 50.0, 100.0);
    zone2.path = path.clone();
    let mut snapshot: Vec<String> = Vec::new();

    // Exact configured path is a candidate even when not running -> launch.
    let r1 = resolve_zone_paths(&zone1, &snapshot);
    assert_eq!(
        r1,
        ZoneResolution::Resolved {
            candidates: vec![path.clone()],
            source: ResolutionSource::ExactConfig,
        }
    );
    assert!(zone_needs_launch(&zone1, &r1, true, &snapshot));
    record_launched_path(&mut snapshot, path.clone());

    // Second zone sees the exact path as running -> no second launch.
    let r2 = resolve_zone_paths(&zone2, &snapshot);
    assert!(
        !zone_needs_launch(&zone2, &r2, true, &snapshot),
        "the second zone must not spawn the same exact path again"
    );
}

/* ---------------- Finding 2: ambiguity instead of arbitrary selection --------------- */

#[test]
fn pathless_zone_with_two_distinct_paths_is_ambiguous_and_never_launches() {
    let zone = Zone::new(1, "Chrome", "chrome.exe", 0.0, 0.0, 50.0, 100.0);
    let running = vec![
        r"C:\Program Files\Google\Chrome\chrome.exe".to_string(),
        r"D:\Portable\chrome.exe".to_string(),
    ];
    let resolution = resolve_zone_paths(&zone, &running);
    assert_eq!(
        resolution,
        ZoneResolution::Ambiguous {
            paths: running.clone(),
        }
    );
    assert!(
        !zone_needs_launch(&zone, &resolution, true, &running),
        "an ambiguous assignment must never be launched"
    );
}

#[test]
fn ambiguous_zone_reports_failure_with_both_paths_without_spawning() {
    let zone = Zone::new(1, "Chrome", "chrome.exe", 0.0, 0.0, 50.0, 100.0);
    let cfg = crate::core::config::AppConfig::default();
    let a = r"C:\Program Files\Google\Chrome\chrome.exe".to_string();
    let b = r"D:\Portable\chrome.exe".to_string();
    let execution = execute_zone_with_context(
        &zone,
        Rect {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        },
        &cfg,
        true, // Launch & Arrange — still must not pick an arbitrary install
        &[a.clone(), b.clone()],
        &std::collections::HashSet::new(),
        &mut UnsnapCache::default(),
    );
    assert_eq!(
        execution,
        ZoneExecution::Failed {
            failure: ZoneFailure::AmbiguousPath,
            message: format!(
                "chrome.exe matches multiple installations; re-assign with an exact path: {a}, {b}"
            ),
            launched: false,
        }
    );
}

/* ---------------- BAT/CMD launcher execution outcomes ---------------- */

fn launcher_zone(script: &str) -> Zone {
    let mut z = Zone::new(1, "Script app", "app.exe", 0.0, 0.0, 50.0, 100.0);
    z.path = r"C:\App\app.exe".into();
    z.launcher_path = script.into();
    z
}

fn candidate(hwnd: isize, pid: u32) -> CandidateWindow {
    CandidateWindow {
        hwnd,
        pid,
        class: format!("class-{hwnd}"),
        process_path: format!(r"C:\App\app{hwnd}.exe"),
        title: format!("App {hwnd}"),
        rect: Rect::default(),
    }
}

/* ---------------- WP7: ambiguity settle timer resets on each new window ---------------- */

#[test]
fn delayed_second_window_resets_quiet_period_and_yields_ambiguous() {
    let t0 = std::time::Instant::now();
    let mut tracker = AttributionTracker::new(AMBIGUITY_SETTLE_MS);

    // First unique window appears at t0.
    tracker.observe(1, t0);
    assert!(!tracker.is_settled(t0));

    // Second unique window appears at t0+300ms -> quiet period resets.
    let t_second = t0 + std::time::Duration::from_millis(300);
    tracker.observe(1, t_second);

    // The old first_seen logic would have broken at t0+400ms. After the
    // reset, that point is no longer a settle point: the tracker waits a
    // full quiet period from the SECOND window instead.
    assert!(
        !tracker.is_settled(t0 + std::time::Duration::from_millis(AMBIGUITY_SETTLE_MS)),
        "the old break point must not be a settle point once a later window was seen"
    );
    assert!(!tracker.is_settled(t_second));
    assert!(!tracker.is_settled(t_second + std::time::Duration::from_millis(399)));
    assert!(tracker.is_settled(t_second + std::time::Duration::from_millis(400)));

    // Final attribution sees both windows -> Ambiguous (never snaps first).
    let a = candidate(1, 100);
    let b = candidate(2, 101);
    assert_eq!(
        decide_attribution(vec![a.clone(), b.clone()]),
        AttributionDecision::Ambiguous(vec![a, b])
    );
}

#[test]
fn repeated_enumeration_of_same_hwnd_does_not_reset_quiet_period() {
    let t0 = std::time::Instant::now();
    let mut tracker = AttributionTracker::new(AMBIGUITY_SETTLE_MS);
    tracker.observe(1, t0); // first discovery

    // Repeated polls see the same HWND -> new_count == 0 -> no reset.
    for ms in [100, 200, 300] {
        tracker.observe(0, t0 + std::time::Duration::from_millis(ms));
    }
    assert!(!tracker.is_settled(t0 + std::time::Duration::from_millis(399)));
    assert!(tracker.is_settled(t0 + std::time::Duration::from_millis(400)));

    // A single window (even enumerated repeatedly) decides as Single.
    let w = candidate(7, 200);
    assert_eq!(
        decide_attribution(vec![w.clone(), w.clone()]),
        AttributionDecision::Single(w)
    );
}

#[test]
fn single_window_settles_after_quiet_period_to_single() {
    let t0 = std::time::Instant::now();
    let mut tracker = AttributionTracker::new(AMBIGUITY_SETTLE_MS);
    tracker.observe(1, t0);
    assert!(!tracker.is_settled(t0 + std::time::Duration::from_millis(399)));
    let settled_at = t0 + std::time::Duration::from_millis(400);
    assert!(tracker.is_settled(settled_at));
    // The settled branch of the loop-exit decision (deadline still ahead).
    assert!(should_stop_attribution(
        settled_at,
        settled_at + std::time::Duration::from_secs(1),
        &tracker
    ));

    let w = candidate(42, 300);
    assert_eq!(
        decide_attribution(vec![w.clone()]),
        AttributionDecision::Single(w)
    );
}

#[test]
fn multiple_windows_decide_as_ambiguous() {
    let a = candidate(10, 400);
    let b = candidate(11, 401);
    let c = candidate(12, 402);
    assert_eq!(
        decide_attribution(vec![a.clone(), b.clone(), c.clone()]),
        AttributionDecision::Ambiguous(vec![a, b, c])
    );
}

#[test]
fn deadline_forces_decision_on_what_was_seen_without_false_single() {
    let t0 = std::time::Instant::now();
    let deadline = t0 + std::time::Duration::from_secs(LAUNCH_WINDOW_POLL_SECS);
    let mut tracker = AttributionTracker::new(AMBIGUITY_SETTLE_MS);
    tracker.observe(2, t0); // two windows seen, quiet period not elapsed

    // Not settled yet, but the deadline still stops the loop (no hang).
    assert!(!tracker.is_settled(t0 + std::time::Duration::from_millis(100)));
    assert!(should_stop_attribution(deadline, deadline, &tracker));

    // Decision is made on what was seen: >1 window is Ambiguous, not Single.
    let a = candidate(20, 500);
    let b = candidate(21, 501);
    assert_eq!(
        decide_attribution(vec![a.clone(), b.clone()]),
        AttributionDecision::Ambiguous(vec![a, b])
    );
}

/* ---------------- WP7: failed Job PID query is a truthful error ---------------- */

#[test]
fn job_query_failure_is_failed_outcome_and_never_proceeds() {
    let outcome = JobQueryOutcome::from_query_result(Err("access denied".to_string()));
    assert_eq!(
        outcome,
        JobQueryOutcome::Failed("access denied".to_string())
    );
    // A failure must NOT be a Proceed(empty) that would use the EXE override.
    assert!(!matches!(outcome, JobQueryOutcome::Proceed(_)));
}

#[test]
fn job_query_success_empty_proceeds_to_existing_fallback_path() {
    let outcome = JobQueryOutcome::from_query_result(Ok(vec![]));
    assert_eq!(outcome, JobQueryOutcome::Proceed(vec![]));
}

#[test]
fn job_query_success_with_pids_proceeds() {
    let outcome = JobQueryOutcome::from_query_result(Ok(vec![100, 200, 300]));
    assert_eq!(outcome, JobQueryOutcome::Proceed(vec![100, 200, 300]));
}

#[test]
fn launcher_zone_with_metacharacter_reports_launcher_failed_and_never_launches() {
    // A metacharacter in the script path is rejected BEFORE any process is
    // created. The configured EXE must not be launched as a substitute.
    let zone = launcher_zone(r"C:\Scripts\run&evil.bat");
    let cfg = crate::core::config::AppConfig::default();
    let execution = execute_zone_with_context(
        &zone,
        Rect {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        },
        &cfg,
        true, // Launch & Arrange — would launch if the EXE were substituted
        &[],
        &std::collections::HashSet::new(),
        &mut UnsnapCache::default(),
    );
    assert_eq!(
        execution,
        ZoneExecution::Failed {
            failure: ZoneFailure::LauncherFailed,
            message: format!(
                "invalid launcher script '{}': path contains CMD metacharacter '&'",
                r"C:\Scripts\run&evil.bat"
            ),
            launched: false,
        }
    );
}

#[test]
fn launcher_zone_with_bad_extension_reports_launcher_failed() {
    let zone = launcher_zone(r"C:\Scripts\run.exe");
    let cfg = crate::core::config::AppConfig::default();
    let execution = execute_zone_with_context(
        &zone,
        Rect {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        },
        &cfg,
        true,
        &[],
        &std::collections::HashSet::new(),
        &mut UnsnapCache::default(),
    );
    assert_eq!(
        execution.failure_for_test(),
        Some(ZoneFailure::LauncherFailed)
    );
    assert!(!execution.launched());
    assert!(execution.message().contains(".bat or .cmd"));
}

#[test]
fn launcher_zone_in_apply_mode_never_runs_the_script() {
    // D1: Apply arranges running windows only. With no EXE override the
    // launcher cannot be attributed, so we report that honestly instead of
    // running the script or launching the EXE.
    let mut zone = launcher_zone(r"C:\Scripts\run.bat");
    zone.path.clear();
    let cfg = crate::core::config::AppConfig::default();
    let execution = execute_zone_with_context(
        &zone,
        Rect {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        },
        &cfg,
        false, // Apply
        &[],
        &std::collections::HashSet::new(),
        &mut UnsnapCache::default(),
    );
    assert_eq!(
        execution.failure_for_test(),
        Some(ZoneFailure::NoEligibleWindow)
    );
    assert!(!execution.launched());
    assert!(execution.message().contains("was not run (Apply/Attach)"));
}

#[test]
fn launcher_zone_in_attach_mode_never_runs_the_script() {
    let mut zone = launcher_zone(r"C:\Scripts\run.bat");
    zone.path.clear();
    zone.launch_mode = crate::core::config::LaunchMode::Attach;
    let cfg = crate::core::config::AppConfig::default();
    let execution = execute_zone_with_context(
        &zone,
        Rect {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        },
        &cfg,
        true, // Launch & Arrange, but Attach mode forbids launching
        &[],
        &std::collections::HashSet::new(),
        &mut UnsnapCache::default(),
    );
    assert_eq!(
        execution.failure_for_test(),
        Some(ZoneFailure::NoEligibleWindow)
    );
    assert!(!execution.launched());
}

#[test]
fn exact_path_still_wins_unambiguously_over_running_duplicates() {
    let mut zone = Zone::new(1, "Chrome", "chrome.exe", 0.0, 0.0, 50.0, 100.0);
    zone.path = r"D:\Portable\chrome.exe".into();
    let running = vec![
        r"C:\Program Files\Google\Chrome\chrome.exe".to_string(),
        r"D:\Portable\chrome.exe".to_string(),
    ];
    assert_eq!(
        resolve_zone_paths(&zone, &running),
        ZoneResolution::Resolved {
            candidates: vec![r"D:\Portable\chrome.exe".to_string()],
            source: ResolutionSource::ExactConfig,
        }
    );
}

/* ---------------- F4: UnsnapCache policy ---------------- */

fn rect(l: i32, t: i32, r: i32, b: i32) -> RECT {
    RECT {
        left: l,
        top: t,
        right: r,
        bottom: b,
    }
}

#[test]
fn unsnap_cache_first_seen_wins_and_take_removes() {
    let mut cache = UnsnapCache::default();
    cache.insert_first_seen(10, rect(0, 0, 400, 300));
    // Second insert for the same hwnd must not overwrite the original.
    cache.insert_first_seen(10, rect(50, 50, 900, 700));
    assert!(cache.contains(10));
    assert_eq!(cache.map.len(), 1);
    assert_eq!(cache.take(10), Some(rect(0, 0, 400, 300)));
    assert!(!cache.contains(10));
    assert_eq!(cache.take(10), None);
    assert!(cache.order.is_empty());
}

#[test]
fn unsnap_cache_prunes_dead_windows() {
    let mut cache = UnsnapCache::default();
    for h in [1, 2, 3] {
        cache.insert_first_seen(h, rect(0, 0, 100, 100));
    }
    cache.prune_dead_with(|h| h != 2);
    assert!(cache.contains(1) && cache.contains(3));
    assert!(!cache.contains(2));
    assert_eq!(cache.order.iter().copied().collect::<Vec<_>>(), vec![1, 3]);
}

#[test]
fn unsnap_cache_caps_at_64_evicting_oldest() {
    let mut cache = UnsnapCache::default();
    for h in 0..(UNSNAP_CACHE_CAP as isize + 6) {
        cache.insert_first_seen(h, rect(0, 0, 100, 100));
    }
    assert_eq!(cache.map.len(), UNSNAP_CACHE_CAP);
    // The six oldest hwnds were evicted; the newest survive.
    for h in 0..6 {
        assert!(!cache.contains(h), "oldest {h} must be evicted");
    }
    assert!(cache.contains(6));
    assert!(cache.contains(UNSNAP_CACHE_CAP as isize + 5));
    assert_eq!(cache.order.len(), UNSNAP_CACHE_CAP);
    assert_eq!(cache.order.front(), Some(&6));
}

#[test]
fn placement_rect_for_cached_uses_cached_size_at_current_top_left() {
    let current = rect(100, 100, 900, 700);
    let cached = rect(0, 0, 400, 300);
    // rcNormalPosition is outer-coordinate based: the cached outer
    // size at the current outer top-left (N8: the old margin
    // subtract/add-back was algebraically a no-op — identical
    // results for margins vs zero borders was the tell).
    assert_eq!(
        placement_rect_for_cached(current, cached),
        rect(100, 100, 500, 400)
    );
}

#[test]
fn move_only_target_compensates_invisible_borders() {
    // N7: the visible frame must land at (x, y), so the outer
    // top-left shifts by the left/top invisible borders.
    assert_eq!(move_only_target(200, 150, (8, 8, 8, 8)), (192, 142));
    assert_eq!(move_only_target(200, 150, (4, 3, 4, 3)), (196, 147));
    // No borders: unchanged.
    assert_eq!(move_only_target(200, 150, (0, 0, 0, 0)), (200, 150));
}

#[test]
fn unsnap_cache_dirty_flag_tracks_mutations_and_sync() {
    // N4: dirty set on insert/remove/take/prune, cleared on sync.
    let mut cache = UnsnapCache::default();
    assert!(!cache.dirty, "fresh cache is clean");
    cache.insert_first_seen(10, rect(0, 0, 400, 300));
    assert!(cache.dirty, "insert must dirty the cache");
    cache.mark_synced();
    assert!(!cache.dirty, "sync clears the flag");
    // Re-insert of an already-present hwnd is not a mutation.
    cache.insert_first_seen(10, rect(50, 50, 900, 700));
    assert!(!cache.dirty, "first-seen-wins no-op must stay clean");
    // Remove of a present entry dirties; of an absent one does not.
    cache.remove(99);
    assert!(!cache.dirty, "removing an absent entry is not a mutation");
    cache.remove(10);
    assert!(cache.dirty, "remove must dirty the cache");
    cache.mark_synced();
    cache.insert_first_seen(11, rect(0, 0, 100, 100));
    cache.mark_synced();
    assert_eq!(cache.take(11), Some(rect(0, 0, 100, 100)));
    assert!(cache.dirty, "take must dirty the cache");
    cache.mark_synced();
    cache.insert_first_seen(12, rect(0, 0, 100, 100));
    cache.mark_synced();
    cache.prune_dead_with(|_| false);
    assert!(cache.dirty, "pruning a dead entry must dirty the cache");
    assert!(cache.map.is_empty());
}

/* ---------------- F4: real-window restore ---------------- */

unsafe extern "system" fn test_window_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: windows::Win32::Foundation::WPARAM,
    lp: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    // SAFETY: all arguments are the ones Windows passed to this callback.
    unsafe { windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wp, lp) }
}

/// Hidden, never-shown per-thread owner window so owned test top-level windows
/// stay off the Windows taskbar and Alt+Tab switcher WITHOUT setting
/// `WS_EX_TOOLWINDOW` (which ZoneFlow's own `is_real_window_min_inner` rejects).
fn hidden_test_owner() -> HWND {
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW,
        WS_EX_NOACTIVATE, WS_POPUP,
    };
    thread_local! {
        static OWNER: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    }
    static OWNER_CLASS_ONCE: std::sync::Once = std::sync::Once::new();
    OWNER_CLASS_ONCE.call_once(|| unsafe {
        let hinstance =
            windows::Win32::System::LibraryLoader::GetModuleHandleW(None).expect("module handle");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(test_window_wndproc),
            hInstance: hinstance.into(),
            lpszClassName: windows::core::w!("ZoneFlow.TestOwner.7f3a9b7c"),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
    });
    let existing = OWNER.with(|cell| cell.get());
    if existing != 0 {
        let h = HWND(existing as *mut _);
        // SAFETY: `IsWindow` takes an HWND by value and validates it.
        if unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(h)).as_bool() } {
            return h;
        }
    }
    // SAFETY: class registered above; window is never shown (`WS_POPUP`, no `WS_VISIBLE`).
    let owner = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(WS_EX_NOACTIVATE.0),
            windows::core::w!("ZoneFlow.TestOwner.7f3a9b7c"),
            windows::core::w!("ZoneFlow Test Owner"),
            WINDOW_STYLE(WS_POPUP.0),
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )
    }
    .expect("hidden test owner creation failed");
    OWNER.with(|cell| cell.set(owner.0 as isize));
    owner
}

/// RAII guard for the few tests that must activate a test window to exercise
/// `GetForegroundWindow()` paths: restores the user's prior foreground window
/// on drop so tests don't leave focus stranded.
struct ForegroundRestoreGuard {
    prev: HWND,
}

impl ForegroundRestoreGuard {
    fn capture() -> Self {
        // SAFETY: `GetForegroundWindow` takes no arguments and reads no caller memory.
        let prev = unsafe { GetForegroundWindow() };
        Self { prev }
    }
}

impl Drop for ForegroundRestoreGuard {
    fn drop(&mut self) {
        if !self.prev.0.is_null() {
            // SAFETY: `IsWindow` validates `self.prev` before attempting to restore focus.
            unsafe {
                if windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(self.prev)).as_bool() {
                    let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(self.prev);
                }
            }
        }
    }
}

/// Create a real Win32 top-level window for tests that is 100% transparent and
/// click-through (`WS_EX_LAYERED | WS_EX_TRANSPARENT` with `LWA_ALPHA = 0`),
/// kept off the taskbar/Alt+Tab via a hidden owner window, and shown with
/// `SW_SHOWNOACTIVATE`. Keeps `IsWindowVisible == true`, `DWMWA_CLOAKED == 0`,
/// and exact `DWMWA_EXTENDED_FRAME_BOUNDS` so real DWM/Win32 tests stay faithful
/// without flashing on screen or disturbing the user.
pub(crate) fn create_silent_test_window_with_style(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    style: windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE,
    activatable: bool,
) -> HWND {
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, RegisterClassW, SetLayeredWindowAttributes, ShowWindow, LWA_ALPHA,
        SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TRANSPARENT,
    };
    static CLASS_ONCE: std::sync::Once = std::sync::Once::new();
    CLASS_ONCE.call_once(|| unsafe {
        let hinstance =
            windows::Win32::System::LibraryLoader::GetModuleHandleW(None).expect("module handle");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(test_window_wndproc),
            hInstance: hinstance.into(),
            lpszClassName: windows::core::w!("ZoneFlow.TestWindow.7f3a9b7c"),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
    });
    let owner = hidden_test_owner();
    let mut ex = WS_EX_LAYERED | WS_EX_TRANSPARENT;
    if !activatable {
        ex |= WS_EX_NOACTIVATE;
    }
    // SAFETY: class registered above; `owner` is a hidden top-level window on this thread.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(ex.0),
            windows::core::w!("ZoneFlow.TestWindow.7f3a9b7c"),
            windows::core::w!("ZoneFlow Test Window"),
            style,
            x,
            y,
            w,
            h,
            Some(owner),
            None,
            None,
            None,
        )
    }
    .expect("test window creation failed");
    // SAFETY: `hwnd` has `WS_EX_LAYERED`; setting alpha=0 before showing ensures zero visual flash.
    unsafe {
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
    pump_test_messages();
    hwnd
}

pub(crate) fn create_silent_test_window(x: i32, y: i32, w: i32, h: i32) -> HWND {
    use windows::Win32::UI::WindowsAndMessaging::{WINDOW_STYLE, WS_OVERLAPPEDWINDOW};
    create_silent_test_window_with_style(x, y, w, h, WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0), false)
}

pub(crate) fn create_silent_fixed_test_window(x: i32, y: i32, w: i32, h: i32) -> HWND {
    use windows::Win32::UI::WindowsAndMessaging::{WINDOW_STYLE, WS_OVERLAPPED};
    create_silent_test_window_with_style(x, y, w, h, WINDOW_STYLE(WS_OVERLAPPED.0), false)
}

pub(crate) fn destroy_silent_test_window(hwnd: HWND) {
    destroy_test_window(hwnd);
}

fn create_activatable_test_window(x: i32, y: i32, w: i32, h: i32) -> HWND {
    use windows::Win32::UI::WindowsAndMessaging::{WINDOW_STYLE, WS_OVERLAPPEDWINDOW};
    create_silent_test_window_with_style(x, y, w, h, WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0), true)
}

/// Create a small visible (but fully transparent, non-activating) top-level
/// window for Win32/DWM tests.
fn create_test_window(x: i32, y: i32, w: i32, h: i32) -> HWND {
    create_silent_test_window(x, y, w, h)
}

fn pump_test_messages() {
    pump_messages();
}

fn test_window_rect(hwnd: HWND) -> RECT {
    let mut r = RECT::default();
    // SAFETY: `hwnd` is a live test window; `r` is a local out-param.
    unsafe {
        GetWindowRect(hwnd, &mut r).expect("GetWindowRect on test window");
    }
    r
}

/// Visible frame of a live test window via a direct
/// `DWMWA_EXTENDED_FRAME_BOUNDS` read (no `GetWindowRect` fallback),
/// so exact-frame assertions cannot be masked by the outer rect.
fn test_extended_frame_rect(hwnd: HWND) -> Rect {
    let mut dwm = RECT::default();
    // SAFETY: `hwnd` is a live test window; `dwm` is a local out-param
    // whose size matches the `RECT` expected for this attribute.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut dwm as *mut _ as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .expect("extended frame bounds on test window");
    }
    Rect {
        x: dwm.left,
        y: dwm.top,
        w: dwm.right - dwm.left,
        h: dwm.bottom - dwm.top,
    }
}

fn destroy_test_window(hwnd: HWND) {
    // SAFETY: `hwnd` was created by this test on this thread.
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
    }
    pump_test_messages();
}

/// Config whose single zone covers the whole work area and whose exact
/// path is this test binary, so `restore_active`'s zone matching finds
/// the test window by process path.
fn restore_test_cfg() -> crate::core::config::AppConfig {
    let mut cfg = crate::core::config::default_config();
    let exe = std::env::current_exe().expect("current exe");
    let mut zone = Zone::new(1, "Test", "test.exe", 0.0, 0.0, 100.0, 100.0);
    zone.path = exe.to_string_lossy().into_owned();
    cfg.active_mut().zones = vec![zone];
    cfg
}

#[test]
fn restore_active_snapped_window_unsnaps_to_cached_size() {
    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _fg_guard = ForegroundRestoreGuard::capture();
    let hwnd = create_activatable_test_window(200, 200, 420, 320);
    let original = test_window_rect(hwnd);
    let cfg = restore_test_cfg();
    let area = work_area();
    let zone_rect = compute_zones(cfg.active(), area)[0].1;
    // Snap into the zone, remembering the original rect first (F4).
    let mut cache = UnsnapCache::default();
    cache.record(hwnd.0 as isize);
    assert_eq!(cache.map.get(&(hwnd.0 as isize)), Some(&original));
    move_window_with_retries(hwnd, zone_rect, 2);
    pump_test_messages();
    assert!(
        wait_until(Duration::from_secs(5), || {
            let snapped = test_window_rect(hwnd);
            (snapped.right - snapped.left, snapped.bottom - snapped.top)
                != (
                    original.right - original.left,
                    original.bottom - original.top,
                )
        }),
        "snap must change the window size for this test to mean anything"
    );
    let snapped = test_window_rect(hwnd);
    focus_window_attached(hwnd);
    pump_test_messages();
    assert!(
        wait_until(Duration::from_secs(5), || {
            // SAFETY: GetForegroundWindow takes no arguments and reads no
            // caller memory.
            let fg = unsafe { GetForegroundWindow() };
            fg == hwnd
        }),
        "test window must be foreground for restore_active"
    );
    let outcome = restore_active(&cfg, area, &std::collections::HashSet::new(), &mut cache);
    assert_eq!(outcome, RestoreOutcome::UnsnapRestored);
    assert!(
        !cache.contains(hwnd.0 as isize),
        "entry consumed by restore"
    );
    let (ow, oh) = (
        original.right - original.left,
        original.bottom - original.top,
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            let restored = test_window_rect(hwnd);
            let (rw, rh) = (
                restored.right - restored.left,
                restored.bottom - restored.top,
            );
            (rw - ow).abs() <= 4 && (rh - oh).abs() <= 4
        }),
        "restored size must match original {ow}x{oh}"
    );
    // Top-left is kept from the snapped position.
    assert!(
        wait_until(Duration::from_secs(5), || {
            let restored = test_window_rect(hwnd);
            (restored.left - snapped.left).abs() <= 4 && (restored.top - snapped.top).abs() <= 4
        }),
        "top-left must be kept: snapped {snapped:?}"
    );
    destroy_test_window(hwnd);
}

#[test]
fn restore_active_maximized_window_snaps_to_zone_not_unsnap() {
    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _fg_guard = ForegroundRestoreGuard::capture();
    let hwnd = create_activatable_test_window(200, 200, 420, 320);
    let original = test_window_rect(hwnd);
    let cfg = restore_test_cfg();
    let area = work_area();
    let zone_rect = compute_zones(cfg.active(), area)[0].1;
    let mut cache = UnsnapCache::default();
    cache.insert_first_seen(hwnd.0 as isize, original);
    // SAFETY: `hwnd` is a live test window.
    unsafe {
        let _ = ShowWindow(hwnd, SW_MAXIMIZE);
    }
    pump_test_messages();
    assert!(
        wait_until(Duration::from_secs(5), || unsafe { IsZoomed(hwnd) }
            .as_bool()),
        "window must be maximized"
    );
    focus_window_attached(hwnd);
    pump_test_messages();
    assert!(
        wait_until(Duration::from_secs(5), || {
            // SAFETY: GetForegroundWindow takes no arguments and reads no
            // caller memory.
            let fg = unsafe { GetForegroundWindow() };
            fg == hwnd
        }),
        "test window must be foreground for restore_active"
    );
    let outcome = restore_active(&cfg, area, &std::collections::HashSet::new(), &mut cache);
    assert_eq!(
        outcome,
        RestoreOutcome::SnappedToZone,
        "maximized Win+Down must keep the historical zone behaviour"
    );
    assert!(
        cache.contains(hwnd.0 as isize),
        "maximized restore must not consume the cached size"
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            !unsafe { IsZoomed(hwnd) }.as_bool()
        }),
        "zone snap must un-maximize the window"
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            let after = test_window_rect(hwnd);
            (after.right - after.left - zone_rect.w).abs() <= 24
                && (after.bottom - after.top - zone_rect.h).abs() <= 24
        }),
        "window must land on the zone rect: zone {zone_rect:?}"
    );
    destroy_test_window(hwnd);
}

#[test]
fn restore_active_without_cache_keeps_existing_zone_behaviour() {
    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _fg_guard = ForegroundRestoreGuard::capture();
    let hwnd = create_activatable_test_window(200, 200, 420, 320);
    let cfg = restore_test_cfg();
    let area = work_area();
    let zone_rect = compute_zones(cfg.active(), area)[0].1;
    move_window_with_retries(hwnd, zone_rect, 2);
    pump_test_messages();
    focus_window_attached(hwnd);
    pump_test_messages();
    assert!(
        wait_until(Duration::from_secs(5), || {
            // SAFETY: GetForegroundWindow takes no arguments and reads no
            // caller memory.
            let fg = unsafe { GetForegroundWindow() };
            fg == hwnd
        }),
        "test window must be foreground for restore_active"
    );
    let mut cache = UnsnapCache::default();
    let outcome = restore_active(&cfg, area, &std::collections::HashSet::new(), &mut cache);
    assert_eq!(outcome, RestoreOutcome::SnappedToZone);
    destroy_test_window(hwnd);
}

#[test]
fn restore_active_setting_off_never_consults_cache() {
    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _fg_guard = ForegroundRestoreGuard::capture();
    let hwnd = create_activatable_test_window(200, 200, 420, 320);
    let original = test_window_rect(hwnd);
    let mut cfg = restore_test_cfg();
    cfg.settings.restore_unsnap_size = false;
    let area = work_area();
    let zone_rect = compute_zones(cfg.active(), area)[0].1;
    let mut cache = UnsnapCache::default();
    cache.insert_first_seen(hwnd.0 as isize, original);
    move_window_with_retries(hwnd, zone_rect, 2);
    pump_test_messages();
    focus_window_attached(hwnd);
    pump_test_messages();
    assert!(
        wait_until(Duration::from_secs(5), || {
            // SAFETY: GetForegroundWindow takes no arguments and reads no
            // caller memory.
            let fg = unsafe { GetForegroundWindow() };
            fg == hwnd
        }),
        "test window must be foreground for restore_active"
    );
    let outcome = restore_active(&cfg, area, &std::collections::HashSet::new(), &mut cache);
    assert_eq!(outcome, RestoreOutcome::SnappedToZone);
    assert!(
        cache.contains(hwnd.0 as isize),
        "setting off must leave the cache entry untouched"
    );
    destroy_test_window(hwnd);
}

/* ---------------- Minimized-window arrange (restore-on-arrange) ---------------- */

#[test]
fn minimized_window_missed_by_strict_found_by_restoring_and_restored_by_mover() {
    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let hwnd = create_test_window(200, 200, 420, 320);
    let exe = std::env::current_exe().expect("current exe");
    let candidates = vec![exe.to_string_lossy().into_owned()];
    // SAFETY: `hwnd` is a live test window created above on this thread.
    unsafe {
        let _ = ShowWindow(hwnd, windows::Win32::UI::WindowsAndMessaging::SW_MINIMIZE);
    }
    pump_test_messages();
    assert!(
        wait_until(Duration::from_secs(5), || unsafe { IsIconic(hwnd) }
            .as_bool()),
        "window must be minimized"
    );
    assert!(
        !is_real_window_min(hwnd, DEFAULT_MIN_WINDOW_PX),
        "strict predicate must miss a minimized window"
    );
    assert!(
        is_real_window_min_allow_iconic(hwnd, DEFAULT_MIN_WINDOW_PX),
        "restoring predicate must accept a non-cloaked minimized window \
         with a large normal rect"
    );
    assert_ne!(
        find_window_by_paths_min(&candidates, DEFAULT_MIN_WINDOW_PX),
        Some(hwnd),
        "strict lookup must miss the minimized window"
    );
    assert_eq!(
        find_window_by_paths_min_restoring(&candidates, DEFAULT_MIN_WINDOW_PX),
        Some(hwnd),
        "restoring lookup must find the minimized window"
    );
    let target = Rect {
        x: 300,
        y: 250,
        w: 500,
        h: 400,
    };
    move_window_with_settles(
        hwnd,
        target,
        2,
        Duration::from_millis(1),
        Duration::from_millis(1),
        Duration::from_millis(1),
    );
    pump_test_messages();
    assert!(
        wait_until(Duration::from_secs(5), || {
            !unsafe { IsIconic(hwnd) }.as_bool()
        }),
        "mover must restore the minimized window"
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            test_extended_frame_rect(hwnd) == target
        }),
        "restored window's visible frame must land pixel-exact on the target zone {target:?}"
    );
    destroy_test_window(hwnd);
}

#[test]
fn minimized_window_missed_by_strict_enumeration_found_by_allow_iconic() {
    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let hwnd = create_test_window(200, 200, 420, 320);
    let hwnd_id = hwnd.0 as isize;
    // SAFETY: `hwnd` is a live test window created above on this thread.
    unsafe {
        let _ = ShowWindow(hwnd, windows::Win32::UI::WindowsAndMessaging::SW_MINIMIZE);
    }
    pump_test_messages();
    assert!(
        wait_until(Duration::from_secs(5), || unsafe { IsIconic(hwnd) }
            .as_bool()),
        "window must be minimized"
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            enumerate_real_windows_allow_iconic(DEFAULT_MIN_WINDOW_PX)
                .iter()
                .any(|w| w.hwnd == hwnd_id)
        }),
        "allow-iconic enumeration must find the minimized window"
    );
    assert!(
        !enumerate_real_windows(DEFAULT_MIN_WINDOW_PX)
            .iter()
            .any(|w| w.hwnd == hwnd_id),
        "strict enumeration must miss the minimized window"
    );
    destroy_test_window(hwnd);
}

#[test]
fn mover_lands_maximized_window_visible_frame_exactly_on_zone() {
    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let hwnd = create_test_window(200, 200, 420, 320);
    // SAFETY: `hwnd` is a live test window created above on this thread.
    unsafe {
        let _ = ShowWindow(hwnd, SW_MAXIMIZE);
    }
    pump_test_messages();
    assert!(
        wait_until(Duration::from_secs(5), || unsafe { IsZoomed(hwnd) }
            .as_bool()),
        "window must be maximized before the mover runs"
    );
    let target = Rect {
        x: 300,
        y: 250,
        w: 500,
        h: 400,
    };
    move_window_with_settles(
        hwnd,
        target,
        2,
        Duration::from_millis(1),
        Duration::from_millis(1),
        Duration::from_millis(1),
    );
    pump_test_messages();
    assert!(
        wait_until(Duration::from_secs(5), || {
            !unsafe { IsZoomed(hwnd) }.as_bool()
        }),
        "mover must un-maximize the window"
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            test_extended_frame_rect(hwnd) == target
        }),
        "maximized window's visible frame must land pixel-exact on the zone {target:?}"
    );
    destroy_test_window(hwnd);
}

#[test]
fn mover_lands_visible_window_visible_frame_exactly_on_zone() {
    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let hwnd = create_test_window(200, 200, 420, 320);
    let target = Rect {
        x: 300,
        y: 250,
        w: 500,
        h: 400,
    };
    move_window_with_settles(
        hwnd,
        target,
        2,
        Duration::from_millis(1),
        Duration::from_millis(1),
        Duration::from_millis(1),
    );
    pump_test_messages();
    assert!(
        wait_until(Duration::from_secs(5), || {
            test_extended_frame_rect(hwnd) == target
        }),
        "visible window's visible frame must land pixel-exact on the zone {target:?}"
    );
    // retries=0 must still place once (iterations = max(retries, 1)).
    let target2 = Rect {
        x: 350,
        y: 300,
        w: 450,
        h: 350,
    };
    move_window_with_settles(
        hwnd,
        target2,
        0,
        Duration::from_millis(1),
        Duration::from_millis(1),
        Duration::from_millis(1),
    );
    pump_test_messages();
    assert!(
        wait_until(Duration::from_secs(5), || {
            test_extended_frame_rect(hwnd) == target2
        }),
        "retries=0 must still place the window exactly once on {target2:?}"
    );
    destroy_test_window(hwnd);
}

#[test]
fn mover_with_invalid_hwnd_treats_readback_failure_as_unverifiable() {
    // Read-back failure path (harness proxy): an invalid handle makes
    // every Win32 call fail, including the direct extended-frame read,
    // so the mover must stop after that placement instead of looping
    // or panicking. A live window whose DWM read fails mid-flight is
    // not reproducible in this harness.
    let target = Rect {
        x: 300,
        y: 250,
        w: 500,
        h: 400,
    };
    move_window_with_retries(HWND(std::ptr::null_mut()), target, 2);
}

#[test]
fn hidden_window_missed_by_restoring_lookup() {
    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let hwnd = create_test_window(200, 200, 420, 320);
    let exe = std::env::current_exe().expect("current exe");
    let candidates = vec![exe.to_string_lossy().into_owned()];
    // SAFETY: `hwnd` is a live test window created above on this thread.
    unsafe {
        let _ = ShowWindow(hwnd, windows::Win32::UI::WindowsAndMessaging::SW_HIDE);
    }
    pump_test_messages();
    assert!(
        wait_until(Duration::from_secs(5), || {
            !is_real_window_min_allow_iconic(hwnd, DEFAULT_MIN_WINDOW_PX)
                && find_window_by_paths_min_restoring(&candidates, DEFAULT_MIN_WINDOW_PX)
                    != Some(hwnd)
        }),
        "restoring predicate and lookup must still miss a hidden window"
    );
    assert!(
        !is_real_window_min_allow_iconic(hwnd, DEFAULT_MIN_WINDOW_PX),
        "restoring predicate must still miss a hidden window"
    );
    assert_ne!(
        find_window_by_paths_min_restoring(&candidates, DEFAULT_MIN_WINDOW_PX),
        Some(hwnd),
        "restoring lookup must still miss a hidden window"
    );
    destroy_test_window(hwnd);
}

#[test]
fn async_mover_places_captures_and_restores_normal_maximized_and_topmost() {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, GWL_EXSTYLE, WS_EX_TOPMOST};

    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let hwnd = create_test_window(120, 120, 460, 340);
    pump_test_messages();

    // 1) Normal window: capture -> place_window_once (with topmost=true) -> restore_window_state_async.
    let orig = capture_window_state(hwnd).expect("capture_window_state must succeed");
    assert!(!orig.was_zoomed);
    assert!(!orig.was_topmost);

    let desired = Rect {
        x: 300,
        y: 220,
        w: 520,
        h: 380,
    };
    let outer = compute_outer_for_visible(hwnd, desired);
    place_window_once(hwnd, outer, Some(true), true).expect("place_window_once must succeed");
    pump_test_messages();

    assert!(
        wait_until(Duration::from_secs(5), || {
            let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
            let is_topmost = (ex as u32 & WS_EX_TOPMOST.0) != 0;
            read_visible_frame(hwnd)
                .map(|r| (r.x - desired.x).abs() <= 4 && (r.w - desired.w).abs() <= 4 && is_topmost)
                .unwrap_or(false)
        }),
        "place_window_once must move window and apply topmost"
    );

    assert!(
        restore_window_state_async(hwnd, &orig),
        "restore_window_state_async must succeed for live window"
    );
    pump_test_messages();

    assert!(
        wait_until(Duration::from_secs(5), || {
            let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
            (ex as u32 & WS_EX_TOPMOST.0) == 0
        }),
        "restore_window_state_async must clear topmost when original was not topmost"
    );

    // 2) Maximized window: maximize -> capture -> unmaximize/move -> restore -> verify IsZoomed.
    unsafe {
        let _ = ShowWindow(hwnd, SW_MAXIMIZE);
    }
    pump_test_messages();
    assert!(wait_until(Duration::from_secs(5), || unsafe {
        IsZoomed(hwnd)
    }
    .as_bool()));

    let max_state = capture_window_state(hwnd).expect("capture maximized state");
    assert!(max_state.was_zoomed);

    assert!(show_window_async(
        hwnd,
        windows::Win32::UI::WindowsAndMessaging::SW_RESTORE
    ));
    pump_test_messages();
    assert!(wait_until(Duration::from_secs(5), || !unsafe {
        IsZoomed(hwnd)
    }
    .as_bool()));

    assert!(
        restore_window_state_async(hwnd, &max_state),
        "restore_window_state_async must restore maximized state"
    );
    pump_test_messages();
    assert!(
        wait_until(Duration::from_secs(5), || unsafe { IsZoomed(hwnd) }
            .as_bool()),
        "window must return to maximized state"
    );

    destroy_test_window(hwnd);
}

#[test]
fn async_restore_and_place_fail_cleanly_on_invalid_hwnd() {
    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let hwnd = create_test_window(150, 150, 400, 300);
    let captured = capture_window_state(hwnd).expect("capture state");
    destroy_test_window(hwnd);
    pump_test_messages();

    assert!(
        !restore_window_state_async(hwnd, &captured),
        "restoring a destroyed window must return false"
    );
    assert!(
        place_window_once(
            HWND(std::ptr::null_mut()),
            Rect {
                x: 0,
                y: 0,
                w: 200,
                h: 200,
            },
            None,
            true,
        )
        .is_err(),
        "place_window_once on null HWND must fail"
    );
}

#[test]
fn maximize_active_and_restore_active_skip_dock_protected_windows() {
    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let _fg_guard = ForegroundRestoreGuard::capture();
    let hwnd = create_activatable_test_window(200, 200, 420, 320);
    let original = test_window_rect(hwnd);
    let cfg = restore_test_cfg();
    let area = work_area();
    let zone_rect = compute_zones(cfg.active(), area)[0].1;
    let mut cache = UnsnapCache::default();
    cache.insert_first_seen(hwnd.0 as isize, original);
    move_window_with_retries(hwnd, zone_rect, 2);
    pump_test_messages();
    focus_window_attached(hwnd);
    pump_test_messages();
    assert!(wait_until(Duration::from_secs(5), || unsafe {
        GetForegroundWindow()
    } == hwnd));

    let mut excluded = std::collections::HashSet::new();
    excluded.insert(hwnd.0 as isize);

    // Protected foreground window must NOT be maximized by maximize_active.
    maximize_active(&excluded);
    pump_test_messages();
    assert!(
        !unsafe { IsZoomed(hwnd) }.as_bool(),
        "maximize_active must skip dock-protected foreground window"
    );

    // Protected foreground window must NOT be restored or have its cache consumed.
    let outcome = restore_active(&cfg, area, &excluded, &mut cache);
    assert_eq!(outcome, RestoreOutcome::Restored);
    assert!(
        cache.contains(hwnd.0 as isize),
        "restore_active must not consume unsnap cache for a dock-protected window"
    );

    destroy_test_window(hwnd);
}

/// Real top-level Win32 window owned by a dedicated background OS thread whose
/// message pump can be paused/resumed to test genuinely cross-thread delayed
/// and unresponsive windows.
struct CrossThreadTestWindow {
    hwnd: isize,
    paused: std::sync::Arc<std::sync::atomic::AtomicBool>,
    service_sent_only: std::sync::Arc<std::sync::atomic::AtomicBool>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CrossThreadTestWindow {
    fn spawn(x: i32, y: i32, w: i32, h: i32, start_paused: bool) -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{mpsc, Arc};
        use windows::Win32::UI::WindowsAndMessaging::{
            PeekMessageW, MSG, PM_NOREMOVE, PM_QS_SENDMESSAGE,
        };

        let paused = Arc::new(AtomicBool::new(start_paused));
        let service_sent_only = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let paused_bg = paused.clone();
        let sent_bg = service_sent_only.clone();
        let stop_bg = stop.clone();
        let (tx, rx) = mpsc::channel::<isize>();

        let thread = std::thread::spawn(move || {
            let hwnd = create_test_window(x, y, w, h);
            pump_test_messages();
            let _ = tx.send(hwnd.0 as isize);

            while !stop_bg.load(Ordering::Acquire) {
                if paused_bg.load(Ordering::Acquire) {
                    if sent_bg.load(Ordering::Acquire) {
                        // Service inter-thread sent messages (e.g. WM_NULL) without
                        // dequeuing posted async placements.
                        let mut msg = MSG::default();
                        unsafe {
                            let _ =
                                PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                } else {
                    pump_test_messages();
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            destroy_test_window(hwnd);
            pump_test_messages();
        });

        let hwnd = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("background thread must create test window");
        Self {
            hwnd,
            paused,
            service_sent_only,
            stop,
            thread: Some(thread),
        }
    }

    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }

    fn set_paused(&self, paused: bool) {
        self.paused
            .store(paused, std::sync::atomic::Ordering::Release);
    }

    fn set_service_sent_only(&self, enabled: bool) {
        self.service_sent_only
            .store(enabled, std::sync::atomic::Ordering::Release);
    }
}

impl Drop for CrossThreadTestWindow {
    fn drop(&mut self) {
        self.paused
            .store(false, std::sync::atomic::Ordering::Release);
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn async_mover_handles_delayed_cross_thread_window() {
    use crate::core::dock::{ObservedWindowState, PendingMove, PendingMoveOutcome};
    use std::time::Instant;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, IsIconic, IsZoomed, GWL_EXSTYLE, WS_EX_TOPMOST,
    };

    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let win = CrossThreadTestWindow::spawn(120, 120, 440, 320, true);
    let hwnd = win.hwnd();

    let orig = capture_window_state(hwnd).expect("capture cross-thread window state");
    let origin_visible = read_visible_frame(hwnd).expect("read initial cross-thread frame");

    let desired = Rect {
        x: 280,
        y: 200,
        w: 500,
        h: 360,
    };
    let outer = compute_outer_for_visible(hwnd, desired);

    // Issue async move while the owning thread's message pump is paused:
    // must return promptly without blocking on the stalled thread.
    let started = Instant::now();
    place_window_once(hwnd, outer, Some(true), true)
        .expect("async cross-thread place must succeed");
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "place_window_once must not block on a stalled cross-thread window (took {:?})",
        started.elapsed()
    );

    let observe = || -> Option<ObservedWindowState> {
        let visible = read_visible_frame(hwnd).ok()?;
        let is_zoomed = unsafe { IsZoomed(hwnd).as_bool() };
        let is_iconic = unsafe { IsIconic(hwnd).as_bool() };
        let is_topmost =
            (unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST.0) != 0;
        Some(ObservedWindowState::new(
            visible, is_zoomed, is_iconic, is_topmost,
        ))
    };

    // While the owning thread is still stalled, the window remains at origin_visible
    // and non-topmost; PendingMove must Wait rather than prematurely verifying,
    // retrying, or misclassifying as clamped.
    let mut pending = PendingMove::new(
        1,
        hwnd.0 as isize,
        origin_visible,
        desired,
        outer,
        started,
        3,
    )
    .with_expected_state(Some(false), Some(false), Some(true));
    let still_origin = observe().expect("read stalled state");
    assert_eq!(
        pending.evaluate_verify(
            1,
            started + Duration::from_millis(120),
            still_origin,
            Duration::from_millis(20),
        ),
        PendingMoveOutcome::Wait,
        "unapplied cross-thread move must stay in Wait while owning thread is delayed"
    );
    assert!(pending.is_pending_apply());

    // Resume the owning thread's message pump and verify the queued async placement
    // and topmost flag both land before `PendingMove::evaluate_verify` reports Verified.
    win.set_paused(false);
    let mut verified = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(obs) = observe() {
            if matches!(
                pending.evaluate_verify(1, Instant::now(), obs, Duration::from_millis(20)),
                PendingMoveOutcome::Verified
            ) {
                assert!(obs.is_topmost);
                assert!(!obs.is_zoomed);
                assert!(!obs.is_iconic);
                verified = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        verified,
        "delayed cross-thread window must settle at desired rect with topmost after pump resumes"
    );

    // Async restore across threads must clear topmost cleanly.
    assert!(restore_window_state_async(hwnd, &orig));
    assert!(
        wait_until(Duration::from_secs(5), || {
            let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
            (ex as u32 & WS_EX_TOPMOST.0) == 0
        }),
        "restore_window_state_async must clear topmost on cross-thread window"
    );
}

#[test]
fn async_mover_does_not_block_on_unresponsive_cross_thread_window() {
    use crate::core::dock::{ObservedWindowState, PendingMove, PendingMoveOutcome};
    use std::time::Instant;

    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let win = CrossThreadTestWindow::spawn(140, 140, 420, 300, true);
    let hwnd = win.hwnd();

    let orig = capture_window_state(hwnd).expect("capture unresponsive window state");
    let origin_visible = read_visible_frame(hwnd).expect("read unresponsive initial frame");
    let desired = Rect {
        x: 320,
        y: 220,
        w: 480,
        h: 340,
    };
    let outer = compute_outer_for_visible(hwnd, desired);

    // Both async placement and async restore must return promptly even though
    // the owning thread never pumps messages.
    let t0 = Instant::now();
    place_window_once(hwnd, outer, Some(true), true)
        .expect("place_window_once should queue without blocking");
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "place_window_once blocked on unresponsive cross-thread window ({:?})",
        t0.elapsed()
    );

    let mut pending = PendingMove::new(2, hwnd.0 as isize, origin_visible, desired, outer, t0, 3)
        .with_expected_state(Some(false), Some(false), Some(true));
    let stalled_rect = read_visible_frame(hwnd).expect("read stalled frame");
    let stalled_obs = ObservedWindowState::new(stalled_rect, false, false, false);
    assert_eq!(
        pending.evaluate_verify(
            2,
            t0 + Duration::from_millis(120),
            stalled_obs,
            Duration::from_millis(20),
        ),
        PendingMoveOutcome::Wait
    );
    assert!(matches!(
        pending.evaluate_verify(2, pending.deadline, stalled_obs, Duration::from_millis(20),),
        PendingMoveOutcome::TimedOut { .. }
    ));

    let t1 = Instant::now();
    assert!(restore_window_state_async(hwnd, &orig));
    assert!(
        t1.elapsed() < Duration::from_millis(500),
        "restore_window_state_async blocked on unresponsive cross-thread window ({:?})",
        t1.elapsed()
    );
}

#[test]
fn async_restore_clears_queued_topmost_on_delayed_cross_thread_window() {
    use crate::core::dock::rect_within_tolerance;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, IsZoomed, GWL_EXSTYLE, WS_EX_TOPMOST,
    };

    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let win = CrossThreadTestWindow::spawn(140, 140, 420, 300, true);
    let hwnd = win.hwnd();

    let orig = capture_window_state(hwnd).expect("capture cross-thread window state");
    let orig_visible = read_visible_frame(hwnd).expect("read original visible frame");
    assert!(!orig.was_topmost);
    assert!(!orig.was_zoomed);

    let desired = Rect {
        x: 260,
        y: 180,
        w: 460,
        h: 320,
    };
    let outer = compute_outer_for_visible(hwnd, desired);

    // Phase 1: Prove topmost placement actually takes effect on the cross-thread
    // window, then pause and roll back via `restore_window_state_async` verifying
    // full observed state (frame, show state, and z-order) without relying on WM_NULL.
    place_window_once(hwnd, outer, Some(true), true)
        .expect("async cross-thread topmost placement must queue");
    win.set_paused(false);
    assert!(
        wait_until(Duration::from_secs(5), || {
            let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
            let frame = read_visible_frame(hwnd).unwrap_or_default();
            (ex as u32 & WS_EX_TOPMOST.0) != 0 && rect_within_tolerance(frame, desired, 2)
        }),
        "cross-thread topmost placement must apply both geometry and WS_EX_TOPMOST"
    );

    // Phase 2: Pause, queue a second topmost placement AND immediate async rollback
    // while paused (testing both queued-behind-paused and active-topmost rollback).
    win.set_paused(true);
    let desired2 = Rect {
        x: 300,
        y: 220,
        w: 480,
        h: 340,
    };
    let outer2 = compute_outer_for_visible(hwnd, desired2);
    place_window_once(hwnd, outer2, Some(true), true)
        .expect("second async topmost placement must queue");
    assert!(
        restore_window_state_async(hwnd, &orig),
        "async rollback must queue placement + HWND_NOTOPMOST unconditionally"
    );

    // Resume and verify full observed post-rollback state (frame, non-zoomed,
    // and non-topmost) — never trusting WM_NULL as a queue-drain barrier.
    win.set_paused(false);
    assert!(
        wait_until(Duration::from_secs(5), || {
            let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
            let zoomed = unsafe { IsZoomed(hwnd).as_bool() };
            let frame = read_visible_frame(hwnd).unwrap_or_default();
            (ex as u32 & WS_EX_TOPMOST.0) == 0
                && !zoomed
                && rect_within_tolerance(frame, orig_visible, 2)
        }),
        "rollback must restore original geometry, non-zoomed state, and clear WS_EX_TOPMOST"
    );
}

#[test]
fn quarantined_cross_thread_move_ignores_wm_null_liveness_and_reconciles_on_observed_state() {
    use crate::core::dock::{
        rect_within_tolerance, MoveCompletion, PendingMove, PendingMoveOutcome, PendingMoveQueue,
    };
    use std::time::Instant;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, IsWindow, SendMessageTimeoutW, GWL_EXSTYLE, SMTO_ABORTIFHUNG,
        SMTO_NORMAL, WM_NULL, WS_EX_TOPMOST,
    };

    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let win = CrossThreadTestWindow::spawn(160, 160, 420, 300, true);
    let hwnd = win.hwnd();
    let hwnd_raw = hwnd.0 as isize;
    let origin = read_visible_frame(hwnd).expect("read initial frame");

    let desired1 = Rect {
        x: 280,
        y: 200,
        w: 460,
        h: 320,
    };
    let desired2 = Rect {
        x: 320,
        y: 240,
        w: 480,
        h: 340,
    };
    let outer1 = compute_outer_for_visible(hwnd, desired1);
    let outer2 = compute_outer_for_visible(hwnd, desired2);

    let mut queue = PendingMoveQueue::new();
    let t0 = Instant::now();
    assert!(queue
        .enqueue(PendingMove::new(
            10, hwnd_raw, origin, desired1, outer1, t0, 2
        ))
        .is_some());
    place_window_once(hwnd, outer1, Some(true), true).expect("async move 1 must queue");

    // While paused, move 1 times out and enters degraded quarantine; a newer
    // move (tx_id 11) coalesces in `queued` without dispatching.
    let stalled = read_visible_frame(hwnd).expect("read stalled frame");
    let stalled_obs = crate::core::dock::ObservedWindowState::new(stalled, false, false, false);
    let deadline = queue.active(hwnd_raw).unwrap().deadline;
    assert!(matches!(
        queue.active_mut(hwnd_raw).unwrap().evaluate_verify(
            10,
            deadline,
            stalled_obs,
            Duration::from_millis(20)
        ),
        PendingMoveOutcome::TimedOut { .. }
    ));
    assert!(queue
        .enqueue(PendingMove::new(
            11, hwnd_raw, stalled, desired2, outer2, deadline, 2
        ))
        .is_none());
    assert!(queue
        .finish_active(hwnd_raw, 10, MoveCompletion::TimedOut, stalled, deadline)
        .is_none());
    assert!(queue.is_quarantined(hwnd_raw));
    assert!(queue.quarantine(hwnd_raw).unwrap().degraded);

    // Allow the target thread to service sent messages (WM_NULL) independently
    // of posted/queued placements: WM_NULL returns nonzero (liveness!) even
    // though the queued async move has NOT settled, proving liveness cannot
    // release quarantine.
    win.set_service_sent_only(true);
    let wm_null_alive = wait_until(Duration::from_secs(2), || unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_NORMAL,
            50,
            None,
        )
        .0 != 0
    });
    assert!(
        wm_null_alive,
        "sent WM_NULL must succeed while target thread services sent messages only"
    );
    let observed_now = read_visible_frame(hwnd).unwrap_or(stalled);
    let observed_topmost =
        (unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST.0) != 0;
    let observed_settled = rect_within_tolerance(observed_now, desired1, 2) && observed_topmost;
    assert!(!observed_settled);
    assert!(queue
        .reconcile_quarantined(hwnd_raw, 10, observed_settled, observed_now, Instant::now())
        .is_none());
    assert!(queue.is_quarantined(hwnd_raw));

    // Resume target thread and wait until full observed state (geometry + topmost)
    // settles; only then may quarantine clear and promote tx_id 11.
    win.set_paused(false);
    assert!(
        wait_until(Duration::from_secs(5), || {
            let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
            let frame = read_visible_frame(hwnd).unwrap_or_default();
            (ex as u32 & WS_EX_TOPMOST.0) != 0 && rect_within_tolerance(frame, desired1, 2)
        }),
        "resumed cross-thread window must settle to desired1 + topmost"
    );
    let settled_frame = read_visible_frame(hwnd).expect("read settled frame");
    let promoted = queue
        .reconcile_quarantined(hwnd_raw, 10, true, settled_frame, Instant::now())
        .expect("matching tx_id with verified observed state must promote tx_id 11");
    assert_eq!(promoted.tx_id, 11);
    assert!(!queue.is_quarantined(hwnd_raw));

    // Destroy the cross-thread window and verify stale tx_id cannot clear active
    // tx_id 11, while matching tx_id 11 with identity-loss clears it cleanly.
    drop(win);
    let still_alive = unsafe { IsWindow(Some(hwnd)).as_bool() };
    assert!(!still_alive);
    assert!(!queue.clear_if_identity_gone(hwnd_raw, 10, still_alive));
    assert!(queue.is_in_flight(hwnd_raw));
    assert!(queue.clear_if_identity_gone(hwnd_raw, 11, still_alive));
    assert!(!queue.is_in_flight(hwnd_raw));
}

#[test]
fn async_verify_waits_for_pending_topmost_on_same_geometry_cross_thread_window() {
    use crate::core::dock::{ObservedWindowState, PendingMove, PendingMoveOutcome};
    use std::time::Instant;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, IsIconic, IsZoomed, GWL_EXSTYLE, WS_EX_TOPMOST,
    };

    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let win = CrossThreadTestWindow::spawn(160, 160, 440, 320, true);
    let hwnd = win.hwnd();

    let current_visible = read_visible_frame(hwnd).expect("read current visible frame");
    let outer = compute_outer_for_visible(hwnd, current_visible);

    // Queue an async topmost-only / same-geometry placement while the target
    // thread is paused: the window is ALREADY at `current_visible`, but
    // `WS_EX_TOPMOST` has NOT executed yet.
    let started = Instant::now();
    place_window_once(hwnd, outer, Some(true), true)
        .expect("async same-geometry topmost place must queue");

    let observe = || -> Option<ObservedWindowState> {
        let visible = read_visible_frame(hwnd).ok()?;
        let is_zoomed = unsafe { IsZoomed(hwnd).as_bool() };
        let is_iconic = unsafe { IsIconic(hwnd).as_bool() };
        let is_topmost =
            (unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST.0) != 0;
        Some(ObservedWindowState::new(
            visible, is_zoomed, is_iconic, is_topmost,
        ))
    };

    let mut pending = PendingMove::new(
        21,
        hwnd.0 as isize,
        current_visible,
        current_visible,
        outer,
        started,
        3,
    )
    .with_expected_state(Some(false), Some(false), Some(true));

    // Across multiple verify ticks while paused at exact desired geometry,
    // `evaluate_verify` MUST keep returning `Wait` (never premature `Verified`).
    for step in 1..=4 {
        let obs = observe().expect("observe stalled window");
        assert!(!obs.is_topmost);
        assert_eq!(
            pending.evaluate_verify(
                21,
                started + Duration::from_millis(step * 40),
                obs,
                Duration::from_millis(20),
            ),
            PendingMoveOutcome::Wait,
            "same-geometry move must not verify before pending topmost mutation executes"
        );
    }

    // Resume target thread: once topmost actually applies, two stable reads verify.
    win.set_paused(false);
    let mut verified = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(obs) = observe() {
            if matches!(
                pending.evaluate_verify(21, Instant::now(), obs, Duration::from_millis(20)),
                PendingMoveOutcome::Verified
            ) {
                assert!(obs.is_topmost);
                verified = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        verified,
        "same-geometry topmost mutation must verify only after topmost actually applies"
    );
}

#[test]
fn verify_window_identity_detailed_distinguishes_match_and_confirmed_gone() {
    // Null HWND -> ConfirmedGoneOrReplaced
    let null_id = WindowIdentity {
        hwnd: 0,
        pid: 1,
        process_creation_time: 1,
        exe_path_normalized: "c:\\test.exe".into(),
        class_name: "TestClass".into(),
    };
    assert_eq!(
        verify_window_identity_detailed(&null_id),
        IdentityVerification::ConfirmedGoneOrReplaced
    );

    // Invalid/non-existent HWND -> ConfirmedGoneOrReplaced
    let bogus_id = WindowIdentity {
        hwnd: 0x00FF_FFFF,
        pid: 1,
        process_creation_time: 1,
        exe_path_normalized: "c:\\test.exe".into(),
        class_name: "TestClass".into(),
    };
    assert_eq!(
        verify_window_identity_detailed(&bogus_id),
        IdentityVerification::ConfirmedGoneOrReplaced
    );

    // Live window -> Match; mutated fields -> ConfirmedGoneOrReplaced
    let _guard = REAL_WINDOW_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let win = CrossThreadTestWindow::spawn(160, 160, 440, 320, false);
    let captured = capture_window_identity(win.hwnd()).expect("capture live test window");
    assert_eq!(
        verify_window_identity_detailed(&captured),
        IdentityVerification::Match
    );

    let mut wrong_class = captured.clone();
    wrong_class.class_name = "DifferentClass".into();
    assert_eq!(
        verify_window_identity_detailed(&wrong_class),
        IdentityVerification::ConfirmedGoneOrReplaced
    );

    let mut wrong_pid = captured.clone();
    wrong_pid.pid = captured.pid.wrapping_add(1).max(1);
    assert_eq!(
        verify_window_identity_detailed(&wrong_pid),
        IdentityVerification::ConfirmedGoneOrReplaced
    );

    drop(win);
    // After window destruction -> ConfirmedGoneOrReplaced
    assert_eq!(
        verify_window_identity_detailed(&captured),
        IdentityVerification::ConfirmedGoneOrReplaced
    );
}
