use crate::config::AppConfig;
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use tray_icon::menu::{
    CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

/// Shared slot mirroring [`System::failures`] for the API state snapshot.
///
/// Created by `main`, written on the native thread by [`System::register_bindings`]
/// and read by the command worker when it builds `StateSnapshot`. This keeps the
/// non-`Send` `System` authoritative while letting the UI surface registration
/// conflicts persistently (Finding U-03).
pub type HotkeyFailures = Arc<Mutex<Vec<String>>>;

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
}

pub struct System {
    // Keep these alive — dropping them unregisters hotkeys / removes tray icon
    manager: GlobalHotKeyManager,
    _tray: TrayIcon,
    hotkey_map: HashMap<u32, Action>,
    /// Successfully registered hotkeys, tracked so `register_from_config` can
    /// unregister them before applying a new binding set (config reload).
    registered: Vec<HotKey>,
    /// Bindings that could not be parsed or registered (shown in the UI log).
    pub failures: Vec<String>,
    /// Shared mirror of `failures` for the API state snapshot (U-03).
    hotkey_failures: HotkeyFailures,
    /// Dynamic profile submenu and its check items (rebuilt on NativeUpdate).
    profiles_submenu: Option<Submenu>,
    profile_items: Vec<CheckMenuItem>,
    /// Disabled header line showing the applied profile only (§4). Selected
    /// state is conveyed by the `•` marker inside the Profiles submenu.
    header_item: Option<MenuItem>,
    /// Disable/Enable toggle item whose label flips with runtime state (D4).
    toggle_item: Option<MenuItem>,
}

impl System {
    /// Constructs the tray icon and hotkey manager, registering hotkeys from
    /// `cfg.hotkeys` (§2c). Tray creation is fatal; individual hotkey failures
    /// are logged and recorded in [`System::failures`] but never abort startup.
    pub fn with_config(
        cfg: &AppConfig,
        hotkey_failures: HotkeyFailures,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        // Tray icon first — always available even if hotkeys fail.
        let menu = Menu::new();

        // Disabled header line: brand + applied profile only. Selected state is
        // shown by the `•` marker inside the Profiles submenu, so the header
        // stays short (§4).
        let header = MenuItem::with_id(
            MenuId::new("header"),
            header_text(&cfg.active_profile),
            false,
            None,
        );
        menu.append(&header)?;
        menu.append(&PredefinedMenuItem::separator())?;

        // Dynamic profile submenu. Stable IDs (`profile:<name>`) are matched by
        // prefix in `poll()` — never by display label (architecture §4).
        let profiles_submenu = Submenu::new("Profiles", true);
        let mut profile_items = Vec::new();
        for name in cfg.profiles.keys() {
            let item = CheckMenuItem::with_id(
                MenuId::new(format!("profile:{name}")),
                name,
                true,
                name == &cfg.active_profile,
                None,
            );
            profiles_submenu.append(&item)?;
            profile_items.push(item);
        }
        menu.append(&profiles_submenu)?;
        menu.append(&PredefinedMenuItem::separator())?;

        let i_open = MenuItem::with_id(MenuId::new("open_editor"), "Open editor…", true, None);
        menu.append(&i_open)?;
        menu.append(&PredefinedMenuItem::separator())?;

        let i_toggle =
            MenuItem::with_id(MenuId::new("toggle_enabled"), "Disable layout", true, None);
        menu.append(&i_toggle)?;
        menu.append(&PredefinedMenuItem::separator())?;

        // Tools submenu groups the secondary actions under one top-level entry.
        // Ids are matched in `poll()` and must stay stable; built from TOOLS_ITEMS
        // so the structure is asserted by a unit test without native menus.
        let tools_submenu = Submenu::new("Tools", true);
        for (id, label) in TOOLS_ITEMS {
            let item = MenuItem::with_id(MenuId::new(*id), *label, true, None);
            tools_submenu.append(&item)?;
        }
        menu.append(&tools_submenu)?;
        menu.append(&PredefinedMenuItem::separator())?;

        let i_exit = MenuItem::with_id(MenuId::new("exit"), "Exit", true, None);
        menu.append(&i_exit)?;

        let icon = make_icon()?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("ScreenLayout")
            .with_icon(icon)
            .build()?;

        let manager = GlobalHotKeyManager::new()?;

        // Apply the config's autostart preference at startup so the registry
        // value stays in sync with the (authoritative) config file. Startup is
        // fail-soft (no user action to report to), so log rather than abort.
        if let Err(e) = crate::autostart::set_auto_start(cfg.auto_start) {
            tracing::warn!(error = %e, "failed to apply autostart preference at startup");
        }

        let mut system = Self {
            manager,
            _tray: tray,
            hotkey_map: HashMap::new(),
            registered: Vec::new(),
            failures: Vec::new(),
            hotkey_failures,
            profiles_submenu: Some(profiles_submenu),
            profile_items,
            header_item: Some(header),
            toggle_item: Some(i_toggle),
        };
        system.register_from_config(cfg)?;
        Ok(system)
    }

    /// (Re-)register global hotkeys from a config's `hotkeys` map.
    ///
    /// Binding strings use the AHK-style format from `default_hotkeys()`, e.g.
    /// `"Ctrl+Shift+1"`, `"Ctrl+Alt+Left"`, `"Win+Up"`. `"Win"` is normalised to
    /// `"Meta"` because `global-hotkey` does not recognise the former. Unknown
    /// action names, unparseable bindings and registration conflicts are logged
    /// with `tracing::warn!` and recorded in [`System::failures`]; processing
    /// continues so one bad binding never prevents the others from registering.
    pub fn register_from_config(&mut self, cfg: &AppConfig) -> Result<(), String> {
        self.register_bindings(&combined_bindings(cfg))
    }

    /// Re-register global hotkeys from a binding map supplied by the worker
    /// (NativeUpdate path). Uses the same per-item, fail-soft loop as config
    /// load — `register_all` is fail-fast and must not be used here.
    pub fn reregister_hotkeys(&mut self, hotkeys: &BTreeMap<String, String>) {
        if let Err(e) = self.register_bindings(hotkeys) {
            tracing::warn!(error = %e, "hotkey re-registration failed");
        }
    }

    fn register_bindings(&mut self, bindings: &BTreeMap<String, String>) -> Result<(), String> {
        // Drop any previous registrations first so this can be called again
        // after a config reload without leaving stale hotkeys behind.
        for hk in self.registered.drain(..) {
            if let Err(e) = self.manager.unregister(hk) {
                tracing::warn!("Failed to unregister hotkey {}: {}", hk, e);
            }
        }
        self.hotkey_map.clear();
        self.failures.clear();

        for (name, binding) in bindings {
            let (action, hk) = match classify_binding(name, binding) {
                BindingClass::Register(action, hk) => (action, hk),
                BindingClass::Failure(entry) => {
                    self.failures.push(entry);
                    continue;
                }
            };

            let id = hk.id();
            match self.manager.register(hk) {
                Ok(()) => {
                    self.hotkey_map.insert(id, action);
                    self.registered.push(hk);
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to register hotkey '{}' for '{}': {}; skipping",
                        binding,
                        name,
                        e
                    );
                    self.failures.push(format!("{} ({})", name, binding));
                }
            }
        }

        self.publish_failures();
        Ok(())
    }

    /// Mirror the current failure list into the shared slot so the command
    /// worker can include it in `StateSnapshot`. Poisoning is tolerated: the
    /// slot holds only display strings, so a poisoned mutex still yields a
    /// usable snapshot via `into_inner`.
    fn publish_failures(&self) {
        let snapshot = self.failures.clone();
        match self.hotkey_failures.lock() {
            Ok(mut slot) => *slot = snapshot,
            Err(poisoned) => *poisoned.into_inner() = snapshot,
        }
    }

    pub fn poll(&self) -> Vec<Action> {
        let mut actions = Vec::new();

        while let Ok(ev) = GlobalHotKeyEvent::receiver().try_recv() {
            if let Some(action) = action_for_event(ev.state, ev.id, &self.hotkey_map) {
                actions.push(action);
            }
        }

        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            let id = ev.id.0.as_str();
            if let Some(name) = id.strip_prefix("profile:") {
                actions.push(Action::ProfileApply(name.to_string()));
                continue;
            }
            match id {
                "toggle_enabled" => actions.push(Action::ToggleEnabled),
                "open_editor" => actions.push(Action::OpenEditor),
                "settings" => actions.push(Action::ShowSettings),
                "retile" => actions.push(Action::Retile),
                "reload" => actions.push(Action::Reload),
                "exit" => actions.push(Action::Exit),
                _ => {} // "header" is disabled and never emits events
            }
        }

        actions
    }

    /// Rebuild the profile submenu from a full-state notification. Uses stable
    /// IDs (`profile:<name>`) and shows the applied checkmark. When Selected
    /// differs from Applied, the selected item gets a distinct `•` marker so
    /// the two dimensions stay independently visible (architecture §4). Also
    /// refreshes the header and the Disable/Enable label from the same payload
    /// so a single `RebuildMenu` is a complete, idempotent menu refresh.
    pub fn rebuild_profiles(
        &mut self,
        applied: &str,
        selected: &str,
        profiles: &[String],
        enabled: bool,
    ) {
        if let Some(header) = self.header_item.as_ref() {
            header.set_text(header_text(applied));
        }
        if let Some(submenu) = self.profiles_submenu.as_ref() {
            for item in self.profile_items.drain(..) {
                if let Err(e) = submenu.remove(&item) {
                    tracing::debug!(error = %e, "failed to remove old profile menu item");
                }
            }
            for name in profiles {
                let is_applied = name == applied;
                let label = profile_label(name, applied, selected);
                let item = CheckMenuItem::with_id(
                    MenuId::new(format!("profile:{name}")),
                    label,
                    true,
                    is_applied,
                    None,
                );
                if let Err(e) = submenu.append(&item) {
                    tracing::warn!(error = %e, "failed to append profile menu item");
                    continue;
                }
                self.profile_items.push(item);
            }
        }
        // Full-state refresh: keep the D4 toggle label in sync even when a
        // producer sends only RebuildMenu (no separate SetToggleLabel).
        self.set_toggle_label(enabled);
    }

    /// Flip the Disable/Enable tray label (D4 runtime-only state).
    pub fn set_toggle_label(&mut self, enabled: bool) {
        if let Some(item) = self.toggle_item.as_ref() {
            item.set_text(if enabled {
                "Disable layout"
            } else {
                "Enable layout"
            });
        }
    }
}

/// Map one global-hotkey event to an action. `global-hotkey` 0.11 emits
/// both `Pressed` and `Released` events for every key press, so only
/// `Pressed` may fire an action — acting on `Released` too double-fires
/// every hotkey (e.g. cycle-forward on press and again on release).
/// Pure so the pressed/released matrix is unit-testable without a native
/// hotkey manager.
fn action_for_event(
    state: HotKeyState,
    id: u32,
    hotkey_map: &HashMap<u32, Action>,
) -> Option<Action> {
    if state != HotKeyState::Pressed {
        return None;
    }
    hotkey_map.get(&id).cloned()
}

/// Disabled tray header text: brand + the applied profile only. Selected state
/// is intentionally omitted here; it is conveyed by the `•` marker inside the
/// Profiles submenu (architecture §4). Kept as a function so a unit test can
/// assert the exact text without creating a native menu.
fn header_text(applied: &str) -> String {
    format!("ZoneFlow — {applied}")
}

/// Static "Tools" submenu entries as `(MenuId, label)` pairs. The ids are
/// matched in `poll()` and must stay stable; keeping them as data lets a unit
/// test assert the submenu contents without creating native menu objects.
const TOOLS_ITEMS: &[(&str, &str)] = &[
    ("retile", "Re-tile now"),
    ("reload", "Reload config"),
    ("settings", "Settings…"),
];

/// Label for a profile menu item. The checkmark (set by the caller) marks
/// Applied; a `•` prefix marks Selected only when it differs from Applied so
/// the two dimensions remain independently visible (architecture §4).
fn profile_label(name: &str, applied: &str, selected: &str) -> String {
    if name == selected && name != applied {
        format!("• {name}")
    } else {
        name.to_string()
    }
}

/// Outcome of classifying one `(name, binding)` pair before registration:
/// either ready to register, or a published-failures entry (the exact
/// `"{name} ({binding})"` string the status bar / Hotkeys tab display).
/// Pure so every failure branch — unknown action name included — is
/// testable without a native hotkey manager (Task 4.3-B).
pub(crate) enum BindingClass {
    Register(Action, HotKey),
    Failure(String),
}

pub(crate) fn classify_binding(name: &str, binding: &str) -> BindingClass {
    let Some(action) = action_for_name(name) else {
        tracing::warn!("Unknown hotkey action '{}' in config; skipping", name);
        return BindingClass::Failure(format!("{name} ({binding})"));
    };
    match validate_binding(binding) {
        Ok(hk) => BindingClass::Register(action, hk),
        Err(e) => {
            tracing::warn!(
                "Invalid hotkey binding '{}' for '{}': {}; skipping",
                binding,
                name,
                e
            );
            BindingClass::Failure(format!("{name} ({binding})"))
        }
    }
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
        Some("Win+Up"),
        Action::Maximize,
    ),
    (
        "restore",
        "Restore window",
        Some("Win+Down"),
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

/// The full live binding map (F5): the global `cfg.hotkeys` plus one
/// `profile_switch:{name}` entry per profile with a non-empty hotkey.
/// This is the single builder every registration site uses (startup,
/// `HotkeysSet`, `HotkeysResume`, `SetProfileHotkey`, profile
/// rename/delete, reload) so profile hotkeys can never be dropped by a
/// global-only re-registration. Pure so the merge is unit-testable.
pub fn combined_bindings(cfg: &AppConfig) -> BTreeMap<String, String> {
    let mut map = cfg.hotkeys.clone();
    for (name, profile) in &cfg.profiles {
        if !profile.hotkey.trim().is_empty() {
            map.insert(format!("profile_switch:{name}"), profile.hotkey.clone());
        }
    }
    map
}

/// Normalise an AHK-style binding for `global-hotkey`'s parser.
///
/// `global-hotkey` accepts `Ctrl`, `Alt`, `Shift`, `Meta`/`Cmd`/`Super` and
/// key names such as `1`, `Left`, `Up`, `R`, but not `Win`. Map `Win`/`Windows`
/// to `Meta` so the config defaults (`"Win+Up"`, `"Win+Down"`) parse correctly.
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

/// Tray icon brand colours. These are the fixed app-icon identity (a raster
/// asset), not UI theme colours, so they are intentionally not sourced from the
/// web UI palette or config. Named constants keep the literals out of the
/// drawing loop.
const TRAY_BORDER_RGB: (u8, u8, u8) = (120, 180, 240);
const TRAY_FILL_RGB: (u8, u8, u8) = (31, 78, 121);

fn make_icon() -> Result<Icon, Box<dyn std::error::Error>> {
    let size = 32u32;
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let border = x < 2 || y < 2 || x >= size - 2 || y >= size - 2;
            let (r, g, b) = if border {
                TRAY_BORDER_RGB
            } else {
                TRAY_FILL_RGB
            };
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }
    Ok(Icon::from_rgba(rgba, size, size)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::default_hotkeys;

    #[test]
    fn all_default_bindings_have_actions_and_parse() {
        for (name, binding) in default_hotkeys() {
            assert!(action_for_name(&name).is_some(), "no action for '{}'", name);
            let normalized = normalize_binding(&binding);
            assert!(
                normalized.parse::<HotKey>().is_ok(),
                "binding '{}' (normalised '{}') for '{}' failed to parse",
                binding,
                normalized,
                name
            );
        }
    }

    #[test]
    fn win_is_normalised_to_meta() {
        assert_eq!(normalize_binding("Win+Up"), "Meta+Up");
        assert_eq!(normalize_binding("Ctrl+Shift+1"), "Ctrl+Shift+1");
    }

    #[test]
    fn canonical_binding_key_sorts_modifiers_and_folds_win_meta() {
        // N10: textual order must not hide a duplicate.
        assert_eq!(
            canonical_binding_key("Shift+Ctrl+1"),
            canonical_binding_key("Ctrl+Shift+1")
        );
        assert_eq!(canonical_binding_key("Shift+Ctrl+1"), "ctrl+shift+1");
        assert_eq!(
            canonical_binding_key("Win+Shift+Alt+Ctrl+F9"),
            "ctrl+alt+shift+meta+f9"
        );
        assert_eq!(
            canonical_binding_key("Meta+Up"),
            canonical_binding_key("Win+Up")
        );
        assert_eq!(canonical_binding_key("ctrl+shift+9"), "ctrl+shift+9");
        // Distinct combos stay distinct.
        assert_ne!(
            canonical_binding_key("Ctrl+Shift+1"),
            canonical_binding_key("Ctrl+Shift+2")
        );
        assert_ne!(
            canonical_binding_key("Ctrl+1"),
            canonical_binding_key("Ctrl+Shift+1")
        );
        assert_ne!(
            canonical_binding_key("Ctrl+Alt+Left"),
            canonical_binding_key("Ctrl+Alt+Right")
        );
    }

    #[test]
    fn validate_binding_accepts_valid_and_rejects_typos() {
        assert!(validate_binding("Ctrl+Shift+1").is_ok());
        assert!(
            validate_binding("Win+Up").is_ok(),
            "Win must normalise to Meta"
        );
        let err = validate_binding("Ctr+Shift+0").expect_err("typo must be rejected");
        assert!(
            err.contains("Ctr+Shift+0"),
            "error must name the bad binding: {err}"
        );
    }

    #[test]
    fn profile_label_marks_selected_only_when_different_from_applied() {
        assert_eq!(profile_label("Website", "Website", "Website"), "Website");
        assert_eq!(profile_label("Coding", "Website", "Coding"), "• Coding");
        assert_eq!(profile_label("Trading", "Website", "Coding"), "Trading");
    }

    #[test]
    fn header_text_shows_only_the_applied_profile() {
        assert_eq!(header_text("Website"), "ZoneFlow — Website");
        assert_eq!(header_text("Coding"), "ZoneFlow — Coding");
        // No "Applied:"/"Selected:" labels and no selected value leak into the
        // short header.
        let text = header_text("Website");
        assert!(!text.contains("Selected"));
        assert!(!text.contains("Applied"));
    }

    /// Task 4.3-B (#44a): an unknown action name must land in the same
    /// published-failures list as parse/conflict failures, in the same
    /// `"{name} ({binding})"` format — not be silently skipped.
    #[test]
    fn unknown_hotkey_action_name_classifies_as_failure_entry() {
        match classify_binding("bogus_action", "Ctrl+Q") {
            BindingClass::Failure(entry) => assert_eq!(entry, "bogus_action (Ctrl+Q)"),
            BindingClass::Register(..) => panic!("unknown name must not register"),
        }
        // Known name + unparseable binding: same entry shape.
        match classify_binding("maximize", "Ctr+Q") {
            BindingClass::Failure(entry) => assert_eq!(entry, "maximize (Ctr+Q)"),
            BindingClass::Register(..) => panic!("bad binding must not register"),
        }
        // Known name + valid binding registers.
        assert!(matches!(
            classify_binding("maximize", "Ctrl+Q"),
            BindingClass::Register(Action::Maximize, _)
        ));
    }

    /// Task 5.9 (#54): registry defaults are byte-for-byte the previous
    /// 17-entry default map (config compatibility), and every entry
    /// with a default binding classifies Register with its action.
    #[test]
    fn registry_defaults_match_previous_map_and_classify() {
        let mut expected: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        for i in 1..=9 {
            expected.insert(format!("profile_{i}"), format!("Ctrl+Shift+{i}"));
        }
        expected.insert("clear_layout".into(), "Ctrl+Shift+0".into());
        expected.insert("move_left".into(), "Ctrl+Alt+Left".into());
        expected.insert("move_right".into(), "Ctrl+Alt+Right".into());
        expected.insert("move_up".into(), "Ctrl+Alt+Up".into());
        expected.insert("move_down".into(), "Ctrl+Alt+Down".into());
        expected.insert("maximize".into(), "Win+Up".into());
        expected.insert("restore".into(), "Win+Down".into());
        expected.insert("reload".into(), "Ctrl+Alt+R".into());
        // F3: zone-cycle defaults join the map (additive).
        expected.insert("next_in_zone".into(), "Ctrl+Alt+PageDown".into());
        expected.insert("prev_in_zone".into(), "Ctrl+Alt+PageUp".into());
        assert_eq!(default_hotkeys(), expected);

        for def in hotkey_defs(9) {
            assert_eq!(
                action_for_name(&def.name).map(|a| format!("{a:?}")),
                Some(format!("{:?}", def.action)),
                "registry action mismatch for {}",
                def.name
            );
            if let Some(binding) = &def.default_binding {
                assert!(
                    matches!(
                        classify_binding(&def.name, binding),
                        BindingClass::Register(..)
                    ),
                    "default binding for {} must classify Register",
                    def.name
                );
            }
        }
    }

    /// Task 5.9 (#54): newly bindable actions classify Register, and
    /// profile slots extend past 9 (worker bounds-checks at press).
    #[test]
    fn new_actions_and_extended_profile_slots_classify() {
        for (name, expected) in [
            ("exit", "Exit"),
            ("show_settings", "ShowSettings"),
            ("open_editor", "OpenEditor"),
            ("toggle_layout", "ToggleEnabled"),
        ] {
            match classify_binding(name, "Ctrl+Q") {
                BindingClass::Register(action, _) => {
                    assert_eq!(format!("{action:?}"), expected, "{name}")
                }
                BindingClass::Failure(entry) => panic!("{name} must register, got {entry}"),
            }
        }
        assert!(matches!(
            classify_binding("profile_10", "Ctrl+Shift+0"),
            BindingClass::Register(Action::LaunchApp(9), _)
        ));
        assert!(matches!(
            classify_binding("profile_999", "Ctrl+Shift+0"),
            BindingClass::Register(Action::LaunchApp(998), _)
        ));
        assert!(matches!(
            classify_binding("profile_0", "Ctrl+Shift+0"),
            BindingClass::Failure(_)
        ));
        // Dynamic defs: profile_10+ exist with no default binding.
        let defs = hotkey_defs(12);
        let p10 = defs
            .iter()
            .find(|d| d.name == "profile_10")
            .expect("profile_10 def");
        assert!(p10.default_binding.is_none());
        assert!(defs.iter().any(|d| d.name == "exit"));
    }

    /// F2/F3: `StartupAutoApply` is never bindable (no registry entry, no
    /// name mapping), while the zone-cycle actions classify and carry
    /// their fixed defaults.
    #[test]
    fn startup_auto_apply_is_never_bindable_and_zone_cycle_classifies() {
        assert!(action_for_name("startup_auto_apply").is_none());
        assert!(hotkey_defs(9)
            .iter()
            .all(|d| !matches!(d.action, Action::StartupAutoApply)));
        assert!(matches!(
            classify_binding("next_in_zone", "Ctrl+Alt+PageDown"),
            BindingClass::Register(Action::CycleWindowInZone(1), _)
        ));
        assert!(matches!(
            classify_binding("prev_in_zone", "Ctrl+Alt+PageUp"),
            BindingClass::Register(Action::CycleWindowInZone(-1), _)
        ));
        let defs = hotkey_defs(9);
        let next = defs
            .iter()
            .find(|d| d.name == "next_in_zone")
            .expect("next def");
        assert_eq!(next.default_binding.as_deref(), Some("Ctrl+Alt+PageDown"));
        let prev = defs
            .iter()
            .find(|d| d.name == "prev_in_zone")
            .expect("prev def");
        assert_eq!(prev.default_binding.as_deref(), Some("Ctrl+Alt+PageUp"));
    }

    #[test]
    fn combined_bindings_includes_profile_hotkeys_and_skips_empty() {
        let mut cfg = crate::config::default_config();
        // No profile hotkeys yet: combined map is exactly the global map.
        assert_eq!(combined_bindings(&cfg), cfg.hotkeys);
        cfg.profiles.get_mut("Coding").unwrap().hotkey = "Ctrl+Alt+F9".into();
        cfg.profiles.get_mut("Trading").unwrap().hotkey = "  ".into();
        let combined = combined_bindings(&cfg);
        assert_eq!(
            combined.get("profile_switch:Coding").map(String::as_str),
            Some("Ctrl+Alt+F9")
        );
        assert!(
            !combined.contains_key("profile_switch:Trading"),
            "whitespace-only hotkey must be skipped"
        );
        assert!(
            !combined.contains_key("profile_switch:Website"),
            "empty hotkey must be skipped"
        );
        // Global entries are untouched, and profile_N launch slots are
        // not profile-switch entries.
        assert_eq!(
            combined.get("profile_1").map(String::as_str),
            cfg.hotkeys.get("profile_1").map(String::as_str)
        );
        assert!(!combined.contains_key("profile_switch:1"));
    }

    #[test]
    fn profile_switch_prefix_classifies_as_profile_apply() {
        assert!(matches!(
            action_for_name("profile_switch:Coding"),
            Some(Action::ProfileApply(ref n)) if n == "Coding"
        ));
        assert!(matches!(
            classify_binding("profile_switch:Coding", "Ctrl+Alt+F9"),
            BindingClass::Register(Action::ProfileApply(ref n), _) if n == "Coding"
        ));
        // Invalid grammar still fails soft with the published entry shape.
        assert!(matches!(
            classify_binding("profile_switch:Coding", "Ctr+F9"),
            BindingClass::Failure(ref e) if e == "profile_switch:Coding (Ctr+F9)"
        ));
        // Empty profile name is not a valid action.
        assert!(action_for_name("profile_switch:").is_none());
        assert!(matches!(
            classify_binding("profile_switch:", "Ctrl+F9"),
            BindingClass::Failure(_)
        ));
        // profile_N launch slots are unaffected by the new prefix.
        assert!(matches!(
            action_for_name("profile_2"),
            Some(Action::LaunchApp(1))
        ));
    }

    /// Defect 1: global-hotkey 0.11 emits Pressed AND Released per press;
    /// only Pressed may map to an action (Released double-fired every
    /// hotkey, e.g. cycle-in-zone netting to zero).
    #[test]
    fn hotkey_event_only_pressed_maps_to_action() {
        let mut map: HashMap<u32, Action> = HashMap::new();
        map.insert(7, Action::CycleWindowInZone(1));
        assert!(matches!(
            action_for_event(HotKeyState::Pressed, 7, &map),
            Some(Action::CycleWindowInZone(1))
        ));
        assert!(action_for_event(HotKeyState::Released, 7, &map).is_none());
        assert!(action_for_event(HotKeyState::Pressed, 99, &map).is_none());
        assert!(action_for_event(HotKeyState::Released, 99, &map).is_none());
        assert!(action_for_event(HotKeyState::Pressed, 7, &HashMap::new()).is_none());
    }

    #[test]
    fn tools_submenu_preserves_all_action_ids_and_labels() {
        assert_eq!(
            TOOLS_ITEMS,
            &[
                ("retile", "Re-tile now"),
                ("reload", "Reload config"),
                ("settings", "Settings…"),
            ]
        );
        // Every Tools id must be one that `poll()` maps to an action.
        for (id, _) in TOOLS_ITEMS {
            assert!(
                matches!(*id, "retile" | "reload" | "settings"),
                "unexpected Tools menu id: {id}"
            );
        }
    }
}
