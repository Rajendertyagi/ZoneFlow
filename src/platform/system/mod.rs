use crate::core::config::AppConfig;
use crate::core::contracts::commands::TrayMenuState;
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use std::collections::{BTreeMap, HashMap, HashSet};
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

pub(crate) use crate::core::contracts::hotkeys::action_for_name;
#[cfg(test)]
use crate::core::contracts::hotkeys::{canonical_binding_key, normalize_binding};
pub use crate::core::contracts::hotkeys::{hotkey_defs, validate_binding, Action, HotkeyDef};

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
    /// Dynamic Docks submenu (`dock_toggle_all` + per-slot `dock:<id>` check items).
    docks_submenu: Option<Submenu>,
    dock_toggle_all_item: Option<CheckMenuItem>,
    dock_slot_items: Vec<CheckMenuItem>,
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

        // Dynamic Docks submenu. Stable IDs (`dock_toggle_all` and `dock:<slot_id>`)
        // are matched by exact ID / prefix in `poll()` — never by display label.
        let docks_submenu = Submenu::new("Docks", true);
        let dock_toggle_all_item = CheckMenuItem::with_id(
            MenuId::new("dock_toggle_all"),
            "Enable Docking",
            true,
            cfg.dock.enabled,
            None,
        );
        docks_submenu.append(&dock_toggle_all_item)?;
        docks_submenu.append(&PredefinedMenuItem::separator())?;
        let mut dock_slot_items = Vec::new();
        for slot in &cfg.dock.slots {
            let item = CheckMenuItem::with_id(
                MenuId::new(format!("dock:{}", slot.id)),
                dock_slot_tray_label(&slot.name, &slot.id, None),
                true,
                slot.enabled,
                None,
            );
            docks_submenu.append(&item)?;
            dock_slot_items.push(item);
        }
        menu.append(&docks_submenu)?;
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
        if let Err(e) = crate::platform::autostart::set_auto_start(cfg.auto_start) {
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
            docks_submenu: Some(docks_submenu),
            dock_toggle_all_item: Some(dock_toggle_all_item),
            dock_slot_items,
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
            if let Some(slot_id) = id.strip_prefix("dock:") {
                if !slot_id.is_empty() {
                    actions.push(Action::DockToggleSlot(slot_id.to_string()));
                }
                continue;
            }
            match id {
                "toggle_enabled" => actions.push(Action::ToggleEnabled),
                "dock_toggle_all" => actions.push(Action::DockToggleAll),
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
    pub fn rebuild_profiles(&mut self, state: &TrayMenuState) {
        if let Some(header) = self.header_item.as_ref() {
            header.set_text(header_text(&state.applied));
        }
        if let Some(submenu) = self.profiles_submenu.as_ref() {
            for item in self.profile_items.drain(..) {
                if let Err(e) = submenu.remove(&item) {
                    tracing::debug!(error = %e, "failed to remove old profile menu item");
                }
            }
            for name in &state.profiles {
                let is_applied = name == &state.applied;
                let label = profile_label(name, &state.applied, &state.selected);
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
        if let Some(toggle_all) = self.dock_toggle_all_item.as_ref() {
            toggle_all.set_checked(state.dock_enabled);
        }
        if let Some(docks_submenu) = self.docks_submenu.as_ref() {
            for item in self.dock_slot_items.drain(..) {
                if let Err(e) = docks_submenu.remove(&item) {
                    tracing::debug!(error = %e, "failed to remove old dock menu item");
                }
            }
            for slot in &state.dock_slots {
                let label = dock_slot_tray_label(&slot.name, &slot.id, Some(&slot.status_label));
                let item = CheckMenuItem::with_id(
                    MenuId::new(format!("dock:{}", slot.id)),
                    label,
                    true,
                    slot.enabled,
                    None,
                );
                if let Err(e) = docks_submenu.append(&item) {
                    tracing::warn!(error = %e, "failed to append dock menu item");
                    continue;
                }
                self.dock_slot_items.push(item);
            }
        }
        // Full-state refresh: keep the D4 toggle label in sync even when a
        // producer sends only RebuildMenu (no separate SetToggleLabel).
        self.set_toggle_label(state.enabled);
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

/// The full live binding map (F5): the global `cfg.hotkeys` plus one
/// `profile_switch:{name}` entry per profile with a non-empty hotkey.
/// This is the single builder every registration site uses (startup,
/// `HotkeysSet`, `HotkeysResume`, `SetProfileHotkey`, profile
/// rename/delete, reload) so profile hotkeys can never be dropped by a
/// global-only re-registration. Pure so the merge is unit-testable.
/// Display label for a Docks submenu item. Falls back to `slot_id` when the
/// user-facing name is empty, and appends a compact status tag when provided.
pub(crate) fn dock_slot_tray_label(name: &str, slot_id: &str, status: Option<&str>) -> String {
    let base = if name.trim().is_empty() {
        slot_id
    } else {
        name.trim()
    };
    match status {
        Some(s) if !s.is_empty() => format!("{base} ({s})"),
        _ => base.to_string(),
    }
}

/// The full live binding map (F5 + Dock): the global `cfg.hotkeys` (filtering
/// `dock_toggle:<slot_id>` entries strictly to `allowed_dock_slot_ids`) plus
/// one `profile_switch:{name}` entry per profile with a non-empty hotkey.
///
/// Anchoring `dock_toggle:<slot_id>` to Saved/Applied slot IDs ensures unsaved
/// Draft slot additions/deletions never alter live OS hotkey registrations or
/// leave orphaned bindings registered.
pub fn combined_bindings_with_allowed_dock_slots(
    cfg: &AppConfig,
    allowed_dock_slot_ids: &HashSet<String>,
) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for (name, binding) in &cfg.hotkeys {
        if let Some(slot_id) = name.strip_prefix("dock_toggle:") {
            if !allowed_dock_slot_ids.contains(slot_id) {
                continue;
            }
        }
        map.insert(name.clone(), binding.clone());
    }
    for (name, profile) in &cfg.profiles {
        if !profile.hotkey.trim().is_empty() {
            map.insert(format!("profile_switch:{name}"), profile.hotkey.clone());
        }
    }
    map
}

/// Convenience builder for startup / tests where `cfg.dock.slots` is already
/// the authoritative Saved/Applied slot list.
pub fn combined_bindings(cfg: &AppConfig) -> BTreeMap<String, String> {
    let allowed: HashSet<String> = cfg.dock.slots.iter().map(|s| s.id.clone()).collect();
    combined_bindings_with_allowed_dock_slots(cfg, &allowed)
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
mod tests;
