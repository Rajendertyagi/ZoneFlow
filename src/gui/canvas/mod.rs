//! Zone canvas (Phase 3): a `canvas()` element inside a focusable div,
//! manual hit-testing, pointer interactions with capture, snap guides,
//! and one-shot commits on pointer release (plan §9).
//!
//! Geometry math lives in `ui_core::geometry`; this module owns painting
//! and gesture translation only. Nothing is sent to the backend per
//! pointer move — previews are local, commits happen on release (shared
//! divider drags commit as one batch = one undo point).

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::base::StyledExt;
use gpui_kit::component::button::Button;
use gpui_kit::component::label::Label;
use gpui_kit::*;

use crate::api::commands::CommandPayload;
use crate::api::dto::{AppEntryDto, StateSnapshot, ZoneDto, ZoneGeometryUpdateDto};
use crate::core::engine_core::SharedBoundary;
use crate::core::ui_core::geometry::*;
use crate::gui::bridge::CommandRequest;
use crate::gui::commands::push_error;
use crate::gui::metrics as m;
use crate::gui::services::AppServices;
use crate::gui::state::{CanvasMode, CanvasStore, ContextMenuState, Interaction};
use crate::gui::theme::CanvasTokens;
use gpui_kit::component::theme::ActiveTheme;

mod interact;
mod menu;
mod paint;

pub(crate) use interact::{
    add_zone_at_first_free, commit_clear_zones, commit_delete, commit_zone_rect, split_selected,
};
use interact::{
    canvas_store_on_down, canvas_store_on_move, canvas_store_on_up, drag_hover_zone, pct_and_grab,
};
use menu::{context_menu_overlay, open_context_menu_at, open_keyboard_context_menu};
use paint::paint_canvas;
pub(crate) use paint::tint_for_index;

/// Everything one frame of painting/interaction needs, cloned out of the
/// stores at render time.
#[derive(Clone)]
pub(crate) struct CanvasFrame {
    /// Display geometry (snapshot + optimistic + active preview merged).
    zones: Vec<ZoneRect>,
    /// Pre-merge snapshot rects (hit geometry for commits).
    snapshot_zones: Vec<ZoneRect>,
    /// Full snapshot DTOs (ZoneUpdate needs the whole zone, not just rects).
    snapshot_dtos: Vec<ZoneDto>,
    shared: Vec<SharedBoundary>,
    outer: Vec<OuterHandle>,
    snap_points: Vec<f32>,
    tolerance: f32,
    min_pct: f32,
    cols: u32,
    rows: u32,
    work_w: i32,
    work_h: i32,
    tints: Vec<String>,
    selected: Option<i32>,
    merge_source: Option<i32>,
    mode: CanvasMode,
    hover: Option<HitTarget>,
    show_gap: bool,
    interaction: Option<Interaction>,
}

pub(crate) fn build_frame(snapshot: &StateSnapshot, canvas: &CanvasStore) -> CanvasFrame {
    let snapshot_zones: Vec<ZoneRect> = snapshot.zones.iter().map(ZoneRect::from).collect();
    let mut zones = snapshot_zones.clone();

    let apply = |zones: &mut Vec<ZoneRect>, id: i32, rect: RectPct| {
        if let Some(z) = zones.iter_mut().find(|z| z.id == id) {
            z.x = rect.x;
            z.y = rect.y;
            z.w = rect.w;
            z.h = rect.h;
        }
    };
    for (id, rect) in &canvas.optimistic {
        apply(&mut zones, *id, *rect);
    }
    match &canvas.interaction {
        Some(Interaction::Move {
            zone_id, preview, ..
        })
        | Some(Interaction::EdgeResize {
            zone_id, preview, ..
        }) => apply(&mut zones, *zone_id, *preview),
        Some(Interaction::SharedResize { changes, .. }) => {
            for (id, rect) in changes {
                apply(&mut zones, *id, *rect);
            }
        }
        _ => {}
    }

    let shared = find_shared_boundaries(&snapshot_zones, snapshot.settings.boundary_tolerance_pct);
    let outer = zone_edge_handles(
        &snapshot_zones,
        &shared,
        snapshot.settings.boundary_tolerance_pct,
    );

    CanvasFrame {
        zones,
        snapshot_zones,
        snapshot_dtos: snapshot.zones.clone(),
        shared,
        outer,
        snap_points: snapshot.settings.snap_points.clone(),
        tolerance: snapshot.settings.boundary_tolerance_pct,
        min_pct: snapshot.settings.min_zone_pct,
        cols: snapshot.settings.grid_cols,
        rows: snapshot.settings.grid_rows,
        work_w: snapshot.status.work_area.w,
        work_h: snapshot.status.work_area.h,
        tints: snapshot.settings.zone_tints.clone(),
        selected: canvas.selected_zone,
        merge_source: canvas.merge_source,
        mode: canvas.mode,
        hover: canvas.hover,
        show_gap: canvas.show_gap,
        interaction: canvas.interaction.clone(),
    }
}

/// The canvas widget. `snapshot` is the current authoritative state
/// (already read by the caller); `tokens` are cloned per render.
pub fn zone_canvas(
    snapshot: Option<&StateSnapshot>,
    canvas_store: Entity<CanvasStore>,
    tokens: CanvasTokens,
    cx: &App,
) -> AnyElement {
    let Some(snapshot) = snapshot else {
        return div()
            .v_flex()
            .gap_2()
            .p_4()
            .size_full()
            .child(Label::new("Loading state…"))
            .into_any_element();
    };

    let canvas_state = canvas_store.read(cx);
    let frame = build_frame(snapshot, canvas_state);
    let focus = canvas_state.focus.clone();

    let bounds_slot: Rc<Cell<Option<Bounds<Pixels>>>> = Rc::new(Cell::new(None));
    let hitbox_slot: Rc<Cell<Option<HitboxId>>> = Rc::new(Cell::new(None));

    // --- paint element ----------------------------------------------------
    let paint_hitbox = hitbox_slot.clone();
    let paint_bounds = bounds_slot.clone();
    let paint_frame = frame.clone();
    let paint_tokens = tokens.clone();
    let canvas_el = canvas(
        move |bounds, window, _cx| {
            // Normal (F2): BlockMouse truncates the hit path at this
            // hitbox and BlockMouseExceptScroll caps hover at it, so
            // the parent div's hitbox is never hovered and its mouse
            // handlers never fire. Normal keeps the path intact.
            let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
            paint_hitbox.set(Some(hitbox.id));
            paint_bounds.set(Some(bounds));
            hitbox
        },
        move |bounds, hitbox, window, cx| {
            paint_canvas(window, bounds, &hitbox, &paint_frame, &paint_tokens, cx);
        },
    )
    .w_full()
    .h_full();

    // --- handlers (capture frame + slots; created fresh each render) -----
    let down_store = canvas_store.clone();
    let down_bounds = bounds_slot.clone();
    let down_hitbox = hitbox_slot.clone();
    let down_frame = frame.clone();

    let move_store = canvas_store.clone();
    let move_bounds = bounds_slot.clone();
    let move_frame = frame.clone();

    let up_store = canvas_store.clone();
    let up_bounds = bounds_slot.clone();
    let up_frame = frame.clone();

    let key_store = canvas_store.clone();
    let key_bounds = bounds_slot.clone();
    let key_frame = frame.clone();

    let right_store = canvas_store.clone();
    let right_bounds = bounds_slot.clone();
    let right_frame = frame.clone();

    let menu_state = canvas_store.read(cx).context_menu;
    let drag_store = canvas_store.clone();
    let drag_frame = frame.clone();
    let drop_store = canvas_store.clone();

    let mut canvas_div = div()
        .id("zone-canvas")
        .debug_selector(|| "zone-canvas".to_string())
        .relative()
        .flex_1()
        .min_h_0()
        .overflow_hidden()
        .track_focus(&focus)
        .child(canvas_el)
        .on_mouse_down(
            MouseButton::Left,
            move |event: &MouseDownEvent, window, cx| {
                let focus_handle = down_store.read(cx).focus.clone();
                window.focus(&focus_handle, cx);
                let Some((pct, grab)) = pct_and_grab(&down_bounds, &down_frame, event.position)
                else {
                    return;
                };
                // A click while the context menu is open only dismisses it.
                if canvas_store_on_down(&down_store, &down_frame, pct, grab, cx) {
                    return;
                }
                if let Some(id) = down_hitbox.get() {
                    window.capture_pointer(id);
                }
            },
        )
        .on_mouse_down(
            MouseButton::Right,
            move |event: &MouseDownEvent, window, cx| {
                let focus_handle = right_store.read(cx).focus.clone();
                window.focus(&focus_handle, cx);
                // A right-click mid-drag cancels the drag (and its capture)
                // before opening the menu, so no stale interaction survives
                // under an open menu.
                let was_dragging = right_store.update(cx, |c, cx| {
                    let was = c.interaction.is_some();
                    if was {
                        c.interaction = None;
                        cx.notify();
                    }
                    was
                });
                if was_dragging {
                    window.release_pointer();
                }
                let Some(bounds) = right_bounds.get() else {
                    return;
                };
                let Some((pct, _grab)) = pct_and_grab(&right_bounds, &right_frame, event.position)
                else {
                    return;
                };
                open_context_menu_at(&right_store, &right_frame, pct, event.position, bounds, cx);
            },
        )
        .on_mouse_move(move |event: &MouseMoveEvent, _window, cx| {
            let Some((pct, grab)) = pct_and_grab(&move_bounds, &move_frame, event.position) else {
                return;
            };
            canvas_store_on_move(&move_store, &move_frame, pct, grab, cx);
        })
        .on_mouse_up(
            MouseButton::Left,
            move |event: &MouseUpEvent, window, cx| {
                window.release_pointer();
                let Some((pct, _grab)) = pct_and_grab(&up_bounds, &up_frame, event.position) else {
                    return;
                };
                canvas_store_on_up(&up_store, &up_frame, pct, cx);
            },
        )
        .on_key_down(move |event: &KeyDownEvent, _window, cx| {
            let ks = &event.keystroke;
            if ks.key == "escape" {
                key_store.update(cx, |c, cx| {
                    c.interaction = None;
                    c.merge_source = None;
                    c.merge_armed = false;
                    c.context_menu = None;
                    cx.notify();
                });
            } else if (ks.key == "f10" && ks.modifiers.shift) || ks.key == "contextmenu" {
                open_keyboard_context_menu(&key_store, &key_frame, &key_bounds, cx);
            }
        })
        .on_drag_move(move |drag: &DragMoveEvent<AppEntryDto>, _window, cx| {
            let zone_id = drag_hover_zone(drag.bounds, &drag_frame, drag.event.position);
            drag_store.update(cx, |c, cx| {
                let next = zone_id.map(HitTarget::ZoneBody);
                if c.hover != next {
                    c.hover = next;
                    cx.notify();
                }
            });
        })
        .on_drop(move |entry: &AppEntryDto, _window, cx| {
            let zone_id = match drop_store.read(cx).hover {
                Some(HitTarget::ZoneBody(id)) => id,
                _ => return,
            };
            let spec = crate::gui::library::assign_spec_for_entry(entry);
            crate::gui::assign::assign_app_guarded(cx, zone_id, spec);
        });

    if let Some(menu) = menu_state {
        let source = canvas_store.read(cx).merge_source;
        let bg: Hsla = tokens.label_bg.into();
        canvas_div = canvas_div.child(context_menu_overlay(
            menu,
            source,
            !snapshot.zones.is_empty(),
            canvas_store.clone(),
            bg,
            cx.theme().border,
        ));
    }

    canvas_div.into_any_element()
}

/// Inset (px) kept between the canvas element bounds and the stage on
/// every side, so the stage frame never sits flush against the sidebar
/// divider or toolbar (#2). Applied inside `stage_of` — the single
/// conversion every consumer (paint, hit-test, drag hover, context-menu
/// anchor) already funnels through — rather than as layout padding on
/// the canvas div, whose absolutely-positioned menu overlay is placed
/// relative to the padding box and would shift by the padding amount.
const CANVAS_PADDING_PX: f32 = 8.0;

pub(crate) fn stage_of(bounds: Bounds<Pixels>, frame: &CanvasFrame) -> StageGeometry {
    // Window-space stage: fit inside the canvas inset by CANVAS_PADDING_PX
    // on every side, then offset by the canvas's absolute origin. Paint
    // coordinates are window-space, so the origin must be included
    // (omitting it drew the stage at the window's top-left).
    let inner_w = (f32::from(bounds.size.width) - 2.0 * CANVAS_PADDING_PX).max(1.0);
    let inner_h = (f32::from(bounds.size.height) - 2.0 * CANVAS_PADDING_PX).max(1.0);
    let mut stage = StageGeometry::fit(inner_w, inner_h, frame.work_w, frame.work_h);
    stage.origin_x += f32::from(bounds.origin.x) + CANVAS_PADDING_PX;
    stage.origin_y += f32::from(bounds.origin.y) + CANVAS_PADDING_PX;
    stage
}

#[cfg(test)]
mod tests {
    use super::{stage_of, CanvasFrame, CANVAS_PADDING_PX};
    use crate::core::ui_core::geometry::ZoneRect;
    use crate::gui::state::CanvasMode;
    use gpui_kit::{point, px, size, Bounds};

    fn frame_with_two_zones() -> CanvasFrame {
        CanvasFrame {
            zones: vec![
                ZoneRect::new(1, 0.0, 0.0, 50.0, 100.0, 8),
                ZoneRect::new(2, 50.0, 0.0, 50.0, 100.0, 0),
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

    fn stage_of_insets_stage_by_padding() {
        let frame = frame_with_two_zones();
        let bounds = Bounds {
            origin: point(px(300.0), px(100.0)),
            size: size(px(800.0), px(600.0)),
        };
        let stage = stage_of(bounds, &frame);
        // Inner area 784x584; fit 1920x1080 → 784x441, letterbox y=71.5.
        assert!((stage.origin_x - (300.0 + CANVAS_PADDING_PX)).abs() < 1e-3);
        assert!((stage.origin_y - (100.0 + CANVAS_PADDING_PX + 71.5)).abs() < 1e-3);
        assert!((stage.width - 784.0).abs() < 1e-3);
        assert!((stage.height - 441.0).abs() < 1e-3);

        // Degenerate tiny bounds: inner size clamps to >= 1px, no panic,
        // stage stays positive.
        let tiny = Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(10.0), px(10.0)),
        };
        let stage = stage_of(tiny, &frame);
        assert!(stage.width >= 1.0 && stage.height > 0.0);
    }

    #[test]
    fn frame_zones_carry_distinct_per_zone_gaps() {
        let frame = frame_with_two_zones();
        assert_eq!(frame.zones[0].gap, 8);
        assert_eq!(frame.zones[1].gap, 0);
    }
}
