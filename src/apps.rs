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
struct AppCandidate {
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

fn is_version_token(tok: &str) -> bool {
    let mut seen_digit = false;
    let mut seen_dot = false;
    for c in tok.chars() {
        if c.is_ascii_digit() {
            seen_digit = true;
        } else if c == '.' {
            seen_dot = true;
        } else {
            return false;
        }
    }
    seen_digit && (seen_dot || tok.len() >= 3)
}

fn strip_parentheticals(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0u32;
    for ch in s.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

pub fn clean_label(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    if s.len() >= 4 && s[s.len() - 4..].eq_ignore_ascii_case(".exe") {
        s.truncate(s.len() - 4);
    }
    let s = strip_parentheticals(&s);
    s.split_whitespace()
        .filter(|tok| !is_version_token(tok))
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_junk(label: &str) -> bool {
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

/// Normalize a full path for dedup identity: trim, `/` → `\`, lowercase.
/// Mirrors `engine::normalize_path` so the same installation is recognized
/// regardless of separator case or style.
fn dedup_path_key(path: &str) -> String {
    path.trim().replace('/', "\\").to_lowercase()
}

/// Canonical, stable identity for an app. Verified paths use a `path:` prefix
/// built from the normalized full path; pathless entries use an `exe:` prefix
/// built from the trimmed, lowercased exe name. The distinct prefixes guarantee
/// a pathless entry can never collide with a path-bearing one.
pub fn identity_key(exe: &str, path: &str) -> String {
    if path.trim().is_empty() {
        format!("exe:{}", exe.trim().to_lowercase())
    } else {
        format!("path:{}", dedup_path_key(path))
    }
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
fn exe_from_path(path: &str) -> String {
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
fn normalize_icon_path(raw: &str) -> String {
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
fn verified_exe<F: Fn(&str) -> bool>(candidate: &str, exists: F) -> Option<(String, String)> {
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

#[cfg(windows)]
fn hidden_command(program: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = std::process::Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Resolve a Start Menu `.lnk` to its target with `IShellLinkW::GetPath`.
/// COM is initialized and uninitialized in matched pairs on this thread; the
/// wide path buffer is NUL-terminated and lives for the whole call.
///
/// Only `GetPath` is used — `IShellLinkW::GetArguments` and
/// `GetWorkingDirectory` are deliberately ignored. `AppEntry` stores a single
/// verified exe path and `config::Zone` has no argument or working-directory
/// fields, so preserving them would require a config-schema and UI change.
/// Embedding them in the stored path string would be a fragile hack. The
/// resolved target exe is therefore launched with no arguments and the default
/// working directory (documented in README "Known limitations").
#[cfg(windows)]
fn resolve_lnk_target(lnk: &std::path::Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_ALL,
        COINIT_APARTMENTTHREADED, STGM_READ,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

    let wide: Vec<u16> = lnk
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `CoInitializeEx` is paired with `CoUninitialize` on every path.
    // `wide` is a live NUL-terminated UTF-16 string; `buf` is a local, aligned
    // UTF-16 buffer whose length is passed to `GetPath`. No pointer escapes.
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if !init.is_ok() {
            return None;
        }
        let result = (|| {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_ALL).ok()?;
            // Load the .lnk file into the ShellLink object. `SetPath` would set
            // the *target*, not read the shortcut — a classic mix-up.
            let file: IPersistFile = link.cast().ok()?;
            file.Load(PCWSTR(wide.as_ptr()), STGM_READ).ok()?;
            let mut buf = [0u16; 2048];
            link.GetPath(&mut buf, std::ptr::null_mut(), 0).ok()?;
            let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let target = String::from_utf16_lossy(&buf[..n]);
            (!target.is_empty()).then_some(target)
        })();
        CoUninitialize();
        result
    }
}

#[cfg(windows)]
fn scan_lnk_dir(dir: &std::path::Path, depth: u32, out: &mut Vec<AppCandidate>) {
    if depth > 2 {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan_lnk_dir(&path, depth + 1, out);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
        {
            // Resolve the real target; a shortcut stem is a label, not an exe.
            let Some(target) = resolve_lnk_target(&path) else {
                continue;
            };
            let Some((exe, full)) = verified_exe(&target, |p| std::path::Path::new(p).is_file())
            else {
                continue;
            };
            // The label is derived from the target executable's file name via
            // clean_label(&exe), NOT from the shortcut's file name. Priority 2:
            // Start Menu .lnk target-exe label.
            let label = clean_label(&exe);
            if label.is_empty() {
                continue;
            }
            out.push(AppCandidate {
                label,
                exe,
                path: full,
                priority: 2,
            });
        }
    }
}

/// NUL-terminated UTF-16 for Win32 string parameters.
#[cfg(windows)]
fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Split an `HKLM\...` / `HKCU\...` path into (hive handle, subpath, long
/// hive name). The long name is what `reg query` printed as the map key
/// prefix, so produced keys keep the old shape.
#[cfg(windows)]
fn split_registry_hive(
    key: &str,
) -> Option<(windows::Win32::System::Registry::HKEY, &str, &'static str)> {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    if let Some(rest) = key.strip_prefix("HKLM\\") {
        Some((HKEY_LOCAL_MACHINE, rest, "HKEY_LOCAL_MACHINE"))
    } else if let Some(rest) = key.strip_prefix("HKCU\\") {
        Some((HKEY_CURRENT_USER, rest, "HKEY_CURRENT_USER"))
    } else {
        None
    }
}

/// Read one string value (`REG_SZ` / `REG_EXPAND_SZ`, returned unexpanded
/// exactly as `reg query` printed it) from an open key. `None` for a
/// missing value, a non-string type, an empty string, or any API error —
/// the same "no entry" outcome the subprocess parser produced.
#[cfg(windows)]
fn query_reg_string(
    hkey: windows::Win32::System::Registry::HKEY,
    value_name: &str,
) -> Option<String> {
    use windows::Win32::System::Registry::{RegQueryValueExW, REG_EXPAND_SZ, REG_SZ};
    let name_wide = wide_null(value_name);
    let mut value_type = windows::Win32::System::Registry::REG_VALUE_TYPE::default();
    let mut size: u32 = 0;
    // SAFETY: a null data buffer with a size out-param is the documented
    // size/type probe; `name_wide` outlives both calls.
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            windows::core::PCWSTR(name_wide.as_ptr()),
            None,
            Some(&mut value_type),
            None,
            Some(&mut size),
        )
    };
    if status.is_err() || (value_type != REG_SZ && value_type != REG_EXPAND_SZ) || size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    // SAFETY: `buf` is exactly `size` bytes and stays alive for the call;
    // `size` is updated to the bytes actually copied.
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            windows::core::PCWSTR(name_wide.as_ptr()),
            None,
            Some(&mut value_type),
            Some(buf.as_mut_ptr()),
            Some(&mut size),
        )
    };
    if status.is_err() {
        return None;
    }
    buf.truncate(size as usize);
    let units: Vec<u16> = buf
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let text = String::from_utf16_lossy(&units);
    let text = text.trim_end_matches('\0').trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Recursive walk behind [`reg_values`]: record `value_name` at `path`
/// when present, then recurse into every subkey (the old `reg query /s`
/// was recursive too). Depth is capped well above the shallow Uninstall
/// tree shape so a pathological key cannot recurse without bound.
#[cfg(windows)]
fn collect_reg_values(
    hkey: windows::Win32::System::Registry::HKEY,
    path: &str,
    value_name: &str,
    depth: u32,
    out: &mut HashMap<String, String>,
) {
    use windows::Win32::Foundation::ERROR_NO_MORE_ITEMS;
    use windows::Win32::System::Registry::{RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, KEY_READ};
    if let Some(value) = query_reg_string(hkey, value_name) {
        out.insert(path.to_string(), value);
    }
    if depth >= 32 {
        return;
    }
    let mut index: u32 = 0;
    loop {
        let mut name_buf = [0u16; 256];
        let mut name_len = name_buf.len() as u32;
        // SAFETY: the buffer is valid for the call and `name_len` carries
        // its capacity in, then the copied character count out.
        let status = unsafe {
            RegEnumKeyExW(
                hkey,
                index,
                Some(windows::core::PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            )
        };
        if status == ERROR_NO_MORE_ITEMS || status.is_err() {
            break;
        }
        index += 1;
        let sub_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        let sub_wide = wide_null(&sub_name);
        let mut sub_hkey = windows::Win32::System::Registry::HKEY::default();
        // SAFETY: `sub_wide` outlives the open call; the returned handle is
        // closed exactly once below after the recursive walk.
        let opened = unsafe {
            RegOpenKeyExW(
                hkey,
                windows::core::PCWSTR(sub_wide.as_ptr()),
                None,
                KEY_READ,
                &mut sub_hkey,
            )
        };
        if opened.is_err() {
            continue;
        }
        collect_reg_values(
            sub_hkey,
            &format!("{path}\\{sub_name}"),
            value_name,
            depth + 1,
            out,
        );
        // SAFETY: `sub_hkey` came from the successful open above and is
        // closed exactly once here.
        unsafe {
            let _ = RegCloseKey(sub_hkey);
        }
    }
}

/// Read one registry value for every subkey of `key`, keyed by the full subkey
/// path. This lets us associate `DisplayIcon` / `InstallLocation` with the
/// right `DisplayName` instead of guessing from the label. In-process
/// registry reads replace the old `reg query /s /v <name>` subprocess
/// (same recursive semantics, same full-path keys, same empty-on-error
/// behaviour). This process is 64-bit, like `reg.exe`, so the default
/// registry view matches: `HKLM\SOFTWARE` is the 64-bit view and the
/// explicit `WOW6432Node` key covers 32-bit registrations.
#[cfg(windows)]
fn reg_values(key: &str, value_name: &str) -> HashMap<String, String> {
    use windows::Win32::System::Registry::{RegCloseKey, RegOpenKeyExW, KEY_READ};
    let mut out = HashMap::new();
    let Some((hive, subpath, hive_name)) = split_registry_hive(key) else {
        return out;
    };
    let subpath_wide = wide_null(subpath);
    let mut hkey = windows::Win32::System::Registry::HKEY::default();
    // SAFETY: `subpath_wide` outlives the open call; the returned handle is
    // closed exactly once below.
    let opened = unsafe {
        RegOpenKeyExW(
            hive,
            windows::core::PCWSTR(subpath_wide.as_ptr()),
            None,
            KEY_READ,
            &mut hkey,
        )
    };
    if opened.is_err() {
        return out;
    }
    collect_reg_values(
        hkey,
        &format!("{hive_name}\\{subpath}"),
        value_name,
        0,
        &mut out,
    );
    // SAFETY: `hkey` came from the successful open above and is closed
    // exactly once here.
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    out
}

#[cfg(windows)]
fn scan_uninstall_key(key: &str, out: &mut Vec<AppCandidate>) {
    let names = reg_values(key, "DisplayName");
    let icons = reg_values(key, "DisplayIcon");
    let locations = reg_values(key, "InstallLocation");
    for (subkey, name) in names {
        let label = clean_label(&name);
        if label.is_empty() {
            continue;
        }
        // Only an existing .exe is a fact. If neither value yields one, skip
        // the entry entirely — Running and Browse sources still cover it.
        let verified = icons
            .get(&subkey)
            .and_then(|icon| verified_exe(icon, |p| std::path::Path::new(p).is_file()))
            .or_else(|| {
                locations
                    .get(&subkey)
                    .and_then(|loc| verified_exe(loc, |p| std::path::Path::new(p).is_file()))
            });
        let Some((exe, path)) = verified else {
            continue;
        };
        // Priority 3: registry DisplayName is the highest-quality label source.
        out.push(AppCandidate {
            label,
            exe,
            path,
            priority: 3,
        });
    }
}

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
        let cap = crate::config::loaded_settings().app_list_cap;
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
        let path = crate::engine::process_path(pid).unwrap_or_default();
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
        if crate::engine::is_real_window_min_allow_iconic(hwnd, ctx.min_px) {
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
        min_px: crate::config::loaded_settings().min_window_px,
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

/// Enumerate currently running processes via `tasklist /FO CSV /NH`, filtered
/// to those owning at least one real window when that information is available
/// (U-06). If window enumeration fails, the list is returned unfiltered.
pub fn enumerate_running_apps() -> Vec<AppEntry> {
    #[cfg(windows)]
    {
        let window_pids = pids_with_real_windows();
        let processes = apply_window_filter(
            enumerate_running_processes()
                .into_iter()
                .map(|p| (p.pid, p))
                .collect(),
            window_pids.as_ref(),
        );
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a synthetic discovery candidate without touching the registry.
    fn candidate(label: &str, exe: &str, path: &str, priority: u8) -> AppCandidate {
        AppCandidate {
            label: label.into(),
            exe: exe.into(),
            path: path.into(),
            priority,
        }
    }

    #[test]
    fn clean_label_strips_exe_parentheticals_and_versions() {
        assert_eq!(clean_label("  App Name (64-bit) 1.2.3.exe "), "App Name");
        assert_eq!(clean_label("Firefox.exe"), "Firefox");
    }

    #[test]
    fn junk_filter_rejects_installers_and_help() {
        assert!(is_junk("App Uninstaller"));
        assert!(is_junk("Help"));
        assert!(!is_junk("Visual Studio Code"));
    }

    #[test]
    fn enumeration_returns_a_sorted_list() {
        let installed = enumerate_installed_apps();
        assert!(installed.windows(2).all(|w| w[0].label <= w[1].label));
        let running = enumerate_running_apps();
        assert!(running.windows(2).all(|w| w[0].label <= w[1].label));
    }

    #[test]
    fn parse_csv_fields_reads_pid_from_quoted_tasklist_row() {
        let line = r#""chrome.exe","4242","Console","1","1,234 K""#;
        let fields = parse_csv_fields(line);
        assert_eq!(fields.len(), 5);
        assert_eq!(fields[0], "chrome.exe");
        assert_eq!(fields[1], "4242");
        assert_eq!(fields[4], "1,234 K");
        assert_eq!(fields[1].parse::<u32>().unwrap(), 4242);
    }

    #[test]
    fn parse_csv_fields_handles_commas_and_doubled_quotes_in_names() {
        let line = r#""App, ""Special"".exe","7","Console","1","100 K""#;
        let fields = parse_csv_fields(line);
        assert_eq!(fields[0], r#"App, "Special".exe"#);
        assert_eq!(fields[1], "7");
    }

    #[test]
    fn pid_resolves_to_full_image_path() {
        let pid = std::process::id();
        let path = crate::engine::process_path(pid).expect("own process path must resolve");
        assert!(!path.is_empty());
        assert!(
            exe_from_path(&path)
                .to_ascii_lowercase()
                .contains("screenlayout"),
            "unexpected image path: {path}"
        );
    }

    #[test]
    fn exe_is_derived_from_path_not_label() {
        assert_eq!(exe_from_path(r"C:\Program Files\Vendor\App.exe"), "App.exe");
        assert_eq!(exe_from_path("C:/Tools/tool.EXE"), "tool.EXE");
        assert_eq!(exe_from_path(""), "");
    }

    #[test]
    fn normalize_icon_path_strips_trailing_index_and_quotes() {
        assert_eq!(
            normalize_icon_path(r#""C:\Program Files\App\app.exe",0"#),
            r"C:\Program Files\App\app.exe"
        );
        assert_eq!(
            normalize_icon_path(r"C:\App, Inc\app.exe"),
            r"C:\App, Inc\app.exe"
        );
    }

    #[test]
    fn verified_exe_rejects_unverifiable_candidates() {
        let exists = |_p: &str| true;
        assert!(verified_exe("Notepad", exists).is_none()); // no .exe suffix
        assert!(verified_exe(r"C:\Windows\System32\imageres.dll,0", exists).is_none());
        assert!(verified_exe("", exists).is_none());
    }

    #[test]
    fn verified_exe_accepts_only_existing_exe() {
        let candidate = r"C:\Program Files\Vendor\App.exe,0";
        let missing = verified_exe(candidate, |_p| false);
        assert!(missing.is_none(), "a non-existent path must be skipped");
        let found = verified_exe(candidate, |p| p.ends_with("App.exe"));
        assert_eq!(
            found,
            Some((
                "App.exe".to_string(),
                r"C:\Program Files\Vendor\App.exe".to_string()
            ))
        );
    }

    #[test]
    fn dedup_path_key_ignores_separator_and_case() {
        assert_eq!(
            dedup_path_key(r"C:/Program Files/Vendor/App.EXE"),
            dedup_path_key(r"c:\program files\vendor\app.exe")
        );
    }

    // ---- Regression tests for the duplicate-key crash (synthetic fixtures) ----

    #[test]
    fn dedup_same_path_different_labels_registry_wins() {
        // Same verified path, two labels from different sources. The registry
        // DisplayName (priority 3) must beat the .lnk label (priority 2).
        let apps = dedup_apps(vec![
            candidate("AgnesCode", "AgnesCode.exe", r"C:\Apps\AgnesCode.exe", 2),
            candidate("Agnes Code", "AgnesCode.exe", r"C:\Apps\AgnesCode.exe", 3),
        ]);
        assert_eq!(apps.len(), 1, "same path must collapse to one entry");
        assert_eq!(apps[0].label, "Agnes Code");
        assert_eq!(
            apps[0].id,
            identity_key("AgnesCode.exe", r"C:\Apps\AgnesCode.exe")
        );
    }

    #[test]
    fn dedup_same_exe_different_paths_stays_separate() {
        // Two verified installations of the same exe name must remain distinct.
        let apps = dedup_apps(vec![
            candidate(
                "msedge",
                "msedge.exe",
                r"C:\Program Files\Edge\msedge.exe",
                2,
            ),
            candidate("msedge", "msedge.exe", r"D:\Portable\msedge.exe", 2),
        ]);
        assert_eq!(apps.len(), 2, "distinct verified paths must survive dedup");
        let ids: Vec<&str> = apps.iter().map(|a| a.id.as_str()).collect();
        assert!(ids.contains(&r"path:c:\program files\edge\msedge.exe"));
        assert!(ids.contains(&r"path:d:\portable\msedge.exe"));
        assert_ne!(apps[0].id, apps[1].id, "path identities must be distinct");
    }

    #[test]
    fn dedup_preserves_distinct_paths_with_identical_label_and_exe() {
        // Even identical labels + exe names must not collapse distinct paths.
        let apps = dedup_apps(vec![
            candidate(
                "Chrome",
                "chrome.exe",
                r"C:\Program Files\Google\Chrome\chrome.exe",
                2,
            ),
            candidate("Chrome", "chrome.exe", r"D:\Portable\chrome.exe", 2),
        ]);
        assert_eq!(
            apps.len(),
            2,
            "distinct verified full paths must survive dedup even with identical label + exe"
        );
        assert!(apps.iter().any(|a| a
            .path
            .eq_ignore_ascii_case(r"C:\Program Files\Google\Chrome\chrome.exe")));
        assert!(apps
            .iter()
            .any(|a| a.path.eq_ignore_ascii_case(r"D:\Portable\chrome.exe")));
    }

    #[test]
    fn dedup_path_case_and_separator_variants_collapse() {
        // Casing and slash style differences must map to one path identity.
        let apps = dedup_apps(vec![
            candidate("a", "a.exe", r"C:\App\a.exe", 2),
            candidate("A", "A.EXE", r"c:/app/A.EXE", 2),
        ]);
        assert_eq!(apps.len(), 1, "path variants must collapse to one entry");
        assert_eq!(apps[0].id, r"path:c:\app\a.exe");
    }

    #[test]
    fn dedup_pathless_uses_exe_identity_and_never_collides_with_paths() {
        // Pathless entries get exe: ids; distinct exe names stay distinct; a
        // pathless entry whose exe has a verified path is dropped.
        let apps = dedup_apps(vec![
            candidate("Foo", "foo.exe", "", 1),
            candidate("Bar", "bar.exe", "", 1),
            candidate("Baz", "baz.exe", "", 1),
            candidate("Foo Installed", "foo.exe", r"C:\Apps\foo.exe", 3),
        ]);
        assert_eq!(apps.len(), 3);
        let ids: Vec<&str> = apps.iter().map(|a| a.id.as_str()).collect();
        assert!(ids.contains(&"exe:bar.exe"), "pathless bar.exe survives");
        assert!(ids.contains(&"exe:baz.exe"), "pathless baz.exe survives");
        assert!(
            ids.contains(&r"path:c:\apps\foo.exe"),
            "path-bearing foo.exe survives"
        );
        assert!(
            !ids.contains(&"exe:foo.exe"),
            "pathless foo.exe must be dropped: foo.exe has a verified path"
        );
    }

    #[test]
    fn dedup_is_order_independent_for_pathless_and_distinct_paths() {
        // Both insertion orders must yield the same result: both verified paths
        // kept, the pathless entry with the same exe name dropped.
        let pathless = candidate("msedge", "msedge.exe", "", 1);
        let path_a = candidate("Edge", "msedge.exe", r"C:\Program Files\Edge\msedge.exe", 2);
        let path_b = candidate("Edge Portable", "msedge.exe", r"D:\Portable\msedge.exe", 2);

        let forward = dedup_apps(vec![pathless.clone(), path_a.clone(), path_b.clone()]);
        let reverse = dedup_apps(vec![path_b, path_a, pathless]);

        assert_eq!(
            forward.len(),
            2,
            "both verified paths kept, pathless dropped"
        );
        assert_eq!(
            forward, reverse,
            "result must not depend on insertion order"
        );
        let ids: Vec<&str> = forward.iter().map(|a| a.id.as_str()).collect();
        assert!(ids.contains(&r"path:c:\program files\edge\msedge.exe"));
        assert!(ids.contains(&r"path:d:\portable\msedge.exe"));
        assert!(!ids.contains(&"exe:msedge.exe"));
    }

    #[test]
    fn dedup_prefers_registry_label_over_lnk_for_same_path() {
        // Duplicates from different sources for the same path collapse to one
        // entry carrying the better (registry) label.
        let apps = dedup_apps(vec![
            candidate("chrome", "chrome.exe", r"C:\Chrome\chrome.exe", 2), // .lnk
            candidate("Google Chrome", "chrome.exe", r"C:\Chrome\chrome.exe", 3), // registry
        ]);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].label, "Google Chrome");
    }

    #[test]
    fn dedup_prefers_higher_priority_for_same_identity() {
        // Equal-length cleaned labels: the higher-priority source wins.
        let apps = dedup_apps(vec![
            candidate("Chrome", "chrome.exe", "", 1),
            candidate("CHROME", "chrome.exe", "", 2),
        ]);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].label, "CHROME");
        assert_eq!(apps[0].id, "exe:chrome.exe");
    }

    #[test]
    fn dedup_prefers_path_bearing_entry_over_pathless_same_exe() {
        // A verified path beats a pathless entry with the same exe regardless
        // of the pathless entry's label priority.
        let apps = dedup_apps(vec![
            candidate("App", "app.exe", "", 9),
            candidate("APP", "app.exe", r"C:\Program Files\Vendor\app.exe", 1),
        ]);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].exe, "app.exe");
        assert_eq!(apps[0].path, r"C:\Program Files\Vendor\app.exe");
        assert_eq!(apps[0].id, r"path:c:\program files\vendor\app.exe");
    }

    #[test]
    fn dedup_never_guesses_exe_from_label() {
        let apps = dedup_apps(vec![candidate("Mystery App", "", "", 1)]);
        assert!(
            apps.is_empty(),
            "an entry without a verified exe must be skipped"
        );
    }

    #[test]
    fn finalize_applies_cap_after_dedup() {
        // 10 raw candidates collapse to 3 identities. The first three raw
        // candidates all belong to one identity, so a cap applied BEFORE dedup
        // would yield only one entry — this test would catch that regression.
        let mut candidates = Vec::new();
        for i in 0..3 {
            candidates.push(candidate(
                &format!("Alpha {i}"),
                "a.exe",
                r"C:\Apps\a.exe",
                2,
            ));
        }
        for i in 0..4 {
            candidates.push(candidate(
                &format!("Beta {i}"),
                "b.exe",
                r"C:\Apps\b.exe",
                2,
            ));
        }
        for i in 0..3 {
            candidates.push(candidate(
                &format!("Gamma {i}"),
                "c.exe",
                r"C:\Apps\c.exe",
                2,
            ));
        }
        assert_eq!(candidates.len(), 10);
        let apps = finalize_installed_apps(candidates, 3);
        assert_eq!(apps.len(), 3, "cap must be applied after dedup, not before");
        let ids: HashSet<&str> = apps.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(
            ids.len(),
            3,
            "the three entries must be distinct identities"
        );
    }

    #[test]
    fn running_list_keeps_only_processes_with_real_windows() {
        // U-06: the pure filter must drop PIDs without a real window (System,
        // Registry, csrss, …) and keep those that own one, preserving order.
        let entries = vec![
            (4u32, "System"),
            (100u32, "explorer.exe"),
            (248u32, "Registry"),
            (500u32, "chrome.exe"),
            (612u32, "csrss.exe"),
        ];
        let with_window: HashSet<u32> = [100u32, 500u32].into_iter().collect();
        let kept = retain_with_windows(entries, |pid| with_window.contains(&pid));
        assert_eq!(kept, vec!["explorer.exe", "chrome.exe"]);
    }

    #[test]
    fn running_list_filter_handles_empty_and_all_filtered() {
        let empty: Vec<(u32, &str)> = Vec::new();
        assert!(retain_with_windows(empty, |_| true).is_empty());
        let kept = retain_with_windows(vec![(1u32, "a"), (2u32, "b")], |_| false);
        assert!(kept.is_empty());
    }

    #[test]
    fn running_list_fails_open_when_window_filter_unavailable() {
        // MAJOR regression guard: an EnumWindows failure yields `None`, which
        // must keep EVERY tasklist process (pre-WP5 behaviour), never an empty
        // list. System/Registry/csrss are retained on this fallback path.
        let entries = vec![
            (4u32, "System"),
            (100u32, "explorer.exe"),
            (248u32, "Registry"),
            (500u32, "chrome.exe"),
            (612u32, "csrss.exe"),
        ];
        let kept = apply_window_filter(entries, None);
        assert_eq!(
            kept,
            vec![
                "System",
                "explorer.exe",
                "Registry",
                "chrome.exe",
                "csrss.exe"
            ]
        );
    }

    #[test]
    fn running_list_filters_when_window_pids_available() {
        // Success path still filters to windowed processes only.
        let entries = vec![
            (4u32, "System"),
            (100u32, "explorer.exe"),
            (500u32, "chrome.exe"),
        ];
        let pids: HashSet<u32> = [100u32].into_iter().collect();
        let kept = apply_window_filter(entries, Some(&pids));
        assert_eq!(kept, vec!["explorer.exe"]);
    }

    #[cfg(windows)]
    #[test]
    fn lnk_target_resolves_via_shell_link() {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows::core::{Interface, PCWSTR};
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_ALL,
            COINIT_APARTMENTTHREADED,
        };
        use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

        let to_wide =
            |s: &OsStr| -> Vec<u16> { s.encode_wide().chain(std::iter::once(0)).collect() };
        let dir = std::env::temp_dir().join(format!("zoneflow-lnk-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let lnk = dir.join("App.lnk");
        let target = r"C:\Program Files\Vendor\App.exe";

        // SAFETY: matched COM init/uninit; all wide buffers are NUL-terminated
        // and live for the duration of their calls.
        unsafe {
            let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            assert!(init.is_ok(), "COM init failed in test thread");
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_ALL).unwrap();
            let target_wide = to_wide(OsStr::new(target));
            assert!(link.SetPath(PCWSTR(target_wide.as_ptr())).is_ok());
            let file: IPersistFile = link.cast().unwrap();
            let lnk_wide = to_wide(lnk.as_os_str());
            assert!(file.Save(PCWSTR(lnk_wide.as_ptr()), true).is_ok());
            CoUninitialize();
        }

        let resolved = resolve_lnk_target(&lnk);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            resolved
                .as_ref()
                .is_some_and(|p| p.eq_ignore_ascii_case(target)),
            "unexpected .lnk target: {resolved:?}"
        );
    }
}
