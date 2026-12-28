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

use crate::core::config::{Profile, Zone};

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
const ACTIVE_PREVIEW_CELL_INSET: f32 = crate::gui::metrics::PROFILE_ACTIVE_PREVIEW_CELL_INSET;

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

/// Whether preview zone numbers are shown at all: dense profiles
/// (more than 8 zones) hide numbers so digits never overlap cells.
pub(crate) fn preview_numbers_visible(zone_count: usize) -> bool {
    zone_count <= crate::gui::metrics::PROFILE_PREVIEW_MAX_NUMBERED_ZONES
}

/// Minimum cell size for number + label text in the large Active
/// Workspace preview; smaller cells skip inner text entirely.
const ACTIVE_LABEL_MIN_W: f32 = 72.0;
const ACTIVE_LABEL_MIN_H: f32 = 40.0;

pub(crate) fn zone_label_fits(cell_w: f32, cell_h: f32) -> bool {
    cell_w >= ACTIVE_LABEL_MIN_W && cell_h >= ACTIVE_LABEL_MIN_H
}

/// Parameterized preview policy: one shared renderer serves the
/// compact Editor-rail thumbnail, the Home card preview, and the
/// large Active Workspace preview.
#[derive(Clone, Copy)]
struct PreviewSpec {
    width: f32,
    height: f32,
    cell_inset: f32,
    rounded: bool,
    show_numbers: bool,
    show_labels: bool,
    empty_label: Option<&'static str>,
}

fn profile_preview(
    profile: &Profile,
    cx: &App,
    spec: PreviewSpec,
    debug_name: Option<String>,
) -> AnyElement {
    let border = cx.theme().border;
    let mut frame = div()
        .relative()
        .w(px(spec.width))
        .h(px(spec.height))
        .border_1()
        .border_color(border)
        .bg(cx.theme().muted);
    if spec.rounded {
        frame = frame.rounded(cx.theme().radius).overflow_hidden();
    }
    if let Some(name) = debug_name {
        frame = frame.debug_selector(move || name.clone());
    }
    if profile.zones.is_empty() {
        if let Some(text) = spec.empty_label {
            return frame
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Label::new(text)
                        .text_size(rems(0.625))
                        .text_color(cx.theme().muted_foreground),
                )
                .into_any_element();
        }
        return frame.into_any_element();
    }
    let fill = zone_tint(cx);
    let inner_text_ok = spec.show_numbers && preview_numbers_visible(profile.zones.len());
    let mut cells: Vec<AnyElement> = Vec::new();
    for (index, rect) in zone_cell_rects(profile, spec.width, spec.height, spec.cell_inset)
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
        if spec.rounded {
            cell = cell.rounded_sm();
        }
        cell = if index == 0 {
            cell.border_2().border_color(cx.theme().primary)
        } else {
            cell.border_1().border_color(border)
        };
        let show_number = inner_text_ok && zone_number_fits(rect.width, rect.height, index);
        let label_text =
            if inner_text_ok && spec.show_labels && zone_label_fits(rect.width, rect.height) {
                let zone = &profile.zones[index];
                let text = if !zone.label.is_empty() {
                    zone.label.clone()
                } else {
                    zone_assigned_target(zone).unwrap_or_default().to_string()
                };
                if text.is_empty() {
                    None
                } else {
                    Some(text)
                }
            } else {
                None
            };
        if let Some(text) = label_text {
            cell = cell
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .overflow_hidden()
                .child(
                    Label::new((index + 1).to_string())
                        .text_size(rems(0.625))
                        .text_color(cx.theme().muted_foreground),
                )
                .child(
                    div().min_w_0().px_1().child(
                        Label::new(text)
                            .truncate()
                            .text_size(rems(0.625))
                            .text_color(cx.theme().foreground),
                    ),
                );
        } else if show_number {
            cell = cell.flex().items_center().justify_center().child(
                Label::new((index + 1).to_string())
                    .text_size(rems(0.625))
                    .text_color(cx.theme().muted_foreground),
            );
        }
        cells.push(cell.into_any_element());
    }
    frame.children(cells).into_any_element()
}

/// Miniature profile preview: zones as absolutely positioned boxes inside a
/// fixed thumbnail. The first zone is emphasized with a thicker primary
/// border. Borders need an explicit colour to paint at all, and cells get
/// a faint primary fill so zoned profiles read as mini layouts while the
/// muted outer frame still shows for 0-zone profiles.
pub fn profile_thumbnail(profile: &Profile, cx: &App) -> AnyElement {
    profile_preview(
        profile,
        cx,
        PreviewSpec {
            width: THUMB_W,
            height: THUMB_H,
            cell_inset: 0.0,
            rounded: false,
            show_numbers: false,
            show_labels: false,
            empty_label: None,
        },
        None,
    )
}

/// Larger monitor-proportioned Home card preview (FancyZones-style):
/// rounded bezel frame, inset zone cells with tinted fill and crisp
/// borders, and a centred muted zone number where the cell is large
/// enough. Empty profiles get a subtle frame with a centred
/// "No zones" label instead of a blank box.
pub fn profile_card_preview(profile: &Profile, cx: &App) -> AnyElement {
    let preview_name = profile.name.clone();
    profile_preview(
        profile,
        cx,
        PreviewSpec {
            width: CARD_PREVIEW_W,
            height: CARD_PREVIEW_H,
            cell_inset: CARD_PREVIEW_CELL_INSET,
            rounded: true,
            show_numbers: true,
            show_labels: false,
            empty_label: Some("No zones"),
        },
        Some(format!("home-profile-preview-{preview_name}")),
    )
}

/// Large Active Workspace preview: monitor-proportioned frame with
/// number + label/exe inside roomy cells (tiny/dense cells stay blank).
pub fn profile_active_preview(profile: &Profile, cx: &App, width: f32, height: f32) -> AnyElement {
    profile_preview(
        profile,
        cx,
        PreviewSpec {
            width,
            height,
            cell_inset: ACTIVE_PREVIEW_CELL_INSET,
            rounded: true,
            show_numbers: true,
            show_labels: true,
            empty_label: Some("No zones"),
        },
        Some("home-active-preview".to_string()),
    )
}

/// Assigned-app target for a zone: first non-empty of exe, url,
/// launcher_path. `None` means the zone has no app assigned.
pub(crate) fn zone_assigned_target(zone: &Zone) -> Option<&str> {
    if !zone.exe.is_empty() {
        Some(&zone.exe)
    } else if !zone.url.is_empty() {
        Some(&zone.url)
    } else if !zone.launcher_path.is_empty() {
        Some(&zone.launcher_path)
    } else {
        None
    }
}

/// Count of zones with an assigned app (exe, url, or launcher_path).
pub(crate) fn assigned_app_count(profile: &Profile) -> usize {
    profile
        .zones
        .iter()
        .filter(|z| zone_assigned_target(z).is_some())
        .count()
}

fn pluralize_apps(n: usize) -> String {
    if n == 1 {
        "1 app".to_string()
    } else {
        format!("{n} apps")
    }
}

/// Home card summary line: "No zones yet" when empty, otherwise
/// "{zones} · {apps}" (e.g. "2 zones · 2 apps").
pub(crate) fn profile_summary_line(profile: &Profile) -> String {
    if profile.zones.is_empty() {
        return "No zones yet".to_string();
    }
    format!(
        "{} · {}",
        pluralize_zones(profile.zones.len()),
        pluralize_apps(assigned_app_count(profile))
    )
}

fn zone_display_name(zone: &Zone) -> String {
    if !zone.label.is_empty() {
        zone.label.clone()
    } else {
        zone_assigned_target(zone).unwrap_or_default().to_string()
    }
}

/// Home card app preview (one truncated line): up to 2 assigned-app
/// names, then "+N more". Empty profiles prompt to open the Editor;
/// zoned profiles without apps say so plainly.
pub(crate) fn profile_app_preview(profile: &Profile) -> String {
    if profile.zones.is_empty() {
        return "Open Editor to add zones".to_string();
    }
    let names: Vec<String> = profile
        .zones
        .iter()
        .filter(|z| zone_assigned_target(z).is_some())
        .map(zone_display_name)
        .collect();
    if names.is_empty() {
        return "No apps assigned".to_string();
    }
    let shown = names.iter().take(2).cloned().collect::<Vec<_>>().join(", ");
    let extra = names.len().saturating_sub(2);
    if extra > 0 {
        format!("{shown}, +{extra} more")
    } else {
        shown
    }
}

/// Active Workspace assigned-apps rows: "{index}. {label} — {target}"
/// per zone with an assigned app (index = 1-based zone position).
pub(crate) fn assigned_app_lines(profile: &Profile) -> Vec<String> {
    profile
        .zones
        .iter()
        .enumerate()
        .filter_map(|(index, zone)| {
            let target = zone_assigned_target(zone)?;
            if zone.label.is_empty() {
                Some(format!("{}. {}", index + 1, target))
            } else {
                Some(format!("{}. {} — {}", index + 1, zone.label, target))
            }
        })
        .collect()
}

/// Whether a Home profile card draws the primary selection border
/// (selected cards only; the Applied pill marks the applied card).
pub(crate) fn card_selection_border(selected: bool) -> bool {
    selected
}

/// Active Workspace preview size (16:9, viewport-derived, clamped).
pub(crate) fn active_preview_size(viewport_w: f32) -> (f32, f32) {
    let w = (viewport_w * 0.30).clamp(
        crate::gui::metrics::PROFILE_ACTIVE_PREVIEW_MIN_W,
        crate::gui::metrics::PROFILE_ACTIVE_PREVIEW_MAX_W,
    );
    (w, w * 9.0 / 16.0)
}

/// Whether the Active Workspace panel stacks vertically at this
/// viewport width (reuses the F8 inspector breakpoint).
pub(crate) fn active_workspace_stacked(viewport_w: f32) -> bool {
    viewport_w < crate::gui::metrics::INSPECTOR_BREAKPOINT_W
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
    use super::{
        active_preview_size, active_workspace_stacked, assigned_app_count, assigned_app_lines,
        card_selection_border, pluralize_zones, preview_numbers_visible, profile_app_preview,
        profile_summary_line, zone_assigned_target, zone_cell_rects, zone_label_fits,
        zone_number_fits,
    };
    use crate::core::config::{Profile, Zone};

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

    fn zone_with(id: i32, label: &str, exe: &str) -> Zone {
        Zone::new(id, label, exe, 0.0, 0.0, 50.0, 100.0)
    }

    #[test]
    fn dense_profiles_hide_preview_numbers() {
        assert!(preview_numbers_visible(0));
        assert!(preview_numbers_visible(8));
        assert!(!preview_numbers_visible(9));
        assert!(!preview_numbers_visible(20));
    }

    #[test]
    fn zone_label_fits_only_large_cells() {
        assert!(zone_label_fits(72.0, 40.0));
        assert!(zone_label_fits(200.0, 100.0));
        assert!(!zone_label_fits(71.0, 40.0));
        assert!(!zone_label_fits(72.0, 39.0));
    }

    #[test]
    fn assigned_target_prefers_exe_then_url_then_launcher() {
        let mut z = zone_with(1, "A", "a.exe");
        z.url = "https://example.com".into();
        z.launcher_path = r"C:\run.bat".into();
        assert_eq!(zone_assigned_target(&z), Some("a.exe"));

        let mut z = zone_with(2, "B", "");
        z.url = "https://example.com".into();
        z.launcher_path = r"C:\run.bat".into();
        assert_eq!(zone_assigned_target(&z), Some("https://example.com"));

        let mut z = zone_with(3, "C", "");
        z.launcher_path = r"C:\run.bat".into();
        assert_eq!(zone_assigned_target(&z), Some(r"C:\run.bat"));

        assert_eq!(zone_assigned_target(&zone_with(4, "D", "")), None);
    }

    #[test]
    fn profile_summary_and_preview_copy() {
        let empty = Profile {
            name: "P".into(),
            hotkey: String::new(),
            zones: vec![],
        };
        assert_eq!(profile_summary_line(&empty), "No zones yet");
        assert_eq!(profile_app_preview(&empty), "Open Editor to add zones");
        assert_eq!(assigned_app_count(&empty), 0);

        let bare = Profile {
            name: "P".into(),
            hotkey: String::new(),
            zones: vec![zone_with(1, "A", ""), zone_with(2, "B", "")],
        };
        assert_eq!(profile_summary_line(&bare), "2 zones · 0 apps");
        assert_eq!(profile_app_preview(&bare), "No apps assigned");

        let mut url_zone = zone_with(3, "Chrome", "");
        url_zone.url = "https://example.com".into();
        let mut launcher_zone = zone_with(4, "Script", "");
        launcher_zone.launcher_path = r"C:\run.bat".into();
        let full = Profile {
            name: "P".into(),
            hotkey: String::new(),
            zones: vec![
                zone_with(1, "AgnesCode", "agnes.exe"),
                url_zone,
                launcher_zone,
                zone_with(5, "Extra", "extra.exe"),
            ],
        };
        assert_eq!(assigned_app_count(&full), 4);
        assert_eq!(profile_summary_line(&full), "4 zones · 4 apps");
        assert_eq!(profile_app_preview(&full), "AgnesCode, Chrome, +2 more");

        let single = Profile {
            name: "P".into(),
            hotkey: String::new(),
            zones: vec![zone_with(1, "Solo", "solo.exe")],
        };
        assert_eq!(profile_summary_line(&single), "1 zone · 1 app");
        assert_eq!(profile_app_preview(&single), "Solo");
    }

    #[test]
    fn assigned_app_lines_format_and_skip_unassigned() {
        let mut url_zone = zone_with(2, "Chrome", "");
        url_zone.url = "https://example.com".into();
        let profile = Profile {
            name: "P".into(),
            hotkey: String::new(),
            zones: vec![
                zone_with(1, "AgnesCode", "agnes.exe"),
                zone_with(2, "Empty", ""),
                url_zone,
                zone_with(4, "", "noname.exe"),
            ],
        };
        assert_eq!(
            assigned_app_lines(&profile),
            vec![
                "1. AgnesCode — agnes.exe".to_string(),
                "3. Chrome — https://example.com".to_string(),
                "4. noname.exe".to_string(),
            ]
        );
        assert!(assigned_app_lines(&Profile::default()).is_empty());
    }

    #[test]
    fn card_selection_border_only_when_selected() {
        assert!(card_selection_border(true));
        assert!(!card_selection_border(false));
    }

    #[test]
    fn active_preview_size_clamps_and_keeps_16_9() {
        let (w, h) = active_preview_size(1600.0);
        assert_eq!(w, 480.0);
        assert!((h - 270.0).abs() < 0.01);
        let (w, h) = active_preview_size(960.0);
        assert_eq!(w, 288.0);
        assert!((h - 162.0).abs() < 0.01);
        let (w, _) = active_preview_size(320.0);
        assert_eq!(w, crate::gui::metrics::PROFILE_ACTIVE_PREVIEW_MIN_W);
    }

    #[test]
    fn active_workspace_stacks_below_breakpoint() {
        assert!(active_workspace_stacked(960.0));
        assert!(!active_workspace_stacked(1600.0));
        assert!(!active_workspace_stacked(
            crate::gui::metrics::INSPECTOR_BREAKPOINT_W
        ));
    }
}
