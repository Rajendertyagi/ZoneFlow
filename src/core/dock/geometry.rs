//! Pure multi-dock geometry solver, work-area envelope, and atomic reservation validation (Layer 1).

use crate::core::engine_core::Rect;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Minimum remaining effective work-area width (px) preserved for tiling.
pub const MIN_EFFECTIVE_W: i32 = 480;
/// Minimum remaining effective work-area height (px) preserved for tiling.
pub const MIN_EFFECTIVE_H: i32 = 320;

/// Screen edge or target-window edge a dock slot attaches to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DockSide {
    Left,
    #[default]
    Right,
    Top,
    Bottom,
}

/// One active, verified work-area reservation contributed by a docked window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DockReservation {
    pub side: DockSide,
    pub extent_px: i32,
}

/// Slot-attributed work-area reservation used for atomic multi-dock replacement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotDockReservation {
    pub slot_id: String,
    pub side: DockSide,
    pub extent_px: i32,
    pub gap_px: i32,
}

impl SlotDockReservation {
    pub fn as_reservation(&self) -> DockReservation {
        DockReservation {
            side: self.side,
            extent_px: self.extent_px.saturating_add(self.gap_px.max(0)),
        }
    }
}

/// Exact observed edge strip occupied by a live stranded `Quarantined` window.
///
/// Preserved across layout generations (`G`, `G+1`, …) until reconciled or
/// `ConfirmedGoneOrReplaced`, and never silently clamped away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuarantinedExclusion {
    pub slot_id: String,
    pub side: DockSide,
    pub extent_px: i32,
}

impl QuarantinedExclusion {
    pub fn as_reservation(&self) -> DockReservation {
        DockReservation {
            side: self.side,
            extent_px: self.extent_px.max(0),
        }
    }
}

/// Input specification for one dock slot participating in coordinated layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockLayoutRequest {
    pub slot_id: String,
    pub side: DockSide,
    pub requested_px: i32,
    pub min_px: i32,
    pub max_px: i32,
    pub gap_px: i32,
    pub reserve_space: bool,
    pub is_percent: bool,
    pub allow_min_size_expand: bool,
}

/// Solved screen-pixel placement for one dock slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockSlotPlacement {
    pub slot_id: String,
    pub side: DockSide,
    pub rect: Rect,
    pub extent_px: i32,
    pub gap_px: i32,
    pub reserve_space: bool,
}

/// Complete coordinated multi-dock layout solution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DockLayoutSolution {
    pub placements: Vec<DockSlotPlacement>,
    pub reservations: Vec<SlotDockReservation>,
    pub effective_work_area: Rect,
    /// Reserved slots detached (lowest priority / highest `slot_order` first)
    /// when display shrink or quarantined constraints prevent fitting within
    /// `MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`.
    pub detached_for_display_shrink: Vec<String>,
}

/// Validation error when attempting to commit a dock work-area reservation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockReservationError {
    /// Raw monitor work area has non-positive dimensions.
    InvalidWorkArea,
    /// Candidate reservation has non-positive extent.
    InvalidExtent { extent_px: i32 },
    /// Candidate reservation would violate `MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`
    /// instead of fitting cleanly alongside existing reservations.
    ExceedsTilingFloor {
        side: DockSide,
        requested_px: i32,
        max_available_px: i32,
    },
    /// Actual landed dock window geometry has non-positive dimensions.
    InvalidDockRect { dock_rect: Rect },
    /// Actual landed dock window geometry overlaps the resulting effective work area.
    OverlapsEffectiveWorkArea {
        dock_rect: Rect,
        effective_work_area: Rect,
    },
    /// Actual landed dock window geometry does not lie within the intended
    /// monitor edge strip (e.g., off-screen, wrong edge, or another monitor).
    OutsideReservedStrip {
        dock_rect: Rect,
        reserved_strip: Rect,
    },
    /// Duplicate `slot_id` in an atomic reservation set.
    DuplicateSlotId,
    /// Two docked windows in the candidate set overlap each other.
    OverlappingDocks { first: Rect, second: Rect },
}

/// Whether two axis-aligned rectangles have a positive-area intersection.
pub fn rects_overlap(a: Rect, b: Rect) -> bool {
    if a.w <= 0 || a.h <= 0 || b.w <= 0 || b.h <= 0 {
        return false;
    }
    let ax1 = i64::from(a.x);
    let ay1 = i64::from(a.y);
    let ax2 = ax1 + i64::from(a.w);
    let ay2 = ay1 + i64::from(a.h);
    let bx1 = i64::from(b.x);
    let by1 = i64::from(b.y);
    let bx2 = bx1 + i64::from(b.w);
    let by2 = by1 + i64::from(b.h);
    ax1 < bx2 && bx1 < ax2 && ay1 < by2 && by1 < ay2
}

/// Compute the single authoritative effective work area by subtracting active
/// dock reservations from `raw`, enforcing the minimum remaining tiling floor
/// (`MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`, clamped to `raw` if `raw` itself is smaller).
pub fn effective_work_area(raw: Rect, reservations: &[DockReservation]) -> Rect {
    if raw.w <= 0 || raw.h <= 0 || reservations.is_empty() {
        return raw;
    }
    let min_w = MIN_EFFECTIVE_W.min(raw.w);
    let min_h = MIN_EFFECTIVE_H.min(raw.h);
    let mut area = raw;

    for res in reservations {
        let req = res.extent_px.max(0);
        if req == 0 {
            continue;
        }
        match res.side {
            DockSide::Left => {
                let max_inset = (area.w - min_w).max(0);
                let inset = req.min(max_inset);
                area.x += inset;
                area.w -= inset;
            }
            DockSide::Right => {
                let max_inset = (area.w - min_w).max(0);
                let inset = req.min(max_inset);
                area.w -= inset;
            }
            DockSide::Top => {
                let max_inset = (area.h - min_h).max(0);
                let inset = req.min(max_inset);
                area.y += inset;
                area.h -= inset;
            }
            DockSide::Bottom => {
                let max_inset = (area.h - min_h).max(0);
                let inset = req.min(max_inset);
                area.h -= inset;
            }
        }
    }
    area
}

fn edge_sums(reservations: &[DockReservation]) -> (i32, i32, i32, i32) {
    let (mut l, mut r, mut t, mut b) = (0i32, 0i32, 0i32, 0i32);
    for res in reservations {
        let ext = res.extent_px.max(0);
        match res.side {
            DockSide::Left => l = l.saturating_add(ext),
            DockSide::Right => r = r.saturating_add(ext),
            DockSide::Top => t = t.saturating_add(ext),
            DockSide::Bottom => b = b.saturating_add(ext),
        }
    }
    (l, r, t, b)
}

fn quarantined_edge_sums(quarantined: &[QuarantinedExclusion]) -> (i32, i32, i32, i32) {
    let (mut l, mut r, mut t, mut b) = (0i32, 0i32, 0i32, 0i32);
    for q in quarantined {
        let ext = q.extent_px.max(0);
        match q.side {
            DockSide::Left => l = l.saturating_add(ext),
            DockSide::Right => r = r.saturating_add(ext),
            DockSide::Top => t = t.saturating_add(ext),
            DockSide::Bottom => b = b.saturating_add(ext),
        }
    }
    (l, r, t, b)
}

/// Compute the exact **un-clamped** combined work area across `committed`,
/// optional `in_flight` (active relayout generation), and `quarantined`
/// (live stranded windows).
///
/// For each edge, takes `max(committed_edge, in_flight_edge) + quarantined_edge`
/// (assuming `quarantined` slots are disjoint from healthy `committed`/`in_flight`
/// slots). **Never silently clamps away occupied space**: returns
/// `Err(DockReservationError::ExceedsTilingFloor)` if the combined envelope leaves
/// less than `MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`, signaling callers to reject the
/// candidate or defer affected tiling operations until reconciliation.
pub fn combined_work_area(
    raw: Rect,
    committed: &[DockReservation],
    in_flight: Option<&[DockReservation]>,
    quarantined: &[QuarantinedExclusion],
) -> Result<Rect, DockReservationError> {
    if raw.w <= 0 || raw.h <= 0 {
        return Err(DockReservationError::InvalidWorkArea);
    }
    let min_w = MIN_EFFECTIVE_W.min(raw.w);
    let min_h = MIN_EFFECTIVE_H.min(raw.h);

    let (cl, cr, ct, cb) = edge_sums(committed);
    let (fl, fr, ft, fb) = in_flight.map(edge_sums).unwrap_or((0, 0, 0, 0));
    let (ql, qr, qt, qb) = quarantined_edge_sums(quarantined);

    let left = cl.max(fl).saturating_add(ql);
    let right = cr.max(fr).saturating_add(qr);
    let top = ct.max(ft).saturating_add(qt);
    let bottom = cb.max(fb).saturating_add(qb);

    let horiz = left.saturating_add(right);
    let max_horiz = (raw.w - min_w).max(0);
    if horiz > max_horiz {
        let side = if left >= right {
            DockSide::Left
        } else {
            DockSide::Right
        };
        return Err(DockReservationError::ExceedsTilingFloor {
            side,
            requested_px: horiz,
            max_available_px: max_horiz,
        });
    }

    let vert = top.saturating_add(bottom);
    let max_vert = (raw.h - min_h).max(0);
    if vert > max_vert {
        let side = if top >= bottom {
            DockSide::Top
        } else {
            DockSide::Bottom
        };
        return Err(DockReservationError::ExceedsTilingFloor {
            side,
            requested_px: vert,
            max_available_px: max_vert,
        });
    }

    Ok(Rect {
        x: raw.x + left,
        y: raw.y + top,
        w: raw.w - horiz,
        h: raw.h - vert,
    })
}

/// Compute an exact, un-clamped [`QuarantinedExclusion`] from a live window's
/// last observed visible frame (`observed_visible`) against `raw`.
///
/// Returns `None` if `observed_visible` does NOT physically overlap
/// `occupied_strip` inside `raw` (for example, when an initial attach timed out
/// while the window remained at its floating rect), preventing phantom
/// exclusions while `DockOwnershipRegistry` continues protecting the HWND.
///
/// When `observed_visible` overlaps `occupied_strip`, calculates the exact edge
/// depth from `raw`'s edge to the window's inward edge (never bare window
/// width/height alone), so inset or partially landed windows are fully covered.
pub fn quarantined_exclusion_from_observed(
    slot_id: impl Into<String>,
    side: DockSide,
    raw: Rect,
    observed_visible: Rect,
    occupied_strip: Rect,
) -> Option<QuarantinedExclusion> {
    if raw.w <= 0 || raw.h <= 0 || observed_visible.w <= 0 || observed_visible.h <= 0 {
        return None;
    }
    if !rects_overlap(observed_visible, raw) || !rects_overlap(observed_visible, occupied_strip) {
        return None;
    }
    let raw_right = raw.x.saturating_add(raw.w);
    let raw_bottom = raw.y.saturating_add(raw.h);
    let obs_right = observed_visible.x.saturating_add(observed_visible.w);
    let obs_bottom = observed_visible.y.saturating_add(observed_visible.h);

    let extent_px = match side {
        DockSide::Left => obs_right.saturating_sub(raw.x).clamp(0, raw.w),
        DockSide::Right => raw_right.saturating_sub(observed_visible.x).clamp(0, raw.w),
        DockSide::Top => obs_bottom.saturating_sub(raw.y).clamp(0, raw.h),
        DockSide::Bottom => raw_bottom
            .saturating_sub(observed_visible.y)
            .clamp(0, raw.h),
    };
    if extent_px <= 0 {
        return None;
    }
    Some(QuarantinedExclusion {
        slot_id: slot_id.into(),
        side,
        extent_px,
    })
}

fn slot_edge_sums_excluding(
    reservations: &[SlotDockReservation],
    excluded_slots: &HashSet<&str>,
) -> (i32, i32, i32, i32) {
    let (mut l, mut r, mut t, mut b) = (0i32, 0i32, 0i32, 0i32);
    for res in reservations {
        if excluded_slots.contains(res.slot_id.as_str()) {
            continue;
        }
        let ext = res.extent_px.max(0).saturating_add(res.gap_px.max(0));
        match res.side {
            DockSide::Left => l = l.saturating_add(ext),
            DockSide::Right => r = r.saturating_add(ext),
            DockSide::Top => t = t.saturating_add(ext),
            DockSide::Bottom => b = b.saturating_add(ext),
        }
    }
    (l, r, t, b)
}

/// Compute the exact **un-clamped** combined work area across slot-attributed
/// `committed` reservations, ALL active/unresolved `in_flight_generations`, and
/// live `quarantined` exclusions.
///
/// - Deduplicates by `slot_id`: any slot present in `quarantined` is accounted
///   for solely by its observed [`QuarantinedExclusion`] (never double-counted
///   with its committed or in-flight entry).
/// - Preserves unresolved geometry across generations: takes the per-edge max
///   across `committed` and every generation in `in_flight_generations`, then
///   adds the quarantined edge exclusions.
/// - Never silently clamps away occupied space: returns
///   `Err(DockReservationError::ExceedsTilingFloor)` when the combined envelope
///   leaves less than `MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`.
pub fn combined_work_area_slots(
    raw: Rect,
    committed: &[SlotDockReservation],
    in_flight_generations: &[&[SlotDockReservation]],
    quarantined: &[QuarantinedExclusion],
) -> Result<Rect, DockReservationError> {
    if raw.w <= 0 || raw.h <= 0 {
        return Err(DockReservationError::InvalidWorkArea);
    }
    let min_w = MIN_EFFECTIVE_W.min(raw.w);
    let min_h = MIN_EFFECTIVE_H.min(raw.h);

    let quar_ids: HashSet<&str> = quarantined.iter().map(|q| q.slot_id.as_str()).collect();
    let (mut max_l, mut max_r, mut max_t, mut max_b) =
        slot_edge_sums_excluding(committed, &quar_ids);
    for gen_res in in_flight_generations {
        let (fl, fr, ft, fb) = slot_edge_sums_excluding(gen_res, &quar_ids);
        max_l = max_l.max(fl);
        max_r = max_r.max(fr);
        max_t = max_t.max(ft);
        max_b = max_b.max(fb);
    }
    let (ql, qr, qt, qb) = quarantined_edge_sums(quarantined);

    let left = max_l.saturating_add(ql);
    let right = max_r.saturating_add(qr);
    let top = max_t.saturating_add(qt);
    let bottom = max_b.saturating_add(qb);

    let horiz = left.saturating_add(right);
    let max_horiz = (raw.w - min_w).max(0);
    if horiz > max_horiz {
        let side = if left >= right {
            DockSide::Left
        } else {
            DockSide::Right
        };
        return Err(DockReservationError::ExceedsTilingFloor {
            side,
            requested_px: horiz,
            max_available_px: max_horiz,
        });
    }

    let vert = top.saturating_add(bottom);
    let max_vert = (raw.h - min_h).max(0);
    if vert > max_vert {
        let side = if top >= bottom {
            DockSide::Top
        } else {
            DockSide::Bottom
        };
        return Err(DockReservationError::ExceedsTilingFloor {
            side,
            requested_px: vert,
            max_available_px: max_vert,
        });
    }

    Ok(Rect {
        x: raw.x + left,
        y: raw.y + top,
        w: raw.w - horiz,
        h: raw.h - vert,
    })
}

/// Validate a candidate [`DockReservation`] against the raw work area,
/// existing reservations, and the window's actual landed visible rect before
/// committing it to the active reservation list.
pub fn validate_dock_reservation(
    raw: Rect,
    existing: &[DockReservation],
    candidate: DockReservation,
    actual_dock_rect: Rect,
) -> Result<Rect, DockReservationError> {
    if raw.w <= 0 || raw.h <= 0 {
        return Err(DockReservationError::InvalidWorkArea);
    }
    if candidate.extent_px <= 0 {
        return Err(DockReservationError::InvalidExtent {
            extent_px: candidate.extent_px,
        });
    }
    let min_w = MIN_EFFECTIVE_W.min(raw.w);
    let min_h = MIN_EFFECTIVE_H.min(raw.h);
    let current = effective_work_area(raw, existing);
    let max_available_px = match candidate.side {
        DockSide::Left | DockSide::Right => (current.w - min_w).max(0),
        DockSide::Top | DockSide::Bottom => (current.h - min_h).max(0),
    };
    if candidate.extent_px > max_available_px {
        return Err(DockReservationError::ExceedsTilingFloor {
            side: candidate.side,
            requested_px: candidate.extent_px,
            max_available_px,
        });
    }
    let (reserved_strip, next) = match candidate.side {
        DockSide::Left => (
            Rect {
                x: current.x,
                y: current.y,
                w: candidate.extent_px,
                h: current.h,
            },
            Rect {
                x: current.x + candidate.extent_px,
                y: current.y,
                w: current.w - candidate.extent_px,
                h: current.h,
            },
        ),
        DockSide::Right => (
            Rect {
                x: current.x + current.w - candidate.extent_px,
                y: current.y,
                w: candidate.extent_px,
                h: current.h,
            },
            Rect {
                x: current.x,
                y: current.y,
                w: current.w - candidate.extent_px,
                h: current.h,
            },
        ),
        DockSide::Top => (
            Rect {
                x: current.x,
                y: current.y,
                w: current.w,
                h: candidate.extent_px,
            },
            Rect {
                x: current.x,
                y: current.y + candidate.extent_px,
                w: current.w,
                h: current.h - candidate.extent_px,
            },
        ),
        DockSide::Bottom => (
            Rect {
                x: current.x,
                y: current.y + current.h - candidate.extent_px,
                w: current.w,
                h: candidate.extent_px,
            },
            Rect {
                x: current.x,
                y: current.y,
                w: current.w,
                h: current.h - candidate.extent_px,
            },
        ),
    };
    if actual_dock_rect.w <= 0 || actual_dock_rect.h <= 0 {
        return Err(DockReservationError::InvalidDockRect {
            dock_rect: actual_dock_rect,
        });
    }
    if rects_overlap(actual_dock_rect, next) {
        return Err(DockReservationError::OverlapsEffectiveWorkArea {
            dock_rect: actual_dock_rect,
            effective_work_area: next,
        });
    }
    if !rect_contained_in(actual_dock_rect, reserved_strip, 1) {
        return Err(DockReservationError::OutsideReservedStrip {
            dock_rect: actual_dock_rect,
            reserved_strip,
        });
    }
    Ok(next)
}

/// Atomically validate a complete candidate reservation set alongside any
/// active `quarantined` exclusions before swapping `committed_reservations`.
///
/// Checks:
/// - `raw` has positive dimensions
/// - No duplicate `slot_id`
/// - Every `extent_px > 0` and every landed `dock_rect` has positive dimensions
/// - Resulting `combined_work_area(raw, reservations, None, quarantined)` meets `480×320`
/// - No two landed dock rects overlap each other
/// - No landed dock rect overlaps the resulting effective work area
/// - Every landed dock rect lies within its edge strip (allowing ±1 px DWM rounding)
pub fn validate_dock_reservation_set(
    raw: Rect,
    entries: &[(SlotDockReservation, Rect)],
    quarantined: &[QuarantinedExclusion],
) -> Result<Rect, DockReservationError> {
    if raw.w <= 0 || raw.h <= 0 {
        return Err(DockReservationError::InvalidWorkArea);
    }
    let mut seen = HashSet::with_capacity(entries.len());
    let mut raw_res = Vec::with_capacity(entries.len());
    for (res, rect) in entries {
        if !seen.insert(res.slot_id.as_str()) {
            return Err(DockReservationError::DuplicateSlotId);
        }
        if res.extent_px <= 0 {
            return Err(DockReservationError::InvalidExtent {
                extent_px: res.extent_px,
            });
        }
        if rect.w <= 0 || rect.h <= 0 {
            return Err(DockReservationError::InvalidDockRect { dock_rect: *rect });
        }
        raw_res.push(res.as_reservation());
    }

    let next_area = combined_work_area(raw, &raw_res, None, quarantined)?;

    for i in 0..entries.len() {
        let (_, r_i) = entries[i];
        if rects_overlap(r_i, next_area) {
            return Err(DockReservationError::OverlapsEffectiveWorkArea {
                dock_rect: r_i,
                effective_work_area: next_area,
            });
        }
        for (_, r_j) in entries.iter().skip(i + 1) {
            if rects_overlap(r_i, *r_j) {
                return Err(DockReservationError::OverlappingDocks {
                    first: r_i,
                    second: *r_j,
                });
            }
        }
    }

    let (ql, qr, qt, qb) = quarantined_edge_sums(quarantined);
    let mut top_off = qt;
    let mut bot_off = qb;
    let mut left_off = ql;
    let mut right_off = qr;

    // Horizontal-first pass (`Top`/`Bottom`) to establish corner bounds.
    let mut strips: Vec<Option<Rect>> = vec![None; entries.len()];
    for (idx, (res, _)) in entries.iter().enumerate() {
        let step = res.extent_px.saturating_add(res.gap_px.max(0));
        match res.side {
            DockSide::Top => {
                strips[idx] = Some(Rect {
                    x: raw.x,
                    y: raw.y + top_off,
                    w: raw.w,
                    h: res.extent_px,
                });
                top_off = top_off.saturating_add(step);
            }
            DockSide::Bottom => {
                let y = raw.y + raw.h - bot_off - res.extent_px;
                strips[idx] = Some(Rect {
                    x: raw.x,
                    y,
                    w: raw.w,
                    h: res.extent_px,
                });
                bot_off = bot_off.saturating_add(step);
            }
            DockSide::Left | DockSide::Right => {}
        }
    }
    let vert_y = raw.y + top_off;
    let vert_h = (raw.h - top_off - bot_off).max(0);
    for (idx, (res, _)) in entries.iter().enumerate() {
        let step = res.extent_px.saturating_add(res.gap_px.max(0));
        match res.side {
            DockSide::Left => {
                strips[idx] = Some(Rect {
                    x: raw.x + left_off,
                    y: vert_y,
                    w: res.extent_px,
                    h: vert_h,
                });
                left_off = left_off.saturating_add(step);
            }
            DockSide::Right => {
                let x = raw.x + raw.w - right_off - res.extent_px;
                strips[idx] = Some(Rect {
                    x,
                    y: vert_y,
                    w: res.extent_px,
                    h: vert_h,
                });
                right_off = right_off.saturating_add(step);
            }
            DockSide::Top | DockSide::Bottom => {}
        }
    }

    for (idx, (_, dock_rect)) in entries.iter().enumerate() {
        if let Some(strip) = strips[idx] {
            if !rect_contained_in(*dock_rect, strip, 1) {
                return Err(DockReservationError::OutsideReservedStrip {
                    dock_rect: *dock_rect,
                    reserved_strip: strip,
                });
            }
        }
    }

    Ok(next_area)
}

/// Deterministic coordinated multi-dock geometry solver.
///
/// Rules:
/// - Immutable `quarantined` exclusions are subtracted first and never clamped.
/// - Reserved docks (`reserve_space == true`) claim outermost strips first:
///   horizontal-first corners (`Top`/`Bottom` full width; `Left`/`Right` clamped
///   between `Top` and `Bottom`), stacking inward by request order with `gap_px`.
/// - If reserved docks exceed `MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`, shrinks
///   percentage docks proportionally first, clamps pixel docks to `min_px`, and
///   finally detaches lowest-priority (highest index) reserved dock(s) cleanly
///   into `detached_for_display_shrink`.
/// - Non-reserved docks (`reserve_space == false`) are placed inward of reserved
///   strips on the same edge and obey horizontal-first corner clamping across all
///   active `Top`/`Bottom` docks (zero dock-on-dock overlap; zero work-area shrink).
pub fn solve_dock_layout(
    raw: Rect,
    requests: &[DockLayoutRequest],
    quarantined: &[QuarantinedExclusion],
) -> Result<DockLayoutSolution, DockReservationError> {
    if raw.w <= 0 || raw.h <= 0 {
        return Err(DockReservationError::InvalidWorkArea);
    }
    // Verify quarantined exclusions alone don't already violate the tiling floor.
    let base_area = combined_work_area(raw, &[], None, quarantined)?;
    let min_w = MIN_EFFECTIVE_W.min(raw.w);
    let min_h = MIN_EFFECTIVE_H.min(raw.h);
    let avail_w = (base_area.w - min_w).max(0);
    let avail_h = (base_area.h - min_h).max(0);

    // Working copy of reserved requests with mutable resolved pixel sizes.
    #[derive(Clone)]
    struct WorkReq {
        req: DockLayoutRequest,
        px: i32,
        detached: bool,
    }

    let mut reserved: Vec<WorkReq> = requests
        .iter()
        .filter(|r| r.reserve_space)
        .map(|r| {
            let min_p = r.min_px.max(1);
            let max_p = r.max_px.max(min_p);
            let px = r.requested_px.clamp(min_p, max_p);
            WorkReq {
                req: r.clone(),
                px,
                detached: false,
            }
        })
        .collect();

    // Helper to fit one axis (horizontal: Left/Right, or vertical: Top/Bottom)
    // within `budget` pixels:
    // 1. Shrink percentage docks proportionally down to `min_px`.
    // 2. Clamp pixel docks down to `min_px`.
    // 3. Detach lowest-priority (last in order) reserved docks on that axis.
    let fit_axis = |items: &mut [WorkReq], is_horiz: bool, budget: i32| {
        let on_axis = |s: DockSide| {
            if is_horiz {
                matches!(s, DockSide::Left | DockSide::Right)
            } else {
                matches!(s, DockSide::Top | DockSide::Bottom)
            }
        };
        let axis_total = |items: &[WorkReq]| -> i32 {
            items
                .iter()
                .filter(|w| !w.detached && on_axis(w.req.side))
                .map(|w| w.px.saturating_add(w.req.gap_px.max(0)))
                .sum()
        };

        if axis_total(items) <= budget {
            return;
        }

        // Step 1: Shrink percentage docks proportionally down to their min_px.
        let excess = axis_total(items) - budget;
        let pct_slack: i32 = items
            .iter()
            .filter(|w| !w.detached && on_axis(w.req.side) && w.req.is_percent)
            .map(|w| (w.px - w.req.min_px.max(1)).max(0))
            .sum();
        if pct_slack > 0 {
            let reduce = excess.min(pct_slack);
            let mut remaining = reduce;
            for w in items
                .iter_mut()
                .filter(|w| !w.detached && on_axis(w.req.side) && w.req.is_percent)
            {
                let slack = (w.px - w.req.min_px.max(1)).max(0);
                if slack == 0 || remaining <= 0 {
                    continue;
                }
                let cut = ((i64::from(slack) * i64::from(reduce) + i64::from(pct_slack) - 1)
                    / i64::from(pct_slack)) as i32;
                let cut = cut.min(slack).min(remaining);
                w.px -= cut;
                remaining -= cut;
            }
        }

        if axis_total(items) <= budget {
            return;
        }

        // Step 2: Clamp pixel docks down to min_px (from lowest priority upward).
        let mut over = axis_total(items) - budget;
        if over > 0 {
            for w in items.iter_mut().rev() {
                if over <= 0 {
                    break;
                }
                if w.detached || !on_axis(w.req.side) {
                    continue;
                }
                let slack = (w.px - w.req.min_px.max(1)).max(0);
                let cut = slack.min(over);
                w.px -= cut;
                over -= cut;
            }
        }

        // Step 3: Detach lowest-priority reserved docks until within budget.
        let mut excess = axis_total(items) - budget;
        if excess > 0 {
            for w in items.iter_mut().rev() {
                if excess <= 0 {
                    break;
                }
                if !w.detached && on_axis(w.req.side) {
                    w.detached = true;
                    excess -= w.px.saturating_add(w.req.gap_px.max(0));
                }
            }
        }
    };

    fit_axis(&mut reserved, true, avail_w);
    fit_axis(&mut reserved, false, avail_h);

    let detached_for_display_shrink: Vec<String> = reserved
        .iter()
        .filter(|w| w.detached)
        .map(|w| w.req.slot_id.clone())
        .collect();

    let (ql, qr, qt, qb) = quarantined_edge_sums(quarantined);
    let mut top_off = qt;
    let mut bot_off = qb;
    let mut left_off = ql;
    let mut right_off = qr;

    let mut placements = Vec::with_capacity(requests.len());
    let mut reservations = Vec::with_capacity(reserved.len());

    // 1. Place reserved Top/Bottom first (full width of `raw`).
    for w in reserved.iter().filter(|w| !w.detached) {
        let gap = w.req.gap_px.max(0);
        let step = w.px.saturating_add(gap);
        match w.req.side {
            DockSide::Top => {
                let rect = Rect {
                    x: raw.x,
                    y: raw.y + top_off,
                    w: raw.w,
                    h: w.px,
                };
                top_off = top_off.saturating_add(step);
                placements.push(DockSlotPlacement {
                    slot_id: w.req.slot_id.clone(),
                    side: DockSide::Top,
                    rect,
                    extent_px: w.px,
                    gap_px: gap,
                    reserve_space: true,
                });
                reservations.push(SlotDockReservation {
                    slot_id: w.req.slot_id.clone(),
                    side: DockSide::Top,
                    extent_px: w.px,
                    gap_px: gap,
                });
            }
            DockSide::Bottom => {
                let y = raw.y + raw.h - bot_off - w.px;
                let rect = Rect {
                    x: raw.x,
                    y,
                    w: raw.w,
                    h: w.px,
                };
                bot_off = bot_off.saturating_add(step);
                placements.push(DockSlotPlacement {
                    slot_id: w.req.slot_id.clone(),
                    side: DockSide::Bottom,
                    rect,
                    extent_px: w.px,
                    gap_px: gap,
                    reserve_space: true,
                });
                reservations.push(SlotDockReservation {
                    slot_id: w.req.slot_id.clone(),
                    side: DockSide::Bottom,
                    extent_px: w.px,
                    gap_px: gap,
                });
            }
            DockSide::Left | DockSide::Right => {}
        }
    }

    // 2. Place reserved Left/Right clamped vertically between reserved Top/Bottom.
    //    Reserved docks never get crushed by non-reserved overlay docks.
    let res_vert_y = raw.y + top_off;
    let res_vert_h = (raw.h - top_off - bot_off).max(1);
    for w in reserved.iter().filter(|w| !w.detached) {
        let gap = w.req.gap_px.max(0);
        let step = w.px.saturating_add(gap);
        match w.req.side {
            DockSide::Left => {
                let rect = Rect {
                    x: raw.x + left_off,
                    y: res_vert_y,
                    w: w.px,
                    h: res_vert_h,
                };
                left_off = left_off.saturating_add(step);
                placements.push(DockSlotPlacement {
                    slot_id: w.req.slot_id.clone(),
                    side: DockSide::Left,
                    rect,
                    extent_px: w.px,
                    gap_px: gap,
                    reserve_space: true,
                });
                reservations.push(SlotDockReservation {
                    slot_id: w.req.slot_id.clone(),
                    side: DockSide::Left,
                    extent_px: w.px,
                    gap_px: gap,
                });
            }
            DockSide::Right => {
                let x = raw.x + raw.w - right_off - w.px;
                let rect = Rect {
                    x,
                    y: res_vert_y,
                    w: w.px,
                    h: res_vert_h,
                };
                right_off = right_off.saturating_add(step);
                placements.push(DockSlotPlacement {
                    slot_id: w.req.slot_id.clone(),
                    side: DockSide::Right,
                    rect,
                    extent_px: w.px,
                    gap_px: gap,
                    reserve_space: true,
                });
                reservations.push(SlotDockReservation {
                    slot_id: w.req.slot_id.clone(),
                    side: DockSide::Right,
                    extent_px: w.px,
                    gap_px: gap,
                });
            }
            DockSide::Top | DockSide::Bottom => {}
        }
    }

    // 3. Place non-reserved docks strictly inside the interior rectangle
    //    `[raw.x + left_off .. raw.x + raw.w - right_off]` ×
    //    `[raw.y + top_off .. raw.y + raw.h - bot_off]` (horizontal-first for
    //    Top/Bottom, then Left/Right between them). Skip if remaining span is 0
    //    so a non-reserved dock can NEVER overlap another dock or go off-screen.
    let inner_x = raw.x + left_off;
    let inner_w = (raw.w - left_off - right_off).max(0);
    let mut ov_top_off = top_off;
    let mut ov_bot_off = bot_off;
    for r in requests.iter().filter(|r| !r.reserve_space) {
        let min_p = r.min_px.max(1);
        let max_p = r.max_px.max(min_p);
        let px = r.requested_px.clamp(min_p, max_p);
        let gap = r.gap_px.max(0);
        match r.side {
            DockSide::Top => {
                let avail = (raw.h - ov_top_off - ov_bot_off).max(0);
                if avail <= 0 || inner_w <= 0 {
                    continue;
                }
                let h = px.min(avail);
                let rect = Rect {
                    x: inner_x,
                    y: raw.y + ov_top_off,
                    w: inner_w,
                    h,
                };
                ov_top_off = ov_top_off.saturating_add(h).saturating_add(gap);
                placements.push(DockSlotPlacement {
                    slot_id: r.slot_id.clone(),
                    side: DockSide::Top,
                    rect,
                    extent_px: h,
                    gap_px: gap,
                    reserve_space: false,
                });
            }
            DockSide::Bottom => {
                let avail = (raw.h - ov_top_off - ov_bot_off).max(0);
                if avail <= 0 || inner_w <= 0 {
                    continue;
                }
                let h = px.min(avail);
                let y = raw.y + raw.h - ov_bot_off - h;
                let rect = Rect {
                    x: inner_x,
                    y,
                    w: inner_w,
                    h,
                };
                ov_bot_off = ov_bot_off.saturating_add(h).saturating_add(gap);
                placements.push(DockSlotPlacement {
                    slot_id: r.slot_id.clone(),
                    side: DockSide::Bottom,
                    rect,
                    extent_px: h,
                    gap_px: gap,
                    reserve_space: false,
                });
            }
            DockSide::Left | DockSide::Right => {}
        }
    }

    let ov_vert_y = raw.y + ov_top_off;
    let ov_vert_h = (raw.h - ov_top_off - ov_bot_off).max(0);
    let mut ov_left_off = left_off;
    let mut ov_right_off = right_off;
    for r in requests.iter().filter(|r| !r.reserve_space) {
        let min_p = r.min_px.max(1);
        let max_p = r.max_px.max(min_p);
        let px = r.requested_px.clamp(min_p, max_p);
        let gap = r.gap_px.max(0);
        match r.side {
            DockSide::Left => {
                let avail = (raw.w - ov_left_off - ov_right_off).max(0);
                if avail <= 0 || ov_vert_h <= 0 {
                    continue;
                }
                let w = px.min(avail);
                let rect = Rect {
                    x: raw.x + ov_left_off,
                    y: ov_vert_y,
                    w,
                    h: ov_vert_h,
                };
                ov_left_off = ov_left_off.saturating_add(w).saturating_add(gap);
                placements.push(DockSlotPlacement {
                    slot_id: r.slot_id.clone(),
                    side: DockSide::Left,
                    rect,
                    extent_px: w,
                    gap_px: gap,
                    reserve_space: false,
                });
            }
            DockSide::Right => {
                let avail = (raw.w - ov_left_off - ov_right_off).max(0);
                if avail <= 0 || ov_vert_h <= 0 {
                    continue;
                }
                let w = px.min(avail);
                let x = raw.x + raw.w - ov_right_off - w;
                let rect = Rect {
                    x,
                    y: ov_vert_y,
                    w,
                    h: ov_vert_h,
                };
                ov_right_off = ov_right_off.saturating_add(w).saturating_add(gap);
                placements.push(DockSlotPlacement {
                    slot_id: r.slot_id.clone(),
                    side: DockSide::Right,
                    rect,
                    extent_px: w,
                    gap_px: gap,
                    reserve_space: false,
                });
            }
            DockSide::Top | DockSide::Bottom => {}
        }
    }
    let raw_res: Vec<DockReservation> = reservations.iter().map(|r| r.as_reservation()).collect();
    let eff = combined_work_area(raw, &raw_res, None, quarantined)?;

    Ok(DockLayoutSolution {
        placements,
        reservations,
        effective_work_area: eff,
        detached_for_display_shrink,
    })
}

/// Whether `inner` lies completely inside `outer` within `±tol_px` on each edge.
pub fn rect_contained_in(inner: Rect, outer: Rect, tol_px: i32) -> bool {
    if inner.w <= 0 || inner.h <= 0 || outer.w <= 0 || outer.h <= 0 {
        return false;
    }
    let tol = i64::from(tol_px.max(0));
    let ix1 = i64::from(inner.x);
    let iy1 = i64::from(inner.y);
    let ix2 = ix1 + i64::from(inner.w);
    let iy2 = iy1 + i64::from(inner.h);
    let ox1 = i64::from(outer.x);
    let oy1 = i64::from(outer.y);
    let ox2 = ox1 + i64::from(outer.w);
    let oy2 = oy1 + i64::from(outer.h);
    ix1 >= ox1 - tol && iy1 >= oy1 - tol && ix2 <= ox2 + tol && iy2 <= oy2 + tol
}

/// Whether `actual` matches `expected` within `±tol_px` on every edge.
pub fn rect_within_tolerance(actual: Rect, expected: Rect, tol_px: i32) -> bool {
    let tol = i64::from(tol_px.max(0));
    let ax = i64::from(actual.x);
    let ay = i64::from(actual.y);
    let ar = ax + i64::from(actual.w);
    let ab = ay + i64::from(actual.h);
    let ex = i64::from(expected.x);
    let ey = i64::from(expected.y);
    let er = ex + i64::from(expected.w);
    let eb = ey + i64::from(expected.h);
    (ax - ex).abs() <= tol
        && (ay - ey).abs() <= tol
        && (ar - er).abs() <= tol
        && (ab - eb).abs() <= tol
}
