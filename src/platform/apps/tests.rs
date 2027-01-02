use super::registry::*;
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
    let path = crate::platform::win32::process_path(pid).expect("own process path must resolve");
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

#[test]
fn running_list_excludes_active_web_panel_child_pid_only() {
    // Only the active `--web-panel-host` child PID is excluded; a parent
    // `screenlayout.exe` with a different PID is preserved (never filtered by exe path).
    let entries = vec![
        (100u32, "screenlayout.exe"),
        (200u32, "screenlayout.exe"),
        (300u32, "chrome.exe"),
    ];
    let filtered = exclude_web_panel_child_pid(entries, Some(200));
    assert_eq!(
        filtered,
        vec![(100u32, "screenlayout.exe"), (300u32, "chrome.exe")]
    );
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

    let to_wide = |s: &OsStr| -> Vec<u16> { s.encode_wide().chain(std::iter::once(0)).collect() };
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
