use super::form::BrowseTarget;
use super::*;

impl PickerState {
    /// Filtered apps for the current query, cached by `(query, apps_rev)`:
    /// recomputed only when either changes; renders clone the `Arc`, never
    /// the whole list.
    fn filtered(&self, cx: &App) -> std::sync::Arc<Vec<AppEntryDto>> {
        let q = self.query.read(cx).value().trim().to_lowercase();
        let mut cache = self.filtered_cache.borrow_mut();
        if let Some((cached_q, cached_rev, cached)) = cache.as_ref() {
            if *cached_q == q && *cached_rev == self.apps_rev {
                return cached.clone();
            }
        }
        let filtered: Vec<AppEntryDto> = self
            .apps
            .iter()
            .filter(|app| {
                q.is_empty()
                    || app.label.to_lowercase().contains(&q)
                    || app.exe.to_lowercase().contains(&q)
                    || app.path.to_lowercase().contains(&q)
            })
            .cloned()
            .collect();
        let arc = std::sync::Arc::new(filtered);
        *cache = Some((q, self.apps_rev, arc.clone()));
        arc
    }

    fn app_row(&self, app: &AppEntryDto, this: &Entity<PickerState>, cx: &App) -> AnyElement {
        let this = this.clone();
        let is_selected = self.selected.as_ref().is_some_and(|s| s.id == app.id);
        let row_id = app.id.clone();
        let entry = app.clone();
        let mut row = div()
            .h(px(PICKER_ROW_H))
            .h_flex()
            .items_center()
            .gap_2()
            .px_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Label::new(app.label.clone()).truncate()),
            )
            .child(
                div()
                    .min_w_0()
                    .child(Label::new(app.exe.clone()).truncate()),
            );
        if is_selected {
            row = row.border_2().border_color(cx.theme().primary);
        }
        row.id(ElementId::Name(format!("picker-app-{row_id}").into()))
            .on_click(move |_, _, cx| {
                this.update(cx, |p, cx| {
                    p.selected = Some(entry.clone());
                    p.pending_override = Some((entry.exe.clone(), entry.path.clone()));
                    if p.label.read(cx).value().trim().is_empty() {
                        p.pending_label = Some(entry.label.clone());
                    }
                    cx.notify();
                });
            })
            .into_any_element()
    }

    fn window_row(
        &self,
        win: &DockWindowCandidateDto,
        this: &Entity<PickerState>,
        cx: &App,
    ) -> AnyElement {
        let this = this.clone();
        let is_selected = self
            .selected_window
            .as_ref()
            .is_some_and(|w| w.identity == win.identity);
        let hwnd = win.identity.hwnd;
        let entry = win.clone();
        let exe_base = win
            .exe_path
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(&win.exe_path);
        let mut meta_parts = vec![format!("{exe_base} (PID {})", win.identity.pid)];
        if !win.identity.class_name.is_empty() {
            meta_parts.push(win.identity.class_name.clone());
        }
        if win.is_elevated {
            meta_parts.push("Elevated".to_string());
        }
        if win.is_minimized {
            if matches!(self.target, Some(PickerTarget::DockCaptureWindow(_))) {
                meta_parts.push("Minimized (restore to capture)".to_string());
            } else {
                meta_parts.push("Minimized".to_string());
            }
        }
        if let Some(slot_id) = &win.already_docked_slot_id {
            meta_parts.push(format!("Docked: {slot_id}"));
        } else if win.matches_slot_target {
            meta_parts.push("Matches target".to_string());
        }
        if win.matches_anchor_target {
            meta_parts.push("Matches anchor".to_string());
        }
        let title = if win.title.trim().is_empty() {
            format!("(Untitled · {exe_base})")
        } else {
            win.title.clone()
        };
        let mut row = div()
            .h(px(PICKER_ROW_H))
            .h_flex()
            .items_center()
            .gap_2()
            .px_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(div().flex_1().min_w_0().child(Label::new(title).truncate()))
            .child(
                div()
                    .min_w_0()
                    .child(Label::new(meta_parts.join(" · ")).truncate()),
            );
        if is_selected {
            row = row.border_2().border_color(cx.theme().primary);
        }
        row.id(ElementId::Name(format!("picker-win-{hwnd}").into()))
            .on_click(move |_, _, cx| {
                this.update(cx, |p, cx| {
                    p.selected_window = Some(entry.clone());
                    let base = entry
                        .exe_path
                        .rsplit(['\\', '/'])
                        .next()
                        .unwrap_or("")
                        .to_string();
                    p.pending_override = Some((base, entry.exe_path.clone()));
                    cx.notify();
                });
            })
            .into_any_element()
    }

    pub(crate) fn render_list_rows(&self, this: Entity<PickerState>, cx: &App) -> Vec<AnyElement> {
        let mut rows: Vec<AnyElement> = Vec::new();
        if self.source == PickerSource::Browse {
            let this = this.clone();
            rows.push(
                Button::new("picker-browse-app")
                    .label("Open file picker")
                    .on_click(move |_, _, cx| {
                        Self::browse(cx, BrowseTarget::App, this.clone());
                    })
                    .into_any_element(),
            );
        } else if self.loading {
            rows.push(Label::new("Loading…").into_any_element());
        } else if self.source == PickerSource::Windows {
            if let Some(error) = &self.load_error {
                let this_retry = this.clone();
                rows.push(
                    div()
                        .h_flex()
                        .gap_2()
                        .items_center()
                        .child(Label::new(format!("Couldn't load windows: {error}")))
                        .child(Button::new("picker-retry").label("Retry").on_click(
                            move |_, _, cx| {
                                this_retry.update(cx, |p, cx| p.load(cx));
                            },
                        ))
                        .into_any_element(),
                );
            }
            let q = self.query.read(cx).value().trim().to_lowercase();
            let filtered: Vec<DockWindowCandidateDto> = self
                .windows
                .iter()
                .filter(|w| {
                    q.is_empty()
                        || w.title.to_lowercase().contains(&q)
                        || w.exe_path.to_lowercase().contains(&q)
                        || w.identity.class_name.to_lowercase().contains(&q)
                })
                .cloned()
                .collect();
            if filtered.is_empty() {
                if self.load_error.is_none() {
                    rows.push(Label::new("No matching windows found.").into_any_element());
                }
            } else {
                let list_this = this.clone();
                let scroll_handle = self.scroll_handle.clone();
                let filtered = std::sync::Arc::new(filtered);
                rows.push(
                    div()
                        .debug_selector(|| "picker-list".to_string())
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .max_h(px(PICKER_LIST_MAX_H))
                        .overflow_y_hidden()
                        .pr_4()
                        .child(
                            uniform_list(
                                "picker-windows",
                                filtered.len(),
                                move |range, _window, cx| {
                                    let state = list_this.read(cx);
                                    filtered
                                        .get(range)
                                        .unwrap_or(&[])
                                        .iter()
                                        .map(|w| state.window_row(w, &list_this, cx))
                                        .collect()
                                },
                            )
                            .track_scroll(&scroll_handle)
                            .h_full(),
                        )
                        .child(
                            gpui_kit::component::scroll::Scrollbar::vertical(&scroll_handle)
                                .mode(gpui_kit::component::scroll::ScrollbarMode::Scrolling),
                        )
                        .into_any_element(),
                );
            }
        } else {
            if let Some(error) = &self.load_error {
                let this_retry = this.clone();
                rows.push(
                    div()
                        .h_flex()
                        .gap_2()
                        .items_center()
                        .child(Label::new(format!("Couldn't load applications: {error}")))
                        .child(Button::new("picker-retry").label("Retry").on_click(
                            move |_, _, cx| {
                                this_retry.update(cx, |p, cx| p.load(cx));
                            },
                        ))
                        .into_any_element(),
                );
            }
            let filtered = self.filtered(cx);
            if filtered.is_empty() {
                if self.load_error.is_none() {
                    rows.push(Label::new("No applications found.").into_any_element());
                }
            } else {
                // Native uniform_list in a bounded-height container:
                // flexes to available space up to the cap and shrinks
                // (min_h_0) so the picker footer stays pinned (Task F9).
                let list_this = this.clone();
                let scroll_handle = self.scroll_handle.clone();
                rows.push(
                    div()
                        .debug_selector(|| "picker-list".to_string())
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .max_h(px(PICKER_LIST_MAX_H))
                        .overflow_y_hidden()
                        .pr_4()
                        .child(
                            uniform_list(
                                "picker-apps",
                                filtered.len(),
                                move |range, _window, cx| {
                                    let state = list_this.read(cx);
                                    filtered
                                        .get(range)
                                        .unwrap_or(&[])
                                        .iter()
                                        .map(|app| state.app_row(app, &list_this, cx))
                                        .collect()
                                },
                            )
                            .track_scroll(&scroll_handle)
                            .h_full(),
                        )
                        .child(
                            gpui_kit::component::scroll::Scrollbar::vertical(&scroll_handle)
                                .mode(gpui_kit::component::scroll::ScrollbarMode::Scrolling),
                        )
                        .into_any_element(),
                );
            }
        }
        rows
    }
}

#[cfg(all(test, feature = "gui-test"))]
mod tests {
    use super::super::tests::entry;
    use super::super::PickerState;
    use crate::gui::state::{AppStore, EditorStore};
    use gpui_kit::AppContext;

    /// Task 2.3-C: picker filtering is cached by (query, apps_rev) —
    /// unchanged inputs reuse the same Arc; a query change recomputes.
    #[gpui_kit::test]
    fn picker_filter_cache_reuses_until_query_changes(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        window.update(|window, app| {
            gpui_kit::init(app);
            let app_store = app.new(|_| AppStore::new());
            let editor_store = app.new(|_| EditorStore::new());
            let picker = app.new(|cx| {
                PickerState::new(
                    window,
                    cx,
                    super::super::PickerStores {
                        app_store,
                        editor_store,
                    },
                )
            });
            picker.update(app, |p, cx| {
                p.apps = vec![entry("1", "Chrome"), entry("2", "Code")];
                p.apps_rev = 1;
                let first = p.filtered(cx);
                let second = p.filtered(cx);
                assert!(
                    std::sync::Arc::ptr_eq(&first, &second),
                    "unchanged query+apps must reuse the cached Arc"
                );
                p.query.update(cx, |i, cx| i.set_value("chr", window, cx));
                let third = p.filtered(cx);
                assert!(
                    !std::sync::Arc::ptr_eq(&first, &third),
                    "a query change must recompute"
                );
                assert_eq!(third.len(), 1);
                assert_eq!(third[0].label, "Chrome");
            });
        });
    }
}
