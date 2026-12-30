//! Pure hotkey definitions, action enum, and AHK-style binding grammar.
//!
//! Lives in `contracts` so `config`, `system`, `api`, and `gui` share a
//! single source of truth without upward or circular imports.

use global_hotkey::hotkey::HotKey;

#[derive(Clone, Debug)]
pub enum Action {
    LaunchApp(usize),
    Retile,
    /// Retained for compatibility with existing `handle_action` arms; the
    /// arrow-key bindings now emit [`Action::CycleAxis`] instead (§2c).
    #[allow(dead_code)]
    CycleNext,
    #[allow(dead_code)]
    CyclePrev,
    /// Move the active window one zone along `(dx, dy)` in the zone grid
    /// (§2c): left `(-1,0)`, right `(1,0)`, up `(0,-1)`, down `(0,1)`.
    CycleAxis(i32, i32),
    Maximize,
    Restore,
    Reload,
    ShowSettings,
    Exit,
    /// Tray "Open editor…" — focus or open the native editor.
    OpenEditor,
    /// Tray "Disable layout" / "Enable layout" (D4 runtime toggle).
    ToggleEnabled,
    /// Tray profile click (D6): apply when enabled, select-only when disabled.
    ProfileApply(String),
    /// One-shot startup auto-apply (F2): sent once by the binary ~1s after
    /// spawn when `Settings.auto_launch_on_startup` may be on. Never
    /// bindable (not in `FIXED_HOTKEY_ACTIONS`, no tray entry).
    StartupAutoApply,
    /// Cycle focus to the next/previous window stacked in the foreground
    /// window's zone (F3): `+1` next, `-1` previous (wraps).
    CycleWindowInZone(i32),
    /// Runtime-only toggle of all docks on/off (WP-6 shared hotkey/tray/GUI op).
    DockToggleAll,
    /// Runtime-only toggle of one dock slot by immutable `DockSlotConfig.id`.
    DockToggleSlot(String),
}

/// One bindable hotkey action (Task 5.9): the single registry the
/// registration classifier, the config defaults and the Hotkeys view
/// all derive from. `default_binding: None` = unbound until the user
/// captures/types one.
pub struct HotkeyDef {
    pub name: String,
    pub label: String,
    pub default_binding: Option<String>,
    pub action: Action,
}

/// Fixed (non-profile) bindable actions. `CycleNext`/`CyclePrev` are
/// deliberately excluded: dead compatibility variants, superseded by
/// `CycleAxis` (§2c). `ProfileApply` is per-profile dynamic (tray
/// clicks), not a single bindable action — `profile_N` slots cover
/// profiles.
const FIXED_HOTKEY_ACTIONS: &[(&str, &str, Option<&str>, Action)] = &[
    (
        "clear_layout",
        "Clear layout",
        Some("Ctrl+Shift+0"),
        Action::Retile,
    ),
    // §2c: the arrow keys move a zone in their own direction, not linearly
    // through the zone list.
    (
        "move_left",
        "Move window left",
        Some("Ctrl+Alt+Left"),
        Action::CycleAxis(-1, 0),
    ),
    (
        "move_right",
        "Move window right",
        Some("Ctrl+Alt+Right"),
        Action::CycleAxis(1, 0),
    ),
    (
        "move_up",
        "Move window up",
        Some("Ctrl+Alt+Up"),
        Action::CycleAxis(0, -1),
    ),
    (
        "move_down",
        "Move window down",
        Some("Ctrl+Alt+Down"),
        Action::CycleAxis(0, 1),
    ),
    (
        "maximize",
        "Maximize window",
        Some("Ctrl+Alt+Home"),
        Action::Maximize,
    ),
    (
        "restore",
        "Restore window",
        Some("Ctrl+Alt+End"),
        Action::Restore,
    ),
    (
        "reload",
        "Reload config",
        Some("Ctrl+Alt+R"),
        Action::Reload,
    ),
    ("exit", "Exit ZoneFlow", None, Action::Exit),
    ("show_settings", "Open Settings", None, Action::ShowSettings),
    ("open_editor", "Open editor", None, Action::OpenEditor),
    (
        "toggle_layout",
        "Toggle layout on/off",
        None,
        Action::ToggleEnabled,
    ),
    (
        "dock_toggle_all",
        "Toggle all docks on/off",
        None,
        Action::DockToggleAll,
    ),
    // F3: cycle windows stacked in one zone (Ctrl+Alt+PgUp/PgDn, matching
    // the existing Ctrl+Alt+arrow family).
    (
        "next_in_zone",
        "Next window in zone",
        Some("Ctrl+Alt+PageDown"),
        Action::CycleWindowInZone(1),
    ),
    (
        "prev_in_zone",
        "Previous window in zone",
        Some("Ctrl+Alt+PageUp"),
        Action::CycleWindowInZone(-1),
    ),
];

/// All bindable actions for a profile count (Task 5.9): dynamic
/// `profile_N` slots for N=1..=max(9, profile_count) first (defaults
/// `Ctrl+Shift+N` for N≤9, unbound above), then the fixed actions.
/// `profile_N` launches zone N-1 of the active profile
/// (`Action::LaunchApp`); the worker bounds-checks the index at press
/// time (`zones.get`), so any N is safe to register.
pub fn hotkey_defs(profile_count: usize) -> Vec<HotkeyDef> {
    let mut defs: Vec<HotkeyDef> = Vec::new();
    for n in 1..=profile_count.max(9) {
        defs.push(HotkeyDef {
            name: format!("profile_{n}"),
            label: format!("Launch zone {n}"),
            default_binding: (n <= 9).then(|| format!("Ctrl+Shift+{n}")),
            action: Action::LaunchApp(n - 1),
        });
    }
    for &(name, label, default_binding, ref action) in FIXED_HOTKEY_ACTIONS {
        defs.push(HotkeyDef {
            name: name.to_string(),
            label: label.to_string(),
            default_binding: default_binding.map(str::to_string),
            action: action.clone(),
        });
    }
    defs
}

/// Map a config hotkey name (the keys of `AppConfig.hotkeys`) to an
/// [`Action`] via the registry. `profile_N` maps to `LaunchApp(N-1)`
/// for any N≥1 (worker bounds-checks at press time).
pub(crate) fn action_for_name(name: &str) -> Option<Action> {
    // F5: per-profile switch bindings (`profile_switch:{name}`) apply the
    // named profile. Checked before `profile_N` so a profile literally
    // named e.g. "1" can never be mistaken for a launch slot.
    if let Some(profile_name) = name.strip_prefix("profile_switch:") {
        if !profile_name.is_empty() {
            return Some(Action::ProfileApply(profile_name.to_string()));
        }
        return None;
    }
    if let Some(slot_id) = name.strip_prefix("dock_toggle:") {
        if !slot_id.is_empty() {
            return Some(Action::DockToggleSlot(slot_id.to_string()));
        }
        return None;
    }
    if let Some(def) = FIXED_HOTKEY_ACTIONS.iter().find(|(n, _, _, _)| *n == name) {
        return Some(def.3.clone());
    }
    if let Some(n) = name.strip_prefix("profile_") {
        if let Ok(n) = n.parse::<usize>() {
            if n >= 1 {
                return Some(Action::LaunchApp(n - 1));
            }
        }
    }
    None
}

/// Normalise an AHK-style binding for `global-hotkey`'s parser.
///
/// `global-hotkey` accepts `Ctrl`, `Alt`, `Shift`, `Meta`/`Cmd`/`Super` and
/// key names such as `1`, `Left`, `Up`, `R`, but not `Win`. Map `Win`/`Windows`
/// to `Meta` so user bindings such as `"Win+Up"` parse correctly.
/// Canonical comparison key for duplicate-hotkey detection (N10):
/// modifiers sorted into Ctrl, Alt, Shift, Win/Meta order, everything
/// lowercased, `Win`/`Windows` folded to `meta` (via
/// [`normalize_binding`]). So `Shift+Ctrl+1` and `Ctrl+Shift+1` — and
/// `Win+Up` vs `Meta+Up` — produce the same key, while different keys
/// or modifier sets still differ. Pure so the duplicate matrix is
/// unit-testable without the GUI.
#[allow(dead_code)] // used by the GUI hotkeys validation (feature `gui`)
pub(crate) fn canonical_binding_key(binding: &str) -> String {
    fn modifier_rank(part: &str) -> Option<usize> {
        match part {
            "ctrl" | "control" => Some(0),
            "alt" => Some(1),
            "shift" => Some(2),
            "meta" | "win" | "windows" | "cmd" | "command" | "super" => Some(3),
            _ => None,
        }
    }
    fn canonical_modifier(part: &str) -> &'static str {
        match part {
            "ctrl" | "control" => "ctrl",
            "alt" => "alt",
            "shift" => "shift",
            _ => "meta",
        }
    }
    let normalized = normalize_binding(binding);
    let mut modifiers: Vec<(usize, &'static str)> = Vec::new();
    let mut others: Vec<String> = Vec::new();
    for token in normalized.split('+') {
        let part = token.trim().to_ascii_lowercase();
        if part.is_empty() {
            continue;
        }
        match modifier_rank(&part) {
            Some(rank) => {
                let canon = canonical_modifier(&part);
                if !modifiers.iter().any(|(_, m)| *m == canon) {
                    modifiers.push((rank, canon));
                }
            }
            None => others.push(part),
        }
    }
    modifiers.sort_by_key(|(rank, _)| *rank);
    let mut parts: Vec<String> = modifiers.into_iter().map(|(_, m)| m.to_string()).collect();
    parts.extend(others);
    parts.join("+")
}

pub(crate) fn normalize_binding(binding: &str) -> String {
    let mut out = String::with_capacity(binding.len());
    for token in binding.split('+') {
        let t = token.trim();
        let mapped = if t.eq_ignore_ascii_case("win") || t.eq_ignore_ascii_case("windows") {
            "Meta"
        } else {
            t
        };
        if !out.is_empty() {
            out.push('+');
        }
        out.push_str(mapped);
    }
    out
}

/// Validate an AHK-style binding string and parse it into a `HotKey`.
///
/// Pure and side-effect free so the worker can reject invalid bindings
/// synchronously (before mutating state) and tests can exercise it without a
/// native hotkey manager. `Win`/`Windows` are normalised to `Meta` first, so
/// the config defaults parse exactly as they do at registration time.
pub fn validate_binding(binding: &str) -> Result<HotKey, String> {
    normalize_binding(binding)
        .parse::<HotKey>()
        .map_err(|e| format!("invalid binding '{binding}': {e}"))
}
