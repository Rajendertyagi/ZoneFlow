//! Dock configuration schema v3 defaults and validation (Layer 1).
//!
//! Zero HWNDs, PIDs, or runtime transaction state are ever persisted here.

use super::schema::{default_true, LaunchMode};
use crate::core::contracts::dto::RectDto;
use crate::core::dock::DockSide;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Maximum number of dock slots persisted in `DockConfig`.
pub const MAX_DOCK_SLOTS: usize = 8;

/// Sizing unit for a dock slot's thickness along its screen edge.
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

/// Persisted configuration for one screen-edge dock slot.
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
        }
    }
}

impl DockSlotConfig {
    /// Clamp and sanitize all persisted fields idempotently.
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

    /// Resolve this slot's requested thickness in pixels for a given axis span.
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

/// Top-level persisted Dock configuration (`AppConfig::dock`, schema v3).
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
}

impl Default for DockConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_retile_on_dock_change: true,
            restore_on_exit: true,
            drag_undock_threshold_px: default_drag_undock_threshold_px(),
            slots: Vec::new(),
        }
    }
}

impl DockConfig {
    /// Clamp global settings, cap slots at [`MAX_DOCK_SLOTS`], enforce unique
    /// non-empty slot IDs, and validate every slot idempotently.
    pub fn validate(&mut self) {
        self.drag_undock_threshold_px = self.drag_undock_threshold_px.clamp(16, 200);
        if self.slots.len() > MAX_DOCK_SLOTS {
            self.slots.truncate(MAX_DOCK_SLOTS);
        }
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
    }
}
