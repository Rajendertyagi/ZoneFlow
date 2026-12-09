use super::*;
use gpui_kit::prelude::FluentBuilder as _;

impl RootView {
    pub(crate) fn profiles_section(
        &self,
        snapshot: Option<&StateSnapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(snap) = snapshot else {
            return div().into_any_element();
        };
        let mut rows: Vec<AnyElement> = Vec::new();
        rows.push(
            div()
                .h_flex()
                .gap_2()
                .items_center()
                .p_2()
                .child(Label::new("Profiles"))
                .child(
                    Button::new("profile-create")
                        .label("＋ New")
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

        for (name, profile) in &snap.draft.profiles {
            let summary = snap.profiles.iter().find(|p| &p.name == name);
            let applied = summary.map(|s| s.applied).unwrap_or(false);
            let selected = summary.map(|s| s.selected).unwrap_or(false);
            let zone_count = profile.zones.len();
            let state_pills = crate::gui::widgets::profile_state_pills(name, applied, selected, cx);
            let name_sel = name.clone();

            let n_row = name.clone();
            let n_sel = name.clone();
            let n_app = name.clone();
            let n_edit = name.clone();
            let n_rename = name.clone();
            let n_dup = name.clone();
            let n_del = name.clone();

            rows.push(
                div()
                    .id(ElementId::Name(format!("profile-row-{name}").into()))
                    .debug_selector(move || format!("profile-row-{name}"))
                    .v_flex()
                    .gap_1()
                    .p_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    // Selected row fill (Task F9): secondary raised
                    // surface; applied-only rows keep the pill only so
                    // selected vs applied stay distinguishable.
                    .when(selected, |this| {
                        this.bg(cx.theme().secondary).rounded_md()
                    })
                    .cursor_pointer()
                    // Row click loads the profile into the editor (same
                    // path as ⋯→Edit: ProfileLoad via run_discardable, so
                    // dirty-confirm behaviour is identical). The ⋯ menu
                    // renders in the popover layer above the row, so its
                    // clicks never reach this handler.
                    .on_click(move |_, _, cx| {
                        crate::gui::profiles::load_profile(cx, &n_row);
                    })
                    .child(
                        div()
                            .h_flex()
                            .gap_2()
                            .items_center()
                            // Left container wraps (thumbnail/name/count/
                            // pills); the ⋯ button is a separate trailing
                            // flex_none sibling outside it, so it stays
                            // pinned at the row's right edge even when the
                            // pills wrap to a second line inside.
                            .child(
                                div()
                                    .flex()
                                    .flex_1()
                                    .min_w_0()
                                    .flex_wrap()
                                    .gap_2()
                                    .items_center()
                                    .child(crate::gui::widgets::profile_thumbnail(profile, cx))
                            // Name truncates first (flex_1 + min_w_0) with a
                            // 72px floor: below it the pills wrap to a second
                            // line instead of crushing the name (Task F7).
                            // Zone count and pills are flex_none so they
                            // stay visible at min width; the ⋯ button is
                            // pinned right by the outer row (see above).
                            .child(
                                div()
                                    .debug_selector(move || format!("profile-name-{name_sel}"))
                                    .flex_1()
                                    .min_w(rems(4.5))
                                    .child(Label::new(name.clone()).truncate()),
                            )
                            .child(
                                div().flex_none().child(
                                    Label::new(format!("{zone_count}z"))
                                        .text_color(cx.theme().muted_foreground),
                                ),
                            )
                            .children(state_pills),
                            )
                            .child(div().flex_none().child(
                                Button::new(format!("profile-menu-{name}"))
                                    .label("⋯")
                                    .ghost()
                                    .dropdown_menu(move |menu, _, _| {
                                        // The builder runs on every menu
                                        // build, so clone the captures here
                                        // and move the clones into items.
                                        let n_app = n_app.clone();
                                        let n_sel = n_sel.clone();
                                        let n_edit = n_edit.clone();
                                        let n_rename = n_rename.clone();
                                        let n_dup = n_dup.clone();
                                        let n_del = n_del.clone();
                                        menu.item(
                                            PopupMenuItem::new("Apply").on_click(
                                                move |_, _, cx| {
                                                    cx.stop_propagation();
                                                    crate::gui::profiles::apply_profile(
                                                        cx, &n_app,
                                                    )
                                                },
                                            ),
                                        )
                                        .item(
                                            PopupMenuItem::new("Select").on_click(
                                                move |_, _, cx| {
                                                    cx.stop_propagation();
                                                    crate::gui::profiles::select_profile(
                                                        cx, &n_sel,
                                                    )
                                                },
                                            ),
                                        )
                                        .item(
                                            PopupMenuItem::new("Edit").on_click(
                                                move |_, _, cx| {
                                                    cx.stop_propagation();
                                                    crate::gui::profiles::load_profile(
                                                        cx, &n_edit,
                                                    )
                                                },
                                            ),
                                        )
                                        .item(
                                            PopupMenuItem::new("Rename").on_click(
                                                move |_, window, cx| {
                                                    cx.stop_propagation();
                                                    let old = n_rename.clone();
                                                    let initial = old.clone();
                                                    crate::gui::profiles::prompt_then(
                                                        cx,
                                                        window,
                                                        "Rename profile",
                                                        &initial,
                                                        move |app, new_name| {
                                                            if !new_name.trim().is_empty()
                                                                && new_name != old
                                                            {
                                                                crate::gui::profiles::rename_profile(
                                                                    app,
                                                                    old.clone(),
                                                                    new_name,
                                                                );
                                                            }
                                                        },
                                                    );
                                                },
                                            ),
                                        )
                                        .item(
                                            PopupMenuItem::new("Duplicate").on_click(
                                                move |_, window, cx| {
                                                    cx.stop_propagation();
                                                    let source = n_dup.clone();
                                                    crate::gui::profiles::prompt_then(
                                                        cx,
                                                        window,
                                                        "Duplicate profile as",
                                                        &format!("{source} copy"),
                                                        move |app, new_name| {
                                                            if !new_name.trim().is_empty() {
                                                                crate::gui::profiles::duplicate_profile(
                                                                    app,
                                                                    source.clone(),
                                                                    new_name,
                                                                );
                                                            }
                                                        },
                                                    );
                                                },
                                            ),
                                        )
                                        .item(
                                            PopupMenuItem::new("Delete").danger().on_click(
                                                move |_, _, cx| {
                                                    cx.stop_propagation();
                                                    let target = n_del.clone();
                                                    crate::gui::profiles::confirm_then(
                                                        cx,
                                                        "Delete profile?",
                                                        &format!(
                                                            "Delete \"{target}\"? This cannot be undone."
                                                        ),
                                                        "Delete",
                                                        true,
                                                        move |app| {
                                                            crate::gui::profiles::delete_profile(
                                                                app,
                                                                target.clone(),
                                                            )
                                                        },
                                                    );
                                                },
                                            ),
                                        )
                                    }),
                            )),
                    )
                    .into_any_element(),
            );
        }

        // Height cap (Task F9): 45% of the window viewport height so
        // all profile rows stay fully visible at common sizes (1080p
        // ≈486px, 600px minimum ≈270px) instead of clipping mid-row.
        let cap_h = f32::from(window.viewport_size().height) * 0.45;
        div()
            .relative()
            .child(
                div()
                    .id("profiles-scroll")
                    .debug_selector(|| "profiles-scroll".to_string())
                    .v_flex()
                    .max_h(px(cap_h))
                    .overflow_y_scroll()
                    // Right gutter (Task 5.8 fix): keep row ⋯ buttons
                    // clear of the 16px scrollbar track overlay.
                    .pr_4()
                    .track_scroll(&self.profiles_scroll)
                    .child(div().v_flex().gap_2().children(rows)),
            )
            .child(vertical_scrollbar(
                &self.profiles_scroll,
                "profiles-scrollbar",
            ))
            .into_any_element()
    }
}
