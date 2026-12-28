use super::geometry::Rect;
use crate::core::config::{Profile, Zone};

/// Choose the executable to launch: the stored full path when present,
/// otherwise the exe name (resolved via PATH). AHK parity (§2c).
///
/// Only called for zones WITHOUT a launcher script. When `launcher_path` is set,
/// the script is always executed and this function is never consulted — the EXE
/// is used solely for strict window matching. See `engine::execute_launcher_zone`.
pub fn launch_target(zone: &Zone) -> &str {
    if zone.path.trim().is_empty() {
        &zone.exe
    } else {
        &zone.path
    }
}

/// What a zone actually launches. The launcher script ALWAYS wins: there is no
/// code path that substitutes `Zone.exe`/`Zone.path` when `launcher_path` is
/// set. Kept pure so the core guarantee is pinned down by a test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchSpec<'a> {
    /// Execute this `.bat`/`.cmd` via `cmd.exe /c` in a Job Object.
    Script(&'a str),
    /// Legacy behavior: launch the configured EXE (path or exe name).
    Exe(&'a str),
}

/// Choose the launch target with the launcher-first precedence.
pub fn launch_spec(zone: &Zone) -> LaunchSpec<'_> {
    let launcher = zone.launcher_path.trim();
    if !launcher.is_empty() {
        LaunchSpec::Script(launcher)
    } else {
        LaunchSpec::Exe(launch_target(zone))
    }
}

/* ===================== BAT/CMD launcher (pure helpers) ===================== */

/// CMD metacharacters that must never appear in a launcher path. We reject them
/// instead of trying to escape them: quoting a path containing these would let
/// the script name alter the command line's meaning.
pub const CMD_METACHARACTERS: [char; 7] = ['%', '!', '&', '|', '^', '<', '>'];

/// Why a launcher script path was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptPathError {
    Empty,
    BadExtension,
    Metacharacter(char),
    /// A double quote (breaks `cmd.exe /c "<script>"` quoting) or a control
    /// character (can inject/terminate the command line).
    UnsafeCharacter(char),
}

impl ScriptPathError {
    /// Human-readable reason, safe to show in an outcome message.
    pub fn message(self) -> String {
        match self {
            Self::Empty => "path is empty".to_string(),
            Self::BadExtension => "path must end in .bat or .cmd".to_string(),
            Self::Metacharacter(c) => format!("path contains CMD metacharacter '{c}'"),
            // Never embed a raw control character in a UI message.
            Self::UnsafeCharacter('"') => "path contains a double quote".to_string(),
            Self::UnsafeCharacter(c) => {
                format!("path contains control character U+{:04X}", c as u32)
            }
        }
    }
}

/// Whether a character is unsafe in a quoted `cmd.exe /c "<script>"` argument.
/// The original CMD metacharacter list is kept intact; `"` would close the
/// quote early and control characters can terminate or inject a command line.
fn is_unsafe_path_char(c: char) -> bool {
    CMD_METACHARACTERS.contains(&c) || c == '"' || c.is_control()
}

/// Validate a launcher script path without touching the filesystem:
/// non-empty, `.bat`/`.cmd` extension, and no CMD metacharacters, quotes or
/// control characters.
pub fn validate_script_path(path: &str) -> Result<(), ScriptPathError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(ScriptPathError::Empty);
    }
    let lower = trimmed.to_ascii_lowercase();
    if !lower.ends_with(".bat") && !lower.ends_with(".cmd") {
        return Err(ScriptPathError::BadExtension);
    }
    if let Some(c) = trimmed.chars().find(|&c| is_unsafe_path_char(c)) {
        if CMD_METACHARACTERS.contains(&c) {
            return Err(ScriptPathError::Metacharacter(c));
        }
        return Err(ScriptPathError::UnsafeCharacter(c));
    }
    Ok(())
}

/// Whether a resolved `ComSpec` value names the command interpreter. Only the
/// basename is compared (case-insensitively); existence is checked by the Win32
/// layer. An arbitrary env var value is never trusted blindly.
pub fn is_cmd_executable(path: &str) -> bool {
    let name = path.rsplit(['\\', '/']).next().unwrap_or("");
    name.eq_ignore_ascii_case("cmd.exe")
}

/// Whether a window class is the console window class. Console windows are
/// never eligible for arrangement — the visible cmd.exe console is a new
/// top-level window and must be excluded from job attribution.
pub fn is_console_class(class: &str) -> bool {
    class.eq_ignore_ascii_case("ConsoleWindowClass")
}

/// Whether a process image path is `conhost.exe` (the console host). Its window
/// is excluded alongside the console class and the spawned cmd.exe PID.
pub fn is_conhost_path(path: &str) -> bool {
    let name = path.rsplit(['\\', '/']).next().unwrap_or("");
    name.eq_ignore_ascii_case("conhost.exe")
}

/// A top-level window candidate for launcher attribution. `hwnd` is the raw
/// Win32 handle value kept as an opaque integer so this type stays testable
/// without Win32. `pid`, `class`, `process_path` and `title` are the facts used
/// to decide whether the window belongs to the script's process tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateWindow {
    pub hwnd: isize,
    pub pid: u32,
    pub class: String,
    pub process_path: String,
    pub title: String,
    /// Outer window rectangle in screen pixels (F3), populated via
    /// `GetWindowRect` at enumeration time. Additive: existing consumers
    /// that ignore it are unaffected.
    pub rect: Rect,
}

/// HWNDs (in enumeration/Z-order) whose window belongs to `zone` (F3):
/// the window centre lies inside the zone, OR more than half of the
/// window's area intersects the zone. The intersection ratio is only
/// computed when the window area is positive (zero-area guard, §12);
/// the centre test still applies to zero-area windows. Enumeration
/// order is preserved so cycling follows Z-order.
pub fn zone_stack_order(windows: &[(isize, Rect)], zone: Rect) -> Vec<isize> {
    windows
        .iter()
        .filter(|(_, r)| {
            let cx = r.x + r.w / 2;
            let cy = r.y + r.h / 2;
            if cx >= zone.x && cx < zone.x + zone.w && cy >= zone.y && cy < zone.y + zone.h {
                return true;
            }
            let area = r.w as i64 * r.h as i64;
            if area <= 0 {
                return false;
            }
            let ix = (r.x + r.w).min(zone.x + zone.w) - r.x.max(zone.x);
            let iy = (r.y + r.h).min(zone.y + zone.h) - r.y.max(zone.y);
            if ix <= 0 || iy <= 0 {
                return false;
            }
            let intersection = ix as i64 * iy as i64;
            // Strictly more than half: 2 * intersection > area.
            2 * intersection > area
        })
        .map(|(hwnd, _)| *hwnd)
        .collect()
}

/// Filter enumerated windows down to the authoritative job process tree.
///
/// `job_pids` is the set returned by `QueryInformationJobObject(
/// JobObjectBasicProcessIdList)` — the complete process tree, not a name/title/
/// parent-PID guess. The spawned `cmd_pid`, `conhost.exe` and console-class
/// windows are excluded because they are the launcher's own UI, not the app.
///
/// This is pure so the attribution rule can be tested with an injected
/// PID→windows map without spawning a real process.
pub fn filter_job_windows(
    windows: &[CandidateWindow],
    job_pids: &[u32],
    cmd_pid: u32,
) -> Vec<CandidateWindow> {
    windows
        .iter()
        .filter(|w| {
            job_pids.contains(&w.pid)
                && w.pid != cmd_pid
                && !is_console_class(&w.class)
                && !is_conhost_path(&w.process_path)
        })
        .cloned()
        .collect()
}

/// Outcome of job-window attribution. Kept pure so the "one / many / none"
/// decision is testable without Win32.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttributionDecision {
    /// Exactly one app window — arrange it.
    Single(CandidateWindow),
    /// More than one app window — report details, never guess.
    Ambiguous(Vec<CandidateWindow>),
    /// No app window — fall back to an explicit EXE override or report failure.
    None,
}

/// Decide from the filtered window set. Deduplicates by HWND so a window seen
/// twice in one enumeration cannot create a false ambiguity.
pub fn decide_attribution(windows: Vec<CandidateWindow>) -> AttributionDecision {
    let mut unique: Vec<CandidateWindow> = Vec::new();
    for w in windows {
        if !unique.iter().any(|u| u.hwnd == w.hwnd) {
            unique.push(w);
        }
    }
    match unique.len() {
        0 => AttributionDecision::None,
        1 => AttributionDecision::Single(unique.into_iter().next().expect("len == 1")),
        _ => AttributionDecision::Ambiguous(unique),
    }
}

/// Human-readable details for an ambiguous attribution, included in the
/// outcome message so the user can see which windows were found.
pub fn describe_windows(windows: &[CandidateWindow]) -> String {
    windows
        .iter()
        .map(|w| {
            format!(
                "{} (pid {}, class {}, path {})",
                if w.title.is_empty() {
                    "<untitled>"
                } else {
                    &w.title
                },
                w.pid,
                w.class,
                if w.process_path.is_empty() {
                    "<unknown>"
                } else {
                    &w.process_path
                }
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Return groups of zone ids in `profile` with ambiguous duplicate assignments.
///
/// Zones are first grouped by case-insensitive exe name (the window matcher's
/// primary identity). Within an exe group, two zones with distinct non-empty
/// full paths are *not* duplicates — exact path matching resolves them to
/// different windows. A group is ambiguous only when at least one zone has no
/// path (it can fall back to the first exe-name match and collide with any
/// other zone in the group) or when multiple zones share the same path.
///
/// Used to warn about ambiguous assignments; changes no runtime behavior.
pub fn duplicate_app_assignments(profile: &Profile) -> Vec<(String, Vec<i32>)> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut by_exe: BTreeMap<String, Vec<&Zone>> = BTreeMap::new();
    for z in &profile.zones {
        if z.exe.trim().is_empty() {
            continue;
        }
        by_exe
            .entry(z.exe.trim().to_lowercase())
            .or_default()
            .push(z);
    }
    let mut out = Vec::new();
    for (exe, zones) in by_exe {
        if zones.len() < 2 {
            continue;
        }
        let mut paths = BTreeSet::new();
        let mut has_exe_only = false;
        for z in &zones {
            if z.path.trim().is_empty() {
                has_exe_only = true;
            } else {
                paths.insert(z.path.trim().replace('/', "\\").to_lowercase());
            }
        }
        // Distinct full paths with no exe-only zone resolve to different
        // windows — not a duplicate. Otherwise the whole exe group is ambiguous.
        if !has_exe_only && paths.len() > 1 {
            continue;
        }
        out.push((exe, zones.iter().map(|z| z.id).collect()));
    }
    out
}
