//! Canvas geometry — a faithful Rust port of
//! `frontend/src/lib/components/Canvas/geometry.ts`, kept GPUI-free so it
//! is always compiled and tested by the default suite.
//!
//! Zones are percentages (0..100) of the work area. `snap_percent` and the
//! `SharedBoundary` type are reused from `engine_core`; everything else is
//! ported from the TS originals with their tests.

use crate::contracts::dto::ZoneDto;
use crate::engine_core::{snap_percent, SharedBoundary};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RectPct {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectPct {
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }
}

/// A zone's geometry plus its backend id (the TS `ZoneRect`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ZoneRect {
    pub id: i32,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub gap: i32,
}

impl ZoneRect {
    pub fn new(id: i32, x: f32, y: f32, w: f32, h: f32, gap: i32) -> Self {
        Self {
            id,
            x,
            y,
            w,
            h,
            gap,
        }
    }

    pub fn rect(&self) -> RectPct {
        RectPct {
            x: self.x,
            y: self.y,
            w: self.w,
            h: self.h,
        }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }
}

impl From<&ZoneDto> for ZoneRect {
    fn from(z: &ZoneDto) -> Self {
        Self {
            id: z.id,
            x: z.x,
            y: z.y,
            w: z.w,
            h: z.h,
            gap: z.gap,
        }
    }
}

impl From<ZoneRect> for RectPct {
    fn from(z: ZoneRect) -> Self {
        z.rect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis2 {
    /// Vertical divider/edge (position varies along x).
    V,
    /// Horizontal divider/edge (position varies along y).
    H,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    /// Left/top edge.
    Low,
    /// Right/bottom edge.
    High,
}

/// An outer (non-shared) zone edge handle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OuterHandle {
    pub axis: Axis2,
    pub edge: Edge,
    pub zone_id: i32,
    pub at: f32,
    pub start: f32,
    pub end: f32,
}

/// Result of dragging a shared divider: clamped position plus the new
/// geometry of every touching zone.
#[derive(Clone, Debug, PartialEq)]
pub struct ResizeResult {
    pub at: f32,
    pub changes: Vec<(i32, RectPct)>,
}

pub fn clamp(value: f32, lo: f32, hi: f32) -> f32 {
    value.min(hi).max(lo)
}

/// Port of the TS `findSharedBoundaries` over percent rects, returning the
/// authoritative `engine_core::SharedBoundary` enum.
pub fn find_shared_boundaries(zones: &[ZoneRect], tolerance: f32) -> Vec<SharedBoundary> {
    let mut found: Vec<SharedBoundary> = Vec::new();
    let push = |found: &mut Vec<SharedBoundary>, candidate: SharedBoundary| {
        let same = found.iter().any(|existing| {
            std::mem::discriminant(existing) == std::mem::discriminant(&candidate)
                && (existing.position() - candidate.position()).abs() <= tolerance
                && (existing.span().0 - candidate.span().0).abs() <= tolerance
                && (existing.span().1 - candidate.span().1).abs() <= tolerance
        });
        if !same {
            found.push(candidate);
        }
    };

    for z in zones {
        // Vertical candidates: this zone's left and right edges.
        for at in [z.x, z.right()] {
            let before: Vec<&ZoneRect> = zones
                .iter()
                .filter(|o| (o.right() - at).abs() <= tolerance)
                .collect();
            let after: Vec<&ZoneRect> = zones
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
                .map(|o| o.bottom())
                .fold(f32::NEG_INFINITY, f32::max);
            push(&mut found, SharedBoundary::Vertical { at, start, end });
        }

        // Horizontal candidates: this zone's top and bottom edges.
        for at in [z.y, z.bottom()] {
            let above: Vec<&ZoneRect> = zones
                .iter()
                .filter(|o| (o.bottom() - at).abs() <= tolerance)
                .collect();
            let below: Vec<&ZoneRect> = zones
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
                .map(|o| o.right())
                .fold(f32::NEG_INFINITY, f32::max);
            push(&mut found, SharedBoundary::Horizontal { at, start, end });
        }
    }
    found
}

/// Outer-edge handles: every zone edge that is not part of a shared divider
/// (including the work-area perimeter), so a lone zone is fully resizable.
pub fn zone_edge_handles(
    zones: &[ZoneRect],
    boundaries: &[SharedBoundary],
    tolerance: f32,
) -> Vec<OuterHandle> {
    let is_shared = |axis: Axis2, at: f32, start: f32, end: f32| -> bool {
        boundaries.iter().any(|b| {
            let (b_axis, b_at, b_start, b_end) = match b {
                SharedBoundary::Vertical { at, start, end } => (Axis2::V, *at, *start, *end),
                SharedBoundary::Horizontal { at, start, end } => (Axis2::H, *at, *start, *end),
            };
            b_axis == axis
                && (b_at - at).abs() <= tolerance
                && b_start < end - 1e-6
                && b_end > start + 1e-6
        })
    };

    let mut handles = Vec::new();
    for z in zones {
        for (at, edge) in [(z.x, Edge::Low), (z.right(), Edge::High)] {
            if !is_shared(Axis2::V, at, z.y, z.bottom()) {
                handles.push(OuterHandle {
                    axis: Axis2::V,
                    edge,
                    zone_id: z.id,
                    at,
                    start: z.y,
                    end: z.bottom(),
                });
            }
        }
        for (at, edge) in [(z.y, Edge::Low), (z.bottom(), Edge::High)] {
            if !is_shared(Axis2::H, at, z.x, z.right()) {
                handles.push(OuterHandle {
                    axis: Axis2::H,
                    edge,
                    zone_id: z.id,
                    at,
                    start: z.x,
                    end: z.right(),
                });
            }
        }
    }
    handles
}

/// Resize one zone's outer edge (opposite edge fixed, snapped + clamped).
pub fn resize_zone_edge(
    zone: &ZoneRect,
    axis: Axis2,
    edge: Edge,
    requested_at: f32,
    min_pct: f32,
    snap_points: &[f32],
    tolerance: f32,
) -> Option<RectPct> {
    let at = snap_percent(requested_at, snap_points, tolerance);
    match axis {
        Axis2::V => {
            let right = zone.right();
            match edge {
                Edge::Low => {
                    let hi = right - min_pct;
                    if hi < 0.0 {
                        return None;
                    }
                    let x = clamp(at, 0.0, hi);
                    Some(RectPct {
                        x,
                        y: zone.y,
                        w: right - x,
                        h: zone.h,
                    })
                }
                Edge::High => {
                    let lo = zone.x + min_pct;
                    if lo > 100.0 {
                        return None;
                    }
                    let new_right = clamp(at, lo, 100.0);
                    Some(RectPct {
                        x: zone.x,
                        y: zone.y,
                        w: new_right - zone.x,
                        h: zone.h,
                    })
                }
            }
        }
        Axis2::H => {
            let bottom = zone.bottom();
            match edge {
                Edge::Low => {
                    let hi = bottom - min_pct;
                    if hi < 0.0 {
                        return None;
                    }
                    let y = clamp(at, 0.0, hi);
                    Some(RectPct {
                        x: zone.x,
                        y,
                        w: zone.w,
                        h: bottom - y,
                    })
                }
                Edge::High => {
                    let lo = zone.y + min_pct;
                    if lo > 100.0 {
                        return None;
                    }
                    let new_bottom = clamp(at, lo, 100.0);
                    Some(RectPct {
                        x: zone.x,
                        y: zone.y,
                        w: zone.w,
                        h: new_bottom - zone.y,
                    })
                }
            }
        }
    }
}

/// Move a zone body, clamped to the work area.
pub fn move_zone(zone: &RectPct, dx: f32, dy: f32) -> RectPct {
    RectPct {
        x: clamp(zone.x + dx, 0.0, 100.0 - zone.w),
        y: clamp(zone.y + dy, 0.0, 100.0 - zone.h),
        w: zone.w,
        h: zone.h,
    }
}

/// Drag a shared divider: low side keeps its start, high side keeps its end.
pub fn resize_boundary(
    zones: &[ZoneRect],
    boundary: &SharedBoundary,
    requested_at: f32,
    min_pct: f32,
    tolerance: f32,
) -> Option<ResizeResult> {
    let (is_v, at, start, end) = match boundary {
        SharedBoundary::Vertical { at, start, end } => (true, *at, *start, *end),
        SharedBoundary::Horizontal { at, start, end } => (false, *at, *start, *end),
    };

    let mut low: Vec<&ZoneRect> = Vec::new();
    let mut high: Vec<&ZoneRect> = Vec::new();
    for z in zones {
        let overlaps_span = if is_v {
            z.y < end - 1e-6 && z.bottom() > start + 1e-6
        } else {
            z.x < end - 1e-6 && z.right() > start + 1e-6
        };
        if !overlaps_span {
            continue;
        }
        if is_v {
            if (z.right() - at).abs() <= tolerance {
                low.push(z);
            }
            if (z.x - at).abs() <= tolerance {
                high.push(z);
            }
        } else {
            if (z.bottom() - at).abs() <= tolerance {
                low.push(z);
            }
            if (z.y - at).abs() <= tolerance {
                high.push(z);
            }
        }
    }
    if low.is_empty() || high.is_empty() {
        return None;
    }

    let mut lo = 0.0f32;
    let mut hi = 100.0f32;
    for z in &low {
        lo = lo.max((if is_v { z.x } else { z.y }) + min_pct);
    }
    for z in &high {
        hi = hi.min((if is_v { z.right() } else { z.bottom() }) - min_pct);
    }
    if lo > hi {
        return None;
    }

    let at = clamp(requested_at, lo, hi);
    let mut changes = Vec::new();
    for z in &low {
        changes.push((
            z.id,
            if is_v {
                RectPct {
                    x: z.x,
                    y: z.y,
                    w: at - z.x,
                    h: z.h,
                }
            } else {
                RectPct {
                    x: z.x,
                    y: z.y,
                    w: z.w,
                    h: at - z.y,
                }
            },
        ));
    }
    for z in &high {
        changes.push((
            z.id,
            if is_v {
                RectPct {
                    x: at,
                    y: z.y,
                    w: z.right() - at,
                    h: z.h,
                }
            } else {
                RectPct {
                    x: z.x,
                    y: at,
                    w: z.w,
                    h: z.bottom() - at,
                }
            },
        ));
    }
    Some(ResizeResult { at, changes })
}

/// Axis-aligned rectangle from two pointer positions (percent coordinates).
pub fn rect_from_points(a: (f32, f32), b: (f32, f32)) -> RectPct {
    RectPct {
        x: a.0.min(b.0),
        y: a.1.min(b.1),
        w: (b.0 - a.0).abs(),
        h: (b.1 - a.1).abs(),
    }
}

/// Snap a drawn rectangle to the settings grid, enforcing the minimum size.
pub fn snap_rect_to_grid(r: &RectPct, cols: u32, rows: u32, min_pct: f32) -> RectPct {
    let cw = 100.0 / (cols.max(1) as f32);
    let ch = 100.0 / (rows.max(1) as f32);
    let mut x = (r.x / cw).round() * cw;
    let mut y = (r.y / ch).round() * ch;
    let mut right = ((r.x + r.w) / cw).round() * cw;
    let mut bottom = ((r.y + r.h) / ch).round() * ch;

    if right - x < min_pct {
        right = x + min_pct;
    }
    if bottom - y < min_pct {
        bottom = y + min_pct;
    }

    x = clamp(x, 0.0, 100.0);
    y = clamp(y, 0.0, 100.0);
    right = clamp(right, 0.0, 100.0);
    bottom = clamp(bottom, 0.0, 100.0);
    if right - x < min_pct {
        x = (right - min_pct).max(0.0);
    }
    if bottom - y < min_pct {
        y = (bottom - min_pct).max(0.0);
    }

    RectPct {
        x,
        y,
        w: right - x,
        h: bottom - y,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitAxis {
    X,
    Y,
}

/// Clamp a split ratio so both halves respect `min_pct`, staying inside the
/// backend's 0.05..0.95 clamp.
pub fn clamp_split_ratio(zone: &RectPct, axis: SplitAxis, ratio: f32, min_pct: f32) -> f32 {
    let extent = match axis {
        SplitAxis::X => zone.w,
        SplitAxis::Y => zone.h,
    };
    if extent <= 0.0 {
        return 0.5;
    }
    let lo = (min_pct / extent).max(0.05);
    let hi = (1.0 - min_pct / extent).min(0.95);
    if lo > hi {
        return 0.5;
    }
    clamp(ratio, lo, hi)
}

/// First grid cell that does not overlap an existing zone (for "+" add).
pub fn first_free_cell(zones: &[ZoneRect], cols: u32, rows: u32, min_pct: f32) -> RectPct {
    let cw = 100.0 / (cols.max(1) as f32);
    let ch = 100.0 / (rows.max(1) as f32);
    for row in 0..rows {
        for col in 0..cols {
            let mut x = col as f32 * cw;
            let mut y = row as f32 * ch;
            let mut w = cw;
            let mut h = ch;
            if w < min_pct {
                w = min_pct;
                x = x.min(100.0 - w);
            }
            if h < min_pct {
                h = min_pct;
                y = y.min(100.0 - h);
            }
            let overlaps = zones
                .iter()
                .any(|z| x < z.right() && x + w > z.x && y < z.bottom() && y + h > z.y);
            if !overlaps {
                return RectPct { x, y, w, h };
            }
        }
    }
    RectPct {
        x: 0.0,
        y: 0.0,
        w: 50.0,
        h: 50.0,
    }
}

/// A fully-formed `ZoneDto` with backend defaults and the given geometry.
/// Starts from `ZoneDto::default()` (which mirrors `Zone::default()`, so
/// `key_delay` and friends match the backend exactly).
pub fn blank_zone(rect: RectPct, label: &str) -> ZoneDto {
    ZoneDto {
        id: 0,
        label: label.to_string(),
        gap: 0,
        x: rect.x,
        y: rect.y,
        w: rect.w,
        h: rect.h,
        ..Default::default()
    }
}

/* ========================= stage geometry ================================ */

/// Letterboxed stage mapping between container pixels and percent coords
/// (`xMidYMid meet` equivalent of the old SVG viewBox).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StageGeometry {
    /// Container-space origin of the stage (pixels).
    pub origin_x: f32,
    pub origin_y: f32,
    /// Stage size in pixels.
    pub width: f32,
    pub height: f32,
    pub work_w: i32,
    pub work_h: i32,
}

impl StageGeometry {
    /// Fit the work-area aspect inside the container, centered.
    pub fn fit(container_w: f32, container_h: f32, work_w: i32, work_h: i32) -> Self {
        let work_w = work_w.max(1);
        let work_h = work_h.max(1);
        let scale = (container_w / work_w as f32).min(container_h / work_h as f32);
        let width = work_w as f32 * scale;
        let height = work_h as f32 * scale;
        Self {
            origin_x: (container_w - width) / 2.0,
            origin_y: (container_h - height) / 2.0,
            width,
            height,
            work_w,
            work_h,
        }
    }

    /// Percent point (0..100) → container pixels.
    pub fn pct_to_px(&self, x: f32, y: f32) -> (f32, f32) {
        (
            self.origin_x + x / 100.0 * self.width,
            self.origin_y + y / 100.0 * self.height,
        )
    }

    /// Container pixels → percent point, clamped to 0..100 (the old
    /// `clientToPct` behaviour outside the stage).
    pub fn px_to_pct(&self, px: f32, py: f32) -> (f32, f32) {
        let x = (px - self.origin_x) / self.width.max(1.0) * 100.0;
        let y = (py - self.origin_y) / self.height.max(1.0) * 100.0;
        (clamp(x, 0.0, 100.0), clamp(y, 0.0, 100.0))
    }

    /// Percent size → pixel size.
    pub fn pct_size(&self, w: f32, h: f32) -> (f32, f32) {
        (w / 100.0 * self.width, h / 100.0 * self.height)
    }

    /// Percent distance corresponding to one pixel along x (for grab
    /// tolerance conversion).
    pub fn pct_per_px_x(&self) -> f32 {
        100.0 / self.width.max(1.0)
    }

    /// Percent distance corresponding to one pixel along y.
    pub fn pct_per_px_y(&self) -> f32 {
        100.0 / self.height.max(1.0)
    }
}

/// Zone rect inset by the tiling gap, in percent space — the preview
/// counterpart of `engine_core::zone_pixels`. Real semantics (gap is in
/// work-area pixels): interior edges inset by `round(gap/2)` px per side
/// (so adjacent zones sit exactly `gap` px apart) and work-area edges by
/// the full `gap` px. Each axis converts with its own work dimension
/// (`inset_pct = inset_px / work_px * 100`), so a non-square work area
/// yields different x/y insets. Width/height clamp at 0 so a large gap on
/// a tiny zone never inverts the rect.
pub fn gap_inset_rect(zone: &ZoneRect, gap_px: i32, work_w: i32, work_h: i32) -> RectPct {
    let gap = gap_px.max(0) as f32;
    let half = (gap / 2.0).round();
    let left_px = if zone.x > 0.0 { half } else { gap };
    let right_px = if zone.x + zone.w < 100.0 { half } else { gap };
    let top_px = if zone.y > 0.0 { half } else { gap };
    let bottom_px = if zone.y + zone.h < 100.0 { half } else { gap };
    let sx = 100.0 / work_w.max(1) as f32;
    let sy = 100.0 / work_h.max(1) as f32;
    let (left, right, top, bottom) = (left_px * sx, right_px * sx, top_px * sy, bottom_px * sy);
    RectPct {
        x: zone.x + left,
        y: zone.y + top,
        w: (zone.w - left - right).max(0.0),
        h: (zone.h - top - bottom).max(0.0),
    }
}

/// Percent step for one keyboard nudge/resize press (Task 3.3).
pub const KEYBOARD_STEP_PCT: f32 = 1.0;

/// Move a zone rect by `(dx, dy)` percent, clamped so the rect stays
/// fully inside the 0..100 stage (size unchanged).
pub fn nudged_rect(rect: RectPct, dx: f32, dy: f32) -> RectPct {
    RectPct {
        x: (rect.x + dx).clamp(0.0, (100.0 - rect.w).max(0.0)),
        y: (rect.y + dy).clamp(0.0, (100.0 - rect.h).max(0.0)),
        w: rect.w,
        h: rect.h,
    }
}

/// Which zone edge a keyboard resize moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeEdge {
    Left,
    Right,
    Top,
    Bottom,
}

/// Resize a zone rect by one keyboard step from one edge, clamped to the
/// stage bounds and the minimum zone size. Semantics (Task 3.3): Left
/// shrinks from the left edge (`x += step`), Right grows from the right
/// edge (`w += step`), Top shrinks from the top edge (`y += step`),
/// Bottom grows from the bottom edge (`h += step`) — i.e. horizontal
/// arrows adjust width (Left smaller, Right larger) and vertical arrows
/// adjust height (Up smaller, Down larger).
pub fn resized_rect(rect: RectPct, edge: ResizeEdge, step: f32, min_w: f32, min_h: f32) -> RectPct {
    match edge {
        ResizeEdge::Left => {
            let right = rect.x + rect.w;
            let x = (rect.x + step).min(right - min_w).max(0.0);
            RectPct {
                x,
                w: right - x,
                ..rect
            }
        }
        ResizeEdge::Right => {
            let max_w = (100.0 - rect.x).max(min_w);
            RectPct {
                w: (rect.w + step).clamp(min_w, max_w),
                ..rect
            }
        }
        ResizeEdge::Top => {
            let bottom = rect.y + rect.h;
            let y = (rect.y + step).min(bottom - min_h).max(0.0);
            RectPct {
                y,
                h: bottom - y,
                ..rect
            }
        }
        ResizeEdge::Bottom => {
            let max_h = (100.0 - rect.y).max(min_h);
            RectPct {
                h: (rect.h + step).clamp(min_h, max_h),
                ..rect
            }
        }
    }
}

/* ============================ hit testing ================================ */

/// What a pointer position resolves to, in priority order: shared divider
/// grips, outer edges, zone bodies, then background.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum HitTarget {
    Background,
    ZoneBody(i32),
    SharedDivider(SharedBoundary),
    OuterEdge(OuterHandle),
}

/// Resolve a percent-space pointer position. `grab_pct_x`/`grab_pct_y` are
/// the grab tolerance in percent units (converted from pixels by the
/// caller via the stage geometry). Handles are checked before bodies;
/// bodies are checked top-most first (later zones win, matching paint
/// order).
pub fn hit_test(
    point: (f32, f32),
    zones: &[ZoneRect],
    shared: &[SharedBoundary],
    outer: &[OuterHandle],
    grab_pct_x: f32,
    grab_pct_y: f32,
) -> HitTarget {
    let (px, py) = point;

    for b in shared {
        match b {
            SharedBoundary::Vertical { at, start, end } => {
                if (px - at).abs() <= grab_pct_x && py >= *start && py <= *end {
                    return HitTarget::SharedDivider(*b);
                }
            }
            SharedBoundary::Horizontal { at, start, end } => {
                if (py - at).abs() <= grab_pct_y && px >= *start && px <= *end {
                    return HitTarget::SharedDivider(*b);
                }
            }
        }
    }

    for h in outer {
        let hit = match h.axis {
            Axis2::V => (px - h.at).abs() <= grab_pct_x && py >= h.start && py <= h.end,
            Axis2::H => (py - h.at).abs() <= grab_pct_y && px >= h.start && px <= h.end,
        };
        if hit {
            return HitTarget::OuterEdge(*h);
        }
    }

    for z in zones.iter().rev() {
        if z.contains(px, py) {
            return HitTarget::ZoneBody(z.id);
        }
    }

    HitTarget::Background
}

#[cfg(test)]
mod tests {
    use super::*;

    fn z(id: i32, x: f32, y: f32, w: f32, h: f32) -> ZoneRect {
        ZoneRect::new(id, x, y, w, h, 0)
    }

    #[test]
    fn snap_percent_snaps_within_tolerance() {
        let points = [25.0, 50.0, 75.0];
        assert_eq!(snap_percent(24.2, &points, 1.5), 25.0);
        assert_eq!(snap_percent(51.0, &points, 1.5), 50.0);
        assert_eq!(snap_percent(74.0, &points, 1.5), 75.0);
        assert_eq!(snap_percent(40.0, &points, 1.5), 40.0);
        assert_eq!(snap_percent(50.0, &points, 0.0), 50.0);
    }

    #[test]
    fn shared_boundaries_detect_vertical_divider() {
        let zones = [z(1, 0.0, 0.0, 50.0, 100.0), z(2, 50.0, 0.0, 50.0, 100.0)];
        let boundaries = find_shared_boundaries(&zones, 1.5);
        assert_eq!(
            boundaries,
            vec![SharedBoundary::Vertical {
                at: 50.0,
                start: 0.0,
                end: 100.0
            }]
        );
    }

    #[test]
    fn shared_boundaries_detect_2x2_grid() {
        let zones = [
            z(1, 0.0, 0.0, 50.0, 50.0),
            z(2, 50.0, 0.0, 50.0, 50.0),
            z(3, 0.0, 50.0, 50.0, 50.0),
            z(4, 50.0, 50.0, 50.0, 50.0),
        ];
        let boundaries = find_shared_boundaries(&zones, 1.5);
        assert!(boundaries.contains(&SharedBoundary::Vertical {
            at: 50.0,
            start: 0.0,
            end: 100.0
        }));
        assert!(boundaries.contains(&SharedBoundary::Horizontal {
            at: 50.0,
            start: 0.0,
            end: 100.0
        }));
    }

    #[test]
    fn shared_boundaries_tolerate_small_gap() {
        let zones = [z(1, 0.0, 0.0, 49.5, 100.0), z(2, 50.0, 0.0, 50.0, 100.0)];
        let boundaries = find_shared_boundaries(&zones, 1.5);
        assert_eq!(boundaries.len(), 1);
        assert_eq!(boundaries[0].position(), 49.5);
    }

    #[test]
    fn shared_boundaries_ignore_outer_edges() {
        let zones = [z(1, 0.0, 0.0, 100.0, 100.0)];
        assert!(find_shared_boundaries(&zones, 1.5).is_empty());
    }

    #[test]
    fn resize_boundary_moves_both_sides() {
        let zones = [z(1, 0.0, 0.0, 50.0, 100.0), z(2, 50.0, 0.0, 50.0, 100.0)];
        let boundary = SharedBoundary::Vertical {
            at: 50.0,
            start: 0.0,
            end: 100.0,
        };
        let result = resize_boundary(&zones, &boundary, 60.0, 15.0, 1.5).expect("result");
        assert_eq!(result.at, 60.0);
        let change = |id: i32| {
            result
                .changes
                .iter()
                .find(|(i, _)| *i == id)
                .map(|(_, r)| *r)
        };
        assert_eq!(
            change(1),
            Some(RectPct {
                x: 0.0,
                y: 0.0,
                w: 60.0,
                h: 100.0
            })
        );
        assert_eq!(
            change(2),
            Some(RectPct {
                x: 60.0,
                y: 0.0,
                w: 40.0,
                h: 100.0
            })
        );
    }

    #[test]
    fn resize_boundary_clamps_to_min_pct() {
        let zones = [z(1, 0.0, 0.0, 50.0, 100.0), z(2, 50.0, 0.0, 50.0, 100.0)];
        let boundary = SharedBoundary::Vertical {
            at: 50.0,
            start: 0.0,
            end: 100.0,
        };
        let high = resize_boundary(&zones, &boundary, 95.0, 15.0, 1.5).expect("result");
        assert_eq!(high.at, 85.0);
        let low = resize_boundary(&zones, &boundary, 5.0, 15.0, 1.5).expect("result");
        assert_eq!(low.at, 15.0);
    }

    #[test]
    fn lone_zone_gets_four_outer_handles() {
        let zones = [z(1, 0.0, 0.0, 100.0, 100.0)];
        let boundaries = find_shared_boundaries(&zones, 1.5);
        let handles = zone_edge_handles(&zones, &boundaries, 1.5);
        assert_eq!(handles.len(), 4);
        let mut kinds: Vec<String> = handles
            .iter()
            .map(|h| {
                format!(
                    "{}:{}",
                    match h.axis {
                        Axis2::V => "v",
                        Axis2::H => "h",
                    },
                    match h.edge {
                        Edge::Low => "low",
                        Edge::High => "high",
                    }
                )
            })
            .collect();
        kinds.sort();
        assert_eq!(kinds, vec!["h:high", "h:low", "v:high", "v:low"]);
        assert!(handles.iter().all(|h| h.zone_id == 1));
    }

    #[test]
    fn shared_edges_excluded_from_outer_handles() {
        let zones = [z(1, 0.0, 0.0, 50.0, 100.0), z(2, 50.0, 0.0, 50.0, 100.0)];
        let boundaries = find_shared_boundaries(&zones, 1.5);
        let handles = zone_edge_handles(&zones, &boundaries, 1.5);
        assert_eq!(handles.len(), 6);
        assert!(!handles
            .iter()
            .any(|h| h.zone_id == 1 && h.axis == Axis2::V && h.at == 50.0));
        assert!(!handles
            .iter()
            .any(|h| h.zone_id == 2 && h.axis == Axis2::V && h.at == 50.0));
        assert!(handles
            .iter()
            .any(|h| h.zone_id == 1 && h.axis == Axis2::V && h.at == 0.0));
        assert!(handles
            .iter()
            .any(|h| h.zone_id == 2 && h.axis == Axis2::V && h.at == 100.0));
    }

    #[test]
    fn resize_zone_edge_cases() {
        let single = z(1, 0.0, 0.0, 100.0, 100.0);
        assert_eq!(
            resize_zone_edge(&single, Axis2::V, Edge::High, 60.0, 15.0, &[], 1.5),
            Some(RectPct {
                x: 0.0,
                y: 0.0,
                w: 60.0,
                h: 100.0
            })
        );
        assert_eq!(
            resize_zone_edge(&single, Axis2::V, Edge::High, 140.0, 15.0, &[], 1.5).map(|r| r.w),
            Some(100.0)
        );
        assert_eq!(
            resize_zone_edge(&single, Axis2::V, Edge::Low, 40.0, 15.0, &[], 1.5),
            Some(RectPct {
                x: 40.0,
                y: 0.0,
                w: 60.0,
                h: 100.0
            })
        );
        // min_pct on every edge
        assert_eq!(
            resize_zone_edge(&single, Axis2::V, Edge::High, 5.0, 15.0, &[], 1.5).map(|r| r.w),
            Some(15.0)
        );
        assert_eq!(
            resize_zone_edge(&single, Axis2::V, Edge::Low, 95.0, 15.0, &[], 1.5)
                .map(|r| (r.x, r.w)),
            Some((85.0, 15.0))
        );
        assert_eq!(
            resize_zone_edge(&single, Axis2::H, Edge::High, 5.0, 15.0, &[], 1.5).map(|r| r.h),
            Some(15.0)
        );
        assert_eq!(
            resize_zone_edge(&single, Axis2::H, Edge::Low, 95.0, 15.0, &[], 1.5)
                .map(|r| (r.y, r.h)),
            Some((85.0, 15.0))
        );
        // snapping
        assert_eq!(
            resize_zone_edge(
                &single,
                Axis2::V,
                Edge::High,
                74.0,
                15.0,
                &[25.0, 50.0, 75.0],
                1.5
            )
            .map(|r| r.w),
            Some(75.0)
        );
    }

    #[test]
    fn move_zone_clamps_to_work_area() {
        let zone = RectPct {
            x: 40.0,
            y: 40.0,
            w: 50.0,
            h: 50.0,
        };
        assert_eq!(
            move_zone(&zone, 30.0, 30.0),
            RectPct {
                x: 50.0,
                y: 50.0,
                w: 50.0,
                h: 50.0
            }
        );
        assert_eq!(
            move_zone(
                &RectPct {
                    x: 10.0,
                    y: 10.0,
                    w: 50.0,
                    h: 50.0
                },
                -30.0,
                -30.0
            ),
            RectPct {
                x: 0.0,
                y: 0.0,
                w: 50.0,
                h: 50.0
            }
        );
    }

    #[test]
    fn snap_rect_to_grid_enforces_minimum() {
        let rect = rect_from_points((9.0, 9.0), (20.0, 20.0));
        let snapped = snap_rect_to_grid(&rect, 12, 8, 15.0);
        assert!((snapped.x - 100.0 / 12.0).abs() < 1e-4);
        assert!((snapped.y - 12.5).abs() < 1e-4);
        assert!(snapped.w >= 15.0);
        assert!(snapped.h >= 15.0);
    }

    #[test]
    fn clamp_split_ratio_cases() {
        let zone = RectPct {
            x: 0.0,
            y: 0.0,
            w: 40.0,
            h: 40.0,
        };
        assert!((clamp_split_ratio(&zone, SplitAxis::X, 0.5, 15.0) - 0.5).abs() < 1e-5);
        assert!((clamp_split_ratio(&zone, SplitAxis::X, 0.01, 15.0) - 0.375).abs() < 1e-5);
        assert!((clamp_split_ratio(&zone, SplitAxis::X, 0.99, 15.0) - 0.625).abs() < 1e-5);

        let wide = RectPct {
            x: 0.0,
            y: 0.0,
            w: 100.0,
            h: 100.0,
        };
        assert_eq!(clamp_split_ratio(&wide, SplitAxis::X, 0.01, 15.0), 0.15);
        assert_eq!(clamp_split_ratio(&wide, SplitAxis::X, 0.99, 15.0), 0.85);
    }

    #[test]
    fn first_free_cell_finds_open_cell() {
        let cell = first_free_cell(&[z(1, 0.0, 0.0, 50.0, 100.0)], 12, 8, 15.0);
        assert!(cell.x >= 50.0);
        assert!(cell.x + cell.w <= 100.0);
    }

    #[test]
    fn blank_zone_matches_backend_defaults() {
        let zone = blank_zone(
            RectPct {
                x: 10.0,
                y: 20.0,
                w: 30.0,
                h: 40.0,
            },
            "New zone",
        );
        assert_eq!(zone.id, 0);
        assert_eq!(zone.label, "New zone");
        assert_eq!((zone.x, zone.y, zone.w, zone.h), (10.0, 20.0, 30.0, 40.0));
        // `Zone::default().key_delay` must round-trip through the DTO default.
        assert_eq!(
            zone.key_delay,
            ZoneDto::from(&crate::config::Zone::default()).key_delay
        );
        assert!(zone.launcher_show_console);
    }

    #[test]
    fn stage_fit_letterboxes_and_roundtrips() {
        // 16:9 stage inside a square container: width-limited? No: height is
        // the constraint for a wide stage in a square box.
        let stage = StageGeometry::fit(1000.0, 1000.0, 1920, 1080);
        assert!((stage.width - 1000.0).abs() < 1e-3);
        assert!((stage.height - 562.5).abs() < 1e-3);
        assert!((stage.origin_y - (1000.0 - 562.5) / 2.0).abs() < 1e-3);

        let (px, py) = stage.pct_to_px(50.0, 50.0);
        assert!((px - 500.0).abs() < 1e-3);
        assert!((py - 500.0).abs() < 1e-3);
        let (x, y) = stage.px_to_pct(px, py);
        assert!((x - 50.0).abs() < 1e-4);
        assert!((y - 50.0).abs() < 1e-4);

        // Outside the stage clamps to the work area.
        let (cx, cy) = stage.px_to_pct(-50.0, 100000.0);
        assert_eq!((cx, cy), (0.0, 100.0));
    }

    #[test]
    fn zone_rect_from_dto_copies_gap() {
        let dto = ZoneDto {
            id: 5,
            gap: 13,
            x: 10.0,
            ..Default::default()
        };
        let rect = ZoneRect::from(&dto);
        assert_eq!(rect.gap, 13);
        assert_eq!(rect.id, 5);
        assert_eq!(rect.x, 10.0);
        // blank_zone (wizard/canvas-created zones) defaults gap to 0.
        let blank = blank_zone(
            RectPct {
                x: 0.0,
                y: 0.0,
                w: 50.0,
                h: 100.0,
            },
            "New",
        );
        assert_eq!(blank.gap, 0);
    }

    /// Task 3.2 regression (#30): gap preview insets must be the real
    /// pixel gap converted per-axis (gap 8px on 1920x1080 → x inset
    /// 4/1920*100 ≈ 0.2083%, y inset 4/1080*100 ≈ 0.3704%), not the old
    /// percent-space `gap/2` (4% on both axes). Work-area edges inset by
    /// the full gap, mirroring `engine_core::zone_pixels`.
    #[test]
    fn gap_inset_rect_converts_pixels_per_axis_and_matches_worker_edges() {
        let approx = |a: f32, b: f32| (a - b).abs() < 1e-4;

        // Interior zone: half-gap (4px) per side, per-axis percent.
        let interior = ZoneRect::new(1, 25.0, 25.0, 50.0, 50.0, 8);
        let r = gap_inset_rect(&interior, 8, 1920, 1080);
        assert!(approx(r.x, 25.0 + 4.0 / 1920.0 * 100.0), "x={}", r.x);
        assert!(approx(r.y, 25.0 + 4.0 / 1080.0 * 100.0), "y={}", r.y);
        assert!(approx(r.w, 50.0 - 8.0 / 1920.0 * 100.0), "w={}", r.w);
        assert!(approx(r.h, 50.0 - 8.0 / 1080.0 * 100.0), "h={}", r.h);
        // Non-square work area: axes differ (old formula gave 4% both).
        assert!((r.x - 25.0 - (r.y - 25.0)).abs() > 0.1);

        // Left-edge zone: full 8px on the left, half (4px) on the right;
        // top/bottom interior here.
        let edge = ZoneRect::new(2, 0.0, 25.0, 50.0, 50.0, 8);
        let r = gap_inset_rect(&edge, 8, 1920, 1080);
        assert!(approx(r.x, 8.0 / 1920.0 * 100.0), "x={}", r.x);
        assert!(approx(r.w, 50.0 - 12.0 / 1920.0 * 100.0), "w={}", r.w);
        assert!(approx(r.y, 25.0 + 4.0 / 1080.0 * 100.0), "y={}", r.y);

        // Gap 0 → rect unchanged.
        let r = gap_inset_rect(&interior, 0, 1920, 1080);
        assert_eq!(
            r,
            RectPct {
                x: 25.0,
                y: 25.0,
                w: 50.0,
                h: 50.0
            }
        );

        // Large gap on a tiny zone/work area clamps at 0, never inverts.
        let tiny = ZoneRect::new(3, 40.0, 40.0, 10.0, 10.0, 20);
        let r = gap_inset_rect(&tiny, 20, 100, 100);
        assert_eq!(r.w, 0.0);
        assert_eq!(r.h, 0.0);
    }

    /// Task 3.3: keyboard nudge/resize math — stage clamps and minimum
    /// zone size are honoured on every edge.
    #[test]
    fn nudged_and_resized_rects_clamp_to_stage_and_min_size() {
        let r = RectPct {
            x: 10.0,
            y: 10.0,
            w: 20.0,
            h: 20.0,
        };
        // Nudge: plain move, then clamped at the stage edges.
        assert_eq!(
            nudged_rect(r, KEYBOARD_STEP_PCT, 0.0),
            RectPct { x: 11.0, ..r }
        );
        assert_eq!(nudged_rect(r, -100.0, 0.0).x, 0.0);
        assert_eq!(nudged_rect(r, 0.0, 100.0).y, 80.0, "y clamps to 100-h");

        // ResizeLeft shrinks from the left edge; ResizeRight grows right.
        assert_eq!(
            resized_rect(r, ResizeEdge::Left, 1.0, 5.0, 5.0),
            RectPct {
                x: 11.0,
                w: 19.0,
                ..r
            }
        );
        assert_eq!(
            resized_rect(r, ResizeEdge::Right, 1.0, 5.0, 5.0),
            RectPct { w: 21.0, ..r }
        );
        // ResizeTop shrinks from the top; ResizeBottom grows downward.
        assert_eq!(
            resized_rect(r, ResizeEdge::Top, 1.0, 5.0, 5.0),
            RectPct {
                y: 11.0,
                h: 19.0,
                ..r
            }
        );
        assert_eq!(
            resized_rect(r, ResizeEdge::Bottom, 1.0, 5.0, 5.0),
            RectPct { h: 21.0, ..r }
        );

        // Minimum size: shrinking stops at min_w/min_h.
        let small = RectPct {
            x: 10.0,
            y: 10.0,
            w: 6.0,
            h: 6.0,
        };
        assert_eq!(resized_rect(small, ResizeEdge::Left, 5.0, 5.0, 5.0).w, 5.0);
        assert_eq!(resized_rect(small, ResizeEdge::Top, 5.0, 5.0, 5.0).h, 5.0);

        // Stage edge: growing stops at 100.
        let at_edge = RectPct {
            x: 90.0,
            y: 90.0,
            w: 10.0,
            h: 10.0,
        };
        assert_eq!(
            resized_rect(at_edge, ResizeEdge::Right, 5.0, 5.0, 5.0).w,
            10.0
        );
        assert_eq!(
            resized_rect(at_edge, ResizeEdge::Bottom, 5.0, 5.0, 5.0).h,
            10.0
        );
    }

    #[test]
    fn stage_fit_preserves_aspect_at_common_resolutions() {
        // 4K, QHD, FHD and a small laptop panel, with the real work area.
        for (w, h) in [
            (3840.0, 2160.0),
            (2560.0, 1440.0),
            (1920.0, 1080.0),
            (1366.0, 768.0),
        ] {
            let stage = StageGeometry::fit(w, h, 1920, 1032);
            let aspect = stage.width / stage.height;
            let expected = 1920.0 / 1032.0;
            assert!(
                (aspect - expected).abs() < 1e-3,
                "{w}x{h}: aspect {aspect} != {expected}"
            );
            assert!(stage.width <= w + 1e-3 && stage.height <= h + 1e-3);
            // The stage's top-left maps back to (0, 0) percent.
            let (x, y) = stage.px_to_pct(stage.origin_x, stage.origin_y);
            assert!(x.abs() < 1e-4 && y.abs() < 1e-4);
            // Pointer outside the stage clamps to the work area.
            let (cx, cy) = stage.px_to_pct(-10.0, h + 10.0);
            assert_eq!(cx, 0.0);
            assert!((cy - 100.0).abs() < 1e-3);
        }
    }

    #[test]
    fn hit_test_priority_handles_before_bodies() {
        let zones = [z(1, 0.0, 0.0, 50.0, 100.0), z(2, 50.0, 0.0, 50.0, 100.0)];
        let shared = find_shared_boundaries(&zones, 1.5);
        let outer = zone_edge_handles(&zones, &shared, 1.5);

        // On the shared divider: shared wins over both bodies.
        assert!(matches!(
            hit_test((50.0, 50.0), &zones, &shared, &outer, 1.0, 1.0),
            HitTarget::SharedDivider(_)
        ));
        // On the perimeter outer edge: outer wins over body.
        assert!(matches!(
            hit_test((0.5, 50.0), &zones, &shared, &outer, 1.0, 1.0),
            HitTarget::OuterEdge(_)
        ));
        // Inside zone 1 away from edges: body.
        assert_eq!(
            hit_test((25.0, 50.0), &zones, &shared, &outer, 1.0, 1.0),
            HitTarget::ZoneBody(1)
        );
        // No zones: background.
        assert_eq!(
            hit_test((50.0, 50.0), &[], &[], &[], 1.0, 1.0),
            HitTarget::Background
        );
    }
}
