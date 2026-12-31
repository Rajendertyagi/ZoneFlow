//! Per-slot dock cards: status/lifecycle badges, live runtime controls,
//! side/size/target selectors, inline Ambiguous/CompetingSlots candidate
//! resolution, and the collapsible Advanced drawer trigger.

use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn render_slot_card(
    state: &DockViewState,
    this: Entity<DockViewState>,
    slot: &DockSlotConfig,
    rt: Option<&DockSlotRuntimeDto>,
    anchors: &[crate::core::config::AppAnchorConfig],
    bound_hotkey: &str,
    idx: usize,
    all_ids: &[String],
    draft_rev: u64,
    picker: Entity<PickerState>,
    editor_store: Entity<EditorStore>,
    cx: &App,
) -> AnyElement {
    let slot_id = slot.id.clone();
    let expanded = state.expanded_advanced.contains(&slot.id);

    // --- Header: name, status/state badges, reorder & delete ---
    let mut badges: Vec<AnyElement> = Vec::new();
    if let Some(r) = rt {
        badges.push(status_tag(r.status, &r.status_label, cx));
        if r.has_pending_apply {
            badges.push(pill(
                "Pending Apply",
                Tag::secondary(),
                cx.theme().secondary_foreground,
            ));
        }
        if r.has_unsaved_changes {
            badges.push(pill(
                "Unsaved",
                Tag::warning(),
                cx.theme().warning_foreground,
            ));
        }
        if r.has_unapplied_changes {
            badges.push(pill(
                "Unapplied",
                Tag::warning(),
                cx.theme().warning_foreground,
            ));
        }
        if r.is_manually_detached {
            badges.push(pill(
                "Detached",
                Tag::secondary(),
                cx.theme().secondary_foreground,
            ));
        }
        if !r.is_saved_slot {
            badges.push(pill(
                "Draft Slot",
                Tag::secondary(),
                cx.theme().secondary_foreground,
            ));
        }
    } else {
        badges.push(pill(
            "Draft Slot",
            Tag::secondary(),
            cx.theme().secondary_foreground,
        ));
    }

    let reorder_up = {
        let ids = all_ids.to_vec();
        Button::new(format!("dock-up-{slot_id}"))
            .label("↑")
            .small()
            .disabled(idx == 0)
            .on_click(move |_, _, cx| {
                if idx > 0 && idx < ids.len() {
                    let mut next = ids.clone();
                    next.swap(idx - 1, idx);
                    run_command(
                        cx,
                        CommandPayload::DockSlotReorder {
                            ordered_ids: next,
                            expected_draft_rev: Some(draft_rev),
                        },
                        "reorder dock slot",
                    );
                }
            })
    };
    let reorder_down = {
        let ids = all_ids.to_vec();
        Button::new(format!("dock-down-{slot_id}"))
            .label("↓")
            .small()
            .disabled(idx + 1 >= all_ids.len())
            .on_click(move |_, _, cx| {
                if idx + 1 < ids.len() {
                    let mut next = ids.clone();
                    next.swap(idx, idx + 1);
                    run_command(
                        cx,
                        CommandPayload::DockSlotReorder {
                            ordered_ids: next,
                            expected_draft_rev: Some(draft_rev),
                        },
                        "reorder dock slot",
                    );
                }
            })
    };
    let delete_btn = {
        let id = slot_id.clone();
        Button::new(format!("dock-del-{slot_id}"))
            .label("Delete")
            .small()
            .danger()
            .on_click(move |_, _, cx| {
                run_command(
                    cx,
                    CommandPayload::DockSlotDelete { id: id.clone() },
                    "delete dock slot",
                );
            })
    };

    let header = div()
        .h_flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_2()
        .child(
            div()
                .h_flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(Label::new(slot.name.clone()).font_semibold())
                .child(Label::new(format!("({})", slot.id)).text_color(cx.theme().muted_foreground))
                .children(badges),
        )
        .child(
            div()
                .h_flex()
                .items_center()
                .gap_1()
                .child(reorder_up)
                .child(reorder_down)
                .child(delete_btn),
        )
        .into_any_element();

    // --- Live runtime controls ---
    let effective_enabled = rt.map(|r| r.effective_enabled).unwrap_or(slot.enabled);
    let runtime_row = {
        let id_toggle = slot_id.clone();
        let id_retry = slot_id.clone();
        let id_release = slot_id.clone();
        let id_pick_target = slot_id.clone();
        let id_pick_win = slot_id.clone();
        let picker_t = picker.clone();
        let editor_t = editor_store.clone();
        let picker_w = picker.clone();
        let editor_w = editor_store.clone();

        div()
            .h_flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(
                Button::new(format!("dock-toggle-{slot_id}"))
                    .label(if effective_enabled {
                        "Toggle Off (Live)"
                    } else {
                        "Toggle On (Live)"
                    })
                    .small()
                    .on_click(move |_, _, cx| {
                        run_command(
                            cx,
                            CommandPayload::DockToggleSlot {
                                slot_id: id_toggle.clone(),
                            },
                            "toggle dock slot",
                        );
                    }),
            )
            .child(
                Button::new(format!("dock-retry-{slot_id}"))
                    .label("Retry")
                    .small()
                    .on_click(move |_, _, cx| {
                        run_command(
                            cx,
                            CommandPayload::DockRetrySlot {
                                slot_id: id_retry.clone(),
                            },
                            "retry dock slot",
                        );
                    }),
            )
            .child(
                Button::new(format!("dock-release-{slot_id}"))
                    .label("Release")
                    .small()
                    .on_click(move |_, _, cx| {
                        run_command(
                            cx,
                            CommandPayload::DockReleaseSlot {
                                slot_id: id_release.clone(),
                            },
                            "release dock slot",
                        );
                    }),
            )
            .child(
                Button::new(format!("dock-pick-target-{slot_id}"))
                    .label("Pick Target…")
                    .small()
                    .on_click(move |_, _, cx| {
                        open_dock_picker(
                            &picker_t,
                            &editor_t,
                            PickerTarget::DockTarget(id_pick_target.clone()),
                            cx,
                        );
                    }),
            )
            .child(
                Button::new(format!("dock-attach-win-{slot_id}"))
                    .label("Attach Live Window…")
                    .small()
                    .on_click(move |_, _, cx| {
                        open_dock_picker(
                            &picker_w,
                            &editor_w,
                            PickerTarget::DockLiveWindow(id_pick_win.clone()),
                            cx,
                        );
                    }),
            )
            .into_any_element()
    };

    // --- Target & attached summary ---
    let target_summary = if slot.target.exe_path.trim().is_empty() {
        "No target executable configured".to_string()
    } else {
        let mut s = format!("Target: {}", slot.target.exe_path);
        if let Some(t) = slot
            .target
            .title_contains
            .as_deref()
            .filter(|t| !t.is_empty())
        {
            s.push_str(&format!(" • title~\"{t}\""));
        }
        if let Some(c) = slot.target.class_name.as_deref().filter(|c| !c.is_empty()) {
            s.push_str(&format!(" • class={c}"));
        }
        s
    };

    let mut info_lines: Vec<AnyElement> = vec![Label::new(target_summary)
        .text_color(cx.theme().muted_foreground)
        .into_any_element()];

    if let Some(r) = rt {
        if let Some(hwnd) = r.attached_hwnd {
            let title = r.attached_title.as_deref().unwrap_or("(untitled)");
            let rect_str = r
                .last_landed_rect
                .as_ref()
                .map(|b| format!(" at ({}, {}) {}×{}", b.x, b.y, b.w, b.h))
                .unwrap_or_default();
            info_lines.push(
                Label::new(format!("Attached: {title} (HWND 0x{hwnd:X}){rect_str}"))
                    .text_color(cx.theme().foreground)
                    .into_any_element(),
            );
        }
        if let Some(err) = r.last_error.as_deref() {
            info_lines.push(
                Label::new(format!("Note: {err}"))
                    .text_color(cx.theme().danger)
                    .into_any_element(),
            );
        }
    }

    // --- Side & Size row (geometry-guarded with expected_draft_rev) ---
    let side_buttons: Vec<AnyElement> = [
        DockSide::Left,
        DockSide::Right,
        DockSide::Top,
        DockSide::Bottom,
    ]
    .into_iter()
    .map(|side| {
        let id = slot_id.clone();
        let active = slot.side == side;
        Button::new(format!("dock-side-{slot_id}-{side:?}"))
            .label(side_label(side))
            .small()
            .selected(active)
            .on_click(move |_, _, cx| {
                dispatch_slot_patch(
                    id.clone(),
                    Some(draft_rev),
                    DockSlotPatchDto {
                        side: Some(side),
                        ..DockSlotPatchDto::default()
                    },
                    cx,
                );
            })
            .into_any_element()
    })
    .collect();

    let is_px = slot.size_unit == DockSizeUnit::Px;
    let step: f32 = if is_px { 20.0 } else { 2.0 };
    let cur_size = slot.size_value;
    let unit_label = if is_px { "px" } else { "%" };

    let geom_row = {
        let id_dec = slot_id.clone();
        let id_inc = slot_id.clone();
        let id_unit = slot_id.clone();
        let next_unit = if is_px {
            DockSizeUnit::Percent
        } else {
            DockSizeUnit::Px
        };
        let next_default_val = if is_px { 20.0 } else { 320.0 };

        div()
            .h_flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(Label::new("Side:"))
            .children(side_buttons)
            .child(Label::new("Size:"))
            .child(
                Button::new(format!("dock-size-dec-{slot_id}"))
                    .label("−")
                    .small()
                    .on_click(move |_, _, cx| {
                        let next = if is_px {
                            (cur_size - step).max(120.0)
                        } else {
                            (cur_size - step).max(5.0)
                        };
                        dispatch_slot_patch(
                            id_dec.clone(),
                            Some(draft_rev),
                            DockSlotPatchDto {
                                size_value: Some(next),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .child(Label::new(format!("{cur_size:.0} {unit_label}")).font_semibold())
            .child(
                Button::new(format!("dock-size-inc-{slot_id}"))
                    .label("+")
                    .small()
                    .on_click(move |_, _, cx| {
                        let next = if is_px {
                            (cur_size + step).min(1600.0)
                        } else {
                            (cur_size + step).min(60.0)
                        };
                        dispatch_slot_patch(
                            id_inc.clone(),
                            Some(draft_rev),
                            DockSlotPatchDto {
                                size_value: Some(next),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .child(
                Button::new(format!("dock-unit-{slot_id}"))
                    .label(if is_px { "Switch to %" } else { "Switch to px" })
                    .small()
                    .on_click(move |_, _, cx| {
                        dispatch_slot_patch(
                            id_unit.clone(),
                            Some(draft_rev),
                            DockSlotPatchDto {
                                size_unit: Some(next_unit),
                                size_value: Some(next_default_val),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .into_any_element()
    };

    // --- Core boolean switches ---
    let switches_row = {
        let id_en = slot_id.clone();
        let id_res = slot_id.clone();
        let id_top = slot_id.clone();
        let id_launch = slot_id.clone();
        div()
            .h_flex()
            .flex_wrap()
            .items_center()
            .gap_4()
            .child(
                Switch::new(format!("dock-slot-enabled-{slot_id}"))
                    .label("Enabled (Draft)")
                    .checked(slot.enabled)
                    .on_click(move |checked, _, cx| {
                        dispatch_slot_patch(
                            id_en.clone(),
                            None,
                            DockSlotPatchDto {
                                enabled: Some(*checked),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .child(
                Switch::new(format!("dock-slot-reserve-{slot_id}"))
                    .label("Reserve Space")
                    .checked(slot.reserve_space)
                    .on_click(move |checked, _, cx| {
                        dispatch_slot_patch(
                            id_res.clone(),
                            None,
                            DockSlotPatchDto {
                                reserve_space: Some(*checked),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .child(
                Switch::new(format!("dock-slot-topmost-{slot_id}"))
                    .label("Always on Top")
                    .checked(slot.always_on_top)
                    .on_click(move |checked, _, cx| {
                        dispatch_slot_patch(
                            id_top.clone(),
                            None,
                            DockSlotPatchDto {
                                always_on_top: Some(*checked),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .child(
                Switch::new(format!("dock-slot-autolaunch-{slot_id}"))
                    .label("Auto-launch on startup")
                    .checked(slot.auto_launch_on_startup)
                    .on_click(move |checked, _, cx| {
                        dispatch_slot_patch(
                            id_launch.clone(),
                            None,
                            DockSlotPatchDto {
                                auto_launch_on_startup: Some(*checked),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .into_any_element()
    };

    // --- Inline Ambiguous / CompetingSlots candidate picker ---
    let mut card_children: Vec<AnyElement> = vec![header, runtime_row];
    card_children.extend(info_lines);

    if let Some(r) = rt {
        if !r.ambiguous_candidates.is_empty() {
            let mut cand_buttons: Vec<AnyElement> = Vec::new();
            for (ci, cand) in r.ambiguous_candidates.iter().enumerate() {
                let sid = slot_id.clone();
                let ident = cand.identity.clone();
                let label = if cand.title.trim().is_empty() {
                    format!("HWND 0x{:X} ({})", cand.identity.hwnd, cand.exe_path)
                } else {
                    format!("{} (0x{:X})", cand.title, cand.identity.hwnd)
                };
                cand_buttons.push(
                    Button::new(format!("dock-ambig-{slot_id}-{ci}"))
                        .label(label)
                        .small()
                        .disabled(cand.is_elevated)
                        .on_click(move |_, _, cx| {
                            attach_candidate(sid.clone(), ident.clone(), cx);
                        })
                        .into_any_element(),
                );
            }
            card_children.push(
                div()
                    .v_flex()
                    .gap_2()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().warning)
                    .child(
                        Label::new("Multiple matching windows — select one to dock:")
                            .font_semibold(),
                    )
                    .child(div().h_flex().flex_wrap().gap_2().children(cand_buttons))
                    .into_any_element(),
            );
        }
    }

    card_children.push(placement::render_placement_section(
        state,
        this.clone(),
        slot,
        rt,
        anchors,
        draft_rev,
        picker.clone(),
        editor_store.clone(),
        cx,
    ));
    if matches!(slot.placement, DockPlacement::ScreenEdge) {
        card_children.push(geom_row);
    }
    card_children.push(switches_row);
    // --- Advanced toggle + collapsible drawer ---
    let adv_toggle = {
        let this_adv = this.clone();
        let id_adv = slot_id.clone();
        Button::new(format!("dock-adv-toggle-{slot_id}"))
            .label(if expanded {
                "Hide Advanced Options ▲"
            } else {
                "Advanced Options ▼"
            })
            .ghost()
            .small()
            .on_click(move |_, _, cx| {
                this_adv.update(cx, |s, cx| s.toggle_advanced(&id_adv, cx));
            })
            .into_any_element()
    };
    card_children.push(adv_toggle);

    if expanded {
        card_children.push(advanced::render_advanced_panel(
            state,
            slot,
            rt,
            bound_hotkey,
            draft_rev,
            cx,
        ));
    }

    div()
        .id(ElementId::Name(format!("dock-slot-card-{slot_id}").into()))
        .v_flex()
        .gap_2()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
        .children(card_children)
        .into_any_element()
}
