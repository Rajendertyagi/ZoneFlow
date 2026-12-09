//! Shared value-like widgets (Task 7.0e extraction): profile state pills,
//! profile thumbnails, settings section cards and field rows, the
//! inspector empty state, and status-bar segments. Rendered output is
//! identical to the original inline constructions.

use gpui_kit::base::StyledExt;
use gpui_kit::component::group_box::{GroupBox, GroupBoxVariants};
use gpui_kit::component::label::Label;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::component::Sizable as _;
use gpui_kit::*;

use crate::config::Profile;

/// Compact state pills: gpui-kit `Tag` at Small size — Applied =
/// success, Selected = secondary (theme token pairs, so contrast
/// holds in both presets). The wrapper div carries the stable id /
/// debug selector / aria label (Tag itself renders a plain div with
/// no selector hook); the Label inside keeps the explicit token
/// foreground + 0.625rem size the hand-rolled pill used, matching
/// the Tag's own Small text size. Shared by the Editor rail rows
/// and the Home profile cards so both stay consistent.
pub(crate) fn profile_state_pills(
    name: &str,
    applied: bool,
    selected: bool,
    cx: &App,
) -> Vec<AnyElement> {
    let mut pills: Vec<AnyElement> = Vec::new();
    if applied {
        pills.push(
            div()
                .id(ElementId::Name(format!("profile-applied-{name}").into()))
                .debug_selector(|| "profile-applied-badge".to_string())
                .flex_none()
                .aria_label("Applied")
                .child(
                    Tag::success().small().child(
                        Label::new("Applied")
                            .text_color(cx.theme().success_foreground)
                            .text_size(rems(0.625)),
                    ),
                )
                .into_any_element(),
        );
    }
    if selected {
        pills.push(
            div()
                .id(ElementId::Name(format!("profile-selected-{name}").into()))
                .debug_selector(|| "profile-selected-badge".to_string())
                .flex_none()
                .aria_label("Selected")
                .child(
                    Tag::secondary().small().child(
                        Label::new("Selected")
                            .text_color(cx.theme().secondary_foreground)
                            .text_size(rems(0.625)),
                    ),
                )
                .into_any_element(),
        );
    }
    pills
}

const THUMB_W: f32 = crate::gui::metrics::PROFILE_THUMB_W;
const THUMB_H: f32 = crate::gui::metrics::PROFILE_THUMB_H;

/// Miniature profile preview: zones as absolutely positioned boxes inside a
/// fixed thumbnail. The first zone is emphasized with a thicker primary
/// border. Borders need an explicit colour to paint at all, and cells get
/// a faint primary fill so zoned profiles read as mini layouts while the
/// muted outer frame still shows for 0-zone profiles.
pub fn profile_thumbnail(profile: &Profile, cx: &App) -> AnyElement {
    let border = cx.theme().border;
    let mut fill = cx.theme().primary;
    fill.a *= 0.25;
    let mut cells: Vec<AnyElement> = Vec::new();
    for (index, zone) in profile.zones.iter().enumerate() {
        let mut cell = div()
            .absolute()
            .left(px(zone.x / 100.0 * THUMB_W))
            .top(px(zone.y / 100.0 * THUMB_H))
            .w(px((zone.w / 100.0 * THUMB_W).max(1.0)))
            .h(px((zone.h / 100.0 * THUMB_H).max(1.0)))
            .bg(fill);
        cell = if index == 0 {
            cell.border_2().border_color(cx.theme().primary)
        } else {
            cell.border_1().border_color(border)
        };
        cells.push(cell.into_any_element());
    }
    div()
        .relative()
        .w(px(THUMB_W))
        .h(px(THUMB_H))
        .border_1()
        .border_color(border)
        .bg(cx.theme().muted)
        .children(cells)
        .into_any_element()
}

/// A titled card grouping related settings rows (Task 5.2): Fill
/// variant — `card` background (distinct from window `background` in
/// both presets), rounded, padded; no border. The debug selector
/// names the card for harness bounds assertions.
pub(crate) fn section(title: &'static str, rows: Vec<AnyElement>) -> AnyElement {
    div()
        .debug_selector(move || format!("section-{title}"))
        .child(
            GroupBox::new()
                .fill()
                .title(title)
                .child(div().v_flex().gap_1().children(rows)),
        )
        .into_any_element()
}

/// Flex-grid variant of [`section`] for the Home stat cards: the
/// wrapper takes an equal share of its wrapping row (`flex_1` with
/// an 8rem floor, so cards only wrap when genuinely narrow) and
/// the GroupBox surface stretches to the row height (`h_full` on
/// both the box and its content surface; callers keep row heights
/// equal with a `min_h` value row). Same `section-{title}` debug
/// selector as [`section`], now on the flex wrapper so harness
/// bounds measure the card itself.
pub(crate) fn section_flex(title: &'static str, rows: Vec<AnyElement>) -> AnyElement {
    div()
        .debug_selector(move || format!("section-{title}"))
        .flex_1()
        .min_w(rems(8.0))
        .child(
            GroupBox::new()
                .fill()
                .title(title)
                .h_full()
                .content_style(StyleRefinement::default().p_3().gap_1().h_full().flex_1())
                .child(div().v_flex().gap_1().flex_1().children(rows)),
        )
        .into_any_element()
}

/// Shared row shell (Task 5.5): label (destructive-tinted when the
/// field has an inline error) + input (disabled pre-sync), with the
/// error message on its own line under the row when present.
pub(crate) fn field_row(
    key: &'static str,
    label: &'static str,
    cx: &App,
    field_div: AnyElement,
    error: Option<&String>,
) -> Vec<AnyElement> {
    let mut label_el = Label::new(label);
    if error.is_some() {
        label_el = label_el.text_color(cx.theme().danger);
    }
    let mut col: Vec<AnyElement> = vec![div()
        .id(ElementId::Name(format!("field-{label}").into()))
        .h_flex()
        .gap_2()
        .items_center()
        .child(
            div()
                .w(px(crate::gui::metrics::FORM_LABEL_W))
                .child(label_el),
        )
        .child(field_div)
        .into_any_element()];
    if let Some(message) = error {
        col.push(
            div()
                .debug_selector(move || format!("field-error-{key}"))
                .child(Label::new(message.clone()).text_color(cx.theme().danger))
                .into_any_element(),
        );
    }
    vec![div().v_flex().gap_1().children(col).into_any_element()]
}

/// Empty-state text (value-like widget): a plain label, identical to
/// the inline constructions it replaces.
#[derive(IntoElement)]
pub struct EmptyState {
    text: SharedString,
}

impl EmptyState {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self { text: text.into() }
    }
}

impl RenderOnce for EmptyState {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        Label::new(self.text)
    }
}

/// Labelled status-bar segment ("Label: value"); truncates when the
/// caller constrains its width (long profile names in the status bar).
pub(crate) fn status_segment_labeled(label: &str, value: &str) -> AnyElement {
    // Explicit unique id: Label defaults to its call-site location,
    // which would collide across every segment rendered by this helper.
    Label::new(format!("{label}: {value}"))
        .id(ElementId::Name(format!("status-label-{label}").into()))
        .truncate()
        .into_any_element()
}

/// Zone-count text with correct pluralization ("1 zone" / "N zones").
pub(crate) fn pluralize_zones(n: usize) -> String {
    if n == 1 {
        "1 zone".to_string()
    } else {
        format!("{n} zones")
    }
}

/// Toned status-bar segment (explicit theme colour).
pub(crate) fn status_segment_toned(text: impl Into<SharedString>, color: Hsla) -> AnyElement {
    let text = text.into();
    // Same reason as `status_segment_labeled`: unique id per text.
    Label::new(text.clone())
        .id(ElementId::Name(format!("status-toned-{text}").into()))
        .text_color(color)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::pluralize_zones;

    #[test]
    fn pluralize_zones_singular_plural() {
        assert_eq!(pluralize_zones(0), "0 zones");
        assert_eq!(pluralize_zones(1), "1 zone");
        assert_eq!(pluralize_zones(2), "2 zones");
    }
}
