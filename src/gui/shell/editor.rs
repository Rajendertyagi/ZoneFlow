use super::*;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::toolbar::Toolbar;
use gpui_kit::component::Sizable;

impl RootView {
    pub(crate) fn editor_view(
        &self,
        snapshot: Option<&StateSnapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = cx.try_global::<CanvasTokens>().cloned().unwrap_or_default();
        let selected_zone = self.canvas_store.read(cx).selected_zone;
        let selected =
            selected_zone.and_then(|id| snapshot.and_then(|s| s.zones.iter().find(|z| z.id == id)));
        let logs = snapshot.map(|s| s.logs.as_slice()).unwrap_or(&[]);

        // Responsive inspector (Task F8): below the breakpoint the
        // inspector auto-collapses unless the user force-opened it at
        // this size; restored panel widths clamp so the centre canvas
        // stays viable at the current window width.
        let viewport_w = f32::from(window.viewport_size().width);
        let (inspector_open, inspector_override) = {
            let e = self.editor_store.read(cx);
            (e.inspector_open, e.inspector_override)
        };
        let inspector_visible =
            inspector_effective_visible(inspector_open, inspector_override, viewport_w);
        let (sidebar_w, inspector_w) = crate::gui::panel_prefs::clamp_panel_widths(
            self.panel_widths
                .sidebar_w
                .unwrap_or(crate::gui::metrics::SIDEBAR_W),
            self.panel_widths
                .inspector_w
                .unwrap_or(crate::gui::metrics::INSPECTOR_W),
            viewport_w,
            inspector_visible,
        );

        h_resizable("editor-panes")
            .with_state(&self.resizable_state)
            // Drag-end persistence (Task F8/F9): the pinned group
            // callback fires on mouse-up / drag completion, not per
            // frame. Updates the in-memory widths (via weak entity)
            // and persists the corrected values — the inspector width
            // only when it was effectively visible at render time.
            // Task F13a: keep the group (its handles are the kit
            // standalone `resize_handle` with the kit appearance);
            // it already owns drag/cancel/settling and fixed-panel
            // sizing, so a hand-rolled standalone handle would only
            // duplicate that logic around our `panel_widths`.
            .on_resize({
                let weak = cx.weak_entity();
                move |state, _window, cx| {
                    let sizes: Vec<f32> = state
                        .read(cx)
                        .sizes()
                        .iter()
                        .map(|p| f32::from(*p))
                        .collect();
                    let updated = weak.update(cx, |root, _cx| {
                        root.panel_widths = crate::gui::panel_prefs::widths_from_sizes(
                            &sizes,
                            inspector_visible,
                            &root.panel_widths,
                        );
                        root.panel_widths.clone()
                    });
                    if let Ok(prefs) = updated {
                        crate::gui::panel_prefs::PanelWidths::save_widths(&prefs);
                    }
                }
            })
            .child(
                resizable_panel()
                    .fixed()
                    .size(px(sidebar_w))
                    .size_range(
                        px(crate::gui::metrics::SIDEBAR_MIN_W)
                            ..px(crate::gui::metrics::SIDEBAR_MAX_W),
                    )
                    .child(
                        div()
                            .debug_selector(|| "editor-sidebar".to_string())
                            .v_flex()
                            .size_full()
                            .min_h_0()
                            .pt_3()
                            .child(self.profiles_section(snapshot, window, cx))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .min_h_0()
                                    .child(self.library.clone()),
                            ),
                    ),
            )
            .child(
                resizable_panel().child(
                    div()
                        .debug_selector(|| "editor-centre-panel".to_string())
                        .v_flex()
                        .size_full()
                        .min_w_0()
                        .overflow_hidden()
                        .child(self.editor_toolbar(snapshot, cx))
                        .child(self.duplicate_banner(snapshot, cx))
                        .child(self.apply_results_panel(cx))
                        .child(crate::gui::canvas::zone_canvas(
                            snapshot,
                            self.canvas_store.clone(),
                            tokens,
                            cx,
                        )),
                ),
            )
            .child(
                resizable_panel()
                    .fixed()
                    .visible(inspector_visible)
                    .size(px(inspector_w))
                    .size_range(
                        px(crate::gui::metrics::INSPECTOR_MIN_W)
                            ..px(crate::gui::metrics::INSPECTOR_MAX_W),
                    )
                    .child(
                        div()
                            .v_flex()
                            .size_full()
                            .child(self.inspector.read(cx).render(
                                selected,
                                logs,
                                self.inspector.clone(),
                                cx,
                            )),
                    ),
            )
            .into_any_element()
    }

    fn editor_toolbar(
        &self,
        snapshot: Option<&StateSnapshot>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (mode, show_gap, merge_armed, has_selection) = {
            let c = self.canvas_store.read(cx);
            (c.mode, c.show_gap, c.merge_armed, c.selected_zone.is_some())
        };
        let (can_undo, can_redo, enabled) = snapshot
            .map(|s| (s.can_undo, s.can_redo, s.enabled))
            .unwrap_or((false, false, true));
        let store = self.canvas_store.clone();

        // Two-row toolbar inside the `editor-toolbar` wrapper below,
        // matching Home's visual hierarchy: row 1 (primary) = canvas
        // mode segmented control + Add/Wizard/Undo/Redo left,
        // Save/Apply/Launch & Arrange/⋯ right; row 2 (compact
        // secondary, top-border separated) = zone editing left, Gap
        // right. Preview/Revert/Disable layout live in the ⋯ overflow
        // menu with their exact former commands (run_apply/run_command
        // carry the dirty-confirm guards internally).
        //
        // Each row is a kit `Toolbar` with roving arrow-key focus
        // disabled (`disabled(true)`): Left/Right are the default
        // Editor nudge bindings and must stay focus-independent
        // (Task 3.3), whereas the base Toolbar consumes Left/Right
        // for roving and stops propagation. Wrapping at narrow widths
        // is restored through the Toolbar `Styled` refinement
        // (`.flex_wrap().w_full().min_w_0()`, applied after the
        // component's own row styles via `refine_style`); the
        // left/right groups enter via `content()` (not `child()`) so
        // they can wrap/shrink instead of being trapped in the
        // fixed-height sized wrapper `child()` puts around items
        // (component toolbar.rs `ToolbarItem::into_element`), and
        // `justify_between` pins the right group to the row's edge.
        // Canvas mode: segmented Layout | Draw tabs (selected_index
        // from CanvasMode; clicks set the mode exactly as the former
        // mode-layout/mode-draw toggle buttons did).
        let mode_index = match mode {
            CanvasMode::Layout => 0,
            CanvasMode::Draw => 1,
        };
        let mode_store = store.clone();
        let mode_tabs = TabBar::new("toolbar-mode")
            .segmented()
            .small()
            .selected_index(mode_index)
            .on_click(move |ix, _window, cx| {
                let m = [CanvasMode::Layout, CanvasMode::Draw][*ix];
                mode_store.update(cx, |c, cx| {
                    c.mode = m;
                    cx.notify();
                });
            })
            .children([
                Tab::new()
                    .label("Layout")
                    .debug_selector(|| "toolbar-mode-layout".to_string()),
                Tab::new()
                    .label("Draw")
                    .debug_selector(|| "toolbar-mode-draw".to_string()),
            ]);
        let add_button = {
            let s = store.clone();
            Button::new("add-zone")
                .label("＋ Add")
                .small()
                .on_click(move |_, _, cx| {
                    crate::gui::canvas::add_zone_at_first_free(cx, &s);
                })
        };
        let wizard_button = {
            let editor_store = self.editor_store.clone();
            Button::new("wizard")
                .label("Wizard")
                .small()
                .on_click(move |_, _, cx| {
                    editor_store.update(cx, |e, cx| {
                        e.wizard_open = true;
                        cx.notify();
                    });
                })
        };
        let undo_button = Button::new("undo")
            .label("Undo")
            .small()
            .disabled(!can_undo)
            .on_click(|_, _, cx| {
                crate::gui::commands::run_history(cx, CommandPayload::Undo);
            });
        let redo_button = Button::new("redo")
            .label("Redo")
            .small()
            .disabled(!can_redo)
            .on_click(|_, _, cx| {
                crate::gui::commands::run_history(cx, CommandPayload::Redo);
            });
        // Save is primary while the draft is dirty (snapshot state),
        // outline otherwise; Apply stays outline; Launch & Arrange is
        // the primary action pinned at the row's right edge.
        let dirty = snapshot.map(|s| s.dirty).unwrap_or(false);
        let save_allowed = crate::gui::commands::can_save(snapshot);
        let save_base = Button::new("save")
            .label("Save")
            .small()
            .outline()
            .disabled(!save_allowed)
            .on_click(|_, _, cx| {
                crate::gui::commands::run_command(cx, CommandPayload::Save, "save");
            });
        let save_button = if dirty && save_allowed {
            save_base.primary()
        } else {
            save_base
        };
        let apply_button = Button::new("apply")
            .label("Apply")
            .small()
            .outline()
            .on_click(|_, _, cx| {
                crate::gui::commands::run_apply(
                    cx,
                    CommandPayload::Apply {
                        discard_dirty: false,
                    },
                );
            });
        let launch_button = Button::new("launch-arrange")
            .primary()
            .label("Launch & Arrange")
            .small()
            .on_click(|_, _, cx| {
                crate::gui::commands::run_apply(
                    cx,
                    CommandPayload::LaunchArrange {
                        discard_dirty: false,
                    },
                );
            });
        let split_x_button = {
            let s = store.clone();
            Button::new("split-x")
                .label("Split ↔")
                .small()
                .disabled(!has_selection)
                .on_click(move |_, _, cx| {
                    crate::gui::canvas::split_selected(cx, &s, SplitAxis::X);
                })
        };
        let split_y_button = {
            let s = store.clone();
            Button::new("split-y")
                .label("Split ↕")
                .small()
                .disabled(!has_selection)
                .on_click(move |_, _, cx| {
                    crate::gui::canvas::split_selected(cx, &s, SplitAxis::Y);
                })
        };
        let merge_button = {
            let s = store.clone();
            let b = Button::new("merge")
                .label("Merge")
                .small()
                .selected(merge_armed)
                .toggled(merge_armed);
            b.on_click(move |_, _, cx| {
                s.update(cx, |c, cx| {
                    c.merge_armed = !c.merge_armed;
                    if !c.merge_armed {
                        c.merge_source = None;
                    }
                    cx.notify();
                });
            })
        };
        let remove_button = {
            let s = store.clone();
            Button::new("remove")
                .label("Remove")
                .small()
                .disabled(!has_selection)
                .on_click(move |_, _, cx| {
                    if let Some(id) = s.read(cx).selected_zone {
                        crate::gui::canvas::commit_delete(cx, &s, id);
                    }
                })
        };
        // Ratio label/input are plain divs (not `Sizable`), as is the
        // dropdown (its popover wrapper is not `Sizable` either). The
        // input is `.small()` to match the toolbar size.
        let ratio_unit = {
            // Ratio presets dropdown (Task F9): Word-style combo —
            // the editable input stays primary; the chevron opens
            // fixed presets merged with snapshot snap points.
            let presets = ratio_presets(
                snapshot
                    .map(|s| s.settings.snap_points.as_slice())
                    .unwrap_or(&[]),
            );
            let ratio_input = self.ratio_input.clone();
            let s = store.clone();
            // `.dropdown_menu()` wraps the button in a popover type
            // that is not `Sizable`, so this control enters the
            // group via `content()` below; `.small()` here (before
            // the wrap) matches the group size. The chevron reads as
            // attached to the ratio input: the pinned Small icon
            // button is a loose 24px square, so its width is
            // tightened to 20px with no horizontal padding (the
            // `Styled` refinement is applied after the button's own
            // size styles in its render, so this wins) while the
            // 24px height keeps a usable hit target; the input and
            // chevron also sit in a gap_0 nested flex below instead
            // of taking the group's gap_1 on the input side.
            let dropdown = Button::new("toolbar-ratio-dropdown")
                .small()
                .icon(gpui_kit::assets::IconName::ChevronDown)
                .ghost()
                .accessibility_label("Ratio presets")
                .w(px(20.0))
                .px_0()
                .dropdown_menu(move |menu, _, _| {
                    // Builder runs on every menu build; clone captures.
                    let presets = presets.clone();
                    let ratio_input = ratio_input.clone();
                    let s = s.clone();
                    let mut menu = menu;
                    for preset in &presets {
                        let text = format!("{preset:.2}");
                        let input = ratio_input.clone();
                        let store = s.clone();
                        menu = menu.item(PopupMenuItem::new(text.clone()).on_click(
                            move |_, window, cx| {
                                cx.stop_propagation();
                                if let Some(v) = parse_split_ratio(&text) {
                                    store.update(cx, |c, cx| {
                                        c.split_ratio = v;
                                        cx.notify();
                                    });
                                }
                                input.update(cx, |i, cx| i.set_value(text.clone(), window, cx));
                            },
                        ));
                    }
                    menu
                });
            div()
                .h_flex()
                .gap_2()
                .items_center()
                .flex_none()
                .child(
                    div()
                        .debug_selector(|| "toolbar-ratio-label".to_string())
                        .child(Label::new("Ratio").text_color(cx.theme().muted_foreground)),
                )
                // Input + chevron in one gap_0 nested flex so the
                // chevron attaches to the input instead of floating
                // a gap away on both sides; the outer gap_2 still
                // separates this unit from the Ratio label.
                .child(
                    div()
                        .h_flex()
                        .flex_none()
                        .items_center()
                        .gap_0()
                        .child(
                            div()
                                .flex_none()
                                .debug_selector(|| "toolbar-ratio".to_string())
                                .w(px(crate::gui::metrics::RATIO_INPUT_W))
                                .child(Input::new(&self.ratio_input).small()),
                        )
                        .child(dropdown),
                )
        };
        // Toolbar Gap (Fix 2): compact selected-zone gap input + Apply
        // to all, next to the Show gaps preview toggle. The input's
        // pending text lives in RootView (`gap_input_text`, mirrored on
        // every Change): Enter commits one ZoneUpdate, Apply-to-all
        // reads pending and dispatches one ZoneGapSetAll. Both are
        // disabled with no selection, mirroring Split/Remove above.
        let apply_gap_button = {
            let weak = cx.weak_entity();
            Button::new("toolbar-gap-apply-all")
                .label("Apply to all")
                .small()
                .disabled(!has_selection)
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |root, cx| root.apply_toolbar_gap_to_all(cx));
                })
        };
        let gap_unit = div()
            .h_flex()
            .gap_2()
            .items_center()
            .flex_none()
            .child(
                div()
                    .debug_selector(|| "toolbar-gap-label".to_string())
                    .child(Label::new("Gap").text_color(cx.theme().muted_foreground)),
            )
            .child(
                div()
                    .flex_none()
                    .debug_selector(|| "toolbar-gap".to_string())
                    .w(px(crate::gui::metrics::RATIO_INPUT_W))
                    .child(Input::new(&self.gap_input).small().disabled(!has_selection)),
            )
            .child(apply_gap_button);
        let gap_button = {
            let s = store.clone();
            let b = Button::new("gap")
                .label("Show gaps")
                .small()
                .selected(show_gap)
                .toggled(show_gap);
            b.on_click(move |_, _, cx| {
                s.update(cx, |c, cx| {
                    c.show_gap = !c.show_gap;
                    cx.notify();
                });
            })
        };
        // Preview / Revert / Disable layout: direct Row 2 buttons with
        // their exact former commands (run_apply/run_command carry the
        // dirty-confirm guards internally).
        let preview_button =
            Button::new("preview")
                .label("Preview")
                .small()
                .on_click(|_, _, cx| {
                    crate::gui::commands::run_apply(cx, CommandPayload::Preview);
                });
        let revert_button = Button::new("revert")
            .label("Revert")
            .small()
            .on_click(|_, _, cx| {
                crate::gui::commands::run_command(cx, CommandPayload::Revert, "revert");
            });
        let toggle_layout_button = Button::new("toggle-layout")
            .label(if enabled {
                "Disable layout"
            } else {
                "Enable layout"
            })
            .small()
            .on_click(move |_, _, cx| {
                let payload = if enabled {
                    CommandPayload::Disable
                } else {
                    CommandPayload::Enable
                };
                crate::gui::commands::run_command(cx, payload, "toggle layout");
            });

        // Vertical dividers between row groups.
        let divider = |cx: &App| {
            div()
                .w(px(1.0))
                .h(px(16.0))
                .bg(cx.theme().border)
                .flex_none()
        };
        let row1_left = div()
            .h_flex()
            .gap_2()
            .items_center()
            .flex_wrap()
            .min_w_0()
            .child(mode_tabs)
            .child(divider(cx))
            .child(add_button)
            .child(wizard_button)
            .child(divider(cx))
            .child(undo_button)
            .child(redo_button);
        let row1_right = div()
            .h_flex()
            .gap_2()
            .items_center()
            .flex_wrap()
            .min_w_0()
            .child(save_button)
            .child(apply_button)
            .child(launch_button);
        // `.p_0()` cancels each Small toolbar's own `p_1` so the
        // wrapper's `p_2` remains the only padding, as before.
        let row1 = Toolbar::new("editor-toolbar-row1")
            .disabled(true)
            .small()
            .flex_wrap()
            .w_full()
            .min_w_0()
            .p_0()
            .justify_between()
            .content(row1_left)
            .content(row1_right);
        let row2_left = div()
            .h_flex()
            .gap_2()
            .items_center()
            .flex_wrap()
            .min_w_0()
            .child(split_x_button)
            .child(split_y_button)
            .child(ratio_unit)
            .child(divider(cx))
            .child(merge_button)
            .child(remove_button);
        let row2_right = div()
            .h_flex()
            .gap_2()
            .items_center()
            .flex_wrap()
            .min_w_0()
            .child(gap_unit)
            .child(gap_button)
            .child(preview_button)
            .child(divider(cx))
            .child(revert_button)
            .child(toggle_layout_button);
        let row2 = Toolbar::new("editor-toolbar-row2")
            .disabled(true)
            .small()
            .flex_wrap()
            .w_full()
            .min_w_0()
            .p_0()
            .justify_between()
            .content(row2_left)
            .content(row2_right);

        // The outer wrapper keeps the former hand-rolled bar's debug
        // selector, padding and bottom border verbatim (the component
        // Toolbar has no `debug_selector` of its own); row 2 gets a
        // subtle top-border separation from row 1.
        div()
            .debug_selector(|| "editor-toolbar".to_string())
            .v_flex()
            .gap_1()
            .p_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(row1)
            .child(
                div()
                    .w_full()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .pt_1()
                    .child(row2),
            )
            .into_any_element()
    }

    pub(crate) fn apply_results_panel(&self, cx: &App) -> AnyElement {
        let Some(results) = cx
            .try_global::<AppServices>()
            .map(|s| s.apply_results.clone())
        else {
            return div().into_any_element();
        };
        let store = results.read(cx);
        let mut rows: Vec<AnyElement> = Vec::new();

        if let Some(apply) = &store.apply {
            match apply {
                ApplyDtoOrInactive::Inactive => rows.push(
                    Label::new("Layout is disabled; nothing was applied.").into_any_element(),
                ),
                ApplyDtoOrInactive::Applied(result) => {
                    rows.push(
                        Label::new(format!(
                            "{} · {} ({} ok, {} failed, {} skipped)",
                            result.profile,
                            result.message,
                            result.succeeded,
                            result.failed,
                            result.skipped
                        ))
                        .into_any_element(),
                    );
                    for outcome in &result.outcomes {
                        let status = serde_json::to_value(outcome.status)
                            .ok()
                            .and_then(|v| v.as_str().map(|s| s.replace('_', " ")))
                            .unwrap_or_else(|| format!("{:?}", outcome.status));
                        rows.push(
                            div()
                                .id(ElementId::Name(
                                    format!("apply-outcome-{}", outcome.zone_id).into(),
                                ))
                                .child(Label::new(format!(
                                    "#{} {} — {status}: {}",
                                    outcome.zone_id, outcome.label, outcome.message
                                )))
                                .into_any_element(),
                        );
                    }
                }
            }
        }
        // Visual preview diagram (Task F9): mini layout canvas from
        // structured placements, above the scroll rows.
        let mut preview_diagram: Option<AnyElement> = None;
        if let Some(preview) = &store.preview {
            let mut header = div()
                .h_flex()
                .gap_2()
                .items_center()
                .child(Label::new(format!("Preview — {}", preview.profile)));
            if !preview.executed {
                header = header.child(
                    div()
                        .debug_selector(|| "preview-not-executed".to_string())
                        .flex_none()
                        .child(
                            Tag::secondary().small().child(
                                Label::new("not executed")
                                    .text_color(cx.theme().secondary_foreground)
                                    .text_size(rems(0.625)),
                            ),
                        ),
                );
            }
            rows.push(header.into_any_element());
            if !preview.placements.is_empty() {
                let (area_w, area_h, tints) = cx
                    .try_global::<AppServices>()
                    .and_then(|s| s.app_store.read(cx).snapshot.clone())
                    .map(|s| {
                        (
                            s.status.work_area.w.max(1) as f32,
                            s.status.work_area.h.max(1) as f32,
                            s.settings.zone_tints.clone(),
                        )
                    })
                    .unwrap_or((16.0, 9.0, Vec::new()));
                let mut cells: Vec<AnyElement> = Vec::new();
                for (i, p) in preview.placements.iter().enumerate() {
                    let mut fill: Hsla = crate::gui::canvas::tint_for_index(&tints, i).into();
                    fill.a = 0.35;
                    cells.push(
                        div()
                            .id(ElementId::Name(format!("preview-zone-{i}").into()))
                            .debug_selector(move || format!("preview-zone-{i}"))
                            .absolute()
                            .left(frac(p.x / 100.0))
                            .top(frac(p.y / 100.0))
                            .w(frac(p.w / 100.0))
                            .h(frac(p.h / 100.0))
                            .bg(fill)
                            .border_1()
                            .border_color(cx.theme().border)
                            .child(
                                Label::new(p.label.clone())
                                    .truncate()
                                    .text_size(rems(0.625))
                                    .text_color(cx.theme().foreground),
                            )
                            .into_any_element(),
                    );
                }
                // Diagram size (Task F9): work-area aspect, width
                // capped at 520px and height at 170px so the steps
                // scroll keeps usable space inside the 340px panel.
                let diagram_h = (520.0 * area_h / area_w).clamp(90.0, 170.0);
                let diagram_w = (diagram_h * area_w / area_h).min(520.0);
                preview_diagram = Some(
                    div()
                        .debug_selector(|| "preview-canvas".to_string())
                        .relative()
                        .w(px(diagram_w))
                        .h(px(diagram_h))
                        .border_1()
                        .border_color(cx.theme().border)
                        .children(cells)
                        .into_any_element(),
                );
            }
            for (index, step) in preview.steps.iter().enumerate() {
                rows.push(
                    div()
                        .id(ElementId::Name(format!("preview-step-{index}").into()))
                        .child(Label::new(step.clone()))
                        .into_any_element(),
                );
            }
        }
        if rows.is_empty() {
            return div().into_any_element();
        }
        // Dismiss (F15b): a small ghost button aligned to the right
        // of its own row — a secondary panel action, not a full-width
        // bar competing with the results above it.
        let dismiss = div()
            .w_full()
            .flex()
            .justify_end()
            .child(
                Button::new("dismiss-apply-results")
                    .ghost()
                    .small()
                    .label("Dismiss")
                    .on_click(move |_, _, cx| {
                        if let Some(results) = cx
                            .try_global::<AppServices>()
                            .map(|s| s.apply_results.clone())
                        {
                            results.update(cx, |s, cx| {
                                s.dismiss();
                                cx.notify();
                            });
                        }
                    }),
            )
            .into_any_element();
        // Bounded height (Task 4.8): long outcome lists scroll inside
        // the panel instead of squeezing the canvas stage; Dismiss
        // stays fixed below the scroll region. With a preview diagram
        // the cap grows so diagram + rows fit (Task F9).
        let mut panel = div()
            .v_flex()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .max_h(px(if preview_diagram.is_some() {
                340.0
            } else {
                crate::gui::metrics::APPLY_PANEL_MAX_H
            }));
        if let Some(diagram) = preview_diagram {
            panel = panel.child(diagram);
        }
        panel
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("apply-results-scroll")
                            .debug_selector(|| "apply-results-scroll".to_string())
                            .h_full()
                            .overflow_y_scroll()
                            .pr_4()
                            .track_scroll(&self.apply_scroll)
                            .child(div().v_flex().gap_1().children(rows)),
                    )
                    .child(vertical_scrollbar(&self.apply_scroll, "apply-scrollbar")),
            )
            .child(dismiss)
            .into_any_element()
    }
}

/// Fractional length for preview-diagram positioning (Task F9).
fn frac(v: f32) -> Length {
    Length::Definite(DefiniteLength::Fraction(v.clamp(0.0, 1.0)))
}

/// Ratio preset values for the toolbar dropdown (Task F9): the fixed
/// set merged with snapshot snap points (percent → fraction),
/// deduplicated by rounded 2dp value, clamped to the worker's
/// 0.05–0.95 split range, sorted ascending.
pub(crate) fn ratio_presets(snap_points: &[f32]) -> Vec<f32> {
    let mut values: Vec<f32> = vec![
        0.10, 0.20, 0.25, 0.33, 0.40, 0.50, 0.60, 0.67, 0.75, 0.80, 0.90,
    ];
    values.extend(snap_points.iter().map(|p| p / 100.0));
    let mut out: Vec<f32> = Vec::new();
    for v in values {
        let v = ((v * 100.0).round() / 100.0).clamp(0.05, 0.95);
        if !out
            .iter()
            .any(|e: &f32| (e * 100.0).round() == (v * 100.0).round())
        {
            out.push(v);
        }
    }
    out.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    out
}

#[cfg(test)]
mod tests {
    use super::ratio_presets;

    #[test]
    fn ratio_presets_merge_dedup_clamp_sort() {
        // Defaults 25/50/75 already in the fixed set → unchanged.
        assert_eq!(
            ratio_presets(&[25.0, 50.0, 75.0]),
            vec![0.10, 0.20, 0.25, 0.33, 0.40, 0.50, 0.60, 0.67, 0.75, 0.80, 0.90]
        );
        // Custom points merge in sorted position; out-of-range clamps.
        assert_eq!(
            ratio_presets(&[15.0, 33.3, 5.0, 200.0]),
            vec![
                0.05, 0.10, 0.15, 0.20, 0.25, 0.33, 0.40, 0.50, 0.60, 0.67, 0.75, 0.80, 0.90, 0.95
            ]
        );
        assert_eq!(ratio_presets(&[]).len(), 11);
    }
}
