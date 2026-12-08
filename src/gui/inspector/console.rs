use super::*;

pub(crate) fn console_tab(
    scroll_handle: &ScrollHandle,
    logs: &[crate::api::dto::LogLineDto],
) -> AnyElement {
    let mut rows: Vec<AnyElement> = Vec::new();
    for line in logs {
        rows.push(
            Label::new(format!("{} [{}] {}", line.seq, line.level, line.message))
                .into_any_element(),
        );
    }
    if rows.is_empty() {
        rows.push(Label::new("No log lines yet.").into_any_element());
    }
    // Bounded scroll region (Task 4.7): the log list flexes within the
    // inspector pane instead of overflowing it; the retained handle is
    // where Task 5.8 attaches the visible scrollbar.
    div()
        .v_flex()
        .gap_1()
        .flex_1()
        .min_h_0()
        .child(
            div()
                .h_flex()
                .justify_between()
                .child(Label::new(format!("{} recent lines", logs.len())))
                .child(
                    Button::new("insp-refresh-logs")
                        .label("Refresh")
                        .on_click(|_, _, cx| {
                            crate::gui::commands::refresh_state(cx);
                        }),
                ),
        )
        .child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    div()
                        .id("insp-console-scroll")
                        .debug_selector(|| "insp-console-scroll".to_string())
                        .h_full()
                        .overflow_y_scroll()
                        .pr_4()
                        .track_scroll(scroll_handle)
                        .child(div().v_flex().gap_1().children(rows)),
                )
                .child(
                    gpui_kit::component::scroll::Scrollbar::vertical(scroll_handle)
                        .mode(gpui_kit::component::scroll::ScrollbarMode::Scrolling),
                ),
        )
        .into_any_element()
}
