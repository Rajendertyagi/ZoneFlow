//! Runtime application discovery (§5.4).
//!
//! The library is never persisted: it is enumerated from Start Menu shortcuts,
//! registry Uninstall keys and `tasklist`. This is a pure Rust module (no UI
//! dependency) so the command worker can call it directly for `/api/apps`.
//!
//! Identity rule (path-based resolution plan, Decisions 1–2): an app's `exe`
//! is always derived from a *verified full path*, never from a display label.
//! Running processes supply that path via `QueryFullProcessImageNameW`;
//! installed shortcuts via `IShellLinkW::GetPath`; registry entries only when
//! `DisplayIcon` / `InstallLocation` point at an existing `.exe`.

use std::collections::{HashMap, HashSet};

/// A discovered application: stable identity, display label, verified exe name
/// and full path when known. `path` is empty only when the OS refused to
/// disclose the image path (running processes) — never because we guessed from
/// the label. `id` is the canonical dedup identity (see `identity_key`) and is
/// what both frontend lists key on, so it must be unique within a list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppEntry {
    pub id: String,
    pub label: String,
    pub exe: String,
    pub path: String,
}

/// A raw discovery result before dedup. `priority` is the quality of the
/// *label source*: registry `DisplayName` = 3, Start Menu `.lnk` target-exe
/// label = 2, running process image name = 1. Higher wins when several
/// candidates collapse onto the same identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AppCandidate {
    label: String,
    exe: String,
    path: String,
    priority: u8,
}

const JUNK_PHRASES: &[&str] = &[
    "uninstall",
    "help",
    "documentation",
    "readme",
    "update for",
    "microsoft visual c++",
    "redistributable",
];

const JUNK_WORDS: &[&str] = &[
    "uninstall",
    "help",
    "documentation",
    "readme",
    "setup",
    "installer",
    "license",
    "support",
];

#[cfg(test)]
use crate::core::contracts::app_text::dedup_path_key;
pub use crate::core::contracts::app_text::{clean_label, identity_key};

pub(super) fn is_junk(label: &str) -> bool {
    let low = label.to_lowercase();
    if JUNK_PHRASES.iter().any(|p| low.contains(*p)) {
        return true;
    }
    let tokens: Vec<&str> = low
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '+' && c != '.')
        .filter(|t| !t.is_empty())
        .collect();
    JUNK_WORDS.iter().any(|w| tokens.contains(w))
}

/// Parse one line of `tasklist /FO CSV /NH` into unquoted fields.
///
/// `tasklist` emits `"Image Name","PID","Session Name","Session#","Mem Usage"`.
/// A naive `split(',')` breaks on names or memory values containing commas, so
/// this small parser honours quotes and doubled quotes. The PID is field 1.
fn parse_csv_fields(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                if in_quotes && chars.peek() == Some(&'"') {
                    // Doubled quote inside a quoted field.
                    field.push('"');
                    chars.next();
                } else {
                    in_quotes = !in_quotes;
                }
            }
            ',' if !in_quotes => {
                fields.push(field.trim().to_string());
                field.clear();
            }
            _ => field.push(c),
        }
    }
    fields.push(field.trim().to_string());
    fields
}

/// File name (with extension) from a Windows or POSIX path. This is the only
/// source of `AppEntry.exe` — never a display label.
pub(super) fn exe_from_path(path: &str) -> String {
    path.rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Expand `%VAR%` references in a `REG_EXPAND_SZ` value. Bounded iterations
/// avoid looping forever if a variable expands to a string containing itself.
fn expand_env_vars(input: &str) -> String {
    let mut out = input.to_string();
    for _ in 0..4 {
        let mut changed = false;
        let mut next = String::with_capacity(out.len());
        let mut i = 0;
        while i < out.len() {
            if out.as_bytes()[i] == b'%' {
                if let Some(end) = out[i + 1..].find('%') {
                    let name = &out[i + 1..i + 1 + end];
                    if !name.is_empty() {
                        if let Ok(value) = std::env::var(name) {
                            next.push_str(&value);
                            i += end + 2;
                            changed = true;
                            continue;
                        }
                    }
                }
            }
            let ch = out[i..].chars().next().unwrap();
            next.push(ch);
            i += ch.len_utf8();
        }
        out = next;
        if !changed {
            break;
        }
    }
    out
}

/// Strip a trailing icon index (`,0`) and surrounding quotes from a
/// `DisplayIcon` value. A comma followed by non-digits is part of the path and
/// is left alone.
pub(super) fn normalize_icon_path(raw: &str) -> String {
    let mut s = raw.trim().trim_matches('"').trim().to_string();
    if let Some((base, index)) = s.rsplit_once(',') {
        if !index.trim().is_empty() && index.trim().chars().all(|c| c.is_ascii_digit()) {
            s = base.trim().trim_matches('"').trim().to_string();
        }
    }
    s
}

/// Accept a registry / shortcut candidate only when it names an existing
/// `.exe`. Returns `(exe file name, full path)`. The existence check is
/// injected so the rule is unit-testable without touching the real filesystem.
pub(super) fn verified_exe<F: Fn(&str) -> bool>(
    candidate: &str,
    exists: F,
) -> Option<(String, String)> {
    let path = expand_env_vars(&normalize_icon_path(candidate));
    if path.is_empty() || !path.to_ascii_lowercase().ends_with(".exe") {
        return None;
    }
    if !exists(&path) {
        return None;
    }
    let exe = exe_from_path(&path);
    if exe.is_empty() {
        return None;
    }
    Some((exe, path))
}

/// Returns true when `a` is a strictly better representative of an identity
/// than `b`. Label quality is ordered by: higher source priority, then shorter
/// cleaned label, then lexicographically smaller cleaned label. The final two
/// tiebreakers (raw exe, raw path) make the choice fully order-independent even
/// when two candidates are indistinguishable by label quality.
fn candidate_is_better(a: &AppCandidate, b: &AppCandidate) -> bool {
    if a.priority != b.priority {
        return a.priority > b.priority;
    }
    let a_clean = clean_label(&a.label);
    let b_clean = clean_label(&b.label);
    if a_clean.len() != b_clean.len() {
        return a_clean.len() < b_clean.len();
    }
    if a_clean != b_clean {
        return a_clean < b_clean;
    }
    if a.exe != b.exe {
        return a.exe < b.exe;
    }
    a.path < b.path
}

/// Keep the best candidate for `id` in `by_identity`, replacing the incumbent
/// only when the newcomer is strictly better (see `candidate_is_better`).
fn insert_best(
    by_identity: &mut HashMap<String, AppCandidate>,
    id: String,
    candidate: AppCandidate,
) {
    match by_identity.get_mut(&id) {
        Some(existing) => {
            if candidate_is_better(&candidate, existing) {
                *existing = candidate;
            }
        }
        None => {
            by_identity.insert(id, candidate);
        }
    }
}

/// Pure, order-independent dedup of raw discovery candidates.
///
/// Two passes keep path-bearing and pathless identities disjoint:
///   1. Path-bearing candidates are grouped ONLY by `path:` identity, so two
///      distinct verified paths with the same exe name stay separate. Their
///      lowercased exe names are recorded as "verified".
///   2. Pathless candidates are kept ONLY when their exe name has no verified
///      path, then grouped by `exe:` identity.
///
/// Within an identity the best label wins by `candidate_is_better`. Empty/junk
/// labels and empty exes are dropped. No Windows or registry access here.
fn dedup_apps(candidates: Vec<AppCandidate>) -> Vec<AppEntry> {
    let (with_path, without_path): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .partition(|c| !c.path.trim().is_empty());

    let mut by_identity: HashMap<String, AppCandidate> = HashMap::new();
    let mut verified_exes: HashSet<String> = HashSet::new();

    // Pass 1 — path-bearing candidates, grouped by path identity only.
    for c in with_path {
        let clean = clean_label(&c.label);
        // Never fabricate an exe from a label: an entry without an exe is
        // useless for resolution and must be dropped rather than guessed.
        if clean.is_empty() || is_junk(&clean) || c.exe.trim().is_empty() {
            continue;
        }
        // Record the exe only for candidates that survive filtering, so a
        // dropped (e.g. junk-labelled) path cannot suppress a valid pathless
        // entry for the same exe.
        verified_exes.insert(c.exe.trim().to_lowercase());
        let id = identity_key(&c.exe, &c.path);
        insert_best(&mut by_identity, id, c);
    }

    // Pass 2 — pathless candidates, kept only when the exe has no verified path.
    for c in without_path {
        let clean = clean_label(&c.label);
        if clean.is_empty() || is_junk(&clean) || c.exe.trim().is_empty() {
            continue;
        }
        if verified_exes.contains(&c.exe.trim().to_lowercase()) {
            continue;
        }
        let id = identity_key(&c.exe, &c.path);
        insert_best(&mut by_identity, id, c);
    }

    let mut apps: Vec<AppEntry> = by_identity
        .into_iter()
        .map(|(id, c)| AppEntry {
            id,
            label: clean_label(&c.label),
            exe: c.exe,
            path: c.path,
        })
        .collect();
    // HashMap iteration order is arbitrary; sort so this pure function returns
    // a deterministic result regardless of candidate insertion order.
    apps.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));
    apps
}

/// Finalize the installed-app list: dedup, sort by `(label, id)`, then apply
/// the cap. The cap is applied AFTER dedup so a burst of duplicate candidates
/// cannot crowd out distinct applications.
fn finalize_installed_apps(candidates: Vec<AppCandidate>, cap: usize) -> Vec<AppEntry> {
    let mut apps = dedup_apps(candidates);
    apps.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));
    apps.truncate(cap);
    apps
}

mod registry;
#[cfg(test)]
mod tests;

use registry::{hidden_command, scan_lnk_dir, scan_uninstall_key};

/// Enumerate installed applications (cached by the caller; this function is
/// intentionally uncached so tests and the worker control freshness).
pub fn enumerate_installed_apps() -> Vec<AppEntry> {
    #[cfg(windows)]
    {
        let mut candidates: Vec<AppCandidate> = Vec::new();
        let mut roots: Vec<std::path::PathBuf> = Vec::new();
        if let Ok(appdata) = std::env::var("APPDATA") {
            roots.push(
                std::path::PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs"),
            );
        }
        if let Ok(programdata) = std::env::var("ProgramData") {
            roots.push(
                std::path::PathBuf::from(programdata)
                    .join(r"Microsoft\Windows\Start Menu\Programs"),
            );
        }
        for root in &roots {
            scan_lnk_dir(root, 0, &mut candidates);
        }
        for key in [
            r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
            r"HKLM\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
            r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        ] {
            scan_uninstall_key(key, &mut candidates);
        }
        let cap = crate::core::config::loaded_settings().app_list_cap;
        finalize_installed_apps(candidates, cap)
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

#[cfg(windows)]
struct RunningProcess {
    /// OS process id, used to match against PIDs that own a real window (U-06).
    pid: u32,
    /// Image name from `tasklist` (used only when the path lookup fails).
    name: String,
    /// Authoritative full image path, empty when the OS refused the lookup.
    path: String,
}

/// Raw `tasklist` → PID → `QueryFullProcessImageNameW` pipeline. No label
/// filtering or dedup: every process identity is preserved for resolution.
#[cfg(windows)]
fn enumerate_running_processes() -> Vec<RunningProcess> {
    let mut out = Vec::new();
    let Ok(output) = hidden_command("tasklist")
        .args(["/FO", "CSV", "/NH"])
        .output()
    else {
        return out;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let fields = parse_csv_fields(line);
        if fields.len() < 2 {
            continue;
        }
        let name = fields[0].trim();
        if name.is_empty() {
            continue;
        }
        let Ok(pid) = fields[1].trim().parse::<u32>() else {
            continue;
        };
        // Reuse the engine's single Win32 implementation (Decision 1).
        let path = crate::platform::win32::process_path(pid).unwrap_or_default();
        out.push(RunningProcess {
            pid,
            name: name.to_string(),
            path,
        });
    }
    out
}

/// Collect the PIDs of processes that own at least one real top-level window
/// (visible, non-tool, larger than `min_window_px`). Reuses the engine's
/// `is_real_window_min_allow_iconic` implementation so a process whose only
/// window(s) are minimized still appears in Library → Running: the Running
/// list is intentionally broader than the strict window matcher (U-06) —
/// iconic windows count via their restored (placement) rect. System-only
/// processes such as `System`, `Registry` and `csrss` own no such window and
/// are therefore excluded.
///
/// Returns `None` when `EnumWindows` fails. The caller must then skip window
/// filtering entirely (fail-open) so a Win32 failure cannot empty the Running
/// list — that was the pre-WP5 behaviour.
#[cfg(windows)]
fn pids_with_real_windows() -> Option<HashSet<u32>> {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId};

    struct WindowPidCtx {
        pids: HashSet<u32>,
        min_px: i32,
    }

    // SAFETY: this callback is only ever handed to `EnumWindows` by
    // `pids_with_real_windows`, with `lparam` set to the address of a live
    // `WindowPidCtx`. `EnumWindows` is synchronous, so the pointer is valid for
    // every invocation and the context is not dropped until it returns.
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut WindowPidCtx);
        if crate::platform::win32::is_real_window_min_allow_iconic(hwnd, ctx.min_px) {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != 0 {
                ctx.pids.insert(pid);
            }
        }
        BOOL(1)
    }

    let mut ctx = WindowPidCtx {
        pids: HashSet::new(),
        min_px: crate::core::config::loaded_settings().min_window_px,
    };
    // SAFETY: `ctx` is a live stack local for the whole call; its address is
    // passed as `LPARAM` and cast back by `enum_proc` while `EnumWindows` runs.
    unsafe {
        if let Err(e) = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut _ as isize)) {
            // One warning for the whole enumeration (never per process). The
            // caller sees `None` and keeps every tasklist process unfiltered.
            tracing::warn!(
                error = %e,
                "EnumWindows failed while collecting window PIDs — showing all running processes unfiltered (fail-open)"
            );
            return None;
        }
    }
    Some(ctx.pids)
}

/// Pure filter for the Running UI list: keep only entries whose PID owns a real
/// window. `has_window` is injected so the rule is unit-testable without any
/// Win32 calls (U-06). `#[allow(dead_code)]` because on non-Windows builds only
/// the unit tests reference it.
#[allow(dead_code)]
fn retain_with_windows<T, F>(entries: Vec<(u32, T)>, has_window: F) -> Vec<T>
where
    F: Fn(u32) -> bool,
{
    entries
        .into_iter()
        .filter_map(|(pid, entry)| has_window(pid).then_some(entry))
        .collect()
}

/// Pure application of the optional window filter (U-06 fail-open). `None`
/// means window enumeration was unavailable, so filtering is skipped entirely
/// and every process is retained — matching pre-WP5 behaviour. Kept separate
/// from `retain_with_windows` so that helper and its tests stay unchanged.
fn apply_window_filter<T>(entries: Vec<(u32, T)>, window_pids: Option<&HashSet<u32>>) -> Vec<T> {
    match window_pids {
        Some(pids) => retain_with_windows(entries, |pid| pids.contains(&pid)),
        None => entries.into_iter().map(|(_, entry)| entry).collect(),
    }
}

/// Exclude the active `--web-panel-host` child process by PID only (never by
/// executable path, so the parent `screenlayout.exe` is not filtered by path).
pub(crate) fn exclude_web_panel_child_pid<T>(
    entries: Vec<(u32, T)>,
    child_pid: Option<u32>,
) -> Vec<(u32, T)> {
    match child_pid {
        Some(excluded) => entries
            .into_iter()
            .filter(|(pid, _)| *pid != excluded)
            .collect(),
        None => entries,
    }
}

/// Enumerate currently running processes via `tasklist /FO CSV /NH`, filtered
/// to those owning at least one real window when that information is available
/// (U-06). If window enumeration fails, the list is returned unfiltered.
/// Always excludes the active `--web-panel-host` child PID (never by exe path).
pub fn enumerate_running_apps() -> Vec<AppEntry> {
    #[cfg(windows)]
    {
        let window_pids = pids_with_real_windows();
        let processes_with_pids = exclude_web_panel_child_pid(
            enumerate_running_processes()
                .into_iter()
                .map(|p| (p.pid, p))
                .collect(),
            crate::platform::web_panel::active_web_panel_child_pid(),
        );
        let processes = apply_window_filter(processes_with_pids, window_pids.as_ref());
        let mut candidates: Vec<AppCandidate> = Vec::new();
        for p in processes {
            let (exe, path) = if p.path.is_empty() {
                // Lookup failed: keep it selectable with the process name as
                // exe; runtime resolution will retry on a fresh enumeration.
                (p.name.clone(), String::new())
            } else {
                (exe_from_path(&p.path), p.path)
            };
            let clean = clean_label(&exe);
            if clean.is_empty() {
                continue;
            }
            // Priority 1: running process image name (lowest-quality label).
            candidates.push(AppCandidate {
                label: clean,
                exe,
                path,
                priority: 1,
            });
        }
        let mut apps = dedup_apps(candidates);
        apps.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));
        apps
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Full image paths of all running processes, without label filtering or
/// dedup. Used by the engine for runtime exe-name → path resolution
/// (Decision 5). This is resolution input, not window matching.
pub fn running_process_image_paths() -> Vec<String> {
    #[cfg(windows)]
    {
        enumerate_running_processes()
            .into_iter()
            .filter(|p| !p.path.is_empty())
            .map(|p| p.path)
            .collect()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/* --------------------------------- tests --------------------------------- */
