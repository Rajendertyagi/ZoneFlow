//! Collapsible Advanced panel for a dock slot covering all remaining
//! `DockSlotConfig` and `DockTargetSpec` fields via field-specific
//! `DockSlotPatch` updates.

use super::*;

pub(super) fn render_advanced_panel(
    state: &DockViewState,
    slot: &DockSlotConfig,
    rt: Option<&DockSlotRuntimeDto>,
    bound_hotkey: &str,
    draft_rev: u64,
    cx: &App,
) -> AnyElement {
    let slot_id = slot.id.clone();
    let mut rows: Vec<AnyElement> = Vec::new();

    // 1. Name + Target text fields (committed together via "Apply Text Fields" button)
    if let Some(inputs) = state.slot_inputs.get(&slot.id) {
        let id_commit = slot_id.clone();
        let name_in = inputs.name.clone();
        let exe_in = inputs.exe_path.clone();
        let args_in = inputs.launch_args.clone();
        let wd_in = inputs.working_dir.clone();
        let title_in = inputs.title_contains.clone();
        let cls_in = inputs.class_name.clone();

        rows.push(
            div()
                .v_flex()
                .gap_2()
                .child(labeled_input("Slot name", &inputs.name))
                .child(labeled_input("Target executable", &inputs.exe_path))
                .child(labeled_input("Launch arguments", &inputs.launch_args))
                .child(labeled_input("Working directory", &inputs.working_dir))
                .child(labeled_input("Title contains", &inputs.title_contains))
                .child(labeled_input("Window class", &inputs.class_name))
                .child(
                    div().h_flex().justify_end().child(
                        Button::new(format!("dock-adv-commit-text-{slot_id}"))
                            .label("Update Text Fields")
                            .small()
                            .on_click(move |_, _, cx| {
                                let name = name_in.read(cx).value().trim().to_string();
                                let exe = exe_in.read(cx).value().trim().to_string();
                                let args_raw = args_in.read(cx).value().to_string();
                                let launch_args: Vec<String> =
                                    args_raw.split_whitespace().map(|s| s.to_string()).collect();
                                let wd = wd_in.read(cx).value().trim().to_string();
                                let title = title_in.read(cx).value().trim().to_string();
                                let cls = cls_in.read(cx).value().trim().to_string();

                                dispatch_slot_patch(
                                    id_commit.clone(),
                                    None,
                                    DockSlotPatchDto {
                                        name: (!name.is_empty()).then_some(name),
                                        target: Some(DockTargetPatchDto {
                                            exe_path: Some(exe),
                                            launch_args: Some(launch_args),
                                            working_dir: Some((!wd.is_empty()).then_some(wd)),
                                            title_contains: Some(
                                                (!title.is_empty()).then_some(title),
                                            ),
                                            class_name: Some((!cls.is_empty()).then_some(cls)),
                                            launch_mode: None,
                                        }),
                                        ..DockSlotPatchDto::default()
                                    },
                                    cx,
                                );
                            }),
                    ),
                )
                .into_any_element(),
        );
    }

    // 2. Launch mode selector
    let launch_buttons: Vec<AnyElement> = [LaunchMode::Launch, LaunchMode::Attach]
        .into_iter()
        .map(|mode| {
            let id = slot_id.clone();
            let active = slot.target.launch_mode == mode;
            Button::new(format!("dock-lmode-{slot_id}-{mode:?}"))
                .label(launch_mode_label(mode))
                .small()
                .selected(active)
                .on_click(move |_, _, cx| {
                    dispatch_slot_patch(
                        id.clone(),
                        None,
                        DockSlotPatchDto {
                            target: Some(DockTargetPatchDto {
                                launch_mode: Some(mode),
                                ..DockTargetPatchDto::default()
                            }),
                            ..DockSlotPatchDto::default()
                        },
                        cx,
                    );
                })
                .into_any_element()
        })
        .collect();
    rows.push(
        div()
            .h_flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(Label::new("Launch mode:"))
            .children(launch_buttons)
            .into_any_element(),
    );

    // 3. Min size, Max size, Gap steppers
    let min_px = slot.min_size_px;
    let max_px = slot.max_size_px;
    let gap_px = slot.gap_px;
    let id_min_d = slot_id.clone();
    let id_min_i = slot_id.clone();
    let id_max_d = slot_id.clone();
    let id_max_i = slot_id.clone();
    let id_gap_d = slot_id.clone();
    let id_gap_i = slot_id.clone();

    rows.push(
        div()
            .h_flex()
            .flex_wrap()
            .items_center()
            .gap_3()
            .child(Label::new("Min:"))
            .child(
                Button::new(format!("dock-min-dec-{slot_id}"))
                    .label("−")
                    .small()
                    .on_click(move |_, _, cx| {
                        dispatch_slot_patch(
                            id_min_d.clone(),
                            Some(draft_rev),
                            DockSlotPatchDto {
                                min_size_px: Some((min_px - 20).max(120)),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .child(Label::new(format!("{min_px} px")))
            .child(
                Button::new(format!("dock-min-inc-{slot_id}"))
                    .label("+")
                    .small()
                    .on_click(move |_, _, cx| {
                        dispatch_slot_patch(
                            id_min_i.clone(),
                            Some(draft_rev),
                            DockSlotPatchDto {
                                min_size_px: Some((min_px + 20).min(max_px)),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .child(Label::new("Max:"))
            .child(
                Button::new(format!("dock-max-dec-{slot_id}"))
                    .label("−")
                    .small()
                    .on_click(move |_, _, cx| {
                        dispatch_slot_patch(
                            id_max_d.clone(),
                            Some(draft_rev),
                            DockSlotPatchDto {
                                max_size_px: Some((max_px - 40).max(min_px)),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .child(Label::new(format!("{max_px} px")))
            .child(
                Button::new(format!("dock-max-inc-{slot_id}"))
                    .label("+")
                    .small()
                    .on_click(move |_, _, cx| {
                        dispatch_slot_patch(
                            id_max_i.clone(),
                            Some(draft_rev),
                            DockSlotPatchDto {
                                max_size_px: Some((max_px + 40).min(2400)),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .child(Label::new("Gap:"))
            .child(
                Button::new(format!("dock-gap-dec-{slot_id}"))
                    .label("−")
                    .small()
                    .on_click(move |_, _, cx| {
                        dispatch_slot_patch(
                            id_gap_d.clone(),
                            None,
                            DockSlotPatchDto {
                                gap_px: Some((gap_px - 2).max(0)),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .child(Label::new(format!("{gap_px} px")))
            .child(
                Button::new(format!("dock-gap-inc-{slot_id}"))
                    .label("+")
                    .small()
                    .on_click(move |_, _, cx| {
                        dispatch_slot_patch(
                            id_gap_i.clone(),
                            None,
                            DockSlotPatchDto {
                                gap_px: Some((gap_px + 2).min(64)),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .into_any_element(),
    );

    // 4. All remaining boolean behavior options
    let id_exp = slot_id.clone();
    let id_drag = slot_id.clone();
    let id_learn = slot_id.clone();
    let id_rem = slot_id.clone();
    let id_reatt = slot_id.clone();
    let id_start = slot_id.clone();

    rows.push(
        div()
            .h_flex()
            .flex_wrap()
            .items_center()
            .gap_4()
            .child(
                Switch::new(format!("dock-adv-minexp-{slot_id}"))
                    .label("Allow min-size expand")
                    .checked(slot.allow_min_size_expand)
                    .on_click(move |checked, _, cx| {
                        dispatch_slot_patch(
                            id_exp.clone(),
                            None,
                            DockSlotPatchDto {
                                allow_min_size_expand: Some(*checked),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .child(
                Switch::new(format!("dock-adv-dragundock-{slot_id}"))
                    .label("Drag to undock")
                    .checked(slot.drag_to_undock)
                    .on_click(move |checked, _, cx| {
                        dispatch_slot_patch(
                            id_drag.clone(),
                            None,
                            DockSlotPatchDto {
                                drag_to_undock: Some(*checked),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .child(
                Switch::new(format!("dock-adv-learnsize-{slot_id}"))
                    .label("Learn size on resize")
                    .checked(slot.learn_size_on_drag)
                    .on_click(move |checked, _, cx| {
                        dispatch_slot_patch(
                            id_learn.clone(),
                            None,
                            DockSlotPatchDto {
                                learn_size_on_drag: Some(*checked),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .child(
                Switch::new(format!("dock-adv-remfloat-{slot_id}"))
                    .label("Remember floating rect")
                    .checked(slot.remember_floating_rect)
                    .on_click(move |checked, _, cx| {
                        dispatch_slot_patch(
                            id_rem.clone(),
                            None,
                            DockSlotPatchDto {
                                remember_floating_rect: Some(*checked),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .child(
                Switch::new(format!("dock-adv-reattach-{slot_id}"))
                    .label("Auto-reattach")
                    .checked(slot.auto_reattach)
                    .on_click(move |checked, _, cx| {
                        dispatch_slot_patch(
                            id_reatt.clone(),
                            None,
                            DockSlotPatchDto {
                                auto_reattach: Some(*checked),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .child(
                Switch::new(format!("dock-adv-startup-{slot_id}"))
                    .label("Auto-attach on startup")
                    .checked(slot.auto_attach_on_startup)
                    .on_click(move |checked, _, cx| {
                        dispatch_slot_patch(
                            id_start.clone(),
                            None,
                            DockSlotPatchDto {
                                auto_attach_on_startup: Some(*checked),
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .into_any_element(),
    );

    // 5. Saved floating rect & hotkey summary
    let id_clr = slot_id.clone();
    let float_text = slot
        .saved_floating_rect
        .map(|r| format!("Saved floating rect: ({}, {}) {}×{}", r.x, r.y, r.w, r.h))
        .unwrap_or_else(|| "Saved floating rect: none".to_string());
    let bound_hotkey = bound_hotkey.trim();
    let hotkey_text = if rt.is_some_and(|r| !r.is_saved_slot) {
        "Hotkey: Save slot first to bind in Hotkeys tab".to_string()
    } else if bound_hotkey.is_empty() {
        "Hotkey: Not bound (configure in Hotkeys tab)".to_string()
    } else {
        format!("Hotkey: {bound_hotkey}")
    };
    rows.push(
        div()
            .h_flex()
            .flex_wrap()
            .items_center()
            .gap_3()
            .child(Label::new(float_text).text_color(cx.theme().muted_foreground))
            .child(
                Button::new(format!("dock-adv-clrfloat-{slot_id}"))
                    .label("Clear Floating Rect")
                    .small()
                    .disabled(slot.saved_floating_rect.is_none())
                    .on_click(move |_, _, cx| {
                        dispatch_slot_patch(
                            id_clr.clone(),
                            Some(draft_rev),
                            DockSlotPatchDto {
                                clear_saved_floating_rect: true,
                                ..DockSlotPatchDto::default()
                            },
                            cx,
                        );
                    }),
            )
            .child(Label::new(hotkey_text).text_color(cx.theme().muted_foreground))
            .into_any_element(),
    );

    div()
        .v_flex()
        .gap_2()
        .p_3()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().background)
        .children(rows)
        .into_any_element()
}

fn labeled_input(label: &str, input: &Entity<InputState>) -> AnyElement {
    div()
        .h_flex()
        .items_center()
        .gap_2()
        .child(div().w(px(140.0)).child(Label::new(label.to_string())))
        .child(div().flex_1().child(Input::new(input)))
        .into_any_element()
}
