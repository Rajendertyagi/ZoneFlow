use super::*;

/// One caption-bar window button (Task 7.4 #52): ghost icon button with
/// hover background; clicks run the pinned Window APIs (minimize /
/// zoom toggle / the shared should-close veto path for Close).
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
const NAV_VIEWS: [View; 4] = [View::Home, View::Editor, View::Hotkeys, View::Settings];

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
        let tabs = gpui_kit::component::tab::TabBar::new("caption-tabs")
            .pill()
            .selected_index(view_index(view))
            .on_click(move |ix, _window, cx| {
                let target = NAV_VIEWS[*ix];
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
                    .label("Hotkeys")
                    .debug_selector(|| "nav-tab-hotkeys".to_string()),
                gpui_kit::component::tab::Tab::new()
                    .label("Settings")
                    .debug_selector(|| "nav-tab-settings".to_string()),
            ]);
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
            .child({
                // Inspector toggle (Task F8): always visible so the
                // inspector can be hidden at wide widths and force-opened
                // below the auto-collapse breakpoint. aria-pressed
                // (selected/toggled) reflects effective visibility.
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
                            let effective = inspector_effective_visible(
                                e.inspector_open,
                                e.inspector_override,
                                vw,
                            );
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
            })
            .child(caption_button(
                "caption-minimize",
                "Minimize",
                gpui_kit::component::Icon::new(gpui_kit::assets::IconName::Minus)
                    .text_color(fg)
                    .into_any_element(),
                cx.theme().muted,
                |_, window, _cx| window.minimize_window(),
            ))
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
                |_, window, _cx| window.zoom_window(),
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
