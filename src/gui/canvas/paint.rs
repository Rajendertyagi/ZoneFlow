use super::*;
use crate::core::engine_core::snap_percent;
use crate::gui::theme::{parse_color, parse_color_or};

fn tint_for(frame: &CanvasFrame, index: usize) -> Rgba {
    tint_for_index(&frame.tints, index)
}

/// Zone tint by index (Task F9: shared with the preview diagram).
pub(crate) fn tint_for_index(tints: &[String], index: usize) -> Rgba {
    let fallback = parse_color(m::DEFAULT_ZONE_TINT).unwrap_or(Rgba {
        r: 0.53,
        g: 0.53,
        b: 0.53,
        a: 1.0,
    });
    if tints.is_empty() {
        return fallback;
    }
    parse_color_or(&tints[index % tints.len()], fallback)
}

/// Fully transparent color (theme-independent).
fn transparent() -> Hsla {
    hsla(0.0, 0.0, 0.0, 0.0)
}

fn with_alpha(color: Rgba, alpha: f32) -> Hsla {
    let mut hsla: Hsla = color.into();
    hsla.a = alpha;
    hsla
}

fn quad(window: &mut Window, bounds: Bounds<Pixels>, background: Hsla, border: Option<Hsla>) {
    window.paint_quad(PaintQuad {
        bounds,
        corner_radii: Corners::default(),
        background: background.into(),
        border_color: border.unwrap_or_else(transparent),
        border_widths: if border.is_some() {
            Edges::all(px(m::HAIRLINE))
        } else {
            Edges::default()
        },
        border_style: BorderStyle::default(),
    });
}

/// Which zone texts fit at a given pixel size (Task 4.8), as
/// `(badge, label, info)`: the number badge renders down to very small
/// zones (`ZONE_BADGE_MIN_W`); name and dimension readout keep their
/// existing size gates. Pure so the thresholds are testable.
fn zone_text_plan(zw: f32, zh: f32) -> (bool, bool, bool) {
    let label = zw > m::ZONE_LABEL_MIN_W && zh > m::ZONE_LABEL_MIN_H;
    (
        zw >= m::ZONE_BADGE_MIN_W,
        label,
        label && zh > m::ZONE_INFO_MIN_H,
    )
}

fn paint_text(
    window: &mut Window,
    cx: &mut App,
    text: &str,
    origin: Point<Pixels>,
    font_size: f32,
    color: Hsla,
) -> Pixels {
    let family = cx.theme().font_family.clone();
    let font = Font {
        family,
        ..Default::default()
    };
    // shape_line (not layout_line): LineLayout::paint colors glyphs
    // only from caller-supplied decoration runs — passing &[] left
    // every glyph at the black() fallback (F4). ShapedLine carries
    // decoration runs built from the TextRuns (color included).
    let line = window.text_system().shape_line(
        text.into(),
        px(font_size),
        &[TextRun {
            len: text.len(),
            font,
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        }],
        None,
    );
    let width = line.width;
    let _ = line.paint(origin, px(font_size), TextAlign::Left, None, window, cx);
    width
}

fn text_width(window: &Window, cx: &App, text: &str, font_size: f32) -> f32 {
    let family = cx.theme().font_family.clone();
    let font = Font {
        family,
        ..Default::default()
    };
    f32::from(
        window
            .text_system()
            .layout_line(
                text,
                px(font_size),
                &[TextRun {
                    len: text.len(),
                    font,
                    // Color does not connect measured width.
                    color: Hsla::default(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                }],
                None,
            )
            .width,
    )
}

/// Manual-origin alignment helpers (Item A hardening): canvas text is
/// shaped in paint and painted left-aligned at a caller-computed origin,
/// so center/right alignment is pure origin arithmetic on the measured
/// text width. Extracted verbatim from the empty-state and badge paint
/// sites so the arithmetic is unit-testable; behavior-preserving.
fn centered_text_x(box_x: f32, box_w: f32, text_w: f32) -> Pixels {
    px(box_x + (box_w - text_w) / 2.0)
}

/// Right-aligned origin: `box_right - text_w - right_pad`, clamped at
/// `min_x` so a tiny box never paints the text over its left neighbour
/// (the badge clamp).
fn right_aligned_x(box_right: f32, text_w: f32, right_pad: f32, min_x: f32) -> Pixels {
    px((box_right - text_w - right_pad).max(min_x))
}

/// Truncate with an ellipsis so the text fits `max_width` px (binary search
/// on char count; one layout for the common already-fits case).
fn fit_text(window: &Window, cx: &App, text: &str, max_width: f32, font_size: f32) -> String {
    if text_width(window, cx, text, font_size) <= max_width {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect::<String>() + "…";
        if text_width(window, cx, &candidate, font_size) <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        "…".to_string()
    } else {
        chars[..lo].iter().collect::<String>() + "…"
    }
}

/// Zone info readout: pixel size + percent size (e.g. "350×385px · 50% × 100%").
fn format_zone_info(w_px: f32, h_px: f32, pct_w: f32, pct_h: f32) -> String {
    format!(
        "{}×{}px · {:.0}% × {:.0}%",
        w_px.round(),
        h_px.round(),
        pct_w,
        pct_h
    )
}

pub(crate) fn paint_canvas(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    hitbox: &Hitbox,
    frame: &CanvasFrame,
    tokens: &CanvasTokens,
    cx: &mut App,
) {
    let stage = stage_of(bounds, frame);
    let tokens_hsla = CanvasTokensHsla::from_tokens(tokens);
    // Zone text uses the preset's designed canvas label colour
    // (`label_fg`, paired with `label_bg` and readable on zone fills if
    // both modes); theme foreground/muted stay for the empty state,
    // which sits on the canvas background (#1).
    let fg: Hsla = tokens_hsla.label_fg;
    let muted: Hsla = cx.theme().muted_foreground;
    // One-time runtime proof on the resolved canvas colours (#1):
    // visible with RUST_LOG=debug if zoneflow.log next to the exe.
    static FIRST_PAINT_LOGGED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    if !FIRST_PAINT_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::debug!(
            label_fg = ?tokens_hsla.label_fg,
            label_bg = ?tokens_hsla.label_bg,
            canvas_bg = ?tokens_hsla.bg,
            theme_fg = ?cx.theme().foreground,
            theme_muted_fg = ?muted,
            "canvas first paint resolved colours"
        );
    }

    // Cursor affordance (paint-phase only, per GPUI rules).
    let cursor = match &frame.interaction {
        Some(Interaction::Draw { .. }) => CursorStyle::Crosshair,
        Some(_) => CursorStyle::ClosedHand,
        None => match frame.hover {
            Some(HitTarget::SharedDivider(SharedBoundary::Vertical { .. }))
            | Some(HitTarget::OuterEdge(OuterHandle { axis: Axis2::V, .. })) => {
                CursorStyle::ResizeLeftRight
            }
            Some(HitTarget::SharedDivider(SharedBoundary::Horizontal { .. }))
            | Some(HitTarget::OuterEdge(OuterHandle { axis: Axis2::H, .. })) => {
                CursorStyle::ResizeUpDown
            }
            Some(HitTarget::ZoneBody(_)) => CursorStyle::OpenHand,
            _ => {
                if frame.mode == CanvasMode::Draw {
                    CursorStyle::Crosshair
                } else {
                    CursorStyle::Arrow
                }
            }
        },
    };
    window.set_cursor_style(cursor, hitbox);

    // Background.
    quad(window, bounds, tokens_hsla.bg, None);

    // Stage frame.
    let (sx, sy) = (stage.origin_x, stage.origin_y);
    quad(
        window,
        Bounds::new(
            point(px(sx), px(sy)),
            size(px(stage.width), px(stage.height)),
        ),
        transparent(),
        Some(tokens_hsla.zone_stroke),
    );
    // Grid lines.
    if frame.cols > 1 {
        for i in 1..frame.cols {
            let (x, _) = stage.pct_to_px(i as f32 * 100.0 / frame.cols as f32, 0.0);
            quad(
                window,
                Bounds::new(
                    point(px(x), px(sy)),
                    size(px(m::HAIRLINE), px(stage.height)),
                ),
                tokens_hsla.grid,
                None,
            );
        }
    }
    if frame.rows > 1 {
        for i in 1..frame.rows {
            let (_, y) = stage.pct_to_px(0.0, i as f32 * 100.0 / frame.rows as f32);
            quad(
                window,
                Bounds::new(point(px(sx), px(y)), size(px(stage.width), px(m::HAIRLINE))),
                tokens_hsla.grid,
                None,
            );
        }
    }

    if frame.zones.is_empty() && frame.interaction.is_none() {
        let text = "No zones — draw here or press + Add";
        let tw = text_width(window, cx, text, m::EMPTY_STATE_FONT);
        paint_text(
            window,
            cx,
            text,
            point(
                centered_text_x(stage.origin_x, stage.width, tw),
                px(stage.origin_y + stage.height / 2.0),
            ),
            m::EMPTY_STATE_FONT,
            muted,
        );
    }

    for (index, zone) in frame.zones.iter().enumerate() {
        // Gap preview if real tiling units: `zone.gap` is work-area
        // pixels, converted per-axis to percent by `gap_inset_rect`
        // (interior edges gap/2, work-area edges full gap — mirroring
        // `engine_core::zone_pixels`).
        let rect = if frame.show_gap {
            gap_inset_rect(zone, zone.gap, frame.work_w, frame.work_h)
        } else {
            RectPct {
                x: zone.x,
                y: zone.y,
                w: zone.w,
                h: zone.h,
            }
        };
        let (zx, zy) = stage.pct_to_px(rect.x, rect.y);
        let (zw, zh) = stage.pct_size(rect.w, rect.h);
        let zbounds = Bounds::new(point(px(zx), px(zy)), size(px(zw), px(zh)));

        let is_selected = frame.selected == Some(zone.id);
        let is_merge_source = frame.merge_source == Some(zone.id);
        let fill_alpha = if is_selected {
            0.20
        } else if is_merge_source {
            0.16
        } else {
            0.08
        };
        let stroke = if is_selected {
            tokens_hsla.zone_selected
        } else if is_merge_source {
            tokens_hsla.zone_merge
        } else {
            tokens_hsla.zone_stroke
        };

        quad(
            window,
            zbounds,
            with_alpha(tint_for(frame, index), fill_alpha),
            Some(stroke),
        );
        // Top accent bar.
        quad(
            window,
            Bounds::new(point(px(zx), px(zy)), size(px(zw), px(m::ACCENT_BAR_H))),
            stroke,
            None,
        );

        // Number badge (top-right) + label/info gates (Task 4.8): the
        // badge renders down to very small zones; name/info keep their
        // size thresholds. Badge x is clamped inside the zone so a tiny
        // zone never paints it over its left neighbour.
        let (show_badge, show_label, show_info) = zone_text_plan(zw, zh);
        if show_badge {
            let badge = format!("{}", index + 1);
            let badge_w = text_width(window, cx, &badge, m::BADGE_FONT);
            let badge_x =
                right_aligned_x(zx + zw, badge_w, m::BADGE_OFFSET_RIGHT, zx + m::TEXT_PAD);
            paint_text(
                window,
                cx,
                &badge,
                point(badge_x, px(zy + m::BADGE_OFFSET_TOP)),
                m::BADGE_FONT,
                fg,
            );
        }

        // Label (top-left under the accent bar) + info readout (bottom-left).
        if show_label {
            let text = frame
                .snapshot_dtos
                .iter()
                .find(|d| d.id == zone.id)
                .map(|d| {
                    if !d.label.is_empty() {
                        d.label.clone()
                    } else {
                        d.exe.clone()
                    }
                })
                .unwrap_or_default();
            if !text.is_empty() {
                let fitted = fit_text(
                    window,
                    cx,
                    &text,
                    (zw - m::LABEL_INSET).max(m::MIN_LABEL_W),
                    m::LABEL_FONT,
                );
                paint_text(
                    window,
                    cx,
                    &fitted,
                    point(px(zx + m::TEXT_PAD), px(zy + m::LABEL_OFFSET_TOP)),
                    m::LABEL_FONT,
                    fg,
                );
            }
            if show_info {
                let info = format_zone_info(zw, zh, rect.w, rect.h);
                paint_text(
                    window,
                    cx,
                    &info,
                    point(px(zx + m::TEXT_PAD), px(zy + zh - m::INFO_OFFSET_BOTTOM)),
                    m::INFO_FONT,
                    fg,
                );
            }
        }
        if is_merge_source {
            paint_text(
                window,
                cx,
                "SRC",
                point(px(zx + m::TEXT_PAD), px(zy + m::SRC_OFFSET_TOP)),
                m::INFO_FONT,
                tokens_hsla.zone_merge,
            );
        }
    }

    // Outer handles (thin lines along non-shared edges).
    for handle in &frame.outer {
        paint_outer_handle(window, &stage, handle, &tokens_hsla);
    }
    // Shared divider grips.
    for boundary in &frame.shared {
        paint_shared_grip(window, &stage, boundary, &tokens_hsla);
    }

    // Snap guides + HUD during interactions.
    if let Some(interaction) = &frame.interaction {
        paint_snap_guides(window, cx, &stage, frame, interaction, &tokens_hsla);
    }

    // Draw-mode preview rectangle.
    if let Some(Interaction::Draw {
        start_pct,
        current_pct,
    }) = &frame.interaction
    {
        let raw = rect_from_points(*start_pct, *current_pct);
        let rect = snap_rect_to_grid(&raw, frame.cols, frame.rows, frame.min_pct);
        let (zx, zy) = stage.pct_to_px(rect.x, rect.y);
        let (zw, zh) = stage.pct_size(rect.w, rect.h);
        quad(
            window,
            Bounds::new(point(px(zx), px(zy)), size(px(zw), px(zh))),
            with_alpha(tokens_hsla.preview.into(), 0.18),
            Some(tokens_hsla.preview),
        );
    }

    // Drag readout: position + size on the affected rect while interacting.
    let readout_rect: Option<RectPct> = match &frame.interaction {
        Some(Interaction::Move { preview, .. }) | Some(Interaction::EdgeResize { preview, .. }) => {
            Some(*preview)
        }
        Some(Interaction::SharedResize { changes, .. }) if !changes.is_empty() => {
            Some(union_rect(changes))
        }
        Some(Interaction::Draw {
            start_pct,
            current_pct,
        }) => {
            let raw = rect_from_points(*start_pct, *current_pct);
            Some(snap_rect_to_grid(
                &raw,
                frame.cols,
                frame.rows,
                frame.min_pct,
            ))
        }
        _ => None,
    };
    if let Some(rect) = readout_rect {
        let text = format!("{:.1}, {:.1} · {:.1}×{:.1}", rect.x, rect.y, rect.w, rect.h);
        let tw = text_width(window, cx, &text, m::BADGE_FONT);
        let (tx, ty) = stage.pct_to_px(rect.x, rect.y);
        let chip_top = (ty - m::READOUT_GAP).max(stage.origin_y + 2.0);
        quad(
            window,
            Bounds::new(
                point(px(tx), px(chip_top)),
                size(px(tw + m::READOUT_PAD_X * 2.0), px(m::READOUT_H)),
            ),
            tokens_hsla.label_bg,
            None,
        );
        paint_text(
            window,
            cx,
            &text,
            point(px(tx + m::TEXT_PAD), px(chip_top + m::TEXT_PAD)),
            m::BADGE_FONT,
            fg,
        );
    }
}

fn union_rect(changes: &[(i32, RectPct)]) -> RectPct {
    let x = changes
        .iter()
        .map(|(_, r)| r.x)
        .fold(f32::INFINITY, f32::min);
    let y = changes
        .iter()
        .map(|(_, r)| r.y)
        .fold(f32::INFINITY, f32::min);
    let right = changes
        .iter()
        .map(|(_, r)| r.right())
        .fold(f32::NEG_INFINITY, f32::max);
    let bottom = changes
        .iter()
        .map(|(_, r)| r.bottom())
        .fold(f32::NEG_INFINITY, f32::max);
    RectPct {
        x,
        y,
        w: right - x,
        h: bottom - y,
    }
}

struct CanvasTokensHsla {
    bg: Hsla,
    grid: Hsla,
    zone_stroke: Hsla,
    zone_selected: Hsla,
    zone_merge: Hsla,
    handle_shared: Hsla,
    handle_outer: Hsla,
    preview: Hsla,
    label_bg: Hsla,
    /// Designed canvas text colour (preset `canvas-label-fg`): paired
    /// with `label_bg` and readable on zone fills if both modes (#1).
    label_fg: Hsla,
}

impl CanvasTokensHsla {
    fn from_tokens(t: &CanvasTokens) -> Self {
        Self {
            bg: t.bg.into(),
            grid: t.grid.into(),
            zone_stroke: t.zone_stroke.into(),
            zone_selected: t.zone_selected.into(),
            zone_merge: t.zone_merge.into(),
            handle_shared: t.handle_shared.into(),
            handle_outer: t.handle_outer.into(),
            preview: t.preview.into(),
            label_bg: t.label_bg.into(),
            label_fg: t.label_fg.into(),
        }
    }
}

fn paint_outer_handle(
    window: &mut Window,
    stage: &StageGeometry,
    handle: &OuterHandle,
    tokens: &CanvasTokensHsla,
) {
    let (x1, y1) = stage.pct_to_px(
        match handle.axis {
            Axis2::V => handle.at,
            Axis2::H => handle.start,
        },
        match handle.axis {
            Axis2::V => handle.start,
            Axis2::H => handle.at,
        },
    );
    let (x2, y2) = stage.pct_to_px(
        match handle.axis {
            Axis2::V => handle.at,
            Axis2::H => handle.end,
        },
        match handle.axis {
            Axis2::V => handle.end,
            Axis2::H => handle.at,
        },
    );
    let thickness = m::HANDLE_THICKNESS;
    let bounds = match handle.axis {
        Axis2::V => Bounds::new(
            point(px(x1 - thickness / 2.0), px(y1)),
            size(px(thickness), px(y2 - y1)),
        ),
        Axis2::H => Bounds::new(
            point(px(x1), px(y1 - thickness / 2.0)),
            size(px(x2 - x1), px(thickness)),
        ),
    };
    quad(window, bounds, tokens.handle_outer, None);
}

fn paint_shared_grip(
    window: &mut Window,
    stage: &StageGeometry,
    boundary: &SharedBoundary,
    tokens: &CanvasTokensHsla,
) {
    // Divider line along the span plus a grip pill at its center.
    let (gx, gy, bounds) = match boundary {
        SharedBoundary::Vertical { at, start, end } => {
            let (x1, y1) = stage.pct_to_px(*at, *start);
            let (_x2, y2) = stage.pct_to_px(*at, *end);
            quad(
                window,
                Bounds::new(
                    point(px(x1 - m::HAIRLINE), px(y1)),
                    size(px(m::HAIRLINE * 2.0), px(y2 - y1)),
                ),
                with_alpha(tokens.handle_shared.into(), 0.6),
                None,
            );
            (
                x1,
                (y1 + y2) / 2.0,
                Bounds::new(
                    point(
                        px(x1 - m::GRIP_SHORT / 2.0),
                        px((y1 + y2) / 2.0 - m::GRIP_LONG / 2.0),
                    ),
                    size(px(m::GRIP_SHORT), px(m::GRIP_LONG)),
                ),
            )
        }
        SharedBoundary::Horizontal { at, start, end } => {
            let (x1, y1) = stage.pct_to_px(*start, *at);
            let (x2, _y2) = stage.pct_to_px(*end, *at);
            quad(
                window,
                Bounds::new(
                    point(px(x1), px(y1 - m::HAIRLINE)),
                    size(px(x2 - x1), px(m::HAIRLINE * 2.0)),
                ),
                with_alpha(tokens.handle_shared.into(), 0.6),
                None,
            );
            (
                (x1 + x2) / 2.0,
                y1,
                Bounds::new(
                    point(
                        px((x1 + x2) / 2.0 - m::GRIP_LONG / 2.0),
                        px(y1 - m::GRIP_SHORT / 2.0),
                    ),
                    size(px(m::GRIP_LONG), px(m::GRIP_SHORT)),
                ),
            )
        }
    };
    let _ = (gx, gy);
    quad(window, bounds, tokens.handle_shared, None);
}

/// Snap-guide HUD readout (e.g. "25.0% · snapped to 25%").
fn format_snap_hud(cur_pct: f32, snapped_pct: f32) -> String {
    format!("{:.1}% · snapped to {:.0}%", cur_pct, snapped_pct)
}

fn paint_snap_guides(
    window: &mut Window,
    cx: &mut App,
    stage: &StageGeometry,
    frame: &CanvasFrame,
    interaction: &Interaction,
    tokens: &CanvasTokensHsla,
) {
    // Current axis values being dragged (for active-guide highlighting).
    let (cur_x, cur_y) = match interaction {
        Interaction::Move { preview, .. } => (Some(preview.x), Some(preview.y)),
        Interaction::EdgeResize {
            axis,
            edge,
            preview,
            ..
        } => match axis {
            Axis2::V => (
                Some(match edge {
                    Edge::Low => preview.x,
                    Edge::High => preview.right(),
                }),
                None,
            ),
            Axis2::H => (
                None,
                Some(match edge {
                    Edge::Low => preview.y,
                    Edge::High => preview.bottom(),
                }),
            ),
        },
        Interaction::Draw {
            start_pct,
            current_pct,
        } => {
            let raw = rect_from_points(*start_pct, *current_pct);
            let snapped = snap_rect_to_grid(&raw, frame.cols, frame.rows, frame.min_pct);
            (Some(snapped.x), Some(snapped.y))
        }
        Interaction::SharedResize {
            preview_at,
            boundary,
            ..
        } => match boundary {
            SharedBoundary::Vertical { .. } => (Some(*preview_at), None),
            SharedBoundary::Horizontal { .. } => (None, Some(*preview_at)),
        },
    };

    for point_pct in &frame.snap_points {
        let is_active_x = cur_x.is_some_and(|v| (v - point_pct).abs() <= frame.tolerance);
        let is_active_y = cur_y.is_some_and(|v| (v - point_pct).abs() <= frame.tolerance);

        // Vertical guide.
        let (gx, _) = stage.pct_to_px(*point_pct, 0.0);
        quad(
            window,
            Bounds::new(
                point(px(gx), px(stage.origin_y)),
                size(px(if is_active_x { 2.0 } else { 1.0 }), px(stage.height)),
            ),
            if is_active_x {
                tokens.zone_selected
            } else {
                tokens.grid
            },
            None,
        );
        // Horizontal guide.
        let (_, gy) = stage.pct_to_px(0.0, *point_pct);
        quad(
            window,
            Bounds::new(
                point(px(stage.origin_x), px(gy)),
                size(px(stage.width), px(if is_active_y { 2.0 } else { 1.0 })),
            ),
            if is_active_y {
                tokens.zone_selected
            } else {
                tokens.grid
            },
            None,
        );

        if let Some(cur_x) = cur_x {
            if is_active_x {
                let snapped = snap_percent(cur_x, &frame.snap_points, frame.tolerance);
                let text = format_snap_hud(cur_x, snapped);
                paint_text(
                    window,
                    cx,
                    &text,
                    point(px(gx + m::TEXT_PAD), px(stage.origin_y + m::TEXT_PAD)),
                    m::BADGE_FONT,
                    tokens.zone_selected,
                );
            }
        }
        if let Some(cur_y) = cur_y {
            if is_active_y {
                let snapped = snap_percent(cur_y, &frame.snap_points, frame.tolerance);
                let text = format_snap_hud(cur_y, snapped);
                paint_text(
                    window,
                    cx,
                    &text,
                    point(px(stage.origin_x + m::TEXT_PAD), px(gy + m::TEXT_PAD)),
                    m::BADGE_FONT,
                    tokens.zone_selected,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "gui-test")]
    use super::fit_text;
    use super::{
        centered_text_x, format_snap_hud, format_zone_info, right_aligned_x, zone_text_plan,
        CanvasTokensHsla,
    };
    #[cfg(feature = "gui-test")]
    use gpui_kit::{div, Context, IntoElement, Render, Window};

    #[test]
    fn zone_text_plan_badges_small_zones_but_gates_label_and_info() {
        // 30×20px: below label thresholds, badge still drawn.
        assert_eq!(zone_text_plan(30.0, 20.0), (true, false, false));
        // Comfortable zone: everything.
        assert_eq!(zone_text_plan(200.0, 120.0), (true, true, true));
        // Label height gate but short: label without info readout.
        assert_eq!(zone_text_plan(200.0, 30.0), (true, true, false));
        // Below badge minimum: nothing.
        assert_eq!(zone_text_plan(10.0, 10.0), (false, false, false));
    }

    /// F4: the Hsla conversion must preserve the designed label colour
    /// (caffeine dark canvas-label-fg #e6bd94) — round-trip back to Rgba.
    #[test]
    fn label_fg_survives_hsla_conversion() {
        let tokens = crate::gui::theme::CanvasTokens {
            label_fg: crate::gui::theme::parse_color("#e6bd94").unwrap(),
            ..Default::default()
        };
        let hsla = CanvasTokensHsla::from_tokens(&tokens);
        let back: gpui_kit::Rgba = hsla.label_fg.into();
        assert!((back.r - 230.0 / 255.0).abs() < 0.01, "r={}", back.r);
        assert!((back.g - 189.0 / 255.0).abs() < 0.01, "g={}", back.g);
        assert!((back.b - 148.0 / 255.0).abs() < 0.01, "b={}", back.b);
        assert!((back.a - 1.0).abs() < 0.01, "a={}", back.a);
    }

    #[test]
    fn zone_info_format_matches_readout() {
        assert_eq!(
            format_zone_info(350.0, 385.0, 50.0, 100.0),
            "350×385px · 50% × 100%"
        );
    }

    #[test]
    fn snap_hud_format_matches_readout() {
        assert_eq!(format_snap_hud(25.04, 25.0), "25.0% · snapped to 25%");
    }

    #[test]
    fn centered_text_x_centers_known_width() {
        // 10 + (200 - 40) / 2 = 90.
        assert_eq!(f32::from(centered_text_x(10.0, 200.0, 40.0)), 90.0);
    }

    #[test]
    fn centered_text_x_full_width_sits_at_left_edge() {
        assert_eq!(f32::from(centered_text_x(10.0, 200.0, 200.0)), 10.0);
    }

    #[test]
    fn centered_text_x_zero_width_sits_at_center() {
        assert_eq!(f32::from(centered_text_x(10.0, 200.0, 0.0)), 110.0);
    }

    #[test]
    fn centered_text_x_wider_than_box_overflows_symmetrically() {
        // Identical arithmetic to the former inline site: 10 + (100 - 160) / 2.
        assert_eq!(f32::from(centered_text_x(10.0, 100.0, 160.0)), -20.0);
    }

    #[test]
    fn right_aligned_x_known_width() {
        // 300 - 20 - 4 = 276 (above the 104 clamp).
        assert_eq!(f32::from(right_aligned_x(300.0, 20.0, 4.0, 104.0)), 276.0);
    }

    #[test]
    fn right_aligned_x_zero_width() {
        assert_eq!(f32::from(right_aligned_x(300.0, 0.0, 4.0, 104.0)), 296.0);
    }

    #[test]
    fn right_aligned_x_wider_than_box_clamps_to_min() {
        // 120 - 200 - 4 = -84, clamped to min_x (badge never crosses the
        // zone's left pad).
        assert_eq!(f32::from(right_aligned_x(120.0, 200.0, 4.0, 104.0)), 104.0);
    }

    #[cfg(feature = "gui-test")]
    struct FitTextView;

    #[cfg(feature = "gui-test")]
    impl Render for FitTextView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    #[cfg(feature = "gui-test")]
    #[gpui_kit::test]
    fn fit_text_truncates_with_ellipsis(cx: &mut gpui_kit::TestAppContext) {
        use std::cell::RefCell;
        use std::rc::Rc;

        let fitted = Rc::new(RefCell::new(String::new()));
        let fitted_in_window = fitted.clone();
        let (_view, _window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            *fitted_in_window.borrow_mut() = fit_text(
                window,
                cx,
                "A very long zone name that will not fit",
                40.0,
                12.0,
            );
            FitTextView
        });
        let fitted = fitted.borrow();
        assert!(
            fitted.ends_with('…'),
            "truncated text ends with ellipsis: {fitted:?}"
        );
        assert!(fitted.len() < "A very long zone name that will not fit".len());
    }
}
