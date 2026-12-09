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
const CARD_PREVIEW_W: f32 = crate::gui::metrics::PROFILE_CARD_PREVIEW_W;
const CARD_PREVIEW_H: f32 = crate::gui::metrics::PROFILE_CARD_PREVIEW_H;
const CARD_PREVIEW_CELL_INSET: f32 = crate::gui::metrics::PROFILE_CARD_PREVIEW_CELL_INSET;

/// One zone cell in preview-local logical pixels (shared by the compact
/// rail thumbnail and the larger Home card preview).
#[derive(Clone, Copy, Debug, PartialEq)]
struct ZoneCellRect {
    left: f32,
    top: f32,
    width: f32,
    height: f32,
}

/// Pure cell geometry: map each zone's percent rect into a
/// `width` x `height` preview, shrinking every cell by `inset` on each
/// side (centred in its raw rect, never below 1px). `inset = 0` gives
/// the compact thumbnail's original edge-to-edge cells.
fn zone_cell_rects(profile: &Profile, width: f32, height: f32, inset: f32) -> Vec<ZoneCellRect> {
    profile
        .zones
        .iter()
        .map(|zone| {
            let raw_w = (zone.w / 100.0 * width).max(1.0);
            let raw_h = (zone.h / 100.0 * height).max(1.0);
            let cell_w = (raw_w - inset * 2.0).max(1.0);
            let cell_h = (raw_h - inset * 2.0).max(1.0);
            ZoneCellRect {
                left: zone.x / 100.0 * width + ((raw_w - cell_w) / 2.0).max(0.0),
                top: zone.y / 100.0 * height + ((raw_h - cell_h) / 2.0).max(0.0),
                width: cell_w,
                height: cell_h,
            }
        })
        .collect()
}

/// Shared zone tint: faint primary fill so zoned profiles read as mini
/// layouts in both previews.
fn zone_tint(cx: &App) -> Hsla {
    let mut fill = cx.theme().primary;
    fill.a *= 0.25;
    fill
}

/// Whether a centred zone number fits cleanly in a card-preview cell.
/// Estimates the 0.625rem (~10px) digit width at ~6px per character
/// plus padding, and requires the minimum label height; tiny cells
/// skip the number instead of clipping it.
fn zone_number_fits(cell_w: f32, cell_h: f32, index: usize) -> bool {
    let digits = (index + 1).to_string().len() as f32;
    cell_w >= digits * 6.0 + 6.0 && cell_h >= crate::gui::metrics::PROFILE_CARD_PREVIEW_LABEL_MIN_H
}

/// Miniature profile preview: zones as absolutely positioned boxes inside a
/// fixed thumbnail. The first zone is emphasized with a thicker primary
/// border. Borders need an explicit colour to paint at all, and cells get
/// a faint primary fill so zoned profiles read as mini layouts while the
/// muted outer frame still shows for 0-zone profiles.
pub fn profile_thumbnail(profile: &Profile, cx: &App) -> AnyElement {
    let border = cx.theme().border;
    let fill = zone_tint(cx);
    let mut cells: Vec<AnyElement> = Vec::new();
    for (index, rect) in zone_cell_rects(profile, THUMB_W, THUMB_H, 0.0)
        .iter()
        .enumerate()
    {
        let mut cell = div()
            .absolute()
            .left(px(rect.left))
            .top(px(rect.top))
            .w(px(rect.width))
            .h(px(rect.height))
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

/// Larger monitor-proportioned Home card preview (FancyZones-style):
/// rounded bezel frame, inset zone cells with tinted fill and crisp
/// borders, and a centred muted zone number where the cell is large
/// enough. Empty profiles get a subtle frame with a centred
/// "No zones" label instead of a blank box.
pub fn profile_card_preview(profile: &Profile, cx: &App) -> AnyElement {
    let border = cx.theme().border;
    let preview_name = profile.name.clone();
    if profile.zones.is_empty() {
        return div()
            .debug_selector(move || format!("home-profile-preview-{preview_name}"))
            .relative()
            .w(px(CARD_PREVIEW_W))
            .h(px(CARD_PREVIEW_H))
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(border)
            .bg(cx.theme().muted)
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .child(
                Label::new("No zones")
                    .text_size(rems(0.625))
                    .text_color(cx.theme().muted_foreground),
            )
            .into_any_element();
    }
    let fill = zone_tint(cx);
    let mut cells: Vec<AnyElement> = Vec::new();
    for (index, rect) in zone_cell_rects(
        profile,
        CARD_PREVIEW_W,
        CARD_PREVIEW_H,
        CARD_PREVIEW_CELL_INSET,
    )
    .iter()
    .enumerate()
    {
        let mut cell = div()
            .absolute()
            .left(px(rect.left))
            .top(px(rect.top))
            .w(px(rect.width))
            .h(px(rect.height))
            .rounded_sm()
            .bg(fill);
        cell = if index == 0 {
            cell.border_2().border_color(cx.theme().primary)
        } else {
            cell.border_1().border_color(border)
        };
        if zone_number_fits(rect.width, rect.height, index) {
            cell = cell.flex().items_center().justify_center().child(
                Label::new((index + 1).to_string())
                    .text_size(rems(0.625))
                    .text_color(cx.theme().muted_foreground),
            );
        }
        cells.push(cell.into_any_element());
    }
    div()
        .debug_selector(move || format!("home-profile-preview-{preview_name}"))
        .relative()
        .w(px(CARD_PREVIEW_W))
        .h(px(CARD_PREVIEW_H))
        .rounded(cx.theme().radius)
        .border_1()
        .border_color(border)
        .bg(cx.theme().muted)
        .overflow_hidden()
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
    use super::{pluralize_zones, zone_cell_rects, zone_number_fits};
    use crate::config::{Profile, Zone};

    #[test]
    fn pluralize_zones_singular_plural() {
        assert_eq!(pluralize_zones(0), "0 zones");
        assert_eq!(pluralize_zones(1), "1 zone");
        assert_eq!(pluralize_zones(2), "2 zones");
    }

    #[test]
    fn zone_cell_rects_thumbnail_is_edge_to_edge() {
        let profile = Profile {
            name: "P".into(),
            hotkey: String::new(),
            zones: vec![Zone::new(1, "A", "", 0.0, 0.0, 50.0, 100.0)],
        };
        let rects = zone_cell_rects(&profile, 40.0, 26.0, 0.0);
        assert_eq!(rects.len(), 1);
        assert_eq!(rects[0].left, 0.0);
        assert_eq!(rects[0].width, 20.0);
        assert_eq!(rects[0].height, 26.0);
    }

    #[test]
    fn zone_cell_rects_card_preview_insets_and_clamps() {
        let profile = Profile {
            name: "P".into(),
            hotkey: String::new(),
            zones: vec![
                Zone::new(1, "A", "", 0.0, 0.0, 50.0, 100.0),
                Zone::new(2, "B", "", 50.0, 0.0, 50.0, 100.0),
                Zone::new(3, "C", "", 0.0, 0.0, 1.0, 1.0),
            ],
        };
        let rects = zone_cell_rects(&profile, 128.0, 74.0, 1.5);
        assert_eq!(rects[0].left, 1.5);
        assert_eq!(rects[0].width, 61.0);
        assert_eq!(rects[1].left, 65.5);
        // Tiny cells clamp to 1px instead of going negative.
        assert_eq!(rects[2].width, 1.0);
        assert_eq!(rects[2].height, 1.0);
    }

    #[test]
    fn zone_number_fits_only_roomy_cells() {
        assert!(zone_number_fits(64.0, 74.0, 0));
        assert!(zone_number_fits(20.0, 20.0, 9));
        assert!(!zone_number_fits(10.0, 74.0, 0));
        assert!(!zone_number_fits(64.0, 10.0, 0));
        // Two-digit numbers need more width than one-digit ones.
        assert!(!zone_number_fits(14.0, 20.0, 10));
        assert!(zone_number_fits(20.0, 20.0, 10));
    }
}
