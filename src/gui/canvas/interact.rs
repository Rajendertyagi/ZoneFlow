use super::*;

/// Zone under a drag-hover pointer. `position` is window-space
/// (`MouseMoveEvent.position`) and `stage_of` already folds the canvas
/// origin into the stage, so — exactly like `pct_and_grab` — the position
/// converts directly with no origin subtraction. (Subtracting
/// `bounds.origin` here double-counted it: hover landed one canvas-width
/// left/up from the painted zone.)
pub(crate) fn drag_hover_zone(
    bounds: Bounds<Pixels>,
    frame: &CanvasFrame,
    position: Point<Pixels>,
) -> Option<i32> {
    let stage = stage_of(bounds, frame);
    let pct = stage.px_to_pct(f32::from(position.x), f32::from(position.y));
    frame
        .zones
        .iter()
        .rev()
        .find(|z| z.contains(pct.0, pct.1))
        .map(|z| z.id)
}

pub(crate) fn pct_and_grab(
    slot: &Rc<Cell<Option<Bounds<Pixels>>>>,
    frame: &CanvasFrame,
    position: Point<Pixels>,
) -> Option<((f32, f32), (f32, f32))> {
    let bounds = slot.get()?;
    let stage = stage_of(bounds, frame);
    // Stage is in window space, so pointer positions need no origin shift.
    let pct = stage.px_to_pct(f32::from(position.x), f32::from(position.y));
    // ~8 screen px grab tolerance, in percent units.
    let grab = (8.0 * stage.pct_per_px_x(), 8.0 * stage.pct_per_px_y());
    Some((pct, grab))
}

pub(crate) fn canvas_store_on_down(
    store: &Entity<CanvasStore>,
    frame: &CanvasFrame,
    pct: (f32, f32),
    grab: (f32, f32),
    cx: &mut App,
) -> bool {
    let hit = hit_test(
        pct,
        &frame.zones,
        &frame.shared,
        &frame.outer,
        grab.0,
        grab.1,
    );

    // Merge click handling needs a commit after the store update.
    let mut merge_commit: Option<(i32, i32)> = None;
    let consumed = store.update(cx, |c, cx| {
        // A click while the context menu is open only dismisses it.
        if c.context_menu.is_some() {
            c.context_menu = None;
            cx.notify();
            return true;
        }
        c.interaction = None;
        match c.mode {
            CanvasMode::Draw => {
                c.interaction = Some(Interaction::Draw {
                    start_pct: pct,
                    current_pct: pct,
                });
            }
            CanvasMode::Layout => match hit {
                HitTarget::SharedDivider(boundary) => {
                    c.interaction = Some(Interaction::SharedResize {
                        boundary,
                        base_zones: frame.snapshot_zones.clone(),
                        preview_at: boundary.position(),
                        changes: Vec::new(),
                    });
                }
                HitTarget::OuterEdge(handle) => {
                    c.selected_zone = Some(handle.zone_id);
                    if let Some(zone) = frame
                        .snapshot_zones
                        .iter()
                        .find(|z| z.id == handle.zone_id)
                        .copied()
                    {
                        let orig = zone.rect();
                        c.interaction = Some(Interaction::EdgeResize {
                            zone_id: handle.zone_id,
                            axis: handle.axis,
                            edge: handle.edge,
                            base: zone,
                            preview: orig,
                        });
                    }
                }
                HitTarget::ZoneBody(id) => {
                    if c.merge_armed {
                        match c.merge_source {
                            None => {
                                c.merge_source = Some(id);
                                c.selected_zone = Some(id);
                            }
                            Some(src) if src == id => {
                                c.merge_source = None;
                            }
                            Some(src) => {
                                merge_commit = Some((src, id));
                                c.merge_source = None;
                                c.merge_armed = false;
                                c.selected_zone = Some(id);
                            }
                        }
                    } else {
                        c.selected_zone = Some(id);
                        if let Some(orig) = frame
                            .snapshot_zones
                            .iter()
                            .find(|z| z.id == id)
                            .map(|z| z.rect())
                        {
                            c.interaction = Some(Interaction::Move {
                                zone_id: id,
                                start_pct: pct,
                                orig,
                                preview: orig,
                            });
                        }
                    }
                }
                HitTarget::Background => {
                    c.selected_zone = None;
                }
            },
        }
        cx.notify();
        false
    });

    if let Some((source, target)) = merge_commit {
        commit_merge(cx, source, target);
    }
    consumed
}

pub(crate) fn canvas_store_on_move(
    store: &Entity<CanvasStore>,
    frame: &CanvasFrame,
    pct: (f32, f32),
    grab: (f32, f32),
    cx: &mut App,
) {
    store.update(cx, |c, cx| {
        // Hover tracking (cursor + context-menu target). Only notify when
        // the target actually changes (or an interaction is previewing) —
        // mouse-move storms otherwise repaint the whole shell.
        let mut changed = false;
        if c.interaction.is_none() {
            let hit = hit_test(
                pct,
                &frame.zones,
                &frame.shared,
                &frame.outer,
                grab.0,
                grab.1,
            );
            if c.hover != Some(hit) {
                c.hover = Some(hit);
                changed = true;
            }
        }

        let Some(interaction) = c.interaction.clone() else {
            if changed {
                cx.notify();
            }
            return;
        };
        changed = true;
        match interaction {
            Interaction::Move {
                zone_id,
                start_pct,
                orig,
                ..
            } => {
                let preview = move_zone(&orig, pct.0 - start_pct.0, pct.1 - start_pct.1);
                c.interaction = Some(Interaction::Move {
                    zone_id,
                    start_pct,
                    orig,
                    preview,
                });
            }
            Interaction::EdgeResize {
                zone_id,
                axis,
                edge,
                base,
                ..
            } => {
                let at = match axis {
                    Axis2::V => pct.0,
                    Axis2::H => pct.1,
                };
                if let Some(preview) = resize_zone_edge(
                    &base,
                    axis,
                    edge,
                    at,
                    frame.min_pct,
                    &frame.snap_points,
                    frame.tolerance,
                ) {
                    c.interaction = Some(Interaction::EdgeResize {
                        zone_id,
                        axis,
                        edge,
                        base,
                        preview,
                    });
                }
            }
            Interaction::SharedResize {
                boundary,
                base_zones,
                ..
            } => {
                let at = match boundary {
                    SharedBoundary::Vertical { .. } => pct.0,
                    SharedBoundary::Horizontal { .. } => pct.1,
                };
                if let Some(result) =
                    resize_boundary(&base_zones, &boundary, at, frame.min_pct, frame.tolerance)
                {
                    c.interaction = Some(Interaction::SharedResize {
                        boundary,
                        base_zones,
                        preview_at: result.at,
                        changes: result.changes,
                    });
                }
            }
            Interaction::Draw { start_pct, .. } => {
                c.interaction = Some(Interaction::Draw {
                    start_pct,
                    current_pct: pct,
                });
            }
        }
        if changed {
            cx.notify();
        }
    });
}

pub(crate) fn canvas_store_on_up(
    store: &Entity<CanvasStore>,
    frame: &CanvasFrame,
    pct: (f32, f32),
    cx: &mut App,
) {
    let interaction = store.update(cx, |c, cx| {
        let taken = c.interaction.take();
        cx.notify();
        taken
    });

    match interaction {
        None => {}
        Some(Interaction::Move {
            zone_id, preview, ..
        }) => {
            commit_geometry(cx, store, vec![(zone_id, preview)], frame);
        }
        Some(Interaction::EdgeResize {
            zone_id, preview, ..
        }) => {
            commit_geometry(cx, store, vec![(zone_id, preview)], frame);
        }
        Some(Interaction::SharedResize { changes, .. }) => {
            if !changes.is_empty() {
                commit_geometry(cx, store, changes, frame);
            }
        }
        Some(Interaction::Draw {
            start_pct,
            current_pct,
        }) => {
            let raw = rect_from_points(start_pct, current_pct);
            let rect = snap_rect_to_grid(&raw, frame.cols, frame.rows, frame.min_pct);
            if rect.w >= frame.min_pct && rect.h >= frame.min_pct {
                commit_create(cx, store, rect);
            }
        }
    }
    let _ = pct;
}

/* ============================== commits ================================== */

fn spawn_ack(
    app: &mut App,
    canvas_store: Entity<CanvasStore>,
    commit: CommandPayload,
    what: &'static str,
) {
    let Some(tx) = app
        .try_global::<AppServices>()
        .map(|s| s.cmd_requests_tx.clone())
    else {
        push_error(app, "Still loading — not connected yet.");
        return;
    };
    app.spawn(async move |cx| {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let sent = tx
            .send(CommandRequest {
                payload: commit,
                reply: reply_tx,
            })
            .is_ok();
        let failed = !sent || !matches!(reply_rx.await, Ok(Ok(_)));
        if failed {
            canvas_store.update(cx, |c, cx| {
                c.optimistic.clear();
                cx.notify();
            });
            cx.update(|app| push_error(app, &format!("{what} failed; change reverted")));
        }
    })
    .detach();
}

fn commit_geometry(
    app: &mut App,
    canvas_store: &Entity<CanvasStore>,
    updates: Vec<(i32, RectPct)>,
    frame: &CanvasFrame,
) {
    if updates.is_empty() {
        return;
    }
    canvas_store.update(app, |c, cx| {
        c.optimistic = updates.clone();
        cx.notify();
    });

    let payload = if updates.len() == 1 {
        let (id, rect) = updates[0];
        // Full-DTO update: start from the snapshot zone so every other
        // field (rules, launcher, notes) is preserved exactly.
        let mut dto = frame
            .snapshot_dtos
            .iter()
            .find(|z| z.id == id)
            .cloned()
            .unwrap_or_default();
        dto.id = id;
        dto.x = rect.x;
        dto.y = rect.y;
        dto.w = rect.w;
        dto.h = rect.h;
        CommandPayload::ZoneUpdate { id, zone: dto }
    } else {
        CommandPayload::ZonesBatchUpdate {
            updates: updates
                .iter()
                .map(|(id, r)| ZoneGeometryUpdateDto {
                    id: *id,
                    x: r.x,
                    y: r.y,
                    w: r.w,
                    h: r.h,
                })
                .collect(),
        }
    };
    spawn_ack(app, canvas_store.clone(), payload, "save zones");
}

/// Commit one zone's new rect through the same optimistic + ack path as a
/// drag-end commit (keyboard nudge/resize, Task 3.3).
pub(crate) fn commit_zone_rect(
    app: &mut App,
    canvas_store: &Entity<CanvasStore>,
    snapshot: &StateSnapshot,
    id: i32,
    rect: RectPct,
) {
    let frame = build_frame(snapshot, canvas_store.read(app));
    commit_geometry(app, canvas_store, vec![(id, rect)], &frame);
}

fn commit_create(app: &mut App, canvas_store: &Entity<CanvasStore>, rect: RectPct) {
    let Some(tx) = app
        .try_global::<AppServices>()
        .map(|s| s.cmd_requests_tx.clone())
    else {
        push_error(app, "Still loading — not connected yet.");
        return;
    };
    let store = canvas_store.clone();
    app.spawn(async move |cx| {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let sent = tx
            .send(CommandRequest {
                payload: CommandPayload::ZoneCreate {
                    zone: blank_zone(rect, "New zone"),
                },
                reply: reply_tx,
            })
            .is_ok();
        match (sent, reply_rx.await) {
            (true, Ok(Ok(value))) => {
                if let Some(id) = value.get("id").and_then(serde_json::Value::as_i64) {
                    store.update(cx, |c, cx| {
                        c.selected_zone = Some(id as i32);
                        cx.notify();
                    });
                }
            }
            _ => {
                cx.update(|app| push_error(app, "add zone failed"));
            }
        }
    })
    .detach();
}

pub(crate) fn commit_merge(app: &mut App, source: i32, target: i32) {
    let (tx, canvas_store) = {
        let Some(s) = app.try_global::<AppServices>() else {
            push_error(app, "Still loading — not connected yet.");
            return;
        };
        (s.cmd_requests_tx.clone(), s.canvas_store.clone())
    };
    app.spawn(async move |cx| {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let sent = tx
            .send(CommandRequest {
                payload: CommandPayload::ZoneMerge {
                    spec: crate::api::dto::MergeDto {
                        source_id: source,
                        target_id: target,
                    },
                },
                reply: reply_tx,
            })
            .is_ok();
        let ok = sent && matches!(reply_rx.await, Ok(Ok(_)));
        if !ok {
            // Roll selection back to the source zone; the target was only
            // selected optimistically at click time.
            canvas_store.update(cx, |c, cx| {
                c.selected_zone = Some(source);
                cx.notify();
            });
            cx.update(|app| push_error(app, "merge zones failed"));
        }
    })
    .detach();
}

pub(crate) fn commit_delete(app: &mut App, canvas_store: &Entity<CanvasStore>, id: i32) {
    canvas_store.update(app, |c, cx| {
        if c.selected_zone == Some(id) {
            c.selected_zone = None;
        }
        if c.merge_source == Some(id) {
            c.merge_source = None;
        }
        cx.notify();
    });
    crate::gui::commands::run_command(app, CommandPayload::ZoneDelete { id }, "remove zone");
}

pub(crate) fn commit_clear_zones(app: &mut App, canvas_store: &Entity<CanvasStore>) {
    canvas_store.update(app, |c, cx| {
        c.selected_zone = None;
        c.merge_source = None;
        c.merge_armed = false;
        cx.notify();
    });
    crate::gui::commands::run_command(app, CommandPayload::ZoneClear, "remove all zones");
}

pub(crate) fn commit_split(app: &mut App, id: i32, axis: SplitAxis, ratio: f32) {
    let axis_str = match axis {
        SplitAxis::X => "x",
        SplitAxis::Y => "y",
    }
    .to_string();
    crate::gui::commands::run_command(
        app,
        CommandPayload::ZoneSplit {
            id,
            spec: crate::api::dto::SplitDto {
                axis: axis_str,
                ratio,
            },
        },
        "split zone",
    );
}

/* ============================ context menu =============================== */

/// Clamped split ratio for a zone in the given snapshot (Task 4.8):
/// the single clamp both toolbar and context-menu splits go through,
/// so neither path can create sub-minimum zones (the worker's
/// 0.05..0.95 clamp remains as backstop).
fn clamped_split_ratio_in(
    snapshot: &crate::api::dto::StateSnapshot,
    zone_id: i32,
    axis: SplitAxis,
    ratio: f32,
) -> Option<f32> {
    let zone = snapshot.zones.iter().find(|z| z.id == zone_id)?;
    Some(clamp_split_ratio(
        &zone_rect_of(zone),
        axis,
        ratio,
        snapshot.settings.min_zone_pct,
    ))
}

pub(crate) fn split_zone(
    cx: &mut App,
    canvas_store: &Entity<CanvasStore>,
    zone_id: i32,
    axis: SplitAxis,
) {
    let ratio = canvas_store.read(cx).split_ratio;
    let Some(snapshot) = cx
        .try_global::<AppServices>()
        .and_then(|s| s.app_store.read(cx).snapshot.clone())
    else {
        push_error(cx, "Still loading — not connected yet.");
        return;
    };
    let Some(clamped) = clamped_split_ratio_in(&snapshot, zone_id, axis, ratio) else {
        return;
    };
    commit_split(cx, zone_id, axis, clamped);
}

/// Split the currently selected zone (toolbar/context-menu entry point).
/// The ratio is clamped against the zone's real extent and `min_zone_pct`.
pub(crate) fn split_selected(cx: &mut App, canvas_store: &Entity<CanvasStore>, axis: SplitAxis) {
    let Some(id) = canvas_store.read(cx).selected_zone else {
        return;
    };
    let ratio = canvas_store.read(cx).split_ratio;
    let Some(snapshot) = cx
        .try_global::<AppServices>()
        .and_then(|s| s.app_store.read(cx).snapshot.clone())
    else {
        push_error(cx, "Still loading — not connected yet.");
        return;
    };
    let Some(clamped) = clamped_split_ratio_in(&snapshot, id, axis, ratio) else {
        return;
    };
    commit_split(cx, id, axis, clamped);
}

fn zone_rect_of(zone: &ZoneDto) -> RectPct {
    RectPct {
        x: zone.x,
        y: zone.y,
        w: zone.w,
        h: zone.h,
    }
}

pub(crate) fn add_zone_at_first_free(cx: &mut App, canvas_store: &Entity<CanvasStore>) {
    let Some(snapshot) = cx.try_global::<AppServices>().and_then(|s| {
        let store = s.app_store.clone();
        let snap = store.read(cx).snapshot.clone();
        snap
    }) else {
        push_error(cx, "Still loading — not connected yet.");
        return;
    };
    let zones: Vec<ZoneRect> = snapshot.zones.iter().map(ZoneRect::from).collect();
    let rect = first_free_cell(
        &zones,
        snapshot.settings.grid_cols,
        snapshot.settings.grid_rows,
        snapshot.settings.min_zone_pct,
    );
    commit_create(cx, canvas_store, rect);
}

/* ================================ paint ================================== */

#[cfg(test)]
mod tests {
    use super::{clamped_split_ratio_in, drag_hover_zone};
    use crate::core::ui_core::geometry::ZoneRect;
    use crate::gui::canvas::CanvasFrame;
    use crate::gui::state::CanvasMode;
    use gpui_kit::{point, px, size, Bounds};

    fn frame_with_two_zones() -> CanvasFrame {
        CanvasFrame {
            zones: vec![
                ZoneRect::new(1, 0.0, 0.0, 50.0, 100.0, 8),
                ZoneRect::new(2, 50.0, 0.0, 50.0, 100.0, 8),
            ],
            snapshot_zones: Vec::new(),
            snapshot_dtos: Vec::new(),
            shared: Vec::new(),
            outer: Vec::new(),
            snap_points: Vec::new(),
            tolerance: 0.0,
            min_pct: 0.0,
            cols: 12,
            rows: 8,
            work_w: 1920,
            work_h: 1080,
            tints: Vec::new(),
            selected: None,
            merge_source: None,
            mode: CanvasMode::Layout,
            hover: None,
            show_gap: false,
            interaction: None,
        }
    }

    #[test]

    fn drag_hover_zone_uses_window_space_position_without_double_offset() {
        let frame = frame_with_two_zones();
        // Canvas element at window offset (300, 100), 800x600. With the
        // 8px stage inset: inner 784x584, fit scale 784/1920, stage
        // 784x441 letterboxed at window (308, 179.5). Percent (75, 50) —
        // right-zone centre — is window point (896, 400); (25, 50) is
        // (504, 400).
        let bounds = Bounds {
            origin: point(px(300.0), px(100.0)),
            size: size(px(800.0), px(600.0)),
        };
        assert_eq!(
            drag_hover_zone(bounds, &frame, point(px(896.0), px(400.0))),
            Some(2),
            "pointer over the painted right zone must hover zone 2"
        );
        assert_eq!(
            drag_hover_zone(bounds, &frame, point(px(504.0), px(400.0))),
            Some(1),
            "pointer over the painted left zone must hover zone 1"
        );
        // Above the letterboxed stage (window y=120 < stage top 180):
        // clamps to percent y=0, still zone 2 by x.
        assert_eq!(
            drag_hover_zone(bounds, &frame, point(px(896.0), px(120.0))),
            Some(2)
        );
    }

    #[test]

    fn clamped_split_ratio_in_respects_min_zone_for_both_paths() {
        use crate::api::dto::RectDto;
        use crate::core::ui_core::geometry::SplitAxis;

        let mut inner = crate::api::state::Inner::new(crate::core::config::default_config());
        inner.draft.active_mut().zones = vec![crate::core::config::Zone::new(
            7, "Narrow", "", 0.0, 0.0, 10.0, 100.0,
        )];
        inner.draft.settings.min_zone_pct = 5.0;
        let snap = inner.state_snapshot(
            RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1040,
            },
            &crate::platform::system::HotkeyFailures::default(),
            false,
        );
        // 10%-wide zone, ratio 0.9: lo=hi=0.5 (both halves exactly min).
        let clamped = clamped_split_ratio_in(&snap, 7, SplitAxis::X, 0.9).expect("zone exists");
        assert!((clamped - 0.5).abs() < 1e-5, "got {clamped}");
        // Unknown zone: None (callers keep their existing no-op/toast).
        assert!(clamped_split_ratio_in(&snap, 999, SplitAxis::X, 0.5).is_none());
    }
}
