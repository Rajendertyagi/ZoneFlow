//! Anchor Groups CRUD section for `View::Dock` (Stage 2 M3-B).
//!
//! Manages shared `AppAnchorConfig` records with `expected_draft_rev` protection,
//! last-anchor delete guards, mode-aware reassignment chooser, and `Observe` ↔
//! `MakeRoom` compatibility checks.

use super::*;
use crate::core::config::{
    AppAnchorConfig, AppAnchorMode, DockAnchorRef, DockPlacement, MakeRoomSplitPrecedence,
};
use crate::core::contracts::dto::{DockAnchorRuntimeDto, DockAnchorStatusDto};

/// Create a new default `AppAnchorConfig`, delegating unique ID allocation to the backend.
pub(crate) fn dispatch_create_default_anchor(existing_count: usize, cx: &mut App) {
    let idx = existing_count + 1;
    let anchor = AppAnchorConfig {
        id: String::new(),
        name: format!("App Anchor {idx}"),
        mode: AppAnchorMode::Observe,
        ..AppAnchorConfig::default()
    };
    run_command_capture(
        cx,
        CommandPayload::DockAnchorCreate {
            anchor: Box::new(anchor),
        },
        |app, res| {
            if let Err(e) = res {
                push_error(app, &format!("Create anchor failed: {e}"));
            }
        },
    );
}

pub(crate) fn dispatch_anchor_update(anchor: AppAnchorConfig, draft_rev: u64, cx: &mut App) {
    run_command_capture(
        cx,
        CommandPayload::DockAnchorUpdate {
            anchor: Box::new(anchor),
            expected_draft_rev: Some(draft_rev),
        },
        |app, res| {
            if let Err(e) = res {
                push_error(app, &format!("Update anchor failed: {e}"));
            }
        },
    );
}

fn dispatch_attach_anchor(anchor_id: String, identity: WindowIdentityDto, cx: &mut App) {
    run_command_capture(
        cx,
        CommandPayload::DockAttachAnchor {
            anchor_id,
            identity,
        },
        |app, res| {
            if let Err(e) = res {
                push_error(app, &format!("Attach anchor failed: {e}"));
            }
        },
    );
}

/// Sequentially normalize referencing slots with mandatory `expected_draft_rev`
/// on every mutation, stopping immediately if any revision check fails.
fn dispatch_normalize_slots_sequenced(
    mut queue: std::collections::VecDeque<(String, DockPlacement)>,
    expected_rev: u64,
    cx: &mut App,
) {
    let Some((slot_id, placement)) = queue.pop_front() else {
        return;
    };
    run_command_capture(
        cx,
        CommandPayload::DockSlotPatch {
            id: slot_id,
            expected_draft_rev: Some(expected_rev),
            patch: Box::new(DockSlotPatchDto {
                placement: Some(placement),
                ..DockSlotPatchDto::default()
            }),
        },
        move |app, res| match res {
            Ok(val) => {
                let next_rev = val
                    .get("draft_rev")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(expected_rev + 1);
                dispatch_normalize_slots_sequenced(queue, next_rev, app);
            }
            Err(e) => {
                push_error(app, &format!("Normalize referencing slot failed: {e}"));
            }
        },
    );
}

pub(super) fn render_anchors_section(
    state: &DockViewState,
    this: Entity<DockViewState>,
    snap: &StateSnapshot,
    picker: Entity<PickerState>,
    editor_store: Entity<EditorStore>,
    cx: &App,
) -> AnyElement {
    let anchors = &snap.draft.dock.app_anchors;
    let slots = &snap.draft.dock.slots;
    let draft_rev = snap.draft_rev;

    let rt_map: BTreeMap<&str, &DockAnchorRuntimeDto> = snap
        .dock
        .anchors
        .iter()
        .map(|r| (r.anchor_id.as_str(), r))
        .collect();

    let count = anchors.len();
    let add_btn = Button::new("dock-add-anchor")
        .label("+ Add App Anchor")
        .small()
        .on_click(move |_, _, cx| {
            dispatch_create_default_anchor(count, cx);
        });

    let header = div()
        .h_flex()
        .items_center()
        .justify_between()
        .gap_2()
        .child(Label::new(format!("App Anchors ({count})")).font_semibold())
        .child(add_btn)
        .into_any_element();

    let mut body: Vec<AnyElement> = vec![header];
    if anchors.is_empty() {
        body.push(
            div()
                .p_3()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().border)
                .child(
                    Label::new(
                        "No App Anchors yet. Add an anchor to dock companion windows relative to an application (Observe or Make-Room).",
                    )
                    .text_color(cx.theme().muted_foreground),
                )
                .into_any_element(),
        );
    } else {
        for anchor in anchors {
            let rt = rt_map.get(anchor.id.as_str()).copied();
            body.push(render_anchor_card(
                state,
                this.clone(),
                anchor,
                rt,
                anchors,
                slots,
                draft_rev,
                picker.clone(),
                editor_store.clone(),
                cx,
            ));
        }
    }

    div().v_flex().gap_2().children(body).into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_anchor_card(
    state: &DockViewState,
    this: Entity<DockViewState>,
    anchor: &AppAnchorConfig,
    rt: Option<&DockAnchorRuntimeDto>,
    all_anchors: &[AppAnchorConfig],
    slots: &[DockSlotConfig],
    draft_rev: u64,
    picker: Entity<PickerState>,
    editor_store: Entity<EditorStore>,
    cx: &App,
) -> AnyElement {
    let anchor_id = anchor.id.clone();
    let referencing_slots: Vec<&DockSlotConfig> = slots
        .iter()
        .filter(|s| {
            matches!(
                &s.placement,
                DockPlacement::Relative {
                    anchor: DockAnchorRef::App { anchor_id: aid },
                    ..
                } if aid == &anchor.id
            )
        })
        .collect();
    let ref_count = referencing_slots.len();

    // Status badges
    let mut badges: Vec<AnyElement> = Vec::new();
    if let Some(r) = rt {
        let tag = match r.status {
            DockAnchorStatusDto::Bound => pill(
                &r.status_label,
                Tag::success(),
                cx.theme().success_foreground,
            ),
            DockAnchorStatusDto::Ambiguous => pill(
                &r.status_label,
                Tag::warning(),
                cx.theme().warning_foreground,
            ),
            DockAnchorStatusDto::Quarantined => {
                pill(&r.status_label, Tag::danger(), cx.theme().danger_foreground)
            }
            DockAnchorStatusDto::Watching
            | DockAnchorStatusDto::Hidden
            | DockAnchorStatusDto::Maximized => pill(
                &r.status_label,
                Tag::secondary(),
                cx.theme().secondary_foreground,
            ),
        };
        badges.push(tag);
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
    } else {
        badges.push(pill(
            "Draft Anchor",
            Tag::secondary(),
            cx.theme().secondary_foreground,
        ));
    }
    badges.push(pill(
        &format!("{ref_count} slot(s)"),
        Tag::secondary(),
        cx.theme().secondary_foreground,
    ));

    // Delete button + guard
    let is_last_referenced = ref_count > 0 && all_anchors.len() <= 1;
    let needs_reassign = ref_count > 0 && all_anchors.len() >= 2;
    let del_btn = {
        let aid = anchor_id.clone();
        let this_del = this.clone();
        let default_target = all_anchors
            .iter()
            .find(|a| a.id != anchor.id)
            .map(|a| a.id.clone());
        Button::new(format!("dock-anchor-del-{anchor_id}"))
            .label("Delete")
            .small()
            .danger()
            .disabled(is_last_referenced)
            .on_click(move |_, _, cx| {
                if needs_reassign {
                    this_del.update(cx, |s, cx| {
                        s.pending_anchor_delete = Some((aid.clone(), default_target.clone()));
                        cx.notify();
                    });
                } else {
                    run_command_capture(
                        cx,
                        CommandPayload::DockAnchorDelete {
                            anchor_id: aid.clone(),
                            reassign_to_anchor_id: None,
                            expected_draft_rev: Some(draft_rev),
                        },
                        |app, res| {
                            if let Err(e) = res {
                                push_error(app, &format!("Delete anchor failed: {e}"));
                            }
                        },
                    );
                }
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
                .child(Label::new(anchor.name.clone()).font_semibold())
                .child(
                    Label::new(format!("({})", anchor.id)).text_color(cx.theme().muted_foreground),
                )
                .children(badges),
        )
        .child(del_btn)
        .into_any_element();

    let mut rows: Vec<AnyElement> = vec![header];

    if is_last_referenced {
        rows.push(
            Label::new("Switch or remove referencing slots before deleting the last anchor.")
                .text_color(cx.theme().muted_foreground)
                .into_any_element(),
        );
    }

    // Inline reassignment chooser when deleting a referenced anchor with >= 2 anchors
    if let Some((pending_id, selected_target)) = &state.pending_anchor_delete {
        if pending_id == &anchor.id {
            let other_anchors: Vec<&AppAnchorConfig> =
                all_anchors.iter().filter(|a| a.id != anchor.id).collect();
            let chosen_id = selected_target
                .clone()
                .or_else(|| other_anchors.first().map(|a| a.id.clone()));
            let chosen_anchor = chosen_id
                .as_deref()
                .and_then(|cid| other_anchors.iter().find(|a| a.id == cid).copied());

            let incompatible_count = chosen_anchor
                .map(|target_a| {
                    referencing_slots
                        .iter()
                        .filter(|s| {
                            !placement::placement_compatible_with_anchor_mode(
                                &s.placement,
                                target_a.mode,
                            )
                        })
                        .count()
                })
                .unwrap_or(0);

            let mut target_btns: Vec<AnyElement> = Vec::new();
            for other in &other_anchors {
                let this_sel = this.clone();
                let pend_id = anchor_id.clone();
                let oid = other.id.clone();
                let active = chosen_id.as_deref() == Some(other.id.as_str());
                target_btns.push(
                    Button::new(format!("dock-reassign-opt-{anchor_id}-{}", other.id))
                        .label(other.name.clone())
                        .small()
                        .selected(active)
                        .on_click(move |_, _, cx| {
                            this_sel.update(cx, |s, cx| {
                                s.pending_anchor_delete =
                                    Some((pend_id.clone(), Some(oid.clone())));
                                cx.notify();
                            });
                        })
                        .into_any_element(),
                );
            }

            let this_cancel = this.clone();
            let this_confirm = this.clone();
            let del_id = anchor_id.clone();
            let target_id_opt = chosen_id.clone();

            let mut chooser = div()
                .v_flex()
                .gap_2()
                .p_2()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().warning)
                .child(Label::new(format!(
                    "Reassign {ref_count} referencing slot(s) before deleting:"
                )))
                .child(div().h_flex().flex_wrap().gap_1().children(target_btns));
            if incompatible_count > 0 {
                chooser = chooser.child(
                    Label::new(format!(
                        "{incompatible_count} slot(s) will need normalization on the target anchor after reassignment."
                    ))
                    .text_color(cx.theme().warning),
                );
            }
            chooser = chooser.child(
                div()
                    .h_flex()
                    .gap_2()
                    .child(
                        Button::new(format!("dock-reassign-confirm-{anchor_id}"))
                            .label("Confirm Reassign & Delete")
                            .small()
                            .danger()
                            .disabled(target_id_opt.is_none())
                            .on_click(move |_, _, cx| {
                                let Some(target_id) = target_id_opt.clone() else {
                                    return;
                                };
                                let this_done = this_confirm.clone();
                                run_command_capture(
                                    cx,
                                    CommandPayload::DockAnchorDelete {
                                        anchor_id: del_id.clone(),
                                        reassign_to_anchor_id: Some(target_id),
                                        expected_draft_rev: Some(draft_rev),
                                    },
                                    move |app, res| match res {
                                        Ok(_) => {
                                            this_done.update(app, |s, cx| {
                                                s.pending_anchor_delete = None;
                                                cx.notify();
                                            });
                                        }
                                        Err(e) => {
                                            push_error(app, &format!("Delete anchor failed: {e}"));
                                        }
                                    },
                                );
                            }),
                    )
                    .child(
                        Button::new(format!("dock-reassign-cancel-{anchor_id}"))
                            .label("Cancel")
                            .small()
                            .on_click(move |_, _, cx| {
                                this_cancel.update(cx, |s, cx| {
                                    s.pending_anchor_delete = None;
                                    cx.notify();
                                });
                            }),
                    ),
            );
            rows.push(chooser.into_any_element());
        }
    }

    // Inline Ambiguous candidate picker for anchor disambiguation
    if let Some(r) = rt {
        if r.status == DockAnchorStatusDto::Ambiguous && !r.ambiguous_candidates.is_empty() {
            let mut cand_buttons: Vec<AnyElement> = Vec::new();
            for (ci, cand) in r.ambiguous_candidates.iter().enumerate() {
                let aid = anchor_id.clone();
                let ident = cand.identity.clone();
                let label = if cand.title.trim().is_empty() {
                    format!("HWND 0x{:X} ({})", cand.identity.hwnd, cand.exe_path)
                } else {
                    format!("{} (0x{:X})", cand.title, cand.identity.hwnd)
                };
                cand_buttons.push(
                    Button::new(format!("dock-anchor-ambig-{anchor_id}-{ci}"))
                        .label(label)
                        .small()
                        .disabled(cand.is_elevated)
                        .on_click(move |_, _, cx| {
                            dispatch_attach_anchor(aid.clone(), ident.clone(), cx);
                        })
                        .into_any_element(),
                );
            }
            rows.push(
                div()
                    .v_flex()
                    .gap_2()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().warning)
                    .child(
                        Label::new("Multiple matching windows — select one to bind anchor:")
                            .font_semibold(),
                    )
                    .child(div().h_flex().flex_wrap().gap_2().children(cand_buttons))
                    .into_any_element(),
            );
        }
    }

    // Explicit incompatibility warning + manual normalize action for referencing slots
    let current_incompat: Vec<(String, DockPlacement)> = referencing_slots
        .iter()
        .filter(|s| !placement::placement_compatible_with_anchor_mode(&s.placement, anchor.mode))
        .map(|s| {
            (
                s.id.clone(),
                placement::normalize_placement_for_anchor_mode(
                    &s.placement,
                    &anchor.id,
                    anchor.mode,
                ),
            )
        })
        .collect();
    if !current_incompat.is_empty() {
        let count = current_incompat.len();
        let mode_label = match anchor.mode {
            AppAnchorMode::Observe => "Observe",
            AppAnchorMode::MakeRoom => "Make-Room",
        };
        let to_normalize = current_incompat;
        rows.push(
            div()
                .h_flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .p_2()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().warning)
                .child(
                    Label::new(format!(
                        "{count} referencing slot(s) have placement incompatible with {mode_label} mode."
                    ))
                    .text_color(cx.theme().warning),
                )
                .child(
                    Button::new(format!("dock-anchor-normalize-{anchor_id}"))
                        .label("Normalize referencing slots")
                        .small()
                        .on_click(move |_, _, cx| {
                            dispatch_normalize_slots_sequenced(
                                std::collections::VecDeque::from(to_normalize.clone()),
                                draft_rev,
                                cx,
                            );
                        }),
                )
                .into_any_element(),
        );
    }

    // Target picker buttons + Mode toggle
    {
        let aid_t = anchor_id.clone();
        let aid_w = anchor_id.clone();
        let p_t = picker.clone();
        let e_t = editor_store.clone();
        let p_w = picker.clone();
        let e_w = editor_store.clone();

        let is_obs = anchor.mode == AppAnchorMode::Observe;
        let is_mr = anchor.mode == AppAnchorMode::MakeRoom;
        let anchor_obs = {
            let mut a = anchor.clone();
            a.mode = AppAnchorMode::Observe;
            a
        };
        let anchor_mr = {
            let mut a = anchor.clone();
            a.mode = AppAnchorMode::MakeRoom;
            a
        };

        rows.push(
            div()
                .h_flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    Button::new(format!("dock-anchor-pick-target-{anchor_id}"))
                        .label("Pick Target…")
                        .small()
                        .on_click(move |_, _, cx| {
                            open_dock_picker(
                                &p_t,
                                &e_t,
                                PickerTarget::DockAnchorTarget(aid_t.clone()),
                                cx,
                            );
                        }),
                )
                .child(
                    Button::new(format!("dock-anchor-pick-win-{anchor_id}"))
                        .label("Pick Live Window…")
                        .small()
                        .on_click(move |_, _, cx| {
                            open_dock_picker(
                                &p_w,
                                &e_w,
                                PickerTarget::DockAnchorLiveWindow(aid_w.clone()),
                                cx,
                            );
                        }),
                )
                .child(Label::new("Mode:"))
                .child(
                    Button::new(format!("dock-anchor-mode-obs-{anchor_id}"))
                        .label("Observe")
                        .small()
                        .selected(is_obs)
                        .on_click(move |_, _, cx| {
                            if !is_obs {
                                dispatch_anchor_update(anchor_obs.clone(), draft_rev, cx);
                            }
                        }),
                )
                .child(
                    Button::new(format!("dock-anchor-mode-mr-{anchor_id}"))
                        .label("Make-Room")
                        .small()
                        .selected(is_mr)
                        .on_click(move |_, _, cx| {
                            if !is_mr {
                                dispatch_anchor_update(anchor_mr.clone(), draft_rev, cx);
                            }
                        }),
                )
                .into_any_element(),
        );
    }

    // Make-Room specific controls (split precedence + editable min target W × H)
    if anchor.mode == AppAnchorMode::MakeRoom {
        let a_tb = {
            let mut a = anchor.clone();
            a.split_precedence = MakeRoomSplitPrecedence::TopBottomFirst;
            a
        };
        let a_lr = {
            let mut a = anchor.clone();
            a.split_precedence = MakeRoomSplitPrecedence::LeftRightFirst;
            a
        };
        let mut mr_row = div()
            .h_flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(Label::new("Split:"))
            .child(
                Button::new(format!("dock-anchor-split-tb-{anchor_id}"))
                    .label("Top/Bottom First")
                    .small()
                    .selected(anchor.split_precedence == MakeRoomSplitPrecedence::TopBottomFirst)
                    .on_click(move |_, _, cx| {
                        dispatch_anchor_update(a_tb.clone(), draft_rev, cx);
                    }),
            )
            .child(
                Button::new(format!("dock-anchor-split-lr-{anchor_id}"))
                    .label("Left/Right First")
                    .small()
                    .selected(anchor.split_precedence == MakeRoomSplitPrecedence::LeftRightFirst)
                    .on_click(move |_, _, cx| {
                        dispatch_anchor_update(a_lr.clone(), draft_rev, cx);
                    }),
            );
        if let Some(inputs) = state.anchor_inputs.get(&anchor.id) {
            let base_anchor = anchor.clone();
            let min_w_in = inputs.min_target_width_px.clone();
            let min_h_in = inputs.min_target_height_px.clone();
            mr_row = mr_row
                .child(Label::new("Min target:"))
                .child(
                    div()
                        .w(px(72.0))
                        .child(Input::new(&inputs.min_target_width_px)),
                )
                .child(Label::new("×"))
                .child(
                    div()
                        .w(px(72.0))
                        .child(Input::new(&inputs.min_target_height_px)),
                )
                .child(Label::new("px").text_color(cx.theme().muted_foreground))
                .child(
                    Button::new(format!("dock-anchor-min-size-{anchor_id}"))
                        .label("Apply")
                        .small()
                        .on_click(move |_, _, cx| {
                            let mut a = base_anchor.clone();
                            if let Ok(w) = min_w_in.read(cx).value().trim().parse::<i32>() {
                                a.min_target_width_px = w;
                            }
                            if let Ok(h) = min_h_in.read(cx).value().trim().parse::<i32>() {
                                a.min_target_height_px = h;
                            }
                            dispatch_anchor_update(a, draft_rev, cx);
                        }),
                );
        }
        rows.push(mr_row.into_any_element());
    }

    // Buffered text fields (signature-gated) + Update Anchor button
    if let Some(inputs) = state.anchor_inputs.get(&anchor.id) {
        let base_anchor = anchor.clone();
        let name_in = inputs.name.clone();
        let exe_in = inputs.exe_path.clone();
        let title_in = inputs.title_contains.clone();
        let cls_in = inputs.class_name.clone();
        let min_w_in = inputs.min_target_width_px.clone();
        let min_h_in = inputs.min_target_height_px.clone();
        rows.push(
            div()
                .h_flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(div().w(px(140.0)).child(Input::new(&inputs.name)))
                .child(div().w(px(220.0)).child(Input::new(&inputs.exe_path)))
                .child(div().w(px(140.0)).child(Input::new(&inputs.title_contains)))
                .child(div().w(px(140.0)).child(Input::new(&inputs.class_name)))
                .child(
                    Button::new(format!("dock-anchor-save-text-{anchor_id}"))
                        .label("Update Anchor")
                        .small()
                        .on_click(move |_, _, cx| {
                            let mut a = base_anchor.clone();
                            let name = name_in.read(cx).value().trim().to_string();
                            if !name.is_empty() {
                                a.name = name;
                            }
                            a.matcher.exe_path = exe_in.read(cx).value().trim().to_string();
                            let title = title_in.read(cx).value().trim().to_string();
                            a.matcher.title_contains = (!title.is_empty()).then_some(title);
                            let cls = cls_in.read(cx).value().trim().to_string();
                            a.matcher.class_name = (!cls.is_empty()).then_some(cls);
                            if let Ok(w) = min_w_in.read(cx).value().trim().parse::<i32>() {
                                a.min_target_width_px = w;
                            }
                            if let Ok(h) = min_h_in.read(cx).value().trim().parse::<i32>() {
                                a.min_target_height_px = h;
                            }
                            dispatch_anchor_update(a, draft_rev, cx);
                        }),
                )
                .into_any_element(),
        );
    }

    div()
        .v_flex()
        .gap_2()
        .p_3()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().secondary)
        .children(rows)
        .into_any_element()
}
