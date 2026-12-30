use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{OnceLock, RwLock};

/// Current on-disk schema version. Bump when the structure changes incompatibly.
pub const SCHEMA_VERSION: u32 = 4;

/// Clamp a per-zone gap (pixels) to the advertised 0..=20 range. The single
/// authoritative clamp used by migration, validation, and every worker
/// handler that accepts a gap.
pub fn clamp_gap(gap: i32) -> i32 {
    gap.clamp(0, 20)
}

fn zero() -> u32 {
    0
}

/* ---- Defaults for the domain tunables (§2.2) ---- */

fn default_snap_points() -> Vec<f32> {
    vec![25.0, 50.0, 75.0]
}

fn default_resolutions() -> Vec<ResolutionPreset> {
    vec![
        ResolutionPreset {
            label: "3840 x 2160 - 4K".into(),
            width: 3840,
            work_height: 2112,
        },
        ResolutionPreset {
            label: "2560 x 1440 - QHD".into(),
            width: 2560,
            work_height: 1392,
        },
        ResolutionPreset {
            label: "1920 x 1080 - FHD".into(),
            width: 1920,
            work_height: 1032,
        },
    ]
}

fn default_app_list_cap() -> usize {
    200
}

fn default_running_apps_ttl_secs() -> u64 {
    2
}

fn default_taskbar_h() -> f32 {
    16.0
}

fn default_stage_lower_h() -> f32 {
    200.0
}

/// Launcher consoles are visible by default so the user can see the BAT run.
/// Old configs without the field get `true` via serde's default attribute.
pub(crate) fn default_launcher_show_console() -> bool {
    true
}

/// Unsnap size restore is on by default (F4): old configs without the field
/// get `true` via serde's default attribute.
pub(crate) fn default_true() -> bool {
    true
}

/* ============================ Enums ============================ */

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LaunchMode {
    #[default]
    Launch,
    Attach,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabBehavior {
    #[default]
    FocusOrNew,
    ReuseBlank,
    Ignore,
}

/// Modifier key that arms drag-snap (F1). `Ctrl` reproduces the historical
/// behaviour exactly; `Shift`/`Alt` are alternatives for users whose apps
/// intercept Ctrl+drag.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DragSnapModifier {
    #[default]
    Ctrl,
    Shift,
    Alt,
}

impl DragSnapModifier {
    /// Wire name used by `SettingsDto` (snake_case, matching serde).
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::Ctrl => "ctrl",
            Self::Shift => "shift",
            Self::Alt => "alt",
        }
    }

    /// Parse a wire name; unknown values fall back to `Ctrl` (today's
    /// behaviour) so a crafted DTO can never arm an unexpected key.
    pub fn from_wire_name(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "shift" => Self::Shift,
            "alt" => Self::Alt,
            _ => Self::Ctrl,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloseAction {
    #[default]
    Ask,
    Minimize,
    Exit,
}

/* ============================ Zone ============================ */

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Zone {
    pub id: i32,
    pub label: String,
    pub exe: String,
    /// Full path to the executable (for matchType: path parity with the AHK script).
    /// When `launcher_path` is set this is ONLY a window-identification override —
    /// it is never launched instead of the script.
    pub path: String,
    /// Optional `.bat`/`.cmd` script executed via `cmd.exe /c` instead of the
    /// executable. Empty means the legacy EXE launch behavior is unchanged.
    #[serde(default)]
    pub launcher_path: String,
    /// Whether the console stays visible while the launcher script runs.
    /// Defaults to `true`; has no effect on EXE launches.
    #[serde(default = "default_launcher_show_console")]
    pub launcher_show_console: bool,
    pub launch_mode: LaunchMode,
    pub title_match: String,
    pub url: String,
    pub tab_behavior: TabBehavior,
    pub macro_enabled: bool,
    pub trigger_title: String,
    /// Keystrokes sent when the zone is triggered. Never store human-readable
    /// annotations here — they would be typed as keys. Use [`Zone::notes`].
    pub macro_text: String,
    /// Free-form, non-executable notes (e.g. merged-app bookkeeping). Unlike
    /// `macro_text`, this is never interpreted as keystrokes.
    #[serde(default)]
    pub notes: String,
    pub key_delay: u32,
    /// Per-zone gap in pixels (0..=20). Missing in pre-v2 configs — defaults
    /// to 0 via serde; `migrate()` fills it from the legacy global gap.
    #[serde(default)]
    pub gap: i32,
    /// Normalized rectangle in percent (0..100) of the work area.
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}
impl Default for Zone {
    fn default() -> Self {
        Self {
            id: 0,
            label: String::new(),
            exe: String::new(),
            path: String::new(),
            launcher_path: String::new(),
            launcher_show_console: default_launcher_show_console(),
            launch_mode: LaunchMode::default(),
            title_match: String::new(),
            url: String::new(),
            tab_behavior: TabBehavior::default(),
            macro_enabled: false,
            trigger_title: String::new(),
            macro_text: String::new(),
            notes: String::new(),
            key_delay: 80,
            gap: 0,
            x: 0.0,
            y: 0.0,
            w: 100.0,
            h: 100.0,
        }
    }
}
impl Zone {
    #[allow(dead_code)] // used by unit tests
    pub fn new(id: i32, label: &str, exe: &str, x: f32, y: f32, w: f32, h: f32) -> Self {
        Self {
            id,
            label: label.into(),
            exe: exe.into(),
            gap: 0,
            x,
            y,
            w,
            h,
            ..Self::default()
        }
    }
}

/* ============================ Profile ============================ */

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Profile {
    pub name: String,
    pub hotkey: String,
    pub zones: Vec<Zone>,
}

/* ============================ Resolution presets ============================ */

/// A resolution preset retained for config compatibility. There is currently
/// no resolution selector in the UI, so these values are not consumed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolutionPreset {
    /// Label for the preset (retained for config compatibility).
    pub label: String,
    /// Screen width in pixels (retained for config compatibility).
    pub width: u32,
    /// Work-area height in pixels (retained for config compatibility).
    pub work_height: u32,
}

/* ============================ Settings (all tunables) ============================ */

/// Every tunable from the plan (§2.2). All values are defaults stored in config,
/// never literals in code. Kept in a separate struct so the top-level fields that
/// the engine and API already use (gap, close_action, auto_start) stay compatible.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub snap_points: Vec<f32>,
    pub grid_cols: u32,
    pub grid_rows: u32,
    pub min_zone_pct: f32,
    /// Retained for config compatibility; currently unused (no UI control or
    /// consumer). Kept so older config files still load without data loss.
    pub resize_step_pct: f32,
    pub boundary_tolerance_pct: f32,
    pub undo_depth: usize,
    /// Retained for config compatibility; currently unused (no display-change
    /// detection in this package). Kept so older config files still load.
    pub display_debounce_ms: u64,
    pub overlay_inactive_alpha: u8,
    pub overlay_active_alpha: u8,
    pub dwm_snap_retries: u32,
    pub min_window_px: i32,
    pub zone_tints: Vec<String>,
    /// Retained for config compatibility; currently unused (no consumer). The
    /// Settings view no longer presents a toggle for it.
    #[serde(default)]
    pub auto_launch_on_startup: bool,
    /// Modifier that arms drag-snap (F1). Defaults to Ctrl — the historical
    /// behaviour — so old configs load unchanged.
    #[serde(default)]
    pub drag_snap_modifier: DragSnapModifier,
    /// When true, pressing the right mouse button during a left-button drag
    /// toggles snapping on/off (F1). Default false.
    #[serde(default)]
    pub drag_snap_right_click: bool,
    /// When true, zones appear on every drag and holding the drag-snap
    /// modifier disables snapping instead (F1). Default false.
    #[serde(default)]
    pub drag_snap_always: bool,
    /// When true, dropping a snapped window outside every zone (or pressing
    /// Win+Down on a snapped, non-maximized window) restores the window size
    /// it had before it was first snapped (F4). Default true.
    #[serde(default = "default_true")]
    pub restore_unsnap_size: bool,
    /// When true, newly opened windows whose executable is assigned to a
    /// zone in the applied profile are automatically snapped into that
    /// zone (F7, Pass 3). Default false (opt-in).
    #[serde(default)]
    pub auto_snap_new_windows: bool,
    /// When true, a newly opened window with no assignment in the applied
    /// profile is snapped into the last zone(s) that app was snapped into
    /// (per-profile memory in `last_zones.json`). Effective only together
    /// with `auto_snap_new_windows`. Default false (FancyZones parity).
    #[serde(default)]
    pub last_known_zone_snap: bool,
    /// When true, after a drag-snap the remaining empty zones offer the
    /// other open windows via live DWM thumbnails (snap assist). Default
    /// true (Windows parity).
    #[serde(default = "default_true")]
    pub snap_assist: bool,
    /// When true, the window being dragged (once the drag gesture begins)
    /// is made translucent (alpha 160) for the duration of the drag and
    /// restored afterwards. Default false (opt-in).
    #[serde(default)]
    pub drag_transparent_window: bool,
    /// Retained for config compatibility; currently unused (no resolution
    /// selector in the UI). Kept so older config files still load unchanged.
    #[serde(default = "default_resolutions")]
    pub resolutions: Vec<ResolutionPreset>,
    /// Maximum number of installed apps shown in the library / picker.
    #[serde(default = "default_app_list_cap")]
    pub app_list_cap: usize,
    /// Seconds a running-app enumeration stays fresh before it is re-run.
    #[serde(default = "default_running_apps_ttl_secs")]
    pub running_apps_ttl_secs: u64,
    /// Retained for config compatibility; currently unused (no consumer).
    #[serde(default = "default_taskbar_h")]
    pub taskbar_h: f32,
    /// Retained for config compatibility; currently unused (no consumer).
    #[serde(default = "default_stage_lower_h")]
    pub stage_lower_h: f32,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            snap_points: default_snap_points(),
            grid_cols: 12,
            grid_rows: 8,
            min_zone_pct: 15.0,
            resize_step_pct: 1.0,
            boundary_tolerance_pct: 1.5,
            undo_depth: 60,
            display_debounce_ms: 200,
            overlay_inactive_alpha: 200,
            overlay_active_alpha: 255,
            dwm_snap_retries: 2,
            min_window_px: 150,
            auto_launch_on_startup: false,
            drag_snap_modifier: DragSnapModifier::default(),
            drag_snap_right_click: false,
            drag_snap_always: false,
            restore_unsnap_size: true,
            auto_snap_new_windows: false,
            last_known_zone_snap: false,
            snap_assist: true,
            drag_transparent_window: false,
            resolutions: default_resolutions(),
            app_list_cap: default_app_list_cap(),
            running_apps_ttl_secs: default_running_apps_ttl_secs(),
            taskbar_h: default_taskbar_h(),
            stage_lower_h: default_stage_lower_h(),
            zone_tints: vec![
                "#F5B544".into(),
                "#6EA8FE".into(),
                "#5BD6A0".into(),
                "#C792EA".into(),
                "#FF8A65".into(),
                "#4DD0E1".into(),
            ],
        }
    }
}

/// Clamp a float to `lo..=hi`, substituting `default` for NaN/infinity so a
/// corrupt value can never poison the editor. `f32::clamp` panics on a NaN
/// input, so the finite check must come first.
fn clamp_f32(v: f32, lo: f32, hi: f32, default: f32) -> f32 {
    if v.is_finite() {
        v.clamp(lo, hi)
    } else {
        default
    }
}

impl Settings {
    /// Clamp every numeric tunable to the range the Settings UI advertises.
    ///
    /// The loopback API is unauthenticated, so HTML `min`/`max` attributes are
    /// not a security boundary: a crafted PUT can carry any value. This is the
    /// authoritative repair point, applied on config load and on every settings
    /// write. Values already in range are left untouched (no data loss).
    pub fn validate(&mut self) {
        self.grid_cols = self.grid_cols.clamp(1, 24);
        self.grid_rows = self.grid_rows.clamp(1, 24);
        self.min_zone_pct = clamp_f32(self.min_zone_pct, 1.0, 50.0, 15.0);
        self.boundary_tolerance_pct = clamp_f32(self.boundary_tolerance_pct, 0.0, 10.0, 1.5);
        self.undo_depth = self.undo_depth.clamp(1, 200);
        // `u8` is inherently 0..255 — the UI's alpha range needs no clamping.
        self.display_debounce_ms = self.display_debounce_ms.clamp(0, 5000);
        self.dwm_snap_retries = self.dwm_snap_retries.clamp(0, 20);
        self.min_window_px = self.min_window_px.clamp(0, 500);
        self.app_list_cap = self.app_list_cap.clamp(10, 2000);
        self.running_apps_ttl_secs = self.running_apps_ttl_secs.clamp(0, 600);
        self.resize_step_pct = clamp_f32(self.resize_step_pct, 0.5, 25.0, 1.0);
        self.taskbar_h = clamp_f32(self.taskbar_h, 0.0, 200.0, 16.0);
        self.stage_lower_h = clamp_f32(self.stage_lower_h, 0.0, 200.0, 200.0);

        // Keep only finite snap points inside 0..100. An empty result would
        // leave the editor with no guides at all, so restore the sane default.
        self.snap_points
            .retain(|p| p.is_finite() && (0.0..=100.0).contains(p));
        if self.snap_points.is_empty() {
            self.snap_points = default_snap_points();
        }
        // `zone_tints` is a free-form list of CSS colors; keep it as-is.
    }
}

/* ---- Settings snapshot for free functions without a UI instance ------ */

/// Snapshot of the settings for free helpers (app enumeration). Wrapped in an
/// RwLock so it can be refreshed on load/save;
/// the outer OnceLock only guards one-time allocation of the lock itself.
static LOADED_SETTINGS: OnceLock<RwLock<Settings>> = OnceLock::new();

fn settings_cell() -> &'static RwLock<Settings> {
    LOADED_SETTINGS.get_or_init(|| RwLock::new(Settings::default()))
}

/// Refresh the snapshot from a config's settings. Called after load and save
/// so runtime setting edits propagate (fixes bug B7).
pub fn refresh_loaded_settings(settings: &Settings) {
    match settings_cell().write() {
        Ok(mut guard) => *guard = settings.clone(),
        Err(e) => tracing::warn!(error = %e, "settings snapshot lock poisoned; refresh skipped"),
    }
}

/// Serializes tests that read or write the process-global loaded-settings
/// snapshot. Worker handlers refresh it on SettingsSet/Apply/Undo/Redo/
/// Revert/save, so any test exercising those paths (or asserting on
/// `loaded_settings()`) must hold this lock for its whole body — otherwise
/// parallel tests clobber each other's snapshot mid-assert.
#[cfg(test)]
pub(crate) static LOADED_SETTINGS_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Current settings snapshot (owned clone).
pub fn loaded_settings() -> Settings {
    settings_cell()
        .read()
        .map(|g| g.clone())
        .unwrap_or_else(|_| Settings::default())
}

/* ============================ AppConfig ============================ */

/// A user-added portable/standalone executable (Task F9): shown in
/// the library's Installed list alongside enumerated apps.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomApp {
    pub name: String,
    pub path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Missing in v0 configs — defaults to 0 so `migrate()` can detect and upgrade them.
    #[serde(default = "zero")]
    pub schema_version: u32,
    pub profiles: BTreeMap<String, Profile>,
    pub active_profile: String,
    /// Deprecated: retained only as the serde migration source for the
    /// pre-v2 global gap. Placement ignores it after migration (per-zone
    /// `Zone::gap` is authoritative); kept so old configs load and the
    /// dirty-sentinel tests that mutate it still compile.
    pub gap: i32,
    pub close_action: CloseAction,
    pub auto_start: bool,
    /// Global hotkey bindings (action name -> binding string). Defaults mirror the AHK script (§2c).
    pub hotkeys: BTreeMap<String, String>,
    /// In-app keyboard shortcuts (action name -> GPUI keystroke strings,
    /// e.g. "ctrl-z"). Additive field (Task 5.10): old configs without
    /// it deserialize to `default_app_shortcuts()` via serde default —
    /// no schema bump needed (same precedent as other additive fields).
    #[serde(default = "default_app_shortcuts")]
    pub app_shortcuts: BTreeMap<String, Vec<String>>,
    /// User-added portable/standalone executables shown in the
    /// library's Installed list (Task F9). Additive field: old
    /// configs without it deserialize to empty — no schema bump.
    #[serde(default)]
    pub custom_apps: Vec<CustomApp>,
    pub settings: Settings,
    /// Stage 1 screen-edge dock configuration (schema v3). Defaults to
    /// `enabled: false` with zero slots so upgrading from v2 preserves exact
    /// no-dock behavior.
    #[serde(default)]
    pub dock: super::dock::DockConfig,
    /// Set when the on-disk config had `schema_version > SCHEMA_VERSION`.
    /// Never serialized; causes `save_config_to` to refuse destructive overwrites.
    #[serde(skip)]
    pub future_schema_readonly: bool,
    /// Panic-free fallback for `active()` when the invariant is temporarily broken.
    /// Never serialized; `validate()` repairs the real map on load.
    #[serde(skip)]
    fallback: Profile,
}
impl Default for AppConfig {
    fn default() -> Self {
        let mut profiles = BTreeMap::new();
        for name in ["Website", "Coding", "Trading"] {
            profiles.insert(
                name.into(),
                Profile {
                    name: name.into(),
                    hotkey: String::new(),
                    zones: Vec::new(),
                },
            );
        }
        Self {
            schema_version: SCHEMA_VERSION,
            profiles,
            active_profile: "Website".into(),
            gap: 8,
            close_action: CloseAction::Ask,
            auto_start: false,
            hotkeys: default_hotkeys(),
            app_shortcuts: default_app_shortcuts(),
            custom_apps: Vec::new(),
            settings: Settings::default(),
            dock: super::dock::DockConfig::default(),
            future_schema_readonly: false,
            fallback: Profile::default(),
        }
    }
}

/// New installs start with empty starter profiles — no hardcoded apps, URLs or titles.
pub fn default_config() -> AppConfig {
    AppConfig::default()
}

/// Default global hotkey bindings, mirroring the original AHK script
/// (§2c). Derived from the system.rs action registry (Task 5.9) so
/// the defaults list exists exactly once; entries without a default
/// binding (exit, show_settings, …) are omitted (unbound).
pub fn default_hotkeys() -> BTreeMap<String, String> {
    crate::core::contracts::hotkeys::hotkey_defs(9)
        .into_iter()
        .filter_map(|def| def.default_binding.map(|b| (def.name, b)))
        .collect()
}

/// Default in-app shortcuts (Task 5.10): the bindings previously
/// hardcoded in `gui::bind_editor_keys`. One action may have several
/// keystrokes (redo, delete_zone). Contexts are NOT stored here —
/// they are fixed per action in the GUI binding layer.
pub fn default_app_shortcuts() -> BTreeMap<String, Vec<String>> {
    let mut m: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut insert = |name: &str, keys: &[&str]| {
        m.insert(
            name.to_string(),
            keys.iter().map(|s| s.to_string()).collect(),
        );
    };
    insert("undo", &["ctrl-z"]);
    insert("redo", &["ctrl-shift-z", "ctrl-y"]);
    insert("save", &["ctrl-s"]);
    insert("delete_zone", &["backspace", "delete"]);
    insert("nudge_left", &["left"]);
    insert("nudge_right", &["right"]);
    insert("nudge_up", &["up"]);
    insert("nudge_down", &["down"]);
    insert("resize_left", &["shift-left"]);
    insert("resize_right", &["shift-right"]);
    insert("resize_up", &["shift-up"]);
    insert("resize_down", &["shift-down"]);
    m
}

/// Minimal GPUI-keystroke grammar check for in-app shortcuts
/// (Task 5.10): `-`-separated tokens, all but the last must be known
/// modifiers (ctrl/alt/shift/cmd/super/meta/control), last (the key)
/// non-empty. Mirrors the token rules of GPUI's `Keystroke::parse`
/// without depending on gpui in the config layer.
pub fn validate_app_shortstroke(s: &str) -> bool {
    let s = s.trim();
    if s.is_empty() {
        return false;
    }
    let parts: Vec<&str> = s.split('-').collect();
    let (mods, key) = parts.split_at(parts.len() - 1);
    if key[0].trim().is_empty() {
        return false;
    }
    mods.iter().all(|m| {
        matches!(
            m.trim().to_ascii_lowercase().as_str(),
            "ctrl" | "control" | "alt" | "shift" | "cmd" | "super" | "meta"
        )
    })
}

/* ============================ AppConfig helpers ============================ */

impl AppConfig {
    /// Repair invariants after load: at least one profile, valid active key.
    pub fn validate(&mut self) {
        if self.profiles.is_empty() {
            self.profiles.insert(
                "Website".into(),
                Profile {
                    name: "Website".into(),
                    hotkey: String::new(),
                    zones: Vec::new(),
                },
            );
        }
        if !self.profiles.contains_key(&self.active_profile) {
            self.active_profile = self
                .profiles
                .keys()
                .next()
                .cloned()
                .unwrap_or_else(|| "Website".into());
        }
        // Repair corrupt/out-of-range tunables on load (via `migrate`) as well
        // as on any other validation pass. Idempotent for already-valid values.
        self.gap = clamp_gap(self.gap);
        for profile in self.profiles.values_mut() {
            for zone in &mut profile.zones {
                zone.gap = clamp_gap(zone.gap);
            }
        }
        self.settings.validate();
        self.dock.validate();
    }

    /// Panic-free: falls back to an in-memory empty profile if the invariant is broken.
    pub fn active(&self) -> &Profile {
        self.profiles
            .get(&self.active_profile)
            .unwrap_or(&self.fallback)
    }

    /// Panic-free: self-heals by inserting a profile if the active key is missing.
    pub fn active_mut(&mut self) -> &mut Profile {
        let name = self.active_profile.clone();
        self.profiles.entry(name).or_insert_with(|| Profile {
            name: self.active_profile.clone(),
            hotkey: String::new(),
            zones: Vec::new(),
        })
    }
}
