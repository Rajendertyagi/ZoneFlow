use super::*;
use crate::gui::widgets::section_flex;
use gpui_kit::component::group_box::{GroupBox, GroupBoxVariants};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Sizable, Size as UiSize};

impl RootView {
    pub(crate) fn home_view(&self, snapshot: Option<&StateSnapshot>, cx: &App) -> AnyElement {
        let mut children: Vec<AnyElement> = vec![
            div()
                .debug_selector(|| "home-heading".to_string())
                .child(Label::new("Home").text_2xl().font_semibold())
                .into_any_element(),
            self.duplicate_banner(snapshot, cx),
        ];
        match snapshot {
            Some(snap) => {
                let enabled = snap.enabled;
                children.push(
                    div()
                        .h_flex()
                        .flex_wrap()
                        .gap_2()
                        .items_center()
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
                        .child(
                            Button::new("home-preview")
                                .label("Preview")
                                .on_click(|_, _, cx| {
                                    crate::gui::commands::run_apply(cx, CommandPayload::Preview)
                                }),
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
                        .into_any_element(),
                );
                // Status cards (Task 6.1, F15b): Fill section cards
                // in an even flex grid — each card `flex_1` with an
                // 8rem floor (see `section_flex`), wrapping only when
                // genuinely narrow, all sharing the row height. Each
                // value is a single row with a 1.5rem floor (the
                // Small Save button's height) so the Draft card —
                // label + inline Small Save while dirty — matches
                // the label-only cards instead of stretching the row.
                let applied_zones = snap
                    .profiles
                    .iter()
                    .find(|p| p.applied)
                    .map(|p| p.zone_count)
                    .unwrap_or(0);
                let value_row = |value: AnyElement| -> AnyElement {
                    div()
                        .h_flex()
                        .gap_2()
                        .items_center()
                        .min_h(rems(1.5))
                        .child(div().flex_1().min_w_0().child(value))
                        .into_any_element()
                };
                let mut draft_row = div()
                    .h_flex()
                    .gap_2()
                    .items_center()
                    .min_h(rems(1.5))
                    .child(div().flex_1().min_w_0().child(Label::new(if snap.dirty {
                        "Unsaved draft"
                    } else {
                        "Saved"
                    })));
                if snap.dirty {
                    draft_row = draft_row.child(
                        Button::new("home-save-draft")
                            .small()
                            .label("Save")
                            .on_click(|_, _, cx| {
                                crate::gui::commands::run_command(cx, CommandPayload::Save, "save");
                            }),
                    );
                }
                children.push(
                    div()
                        .h_flex()
                        .flex_wrap()
                        .items_stretch()
                        .gap_2()
                        .children(vec![
                            section_flex(
                                "Applied profile",
                                vec![value_row(
                                    Label::new(format!(
                                        "{} · {}",
                                        snap.applied,
                                        crate::gui::widgets::pluralize_zones(applied_zones)
                                    ))
                                    .into_any_element(),
                                )],
                            ),
                            section_flex(
                                "Selected profile",
                                vec![value_row(
                                    Label::new(snap.selected.clone()).into_any_element(),
                                )],
                            ),
                            section_flex(
                                "Work area",
                                vec![value_row(
                                    Label::new(format!(
                                        "{}×{}",
                                        snap.status.work_area.w, snap.status.work_area.h
                                    ))
                                    .into_any_element(),
                                )],
                            ),
                            section_flex(
                                "Layout",
                                vec![value_row(
                                    Label::new(if enabled { "Enabled" } else { "Disabled" })
                                        .into_any_element(),
                                )],
                            ),
                            section_flex("Draft", vec![draft_row.into_any_element()]),
                        ])
                        .into_any_element(),
                );

                // Profile cards (Task 6.1, F15b): gpui-kit GroupBox
                // (fill) is the card surface inside a clickable
                // wrapper — whole-card click loads (same ProfileLoad
                // path as Editor rows); Apply/Edit stop propagation.
                // Edit also navigates to Editor. Cards share the row
                // evenly (`flex_1`, 18rem floor so the two columns
                // never crowd) instead of a fixed width leaving the
                // rest of the row empty. Inside, a two-column layout:
                // details (name/count/pills/buttons pinned to the
                // bottom) on the left, the monitor-style zone preview
                // on the right. The pills row reserves a Tag's height
                // even when empty so every card's content height —
                // and thus its Apply button y — matches its row
                // neighbours (Task F7).
                let mut profile_cards: Vec<AnyElement> = Vec::new();
                for (name, profile) in &snap.draft.profiles {
                    let summary = snap.profiles.iter().find(|p| &p.name == name);
                    let applied = summary.map(|s| s.applied).unwrap_or(false);
                    let selected = summary.map(|s| s.selected).unwrap_or(false);
                    let zone_count = profile.zones.len();
                    let n_load = name.clone();
                    let n_apply = name.clone();
                    let n_edit = name.clone();
                    let sel_name = name.clone();
                    let info_name = name.clone();
                    let preview_wrap_name = name.clone();
                    let editor_store = self.editor_store.clone();
                    profile_cards.push(
                        div()
                            .id(ElementId::Name(format!("home-profile-{name}").into()))
                            .debug_selector(move || format!("home-profile-{sel_name}"))
                            .flex_1()
                            .min_w(rems(18.0))
                            .cursor_pointer()
                            .on_click(move |_, _, cx| {
                                crate::gui::profiles::load_profile(cx, &n_load);
                            })
                            .child(
                                GroupBox::new()
                                    .fill()
                                    .h_full()
                                    .content_style(
                                        StyleRefinement::default().p_3().gap_2().h_full().flex_1(),
                                    )
                                    .child(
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
                                                    .child(
                                                        Label::new(name.clone())
                                                            .font_semibold()
                                                            .truncate(),
                                                    )
                                                    .child(
                                                        Label::new(
                                                            crate::gui::widgets::pluralize_zones(
                                                                zone_count,
                                                            ),
                                                        )
                                                        .text_color(
                                                            cx.theme().muted_foreground,
                                                        ),
                                                    )
                                                    .child(
                                                        div()
                                                            .h_flex()
                                                            .gap_1()
                                                            .min_h(rems(1.625))
                                                            .children(
                                                                crate::gui::widgets::profile_state_pills(
                                                                    name, applied, selected, cx,
                                                                ),
                                                            ),
                                                    )
                                                    // Spacer pins the button row to the card bottom
                                                    // so cards in a wrap row align (Task F7).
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
                                                                .label("Apply")
                                                                .on_click(move |_, _, cx| {
                                                                    cx.stop_propagation();
                                                                    crate::gui::profiles::apply_profile(
                                                                        cx, &n_apply,
                                                                    );
                                                                }),
                                                            )
                                                            .child(
                                                                Button::new(format!(
                                                                    "home-edit-{name}"
                                                                ))
                                                                .small()
                                                                .ghost()
                                                                .label("Edit")
                                                                .on_click(move |_, _, cx| {
                                                                    cx.stop_propagation();
                                                                    crate::gui::profiles::load_profile(
                                                                        cx, &n_edit,
                                                                    );
                                                                    editor_store.update(cx, |e, cx| {
                                                                        e.view = View::Editor;
                                                                        cx.notify();
                                                                    });
                                                                }),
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
                children.push(
                    div()
                        .h_flex()
                        .flex_wrap()
                        .items_stretch()
                        .gap_2()
                        .children(profile_cards)
                        .into_any_element(),
                );

                // Apply/preview results on Home too (Task 6.1, #28):
                // same store + panel as the Editor.
                children.push(self.apply_results_panel(cx));
            }
            None => children.push(Label::new("Loading state…").into_any_element()),
        }
        div()
            .relative()
            .size_full()
            .child(
                div()
                    .v_flex()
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
