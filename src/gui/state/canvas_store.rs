use super::*;

/// Last Apply / Launch & Arrange / Preview result, shown in the results panel.
#[derive(Default)]
pub struct ApplyResultsStore {
    pub apply: Option<ApplyDtoOrInactive>,
    pub preview: Option<PreviewDto>,
}

/// Apply can answer with a full result or an "inactive" marker when the
/// layout is disabled.
#[derive(Clone, Debug)]
pub enum ApplyDtoOrInactive {
    Applied(ApplyResultDto),
    Inactive,
}

impl ApplyResultsStore {
    pub fn dismiss(&mut self) {
        self.apply = None;
        self.preview = None;
    }
}

/* ============================ canvas state =============================== */

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CanvasMode {
    #[default]
    Layout,
    Draw,
}

/// In-progress pointer interaction on the zone canvas. Previews are local
/// only; the backend is committed to exactly once, on pointer release.
/// Edge/shared previews are computed from the base rects captured at
/// pointer-down, so a mid-drag snapshot refresh cannot rebase the drag.
#[derive(Clone, Debug)]
pub enum Interaction {
    Move {
        zone_id: i32,
        start_pct: (f32, f32),
        orig: RectPct,
        preview: RectPct,
    },
    EdgeResize {
        zone_id: i32,
        axis: Axis2,
        edge: Edge,
        /// Zone rect at pointer-down (drag base).
        base: ZoneRect,
        preview: RectPct,
    },
    SharedResize {
        boundary: SharedBoundary,
        /// All zone rects at pointer-down (drag base).
        base_zones: Vec<ZoneRect>,
        preview_at: f32,
        changes: Vec<(i32, RectPct)>,
    },
    Draw {
        start_pct: (f32, f32),
        current_pct: (f32, f32),
    },
}

/// Open context menu on the canvas (mouse right-click or keyboard).
/// Position is relative to the canvas origin, in pixels.
#[derive(Clone, Copy, Debug)]
pub struct ContextMenuState {
    /// Zone the menu targets (`None` = background menu).
    pub zone_id: Option<i32>,
    pub x: f32,
    pub y: f32,
}

/// Canvas-local state (selection is local by design — see plan §6.10; the
/// backend selection is only a post-undo/redo fallback).
pub struct CanvasStore {
    pub focus: FocusHandle,
    pub selected_zone: Option<i32>,
    pub mode: CanvasMode,
    pub show_gap: bool,
    pub merge_source: Option<i32>,
    pub merge_armed: bool,
    /// Last hit-test target under the pointer (cursor + context menu).
    pub hover: Option<crate::core::ui_core::geometry::HitTarget>,
    /// Open context menu (mouse or keyboard), if any.
    pub context_menu: Option<ContextMenuState>,
    pub split_ratio: f32,
    pub interaction: Option<Interaction>,
    /// Rects committed locally but not yet confirmed by a snapshot. Cleared
    /// by the bridge on the next snapshot apply (which carries the
    /// committed geometry), so they only bridge the one-frame gap.
    pub optimistic: Vec<(i32, RectPct)>,
}

impl CanvasStore {
    pub fn new(cx: &mut App) -> Self {
        Self {
            focus: cx.focus_handle(),
            selected_zone: None,
            mode: CanvasMode::Layout,
            show_gap: false,
            merge_source: None,
            merge_armed: false,
            hover: None,
            context_menu: None,
            split_ratio: 0.5,
            interaction: None,
            optimistic: Vec::new(),
        }
    }
}
