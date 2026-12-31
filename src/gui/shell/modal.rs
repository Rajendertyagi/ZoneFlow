use super::*;
use gpui_kit::prelude::FluentBuilder as _;

pub(crate) enum DialogView {
    Close,
    DirtyConfirm {
        profile: String,
        intent: DirtyIntent,
    },
    ReplaceApp {
        zone_label: String,
    },
    Prompt {
        title: String,
        state: Entity<InputState>,
    },
    Confirm {
        title: String,
        description: String,
        confirm_label: String,
        destructive: bool,
    },
}

impl RootView {
    /// Add-custom-app dialog (Task F9): path input + native browse +
    /// optional name; Add dispatches `CustomAppAdd` (worker validates
    /// existence/extension/dedup and persists). Errors toast via
    /// `push_error` and the dialog stays open.
    pub(crate) fn custom_app_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let store = self.editor_store.clone();
        let path_input = self.custom_path_input.clone();
        let name_input = self.custom_name_input.clone();
        let library = self.library.clone();
        let weak = cx.weak_entity();

        let browse_weak = weak.clone();

        div()
            .v_flex()
            .gap_2()
            .p_3()
            .border_1()
            .border_color(cx.theme().border)
            .max_w(px(560.0))
            .child(Label::new("Add application"))
            .child(
                Label::new(
                    "Portable executable or script — shown in the library's Installed list.",
                )
                .text_color(cx.theme().muted_foreground),
            )
            .child(
                div()
                    .h_flex()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .debug_selector(|| "custom-path-input".to_string())
                            .child(Input::new(&path_input)),
                    )
                    .child(Button::new("custom-browse").label("Browse…").on_click(
                        move |_, _, cx| {
                            let browse_weak = browse_weak.clone();
                            let rx = cx.prompt_for_paths(PathPromptOptions {
                                files: true,
                                directories: false,
                                multiple: false,
                                prompt: None,
                            });
                            cx.spawn(async move |cx| {
                                let picked = match rx.await {
                                    Ok(Ok(Some(paths))) => paths.into_iter().next(),
                                    _ => None,
                                };
                                let Some(path) = picked else {
                                    return;
                                };
                                let stem = path
                                    .file_stem()
                                    .map(|s| s.to_string_lossy().to_string())
                                    .unwrap_or_default();
                                let _ = browse_weak.update(cx, |root, _cx| {
                                    root.custom_path_pending = Some(path.display().to_string());
                                    root.custom_name_pending = Some(stem);
                                });
                            })
                            .detach();
                        },
                    ))
                    .into_any_element(),
            )
            .child(
                div()
                    .h_flex()
                    .gap_1()
                    .items_center()
                    .child(Label::new("Name"))
                    .child(
                        div()
                            .flex_1()
                            .debug_selector(|| "custom-name-input".to_string())
                            .child(Input::new(&name_input)),
                    )
                    .into_any_element(),
            )
            .child(
                div()
                    .h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("custom-cancel").label("Cancel").on_click({
                        let store = store.clone();
                        move |_, _, cx| {
                            store.update(cx, |e, cx| {
                                e.custom_app_open = false;
                                cx.notify();
                            });
                        }
                    }))
                    .child(
                        Button::new("custom-app-add")
                            .primary()
                            .label("Add")
                            .on_click({
                                let store = store.clone();
                                let library = library.clone();
                                move |_, _, cx| {
                                    let path = path_input.read(cx).value().to_string();
                                    let name = name_input.read(cx).value().to_string();
                                    // GUI pre-check for instant feedback;
                                    // the worker re-validates authoritatively.
                                    let ext_ok = std::path::Path::new(path.trim())
                                        .extension()
                                        .is_some_and(|e| {
                                            ["exe", "lnk", "bat", "cmd"]
                                                .iter()
                                                .any(|k| e.eq_ignore_ascii_case(k))
                                        });
                                    if !ext_ok {
                                        crate::gui::commands::push_error(
                                            cx,
                                            "Pick an .exe, .lnk, .bat or .cmd file",
                                        );
                                        return;
                                    }
                                    let store = store.clone();
                                    let library = library.clone();
                                    crate::gui::commands::run_command_capture(
                                        cx,
                                        CommandPayload::CustomAppAdd { name, path },
                                        move |app, result| match result {
                                            Ok(_) => {
                                                store.update(app, |e, cx| {
                                                    e.custom_app_open = false;
                                                    cx.notify();
                                                });
                                                library.update(app, |l, cx| l.load(cx));
                                            }
                                            Err(e) => crate::gui::commands::push_error(
                                                app,
                                                &e.to_string(),
                                            ),
                                        },
                                    );
                                }
                            }),
                    )
                    .into_any_element(),
            )
            .into_any_element()
    }

    pub(crate) fn wizard_card(
        &self,
        snapshot: Option<&StateSnapshot>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (template, cols, rows, replace) = {
            let e = self.editor_store.read(cx);
            (
                e.wizard_template,
                e.wizard_cols,
                e.wizard_rows,
                e.wizard_replace,
            )
        };
        let current_zones = snapshot.map(|s| s.zones.len()).unwrap_or(0);
        let rects = template_rects(template, cols, rows);
        let store = self.editor_store.clone();
        let canvas_store = self.canvas_store.clone();

        let mut template_buttons: Vec<AnyElement> = Vec::new();
        for id in TemplateId::ALL {
            let store = store.clone();
            let button = Button::new(format!("wiz-template-{}", id.label()))
                .label(id.label())
                .selected(id == template)
                .toggled(id == template);
            template_buttons.push(
                button
                    .on_click(move |_, _, cx| {
                        store.update(cx, |e, cx| {
                            e.wizard_template = id;
                            cx.notify();
                        });
                    })
                    .into_any_element(),
            );
        }

        let mut preview_cells: Vec<AnyElement> = Vec::new();
        for (i, r) in rects.iter().enumerate() {
            preview_cells.push(
                div()
                    .id(ElementId::Name(format!("wiz-cell-{i}").into()))
                    .debug_selector(move || format!("wiz-cell-{i}"))
                    .absolute()
                    .left(px(r.x / 100.0 * crate::gui::metrics::WIZARD_PREVIEW_W))
                    .top(px(r.y / 100.0 * crate::gui::metrics::WIZARD_PREVIEW_H))
                    .w(px(
                        (r.w / 100.0 * crate::gui::metrics::WIZARD_PREVIEW_W).max(1.0)
                    ))
                    .h(px(
                        (r.h / 100.0 * crate::gui::metrics::WIZARD_PREVIEW_H).max(1.0)
                    ))
                    .border_1()
                    .border_color(cx.theme().border)
                    .child(Label::new(format!("{}", i + 1)))
                    .into_any_element(),
            );
        }

        // Only the Grid template consumes cols/rows (Task F9): other
        // templates are fixed layouts, so steppers disable with a hint.
        let grid_only = template != TemplateId::Grid;
        let cols_store = store.clone();
        let cols_plus_store = store.clone();
        let rows_store = store.clone();
        let rows_plus_store = store.clone();
        let replace_store = store.clone();
        let cancel_store = store.clone();
        let draw_store = store.clone();
        let draw_canvas = canvas_store.clone();

        div()
            .v_flex()
            .gap_2()
            .p_3()
            .border_1()
            .border_color(cx.theme().border)
            .max_w(px(crate::gui::metrics::WIZARD_MAX_W))
            .child(Label::new("Layout wizard"))
            .child(Label::new(format!(
                "Target: the selected profile ({current_zones} zone{})",
                if current_zones == 1 { "" } else { "s" }
            )))
            .child(
                div()
                    .h_flex()
                    .gap_1()
                    .flex_wrap()
                    .children(template_buttons),
            )
            .child(
                div()
                    .h_flex()
                    .gap_1()
                    .items_center()
                    .child(Label::new("Columns:"))
                    .child(
                        Button::new("wiz-cols-minus")
                            .label("−")
                            .disabled(grid_only || cols <= 1)
                            .on_click(move |_, _, cx| {
                                cols_store.update(cx, |e, cx| {
                                    e.wizard_cols = e.wizard_cols.saturating_sub(1).max(1);
                                    cx.notify();
                                });
                            }),
                    )
                    .child(Label::new(format!("{cols}")))
                    .child(
                        Button::new("wiz-cols-plus")
                            .label("+")
                            .disabled(grid_only || cols >= 12)
                            .on_click(move |_, _, cx| {
                                cols_plus_store.update(cx, |e, cx| {
                                    e.wizard_cols = (e.wizard_cols + 1).min(12);
                                    cx.notify();
                                });
                            }),
                    )
                    .child(Label::new("Rows:"))
                    .child(
                        Button::new("wiz-rows-minus")
                            .label("−")
                            .disabled(grid_only || rows <= 1)
                            .on_click(move |_, _, cx| {
                                rows_store.update(cx, |e, cx| {
                                    e.wizard_rows = e.wizard_rows.saturating_sub(1).max(1);
                                    cx.notify();
                                });
                            }),
                    )
                    .child(Label::new(format!("{rows}")))
                    .child(
                        Button::new("wiz-rows-plus")
                            .label("+")
                            .disabled(grid_only || rows >= 12)
                            .on_click(move |_, _, cx| {
                                rows_plus_store.update(cx, |e, cx| {
                                    e.wizard_rows = (e.wizard_rows + 1).min(12);
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .when(grid_only, |this| {
                this.child(
                    Label::new("Columns/Rows apply to the Grid template")
                        .text_color(cx.theme().muted_foreground),
                )
            })
            .child(
                div()
                    .relative()
                    .w(px(crate::gui::metrics::WIZARD_PREVIEW_W))
                    .h(px(crate::gui::metrics::WIZARD_PREVIEW_H))
                    .border_1()
                    .border_color(cx.theme().border)
                    .children(preview_cells),
            )
            .child(
                Button::new("wiz-replace")
                    .label(if replace {
                        "Replace current zones: On"
                    } else {
                        "Replace current zones: Off"
                    })
                    .on_click(move |_, _, cx| {
                        replace_store.update(cx, |e, cx| {
                            e.wizard_replace = !e.wizard_replace;
                            cx.notify();
                        });
                    }),
            )
            .child(
                div()
                    .h_flex()
                    .gap_2()
                    .child(
                        Button::new("wiz-cancel")
                            .label("Cancel")
                            .on_click(move |_, _, cx| {
                                cancel_store.update(cx, |e, cx| {
                                    e.wizard_open = false;
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new("wiz-draw")
                            .label("Draw manually instead")
                            .on_click(move |_, _, cx| {
                                draw_store.update(cx, |e, cx| {
                                    e.wizard_open = false;
                                    cx.notify();
                                });
                                draw_canvas.update(cx, |c, cx| {
                                    c.mode = CanvasMode::Draw;
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new("wiz-apply")
                            .primary()
                            .label("Apply template")
                            .disabled(self.editor_store.read(cx).wizard_busy)
                            .on_click(|_, _, cx| crate::gui::wizard::apply_wizard(cx)),
                    ),
            )
            .into_any_element()
    }

    pub(crate) fn dialog_card(
        &self,
        kind: DialogView,
        close_remember: bool,
        cx: &App,
    ) -> AnyElement {
        let dialog_service = self.dialog_service.clone();
        let editor_store = self.editor_store.clone();

        match kind {
            DialogView::Close => {
                let remember_store = editor_store.clone();
                div()
                    .v_flex()
                    .gap_2()
                    .p_3()
                    .border_1()
                    .border_color(cx.theme().border)
                    .child(Label::new("Close ZoneFlow?"))
                    .child(
                        Button::new("close-remember")
                            .label(if close_remember {
                                "Remember my choice: On"
                            } else {
                                "Remember my choice: Off"
                            })
                            .on_click(move |_, _, cx| {
                                remember_store.update(cx, |e, cx| {
                                    e.close_remember = !e.close_remember;
                                    cx.notify();
                                });
                            }),
                    )
                    .child(
                        Button::new("close-cancel")
                            .label("Cancel")
                            .on_click(move |_, _, cx| {
                                crate::gui::window::close_dialog_cancel(cx);
                            }),
                    )
                    .child(
                        Button::new("close-minimize")
                            .label("Minimize to tray")
                            .on_click(move |_, window, cx| {
                                crate::gui::window::close_dialog_minimize(window, cx);
                            }),
                    )
                    .child(Button::new("close-exit").primary().label("Exit").on_click(
                        move |_, _, cx| {
                            crate::gui::window::close_dialog_exit(cx);
                        },
                    ))
                    .into_any_element()
            }
            DialogView::DirtyConfirm { profile, intent } => {
                let cancel_svc = dialog_service.clone();
                let save_allowed =
                    crate::gui::commands::can_save(self.app_store.read(cx).snapshot.as_ref());
                if intent == DirtyIntent::Exit {
                    // Exit offers Save first: the worker Save runs GUI-side
                    // and only its success answers `true` (proceed to exit);
                    // a failed save toasts here and answers Cancel, so the
                    // app stays alive with the error visible.
                    let discard_svc = dialog_service.clone();
                    let save_svc = dialog_service.clone();
                    let form_entity = self.settings_form.clone();
                    div()
                        .v_flex()
                        .gap_2()
                        .p_3()
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(Label::new(
                            "You have unsaved changes. Save them and exit, discard them and exit, or cancel?",
                        ))
                        .when(!save_allowed, |el| {
                            el.child(Label::new(
                                crate::gui::commands::FUTURE_SCHEMA_READONLY_SAVE_MSG,
                            ))
                        })
                        .child(
                            Button::new("exit-save")
                                .primary()
                                .label("Save & exit")
                                .disabled(!save_allowed)
                                .on_click(move |_, _, cx| {
                                    let save_svc = save_svc.clone();
                                    // Apply live form edits first (the same
                                    // pending values the window-close flow
                                    // applies), then Save, then proceed. Any
                                    // failure toasts the actual error and
                                    // answers Cancel so the app stays alive.
                                    match form_entity.read(cx).pending_close_values(cx) {
                                        Err(message) => {
                                            crate::gui::commands::push_error(
                                                cx,
                                                &format!("save failed: {message}"),
                                            );
                                            save_svc.update(cx, |d, cx| {
                                                d.resolve_exit_confirm(false, cx)
                                            });
                                        }
                                        Ok(pending) => {
                                            run_exit_save_steps(
                                                cx,
                                                exit_save_steps(pending),
                                                save_svc,
                                            );
                                        }
                                    }
                                }),
                        )
                        .child(
                            Button::new("exit-discard")
                                .label("Discard & exit")
                                .on_click(move |_, _, cx| {
                                    discard_svc.update(cx, |d, cx| d.resolve_dirty(true, cx));
                                }),
                        )
                        .child(
                            Button::new("dirty-cancel")
                                .label("Cancel")
                                .on_click(move |_, _, cx| {
                                    cancel_svc.update(cx, |d, cx| d.resolve_dirty(false, cx));
                                }),
                        )
                        .into_any_element()
                } else if intent == DirtyIntent::Apply {
                    // Toolbar/Home Apply on a dirty draft (Task 4.2): Save
                    // persists then retries clean, Discard retries with
                    // discard_dirty, Cancel aborts — the awaiting
                    // `run_apply` task owns the retry.
                    let save_svc = dialog_service.clone();
                    let discard_svc = dialog_service.clone();
                    div()
                        .v_flex()
                        .gap_2()
                        .p_3()
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(Label::new(
                            "You have unsaved changes. Save them and apply, discard them and apply, or cancel?",
                        ))
                        .when(!save_allowed, |el| {
                            el.child(Label::new(
                                crate::gui::commands::FUTURE_SCHEMA_READONLY_SAVE_MSG,
                            ))
                        })
                        .child(
                            Button::new("apply-save")
                                .primary()
                                .label("Save & apply")
                                .disabled(!save_allowed)
                                .on_click(move |_, _, cx| {
                                    save_svc.update(cx, |d, cx| {
                                        d.resolve_dirty_outcome(
                                            crate::core::contracts::ui::DirtyOutcome::Save,
                                            cx,
                                        )
                                    });
                                }),
                        )
                        .child(
                            Button::new("apply-discard")
                                .label("Discard & apply")
                                .on_click(move |_, _, cx| {
                                    discard_svc.update(cx, |d, cx| {
                                        d.resolve_dirty_outcome(
                                            crate::core::contracts::ui::DirtyOutcome::Discard,
                                            cx,
                                        )
                                    });
                                }),
                        )
                        .child(Button::new("dirty-cancel").label("Cancel").on_click(
                            move |_, _, cx| {
                                cancel_svc.update(cx, |d, cx| d.resolve_dirty(false, cx));
                            },
                        ))
                        .into_any_element()
                } else {
                    // SwitchProfile (profile load/select/apply/create and
                    // the tray switch): Save persists then retries clean,
                    // Discard retries with discard_dirty, Cancel aborts —
                    // the awaiting caller owns the retry.
                    let save_svc = dialog_service.clone();
                    let discard_svc = dialog_service.clone();
                    let message = if profile.is_empty() {
                        "You have unsaved changes. Save, discard, or cancel?".to_string()
                    } else {
                        format!("\"{profile}\" has unsaved changes. Save, discard, or cancel?")
                    };
                    div()
                        .v_flex()
                        .gap_2()
                        .p_3()
                        .border_1()
                        .border_color(cx.theme().border)
                        .child(Label::new(message))
                        .when(!save_allowed, |el| {
                            el.child(Label::new(
                                crate::gui::commands::FUTURE_SCHEMA_READONLY_SAVE_MSG,
                            ))
                        })
                        .child(
                            Button::new("switch-save")
                                .primary()
                                .label("Save & switch")
                                .disabled(!save_allowed)
                                .on_click(move |_, _, cx| {
                                    save_svc.update(cx, |d, cx| {
                                        d.resolve_dirty_outcome(
                                            crate::core::contracts::ui::DirtyOutcome::Save,
                                            cx,
                                        )
                                    });
                                }),
                        )
                        .child(
                            Button::new("switch-discard")
                                .label("Discard & switch")
                                .on_click(move |_, _, cx| {
                                    discard_svc.update(cx, |d, cx| {
                                        d.resolve_dirty_outcome(
                                            crate::core::contracts::ui::DirtyOutcome::Discard,
                                            cx,
                                        )
                                    });
                                }),
                        )
                        .child(Button::new("dirty-cancel").label("Cancel").on_click(
                            move |_, _, cx| {
                                cancel_svc.update(cx, |d, cx| d.resolve_dirty(false, cx));
                            },
                        ))
                        .into_any_element()
                }
            }
            DialogView::ReplaceApp { zone_label } => {
                let confirm_svc = dialog_service.clone();
                let cancel_svc = dialog_service.clone();
                div()
                    .v_flex()
                    .gap_2()
                    .p_3()
                    .border_1()
                    .border_color(cx.theme().border)
                    .child(Label::new(format!("Replace application on \"{zone_label}\"?")))
                    .child(Label::new(
                        "Custom rules (launch mode, URL, title, tab behavior or macro) are reset to defaults. The application stays in your library.",
                    ))
                    .child(
                        Button::new("replace-confirm")
                            .danger()
                            .label("Replace & reset rules")
                            .on_click(move |_, _, cx| {
                                confirm_svc.update(cx, |d, cx| d.resolve_reply(true, cx));
                            }),
                    )
                    .child(
                        Button::new("replace-cancel")
                            .label("Cancel")
                            .on_click(move |_, _, cx| {
                                cancel_svc.update(cx, |d, cx| d.resolve_reply(false, cx));
                            }),
                    )
                    .into_any_element()
            }
            DialogView::Prompt { title, state } => {
                let svc_ok = dialog_service.clone();
                let svc_cancel = dialog_service.clone();
                let state_ok = state.clone();
                let key_svc = dialog_service.clone();
                let key_state = state.clone();
                div()
                    .v_flex()
                    .gap_2()
                    .p_3()
                    .border_1()
                    .border_color(cx.theme().border)
                    .child(Label::new(title))
                    .on_key_down(move |event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key == "enter" {
                            let value = key_state.read(cx).value().trim().to_string();
                            if !value.is_empty() {
                                key_svc.update(cx, |d, cx| d.resolve_prompt(Some(value), cx));
                            }
                        }
                    })
                    .child(Input::new(&state))
                    .child(
                        div()
                            .h_flex()
                            .gap_2()
                            .justify_end()
                            .child(Button::new("prompt-cancel").label("Cancel").on_click(
                                move |_, _, cx| {
                                    svc_cancel.update(cx, |d, cx| d.resolve_prompt(None, cx));
                                },
                            ))
                            .child(Button::new("prompt-ok").primary().label("OK").on_click(
                                move |_, _, cx| {
                                    let value = state_ok.read(cx).value().trim().to_string();
                                    if !value.is_empty() {
                                        svc_ok
                                            .update(cx, |d, cx| d.resolve_prompt(Some(value), cx));
                                    }
                                },
                            )),
                    )
                    .into_any_element()
            }
            DialogView::Confirm {
                title,
                description,
                confirm_label,
                destructive,
            } => {
                let ok_svc = dialog_service.clone();
                let cancel_svc = dialog_service.clone();
                div()
                    .v_flex()
                    .gap_2()
                    .p_3()
                    .border_1()
                    .border_color(cx.theme().border)
                    .child(Label::new(title))
                    .child(Label::new(description))
                    .child(
                        div()
                            .h_flex()
                            .gap_2()
                            .justify_end()
                            .child(Button::new("confirm-cancel").label("Cancel").on_click(
                                move |_, _, cx| {
                                    cancel_svc.update(cx, |d, cx| d.resolve_reply(false, cx));
                                },
                            ))
                            .child(
                                Button::new("confirm-ok")
                                    .with_variant(confirm_ok_variant(destructive))
                                    .label(confirm_label)
                                    .on_click(move |_, _, cx| {
                                        ok_svc.update(cx, |d, cx| d.resolve_reply(true, cx));
                                    }),
                            ),
                    )
                    .into_any_element()
            }
        }
    }
}

/// Command sequence for the exit dialog's Save & exit (Task 1.6): apply
/// pending form values first (the same values the window-close flow
/// applies), then the worker Save. With no pending form edits this is
/// exactly the pre-existing `[Save]` behaviour.
pub(crate) fn exit_save_steps(
    pending: Option<crate::gui::settings::PendingCloseValues>,
) -> std::collections::VecDeque<CommandPayload> {
    let mut steps = std::collections::VecDeque::new();
    if let Some(pending) = pending {
        if let Some((settings, options)) = pending.settings {
            steps.push_back(CommandPayload::SettingsApply { settings, options });
        }
        if let Some(hotkeys) = pending.hotkeys {
            steps.push_back(CommandPayload::HotkeysSet { hotkeys });
        }
        for (name, binding) in pending.profile_hotkeys {
            steps.push_back(CommandPayload::SetProfileHotkey { name, binding });
        }
        for (slot_id, binding) in pending.dock_slot_hotkeys {
            steps.push_back(CommandPayload::SetDockSlotHotkey { slot_id, binding });
        }
    }
    steps.push_back(CommandPayload::Save);
    steps
}

/// Run the exit save sequence one command at a time: each step's success
/// dispatches the next; any failure toasts the actual error and answers
/// Cancel (app stays alive, dialog behaviour mirrors the close abort).
/// Completing the last step answers proceed. The answer is guarded by
/// `resolve_exit_confirm`, so a dialog replaced meanwhile is not stolen.
pub(crate) fn run_exit_save_steps(
    app: &mut App,
    mut steps: std::collections::VecDeque<CommandPayload>,
    dialog_service: Entity<DialogService>,
) {
    match steps.pop_front() {
        None => dialog_service.update(app, |d, cx| d.resolve_exit_confirm(true, cx)),
        Some(payload) => {
            let next_svc = dialog_service.clone();
            crate::gui::commands::run_command_capture(
                app,
                payload,
                move |app, result| match result {
                    Ok(_) => run_exit_save_steps(app, steps, next_svc),
                    Err(e) => {
                        crate::gui::commands::push_error(app, &format!("save failed: {e}"));
                        dialog_service.update(app, |d, cx| d.resolve_exit_confirm(false, cx));
                    }
                },
            );
        }
    }
}
