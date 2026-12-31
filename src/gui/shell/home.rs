use super::*;
use gpui_kit::component::group_box::{GroupBox, GroupBoxVariants};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Sizable, Size as UiSize};

impl RootView {
    pub(crate) fn home_view(
        &self,
        snapshot: Option<&StateSnapshot>,
        viewport_w: f32,
        cx: &App,
    ) -> AnyElement {
        let mut children: Vec<AnyElement> = Vec::new();
        match snapshot {
            Some(snap) => {
                let enabled = snap.enabled;
                // Header bar: heading left; layout switch + actions
                // right. The five former stat cards duplicated the
                // bottom StatusBar and are gone; only actionable
                // notices remain below (dirty / hotkey failures).
                children.push(
                    div()
                        .h_flex()
                        .flex_wrap()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .debug_selector(|| "home-heading".to_string())
                                .flex_1()
                                .min_w_0()
                                .child(Label::new("Home").text_2xl().font_semibold()),
                        )
                        .child(
                            // Layout enable switch (Task F15a): XSmall
                            // Switch with the semantic success colour for
                            // the checked track; the wrapper keeps the
                            // old "home-toggle" debug selector stable.
                            div()
                                .debug_selector(|| "home-toggle".to_string())
                                .h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    Switch::new("home-layout-toggle")
                                        .with_size(UiSize::XSmall)
                                        .label("Layout enabled")
                                        .checked(enabled)
                                        .color(cx.theme().success)
                                        .on_click(move |requested, _, cx| {
                                            crate::gui::commands::run_command(
                                                cx,
                                                if *requested {
                                                    CommandPayload::Enable
                                                } else {
                                                    CommandPayload::Disable
                                                },
                                                "toggle layout",
                                            );
                                        }),
                                ),
                        )
                        .child(
                            Button::new("home-apply")
                                .label("Apply")
                                .on_click(|_, _, cx| {
                                    crate::gui::commands::run_apply(
                                        cx,
                                        CommandPayload::Apply {
                                            discard_dirty: false,
                                        },
                                    )
                                }),
                        )
                        .child(
                            Button::new("home-preview")
                                .label("Preview")
                                .on_click(|_, _, cx| {
                                    crate::gui::commands::run_apply(cx, CommandPayload::Preview)
                                }),
                        )
                        .child(
                            Button::new("home-launch")
                                .primary()
                                .label("Launch & Arrange")
                                .on_click(|_, _, cx| {
                                    crate::gui::commands::run_apply(
                                        cx,
                                        CommandPayload::LaunchArrange {
                                            discard_dirty: false,
                                        },
                                    )
                                }),
                        )
                        .into_any_element(),
                );
                // Slim notice strips, only when actionable.
                if snap.dirty {
                    children.push(
                        div()
                            .debug_selector(|| "home-notice-dirty".to_string())
                            .h_flex()
                            .gap_2()
                            .items_center()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(cx.theme().muted)
                            .border_1()
                            .border_color(cx.theme().border)
                            .child(Label::new("Unsaved layout changes"))
                            .child(
                                Button::new("home-save-draft")
                                    .small()
                                    .label("Save")
                                    .disabled(!crate::gui::commands::can_save(Some(snap)))
                                    .on_click(|_, _, cx| {
                                        crate::gui::commands::run_command(
                                            cx,
                                            CommandPayload::Save,
                                            "save",
                                        );
                                    }),
                            )
                            .into_any_element(),
                    );
                }
                if !snap.hotkey_failures.is_empty() {
                    let editor_store = self.editor_store.clone();
                    children.push(
                        div()
                            .debug_selector(|| "home-notice-hotkeys".to_string())
                            .h_flex()
                            .gap_2()
                            .items_center()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .bg(cx.theme().muted)
                            .border_1()
                            .border_color(cx.theme().border)
                            .child(Label::new(format!(
                                "{} hotkeys couldn't register",
                                snap.hotkey_failures.len()
                            )))
                            .child(
                                Button::new("home-fix-hotkeys")
                                    .ghost()
                                    .small()
                                    .label("Fix in Hotkeys")
                                    .on_click(move |_, _, cx| {
                                        editor_store.update(cx, |e, cx| {
                                            e.view = View::Hotkeys;
                                            e.wizard_open = false;
                                            cx.notify();
                                        });
                                    }),
                            )
                            .into_any_element(),
                    );
                }
                children.push(self.duplicate_banner(snapshot, cx));

                // Profiles section header: same prompt-then-create
                // flow as the Editor rail's New button.
                children.push(
                    div()
                        .h_flex()
                        .gap_2()
                        .items_center()
                        .child(Label::new("Profiles").text_lg().font_semibold())
                        .child(div().flex_1())
                        .child(
                            Button::new("home-new-profile")
                                .label("+ New profile")
                                .on_click(|_, window, cx| {
                                    crate::gui::profiles::prompt_then(
                                        cx,
                                        window,
                                        "New profile name",
                                        "",
                                        |app, name| {
                                            if !name.trim().is_empty() {
                                                crate::gui::profiles::create_profile(app, name);
                                            }
                                        },
                                    );
                                }),
                        )
                        .into_any_element(),
                );

                // Profile cards: gpui-kit GroupBox (fill) inside a
                // clickable wrapper — whole-card click loads (same
                // ProfileLoad path as Editor rows); Apply/Edit stop
                // propagation. Edit also navigates to Editor. Cards
                // share each wrap row evenly (`flex_1`, 20rem floor
                // for a 2-3 column grid). The applied card carries
                // the single green Applied pill; the selected card
                // gets a primary border instead of a Selected pill.
                // Inside, details (name/summary/apps/buttons pinned
                // to the bottom) sit left of the monitor preview.
                // The name row reserves a pill's height even when
                // empty so every card's content height — and thus
                // its Apply button y — matches its row neighbours.
                let mut profile_cards: Vec<AnyElement> = Vec::new();
                for (name, profile) in &snap.draft.profiles {
                    let summary = snap.profiles.iter().find(|p| &p.name == name);
                    let applied = summary.map(|s| s.applied).unwrap_or(false);
                    let selected = summary.map(|s| s.selected).unwrap_or(false);
                    let n_load = name.clone();
                    let n_apply = name.clone();
                    let n_edit = name.clone();
                    let sel_name = name.clone();
                    let info_name = name.clone();
                    let preview_wrap_name = name.clone();
                    let applied_name = name.clone();
                    let editor_store = self.editor_store.clone();
                    let mut name_row = div()
                        .h_flex()
                        .gap_2()
                        .items_center()
                        .min_h(rems(1.625))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Label::new(name.clone()).font_semibold().truncate()),
                        );
                    if applied {
                        name_row = name_row.child(
                            div()
                                .debug_selector(move || {
                                    format!("home-profile-applied-{applied_name}")
                                })
                                .flex_none()
                                .children(crate::gui::widgets::profile_state_pills(
                                    name, applied, false, cx,
                                )),
                        );
                    }
                    // Every card carries a 1px border (primary when
                    // selected, transparent otherwise) so selection
                    // never changes card height or button alignment.
                    let card_border = if crate::gui::widgets::card_selection_border(selected) {
                        cx.theme().primary
                    } else {
                        let mut transparent = cx.theme().primary;
                        transparent.a = 0.0;
                        transparent
                    };
                    let group_box = GroupBox::new()
                        .fill()
                        .h_full()
                        .border_1()
                        .border_color(card_border)
                        .rounded(cx.theme().radius)
                        .content_style(StyleRefinement::default().p_3().gap_2().h_full().flex_1());
                    profile_cards.push(
                        div()
                            .id(ElementId::Name(format!("home-profile-{name}").into()))
                            .debug_selector(move || format!("home-profile-{sel_name}"))
                            .flex_1()
                            .min_w(rems(20.0))
                            .cursor_pointer()
                            .on_click(move |_, _, cx| {
                                crate::gui::profiles::load_profile(cx, &n_load);
                            })
                            .child(
                                group_box.child(
                                    div()
                                        .h_flex()
                                        .gap_3()
                                        .items_stretch()
                                        .h_full()
                                        .child(
                                            div()
                                                .debug_selector(move || {
                                                    format!("home-profile-info-{info_name}")
                                                })
                                                .flex_1()
                                                .min_w_0()
                                                .v_flex()
                                                .gap_1()
                                                .child(name_row)
                                                .child(
                                                    Label::new(
                                                        crate::gui::widgets::profile_summary_line(
                                                            profile,
                                                        ),
                                                    )
                                                    .truncate()
                                                    .text_color(cx.theme().muted_foreground),
                                                )
                                                .child(
                                                    Label::new(
                                                        crate::gui::widgets::profile_app_preview(
                                                            profile,
                                                        ),
                                                    )
                                                    .truncate()
                                                    .text_color(cx.theme().muted_foreground),
                                                )
                                                // Spacer pins the button row to the card bottom
                                                // so cards in a wrap row align.
                                                .child(div().flex_1())
                                                .child(
                                                    div()
                                                        .h_flex()
                                                        .gap_2()
                                                        .child(
                                                            Button::new(format!(
                                                                "home-apply-{name}"
                                                            ))
                                                            .small()
                                                            .disabled(applied)
                                                            .label("Apply")
                                                            .on_click(
                                                                move |_, _, cx| {
                                                                    cx.stop_propagation();
                                                                    crate::gui::profiles::apply_profile(
                                                                        cx, &n_apply,
                                                                    );
                                                                },
                                                            ),
                                                        )
                                                        .child(
                                                            Button::new(format!(
                                                                "home-edit-{name}"
                                                            ))
                                                            .small()
                                                            .ghost()
                                                            .label("Edit")
                                                            .on_click(
                                                                move |_, _, cx| {
                                                                    cx.stop_propagation();
                                                                    crate::gui::profiles::load_profile(
                                                                        cx, &n_edit,
                                                                    );
                                                                    editor_store.update(
                                                                        cx,
                                                                        |e, cx| {
                                                                            e.view =
                                                                                View::Editor;
                                                                            cx.notify();
                                                                        },
                                                                    );
                                                                },
                                                            ),
                                                        ),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .debug_selector(move || {
                                                    format!(
                                                        "home-profile-preview-wrap-{preview_wrap_name}"
                                                    )
                                                })
                                                .flex_none()
                                                .flex()
                                                .items_center()
                                                .child(crate::gui::widgets::profile_card_preview(
                                                    profile, cx,
                                                )),
                                        ),
                                ),
                            )
                            .into_any_element(),
                    );
                }
                // Responsive fixed-column grid (Task F15c): a grid keeps
                // every card the same width, so an orphan last card never
                // stretches to the full row width.
                children.push(
                    div()
                        .grid()
                        .grid_cols(profile_grid_cols(viewport_w))
                        .gap_3()
                        .children(profile_cards)
                        .into_any_element(),
                );

                // Active Workspace detail panel: large preview of
                // the selected profile (falling back to applied)
                // beside its assigned-apps list. Stacks vertically
                // below the F8 breakpoint (viewport width).
                let active_name = if !snap.selected.is_empty() {
                    snap.selected.clone()
                } else {
                    snap.applied.clone()
                };
                let empty_profile = crate::core::config::Profile {
                    name: active_name.clone(),
                    hotkey: String::new(),
                    zones: Vec::new(),
                };
                let active_profile = snap
                    .draft
                    .profiles
                    .get(&active_name)
                    .unwrap_or(&empty_profile);
                let (preview_w, preview_h) = crate::gui::widgets::active_preview_size(viewport_w);
                let preview_col = div()
                    .debug_selector(|| "home-active-preview-wrap".to_string())
                    .flex()
                    .items_center()
                    .justify_center()
                    .h_full()
                    .child(crate::gui::widgets::profile_active_preview(
                        active_profile,
                        cx,
                        preview_w,
                        preview_h,
                    ));
                let app_lines = crate::gui::widgets::assigned_app_lines(active_profile);
                let mut apps_col = div()
                    .debug_selector(|| "home-active-apps".to_string())
                    .v_flex()
                    .gap_1()
                    .h_full()
                    .min_w_0()
                    .child(Label::new("Assigned apps").font_semibold());
                if app_lines.is_empty() {
                    let editor_store = self.editor_store.clone();
                    let load_name = active_name.clone();
                    let has_profile = snap.draft.profiles.contains_key(&active_name);
                    apps_col = apps_col
                        .child(
                            Label::new("No apps assigned yet")
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(
                            // h_flex keeps the button at its natural width:
                            // in the column it would stretch across the panel.
                            div().h_flex().child(
                                Button::new("home-active-open-editor")
                                    .small()
                                    .label("Open in Editor")
                                    .on_click(move |_, _, cx| {
                                        if has_profile {
                                            crate::gui::profiles::load_profile(cx, &load_name);
                                        }
                                        editor_store.update(cx, |e, cx| {
                                            e.view = View::Editor;
                                            cx.notify();
                                        });
                                    }),
                            ),
                        );
                } else {
                    let rows: Vec<AnyElement> = app_lines
                        .iter()
                        .map(|line| {
                            div()
                                .child(Label::new(line.clone()).truncate())
                                .into_any_element()
                        })
                        .collect();
                    apps_col = apps_col.child(
                        div()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .child(
                                div()
                                    .id("home-active-apps-scroll")
                                    .debug_selector(|| "home-active-apps-scroll".to_string())
                                    .max_h(px(crate::gui::metrics::HOME_ACTIVE_APPS_MAX_H))
                                    .overflow_y_scroll()
                                    .pr_4()
                                    .track_scroll(&self.home_active_scroll)
                                    .child(div().v_flex().gap_1().children(rows)),
                            )
                            .child(vertical_scrollbar(
                                &self.home_active_scroll,
                                "home-active-scrollbar",
                            )),
                    );
                }
                let active_body: AnyElement =
                    if crate::gui::widgets::active_workspace_stacked(viewport_w) {
                        div()
                            .v_flex()
                            .gap_3()
                            .child(preview_col)
                            .child(apps_col)
                            .into_any_element()
                    } else {
                        div()
                            .h_flex()
                            .gap_3()
                            .items_stretch()
                            .child(
                                div()
                                    .flex_grow(1.4)
                                    .flex_shrink_1()
                                    .flex_basis(px(0.0))
                                    .min_w_0()
                                    .child(preview_col),
                            )
                            .child(
                                div()
                                    .flex_grow(1.0)
                                    .flex_shrink_1()
                                    .flex_basis(px(0.0))
                                    .min_w_0()
                                    .child(apps_col),
                            )
                            .into_any_element()
                    };
                children.push(
                    div()
                        .debug_selector(|| "home-active-workspace".to_string())
                        .child(
                            GroupBox::new()
                                .fill()
                                .title(Label::new(format!("Active Workspace — {active_name}")))
                                .content_style(StyleRefinement::default().p_3().gap_3())
                                .child(active_body),
                        )
                        .into_any_element(),
                );

                // Apply/preview results on Home too (Task 6.1, #28):
                // same store + panel as the Editor.
                children.push(self.apply_results_panel(cx));
            }
            None => {
                children.push(
                    div()
                        .debug_selector(|| "home-heading".to_string())
                        .child(Label::new("Home").text_2xl().font_semibold())
                        .into_any_element(),
                );
                children.push(Label::new("Loading state…").into_any_element());
            }
        }
        div()
            .relative()
            .size_full()
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .gap_3()
                    .p_4()
                    .h_full()
                    .id("home-scroll")
                    .overflow_y_scroll()
                    .track_scroll(&self.home_scroll)
                    .children(children),
            )
            .child(vertical_scrollbar(&self.home_scroll, "home-scrollbar"))
            .into_any_element()
    }
}

/// Responsive column count for the Home profile grid (Task F15c):
/// three columns when wide, two at medium, one when narrow. Thresholds
/// are viewport widths, so the grid reflows with the window.
pub(crate) fn profile_grid_cols(viewport_w: f32) -> u16 {
    if viewport_w >= 1200.0 {
        3
    } else if viewport_w >= 800.0 {
        2
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::profile_grid_cols;

    #[test]
    fn profile_grid_cols_breakpoints() {
        assert_eq!(profile_grid_cols(1600.0), 3);
        assert_eq!(profile_grid_cols(1200.0), 3);
        assert_eq!(profile_grid_cols(1199.0), 2);
        assert_eq!(profile_grid_cols(800.0), 2);
        assert_eq!(profile_grid_cols(799.0), 1);
    }
}
