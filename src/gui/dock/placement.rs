//! Pure placement defaults, mode-compatibility checks, tolerant numeric parsing,
//! and per-slot placement controls for `View::Dock` (Stage 2 M3-B).

use super::*;
use crate::core::config::{
    AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, DockAnchorRef, DockLength, DockOffset,
    DockPlacement, EdgeAlignment, EdgeRelation, EdgeSpan, MonitorSelector, PointFraction,
    RelativeDestination, RelativeGeometry,
};

/// Top-level placement mode for the per-slot segmented selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlacementMode {
    ScreenEdge,
    Monitor,
    App,
}

impl PlacementMode {
    pub(crate) fn from_placement(placement: &DockPlacement) -> Self {
        match placement {
            DockPlacement::ScreenEdge => Self::ScreenEdge,
            DockPlacement::Relative {
                anchor: DockAnchorRef::Monitor { .. },
                ..
            } => Self::Monitor,
            DockPlacement::Relative {
                anchor: DockAnchorRef::App { .. },
                ..
            } => Self::App,
        }
    }
}

/// Pure placement seeder guaranteed to produce a `DockConfig::validate_strict()`-valid
/// placement for any target mode.
pub(crate) fn seed_placement_for_mode(
    mode: PlacementMode,
    anchors: &[AppAnchorConfig],
) -> DockPlacement {
    match mode {
        PlacementMode::ScreenEdge => DockPlacement::ScreenEdge,
        PlacementMode::Monitor => DockPlacement::Relative {
            anchor: DockAnchorRef::Monitor {
                selector: MonitorSelector::Primary,
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Inside,
                thickness: DockLength::Px(320),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 200,
            min_height_px: 150,
            hide_with_target: false,
            on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
        },
        PlacementMode::App => {
            let first = anchors.first();
            let anchor_id = first.map(|a| a.id.clone()).unwrap_or_default();
            let is_make_room = first.is_some_and(|a| a.mode == AppAnchorMode::MakeRoom);
            let (relation, gap) = if is_make_room {
                (EdgeRelation::Inside, DockLength::Px(0))
            } else {
                (EdgeRelation::Outside, DockLength::Px(8))
            };
            DockPlacement::Relative {
                anchor: DockAnchorRef::App { anchor_id },
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Right,
                    relation,
                    thickness: DockLength::Px(320),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Center,
                    along_offset: DockOffset::Px(0),
                    gap,
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 200,
                min_height_px: 150,
                hide_with_target: false,
                on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
            }
        }
    }
}

/// Returns `true` iff `placement` satisfies the strict invariants for an `AppAnchorMode`.
pub(crate) fn placement_compatible_with_anchor_mode(
    placement: &DockPlacement,
    mode: AppAnchorMode,
) -> bool {
    let DockPlacement::Relative {
        geometry,
        destination,
        ..
    } = placement
    else {
        return true;
    };
    match mode {
        AppAnchorMode::MakeRoom => {
            matches!(
                geometry,
                RelativeGeometry::Edge {
                    relation: EdgeRelation::Inside,
                    span: EdgeSpan::Stretch,
                    ..
                }
            ) && matches!(destination, RelativeDestination::AnchorMonitor)
        }
        AppAnchorMode::Observe => !matches!(
            geometry,
            RelativeGeometry::Edge {
                relation: EdgeRelation::Inside,
                ..
            }
        ),
    }
}

/// Normalize an existing `DockPlacement::Relative` to satisfy `target_mode` while
/// preserving compatible user parameters (`side`, `thickness`, `gap`, `min_*`, behavior).
/// Kept distinct from `seed_placement_for_mode` because preservation rules differ from
/// fresh seeding.
pub(crate) fn normalize_placement_for_anchor_mode(
    placement: &DockPlacement,
    target_anchor_id: &str,
    target_mode: AppAnchorMode,
) -> DockPlacement {
    let DockPlacement::Relative {
        geometry,
        destination,
        min_width_px,
        min_height_px,
        hide_with_target,
        on_anchor_maximize,
        ..
    } = placement.clone()
    else {
        return placement.clone();
    };

    let (norm_geom, norm_dest) = match target_mode {
        AppAnchorMode::MakeRoom => {
            let edge = match geometry {
                RelativeGeometry::Edge {
                    side,
                    thickness,
                    alignment,
                    along_offset,
                    gap,
                    ..
                } => RelativeGeometry::Edge {
                    side,
                    relation: EdgeRelation::Inside,
                    thickness,
                    span: EdgeSpan::Stretch,
                    alignment,
                    along_offset,
                    gap,
                },
                RelativeGeometry::Free { .. } => RelativeGeometry::Edge {
                    side: DockSide::Right,
                    relation: EdgeRelation::Inside,
                    thickness: DockLength::Px(320),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Center,
                    along_offset: DockOffset::Px(0),
                    gap: DockLength::Px(0),
                },
            };
            (edge, RelativeDestination::AnchorMonitor)
        }
        AppAnchorMode::Observe => {
            let geom = match geometry {
                RelativeGeometry::Edge {
                    side,
                    relation: EdgeRelation::Inside,
                    thickness,
                    span,
                    alignment,
                    along_offset,
                    gap,
                } => RelativeGeometry::Edge {
                    side,
                    relation: EdgeRelation::Outside,
                    thickness,
                    span,
                    alignment,
                    along_offset,
                    gap,
                },
                other => other,
            };
            (geom, destination)
        }
    };

    DockPlacement::Relative {
        anchor: DockAnchorRef::App {
            anchor_id: target_anchor_id.to_string(),
        },
        geometry: norm_geom,
        destination: norm_dest,
        min_width_px,
        min_height_px,
        hide_with_target,
        on_anchor_maximize,
    }
}

/// Format a cached monitor for display using its CCD friendly name when available,
/// falling back to resolution + `display_name` (`szDevice`).
pub(crate) fn format_monitor_label(m: &CachedMonitorDto) -> String {
    let res = format!("{}×{}", m.work_area.w, m.work_area.h);
    let base = match m.friendly_name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => format!("{name} ({res})"),
        _ => format!("{res} ({})", m.display_name),
    };
    if m.is_primary {
        format!("{base} · Primary")
    } else {
        base
    }
}

/// Tolerant parser for `DockLength` (accepts `"320"`, `"320px"`, `"25%"`, `"25"` when percent).
pub(crate) fn parse_dock_length(raw: &str, as_percent: bool) -> Option<DockLength> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(pct_str) = trimmed.strip_suffix('%') {
        let v: f32 = pct_str.trim().parse().ok()?;
        if !v.is_finite() || v <= 0.0 || v > 100.0 {
            return None;
        }
        return Some(DockLength::Percent(v));
    }
    let num_str = trimmed
        .strip_suffix("px")
        .or_else(|| trimmed.strip_suffix("PX"))
        .unwrap_or(trimmed)
        .trim();
    if as_percent {
        let v: f32 = num_str.parse().ok()?;
        if !v.is_finite() || v <= 0.0 || v > 100.0 {
            return None;
        }
        Some(DockLength::Percent(v))
    } else {
        let v: f32 = num_str.parse().ok()?;
        if !v.is_finite() || v < 0.0 || v > 16_384.0 {
            return None;
        }
        Some(DockLength::Px(v.round() as i32))
    }
}

/// Tolerant parser for `DockOffset` (accepts signed px or %).
pub(crate) fn parse_dock_offset(raw: &str, as_percent: bool) -> Option<DockOffset> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(pct_str) = trimmed.strip_suffix('%') {
        let v: f32 = pct_str.trim().parse().ok()?;
        if !v.is_finite() || v.abs() > 200.0 {
            return None;
        }
        return Some(DockOffset::Percent(v));
    }
    let num_str = trimmed
        .strip_suffix("px")
        .or_else(|| trimmed.strip_suffix("PX"))
        .unwrap_or(trimmed)
        .trim();
    if as_percent {
        let v: f32 = num_str.parse().ok()?;
        if !v.is_finite() || v.abs() > 200.0 {
            return None;
        }
        Some(DockOffset::Percent(v))
    } else {
        let v: f32 = num_str.parse().ok()?;
        if !v.is_finite() || v.abs() > 16_384.0 {
            return None;
        }
        Some(DockOffset::Px(v.round() as i32))
    }
}

pub(crate) fn parse_i32_clamped(raw: &str, min: i32, max: i32) -> Option<i32> {
    let trimmed = raw
        .trim()
        .strip_suffix("px")
        .or_else(|| raw.trim().strip_suffix("PX"))
        .unwrap_or(raw.trim())
        .trim();
    let v: f32 = trimmed.parse().ok()?;
    if !v.is_finite() {
        return None;
    }
    Some((v.round() as i32).clamp(min, max))
}

pub(crate) fn format_dock_length(len: DockLength) -> String {
    match len {
        DockLength::Px(px) => px.to_string(),
        DockLength::Percent(p) => format!("{p:.0}%"),
    }
}

pub(crate) fn format_dock_offset(off: DockOffset) -> String {
    match off {
        DockOffset::Px(px) => px.to_string(),
        DockOffset::Percent(p) => format!("{p:.0}%"),
    }
}

/// 9-point grid preset coordinates (row-major: TL, TC, TR, ML, C, MR, BL, BC, BR).
pub(crate) const NINE_POINT_PRESETS: [(&str, f32, f32); 9] = [
    ("TL", 0.0, 0.0),
    ("TC", 0.5, 0.0),
    ("TR", 1.0, 0.0),
    ("ML", 0.0, 0.5),
    ("C", 0.5, 0.5),
    ("MR", 1.0, 0.5),
    ("BL", 0.0, 1.0),
    ("BC", 0.5, 1.0),
    ("BR", 1.0, 1.0),
];

/// Apply a 9-point grid preset to a `RelativeGeometry::Free`, preserving width/height/overlap.
pub(crate) fn apply_9point_preset(
    preset_idx: usize,
    geom: &RelativeGeometry,
) -> Option<RelativeGeometry> {
    let &(_, x, y) = NINE_POINT_PRESETS.get(preset_idx)?;
    if let RelativeGeometry::Free {
        width,
        height,
        allow_overlap,
        ..
    } = geom
    {
        Some(RelativeGeometry::Free {
            anchor_point: PointFraction { x, y },
            self_point: PointFraction { x, y },
            offset_x: DockOffset::Px(0),
            offset_y: DockOffset::Px(0),
            width: *width,
            height: *height,
            allow_overlap: *allow_overlap,
        })
    } else {
        None
    }
}

/// Render the placement configuration section inside a slot card.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_placement_section(
    state: &DockViewState,
    dock_view: Entity<DockViewState>,
    slot: &DockSlotConfig,
    rt: Option<&DockSlotRuntimeDto>,
    anchors: &[AppAnchorConfig],
    draft_rev: u64,
    picker: Entity<PickerState>,
    editor_store: Entity<EditorStore>,
    cx: &App,
) -> AnyElement {
    let slot_id = slot.id.clone();
    let mode = PlacementMode::from_placement(&slot.placement);
    let mut rows: Vec<AnyElement> = Vec::new();

    // 1. Segmented Placement Mode selector: Screen Edge | Monitor | App Window
    let has_anchors = !anchors.is_empty();
    let anchors_for_app = anchors.to_vec();
    let id_se = slot_id.clone();
    let id_mon = slot_id.clone();
    let id_app = slot_id.clone();

    let mut mode_row = div()
        .h_flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(Label::new("Placement:"))
        .child(
            Button::new(format!("dock-mode-se-{slot_id}"))
                .label("Screen Edge")
                .small()
                .selected(mode == PlacementMode::ScreenEdge)
                .on_click(move |_, _, cx| {
                    if mode != PlacementMode::ScreenEdge {
                        dispatch_slot_patch(
                            id_se.clone(),
                            Some(draft_rev),
                            DockSlotPatchDto {
                                placement: Some(seed_placement_for_mode(
                                    PlacementMode::ScreenEdge,
                                    &[],
                                )),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }
                }),
        )
        .child(
            Button::new(format!("dock-mode-mon-{slot_id}"))
                .label("Monitor")
                .small()
                .selected(mode == PlacementMode::Monitor)
                .on_click(move |_, _, cx| {
                    if mode != PlacementMode::Monitor {
                        dispatch_slot_patch(
                            id_mon.clone(),
                            Some(draft_rev),
                            DockSlotPatchDto {
                                placement: Some(seed_placement_for_mode(
                                    PlacementMode::Monitor,
                                    &[],
                                )),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }
                }),
        )
        .child(
            Button::new(format!("dock-mode-app-{slot_id}"))
                .label("App Window")
                .small()
                .selected(mode == PlacementMode::App)
                .disabled(!has_anchors)
                .on_click(move |_, _, cx| {
                    if mode != PlacementMode::App && !anchors_for_app.is_empty() {
                        dispatch_slot_patch(
                            id_app.clone(),
                            Some(draft_rev),
                            DockSlotPatchDto {
                                placement: Some(seed_placement_for_mode(
                                    PlacementMode::App,
                                    &anchors_for_app,
                                )),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }
                }),
        );

    if !has_anchors {
        let anchor_count = anchors.len();
        mode_row = mode_row
            .child(
                Label::new("Create an App Anchor first to use App Window mode.")
                    .text_color(cx.theme().muted_foreground),
            )
            .child(
                Button::new(format!("dock-quick-add-anchor-{slot_id}"))
                    .label("+ Create Anchor")
                    .small()
                    .on_click(move |_, _, cx| {
                        anchors::dispatch_create_default_anchor(anchor_count, cx);
                    }),
            );
    }
    rows.push(mode_row.into_any_element());

    // 2. Relative placement controls (only when DockPlacement::Relative)
    let DockPlacement::Relative {
        anchor,
        geometry,
        destination,
        min_width_px,
        min_height_px,
        hide_with_target,
        on_anchor_maximize,
    } = &slot.placement
    else {
        return div().v_flex().gap_2().children(rows).into_any_element();
    };

    let is_monitor_anchor = matches!(anchor, DockAnchorRef::Monitor { .. });
    let app_anchor_mode = match anchor {
        DockAnchorRef::App { anchor_id } => {
            anchors.iter().find(|a| a.id == *anchor_id).map(|a| a.mode)
        }
        DockAnchorRef::Monitor { .. } => None,
    };
    let is_make_room = app_anchor_mode == Some(AppAnchorMode::MakeRoom);
    let is_observe = app_anchor_mode == Some(AppAnchorMode::Observe);

    // 2a. Anchor target selector (Monitor selector or App anchor selector)
    match anchor {
        DockAnchorRef::Monitor { selector } => {
            let mut mon_btns: Vec<AnyElement> = Vec::new();
            for (key, lbl, sel) in [
                ("primary", "Primary", MonitorSelector::Primary),
                ("on-attach", "On Attach", MonitorSelector::OnAttach),
            ] {
                let id_c = slot_id.clone();
                let mut next = slot.placement.clone();
                if let DockPlacement::Relative { anchor, .. } = &mut next {
                    *anchor = DockAnchorRef::Monitor {
                        selector: sel.clone(),
                    };
                }
                mon_btns.push(
                    Button::new(format!("dock-mon-sel-{slot_id}-{key}"))
                        .label(lbl)
                        .small()
                        .selected(*selector == sel)
                        .on_click(move |_, _, cx| {
                            dispatch_slot_patch(
                                id_c.clone(),
                                Some(draft_rev),
                                DockSlotPatchDto {
                                    placement: Some(next.clone()),
                                    ..DockSlotPatchDto::default()
                                },
                                cx,
                            );
                        })
                        .into_any_element(),
                );
            }
            for (m_idx, m) in state.monitors.iter().enumerate() {
                let id_c = slot_id.clone();
                let sel = MonitorSelector::Fixed {
                    display_name: m.display_name.clone(),
                };
                let mut next = slot.placement.clone();
                if let DockPlacement::Relative { anchor, .. } = &mut next {
                    *anchor = DockAnchorRef::Monitor {
                        selector: sel.clone(),
                    };
                }
                mon_btns.push(
                    Button::new(format!("dock-mon-fix-{slot_id}-{m_idx}"))
                        .label(format_monitor_label(m))
                        .small()
                        .selected(*selector == sel)
                        .on_click(move |_, _, cx| {
                            dispatch_slot_patch(
                                id_c.clone(),
                                Some(draft_rev),
                                DockSlotPatchDto {
                                    placement: Some(next.clone()),
                                    ..DockSlotPatchDto::default()
                                },
                                cx,
                            );
                        })
                        .into_any_element(),
                );
            }
            if let MonitorSelector::Fixed { display_name } = selector {
                if !state
                    .monitors
                    .iter()
                    .any(|m| m.display_name == *display_name)
                {
                    mon_btns.push(pill(
                        &format!("{display_name} (disconnected)"),
                        Tag::warning(),
                        cx.theme().warning_foreground,
                    ));
                    let id_c = slot_id.clone();
                    let fallback_sel = state
                        .monitors
                        .iter()
                        .find(|m| m.is_primary)
                        .or_else(|| state.monitors.first())
                        .map(|m| MonitorSelector::Fixed {
                            display_name: m.display_name.clone(),
                        })
                        .unwrap_or(MonitorSelector::Primary);
                    let mut next = slot.placement.clone();
                    if let DockPlacement::Relative { anchor, .. } = &mut next {
                        *anchor = DockAnchorRef::Monitor {
                            selector: fallback_sel,
                        };
                    }
                    mon_btns.push(
                        Button::new(format!("dock-mon-reselect-{slot_id}"))
                            .label("Reselect")
                            .small()
                            .on_click(move |_, _, cx| {
                                dispatch_slot_patch(
                                    id_c.clone(),
                                    Some(draft_rev),
                                    DockSlotPatchDto {
                                        placement: Some(next.clone()),
                                        ..DockSlotPatchDto::default()
                                    },
                                    cx,
                                );
                            })
                            .into_any_element(),
                    );
                }
            }
            {
                let dv_refresh = dock_view.clone();
                let is_loading = state.monitors_loading;
                mon_btns.push(
                    Button::new(format!("dock-mon-refresh-{slot_id}"))
                        .label(if is_loading {
                            "Refreshing..."
                        } else {
                            "Refresh"
                        })
                        .ghost()
                        .small()
                        .disabled(is_loading)
                        .on_click(move |_, _, cx| {
                            dv_refresh.update(cx, |st, cx| st.force_refresh_monitors(cx));
                        })
                        .into_any_element(),
                );
            }
            rows.push(
                div()
                    .h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(Label::new("Monitor:"))
                    .children(mon_btns)
                    .into_any_element(),
            );
        }
        DockAnchorRef::App { anchor_id } => {
            let mut anchor_btns: Vec<AnyElement> = Vec::new();
            for a in anchors {
                let id_c = slot_id.clone();
                let active = a.id == *anchor_id;
                let normalized =
                    normalize_placement_for_anchor_mode(&slot.placement, &a.id, a.mode);
                let mode_tag = match a.mode {
                    AppAnchorMode::Observe => "Observe",
                    AppAnchorMode::MakeRoom => "Make-Room",
                };
                anchor_btns.push(
                    Button::new(format!("dock-anchor-pick-{slot_id}-{}", a.id))
                        .label(format!("{} ({mode_tag})", a.name))
                        .small()
                        .selected(active)
                        .on_click(move |_, _, cx| {
                            dispatch_slot_patch(
                                id_c.clone(),
                                Some(draft_rev),
                                DockSlotPatchDto {
                                    placement: Some(normalized.clone()),
                                    ..DockSlotPatchDto::default()
                                },
                                cx,
                            );
                        })
                        .into_any_element(),
                );
            }
            rows.push(
                div()
                    .h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(Label::new("Anchor:"))
                    .children(anchor_btns)
                    .into_any_element(),
            );
            if let Some(m) = app_anchor_mode {
                if !placement_compatible_with_anchor_mode(&slot.placement, m) {
                    let id_norm = slot_id.clone();
                    let norm_p = normalize_placement_for_anchor_mode(&slot.placement, anchor_id, m);
                    rows.push(
                        div()
                            .h_flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                Label::new(
                                    "Current geometry is incompatible with this anchor's mode.",
                                )
                                .text_color(cx.theme().danger),
                            )
                            .child(
                                Button::new(format!("dock-norm-compat-{slot_id}"))
                                    .label("Normalize Placement")
                                    .small()
                                    .on_click(move |_, _, cx| {
                                        dispatch_slot_patch(
                                            id_norm.clone(),
                                            Some(draft_rev),
                                            DockSlotPatchDto {
                                                placement: Some(norm_p.clone()),
                                                ..DockSlotPatchDto::default()
                                            },
                                            cx,
                                        );
                                    }),
                            )
                            .into_any_element(),
                    );
                }
            }
        }
    }

    // 2b. Geometry mode: Edge vs Free
    let is_edge = matches!(geometry, RelativeGeometry::Edge { .. });
    {
        let id_edge = slot_id.clone();
        let id_free = slot_id.clone();
        let mut to_edge = slot.placement.clone();
        if let DockPlacement::Relative { geometry, .. } = &mut to_edge {
            let rel = if is_monitor_anchor || is_make_room {
                EdgeRelation::Inside
            } else {
                EdgeRelation::Outside
            };
            *geometry = RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: rel,
                thickness: DockLength::Px(320),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Center,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            };
        }
        let mut to_free = slot.placement.clone();
        if let DockPlacement::Relative { geometry, .. } = &mut to_free {
            *geometry = RelativeGeometry::Free {
                anchor_point: PointFraction { x: 1.0, y: 0.0 },
                self_point: PointFraction { x: 1.0, y: 0.0 },
                offset_x: DockOffset::Px(0),
                offset_y: DockOffset::Px(0),
                width: DockLength::Px(360),
                height: DockLength::Px(480),
                allow_overlap: true,
            };
        }
        let mut geom_mode_row = div()
            .h_flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(Label::new("Geometry:"))
            .child(
                Button::new(format!("dock-geom-edge-{slot_id}"))
                    .label("Edge")
                    .small()
                    .selected(is_edge)
                    .on_click(move |_, _, cx| {
                        if !is_edge {
                            dispatch_slot_patch(
                                id_edge.clone(),
                                Some(draft_rev),
                                DockSlotPatchDto {
                                    placement: Some(to_edge.clone()),
                                    ..DockSlotPatchDto::default()
                                },
                                cx,
                            );
                        }
                    }),
            )
            .child(
                Button::new(format!("dock-geom-free-{slot_id}"))
                    .label("Free")
                    .small()
                    .selected(!is_edge)
                    .disabled(is_make_room)
                    .on_click(move |_, _, cx| {
                        if is_edge && !is_make_room {
                            dispatch_slot_patch(
                                id_free.clone(),
                                Some(draft_rev),
                                DockSlotPatchDto {
                                    placement: Some(to_free.clone()),
                                    ..DockSlotPatchDto::default()
                                },
                                cx,
                            );
                        }
                    }),
            );
        if is_make_room {
            geom_mode_row = geom_mode_row.child(
                Label::new("Make-Room requires Edge (Inside, Stretch)")
                    .text_color(cx.theme().muted_foreground),
            );
        }
        rows.push(geom_mode_row.into_any_element());
    }

    // 2c. Geometry-specific controls
    match geometry {
        RelativeGeometry::Edge {
            side,
            relation,
            thickness,
            span,
            alignment,
            along_offset: _,
            gap: _,
        } => {
            // Side + Relation
            let side_btns: Vec<AnyElement> = [
                DockSide::Left,
                DockSide::Right,
                DockSide::Top,
                DockSide::Bottom,
            ]
            .into_iter()
            .map(|s| {
                let id_c = slot_id.clone();
                let mut next = slot.placement.clone();
                if let DockPlacement::Relative {
                    geometry: RelativeGeometry::Edge { side, .. },
                    ..
                } = &mut next
                {
                    *side = s;
                }
                Button::new(format!("dock-rel-side-{slot_id}-{s:?}"))
                    .label(side_label(s))
                    .small()
                    .selected(*side == s)
                    .on_click(move |_, _, cx| {
                        dispatch_slot_patch(
                            id_c.clone(),
                            Some(draft_rev),
                            DockSlotPatchDto {
                                placement: Some(next.clone()),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    })
                    .into_any_element()
            })
            .collect();

            let mut rel_inside = slot.placement.clone();
            if let DockPlacement::Relative {
                geometry: RelativeGeometry::Edge { relation, .. },
                ..
            } = &mut rel_inside
            {
                *relation = EdgeRelation::Inside;
            }
            let mut rel_outside = slot.placement.clone();
            if let DockPlacement::Relative {
                geometry: RelativeGeometry::Edge { relation, .. },
                ..
            } = &mut rel_outside
            {
                *relation = EdgeRelation::Outside;
            }
            let id_in = slot_id.clone();
            let id_out = slot_id.clone();

            rows.push(
                div()
                    .h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(Label::new("Side:"))
                    .children(side_btns)
                    .child(Label::new("Relation:"))
                    .child(
                        Button::new(format!("dock-rel-inside-{slot_id}"))
                            .label("Inside")
                            .small()
                            .selected(*relation == EdgeRelation::Inside)
                            .disabled(is_observe)
                            .on_click(move |_, _, cx| {
                                dispatch_slot_patch(
                                    id_in.clone(),
                                    Some(draft_rev),
                                    DockSlotPatchDto {
                                        placement: Some(rel_inside.clone()),
                                        ..DockSlotPatchDto::default()
                                    },
                                    cx,
                                );
                            }),
                    )
                    .child(
                        Button::new(format!("dock-rel-outside-{slot_id}"))
                            .label("Outside")
                            .small()
                            .selected(*relation == EdgeRelation::Outside)
                            .disabled(is_monitor_anchor || is_make_room)
                            .on_click(move |_, _, cx| {
                                dispatch_slot_patch(
                                    id_out.clone(),
                                    Some(draft_rev),
                                    DockSlotPatchDto {
                                        placement: Some(rel_outside.clone()),
                                        ..DockSlotPatchDto::default()
                                    },
                                    cx,
                                );
                            }),
                    )
                    .into_any_element(),
            );

            // Span + Alignment
            let span_btns: Vec<AnyElement> = [
                ("stretch", "Stretch", EdgeSpan::Stretch),
                ("fixed", "Fixed", EdgeSpan::Length(DockLength::Px(400))),
            ]
            .into_iter()
            .map(|(k, lbl, next_span)| {
                let is_cur = matches!(
                    (span, &next_span),
                    (EdgeSpan::Stretch, EdgeSpan::Stretch)
                        | (EdgeSpan::Length(_), EdgeSpan::Length(_))
                );
                let id_c = slot_id.clone();
                let mut next = slot.placement.clone();
                if let DockPlacement::Relative {
                    geometry: RelativeGeometry::Edge { span, .. },
                    ..
                } = &mut next
                {
                    *span = next_span;
                }
                Button::new(format!("dock-rel-span-{slot_id}-{k}"))
                    .label(lbl)
                    .small()
                    .selected(is_cur)
                    .disabled(is_make_room && k != "stretch")
                    .on_click(move |_, _, cx| {
                        dispatch_slot_patch(
                            id_c.clone(),
                            Some(draft_rev),
                            DockSlotPatchDto {
                                placement: Some(next.clone()),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    })
                    .into_any_element()
            })
            .collect();

            let align_btns: Vec<AnyElement> = [
                ("Start", EdgeAlignment::Start),
                ("Center", EdgeAlignment::Center),
                ("End", EdgeAlignment::End),
            ]
            .into_iter()
            .map(|(lbl, a)| {
                let id_c = slot_id.clone();
                let mut next = slot.placement.clone();
                if let DockPlacement::Relative {
                    geometry: RelativeGeometry::Edge { alignment, .. },
                    ..
                } = &mut next
                {
                    *alignment = a;
                }
                Button::new(format!("dock-rel-align-{slot_id}-{lbl}"))
                    .label(lbl)
                    .small()
                    .selected(*alignment == a)
                    .on_click(move |_, _, cx| {
                        dispatch_slot_patch(
                            id_c.clone(),
                            Some(draft_rev),
                            DockSlotPatchDto {
                                placement: Some(next.clone()),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    })
                    .into_any_element()
            })
            .collect();

            let thickness_is_pct = matches!(thickness, DockLength::Percent(_));
            let id_unit = slot_id.clone();
            let mut toggle_thick_unit = slot.placement.clone();
            if let DockPlacement::Relative {
                geometry: RelativeGeometry::Edge { thickness, .. },
                ..
            } = &mut toggle_thick_unit
            {
                *thickness = if thickness_is_pct {
                    DockLength::Px(320)
                } else {
                    DockLength::Percent(25.0)
                };
            }

            rows.push(
                div()
                    .h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(Label::new("Span:"))
                    .children(span_btns)
                    .child(Label::new("Align:"))
                    .children(align_btns)
                    .child(
                        Button::new(format!("dock-rel-thick-unit-{slot_id}"))
                            .label(if thickness_is_pct {
                                "Thickness: % → px"
                            } else {
                                "Thickness: px → %"
                            })
                            .small()
                            .on_click(move |_, _, cx| {
                                dispatch_slot_patch(
                                    id_unit.clone(),
                                    Some(draft_rev),
                                    DockSlotPatchDto {
                                        placement: Some(toggle_thick_unit.clone()),
                                        ..DockSlotPatchDto::default()
                                    },
                                    cx,
                                );
                            }),
                    )
                    .into_any_element(),
            );
        }
        RelativeGeometry::Free {
            anchor_point,
            allow_overlap,
            ..
        } => {
            // 9-point grid preset buttons
            let mut grid_rows: Vec<AnyElement> = Vec::new();
            for row_i in 0..3 {
                let mut row_btns: Vec<AnyElement> = Vec::new();
                for col_i in 0..3 {
                    let idx = row_i * 3 + col_i;
                    let (lbl, px_f, py_f) = NINE_POINT_PRESETS[idx];
                    let active = (anchor_point.x - px_f).abs() < 0.01
                        && (anchor_point.y - py_f).abs() < 0.01;
                    let id_c = slot_id.clone();
                    let mut next = slot.placement.clone();
                    if let Some(g) = apply_9point_preset(idx, geometry) {
                        if let DockPlacement::Relative { geometry, .. } = &mut next {
                            *geometry = g;
                        }
                    }
                    row_btns.push(
                        Button::new(format!("dock-9pt-{slot_id}-{lbl}"))
                            .label(lbl)
                            .small()
                            .selected(active)
                            .on_click(move |_, _, cx| {
                                dispatch_slot_patch(
                                    id_c.clone(),
                                    Some(draft_rev),
                                    DockSlotPatchDto {
                                        placement: Some(next.clone()),
                                        ..DockSlotPatchDto::default()
                                    },
                                    cx,
                                );
                            })
                            .into_any_element(),
                    );
                }
                grid_rows.push(div().h_flex().gap_1().children(row_btns).into_any_element());
            }

            let id_ov = slot_id.clone();
            let base_p = slot.placement.clone();
            rows.push(
                div()
                    .h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_4()
                    .child(
                        div()
                            .v_flex()
                            .gap_1()
                            .child(Label::new("9-Point Preset:"))
                            .children(grid_rows),
                    )
                    .child(
                        Switch::new(format!("dock-rel-overlap-{slot_id}"))
                            .label("Allow overlap")
                            .checked(*allow_overlap)
                            .on_click(move |checked, _, cx| {
                                let mut next = base_p.clone();
                                if let DockPlacement::Relative {
                                    geometry: RelativeGeometry::Free { allow_overlap, .. },
                                    ..
                                } = &mut next
                                {
                                    *allow_overlap = *checked;
                                }
                                dispatch_slot_patch(
                                    id_ov.clone(),
                                    Some(draft_rev),
                                    DockSlotPatchDto {
                                        placement: Some(next),
                                        ..DockSlotPatchDto::default()
                                    },
                                    cx,
                                );
                            }),
                    )
                    .into_any_element(),
            );
        }
    }

    // 2d. Lazy Relative numeric inputs + Apply Geometry button
    if let Some(rel_in) = state
        .slot_inputs
        .get(&slot.id)
        .and_then(|s| s.relative_inputs.as_ref())
    {
        let id_apply = slot_id.clone();
        let base_placement = slot.placement.clone();
        let thick_in = rel_in.thickness_or_width.clone();
        let height_in = rel_in.height_or_span.clone();
        let off_x_in = rel_in.offset_x_or_along.clone();
        let off_y_in = rel_in.offset_y_or_gap.clone();
        let min_w_in = rel_in.min_width_px.clone();
        let min_h_in = rel_in.min_height_px.clone();

        let (lbl1, lbl2, lbl3, lbl4) = if is_edge {
            ("Thickness", "Fixed Span", "Along Offset", "Gap")
        } else {
            ("Width", "Height", "Offset X", "Offset Y")
        };

        rows.push(
            div()
                .h_flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(compact_input(lbl1, &rel_in.thickness_or_width))
                .child(compact_input(lbl2, &rel_in.height_or_span))
                .child(compact_input(lbl3, &rel_in.offset_x_or_along))
                .child(compact_input(lbl4, &rel_in.offset_y_or_gap))
                .child(compact_input("Min W", &rel_in.min_width_px))
                .child(compact_input("Min H", &rel_in.min_height_px))
                .child(
                    Button::new(format!("dock-rel-apply-geom-{slot_id}"))
                        .label("Apply Geometry")
                        .small()
                        .on_click(move |_, _, cx| {
                            let next = apply_relative_inputs_to_placement(
                                &base_placement,
                                &thick_in.read(cx).value(),
                                &height_in.read(cx).value(),
                                &off_x_in.read(cx).value(),
                                &off_y_in.read(cx).value(),
                                &min_w_in.read(cx).value(),
                                &min_h_in.read(cx).value(),
                            );
                            dispatch_slot_patch(
                                id_apply.clone(),
                                Some(draft_rev),
                                DockSlotPatchDto {
                                    placement: Some(next),
                                    ..DockSlotPatchDto::default()
                                },
                                cx,
                            );
                        }),
                )
                .into_any_element(),
        );
    }

    // 2e. Destination monitor selector (locked to AnchorMonitor for MakeRoom)
    {
        let mut dest_btns: Vec<AnyElement> = Vec::new();
        for (k, lbl, d) in [
            (
                "anchor-mon",
                "Anchor Monitor",
                RelativeDestination::AnchorMonitor,
            ),
            ("any-mon", "Any Work Area", RelativeDestination::AnyWorkArea),
        ] {
            let id_c = slot_id.clone();
            let mut next = slot.placement.clone();
            if let DockPlacement::Relative { destination, .. } = &mut next {
                *destination = d.clone();
            }
            dest_btns.push(
                Button::new(format!("dock-rel-dest-{slot_id}-{k}"))
                    .label(lbl)
                    .small()
                    .selected(*destination == d)
                    .disabled(is_make_room && k != "anchor-mon")
                    .on_click(move |_, _, cx| {
                        dispatch_slot_patch(
                            id_c.clone(),
                            Some(draft_rev),
                            DockSlotPatchDto {
                                placement: Some(next.clone()),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    })
                    .into_any_element(),
            );
        }
        for (m_idx, m) in state.monitors.iter().enumerate() {
            let id_c = slot_id.clone();
            let d = RelativeDestination::Fixed {
                display_name: m.display_name.clone(),
            };
            let mut next = slot.placement.clone();
            if let DockPlacement::Relative { destination, .. } = &mut next {
                *destination = d.clone();
            }
            dest_btns.push(
                Button::new(format!("dock-rel-dest-fix-{slot_id}-{m_idx}"))
                    .label(format_monitor_label(m))
                    .small()
                    .selected(*destination == d)
                    .disabled(is_make_room)
                    .on_click(move |_, _, cx| {
                        dispatch_slot_patch(
                            id_c.clone(),
                            Some(draft_rev),
                            DockSlotPatchDto {
                                placement: Some(next.clone()),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    })
                    .into_any_element(),
            );
        }
        rows.push(
            div()
                .h_flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(Label::new("Destination:"))
                .children(dest_btns)
                .into_any_element(),
        );
    }

    // 2f. Behavior options (hidden for Monitor anchors per validate_strict!)
    if !is_monitor_anchor {
        let id_hide = slot_id.clone();
        let base_hide = slot.placement.clone();
        let max_btns: Vec<AnyElement> = [
            (
                "Yield While Maximized",
                AnchorMaximizePolicy::YieldWhileMaximized,
            ),
            ("Keep Docked", AnchorMaximizePolicy::KeepDocked),
        ]
        .into_iter()
        .map(|(lbl, pol)| {
            let id_c = slot_id.clone();
            let mut next = slot.placement.clone();
            if let DockPlacement::Relative {
                on_anchor_maximize, ..
            } = &mut next
            {
                *on_anchor_maximize = pol;
            }
            Button::new(format!("dock-rel-maxpol-{slot_id}-{lbl}"))
                .label(lbl)
                .small()
                .selected(*on_anchor_maximize == pol)
                .on_click(move |_, _, cx| {
                    dispatch_slot_patch(
                        id_c.clone(),
                        Some(draft_rev),
                        DockSlotPatchDto {
                            placement: Some(next.clone()),
                            ..DockSlotPatchDto::default()
                        },
                        cx,
                    );
                })
                .into_any_element()
        })
        .collect();

        rows.push(
            div()
                .h_flex()
                .flex_wrap()
                .items_center()
                .gap_3()
                .child(
                    Switch::new(format!("dock-rel-hide-target-{slot_id}"))
                        .label("Hide with target")
                        .checked(*hide_with_target)
                        .on_click(move |checked, _, cx| {
                            let mut next = base_hide.clone();
                            if let DockPlacement::Relative {
                                hide_with_target, ..
                            } = &mut next
                            {
                                *hide_with_target = *checked;
                            }
                            dispatch_slot_patch(
                                id_hide.clone(),
                                Some(draft_rev),
                                DockSlotPatchDto {
                                    placement: Some(next),
                                    ..DockSlotPatchDto::default()
                                },
                                cx,
                            );
                        }),
                )
                .child(Label::new("On anchor maximize:"))
                .children(max_btns)
                .into_any_element(),
        );
    }

    // 2g. Capture Current Position action
    {
        let id_cap = slot_id.clone();
        let attached_id = rt.and_then(|r| r.attached_identity.clone());
        let has_attached = attached_id.is_some();
        rows.push(
            div()
                .h_flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    Button::new(format!("dock-capture-pos-{slot_id}"))
                        .label(if has_attached {
                            "Capture Current Position"
                        } else {
                            "Capture Position from Window…"
                        })
                        .small()
                        .on_click(move |_, _, cx| {
                            if let Some(identity) = attached_id.clone() {
                                run_command_capture(
                                    cx,
                                    CommandPayload::DockCaptureCurrentPosition {
                                        slot_id: id_cap.clone(),
                                        expected_draft_rev: Some(draft_rev),
                                        identity,
                                    },
                                    |app, res| match res {
                                        Ok(_) => push_info(app, "Captured window position."),
                                        Err(e) => {
                                            push_error(app, &format!("Capture failed: {e}"));
                                        }
                                    },
                                );
                            } else {
                                open_dock_picker(
                                    &picker,
                                    &editor_store,
                                    PickerTarget::DockCaptureWindow(id_cap.clone()),
                                    cx,
                                );
                            }
                        }),
                )
                .child(
                    Label::new(format!("Min {}×{} px", min_width_px, min_height_px))
                        .text_color(cx.theme().muted_foreground),
                )
                .into_any_element(),
        );
    }

    div().v_flex().gap_2().children(rows).into_any_element()
}

pub(crate) fn apply_relative_inputs_to_placement(
    base: &DockPlacement,
    thick_raw: &str,
    height_raw: &str,
    off_x_raw: &str,
    off_y_raw: &str,
    min_w_raw: &str,
    min_h_raw: &str,
) -> DockPlacement {
    let mut next = base.clone();
    if let DockPlacement::Relative {
        geometry,
        min_width_px,
        min_height_px,
        ..
    } = &mut next
    {
        if let Some(mw) = parse_i32_clamped(min_w_raw, 80, 3840) {
            *min_width_px = mw;
        }
        if let Some(mh) = parse_i32_clamped(min_h_raw, 80, 2160) {
            *min_height_px = mh;
        }
        match geometry {
            RelativeGeometry::Edge {
                thickness,
                span,
                along_offset,
                gap,
                ..
            } => {
                let thick_pct = matches!(thickness, DockLength::Percent(_));
                if let Some(t) = parse_dock_length(thick_raw, thick_pct) {
                    *thickness = t;
                }
                if let EdgeSpan::Length(cur_span) = span {
                    let span_pct = matches!(cur_span, DockLength::Percent(_));
                    if let Some(s) = parse_dock_length(height_raw, span_pct) {
                        *cur_span = s;
                    }
                }
                let along_pct = matches!(along_offset, DockOffset::Percent(_));
                if let Some(a) = parse_dock_offset(off_x_raw, along_pct) {
                    *along_offset = a;
                }
                let gap_pct = matches!(gap, DockLength::Percent(_));
                if let Some(g) = parse_dock_length(off_y_raw, gap_pct) {
                    *gap = g;
                }
            }
            RelativeGeometry::Free {
                offset_x,
                offset_y,
                width,
                height,
                ..
            } => {
                let w_pct = matches!(width, DockLength::Percent(_));
                if let Some(w) = parse_dock_length(thick_raw, w_pct) {
                    *width = w;
                }
                let h_pct = matches!(height, DockLength::Percent(_));
                if let Some(h) = parse_dock_length(height_raw, h_pct) {
                    *height = h;
                }
                let ox_pct = matches!(offset_x, DockOffset::Percent(_));
                if let Some(ox) = parse_dock_offset(off_x_raw, ox_pct) {
                    *offset_x = ox;
                }
                let oy_pct = matches!(offset_y, DockOffset::Percent(_));
                if let Some(oy) = parse_dock_offset(off_y_raw, oy_pct) {
                    *offset_y = oy;
                }
            }
        }
    }
    next
}

fn compact_input(label: &str, state: &Entity<InputState>) -> AnyElement {
    div()
        .h_flex()
        .items_center()
        .gap_1()
        .child(Label::new(label.to_string()).text_color(gpui_kit::hsla(0.0, 0.0, 0.6, 1.0)))
        .child(div().w(px(78.0)).child(Input::new(state)))
        .into_any_element()
}
