//! Pure shared data-transfer structs (Layer 1).
//!
//! Kept in `contracts` so `ui_core`, `native_loop`, `api`, and `gui` share
//! wire/UI shapes without upward imports into `api/`.

use crate::core::config::{LaunchMode, Settings, TabBehavior, Zone};
use serde::{Deserialize, Serialize};

/* ------------------------------- geometry -------------------------------- */

/// Wire form of `engine_core::Rect` (screen pixels).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RectDto {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl From<&crate::core::engine_core::Rect> for RectDto {
    fn from(r: &crate::core::engine_core::Rect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        }
    }
}

/* --------------------------------- zone ---------------------------------- */

/// Wire form of a zone. Mirrors every persisted field so the inspector can
/// round-trip a zone without losing rules.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ZoneDto {
    pub id: i32,
    pub label: String,
    pub exe: String,
    /// Full path used for strict window matching. With a launcher set this is
    /// only an identification override — never a launch target.
    pub path: String,
    /// Optional `.bat`/`.cmd` script executed instead of the executable.
    #[serde(default)]
    pub launcher_path: String,
    /// Whether the script's console is visible (default true).
    #[serde(default = "crate::core::config::default_launcher_show_console")]
    pub launcher_show_console: bool,
    pub launch_mode: LaunchMode,
    pub title_match: String,
    pub url: String,
    pub tab_behavior: TabBehavior,
    pub macro_enabled: bool,
    pub trigger_title: String,
    pub macro_text: String,
    pub notes: String,
    pub key_delay: u32,
    /// Per-zone gap in pixels (0..=20). Missing in old payloads — defaults 0.
    #[serde(default)]
    pub gap: i32,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Default for ZoneDto {
    fn default() -> Self {
        Self::from(&Zone::default())
    }
}

impl From<&Zone> for ZoneDto {
    fn from(z: &Zone) -> Self {
        Self {
            id: z.id,
            label: z.label.clone(),
            exe: z.exe.clone(),
            path: z.path.clone(),
            launcher_path: z.launcher_path.clone(),
            launcher_show_console: z.launcher_show_console,
            launch_mode: z.launch_mode,
            title_match: z.title_match.clone(),
            url: z.url.clone(),
            tab_behavior: z.tab_behavior,
            macro_enabled: z.macro_enabled,
            trigger_title: z.trigger_title.clone(),
            macro_text: z.macro_text.clone(),
            notes: z.notes.clone(),
            key_delay: z.key_delay,
            gap: z.gap,
            x: z.x,
            y: z.y,
            w: z.w,
            h: z.h,
        }
    }
}

impl From<ZoneDto> for Zone {
    fn from(d: ZoneDto) -> Self {
        Self {
            id: d.id,
            label: d.label,
            exe: d.exe,
            path: d.path,
            launcher_path: d.launcher_path,
            launcher_show_console: d.launcher_show_console,
            launch_mode: d.launch_mode,
            title_match: d.title_match,
            url: d.url,
            tab_behavior: d.tab_behavior,
            macro_enabled: d.macro_enabled,
            trigger_title: d.trigger_title,
            macro_text: d.macro_text,
            notes: d.notes,
            key_delay: d.key_delay,
            gap: d.gap,
            x: d.x,
            y: d.y,
            w: d.w,
            h: d.h,
        }
    }
}

/* -------------------------------- settings ------------------------------- */

/// Wire form of `config::Settings`. All fields are mirrored so a PUT can
/// replace the whole settings object atomically.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SettingsDto {
    pub snap_points: Vec<f32>,
    pub grid_cols: u32,
    pub grid_rows: u32,
    pub min_zone_pct: f32,
    pub resize_step_pct: f32,
    pub boundary_tolerance_pct: f32,
    pub undo_depth: usize,
    pub display_debounce_ms: u64,
    pub overlay_inactive_alpha: u8,
    pub overlay_active_alpha: u8,
    pub dwm_snap_retries: u32,
    pub min_window_px: i32,
    pub zone_tints: Vec<String>,
    pub auto_launch_on_startup: bool,
    /// Drag-snap modifier wire name ("ctrl" | "shift" | "alt", F1).
    pub drag_snap_modifier: String,
    pub drag_snap_right_click: bool,
    pub drag_snap_always: bool,
    /// Restore pre-snap window size on unsnap (F4). Default true.
    #[serde(default = "crate::core::config::default_true")]
    pub restore_unsnap_size: bool,
    /// Auto-snap newly opened windows into their assigned zone (F7).
    /// Default false.
    #[serde(default)]
    pub auto_snap_new_windows: bool,
    /// Snap newly opened unassigned windows into their last-known zone
    /// (per-profile memory). Default false.
    #[serde(default)]
    pub last_known_zone_snap: bool,
    /// Show snap assist (live thumbnails) after a drag-snap. Default true.
    #[serde(default = "crate::core::config::default_true")]
    pub snap_assist: bool,
    /// Make the dragged window translucent during a drag. Default false.
    #[serde(default)]
    pub drag_transparent_window: bool,
    pub resolutions: Vec<crate::core::config::ResolutionPreset>,
    pub app_list_cap: usize,
    pub running_apps_ttl_secs: u64,
    pub taskbar_h: f32,
    pub stage_lower_h: f32,
}

impl Default for SettingsDto {
    fn default() -> Self {
        Self::from(&Settings::default())
    }
}

impl From<&Settings> for SettingsDto {
    fn from(s: &Settings) -> Self {
        Self {
            snap_points: s.snap_points.clone(),
            grid_cols: s.grid_cols,
            grid_rows: s.grid_rows,
            min_zone_pct: s.min_zone_pct,
            resize_step_pct: s.resize_step_pct,
            boundary_tolerance_pct: s.boundary_tolerance_pct,
            undo_depth: s.undo_depth,
            display_debounce_ms: s.display_debounce_ms,
            overlay_inactive_alpha: s.overlay_inactive_alpha,
            overlay_active_alpha: s.overlay_active_alpha,
            dwm_snap_retries: s.dwm_snap_retries,
            min_window_px: s.min_window_px,
            zone_tints: s.zone_tints.clone(),
            auto_launch_on_startup: s.auto_launch_on_startup,
            drag_snap_modifier: s.drag_snap_modifier.wire_name().to_string(),
            drag_snap_right_click: s.drag_snap_right_click,
            drag_snap_always: s.drag_snap_always,
            restore_unsnap_size: s.restore_unsnap_size,
            auto_snap_new_windows: s.auto_snap_new_windows,
            last_known_zone_snap: s.last_known_zone_snap,
            snap_assist: s.snap_assist,
            drag_transparent_window: s.drag_transparent_window,
            resolutions: s.resolutions.clone(),
            app_list_cap: s.app_list_cap,
            running_apps_ttl_secs: s.running_apps_ttl_secs,
            taskbar_h: s.taskbar_h,
            stage_lower_h: s.stage_lower_h,
        }
    }
}

impl From<SettingsDto> for Settings {
    fn from(d: SettingsDto) -> Self {
        Self {
            snap_points: d.snap_points,
            grid_cols: d.grid_cols,
            grid_rows: d.grid_rows,
            min_zone_pct: d.min_zone_pct,
            resize_step_pct: d.resize_step_pct,
            boundary_tolerance_pct: d.boundary_tolerance_pct,
            undo_depth: d.undo_depth,
            display_debounce_ms: d.display_debounce_ms,
            overlay_inactive_alpha: d.overlay_inactive_alpha,
            overlay_active_alpha: d.overlay_active_alpha,
            dwm_snap_retries: d.dwm_snap_retries,
            min_window_px: d.min_window_px,
            zone_tints: d.zone_tints,
            auto_launch_on_startup: d.auto_launch_on_startup,
            drag_snap_modifier: crate::core::config::DragSnapModifier::from_wire_name(
                &d.drag_snap_modifier,
            ),
            drag_snap_right_click: d.drag_snap_right_click,
            drag_snap_always: d.drag_snap_always,
            restore_unsnap_size: d.restore_unsnap_size,
            auto_snap_new_windows: d.auto_snap_new_windows,
            last_known_zone_snap: d.last_known_zone_snap,
            snap_assist: d.snap_assist,
            drag_transparent_window: d.drag_transparent_window,
            resolutions: d.resolutions,
            app_list_cap: d.app_list_cap,
            running_apps_ttl_secs: d.running_apps_ttl_secs,
            taskbar_h: d.taskbar_h,
            stage_lower_h: d.stage_lower_h,
        }
    }
}

/// App-level options stored on `AppConfig` (not `Settings`): Windows autostart
/// registration and the editor close behavior. The native UI edits both, but
/// `SettingsDto` only mirrors `Settings` — hence this small DTO (§5.6 gap).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppOptionsDto {
    pub auto_start: bool,
    pub close_action: crate::core::config::CloseAction,
    /// In-app shortcuts (action name -> GPUI keystroke strings), also
    /// on `AppConfig` (Task 5.10). Not `Copy` anymore (map field).
    pub app_shortcuts: std::collections::BTreeMap<String, Vec<String>>,
}

impl Default for AppOptionsDto {
    fn default() -> Self {
        Self {
            auto_start: false,
            close_action: crate::core::config::CloseAction::Ask,
            app_shortcuts: crate::core::config::default_app_shortcuts(),
        }
    }
}

/* ------------------------------ command I/O ------------------------------ */

/// One geometry-only update in a `PUT /api/zones/batch` request.
///
/// Divider drags move two zones at once. Sending the whole batch in one request
/// lets the command worker record a single undo point for the whole gesture.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ZoneGeometryUpdateDto {
    pub id: i32,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Payload for `POST /api/zones/{id}/split`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SplitDto {
    /// `"x"` or `"y"` (horizontal / vertical divider).
    pub axis: String,
    /// Fraction of the original extent kept by the first zone (0..1).
    pub ratio: f32,
}

/// Payload for `POST /api/zones/merge`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct MergeDto {
    pub source_id: i32,
    pub target_id: i32,
}

/// Payload for `POST /api/zones/{id}/assign` (D3 replacement rules).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AssignDto {
    pub label: String,
    pub exe: String,
    /// Optional window-identification override (never launched when a launcher is set).
    #[serde(default)]
    pub path: String,
    /// Optional `.bat`/`.cmd` script executed instead of the executable.
    #[serde(default)]
    pub launcher_path: String,
    /// Whether the script's console is visible (default true).
    #[serde(default = "crate::core::config::default_launcher_show_console")]
    pub launcher_show_console: bool,
}

/* ---------------------------------- dock --------------------------------- */

/// Complete 5-field window identity DTO (1:1 mirror of `platform::win32::WindowIdentity`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowIdentityDto {
    pub hwnd: isize,
    pub pid: u32,
    pub process_creation_time: u64,
    pub exe_path_normalized: String,
    pub class_name: String,
}

/// One live top-level desktop window candidate returned by `DockListWindows`
/// or surfaced in `DockSlotRuntimeDto.ambiguous_candidates`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockWindowCandidateDto {
    pub identity: WindowIdentityDto,
    pub exe_path: String,
    pub title: String,
    pub is_elevated: bool,
    pub is_minimized: bool,
    #[serde(default)]
    pub already_docked_slot_id: Option<String>,
    #[serde(default)]
    pub already_managed_anchor_id: Option<String>,
    #[serde(default)]
    pub matches_slot_target: bool,
    #[serde(default)]
    pub matches_anchor_target: bool,
}

/// Wire mirror of `DockSlotStatus` (Layer 1 contract).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DockSlotStatusDto {
    #[default]
    Disabled,
    Watching,
    Attached,
    RelayoutInFlight,
    Degraded,
    Quarantined,
    Minimized,
    Ambiguous,
    CompetingSlots,
    LaunchTimedOut,
}

impl DockSlotStatusDto {
    /// Human-readable status badge shared by GUI and tray.
    pub fn label(self) -> &'static str {
        match self {
            Self::Disabled => "Disabled",
            Self::Watching => "Watching",
            Self::Attached => "Docked",
            Self::RelayoutInFlight => "Docking…",
            Self::Degraded => "Degraded",
            Self::Quarantined => "Quarantined",
            Self::Minimized => "Minimized",
            Self::Ambiguous => "Multiple matches",
            Self::CompetingSlots => "Competing slots",
            Self::LaunchTimedOut => "Launch timed out",
        }
    }
}

/// Global applied dock settings (settled via Apply/startup, never mutated by runtime toggles).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockAppliedGlobalDto {
    pub enabled: bool,
    pub auto_retile_on_dock_change: bool,
    pub restore_on_exit: bool,
    pub drag_undock_threshold_px: i32,
}

impl Default for DockAppliedGlobalDto {
    fn default() -> Self {
        let d = crate::core::config::DockConfig::default();
        Self {
            enabled: d.enabled,
            auto_retile_on_dock_change: d.auto_retile_on_dock_change,
            restore_on_exit: d.restore_on_exit,
            drag_undock_threshold_px: d.drag_undock_threshold_px,
        }
    }
}

/// Wire mirror of live `AppAnchorConfig` runtime status (Stage 2 M3-A).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DockAnchorStatusDto {
    #[default]
    Watching,
    Bound,
    Hidden,
    Maximized,
    Ambiguous,
    Quarantined,
}

impl DockAnchorStatusDto {
    /// Human-readable status badge shared by GUI and diagnostics.
    pub fn label(self) -> &'static str {
        match self {
            Self::Watching => "Watching",
            Self::Bound => "Bound",
            Self::Hidden => "Hidden",
            Self::Maximized => "Maximized",
            Self::Ambiguous => "Multiple matches",
            Self::Quarantined => "Quarantined",
        }
    }
}

/// Authoritative per-anchor runtime view inside `DockStateDto` (Stage 2 M3-A).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockAnchorRuntimeDto {
    pub anchor_id: String,
    pub status: DockAnchorStatusDto,
    pub status_label: String,
    pub bound_hwnd: Option<isize>,
    pub bound_identity: Option<WindowIdentityDto>,
    pub bound_title: Option<String>,
    pub bound_exe: Option<String>,
    pub resolved_monitor: Option<String>,
    pub observed_rect: Option<RectDto>,
    pub accepted_envelope: Option<RectDto>,
    pub last_error: Option<String>,
    pub ambiguous_candidates: Vec<DockWindowCandidateDto>,
    pub has_pending_apply: bool,
    pub has_unsaved_changes: bool,
    pub has_unapplied_changes: bool,
}

/// Authoritative per-slot runtime view inside `DockStateDto`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockSlotRuntimeDto {
    pub slot_id: String,
    pub status: DockSlotStatusDto,
    pub status_label: String,
    pub effective_enabled: bool,
    pub attached_hwnd: Option<isize>,
    pub attached_identity: Option<WindowIdentityDto>,
    pub attached_title: Option<String>,
    pub attached_exe: Option<String>,
    pub resolved_monitor: Option<String>,
    pub last_landed_rect: Option<RectDto>,
    pub last_error: Option<String>,
    pub has_pending_apply: bool,
    pub has_unsaved_changes: bool,
    pub has_unapplied_changes: bool,
    pub is_manually_detached: bool,
    pub is_saved_slot: bool,
    pub ambiguous_candidates: Vec<DockWindowCandidateDto>,
}

/// Lean runtime dock snapshot embedded in `StateSnapshot.dock` (zero duplicate
/// `draft`/`saved_dock` blobs — `StateSnapshot.draft.dock` is the sole Draft source).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockStateDto {
    pub applied_global: DockAppliedGlobalDto,
    pub applied_slots: std::collections::BTreeMap<String, crate::core::config::DockSlotConfig>,
    pub applied_anchors: std::collections::BTreeMap<String, crate::core::config::AppAnchorConfig>,
    pub runtime_enabled_override: Option<bool>,
    pub runtime_slot_enabled_overrides: std::collections::BTreeMap<String, bool>,
    pub effective_runtime_enabled: bool,
    pub raw_work_area: RectDto,
    pub effective_work_area: RectDto,
    pub tiling_deferred_for_relayout: bool,
    pub work_area_constrained_by_quarantine: bool,
    pub dpi_awareness_verified: bool,
    pub wts_registration_degraded: bool,
    pub future_schema_readonly: bool,
    pub system_suspended: bool,
    pub session_locked: bool,
    pub topology_settling: bool,
    pub topology_gen: u64,
    pub pending_apply_epoch: Option<u64>,
    pub anchors: Vec<DockAnchorRuntimeDto>,
    pub slots: Vec<DockSlotRuntimeDto>,
}

/// Field-specific partial patch for `DockTargetSpec`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockTargetPatchDto {
    pub exe_path: Option<String>,
    pub launch_args: Option<Vec<String>>,
    /// `Some(Some(dir))` sets working_dir, `Some(None)` clears it, `None` leaves untouched.
    pub working_dir: Option<Option<String>>,
    /// `Some(Some(title))` sets title_contains, `Some(None)` clears it, `None` leaves untouched.
    pub title_contains: Option<Option<String>>,
    /// `Some(Some(cls))` sets class_name, `Some(None)` clears it, `None` leaves untouched.
    pub class_name: Option<Option<String>>,
    pub launch_mode: Option<crate::core::config::LaunchMode>,
}

/// Field-specific partial patch for `DockSlotConfig` (WP-6 stale-edit-safe update).
/// Only `Some(...)` fields are mutated; untouched fields — especially asynchronously
/// learned `size_value` / `size_unit` / `saved_floating_rect` — are never clobbered.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockSlotPatchDto {
    pub name: Option<String>,
    pub enabled: Option<bool>,
    pub side: Option<crate::core::dock::DockSide>,
    pub size_value: Option<f32>,
    pub size_unit: Option<crate::core::config::DockSizeUnit>,
    pub min_size_px: Option<i32>,
    pub max_size_px: Option<i32>,
    pub gap_px: Option<i32>,
    pub reserve_space: Option<bool>,
    pub always_on_top: Option<bool>,
    pub allow_min_size_expand: Option<bool>,
    pub drag_to_undock: Option<bool>,
    pub learn_size_on_drag: Option<bool>,
    pub remember_floating_rect: Option<bool>,
    pub clear_saved_floating_rect: bool,
    pub saved_floating_rect: Option<RectDto>,
    pub auto_reattach: Option<bool>,
    pub auto_attach_on_startup: Option<bool>,
    pub auto_launch_on_startup: Option<bool>,
    pub target: Option<DockTargetPatchDto>,
    pub placement: Option<crate::core::config::DockPlacement>,
}

impl DockSlotPatchDto {
    /// True when this patch mutates geometry-sensitive fields that could race
    /// with asynchronous `save_dock_geometry_only` / `save_dock_floating_rect_only`.
    pub fn touches_geometry(&self) -> bool {
        self.side.is_some()
            || self.size_value.is_some()
            || self.size_unit.is_some()
            || self.min_size_px.is_some()
            || self.max_size_px.is_some()
            || self.clear_saved_floating_rect
            || self.saved_floating_rect.is_some()
            || self.placement.is_some()
    }
}
