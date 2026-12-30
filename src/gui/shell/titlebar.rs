use super::*;

fn restore_from_maximized(cx: &App) {
    if let Some(ops) = cx.try_global::<crate::gui::HostWindowOpsGlobal>() {
        ops.0.restore_own_maximized_window();
    }
}

pub(crate) fn restore_own_minimized_window(cx: &App) {
    if let Some(ops) = cx.try_global::<crate::gui::HostWindowOpsGlobal>() {
        ops.0.restore_own_minimized_window();
    }
}

/// One caption-bar window button (Task 7.4 #52): ghost icon button with
/// hover background; clicks run the pinned Window APIs (minimize /
/// zoom-or-restore / the shared should-close veto path for Close).
fn caption_button(
    id: &'static str,
    aria: &'static str,
    content: AnyElement,
    hover_bg: Hsla,
    on_click: impl Fn(&gpui_kit::ClickEvent, &mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .debug_selector(move || id.to_string())
        // Explicit Button role (Task F11/M2): a plain div defaults to
        // GenericContainer, which GPUI filters out of the a11y tree —
        // without a role the caption buttons are invisible to UIA /
        // screen readers despite the aria_label.
        .role(Role::Button)
        .aria_label(aria)
        .w(px(46.0))
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |this| this.bg(hover_bg))
        .on_click(on_click)
        .child(content)
        .into_any_element()
}

/// Nav tab order in the caption bar (Task 7.5 #55).
const NAV_VIEWS: [View; 5] = [
    View::Home,
    View::Editor,
    View::Dock,
    View::Hotkeys,
    View::Settings,
];

fn view_index(view: View) -> usize {
    NAV_VIEWS.iter().position(|v| *v == view).unwrap_or(0)
}

impl RootView {
    /// Custom caption bar (Task 7.4 #52 + Task 7.5 #55): app mark +
    /// name and the Pill TabBar on the left, OS drag region in the
    /// middle (`WindowControlArea::Drag` → HTCAPTION: native move
    /// loop + double-click zoom), and Minimize / Maximize-Restore /
    /// Close on the right. Close routes through the same
    /// `handle_should_close` veto path as the OS close button —
    /// never a direct destroy. Tab clicks mirror the former
    /// nav_button semantics exactly (view + wizard_open=false).
    pub(crate) fn caption_bar(&self, view: View, window: &Window, cx: &App) -> AnyElement {
        let fg = cx.theme().foreground;
        let maximized = window.is_maximized();
        let editor_store = self.editor_store.clone();
        let settings_form = self.settings_form.clone();
        let tabs = gpui_kit::component::tab::TabBar::new("caption-tabs")
            .pill()
            .selected_index(view_index(view))
            .on_click(move |ix, window, cx| {
                let target = NAV_VIEWS[*ix];
                // Task P2: leaving the Hotkeys view ends any active
                // capture (restoring the row text) and resumes global
                // hotkeys — the capture UI is gone on other views, so
                // nothing else would ever resume them.
                if target != View::Hotkeys {
                    settings_form.update(cx, |f, cx| f.cancel_capture_if_capturing(window, cx));
                }
                editor_store.update(cx, |e, cx| {
                    // Leaving the view dismisses editor-scoped overlays.
                    e.view = target;
                    e.wizard_open = false;
                    cx.notify();
                });
            })
            .children([
                gpui_kit::component::tab::Tab::new()
                    .label("Home")
                    .debug_selector(|| "nav-tab-home".to_string()),
                gpui_kit::component::tab::Tab::new()
                    .label("Editor")
                    .debug_selector(|| "nav-tab-editor".to_string()),
                gpui_kit::component::tab::Tab::new()
                    .label("Docks")
                    .debug_selector(|| "nav-tab-dock".to_string()),
                gpui_kit::component::tab::Tab::new()
                    .label("Hotkeys")
                    .debug_selector(|| "nav-tab-hotkeys".to_string()),
                gpui_kit::component::tab::Tab::new()
                    .label("Settings")
                    .debug_selector(|| "nav-tab-settings".to_string()),
            ]);
        // Inspector toggle (Task F8/F9): Editor view only — the
        // inspector lives there; other views render nothing (the
        // flex_1 drag spacer absorbs the space). aria-pressed
        // (selected/toggled) reflects effective visibility.
        let inspector_toggle: AnyElement = if view == View::Editor {
            let (open, override_) = {
                let e = self.editor_store.read(cx);
                (e.inspector_open, e.inspector_override)
            };
            let vw = f32::from(window.viewport_size().width);
            let effective = inspector_effective_visible(open, override_, vw);
            let store = self.editor_store.clone();
            Button::new("caption-inspector")
                .label("Inspector")
                .ghost()
                .selected(effective)
                .toggled(effective)
                .on_click(move |_, window, cx| {
                    let vw = f32::from(window.viewport_size().width);
                    store.update(cx, |e, cx| {
                        let effective =
                            inspector_effective_visible(e.inspector_open, e.inspector_override, vw);
                        if effective {
                            e.inspector_open = false;
                            e.inspector_override = false;
                        } else {
                            e.inspector_open = true;
                            if vw < crate::gui::metrics::INSPECTOR_BREAKPOINT_W {
                                e.inspector_override = true;
                            }
                        }
                        cx.notify();
                    });
                })
                .into_any_element()
        } else {
            div().into_any_element()
        };
        div()
            .h_9()
            .w_full()
            .flex()
            .items_center()
            .child(
                div()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .window_control_area(WindowControlArea::Drag)
                    .child(
                        div()
                            .w(rems(1.125))
                            .h(rems(1.125))
                            .rounded_sm()
                            .bg(cx.theme().primary)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Label::new("Z")
                                    .font_semibold()
                                    .text_color(cx.theme().primary_foreground),
                            ),
                    )
                    .child(Label::new("ZoneFlow Studio").font_semibold()),
            )
            .child(tabs)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .debug_selector(|| "caption-drag".to_string())
                    .window_control_area(WindowControlArea::Drag),
            )
            .child(inspector_toggle)
            .child({
                let minimize_form = self.settings_form.clone();
                caption_button(
                    "caption-minimize",
                    "Minimize",
                    gpui_kit::component::Icon::new(gpui_kit::assets::IconName::Minus)
                        .text_color(fg)
                        .into_any_element(),
                    cx.theme().muted,
                    move |_, window, cx| {
                        // Task P2: OS-minimize keeps the window (and
                        // form) alive; cancel any active capture first
                        // so global hotkeys are not left suspended
                        // while minimized.
                        minimize_form.update(cx, |f, cx| f.cancel_capture_if_capturing(window, cx));
                        window.minimize_window();
                    },
                )
            })
            .child(caption_button(
                "caption-maximize",
                if maximized { "Restore" } else { "Maximize" },
                gpui_kit::component::Icon::new(if maximized {
                    gpui_kit::assets::IconName::Copy
                } else {
                    gpui_kit::assets::IconName::Square
                })
                .text_color(fg)
                .into_any_element(),
                cx.theme().muted,
                |_, window, cx| {
                    if window.is_maximized() {
                        restore_from_maximized(cx);
                    } else {
                        window.zoom_window();
                    }
                },
            ))
            .child(caption_button(
                "caption-close",
                "Close",
                // Task F8: IconName::Close (icons/close.svg, in the
                // default bundle) replaces the F7 text-glyph fallback;
                // pixel-verified in smoke (revert to "×" if blank).
                gpui_kit::component::Icon::new(gpui_kit::assets::IconName::Close)
                    .text_color(fg)
                    .into_any_element(),
                cx.theme().danger,
                |_, window, cx| {
                    crate::gui::window::handle_should_close(window, cx);
                },
            ))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use crate::platform::host::{is_minimized_restore_target, is_restore_target};

    const OUR_PID: u32 = 42;
    const OTHER_PID: u32 = 999;

    #[test]
    fn foreign_process_is_not_picked_even_if_visible_and_zoomed() {
        // A foreign process's window (e.g. one sharing the old
        // "ZoneFlow Studio" title) is rejected on pid alone; the
        // helper does not look at titles at all.
        assert!(!is_restore_target(OTHER_PID, OUR_PID, true, true));
    }

    #[test]
    fn own_window_that_is_not_zoomed_is_not_picked() {
        // Our overlay/tray helpers share our pid but are never zoomed.
        assert!(!is_restore_target(OUR_PID, OUR_PID, true, false));
    }

    #[test]
    fn own_visible_zoomed_window_is_picked() {
        assert!(is_restore_target(OUR_PID, OUR_PID, true, true));
    }

    #[test]
    fn own_invisible_window_is_not_picked() {
        assert!(!is_restore_target(OUR_PID, OUR_PID, false, true));
        assert!(!is_restore_target(OUR_PID, OUR_PID, false, false));
    }

    #[test]
    fn first_match_wins_when_scanning_candidates() {
        // Mirrors the EnumWindows callback, which stops at the first
        // match (BOOL(0)): scanning in enumeration (topmost-first)
        // order, the first candidate satisfying the predicate wins.
        let candidates = [
            (OTHER_PID, true, true), // foreign maximized window
            (OUR_PID, true, false),  // our overlay/helper: never zoomed
            (OUR_PID, false, true),  // our invisible zoomed window
            (OUR_PID, true, true),   // our main window, maximized: first match
            (OUR_PID, true, true),   // a second match must not win
        ];
        let picked = candidates
            .iter()
            .position(|&(pid, visible, zoomed)| is_restore_target(pid, OUR_PID, visible, zoomed));
        assert_eq!(picked, Some(3));
    }

    #[test]
    fn own_visible_iconic_window_is_picked_for_minimized_restore() {
        assert!(is_minimized_restore_target(OUR_PID, OUR_PID, true, true));
    }

    #[test]
    fn own_visible_non_iconic_window_is_not_picked_for_minimized_restore() {
        // A visible maximized (zoomed) window is not iconic: tray focus
        // must not SW_RESTORE it, which would un-maximize it.
        assert!(!is_minimized_restore_target(OUR_PID, OUR_PID, true, false));
    }

    #[test]
    fn foreign_iconic_window_is_not_picked_for_minimized_restore() {
        assert!(!is_minimized_restore_target(OTHER_PID, OUR_PID, true, true));
    }

    #[test]
    fn own_hidden_iconic_window_is_not_picked_for_minimized_restore() {
        assert!(!is_minimized_restore_target(OUR_PID, OUR_PID, false, true));
        assert!(!is_minimized_restore_target(OUR_PID, OUR_PID, false, false));
    }

    #[test]
    fn no_matching_candidate_picks_nothing() {
        let candidates = [(OTHER_PID, true, true), (OUR_PID, true, false)];
        let picked = candidates
            .iter()
            .position(|&(pid, visible, zoomed)| is_restore_target(pid, OUR_PID, visible, zoomed));
        assert_eq!(picked, None);

        let empty: [(u32, bool, bool); 0] = [];
        let picked = empty
            .iter()
            .position(|&(pid, visible, zoomed)| is_restore_target(pid, OUR_PID, visible, zoomed));
        assert_eq!(picked, None);
    }
}
