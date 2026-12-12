use super::*;
use gpui_kit::component::Sizable as _;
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
                .w_full()
                .gap_2()
                .items_center()
                .justify_between()
                .p_2()
                .child(Label::new("Profiles").text_lg().font_semibold())
                .child(
                    Button::new("profile-create")
                        .label("＋ New")
                        .small()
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
            // Sidebar rows show the Applied pill only (selected=false):
            // selection is the row fill below, never a Selected pill.
            let state_pills = crate::gui::widgets::profile_state_pills(name, applied, false, cx);
            let name_label = if selected {
                Label::new(name.clone()).font_semibold().truncate()
            } else {
                Label::new(name.clone()).truncate()
            };
            let name_sel = name.clone();
            let zones_sel = name.clone();

            let n_row = name.clone();
            let n_sel = name.clone();
            let n_app = name.clone();
            let n_edit = name.clone();
            let n_rename = name.clone();
            let n_dup = name.clone();
            let n_del = name.clone();
            // Render-time capture for the delete confirm copy: deleting the
            // active profile while the draft is dirty also removes its
            // unsaved edits (other profiles' edits are preserved).
            let del_active_dirty = snap.dirty && snap.draft.active_profile == *name;

            rows.push(
                div()
                    .id(ElementId::Name(format!("profile-row-{name}").into()))
                    .debug_selector(move || format!("profile-row-{name}"))
                    .h_flex()
                    .items_start()
                    .gap_2()
                    .p_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    // Selected row fill: secondary raised surface only —
                    // no Selected pill on sidebar rows, so selection
                    // (fill) vs applied (pill) stay distinguishable.
                    .when(selected, |this| this.bg(cx.theme().secondary).rounded_md())
                    .cursor_pointer()
                    // Row click loads the profile into the editor (same
                    // path as ⋯→Edit: ProfileLoad via run_discardable, so
                    // dirty-confirm behaviour is identical). The ⋯ menu
                    // renders in the popover layer above the row, so its
                    // clicks never reach this handler.
                    .on_click(move |_, _, cx| {
                        crate::gui::profiles::load_profile(cx, &n_row);
                    })
                    // Clean 2-line layout (no thumbnail): line 1 = name
                    // (truncates; semibold when selected) + compact
                    // Applied pill inline; line 2 = muted pluralized
                    // zone count. The outer row is items_start so the
                    // trailing ⋯ button stays pinned top-right and
                    // never floats off-center on 2-line rows.
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .debug_selector(move || {
                                                format!("profile-name-{name_sel}")
                                            })
                                            .flex_1()
                                            .min_w_0()
                                            .child(name_label),
                                    )
                                    .children(state_pills),
                            )
                            .child(
                                div()
                                    .debug_selector(move || format!("profile-zones-{zones_sel}"))
                                    .child(
                                        Label::new(crate::gui::widgets::pluralize_zones(
                                            zone_count,
                                        ))
                                        .text_color(cx.theme().muted_foreground),
                                    ),
                            ),
                    )
                    .child(
                        div().flex_none().child(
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
                                    let del_active_dirty = del_active_dirty;
                                    menu.item(PopupMenuItem::new("Apply").on_click(
                                        move |_, _, cx| {
                                            cx.stop_propagation();
                                            crate::gui::profiles::apply_profile(cx, &n_app)
                                        },
                                    ))
                                    .item(PopupMenuItem::new("Select").on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        crate::gui::profiles::select_profile(cx, &n_sel)
                                    }))
                                    .item(PopupMenuItem::new("Edit").on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        crate::gui::profiles::load_profile(cx, &n_edit)
                                    }))
                                    .item(PopupMenuItem::new("Rename").on_click(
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
                                    ))
                                    .item(PopupMenuItem::new("Duplicate").on_click(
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
                                    ))
                                    .item(
                                        PopupMenuItem::new("Delete").danger().on_click(
                                            move |_, _, cx| {
                                                cx.stop_propagation();
                                                let target = n_del.clone();
                                                let mut description = format!(
                                                    "Delete \"{target}\"? You can undo with Ctrl+Z."
                                                );
                                                if del_active_dirty {
                                                    description.push_str(
                                                        " Unsaved edits in this profile will also be removed.",
                                                    );
                                                }
                                                crate::gui::profiles::confirm_then(
                                                    cx,
                                                    "Delete profile?",
                                                    &description,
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
                        ),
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
