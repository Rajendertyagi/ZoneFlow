use super::*;

/// Wrap a status segment in a debug-selector div (harness bounds).
fn segment(selector: &'static str, element: AnyElement) -> AnyElement {
    div()
        .debug_selector(move || selector.to_string())
        .child(element)
        .into_any_element()
}

impl RootView {
    pub(crate) fn status_bar(
        &self,
        connection: ConnectionState,
        snapshot: Option<&StateSnapshot>,
        cx: &App,
    ) -> AnyElement {
        let mut items: Vec<AnyElement> = Vec::new();
        if connection == ConnectionState::Lost {
            items.push(segment(
                "status-connection-lost",
                crate::gui::widgets::status_segment_toned("Connection lost", cx.theme().danger),
            ));
        }
        match snapshot {
            Some(snap) => {
                let applied = if snap.applied.is_empty() {
                    "—"
                } else {
                    snap.applied.as_str()
                };
                let selected = if snap.selected.is_empty() {
                    "—"
                } else {
                    snap.selected.as_str()
                };
                // Applied/Selected carry unbounded profile names: cap
                // their width (label truncates) so the message segment
                // keeps its flex space at minimum window width.
                items.push(
                    div()
                        .debug_selector(|| "status-applied".to_string())
                        .min_w_0()
                        .max_w(rems(11.25))
                        .child(crate::gui::widgets::status_segment_labeled(
                            "Applied", applied,
                        ))
                        .into_any_element(),
                );
                items.push(
                    div()
                        .debug_selector(|| "status-selected".to_string())
                        .min_w_0()
                        .max_w(rems(11.25))
                        .child(crate::gui::widgets::status_segment_labeled(
                            "Selected", selected,
                        ))
                        .into_any_element(),
                );
                items.push(segment(
                    "status-layout",
                    crate::gui::widgets::status_segment_labeled(
                        "Layout",
                        if snap.enabled { "Enabled" } else { "Disabled" },
                    ),
                ));
                items.push(segment(
                    "status-draft",
                    crate::gui::widgets::status_segment_labeled(
                        "Draft",
                        if snap.dirty {
                            "Unsaved changes"
                        } else {
                            "Saved"
                        },
                    ),
                ));
                items.push(segment(
                    "status-work-area",
                    crate::gui::widgets::status_segment_labeled(
                        "Work area",
                        &format!("{}×{}", snap.status.work_area.w, snap.status.work_area.h),
                    ),
                ));
                items.push(segment(
                    "status-zones",
                    crate::gui::widgets::status_segment_labeled(
                        "Zones",
                        &format!("{}", snap.zones.len()),
                    ),
                ));
                if !snap.hotkey_failures.is_empty() {
                    let editor_store = self.editor_store.clone();
                    items.push(
                        div()
                            .id("status-hotkey-failures")
                            .debug_selector(|| "status-hotkey-failures".to_string())
                            .cursor_pointer()
                            .on_click(move |_, _, cx| {
                                editor_store.update(cx, |e, cx| {
                                    e.view = View::Hotkeys;
                                    e.wizard_open = false;
                                    cx.notify();
                                });
                            })
                            .child(crate::gui::widgets::status_segment_toned(
                                format!("Hotkey failures: {}", snap.hotkey_failures.len()),
                                cx.theme().danger,
                            ))
                            .into_any_element(),
                    );
                }
            }
            None => {
                if connection != ConnectionState::Lost {
                    items.push(segment(
                        "status-connecting",
                        crate::gui::widgets::status_segment_toned(
                            "Connecting…",
                            cx.theme().muted_foreground,
                        ),
                    ));
                }
            }
        }
        if let Some((message, tone)) = self.app_store.read(cx).last_status_message.clone() {
            let color = match tone {
                crate::gui::state::StatusTone::Error => cx.theme().danger,
                crate::gui::state::StatusTone::Neutral => cx.theme().muted_foreground,
            };
            items.push(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .justify_end()
                    .debug_selector(|| "status-message".to_string())
                    .child(Label::new(message).truncate().text_color(color))
                    .into_any_element(),
            );
        }

        div()
            .h_flex()
            .gap_3()
            .items_center()
            .px_3()
            .py_1()
            .border_t_1()
            .border_color(cx.theme().border)
            .children(items)
            .into_any_element()
    }
}
