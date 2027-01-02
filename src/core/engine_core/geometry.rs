use crate::core::config::{Profile, Zone};

/// Default snap guides from the design spec (§2d): 25 / 50 / 75 percent.
pub const DEFAULT_SNAP_POINTS: [f32; 3] = [25.0, 50.0, 75.0];

/// An axis-aligned rectangle in screen pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Convert a percentage (0..100) along an axis of `len` pixels into pixels.
pub fn percent_to_pixel(pct: f32, len: i32) -> i32 {
    (pct / 100.0 * len as f32).round() as i32
}

/// Convert a pixel offset along an axis of `len` pixels back into a percentage.
/// Returns 0.0 for a zero-length axis instead of dividing by zero.
pub fn pixel_to_percent(px: i32, len: i32) -> f32 {
    if len == 0 {
        0.0
    } else {
        px as f32 / len as f32 * 100.0
    }
}

/// Convert a zone's percent rectangle into absolute pixels, applying the
/// zone's own per-zone gap (`zone.gap`).
pub fn zone_pixels(zone: &Zone, area: Rect) -> Rect {
    let gap = zone.gap;
    let half = (gap as f32 / 2.0).round() as i32;
    let raw_x = area.x + percent_to_pixel(zone.x, area.w);
    let raw_y = area.y + percent_to_pixel(zone.y, area.h);
    let raw_r = area.x + percent_to_pixel(zone.x + zone.w, area.w);
    let raw_b = area.y + percent_to_pixel(zone.y + zone.h, area.h);

    let x = raw_x + if zone.x > 0.0 { half } else { gap };
    let y = raw_y + if zone.y > 0.0 { half } else { gap };
    let r = raw_r - if zone.x + zone.w < 100.0 { half } else { gap };
    let b = raw_b - if zone.y + zone.h < 100.0 { half } else { gap };
    Rect {
        x,
        y,
        w: (r - x).max(100),
        h: (b - y).max(100),
    }
}

/// Compute pixel rectangles for every zone in a profile, preserving zone ids.
/// Each zone uses its own `gap`.
pub fn compute_zones(profile: &Profile, area: Rect) -> Vec<(i32, Rect)> {
    profile
        .zones
        .iter()
        .map(|z| (z.id, zone_pixels(z, area)))
        .collect()
}

/// Whether `rect` currently matches a snapped placement: a single zone
/// (size within 2px AND centre inside that zone), or a multi-zone span
/// union (rect equals the bounding box of the zones whose centres fall
/// inside it, within 2px — F6 span snaps cover several zones, so no
/// single-zone match exists for them). Pure (no Win32) so the snapped
/// check is unit-testable. Moved here from `native_loop` so the engine's
/// Win+Down unsnap (`restore_active`, N9) and the native drag-start
/// validation (N1) share one implementation.
pub fn window_matches_zone(rect: Rect, zones: &[(i32, Rect)]) -> bool {
    if rect.w <= 0 || rect.h <= 0 {
        return false;
    }
    let cx = rect.x + rect.w / 2;
    let cy = rect.y + rect.h / 2;
    if zones.iter().any(|(_, z)| {
        (rect.w - z.w).abs() <= 2
            && (rect.h - z.h).abs() <= 2
            && cx >= z.x
            && cx < z.x + z.w
            && cy >= z.y
            && cy < z.y + z.h
    }) {
        return true;
    }
    // Span-union fallback: bbox of zones centred inside `rect`.
    let mut bbox: Option<(i32, i32, i32, i32)> = None;
    for (_, z) in zones {
        let (zcx, zcy) = (z.x + z.w / 2, z.y + z.h / 2);
        if zcx >= rect.x && zcx < rect.x + rect.w && zcy >= rect.y && zcy < rect.y + rect.h {
            let (zr, zb) = (z.x + z.w, z.y + z.h);
            bbox = Some(match bbox {
                None => (z.x, z.y, zr, zb),
                Some((l, t, r, b)) => (l.min(z.x), t.min(z.y), r.max(zr), b.max(zb)),
            });
        }
    }
    match bbox {
        Some((l, t, r, b)) => {
            (rect.x - l).abs() <= 2
                && (rect.y - t).abs() <= 2
                && (rect.w - (r - l)).abs() <= 2
                && (rect.h - (b - t)).abs() <= 2
        }
        None => false,
    }
}

/// Look up a computed zone rectangle by id.
pub fn zone_by_id(zones: &[(i32, Rect)], id: i32) -> Option<Rect> {
    zones.iter().find(|(zid, _)| *zid == id).map(|(_, r)| *r)
}

/// Return the id of the computed zone containing the point `(x, y)`, if any.
pub fn zone_at(zones: &[(i32, Rect)], x: i32, y: i32) -> Option<i32> {
    zones
        .iter()
        .find(|(_, z)| x >= z.x && x < z.x + z.w && y >= z.y && y < z.y + z.h)
        .map(|(id, _)| *id)
}

/// Bounding-box union of two rectangles (F6 multi-zone spanning): the
/// smallest axis-aligned rect containing both. Gaps between disjoint zones
/// are included in the union (accepted per plan §8).
pub fn zones_span_union(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = (a.x + a.w).max(b.x + b.w);
    let bottom = (a.y + a.h).max(b.y + b.h);
    Rect {
        x,
        y,
        w: right - x,
        h: bottom - y,
    }
}

/// Index of the zone one step away from `from_idx` along `(dx, dy)`.
///
/// `zones` are percent rectangles (see [`Zone`]). The current zone's centre is
/// shifted by one zone-width / zone-height along the requested axis to form a
/// target point; among the zones whose centre lies strictly in that direction,
/// the one nearest the target wins. This makes Ctrl+Alt+Up/Down move a row and
/// Ctrl+Alt+Left/Right move a column (§2c) instead of cycling linearly.
///
/// Returns `None` at the edge of the layout or when the direction is `(0, 0)`.
pub fn nearest_zone_in_direction(
    zones: &[Zone],
    from_idx: usize,
    dx: i32,
    dy: i32,
) -> Option<usize> {
    let cur = zones.get(from_idx)?;
    let cur_cx = cur.x + cur.w / 2.0;
    let cur_cy = cur.y + cur.h / 2.0;
    let target_cx = cur_cx + dx as f32 * cur.w;
    let target_cy = cur_cy + dy as f32 * cur.h;

    let mut best: Option<(usize, f32)> = None;
    for (i, z) in zones.iter().enumerate() {
        if i == from_idx {
            continue;
        }
        let zcx = z.x + z.w / 2.0;
        let zcy = z.y + z.h / 2.0;
        // The candidate must lie strictly in the requested direction on the
        // movement axis; otherwise we could wrap to the opposite edge.
        let along = if dx != 0 {
            (zcx - cur_cx) * dx as f32
        } else {
            (zcy - cur_cy) * dy as f32
        };
        if along <= f32::EPSILON {
            continue;
        }
        let dcx = zcx - target_cx;
        let dcy = zcy - target_cy;
        let score = dcx * dcx + dcy * dcy;
        let replace = match best {
            None => true,
            Some((_, best_score)) => score < best_score,
        };
        if replace {
            best = Some((i, score));
        }
    }
    best.map(|(i, _)| i)
}

/// Snap `value` (a percentage) to the nearest point in `points` within
/// `tolerance`. Values outside every tolerance window are returned unchanged.
pub fn snap_percent(value: f32, points: &[f32], tolerance: f32) -> f32 {
    points
        .iter()
        .copied()
        .filter_map(|p| {
            let distance = (value - p).abs();
            (distance <= tolerance).then_some((distance, p))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, p)| p)
        .unwrap_or(value)
}

/// Snap to the default 25 / 50 / 75 guides.
pub fn snap_to_default_points(value: f32, tolerance: f32) -> f32 {
    snap_percent(value, &DEFAULT_SNAP_POINTS, tolerance)
}

/// A shared edge between adjacent zones, in percent coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SharedBoundary {
    /// Vertical divider at `at` percent x, spanning y from `start` to `end`.
    Vertical { at: f32, start: f32, end: f32 },
    /// Horizontal divider at `at` percent y, spanning x from `start` to `end`.
    Horizontal { at: f32, start: f32, end: f32 },
}

impl SharedBoundary {
    /// Position of the divider along its own axis, in percent.
    pub fn position(&self) -> f32 {
        match self {
            Self::Vertical { at, .. } | Self::Horizontal { at, .. } => *at,
        }
    }

    /// Span of the divider along the perpendicular axis, in percent.
    pub fn span(&self) -> (f32, f32) {
        match self {
            Self::Vertical { start, end, .. } | Self::Horizontal { start, end, .. } => {
                (*start, *end)
            }
        }
    }
}

fn same_boundary(a: &SharedBoundary, b: &SharedBoundary, tolerance: f32) -> bool {
    match (a, b) {
        (
            SharedBoundary::Vertical {
                at: a1,
                start: s1,
                end: e1,
            },
            SharedBoundary::Vertical {
                at: a2,
                start: s2,
                end: e2,
            },
        )
        | (
            SharedBoundary::Horizontal {
                at: a1,
                start: s1,
                end: e1,
            },
            SharedBoundary::Horizontal {
                at: a2,
                start: s2,
                end: e2,
            },
        ) => {
            (a1 - a2).abs() <= tolerance
                && (s1 - s2).abs() <= tolerance
                && (e1 - e2).abs() <= tolerance
        }
        _ => false,
    }
}

/// Find every shared edge between zones (design spec §2b).
///
/// A vertical boundary exists at `x` when at least one zone's right edge
/// (`x + w`) and at least one other zone's left edge (`x`) are within
/// `tolerance` of `x`; its span covers the y-range of all touching zones.
/// Horizontal boundaries are the analogous case for top/bottom edges.
pub fn find_shared_boundaries(zones: &[Zone], tolerance: f32) -> Vec<SharedBoundary> {
    let mut found: Vec<SharedBoundary> = Vec::new();

    for z in zones {
        // Vertical candidates: this zone's left and right edges.
        for at in [z.x, z.x + z.w] {
            let before: Vec<&Zone> = zones
                .iter()
                .filter(|o| ((o.x + o.w) - at).abs() <= tolerance)
                .collect();
            let after: Vec<&Zone> = zones
                .iter()
                .filter(|o| (o.x - at).abs() <= tolerance)
                .collect();
            if before.is_empty() || after.is_empty() {
                continue;
            }
            let start = before
                .iter()
                .chain(after.iter())
                .map(|o| o.y)
                .fold(f32::INFINITY, f32::min);
            let end = before
                .iter()
                .chain(after.iter())
                .map(|o| o.y + o.h)
                .fold(f32::NEG_INFINITY, f32::max);
            let boundary = SharedBoundary::Vertical { at, start, end };
            if !found.iter().any(|e| same_boundary(e, &boundary, tolerance)) {
                found.push(boundary);
            }
        }

        // Horizontal candidates: this zone's top and bottom edges.
        for at in [z.y, z.y + z.h] {
            let above: Vec<&Zone> = zones
                .iter()
                .filter(|o| ((o.y + o.h) - at).abs() <= tolerance)
                .collect();
            let below: Vec<&Zone> = zones
                .iter()
                .filter(|o| (o.y - at).abs() <= tolerance)
                .collect();
            if above.is_empty() || below.is_empty() {
                continue;
            }
            let start = above
                .iter()
                .chain(below.iter())
                .map(|o| o.x)
                .fold(f32::INFINITY, f32::min);
            let end = above
                .iter()
                .chain(below.iter())
                .map(|o| o.x + o.w)
                .fold(f32::NEG_INFINITY, f32::max);
            let boundary = SharedBoundary::Horizontal { at, start, end };
            if !found.iter().any(|e| same_boundary(e, &boundary, tolerance)) {
                found.push(boundary);
            }
        }
    }

    found
}

/// CamelCase alias matching the name used in the design spec (`design-v3.html` §2b).
#[allow(non_snake_case)]
pub fn findSharedBoundaries(zones: &[Zone], tolerance: f32) -> Vec<SharedBoundary> {
    find_shared_boundaries(zones, tolerance)
}

/// Compute the invisible DWM border widths from a Win32 window rect and the
/// DWM extended-frame-bounds rect. Each component is clamped to be non-negative.
///
/// Returns `(left, top, right, bottom)` in pixels.
pub fn border_offsets(win: Rect, dwm: Rect) -> (i32, i32, i32, i32) {
    (
        (dwm.x - win.x).max(0),
        (dwm.y - win.y).max(0),
        ((win.x + win.w) - (dwm.x + dwm.w)).max(0),
        ((win.y + win.h) - (dwm.y + dwm.h)).max(0),
    )
}

/// Expand a target zone rect by the invisible borders so that the *visible*
/// frame lands exactly on the zone. This is the arithmetic `move_window` uses.
pub fn compensate_rect(zone: Rect, borders: (i32, i32, i32, i32)) -> Rect {
    let (left, top, right, bottom) = borders;
    Rect {
        x: zone.x - left,
        y: zone.y - top,
        w: zone.w + left + right,
        h: zone.h + top + bottom,
    }
}

/// Per-edge correction that moves a landed visible frame onto the zone:
/// `(dx, dy, dw, dh)` = zone − visible for each component. Adding the
/// result to the outer target rect delta-corrects the next placement.
/// Pure arithmetic — safe for any rects, including the minimized-window
/// sentinel frame (160×28 at −32000,−32000) and negative coordinates.
pub fn mover_delta(zone: Rect, visible: Rect) -> (i32, i32, i32, i32) {
    (
        zone.x - visible.x,
        zone.y - visible.y,
        zone.w - visible.w,
        zone.h - visible.h,
    )
}
