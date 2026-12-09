use super::*;
use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::Sizable;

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
        // Task F13c: gpui-kit `StatusBar` replaces the hand-rolled
        // container. The segments keep their original order and
        // styling: connection/snapshot segments pin to `left`, and
        // the trailing message segment (formerly the `flex_1`
        // `justify_end` tail) pins to `right`. The center region
        // stays empty. Read-only segments stay plain labels; the
        // one clickable segment (hotkey failures) is a ghost
        // xsmall `Button` keeping its danger tone at rest.
        let mut left: Vec<AnyElement> = Vec::new();
        if connection == ConnectionState::Lost {
            left.push(segment(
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
                left.push(
                    div()
                        .debug_selector(|| "status-applied".to_string())
                        .min_w_0()
                        .max_w(rems(11.25))
                        .child(crate::gui::widgets::status_segment_labeled(
                            "Applied", applied,
                        ))
                        .into_any_element(),
                );
                left.push(
                    div()
                        .debug_selector(|| "status-selected".to_string())
                        .min_w_0()
                        .max_w(rems(11.25))
                        .child(crate::gui::widgets::status_segment_labeled(
                            "Selected", selected,
                        ))
                        .into_any_element(),
                );
                left.push(segment(
                    "status-layout",
                    crate::gui::widgets::status_segment_labeled(
                        "Layout",
                        if snap.enabled { "Enabled" } else { "Disabled" },
                    ),
                ));
                left.push(segment(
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
                left.push(segment(
                    "status-work-area",
                    crate::gui::widgets::status_segment_labeled(
                        "Work area",
                        &format!("{}×{}", snap.status.work_area.w, snap.status.work_area.h),
                    ),
                ));
                // Zones counts the APPLIED profile, matching the
                // Applied/Selected segments above: `snap.zones` is the
                // draft's active profile, which ProfileApply does not
                // change, so it can belong to a different profile.
                // Fall back to the draft count only when the applied
                // profile is empty/missing from the summaries.
                let applied_name = if snap.applied.is_empty() {
                    snap.status.applied.as_str()
                } else {
                    snap.applied.as_str()
                };
                let zone_count = if applied_name.is_empty() {
                    snap.zones.len()
                } else {
                    snap.profiles
                        .iter()
                        .find(|p| p.name == applied_name)
                        .map(|p| p.zone_count)
                        .unwrap_or_else(|| snap.zones.len())
                };
                left.push(segment(
                    "status-zones",
                    crate::gui::widgets::status_segment_labeled("Zones", &format!("{zone_count}")),
                ));
                if !snap.hotkey_failures.is_empty() {
                    let editor_store = self.editor_store.clone();
                    left.push(
                        Button::new("status-hotkey-failures")
                            .label(format!("Hotkey failures: {}", snap.hotkey_failures.len()))
                            .ghost()
                            .xsmall()
                            .text_color(cx.theme().danger)
                            .debug_selector(|| "status-hotkey-failures".to_string())
                            .on_click(move |_, _, cx| {
                                editor_store.update(cx, |e, cx| {
                                    e.view = View::Hotkeys;
                                    e.wizard_open = false;
                                    cx.notify();
                                });
                            })
                            .into_any_element(),
                    );
                }
            }
            None => {
                if connection != ConnectionState::Lost {
                    left.push(segment(
                        "status-connecting",
                        crate::gui::widgets::status_segment_toned(
                            "Connecting…",
                            cx.theme().muted_foreground,
                        ),
                    ));
                }
            }
        }

        let mut bar = StatusBar::new();
        for item in left {
            bar = bar.left(item);
        }
        if let Some((message, tone)) = self.app_store.read(cx).last_status_message.clone() {
            let color = match tone {
                crate::gui::state::StatusTone::Error => cx.theme().danger,
                crate::gui::state::StatusTone::Neutral => cx.theme().muted_foreground,
            };
            bar = bar.right(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .justify_end()
                    .debug_selector(|| "status-message".to_string())
                    .child(Label::new(message).truncate().text_color(color)),
            );
        }

        bar.into_any_element()
    }
}
