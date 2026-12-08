use super::*;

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
            // Drag-end persistence (Task F8): the pinned group callback
            // fires on mouse-up / drag completion, not per frame.
            .on_resize(|state, _window, cx| {
                let sizes: Vec<f32> = state
                    .read(cx)
                    .sizes()
                    .iter()
                    .map(|p| f32::from(*p))
                    .collect();
                crate::gui::panel_prefs::PanelWidths::save_widths(&sizes);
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
                            .child(self.profiles_section(snapshot, cx))
                            .child(div().p_2().child(Label::new("Library")))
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

        // Single wrapping flow (Task F3): every control visible in one
        // flex_wrap row flow. At wide widths this is one row; at narrow
        // widths it wraps and the canvas shrinks (accepted tradeoff —
        // visibility over fixed height, reversing Task 3.11's two-row
        // + overflow-menu design per user preference). Handlers are
        // the former overflow-menu item handlers, verbatim (minus the
        // menu-only stop_propagation).
        let mut controls: Vec<AnyElement> = Vec::new();
        {
            let s = store.clone();
            let b = Button::new("mode-layout")
                .label("Layout")
                .selected(mode == CanvasMode::Layout)
                .toggled(mode == CanvasMode::Layout);
            controls.push(
                b.on_click(move |_, _, cx| {
                    s.update(cx, |c, cx| {
                        c.mode = CanvasMode::Layout;
                        cx.notify();
                    });
                })
                .into_any_element(),
            );
        }
        {
            let s = store.clone();
            let b = Button::new("mode-draw")
                .label("Draw")
                .selected(mode == CanvasMode::Draw)
                .toggled(mode == CanvasMode::Draw);
            controls.push(
                b.on_click(move |_, _, cx| {
                    s.update(cx, |c, cx| {
                        c.mode = CanvasMode::Draw;
                        cx.notify();
                    });
                })
                .into_any_element(),
            );
        }
        {
            let s = store.clone();
            controls.push(
                Button::new("add-zone")
                    .label("＋ Add")
                    .on_click(move |_, _, cx| {
                        crate::gui::canvas::add_zone_at_first_free(cx, &s);
                    })
                    .into_any_element(),
            );
        }
        {
            let editor_store = self.editor_store.clone();
            controls.push(
                Button::new("wizard")
                    .label("Wizard")
                    .on_click(move |_, _, cx| {
                        editor_store.update(cx, |e, cx| {
                            e.wizard_open = true;
                            cx.notify();
                        });
                    })
                    .into_any_element(),
            );
        }
        controls.push(
            Button::new("save")
                .label("Save")
                .on_click(|_, _, cx| {
                    crate::gui::commands::run_command(cx, CommandPayload::Save, "save");
                })
                .into_any_element(),
        );
        controls.push(
            Button::new("apply")
                .label("Apply")
                .on_click(|_, _, cx| {
                    crate::gui::commands::run_apply(
                        cx,
                        CommandPayload::Apply {
                            discard_dirty: false,
                        },
                    );
                })
                .into_any_element(),
        );
        controls.push(
            Button::new("launch-arrange")
                .primary()
                .label("Launch & Arrange")
                .on_click(|_, _, cx| {
                    crate::gui::commands::run_apply(
                        cx,
                        CommandPayload::LaunchArrange {
                            discard_dirty: false,
                        },
                    );
                })
                .into_any_element(),
        );
        controls.push(
            Button::new("undo")
                .label("Undo")
                .disabled(!can_undo)
                .on_click(|_, _, cx| {
                    crate::gui::commands::run_history(cx, CommandPayload::Undo);
                })
                .into_any_element(),
        );
        controls.push(
            Button::new("redo")
                .label("Redo")
                .disabled(!can_redo)
                .on_click(|_, _, cx| {
                    crate::gui::commands::run_history(cx, CommandPayload::Redo);
                })
                .into_any_element(),
        );
        {
            let s = store.clone();
            controls.push(
                Button::new("split-x")
                    .label("Split ↔")
                    .disabled(!has_selection)
                    .on_click(move |_, _, cx| {
                        crate::gui::canvas::split_selected(cx, &s, SplitAxis::X);
                    })
                    .into_any_element(),
            );
        }
        {
            let s = store.clone();
            controls.push(
                Button::new("split-y")
                    .label("Split ↕")
                    .disabled(!has_selection)
                    .on_click(move |_, _, cx| {
                        crate::gui::canvas::split_selected(cx, &s, SplitAxis::Y);
                    })
                    .into_any_element(),
            );
        }
        {
            let s = store.clone();
            let b = Button::new("merge")
                .label("Merge")
                .selected(merge_armed)
                .toggled(merge_armed);
            controls.push(
                b.on_click(move |_, _, cx| {
                    s.update(cx, |c, cx| {
                        c.merge_armed = !c.merge_armed;
                        if !c.merge_armed {
                            c.merge_source = None;
                        }
                        cx.notify();
                    });
                })
                .into_any_element(),
            );
        }
        {
            let s = store.clone();
            controls.push(
                Button::new("remove")
                    .label("Remove")
                    .disabled(!has_selection)
                    .on_click(move |_, _, cx| {
                        if let Some(id) = s.read(cx).selected_zone {
                            crate::gui::canvas::commit_delete(cx, &s, id);
                        }
                    })
                    .into_any_element(),
            );
        }
        controls.push(
            div()
                .debug_selector(|| "toolbar-ratio-label".to_string())
                .child(Label::new("Ratio").text_color(cx.theme().muted_foreground))
                .into_any_element(),
        );
        controls.push(
            div()
                .flex_none()
                .debug_selector(|| "toolbar-ratio".to_string())
                .w(px(crate::gui::metrics::RATIO_INPUT_W))
                .child(Input::new(&self.ratio_input))
                .into_any_element(),
        );
        {
            let s = store.clone();
            let b = Button::new("gap")
                .label("Gap")
                .selected(show_gap)
                .toggled(show_gap);
            controls.push(
                b.on_click(move |_, _, cx| {
                    s.update(cx, |c, cx| {
                        c.show_gap = !c.show_gap;
                        cx.notify();
                    });
                })
                .into_any_element(),
            );
        }
        controls.push(
            Button::new("preview")
                .label("Preview")
                .on_click(|_, _, cx| {
                    crate::gui::commands::run_apply(cx, CommandPayload::Preview);
                })
                .into_any_element(),
        );
        controls.push(
            Button::new("revert")
                .label("Revert")
                .on_click(|_, _, cx| {
                    crate::gui::commands::run_command(cx, CommandPayload::Revert, "revert");
                })
                .into_any_element(),
        );
        controls.push(
            Button::new("toggle-layout")
                .label(if enabled {
                    "Disable layout"
                } else {
                    "Enable layout"
                })
                .on_click(move |_, _, cx| {
                    let payload = if enabled {
                        CommandPayload::Disable
                    } else {
                        CommandPayload::Enable
                    };
                    crate::gui::commands::run_command(cx, payload, "toggle layout");
                })
                .into_any_element(),
        );

        div()
            .debug_selector(|| "editor-toolbar".to_string())
            .flex()
            .flex_wrap()
            .gap_1()
            .items_center()
            .p_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .children(controls)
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
        if let Some(preview) = &store.preview {
            rows.push(
                Label::new(format!(
                    "Preview {} (executed: {})",
                    preview.profile, preview.executed
                ))
                .into_any_element(),
            );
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
        let dismiss = Button::new("dismiss-apply-results")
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
            })
            .into_any_element();
        // Bounded height (Task 4.8): long outcome lists scroll inside
        // the panel instead of squeezing the canvas stage; Dismiss
        // stays fixed below the scroll region.
        div()
            .v_flex()
            .gap_1()
            .p_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .max_h(px(crate::gui::metrics::APPLY_PANEL_MAX_H))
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
