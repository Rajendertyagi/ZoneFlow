//! Pure-solver miniature desktop preview for `View::Dock` (Stage 2 M3-B).
//!
//! Calls `core::dock::solve_dock_layout`, `core::dock::solve_make_room_group`,
//! and `core::dock::solve_relative_slot` directly — zero Win32 calls, zero
//! duplicated layout math, full negative-coordinate union-bbox normalization.

use super::*;
use crate::core::config::{AppAnchorMode, DockAnchorRef, DockPlacement};
use crate::core::dock::{
    solve_dock_layout, solve_make_room_group, solve_relative_slot, DockLayoutRequest,
    MakeRoomCompanionInput, MakeRoomGroupInput, MonitorInfo, OccupiedRegion, RelativeSlotInput,
    RelativeSolveEnv, ResolvedAnchorKind,
};
use crate::core::engine_core::Rect;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PreviewRectKind {
    ScreenEdge,
    MonitorRelative,
    ObserveAnchor,
    ObserveCompanion,
    MakeRoomInterior,
    MakeRoomCompanion,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreviewRectItem {
    pub(crate) label: String,
    pub(crate) rect: Rect,
    pub(crate) kind: PreviewRectKind,
}

#[derive(Clone, Debug)]
pub(crate) struct PreviewScene {
    pub(crate) monitors: Vec<(String, Rect)>,
    pub(crate) union_bounds: Rect,
    pub(crate) items: Vec<PreviewRectItem>,
    pub(crate) errors: Vec<String>,
}

/// Pure scene builder suitable for both rendering and deterministic `gui-test` assertions.
pub(crate) fn build_preview_scene(
    snap: &StateSnapshot,
    cached_monitors: &[CachedMonitorDto],
) -> PreviewScene {
    let mut monitors: Vec<MonitorInfo> = cached_monitors
        .iter()
        .map(|m| MonitorInfo {
            display_name: m.display_name.clone(),
            monitor_rect: Rect {
                x: m.monitor_rect.x,
                y: m.monitor_rect.y,
                w: m.monitor_rect.w,
                h: m.monitor_rect.h,
            },
            work_area: Rect {
                x: m.work_area.x,
                y: m.work_area.y,
                w: m.work_area.w,
                h: m.work_area.h,
            },
            is_primary: m.is_primary,
        })
        .collect();

    if monitors.is_empty() {
        let raw = &snap.dock.raw_work_area;
        let fallback_rect = if raw.w > 0 && raw.h > 0 {
            Rect {
                x: raw.x,
                y: raw.y,
                w: raw.w,
                h: raw.h,
            }
        } else {
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            }
        };
        monitors.push(MonitorInfo {
            display_name: "\\\\.\\DISPLAY1".to_string(),
            monitor_rect: fallback_rect,
            work_area: fallback_rect,
            is_primary: true,
        });
    }

    let monitor_labels: Vec<(String, Rect)> = if cached_monitors.is_empty() {
        monitors
            .iter()
            .map(|m| {
                (
                    format!("{}×{} (Primary)", m.work_area.w, m.work_area.h),
                    m.monitor_rect,
                )
            })
            .collect()
    } else {
        cached_monitors
            .iter()
            .map(|m| {
                (
                    placement::format_monitor_label(m),
                    Rect {
                        x: m.monitor_rect.x,
                        y: m.monitor_rect.y,
                        w: m.monitor_rect.w,
                        h: m.monitor_rect.h,
                    },
                )
            })
            .collect()
    };

    let primary_wa = monitors
        .iter()
        .find(|m| m.is_primary)
        .unwrap_or(&monitors[0])
        .work_area;

    let mut items: Vec<PreviewRectItem> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut occupied: Vec<OccupiedRegion> = Vec::new();

    // 1. Solve Stage 1 ScreenEdge slots
    let screen_edge_reqs: Vec<DockLayoutRequest> = snap
        .draft
        .dock
        .slots
        .iter()
        .filter(|s| s.enabled && matches!(s.placement, DockPlacement::ScreenEdge))
        .map(|s| {
            let axis_span = match s.side {
                DockSide::Left | DockSide::Right => primary_wa.w,
                DockSide::Top | DockSide::Bottom => primary_wa.h,
            };
            let min_px = s.min_size_px.clamp(120, 1200);
            DockLayoutRequest {
                slot_id: s.id.clone(),
                side: s.side,
                requested_px: s.resolved_px(axis_span).min(axis_span.max(1)),
                min_px,
                max_px: s.max_size_px.clamp(min_px, 1600),
                gap_px: s.gap_px.clamp(0, 32),
                reserve_space: s.reserve_space,
                is_percent: s.size_unit == crate::core::config::DockSizeUnit::Percent,
                allow_min_size_expand: s.allow_min_size_expand,
            }
        })
        .collect();

    let mut primary_effective_wa = primary_wa;
    if !screen_edge_reqs.is_empty() {
        match solve_dock_layout(primary_wa, &screen_edge_reqs, &[]) {
            Ok(sol) => {
                primary_effective_wa = sol.effective_work_area;
                for placed in sol.placements {
                    let name = snap
                        .draft
                        .dock
                        .slots
                        .iter()
                        .find(|s| s.id == placed.slot_id)
                        .map(|s| s.name.clone())
                        .unwrap_or_else(|| placed.slot_id.clone());
                    items.push(PreviewRectItem {
                        label: name,
                        rect: placed.rect,
                        kind: PreviewRectKind::ScreenEdge,
                    });
                    occupied.push(OccupiedRegion {
                        owner_id: placed.slot_id,
                        rect: placed.rect,
                        allow_overlap: false,
                    });
                }
            }
            Err(e) => errors.push(format!("ScreenEdge layout: {e:?}")),
        }
    }

    let mut env = RelativeSolveEnv {
        monitors: monitors.clone(),
        primary_effective_work_area: Some(primary_effective_wa),
        occupied_regions: occupied,
    };

    // Synthetic centered anchor rect for unbound anchors
    let synth_anchor_rect = Rect {
        x: primary_effective_wa.x + primary_effective_wa.w / 6,
        y: primary_effective_wa.y + primary_effective_wa.h / 8,
        w: (primary_effective_wa.w * 2 / 3).max(400),
        h: (primary_effective_wa.h * 3 / 4).max(300),
    };

    // 2. Solve MakeRoom anchor groups
    for anchor in &snap.draft.dock.app_anchors {
        if anchor.mode != AppAnchorMode::MakeRoom {
            continue;
        }
        let companions: Vec<MakeRoomCompanionInput> = snap
            .draft
            .dock
            .slots
            .iter()
            .filter(|s| s.enabled)
            .filter_map(|s| match &s.placement {
                DockPlacement::Relative {
                    anchor: DockAnchorRef::App { anchor_id },
                    geometry,
                    destination,
                    min_width_px,
                    min_height_px,
                    ..
                } if anchor_id == &anchor.id => Some(MakeRoomCompanionInput {
                    slot_id: s.id.clone(),
                    geometry: *geometry,
                    destination: destination.clone(),
                    min_width_px: *min_width_px,
                    min_height_px: *min_height_px,
                }),
                _ => None,
            })
            .collect();
        if companions.is_empty() {
            continue;
        }
        let envelope = snap
            .dock
            .anchors
            .iter()
            .find(|r| r.anchor_id == anchor.id)
            .and_then(|r| r.accepted_envelope.as_ref().or(r.observed_rect.as_ref()))
            .map(|r| Rect {
                x: r.x,
                y: r.y,
                w: r.w,
                h: r.h,
            })
            .unwrap_or(synth_anchor_rect);

        let group_input = MakeRoomGroupInput {
            anchor_id: anchor.id.clone(),
            accepted_envelope: envelope,
            split_precedence: anchor.split_precedence,
            min_target_width_px: anchor.min_target_width_px,
            min_target_height_px: anchor.min_target_height_px,
            companions,
        };
        match solve_make_room_group(&group_input, &env) {
            Ok(sol) => {
                items.push(PreviewRectItem {
                    label: format!("{} (Target)", anchor.name),
                    rect: sol.target_interior,
                    kind: PreviewRectKind::MakeRoomInterior,
                });
                for c in sol.companions {
                    let name = snap
                        .draft
                        .dock
                        .slots
                        .iter()
                        .find(|s| s.id == c.slot_id)
                        .map(|s| s.name.clone())
                        .unwrap_or_else(|| c.slot_id.clone());
                    items.push(PreviewRectItem {
                        label: name,
                        rect: c.rect,
                        kind: PreviewRectKind::MakeRoomCompanion,
                    });
                    env.occupied_regions.push(OccupiedRegion {
                        owner_id: c.slot_id,
                        rect: c.rect,
                        allow_overlap: c.allow_overlap,
                    });
                }
            }
            Err(e) => errors.push(format!("Make-Room '{}': {e}", anchor.name)),
        }
    }

    // 3. Solve Observe and Monitor relative slots
    let mut drawn_observe_anchors: BTreeSet<String> = BTreeSet::new();
    for slot in &snap.draft.dock.slots {
        if !slot.enabled {
            continue;
        }
        let DockPlacement::Relative {
            anchor,
            geometry,
            destination,
            min_width_px,
            min_height_px,
            ..
        } = &slot.placement
        else {
            continue;
        };

        let (resolved_anchor, kind) = match anchor {
            DockAnchorRef::Monitor { selector } => {
                let on_attach_display_name = snap
                    .dock
                    .slots
                    .iter()
                    .find(|r| r.slot_id == slot.id)
                    .and_then(|r| r.resolved_monitor.clone());
                (
                    ResolvedAnchorKind::Monitor {
                        selector: selector.clone(),
                        on_attach_display_name,
                    },
                    PreviewRectKind::MonitorRelative,
                )
            }
            DockAnchorRef::App { anchor_id } => {
                let Some(cfg) = snap
                    .draft
                    .dock
                    .app_anchors
                    .iter()
                    .find(|a| a.id == *anchor_id)
                else {
                    errors.push(format!(
                        "Slot '{}': missing anchor '{anchor_id}'",
                        slot.name
                    ));
                    continue;
                };
                if cfg.mode == AppAnchorMode::MakeRoom {
                    continue;
                }
                let anchor_rect = snap
                    .dock
                    .anchors
                    .iter()
                    .find(|r| r.anchor_id == cfg.id)
                    .and_then(|r| r.observed_rect.as_ref())
                    .map(|r| Rect {
                        x: r.x,
                        y: r.y,
                        w: r.w,
                        h: r.h,
                    })
                    .unwrap_or(synth_anchor_rect);
                if drawn_observe_anchors.insert(cfg.id.clone()) {
                    items.push(PreviewRectItem {
                        label: format!("{} (Anchor)", cfg.name),
                        rect: anchor_rect,
                        kind: PreviewRectKind::ObserveAnchor,
                    });
                }
                (
                    ResolvedAnchorKind::AppObserve {
                        anchor_id: cfg.id.clone(),
                        anchor_rect,
                    },
                    PreviewRectKind::ObserveCompanion,
                )
            }
        };

        let input = RelativeSlotInput {
            slot_id: slot.id.clone(),
            anchor: resolved_anchor,
            geometry: *geometry,
            destination: destination.clone(),
            min_width_px: *min_width_px,
            min_height_px: *min_height_px,
        };
        match solve_relative_slot(&input, &env) {
            Ok(sol) => {
                items.push(PreviewRectItem {
                    label: slot.name.clone(),
                    rect: sol.rect,
                    kind,
                });
                env.occupied_regions.push(OccupiedRegion {
                    owner_id: sol.slot_id,
                    rect: sol.rect,
                    allow_overlap: sol.allow_overlap,
                });
            }
            Err(e) => errors.push(format!("Slot '{}': {e}", slot.name)),
        }
    }

    // Union bounding box across monitors, anchors, and solved rects (handles negative
    // coordinates and Observe companions extending outside monitor bounds without clipping).
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    for m in &monitors {
        min_x = min_x.min(m.monitor_rect.x);
        min_y = min_y.min(m.monitor_rect.y);
        max_x = max_x.max(m.monitor_rect.x.saturating_add(m.monitor_rect.w));
        max_y = max_y.max(m.monitor_rect.y.saturating_add(m.monitor_rect.h));
    }
    for item in &items {
        min_x = min_x.min(item.rect.x);
        min_y = min_y.min(item.rect.y);
        max_x = max_x.max(item.rect.x.saturating_add(item.rect.w));
        max_y = max_y.max(item.rect.y.saturating_add(item.rect.h));
    }
    let union_bounds = Rect {
        x: min_x,
        y: min_y,
        w: (max_x - min_x).max(1),
        h: (max_y - min_y).max(1),
    };

    PreviewScene {
        monitors: monitor_labels,
        union_bounds,
        items,
        errors,
    }
}

pub(super) fn render_preview_card(
    state: &DockViewState,
    this: Entity<DockViewState>,
    snap: &StateSnapshot,
    cx: &App,
) -> AnyElement {
    let scene = build_preview_scene(snap, &state.monitors);
    let canvas_w = 420.0_f32;
    let canvas_h = 180.0_f32;
    let pad = 8.0_f32;
    let inner_w = canvas_w - pad * 2.0;
    let inner_h = canvas_h - pad * 2.0;
    let scale_x = inner_w / (scene.union_bounds.w as f32).max(1.0);
    let scale_y = inner_h / (scene.union_bounds.h as f32).max(1.0);
    let scale = scale_x.min(scale_y);
    let drawn_w = scene.union_bounds.w as f32 * scale;
    let drawn_h = scene.union_bounds.h as f32 * scale;
    let off_x = pad + (inner_w - drawn_w) * 0.5;
    let off_y = pad + (inner_h - drawn_h) * 0.5;

    let map_rect = |r: Rect| -> (f32, f32, f32, f32) {
        let x = off_x + (r.x - scene.union_bounds.x) as f32 * scale;
        let y = off_y + (r.y - scene.union_bounds.y) as f32 * scale;
        let w = (r.w as f32 * scale).max(6.0);
        let h = (r.h as f32 * scale).max(6.0);
        (x, y, w, h)
    };

    let mut stage_children: Vec<AnyElement> = Vec::new();
    for (label, mrect) in &scene.monitors {
        let (x, y, w, h) = map_rect(*mrect);
        stage_children.push(
            div()
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(w))
                .h(px(h))
                .rounded_sm()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().muted)
                .p_1()
                .child(
                    Label::new(label.clone())
                        .text_size(rems(0.625))
                        .text_color(cx.theme().muted_foreground)
                        .truncate(),
                )
                .into_any_element(),
        );
    }

    for item in &scene.items {
        let (x, y, w, h) = map_rect(item.rect);
        let (bg, border) = match item.kind {
            PreviewRectKind::ScreenEdge => (
                hsla(215.0 / 360.0, 0.7, 0.5, 0.25),
                hsla(215.0 / 360.0, 0.8, 0.55, 0.9),
            ),
            PreviewRectKind::MonitorRelative => (
                hsla(175.0 / 360.0, 0.7, 0.45, 0.25),
                hsla(175.0 / 360.0, 0.8, 0.5, 0.9),
            ),
            PreviewRectKind::ObserveAnchor | PreviewRectKind::MakeRoomInterior => {
                (hsla(0.0, 0.0, 0.5, 0.18), hsla(0.0, 0.0, 0.65, 0.85))
            }
            PreviewRectKind::ObserveCompanion => (
                hsla(270.0 / 360.0, 0.65, 0.55, 0.28),
                hsla(270.0 / 360.0, 0.75, 0.6, 0.9),
            ),
            PreviewRectKind::MakeRoomCompanion => (
                hsla(35.0 / 360.0, 0.85, 0.5, 0.28),
                hsla(35.0 / 360.0, 0.9, 0.55, 0.9),
            ),
        };
        stage_children.push(
            div()
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(w))
                .h(px(h))
                .rounded_xs()
                .border_1()
                .border_color(border)
                .bg(bg)
                .px_1()
                .overflow_hidden()
                .child(
                    Label::new(item.label.clone())
                        .text_size(rems(0.625))
                        .truncate(),
                )
                .into_any_element(),
        );
    }

    let topo_gen = snap.dock.topology_gen;
    let refresh_btn = Button::new("dock-refresh-monitors")
        .label(if state.monitors_loading {
            "Refreshing…"
        } else {
            "Refresh Monitors"
        })
        .small()
        .disabled(state.monitors_loading)
        .on_click(move |_, _, cx| {
            this.update(cx, |s, cx| {
                s.monitors_fetched_gen = None;
                s.monitors_failed_gen = None;
                s.maybe_fetch_monitors(topo_gen, cx);
            });
        });

    let mut card_children: Vec<AnyElement> = vec![
        div()
            .h_flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(Label::new("Live Layout Preview (Pure Solver)").font_semibold())
            .child(refresh_btn)
            .into_any_element(),
        div()
            .relative()
            .w(px(canvas_w))
            .h(px(canvas_h))
            .rounded_md()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .children(stage_children)
            .into_any_element(),
    ];

    if !scene.errors.is_empty() {
        let mut err_list: Vec<AnyElement> = Vec::new();
        for err in &scene.errors {
            err_list.push(
                Label::new(format!("• {err}"))
                    .text_color(cx.theme().danger)
                    .into_any_element(),
            );
        }
        card_children.push(
            div()
                .v_flex()
                .gap_1()
                .p_2()
                .rounded_sm()
                .border_1()
                .border_color(cx.theme().danger)
                .children(err_list)
                .into_any_element(),
        );
    }

    div()
        .v_flex()
        .gap_2()
        .p_3()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
        .children(card_children)
        .into_any_element()
}
