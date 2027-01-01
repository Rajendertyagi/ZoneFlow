//! Dock configuration schema v4 defaults and validation (Layer 1).
//!
//! Zero HWNDs, PIDs, `HMONITOR`s, or runtime transaction state are ever persisted here.

use super::schema::{default_true, LaunchMode};
use crate::core::contracts::dto::RectDto;
use crate::core::dock::DockSide;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt;

/// Maximum number of dock slots persisted in `DockConfig`.
pub const MAX_DOCK_SLOTS: usize = 8;

/// Supported desktop virtual-screen coordinate bounds (signed 16-bit range).
pub const DESKTOP_COORD_MIN: i32 = -32_768;
pub const DESKTOP_COORD_MAX: i32 = 32_767;
/// Maximum sane pixel extent derived from the supported virtual-screen coordinate span.
pub const MAX_RELATIVE_EXTENT_PX: i32 = DESKTOP_COORD_MAX - DESKTOP_COORD_MIN;
/// Maximum sane percentage length/offset bound.
pub const MAX_RELATIVE_PERCENT: f32 = 1000.0;

/// Safe floors and defaults for `MakeRoom` target interior minima.
pub const MIN_TARGET_WIDTH_FLOOR_PX: i32 = 160;
pub const MIN_TARGET_HEIGHT_FLOOR_PX: i32 = 120;
pub const DEFAULT_MIN_TARGET_WIDTH_PX: i32 = 480;
pub const DEFAULT_MIN_TARGET_HEIGHT_PX: i32 = 320;

/// Default per-axis companion minima for `DockPlacement::Relative`.
pub const DEFAULT_RELATIVE_MIN_WIDTH_PX: i32 = 120;
pub const DEFAULT_RELATIVE_MIN_HEIGHT_PX: i32 = 120;

/// Sizing unit for a Stage 1 screen-edge dock slot's thickness along its screen edge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DockSizeUnit {
    #[default]
    Px,
    Percent,
}

fn default_drag_undock_threshold_px() -> i32 {
    48
}

fn default_slot_size_value() -> f32 {
    360.0
}

fn default_slot_min_size_px() -> i32 {
    200
}

fn default_slot_max_size_px() -> i32 {
    800
}

fn default_min_target_width_px() -> i32 {
    DEFAULT_MIN_TARGET_WIDTH_PX
}

fn default_min_target_height_px() -> i32 {
    DEFAULT_MIN_TARGET_HEIGHT_PX
}

fn default_relative_min_width_px() -> i32 {
    DEFAULT_RELATIVE_MIN_WIDTH_PX
}

fn default_relative_min_height_px() -> i32 {
    DEFAULT_RELATIVE_MIN_HEIGHT_PX
}

/// Target application matching and launch specification for a dock slot.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockTargetSpec {
    pub exe_path: String,
    pub launch_args: Vec<String>,
    pub working_dir: Option<String>,
    pub title_contains: Option<String>,
    pub class_name: Option<String>,
    pub launch_mode: LaunchMode,
}

/// Target application matcher for a shared `AppAnchorConfig` (Stage 2).
///
/// Reuses exact executable-path + optional title/class matching without auto-launch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockAnchorTargetSpec {
    pub exe_path: String,
    pub title_contains: Option<String>,
    pub class_name: Option<String>,
}

/// Ownership mode for an application anchor group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppAnchorMode {
    /// Read-only window anchor (default): tracks anchor frame without resizing it.
    #[default]
    Observe,
    /// Explicitly permits coordinated resizing of the target window interior.
    MakeRoom,
}

/// Strip partitioning precedence for `MakeRoom` anchor groups.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MakeRoomSplitPrecedence {
    /// Top/bottom strips consume full envelope width first; left/right strips carve the remaining interior.
    #[default]
    TopBottomFirst,
    /// Left/right strips consume full envelope height first; top/bottom strips carve the remaining interior.
    LeftRightFirst,
}

/// Shared persisted configuration for an application anchor group (schema v4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppAnchorConfig {
    pub id: String,
    pub name: String,
    pub matcher: DockAnchorTargetSpec,
    pub mode: AppAnchorMode,
    pub split_precedence: MakeRoomSplitPrecedence,
    #[serde(default = "default_min_target_width_px")]
    pub min_target_width_px: i32,
    #[serde(default = "default_min_target_height_px")]
    pub min_target_height_px: i32,
}

impl Default for AppAnchorConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            matcher: DockAnchorTargetSpec::default(),
            mode: AppAnchorMode::Observe,
            split_precedence: MakeRoomSplitPrecedence::TopBottomFirst,
            min_target_width_px: DEFAULT_MIN_TARGET_WIDTH_PX,
            min_target_height_px: DEFAULT_MIN_TARGET_HEIGHT_PX,
        }
    }
}

impl AppAnchorConfig {
    /// Idempotent sanitization for load-time repair (never drops user intent silently).
    pub fn validate(&mut self) {
        self.id = self.id.trim().to_string();
        if self.name.trim().is_empty() {
            self.name = self.id.clone();
        }
        self.min_target_width_px = self
            .min_target_width_px
            .clamp(MIN_TARGET_WIDTH_FLOOR_PX, MAX_RELATIVE_EXTENT_PX);
        self.min_target_height_px = self
            .min_target_height_px
            .clamp(MIN_TARGET_HEIGHT_FLOOR_PX, MAX_RELATIVE_EXTENT_PX);
    }
}

/// Monitor selector for `DockAnchorRef::Monitor`.
///
/// Never persists `HMONITOR`; `Fixed` matches session-scoped `MONITORINFOEXW::szDevice`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MonitorSelector {
    #[default]
    Primary,
    Fixed {
        display_name: String,
    },
    OnAttach,
}

/// Reference to the anchor of a `DockPlacement::Relative` slot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DockAnchorRef {
    App { anchor_id: String },
    Monitor { selector: MonitorSelector },
}

/// Work-area destination containment policy for a `DockPlacement::Relative` slot.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RelativeDestination {
    #[default]
    AnchorMonitor,
    AnyWorkArea,
    Fixed {
        display_name: String,
    },
}

/// Inside vs. outside relation for edge-based relative geometry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeRelation {
    Inside,
    #[default]
    Outside,
}

/// Non-negative or positive length in physical pixels or percentage of the anchor's matching axis.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "unit", content = "value", rename_all = "snake_case")]
pub enum DockLength {
    Px(i32),
    Percent(f32),
}

impl Default for DockLength {
    fn default() -> Self {
        Self::Px(360)
    }
}

/// Signed coordinate offset in physical pixels or percentage of the anchor's matching axis.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "unit", content = "value", rename_all = "snake_case")]
pub enum DockOffset {
    Px(i32),
    Percent(f32),
}

impl Default for DockOffset {
    fn default() -> Self {
        Self::Px(0)
    }
}

/// Along-edge span of an edge-docked relative companion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "length", rename_all = "snake_case")]
pub enum EdgeSpan {
    #[default]
    Stretch,
    Length(DockLength),
}

/// Alignment along the edge axis when `span` is `EdgeSpan::Length`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum EdgeAlignment {
    Start,
    #[default]
    Center,
    End,
    Fraction(f32),
}

/// Normalized anchor/self reference point in `[0.0, 1.0] x [0.0, 1.0]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PointFraction {
    pub x: f32,
    pub y: f32,
}

/// Generic placement geometry relative to an `App` window or `Monitor` work area.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RelativeGeometry {
    Edge {
        side: DockSide,
        relation: EdgeRelation,
        thickness: DockLength,
        span: EdgeSpan,
        alignment: EdgeAlignment,
        along_offset: DockOffset,
        gap: DockLength,
    },
    Free {
        anchor_point: PointFraction,
        self_point: PointFraction,
        offset_x: DockOffset,
        offset_y: DockOffset,
        width: DockLength,
        height: DockLength,
        allow_overlap: bool,
    },
}

/// Policy when an `App` anchor maximizes externally.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnchorMaximizePolicy {
    /// Pause following while anchor is maximized; resume when restored.
    #[default]
    YieldWhileMaximized,
    /// Remain docked against the maximized anchor frame (or report `NoSpace`).
    KeepDocked,
}

/// Placement authority for a dock slot (schema v4).
///
/// Stage 1 fields (`side`, `size_value`, `size_unit`, `gap_px`, `reserve_space`) are
/// authoritative **only** for `DockPlacement::ScreenEdge`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum DockPlacement {
    #[default]
    ScreenEdge,
    Relative {
        anchor: DockAnchorRef,
        geometry: RelativeGeometry,
        #[serde(default)]
        destination: RelativeDestination,
        #[serde(default = "default_relative_min_width_px")]
        min_width_px: i32,
        #[serde(default = "default_relative_min_height_px")]
        min_height_px: i32,
        #[serde(default)]
        hide_with_target: bool,
        #[serde(default)]
        on_anchor_maximize: AnchorMaximizePolicy,
    },
}

/// Persisted configuration for one dock slot (Stage 1 `ScreenEdge` or Stage 2 `Relative`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockSlotConfig {
    pub id: String,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub side: DockSide,
    #[serde(default = "default_slot_size_value")]
    pub size_value: f32,
    pub size_unit: DockSizeUnit,
    #[serde(default = "default_slot_min_size_px")]
    pub min_size_px: i32,
    #[serde(default = "default_slot_max_size_px")]
    pub max_size_px: i32,
    pub gap_px: i32,
    #[serde(default = "default_true")]
    pub reserve_space: bool,
    pub always_on_top: bool,
    #[serde(default = "default_true")]
    pub allow_min_size_expand: bool,
    #[serde(default = "default_true")]
    pub drag_to_undock: bool,
    #[serde(default = "default_true")]
    pub learn_size_on_drag: bool,
    pub remember_floating_rect: bool,
    pub saved_floating_rect: Option<RectDto>,
    pub auto_reattach: bool,
    pub auto_attach_on_startup: bool,
    pub auto_launch_on_startup: bool,
    pub target: DockTargetSpec,
    /// Stage 2 placement mode. Absent in v3 configs -> defaults to `ScreenEdge`.
    #[serde(default)]
    pub placement: DockPlacement,
}

impl Default for DockSlotConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            enabled: true,
            side: DockSide::Right,
            size_value: default_slot_size_value(),
            size_unit: DockSizeUnit::Px,
            min_size_px: default_slot_min_size_px(),
            max_size_px: default_slot_max_size_px(),
            gap_px: 0,
            reserve_space: true,
            always_on_top: false,
            allow_min_size_expand: true,
            drag_to_undock: true,
            learn_size_on_drag: true,
            remember_floating_rect: false,
            saved_floating_rect: None,
            auto_reattach: false,
            auto_attach_on_startup: false,
            auto_launch_on_startup: false,
            target: DockTargetSpec::default(),
            placement: DockPlacement::ScreenEdge,
        }
    }
}

impl DockSlotConfig {
    /// Whether this slot uses Stage 1 `ScreenEdge` placement.
    pub fn is_screen_edge(&self) -> bool {
        matches!(self.placement, DockPlacement::ScreenEdge)
    }

    /// Whether this slot uses Stage 2 `Relative` placement.
    pub fn is_relative(&self) -> bool {
        matches!(self.placement, DockPlacement::Relative { .. })
    }

    /// Clamp and sanitize persisted fields idempotently on load.
    ///
    /// Stage 1 clamps (`120..=1600`, `5..=60%`) apply only to Stage 1 `ScreenEdge` fields.
    /// Relative placement fields are never silently clamped into `1600 px` / `60%` or
    /// silently converted to `ScreenEdge`; invalid relative configurations are rejected
    /// explicitly by [`DockConfig::validate_strict`].
    pub fn validate(&mut self) {
        self.min_size_px = self.min_size_px.clamp(120, 1200);
        self.max_size_px = self.max_size_px.clamp(self.min_size_px, 1600);
        self.gap_px = self.gap_px.clamp(0, 32);

        match self.size_unit {
            DockSizeUnit::Px => {
                if !self.size_value.is_finite() || self.size_value <= 0.0 {
                    self.size_value = default_slot_size_value();
                }
                self.size_value = self
                    .size_value
                    .clamp(self.min_size_px as f32, self.max_size_px as f32);
            }
            DockSizeUnit::Percent => {
                if !self.size_value.is_finite() || self.size_value <= 0.0 {
                    self.size_value = 25.0;
                }
                self.size_value = self.size_value.clamp(5.0, 60.0);
            }
        }

        if let Some(r) = self.saved_floating_rect {
            if r.w <= 0 || r.h <= 0 {
                self.saved_floating_rect = None;
            }
        }
    }

    /// Resolve this slot's requested thickness in pixels for a given axis span (`ScreenEdge` only).
    pub fn resolved_px(&self, axis_span_px: i32) -> i32 {
        let min_p = self.min_size_px.clamp(120, 1200);
        let max_p = self.max_size_px.clamp(min_p, 1600);
        let raw = match self.size_unit {
            DockSizeUnit::Px => self.size_value.round() as i32,
            DockSizeUnit::Percent => ((f64::from(axis_span_px.max(0)) * f64::from(self.size_value))
                / 100.0)
                .round() as i32,
        };
        raw.clamp(min_p, max_p)
    }
}

/// Convert a canonical landed pixel thickness into a slot config's own
/// [`DockSizeUnit`] (`Px` or `Percent`), clamped to valid persisted bounds.
///
/// Never mutates a slot's `size_unit` and never writes a pixel value into a
/// `Percent` slot (or vice versa).
pub fn size_value_for_unit(
    landed_px: i32,
    unit: DockSizeUnit,
    axis_extent_px: i32,
    min_size_px: i32,
    max_size_px: i32,
) -> f32 {
    let min_p = min_size_px.clamp(120, 1200);
    let max_p = max_size_px.clamp(min_p, 1600);
    let clamped_px = landed_px.clamp(min_p, max_p);
    match unit {
        DockSizeUnit::Px => clamped_px as f32,
        DockSizeUnit::Percent => {
            let denom = axis_extent_px.max(1) as f64;
            let pct = (f64::from(clamped_px) / denom) * 100.0;
            // Round to 1 decimal place for clean config persistence and clamp to valid [5, 60] range.
            ((pct * 10.0).round() / 10.0).clamp(5.0, 60.0) as f32
        }
    }
}

/// Strict validation failure returned before `Apply` / `DockApply` or solver execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockValidationError {
    pub scope: String,
    pub message: String,
}

impl DockValidationError {
    pub fn new(scope: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            scope: scope.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for DockValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.scope, self.message)
    }
}

impl std::error::Error for DockValidationError {}

fn validate_positive_length(
    scope: &str,
    field: &str,
    len: DockLength,
) -> Result<(), DockValidationError> {
    match len {
        DockLength::Px(px) => {
            if px <= 0 || px > MAX_RELATIVE_EXTENT_PX {
                return Err(DockValidationError::new(
                    scope,
                    format!("{field} must be in 1..={MAX_RELATIVE_EXTENT_PX} px (got {px})"),
                ));
            }
        }
        DockLength::Percent(pct) => {
            if !pct.is_finite() || pct <= 0.0 || pct > MAX_RELATIVE_PERCENT {
                return Err(DockValidationError::new(
                    scope,
                    format!(
                        "{field} must be a finite percentage in (0, {MAX_RELATIVE_PERCENT}] (got {pct})"
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn validate_non_negative_length(
    scope: &str,
    field: &str,
    len: DockLength,
) -> Result<(), DockValidationError> {
    match len {
        DockLength::Px(px) => {
            if !(0..=MAX_RELATIVE_EXTENT_PX).contains(&px) {
                return Err(DockValidationError::new(
                    scope,
                    format!("{field} must be in 0..={MAX_RELATIVE_EXTENT_PX} px (got {px})"),
                ));
            }
        }
        DockLength::Percent(pct) => {
            if !pct.is_finite() || !(0.0..=MAX_RELATIVE_PERCENT).contains(&pct) {
                return Err(DockValidationError::new(
                    scope,
                    format!(
                        "{field} must be a finite percentage in [0, {MAX_RELATIVE_PERCENT}] (got {pct})"
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn validate_offset(scope: &str, field: &str, off: DockOffset) -> Result<(), DockValidationError> {
    match off {
        DockOffset::Px(px) => {
            if !(DESKTOP_COORD_MIN..=DESKTOP_COORD_MAX).contains(&px) {
                return Err(DockValidationError::new(
                    scope,
                    format!(
                        "{field} must be in {DESKTOP_COORD_MIN}..={DESKTOP_COORD_MAX} px (got {px})"
                    ),
                ));
            }
        }
        DockOffset::Percent(pct) => {
            if !pct.is_finite() || !(-MAX_RELATIVE_PERCENT..=MAX_RELATIVE_PERCENT).contains(&pct) {
                return Err(DockValidationError::new(
                    scope,
                    format!(
                        "{field} must be a finite percentage in [-{MAX_RELATIVE_PERCENT}, {MAX_RELATIVE_PERCENT}] (got {pct})"
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn validate_point_fraction(
    scope: &str,
    field: &str,
    pt: PointFraction,
) -> Result<(), DockValidationError> {
    if !pt.x.is_finite() || !(0.0..=1.0).contains(&pt.x) {
        return Err(DockValidationError::new(
            scope,
            format!(
                "{field}.x must be a finite fraction in [0.0, 1.0] (got {})",
                pt.x
            ),
        ));
    }
    if !pt.y.is_finite() || !(0.0..=1.0).contains(&pt.y) {
        return Err(DockValidationError::new(
            scope,
            format!(
                "{field}.y must be a finite fraction in [0.0, 1.0] (got {})",
                pt.y
            ),
        ));
    }
    Ok(())
}

/// Top-level persisted Dock configuration (`AppConfig::dock`, schema v4).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockConfig {
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub auto_retile_on_dock_change: bool,
    #[serde(default = "default_true")]
    pub restore_on_exit: bool,
    #[serde(default = "default_drag_undock_threshold_px")]
    pub drag_undock_threshold_px: i32,
    pub slots: Vec<DockSlotConfig>,
    /// Stage 2 shared application anchor groups. Absent in v3 configs -> empty.
    #[serde(default)]
    pub app_anchors: Vec<AppAnchorConfig>,
}

impl Default for DockConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_retile_on_dock_change: true,
            restore_on_exit: true,
            drag_undock_threshold_px: default_drag_undock_threshold_px(),
            slots: Vec::new(),
            app_anchors: Vec::new(),
        }
    }
}

impl DockConfig {
    /// Clamp global settings, enforce unique non-empty slot/anchor IDs, and validate
    /// every entry idempotently on load/migration without silently truncating slots
    /// (capacity cap `MAX_DOCK_SLOTS` is enforced by `validate_strict()` and `DockSlotCreate`).
    pub fn validate(&mut self) {
        self.drag_undock_threshold_px = self.drag_undock_threshold_px.clamp(16, 200);
        let mut seen = HashSet::with_capacity(self.slots.len());
        let mut next_seq = 1usize;
        for slot in &mut self.slots {
            slot.id = slot.id.trim().to_string();
            if slot.id.is_empty() || !seen.insert(slot.id.clone()) {
                loop {
                    let candidate = format!("dock-{next_seq}");
                    next_seq += 1;
                    if seen.insert(candidate.clone()) {
                        slot.id = candidate;
                        break;
                    }
                }
            }
            if slot.name.trim().is_empty() {
                slot.name = slot.id.clone();
            }
            slot.validate();
        }

        // Reserve all slot IDs and existing non-empty anchor IDs so a renamed
        // colliding/duplicate anchor never steals another existing anchor's ID.
        let mut reserved_ids = seen.clone();
        for anchor in &self.app_anchors {
            let trimmed = anchor.id.trim();
            if !trimmed.is_empty() {
                reserved_ids.insert(trimmed.to_string());
            }
        }

        let mut seen_anchors = HashSet::with_capacity(self.app_anchors.len());
        let mut renamed_anchors: HashMap<String, String> = HashMap::new();
        let mut next_anchor_seq = 1usize;
        for anchor in &mut self.app_anchors {
            let original_id = anchor.id.trim().to_string();
            anchor.id = original_id.clone();
            let collided_with_slot = !original_id.is_empty()
                && seen.contains(&original_id)
                && !seen_anchors.contains(&original_id)
                && !renamed_anchors.contains_key(&original_id);
            if anchor.id.is_empty()
                || seen.contains(&anchor.id)
                || !seen_anchors.insert(anchor.id.clone())
            {
                loop {
                    let candidate = format!("anchor-{next_anchor_seq}");
                    next_anchor_seq += 1;
                    if !reserved_ids.contains(&candidate) && seen_anchors.insert(candidate.clone())
                    {
                        reserved_ids.insert(candidate.clone());
                        if collided_with_slot {
                            renamed_anchors.insert(original_id, candidate.clone());
                        }
                        anchor.id = candidate;
                        break;
                    }
                }
            }
            anchor.validate();
        }

        if !renamed_anchors.is_empty() {
            for slot in &mut self.slots {
                if let DockPlacement::Relative {
                    anchor: DockAnchorRef::App { anchor_id },
                    ..
                } = &mut slot.placement
                {
                    if let Some(new_id) = renamed_anchors.get(anchor_id.trim()) {
                        *anchor_id = new_id.clone();
                    }
                }
            }
        }
    }

    /// Strict Stage 2 validation run before `Apply` / `DockApply` or solver dispatch.
    ///
    /// Rejects NaN, infinity, zero/negative dimensions, out-of-range coordinates,
    /// dangling `anchor_id`, `Monitor` + `Outside`, `Monitor` + `hide_with_target`,
    /// `Observe` + `EdgeRelation::Inside`, `MakeRoom` + `EdgeRelation::Outside`,
    /// `MakeRoom` + `EdgeSpan::Length`, `MakeRoom` + `Free`, and `MakeRoom` +
    /// non-`AnchorMonitor` destination without silently falling back to `ScreenEdge`.
    pub fn validate_strict(&self) -> Result<(), DockValidationError> {
        if self.slots.len() > MAX_DOCK_SLOTS {
            return Err(DockValidationError::new(
                "dock",
                format!(
                    "slot count {} exceeds MAX_DOCK_SLOTS ({MAX_DOCK_SLOTS})",
                    self.slots.len()
                ),
            ));
        }

        let mut anchors_by_id: HashMap<&str, &AppAnchorConfig> =
            HashMap::with_capacity(self.app_anchors.len());
        for anchor in &self.app_anchors {
            let id = anchor.id.trim();
            if id.is_empty() {
                return Err(DockValidationError::new(
                    "app_anchors",
                    "anchor id must not be empty",
                ));
            }
            if anchors_by_id.insert(id, anchor).is_some() {
                return Err(DockValidationError::new(
                    format!("anchor:{id}"),
                    "duplicate app anchor id",
                ));
            }
            if !(MIN_TARGET_WIDTH_FLOOR_PX..=MAX_RELATIVE_EXTENT_PX)
                .contains(&anchor.min_target_width_px)
            {
                return Err(DockValidationError::new(
                    format!("anchor:{id}"),
                    format!(
                        "min_target_width_px must be in {MIN_TARGET_WIDTH_FLOOR_PX}..={MAX_RELATIVE_EXTENT_PX} (got {})",
                        anchor.min_target_width_px
                    ),
                ));
            }
            if !(MIN_TARGET_HEIGHT_FLOOR_PX..=MAX_RELATIVE_EXTENT_PX)
                .contains(&anchor.min_target_height_px)
            {
                return Err(DockValidationError::new(
                    format!("anchor:{id}"),
                    format!(
                        "min_target_height_px must be in {MIN_TARGET_HEIGHT_FLOOR_PX}..={MAX_RELATIVE_EXTENT_PX} (got {})",
                        anchor.min_target_height_px
                    ),
                ));
            }
        }

        let mut seen_slots = HashSet::with_capacity(self.slots.len());
        for slot in &self.slots {
            let sid = slot.id.trim();
            if sid.is_empty() {
                return Err(DockValidationError::new(
                    "slots",
                    "slot id must not be empty",
                ));
            }
            if !seen_slots.insert(sid) {
                return Err(DockValidationError::new(
                    format!("slot:{sid}"),
                    "duplicate slot id",
                ));
            }
            if anchors_by_id.contains_key(sid) {
                return Err(DockValidationError::new(
                    format!("slot:{sid}"),
                    format!("slot id '{sid}' collides with an app anchor id"),
                ));
            }
            let scope = format!("slot:{sid}");
            match &slot.placement {
                DockPlacement::ScreenEdge => {
                    if !slot.size_value.is_finite() || slot.size_value <= 0.0 {
                        return Err(DockValidationError::new(
                            &scope,
                            format!(
                                "size_value must be finite and positive (got {})",
                                slot.size_value
                            ),
                        ));
                    }
                }
                DockPlacement::Relative {
                    anchor,
                    geometry,
                    destination,
                    min_width_px,
                    min_height_px,
                    hide_with_target,
                    ..
                } => {
                    if !(1..=MAX_RELATIVE_EXTENT_PX).contains(min_width_px) {
                        return Err(DockValidationError::new(
                            &scope,
                            format!(
                                "min_width_px must be in 1..={MAX_RELATIVE_EXTENT_PX} (got {min_width_px})"
                            ),
                        ));
                    }
                    if !(1..=MAX_RELATIVE_EXTENT_PX).contains(min_height_px) {
                        return Err(DockValidationError::new(
                            &scope,
                            format!(
                                "min_height_px must be in 1..={MAX_RELATIVE_EXTENT_PX} (got {min_height_px})"
                            ),
                        ));
                    }

                    if let RelativeDestination::Fixed { display_name } = destination {
                        if display_name.trim().is_empty() {
                            return Err(DockValidationError::new(
                                &scope,
                                "Fixed destination display_name must not be empty",
                            ));
                        }
                    }

                    match *geometry {
                        RelativeGeometry::Edge {
                            thickness,
                            span,
                            alignment,
                            along_offset,
                            gap,
                            ..
                        } => {
                            validate_positive_length(&scope, "thickness", thickness)?;
                            if let EdgeSpan::Length(len) = span {
                                validate_positive_length(&scope, "span.length", len)?;
                            }
                            if let EdgeAlignment::Fraction(f) = alignment {
                                if !f.is_finite() || !(0.0..=1.0).contains(&f) {
                                    return Err(DockValidationError::new(
                                        &scope,
                                        format!(
                                            "alignment fraction must be finite in [0.0, 1.0] (got {f})"
                                        ),
                                    ));
                                }
                            }
                            validate_offset(&scope, "along_offset", along_offset)?;
                            validate_non_negative_length(&scope, "gap", gap)?;
                        }
                        RelativeGeometry::Free {
                            anchor_point,
                            self_point,
                            offset_x,
                            offset_y,
                            width,
                            height,
                            ..
                        } => {
                            validate_point_fraction(&scope, "anchor_point", anchor_point)?;
                            validate_point_fraction(&scope, "self_point", self_point)?;
                            validate_offset(&scope, "offset_x", offset_x)?;
                            validate_offset(&scope, "offset_y", offset_y)?;
                            validate_positive_length(&scope, "width", width)?;
                            validate_positive_length(&scope, "height", height)?;
                        }
                    }

                    match anchor {
                        DockAnchorRef::Monitor { selector } => {
                            if let MonitorSelector::Fixed { display_name } = selector {
                                if display_name.trim().is_empty() {
                                    return Err(DockValidationError::new(
                                        &scope,
                                        "Fixed monitor selector display_name must not be empty",
                                    ));
                                }
                            }
                            if *hide_with_target {
                                return Err(DockValidationError::new(
                                    &scope,
                                    "Monitor anchors cannot enable hide_with_target",
                                ));
                            }
                            if matches!(
                                geometry,
                                RelativeGeometry::Edge {
                                    relation: EdgeRelation::Outside,
                                    ..
                                }
                            ) {
                                return Err(DockValidationError::new(
                                    &scope,
                                    "Monitor anchors cannot use EdgeRelation::Outside; use EdgeRelation::Inside",
                                ));
                            }
                        }
                        DockAnchorRef::App { anchor_id } => {
                            let Some(app_anchor) = anchors_by_id.get(anchor_id.trim()) else {
                                return Err(DockValidationError::new(
                                    &scope,
                                    format!("dangling anchor_id '{anchor_id}'"),
                                ));
                            };
                            match app_anchor.mode {
                                AppAnchorMode::MakeRoom => {
                                    if !matches!(destination, RelativeDestination::AnchorMonitor) {
                                        return Err(DockValidationError::new(
                                            &scope,
                                            "MakeRoom slots must use RelativeDestination::AnchorMonitor",
                                        ));
                                    }
                                    match geometry {
                                        RelativeGeometry::Edge {
                                            relation: EdgeRelation::Inside,
                                            span: EdgeSpan::Stretch,
                                            ..
                                        } => {}
                                        RelativeGeometry::Edge {
                                            relation: EdgeRelation::Outside,
                                            ..
                                        } => {
                                            return Err(DockValidationError::new(
                                                &scope,
                                                "MakeRoom slots require EdgeRelation::Inside (use Observe mode for Outside)",
                                            ));
                                        }
                                        RelativeGeometry::Edge {
                                            span: EdgeSpan::Length(_),
                                            ..
                                        } => {
                                            return Err(DockValidationError::new(
                                                &scope,
                                                "MakeRoom slots require EdgeSpan::Stretch (use Observe mode for partial Length)",
                                            ));
                                        }
                                        RelativeGeometry::Free { .. } => {
                                            return Err(DockValidationError::new(
                                                &scope,
                                                "MakeRoom slots do not support Free geometry (use Observe mode instead)",
                                            ));
                                        }
                                    }
                                }
                                AppAnchorMode::Observe => {
                                    if matches!(
                                        geometry,
                                        RelativeGeometry::Edge {
                                            relation: EdgeRelation::Inside,
                                            ..
                                        }
                                    ) {
                                        return Err(DockValidationError::new(
                                            &scope,
                                            "Observe App anchors cannot use EdgeRelation::Inside; use Free with allow_overlap: true for intentional overlay",
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
