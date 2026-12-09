use super::interact::{commit_merge, split_zone};
use super::*;

/// Estimated rendered size of the context menu: width is the layout
/// minimum (`MENU_MIN_W` — the widest item label fits under it), height
/// counts the actual items (buttons at the library's h_8 = 32px, 1px
/// separators, gap_1 = 4px between rows, p_2 = 8px top/bottom padding).
fn context_menu_size(has_zone: bool, has_zones: bool) -> (f32, f32) {
    let (buttons, separators) = if has_zone {
        // Split x/y, merge, assign, unassign, remove, remove-all, undo, redo.
        if has_zones {
            (9.0, 3.0)
        } else {
            (8.0, 2.0)
        }
    } else if has_zones {
        // Add, remove-all, undo, redo.
        (4.0, 2.0)
    } else {
        (3.0, 1.0)
    };
    let rows = buttons + separators;
    let h = buttons * 32.0 + separators * 1.0 + (rows - 1.0) * 4.0 + 16.0;
    (m::MENU_MIN_W, h)
}

/// Clamp a menu anchor (canvas-element-local px) so the estimated menu
/// rect fits inside the canvas element bounds with a small margin. A
/// menu larger than the canvas clamps to the origin edge. Pure so the
/// clamp math is unit-testable without a window.
fn clamp_menu_anchor(
    x: f32,
    y: f32,
    has_zone: bool,
    has_zones: bool,
    canvas_w: f32,
    canvas_h: f32,
) -> (f32, f32) {
    let (menu_w, menu_h) = context_menu_size(has_zone, has_zones);
    let max_x = (canvas_w - menu_w - 4.0).max(0.0);
    let max_y = (canvas_h - menu_h - 4.0).max(0.0);
    (x.clamp(0.0, max_x), y.clamp(0.0, max_y))
}

pub(crate) fn open_context_menu_at(
    store: &Entity<CanvasStore>,
    frame: &CanvasFrame,
    pct: (f32, f32),
    position: Point<Pixels>,
    bounds: Bounds<Pixels>,
    cx: &mut App,
) {
    let zone_id = frame
        .zones
        .iter()
        .rev()
        .find(|z| z.contains(pct.0, pct.1))
        .map(|z| z.id);
    let x = f32::from(position.x) - f32::from(bounds.origin.x);
    let y = f32::from(position.y) - f32::from(bounds.origin.y);
    let (x, y) = clamp_menu_anchor(
        x,
        y,
        zone_id.is_some(),
        !frame.zones.is_empty(),
        f32::from(bounds.size.width),
        f32::from(bounds.size.height),
    );
    store.update(cx, |c, cx| {
        c.context_menu = Some(ContextMenuState { zone_id, x, y });
        cx.notify();
    });
}

pub(crate) fn open_keyboard_context_menu(
    store: &Entity<CanvasStore>,
    frame: &CanvasFrame,
    bounds_slot: &Rc<Cell<Option<Bounds<Pixels>>>>,
    cx: &mut App,
) {
    let Some(bounds) = bounds_slot.get() else {
        return;
    };
    let stage = stage_of(bounds, frame);
    let (zone_id, center_pct) = {
        let c = store.read(cx);
        let hover_id = match c.hover {
            Some(HitTarget::ZoneBody(id)) => Some(id),
            Some(HitTarget::OuterEdge(handle)) => Some(handle.zone_id),
            Some(HitTarget::SharedDivider(boundary)) => frame
                .zones
                .iter()
                .find(|z| match boundary {
                    SharedBoundary::Vertical { at, start, end } => {
                        ((z.x - at).abs() < 0.01 || (z.right() - at).abs() < 0.01)
                            && z.y < end
                            && z.bottom() > start
                    }
                    SharedBoundary::Horizontal { at, start, end } => {
                        ((z.y - at).abs() < 0.01 || (z.bottom() - at).abs() < 0.01)
                            && z.x < end
                            && z.right() > start
                    }
                })
                .map(|z| z.id),
            _ => None,
        };
        let target = hover_id.or(c.selected_zone);
        let center = target
            .and_then(|id| frame.zones.iter().find(|z| z.id == id))
            .map(|z| (z.x + z.w / 2.0, z.y + z.h / 2.0))
            .unwrap_or((50.0, 50.0));
        (target, center)
    };
    let (wx, wy) = stage.pct_to_px(center_pct.0, center_pct.1);
    // The menu overlay is positioned inside the canvas div, so convert the
    // window-space stage point back to canvas-local coordinates.
    let x = wx - f32::from(bounds.origin.x);
    let y = wy - f32::from(bounds.origin.y);
    let (x, y) = clamp_menu_anchor(
        x,
        y,
        zone_id.is_some(),
        !frame.zones.is_empty(),
        f32::from(bounds.size.width),
        f32::from(bounds.size.height),
    );
    store.update(cx, |c, cx| {
        c.context_menu = Some(ContextMenuState { zone_id, x, y });
        cx.notify();
    });
}

pub(crate) fn dismiss_context_menu(app: &mut App, store: &Entity<CanvasStore>) {
    store.update(app, |c, cx| {
        if c.context_menu.take().is_some() {
            cx.notify();
        }
    });
}

fn menu_item(
    id: &'static str,
    label: &'static str,
    store: Entity<CanvasStore>,
    act: impl Fn(&mut App, &Entity<CanvasStore>) + 'static,
) -> AnyElement {
    Button::new(id)
        .label(label)
        .on_click(move |_, _, cx| {
            dismiss_context_menu(cx, &store);
            act(cx, &store);
        })
        .into_any_element()
}

/// Overlay context menu (mouse right-click or keyboard). Absolute-positioned
/// inside the relative canvas div at the stored pixel anchor.
pub(crate) fn context_menu_overlay(
    menu: ContextMenuState,
    source: Option<i32>,
    has_zones: bool,
    canvas_store: Entity<CanvasStore>,
    bg: Hsla,
    border: Hsla,
) -> AnyElement {
    let mut items: Vec<AnyElement> = Vec::new();
    if let Some(zone_id) = menu.zone_id {
        let store = canvas_store.clone();
        items.push(menu_item(
            "ctx-split-x",
            "Split right",
            store,
            move |cx, s| {
                split_zone(cx, s, zone_id, SplitAxis::X);
            },
        ));
        let store = canvas_store.clone();
        items.push(menu_item(
            "ctx-split-y",
            "Split down",
            store,
            move |cx, s| {
                split_zone(cx, s, zone_id, SplitAxis::Y);
            },
        ));
        items.push(
            div()
                .h(px(1.0))
                .border_t_1()
                .border_color(border)
                .into_any_element(),
        );

        let merge_label = match source {
            Some(src) if src != zone_id => "Merge into selected",
            _ => "Set as merge source",
        };
        let store = canvas_store.clone();
        items.push(
            Button::new("ctx-merge")
                .label(merge_label)
                .on_click(move |_, _, cx| {
                    dismiss_context_menu(cx, &store);
                    match store.read(cx).merge_source {
                        Some(src) if src != zone_id => {
                            store.update(cx, |c, cx| {
                                c.merge_source = None;
                                c.merge_armed = false;
                                c.selected_zone = Some(zone_id);
                                cx.notify();
                            });
                            commit_merge(cx, src, zone_id);
                        }
                        _ => {
                            store.update(cx, |c, cx| {
                                c.merge_source = Some(zone_id);
                                c.merge_armed = true;
                                c.selected_zone = Some(zone_id);
                                cx.notify();
                            });
                        }
                    }
                })
                .into_any_element(),
        );
        let store = canvas_store.clone();
        items.push(
            Button::new("ctx-assign")
                .label("Assign app…")
                .on_click(move |_, _, cx| {
                    dismiss_context_menu(cx, &store);
                    if let Some(editor_store) = cx
                        .try_global::<crate::gui::services::AppServices>()
                        .map(|s| s.editor_store.clone())
                    {
                        editor_store.update(cx, |e, cx| {
                            e.picker_zone = Some(zone_id);
                            cx.notify();
                        });
                    }
                })
                .into_any_element(),
        );
        let store = canvas_store.clone();
        items.push(menu_item(
            "ctx-unassign",
            "Unassign app",
            store,
            move |cx, _s| {
                crate::gui::commands::run_command(
                    cx,
                    CommandPayload::ZoneUnassign { id: zone_id },
                    "unassign app",
                );
            },
        ));
        let store = canvas_store.clone();
        items.push(menu_item(
            "ctx-remove",
            "Remove zone",
            store,
            move |cx, s| {
                commit_delete(cx, s, zone_id);
            },
        ));
        if has_zones {
            items.push(
                div()
                    .h(px(1.0))
                    .border_t_1()
                    .border_color(border)
                    .into_any_element(),
            );
            let store = canvas_store.clone();
            items.push(menu_item(
                "ctx-clear-zones",
                "Remove all zones",
                store,
                move |cx, s| {
                    commit_clear_zones(cx, s);
                },
            ));
        }
    } else {
        let store = canvas_store.clone();
        items.push(menu_item("ctx-add", "Add zone", store, move |cx, s| {
            add_zone_at_first_free(cx, s);
        }));
        if has_zones {
            items.push(
                div()
                    .h(px(1.0))
                    .border_t_1()
                    .border_color(border)
                    .into_any_element(),
            );
            let store = canvas_store.clone();
            items.push(menu_item(
                "ctx-clear-zones",
                "Remove all zones",
                store,
                move |cx, s| {
                    commit_clear_zones(cx, s);
                },
            ));
        }
    }

    items.push(
        div()
            .h(px(1.0))
            .border_t_1()
            .border_color(border)
            .into_any_element(),
    );
    items.push(menu_item(
        "ctx-undo",
        "Undo",
        canvas_store.clone(),
        |cx, _s| crate::gui::commands::run_history(cx, CommandPayload::Undo),
    ));
    items.push(menu_item(
        "ctx-redo",
        "Redo",
        canvas_store.clone(),
        |cx, _s| crate::gui::commands::run_history(cx, CommandPayload::Redo),
    ));

    div()
        .absolute()
        .left(px(menu.x))
        .top(px(menu.y))
        // Guard (F5): clicks on the menu must not bubble to the canvas
        // div's Left handler, which dismisses the menu on mouse-down —
        // unmounting it before the item's mouse-up click can fire.
        // Mirrors the modal-card guard in shell/mod.rs. Outside clicks
        // still bubble and dismiss as before.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .v_flex()
        .gap_1()
        .min_w(px(m::MENU_MIN_W))
        .p_2()
        .border_1()
        .border_color(border)
        .bg(bg)
        .children(items)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::clamp_menu_anchor;

    #[test]

    fn clamp_menu_anchor_shifts_near_edges_and_clamps_oversized() {
        // Centre anchor unchanged.
        assert_eq!(
            clamp_menu_anchor(100.0, 100.0, true, true, 800.0, 600.0),
            (100.0, 100.0)
        );
        // Zone menu with zones (incl. Remove all zones): 9 buttons,
        // 3 separators -> h=351, max_y = 600-351-4.
        assert_eq!(
            clamp_menu_anchor(790.0, 590.0, true, true, 800.0, 600.0),
            (616.0, 245.0)
        );
        // Zone menu without the clear item: 8 buttons, 2 separators
        // -> h=310, max_y = 600-310-4.
        assert_eq!(
            clamp_menu_anchor(790.0, 590.0, true, false, 800.0, 600.0),
            (616.0, 286.0)
        );
        // Background menu with zones (Add + Remove all + Undo/Redo):
        // 4 buttons, 2 separators -> h=166, max_y = 600-166-4.
        assert_eq!(
            clamp_menu_anchor(790.0, 590.0, false, true, 800.0, 600.0),
            (616.0, 430.0)
        );
        // Empty-area menu is shorter: max_y = 600-125-4.
        assert_eq!(
            clamp_menu_anchor(790.0, 590.0, false, false, 800.0, 600.0),
            (616.0, 471.0)
        );
        // Menu larger than the canvas: clamps to the origin edge.
        assert_eq!(
            clamp_menu_anchor(50.0, 50.0, true, true, 100.0, 100.0),
            (0.0, 0.0)
        );
        // Negative anchors clamp to 0.
        assert_eq!(
            clamp_menu_anchor(-20.0, -5.0, true, true, 800.0, 600.0),
            (0.0, 0.0)
        );
    }
}
