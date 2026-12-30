//! Pure generic relative-docking geometry solver, Make-Room partitioner, and inverse
//! geometry helpers (Layer 1).
//!
//! Zero Win32 calls, zero `unsafe`, zero I/O. All coordinates are signed physical
//! virtual-screen pixels (`i32`, right/bottom exclusive) with widened `i64` arithmetic.

use super::geometry::{rect_within_tolerance, DockSide};
use crate::core::config::{
    DockLength, DockOffset, EdgeAlignment, EdgeRelation, EdgeSpan, MakeRoomSplitPrecedence,
    MonitorSelector, PointFraction, RelativeDestination, RelativeGeometry, DESKTOP_COORD_MAX,
    DESKTOP_COORD_MIN, MAX_RELATIVE_EXTENT_PX, MIN_TARGET_HEIGHT_FLOOR_PX,
    MIN_TARGET_WIDTH_FLOOR_PX,
};
use crate::core::engine_core::Rect;
use std::fmt;

/// Pure Layer-1 monitor snapshot (populated by `platform::win32::monitors` or tests).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorInfo {
    /// Session-scoped display device name (`MONITORINFOEXW::szDevice`, e.g. `\\.\DISPLAY1`).
    pub display_name: String,
    /// Full physical monitor rectangle.
    pub monitor_rect: Rect,
    /// Physical work area (excludes taskbar / shell AppBars).
    pub work_area: Rect,
    /// True iff `MONITORINFOF_PRIMARY` is set.
    pub is_primary: bool,
}

/// An already-occupied managed region in the single authoritative shared occupancy view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OccupiedRegion {
    pub owner_id: String,
    pub rect: Rect,
    /// True only if the occupying companion explicitly permits overlap.
    /// Stage 1 `ScreenEdge` reservations/exclusions always set `allow_overlap: false`.
    pub allow_overlap: bool,
}

/// Injectable environment for pure relative-layout solving.
#[derive(Clone, Debug, Default)]
pub struct RelativeSolveEnv {
    pub monitors: Vec<MonitorInfo>,
    /// Stage 1 effective primary work area (with committed + in-flight + quarantined
    /// `ScreenEdge` exclusions subtracted). Applied **only** to `is_primary` monitors.
    pub primary_effective_work_area: Option<Rect>,
    /// Occupied managed regions across `ScreenEdge` and other relative groups.
    pub occupied_regions: Vec<OccupiedRegion>,
}

/// Anchor kind passed to the single-slot relative solver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedAnchorKind {
    AppObserve {
        anchor_id: String,
        anchor_rect: Rect,
    },
    Monitor {
        selector: MonitorSelector,
        /// Bound monitor display name for `MonitorSelector::OnAttach`.
        on_attach_display_name: Option<String>,
    },
}

/// Input specification for solving one non-`MakeRoom` relative slot (`Observe` or `Monitor`).
#[derive(Clone, Debug, PartialEq)]
pub struct RelativeSlotInput {
    pub slot_id: String,
    pub anchor: ResolvedAnchorKind,
    pub geometry: RelativeGeometry,
    pub destination: RelativeDestination,
    pub min_width_px: i32,
    pub min_height_px: i32,
}

/// Solved placement for one relative dock slot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelativeSlotSolution {
    pub slot_id: String,
    pub rect: Rect,
    pub monitor_display_name: String,
    pub allow_overlap: bool,
}

/// One companion participating in a `MakeRoom` group partition.
#[derive(Clone, Debug, PartialEq)]
pub struct MakeRoomCompanionInput {
    pub slot_id: String,
    pub geometry: RelativeGeometry,
    pub destination: RelativeDestination,
    pub min_width_px: i32,
    pub min_height_px: i32,
}

/// Input specification for solving a shared `MakeRoom` anchor group.
#[derive(Clone, Debug, PartialEq)]
pub struct MakeRoomGroupInput {
    pub anchor_id: String,
    /// Latest user-accepted outer bounds of the target window (NEVER an already-shrunk interior).
    pub accepted_envelope: Rect,
    pub split_precedence: MakeRoomSplitPrecedence,
    pub min_target_width_px: i32,
    pub min_target_height_px: i32,
    /// Companions in configured slot order.
    pub companions: Vec<MakeRoomCompanionInput>,
}

/// Solved disjoint partition for a `MakeRoom` anchor group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MakeRoomGroupSolution {
    pub anchor_id: String,
    pub target_interior: Rect,
    pub companions: Vec<RelativeSlotSolution>,
    pub monitor_display_name: String,
}

/// Explicit solver rejection error (never silently clamps, flips, or enables overlap).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelativeSolveError {
    InvalidParameter(String),
    MonitorUnavailable(String),
    NoSpace(String),
    OverlapWithAnchor {
        slot_id: String,
    },
    Collision {
        slot_id: String,
        with_owner_id: String,
    },
    ArithmeticOverflow,
}

impl fmt::Display for RelativeSolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidParameter(msg) => write!(f, "invalid relative parameter: {msg}"),
            Self::MonitorUnavailable(msg) => write!(f, "monitor unavailable: {msg}"),
            Self::NoSpace(msg) => write!(f, "no space: {msg}"),
            Self::OverlapWithAnchor { slot_id } => {
                write!(
                    f,
                    "slot '{slot_id}' overlaps App anchor while allow_overlap is false"
                )
            }
            Self::Collision {
                slot_id,
                with_owner_id,
            } => write!(f, "slot '{slot_id}' collides with '{with_owner_id}'"),
            Self::ArithmeticOverflow => write!(f, "integer coordinate overflow"),
        }
    }
}

impl std::error::Error for RelativeSolveError {}

/// Explicit rejection when inverting an observed live rect back into `RelativeGeometry`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelativeInvertError {
    InvalidObservedRect,
    MisalignedWithEdge(String),
    OverlapWithAnchor,
    OutsideDestination(String),
    NotRepresentable(String),
}

impl fmt::Display for RelativeInvertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidObservedRect => write!(f, "observed window rect has non-positive size"),
            Self::MisalignedWithEdge(msg) => {
                write!(
                    f,
                    "observed rect does not match configured edge/relation: {msg}"
                )
            }
            Self::OverlapWithAnchor => {
                write!(
                    f,
                    "observed rect overlaps App anchor while allow_overlap is false"
                )
            }
            Self::OutsideDestination(msg) => {
                write!(f, "observed rect is outside destination work area: {msg}")
            }
            Self::NotRepresentable(msg) => {
                write!(
                    f,
                    "observed rect is not representable under current mode/units: {msg}"
                )
            }
        }
    }
}

impl std::error::Error for RelativeInvertError {}

/* ============================ Checked Integer Primitives ============================ */

#[inline]
pub fn rect_right_i64(r: Rect) -> i64 {
    i64::from(r.x) + i64::from(r.w)
}

#[inline]
pub fn rect_bottom_i64(r: Rect) -> i64 {
    i64::from(r.y) + i64::from(r.h)
}

/// True iff `a` and `b` have a strictly positive interior intersection area.
#[inline]
pub fn rect_intersects(a: Rect, b: Rect) -> bool {
    if a.w <= 0 || a.h <= 0 || b.w <= 0 || b.h <= 0 {
        return false;
    }
    let ax0 = i64::from(a.x);
    let ay0 = i64::from(a.y);
    let ax1 = rect_right_i64(a);
    let ay1 = rect_bottom_i64(a);
    let bx0 = i64::from(b.x);
    let by0 = i64::from(b.y);
    let bx1 = rect_right_i64(b);
    let by1 = rect_bottom_i64(b);
    ax0 < bx1 && ax1 > bx0 && ay0 < by1 && ay1 > by0
}

/// True iff `inner` has positive area and is completely contained within `outer`.
#[inline]
pub fn rect_contains(outer: Rect, inner: Rect) -> bool {
    if outer.w <= 0 || outer.h <= 0 || inner.w <= 0 || inner.h <= 0 {
        return false;
    }
    i64::from(inner.x) >= i64::from(outer.x)
        && i64::from(inner.y) >= i64::from(outer.y)
        && rect_right_i64(inner) <= rect_right_i64(outer)
        && rect_bottom_i64(inner) <= rect_bottom_i64(outer)
}

/// Intersection area of two rects in `i64` (0 if disjoint).
#[inline]
pub fn rect_intersection_area(a: Rect, b: Rect) -> i64 {
    if a.w <= 0 || a.h <= 0 || b.w <= 0 || b.h <= 0 {
        return 0;
    }
    let x0 = i64::from(a.x).max(i64::from(b.x));
    let y0 = i64::from(a.y).max(i64::from(b.y));
    let x1 = rect_right_i64(a).min(rect_right_i64(b));
    let y1 = rect_bottom_i64(a).min(rect_bottom_i64(b));
    if x1 <= x0 || y1 <= y0 {
        0
    } else {
        (x1 - x0).saturating_mul(y1 - y0)
    }
}

fn checked_rect(x: i64, y: i64, w: i64, h: i64) -> Result<Rect, RelativeSolveError> {
    if w <= 0 || h <= 0 {
        return Err(RelativeSolveError::NoSpace(format!(
            "non-positive solved rect dimensions ({w}x{h})"
        )));
    }
    let right = x
        .checked_add(w)
        .ok_or(RelativeSolveError::ArithmeticOverflow)?;
    let bottom = y
        .checked_add(h)
        .ok_or(RelativeSolveError::ArithmeticOverflow)?;
    let min_c = i64::from(DESKTOP_COORD_MIN);
    let max_c = i64::from(DESKTOP_COORD_MAX);
    if x < min_c || y < min_c || right > max_c || bottom > max_c {
        return Err(RelativeSolveError::ArithmeticOverflow);
    }
    Ok(Rect {
        x: x as i32,
        y: y as i32,
        w: w as i32,
        h: h as i32,
    })
}

fn resolve_length_i64(
    len: DockLength,
    axis_px: i32,
    allow_zero: bool,
) -> Result<i64, RelativeSolveError> {
    if axis_px <= 0 {
        return Err(RelativeSolveError::InvalidParameter(format!(
            "anchor axis extent must be positive (got {axis_px})"
        )));
    }
    let px = match len {
        DockLength::Px(v) => {
            if v < 0 || (!allow_zero && v == 0) || v > MAX_RELATIVE_EXTENT_PX {
                return Err(RelativeSolveError::InvalidParameter(format!(
                    "pixel length out of range ({v})"
                )));
            }
            i64::from(v)
        }
        DockLength::Percent(pct) => {
            if !pct.is_finite() || pct < 0.0 || (!allow_zero && pct == 0.0) || pct > 1000.0 {
                return Err(RelativeSolveError::InvalidParameter(format!(
                    "percent length out of range ({pct})"
                )));
            }
            let raw = (f64::from(axis_px) * f64::from(pct) / 100.0).round();
            if !raw.is_finite() || raw < 0.0 || raw > f64::from(MAX_RELATIVE_EXTENT_PX) {
                return Err(RelativeSolveError::ArithmeticOverflow);
            }
            raw as i64
        }
    };
    if !allow_zero && px <= 0 {
        return Err(RelativeSolveError::NoSpace(
            "resolved length rounded to 0 px".into(),
        ));
    }
    Ok(px)
}

fn resolve_offset_i64(off: DockOffset, axis_px: i32) -> Result<i64, RelativeSolveError> {
    if axis_px <= 0 {
        return Err(RelativeSolveError::InvalidParameter(format!(
            "anchor axis extent must be positive (got {axis_px})"
        )));
    }
    match off {
        DockOffset::Px(v) => {
            if !(DESKTOP_COORD_MIN..=DESKTOP_COORD_MAX).contains(&v) {
                return Err(RelativeSolveError::InvalidParameter(format!(
                    "pixel offset out of range ({v})"
                )));
            }
            Ok(i64::from(v))
        }
        DockOffset::Percent(pct) => {
            if !pct.is_finite() || !(-1000.0..=1000.0).contains(&pct) {
                return Err(RelativeSolveError::InvalidParameter(format!(
                    "percent offset out of range ({pct})"
                )));
            }
            let raw = (f64::from(axis_px) * f64::from(pct) / 100.0).round();
            if !raw.is_finite()
                || raw < f64::from(DESKTOP_COORD_MIN)
                || raw > f64::from(DESKTOP_COORD_MAX)
            {
                return Err(RelativeSolveError::ArithmeticOverflow);
            }
            Ok(raw as i64)
        }
    }
}

fn round_scaled_i64(extent: i32, fraction: f32) -> Result<i64, RelativeSolveError> {
    if !fraction.is_finite() || !(0.0..=1.0).contains(&fraction) {
        return Err(RelativeSolveError::InvalidParameter(format!(
            "fraction must be finite in [0.0, 1.0] (got {fraction})"
        )));
    }
    let v = (f64::from(extent) * f64::from(fraction)).round();
    if !v.is_finite() {
        return Err(RelativeSolveError::ArithmeticOverflow);
    }
    Ok(v as i64)
}

/* ============================ Monitor Resolution ============================ */

/// Effective work area for `monitor`: on the primary monitor, subtracts Stage 1
/// reservations via `primary_effective_work_area`; on secondary monitors, never
/// subtracts primary reservations.
pub fn effective_monitor_work_area(
    monitor: &MonitorInfo,
    primary_effective_work_area: Option<Rect>,
) -> Rect {
    if monitor.is_primary {
        if let Some(eff) = primary_effective_work_area {
            if eff.w > 0 && eff.h > 0 {
                return eff;
            }
        }
    }
    monitor.work_area
}

/// Assign an anchor window to the monitor with the greatest intersection area
/// (tie-break: primary monitor, then enumeration order).
pub fn select_anchor_monitor(anchor_rect: Rect, monitors: &[MonitorInfo]) -> Option<&MonitorInfo> {
    let mut best: Option<(&MonitorInfo, i64)> = None;
    for mon in monitors {
        let area = rect_intersection_area(anchor_rect, mon.monitor_rect);
        if area <= 0 {
            continue;
        }
        match best {
            None => best = Some((mon, area)),
            Some((best_mon, best_area)) => {
                if area > best_area || (area == best_area && mon.is_primary && !best_mon.is_primary)
                {
                    best = Some((mon, area));
                }
            }
        }
    }
    best.map(|(m, _)| m)
}

/// Resolve a [`MonitorSelector`] against `monitors` without ever silently substituting primary.
pub fn resolve_monitor_selector<'a>(
    selector: &MonitorSelector,
    monitors: &'a [MonitorInfo],
    on_attach_display_name: Option<&str>,
) -> Result<&'a MonitorInfo, RelativeSolveError> {
    match selector {
        MonitorSelector::Primary => monitors
            .iter()
            .find(|m| m.is_primary)
            .ok_or_else(|| RelativeSolveError::MonitorUnavailable("no primary monitor".into())),
        MonitorSelector::Fixed { display_name } => {
            let needle = display_name.trim();
            if needle.is_empty() {
                return Err(RelativeSolveError::MonitorUnavailable(
                    "Fixed monitor display_name is empty".into(),
                ));
            }
            let mut matches = monitors
                .iter()
                .filter(|m| m.display_name.eq_ignore_ascii_case(needle));
            let first = matches.next().ok_or_else(|| {
                RelativeSolveError::MonitorUnavailable(format!(
                    "Fixed monitor '{needle}' not found"
                ))
            })?;
            if matches.next().is_some() {
                return Err(RelativeSolveError::MonitorUnavailable(format!(
                    "Fixed monitor '{needle}' matched multiple displays"
                )));
            }
            Ok(first)
        }
        MonitorSelector::OnAttach => {
            let bound = on_attach_display_name
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    RelativeSolveError::MonitorUnavailable(
                        "OnAttach monitor has no bound display_name".into(),
                    )
                })?;
            monitors
                .iter()
                .find(|m| m.display_name.eq_ignore_ascii_case(bound))
                .ok_or_else(|| {
                    RelativeSolveError::MonitorUnavailable(format!(
                        "OnAttach monitor '{bound}' is disconnected"
                    ))
                })
        }
    }
}

fn find_containing_destination_monitor<'a>(
    candidate: Rect,
    destination: &RelativeDestination,
    anchor_monitor: &'a MonitorInfo,
    env: &'a RelativeSolveEnv,
) -> Result<&'a MonitorInfo, RelativeSolveError> {
    match destination {
        RelativeDestination::AnchorMonitor => {
            let wa = effective_monitor_work_area(anchor_monitor, env.primary_effective_work_area);
            if rect_contains(wa, candidate) {
                Ok(anchor_monitor)
            } else {
                Err(RelativeSolveError::NoSpace(format!(
                    "candidate {:?} does not fit inside AnchorMonitor '{}' work area {:?}",
                    candidate, anchor_monitor.display_name, wa
                )))
            }
        }
        RelativeDestination::Fixed { display_name } => {
            let mon = resolve_monitor_selector(
                &MonitorSelector::Fixed {
                    display_name: display_name.clone(),
                },
                &env.monitors,
                None,
            )?;
            let wa = effective_monitor_work_area(mon, env.primary_effective_work_area);
            if rect_contains(wa, candidate) {
                Ok(mon)
            } else {
                Err(RelativeSolveError::NoSpace(format!(
                    "candidate {:?} does not fit inside Fixed monitor '{}' work area {:?}",
                    candidate, mon.display_name, wa
                )))
            }
        }
        RelativeDestination::AnyWorkArea => {
            // Must be fully contained within ONE real monitor work area (never spanning gaps).
            // Prefer anchor_monitor on tie, then primary, then enumeration order.
            let anchor_wa =
                effective_monitor_work_area(anchor_monitor, env.primary_effective_work_area);
            if rect_contains(anchor_wa, candidate) {
                return Ok(anchor_monitor);
            }
            if let Some(primary) = env.monitors.iter().find(|m| m.is_primary) {
                let wa = effective_monitor_work_area(primary, env.primary_effective_work_area);
                if rect_contains(wa, candidate) {
                    return Ok(primary);
                }
            }
            for mon in &env.monitors {
                let wa = effective_monitor_work_area(mon, env.primary_effective_work_area);
                if rect_contains(wa, candidate) {
                    return Ok(mon);
                }
            }
            Err(RelativeSolveError::NoSpace(format!(
                "candidate {:?} is not fully contained within any single monitor work area",
                candidate
            )))
        }
    }
}

/* ============================ Single-Slot Forward Solver ============================ */

#[allow(clippy::too_many_arguments)]
fn compute_edge_rect(
    anchor_rect: Rect,
    side: DockSide,
    relation: EdgeRelation,
    thickness: DockLength,
    span: EdgeSpan,
    alignment: EdgeAlignment,
    along_offset: DockOffset,
    gap: DockLength,
) -> Result<Rect, RelativeSolveError> {
    let horizontal_edge = matches!(side, DockSide::Top | DockSide::Bottom);
    let perp_axis = if horizontal_edge {
        anchor_rect.h
    } else {
        anchor_rect.w
    };
    let along_axis = if horizontal_edge {
        anchor_rect.w
    } else {
        anchor_rect.h
    };

    let thick_px = resolve_length_i64(thickness, perp_axis, false)?;
    let gap_px = resolve_length_i64(gap, perp_axis, true)?;
    let along_len = match span {
        EdgeSpan::Stretch => i64::from(along_axis),
        EdgeSpan::Length(len) => resolve_length_i64(len, along_axis, false)?,
    };
    let offset_px = resolve_offset_i64(along_offset, along_axis)?;

    let align_frac = match alignment {
        EdgeAlignment::Start => 0.0_f32,
        EdgeAlignment::Center => 0.5_f32,
        EdgeAlignment::End => 1.0_f32,
        EdgeAlignment::Fraction(f) => {
            if !f.is_finite() || !(0.0..=1.0).contains(&f) {
                return Err(RelativeSolveError::InvalidParameter(format!(
                    "alignment fraction must be in [0.0, 1.0] (got {f})"
                )));
            }
            f
        }
    };

    let travel = i64::from(along_axis)
        .checked_sub(along_len)
        .ok_or(RelativeSolveError::ArithmeticOverflow)?;
    let aligned_travel = ((travel as f64) * f64::from(align_frac)).round() as i64;
    let along_start_rel = aligned_travel
        .checked_add(offset_px)
        .ok_or(RelativeSolveError::ArithmeticOverflow)?;

    let ax = i64::from(anchor_rect.x);
    let ay = i64::from(anchor_rect.y);
    let ar = rect_right_i64(anchor_rect);
    let ab = rect_bottom_i64(anchor_rect);

    let (x, y, w, h) = match (side, relation) {
        (DockSide::Left, EdgeRelation::Outside) => (
            ax.checked_sub(gap_px)
                .and_then(|v| v.checked_sub(thick_px))
                .ok_or(RelativeSolveError::ArithmeticOverflow)?,
            ay.checked_add(along_start_rel)
                .ok_or(RelativeSolveError::ArithmeticOverflow)?,
            thick_px,
            along_len,
        ),
        (DockSide::Left, EdgeRelation::Inside) => (
            ax.checked_add(gap_px)
                .ok_or(RelativeSolveError::ArithmeticOverflow)?,
            ay.checked_add(along_start_rel)
                .ok_or(RelativeSolveError::ArithmeticOverflow)?,
            thick_px,
            along_len,
        ),
        (DockSide::Right, EdgeRelation::Outside) => (
            ar.checked_add(gap_px)
                .ok_or(RelativeSolveError::ArithmeticOverflow)?,
            ay.checked_add(along_start_rel)
                .ok_or(RelativeSolveError::ArithmeticOverflow)?,
            thick_px,
            along_len,
        ),
        (DockSide::Right, EdgeRelation::Inside) => (
            ar.checked_sub(gap_px)
                .and_then(|v| v.checked_sub(thick_px))
                .ok_or(RelativeSolveError::ArithmeticOverflow)?,
            ay.checked_add(along_start_rel)
                .ok_or(RelativeSolveError::ArithmeticOverflow)?,
            thick_px,
            along_len,
        ),
        (DockSide::Top, EdgeRelation::Outside) => (
            ax.checked_add(along_start_rel)
                .ok_or(RelativeSolveError::ArithmeticOverflow)?,
            ay.checked_sub(gap_px)
                .and_then(|v| v.checked_sub(thick_px))
                .ok_or(RelativeSolveError::ArithmeticOverflow)?,
            along_len,
            thick_px,
        ),
        (DockSide::Top, EdgeRelation::Inside) => (
            ax.checked_add(along_start_rel)
                .ok_or(RelativeSolveError::ArithmeticOverflow)?,
            ay.checked_add(gap_px)
                .ok_or(RelativeSolveError::ArithmeticOverflow)?,
            along_len,
            thick_px,
        ),
        (DockSide::Bottom, EdgeRelation::Outside) => (
            ax.checked_add(along_start_rel)
                .ok_or(RelativeSolveError::ArithmeticOverflow)?,
            ab.checked_add(gap_px)
                .ok_or(RelativeSolveError::ArithmeticOverflow)?,
            along_len,
            thick_px,
        ),
        (DockSide::Bottom, EdgeRelation::Inside) => (
            ax.checked_add(along_start_rel)
                .ok_or(RelativeSolveError::ArithmeticOverflow)?,
            ab.checked_sub(gap_px)
                .and_then(|v| v.checked_sub(thick_px))
                .ok_or(RelativeSolveError::ArithmeticOverflow)?,
            along_len,
            thick_px,
        ),
    };

    checked_rect(x, y, w, h)
}

fn compute_free_rect(
    anchor_rect: Rect,
    anchor_point: PointFraction,
    self_point: PointFraction,
    offset_x: DockOffset,
    offset_y: DockOffset,
    width: DockLength,
    height: DockLength,
) -> Result<Rect, RelativeSolveError> {
    let w = resolve_length_i64(width, anchor_rect.w, false)?;
    let h = resolve_length_i64(height, anchor_rect.h, false)?;
    let ox = resolve_offset_i64(offset_x, anchor_rect.w)?;
    let oy = resolve_offset_i64(offset_y, anchor_rect.h)?;

    let anchor_px_x = round_scaled_i64(anchor_rect.w, anchor_point.x)?;
    let anchor_px_y = round_scaled_i64(anchor_rect.h, anchor_point.y)?;
    let w_i32 = i32::try_from(w).map_err(|_| RelativeSolveError::ArithmeticOverflow)?;
    let h_i32 = i32::try_from(h).map_err(|_| RelativeSolveError::ArithmeticOverflow)?;
    let self_px_x = round_scaled_i64(w_i32, self_point.x)?;
    let self_px_y = round_scaled_i64(h_i32, self_point.y)?;

    let x = i64::from(anchor_rect.x)
        .checked_add(anchor_px_x)
        .and_then(|v| v.checked_add(ox))
        .and_then(|v| v.checked_sub(self_px_x))
        .ok_or(RelativeSolveError::ArithmeticOverflow)?;
    let y = i64::from(anchor_rect.y)
        .checked_add(anchor_px_y)
        .and_then(|v| v.checked_add(oy))
        .and_then(|v| v.checked_sub(self_px_y))
        .ok_or(RelativeSolveError::ArithmeticOverflow)?;

    checked_rect(x, y, w, h)
}

/// Solve a single `Observe` (`App`) or `Monitor` relative dock slot.
pub fn solve_relative_slot(
    input: &RelativeSlotInput,
    env: &RelativeSolveEnv,
) -> Result<RelativeSlotSolution, RelativeSolveError> {
    if input.min_width_px <= 0 || input.min_height_px <= 0 {
        return Err(RelativeSolveError::InvalidParameter(
            "min_width_px and min_height_px must be positive".into(),
        ));
    }

    let (is_monitor_anchor, anchor_rect, anchor_monitor, effective_destination) = match &input
        .anchor
    {
        ResolvedAnchorKind::Monitor {
            selector,
            on_attach_display_name,
        } => {
            if matches!(
                input.geometry,
                RelativeGeometry::Edge {
                    relation: EdgeRelation::Outside,
                    ..
                }
            ) {
                return Err(RelativeSolveError::InvalidParameter(
                    "Monitor anchor cannot use EdgeRelation::Outside".into(),
                ));
            }
            let mon = resolve_monitor_selector(
                selector,
                &env.monitors,
                on_attach_display_name.as_deref(),
            )?;
            let wa = effective_monitor_work_area(mon, env.primary_effective_work_area);
            (true, wa, mon, RelativeDestination::AnchorMonitor)
        }
        ResolvedAnchorKind::AppObserve { anchor_rect, .. } => {
            if anchor_rect.w <= 0 || anchor_rect.h <= 0 {
                return Err(RelativeSolveError::InvalidParameter(
                    "App anchor rect must have positive dimensions".into(),
                ));
            }
            if matches!(
                input.geometry,
                RelativeGeometry::Edge {
                    relation: EdgeRelation::Inside,
                    ..
                }
            ) {
                return Err(RelativeSolveError::InvalidParameter(
                    "Observe App anchor cannot use EdgeRelation::Inside; use Free with allow_overlap: true"
                        .into(),
                ));
            }
            let mon = select_anchor_monitor(*anchor_rect, &env.monitors).ok_or_else(|| {
                RelativeSolveError::MonitorUnavailable(
                    "App anchor does not intersect any active monitor".into(),
                )
            })?;
            (false, *anchor_rect, mon, input.destination.clone())
        }
    };

    let (candidate, allow_overlap) = match input.geometry {
        RelativeGeometry::Edge {
            side,
            relation,
            thickness,
            span,
            alignment,
            along_offset,
            gap,
        } => (
            compute_edge_rect(
                anchor_rect,
                side,
                relation,
                thickness,
                span,
                alignment,
                along_offset,
                gap,
            )?,
            false,
        ),
        RelativeGeometry::Free {
            anchor_point,
            self_point,
            offset_x,
            offset_y,
            width,
            height,
            allow_overlap,
        } => (
            compute_free_rect(
                anchor_rect,
                anchor_point,
                self_point,
                offset_x,
                offset_y,
                width,
                height,
            )?,
            allow_overlap,
        ),
    };

    if candidate.w < input.min_width_px || candidate.h < input.min_height_px {
        return Err(RelativeSolveError::NoSpace(format!(
            "solved rect {}x{} is smaller than minimum {}x{}",
            candidate.w, candidate.h, input.min_width_px, input.min_height_px
        )));
    }

    // Monitor containment is REQUIRED for Monitor anchors and never counts as anchor overlap.
    // For App anchors, check overlap against anchor_rect unless allow_overlap is true.
    if !is_monitor_anchor && !allow_overlap && rect_intersects(candidate, anchor_rect) {
        return Err(RelativeSolveError::OverlapWithAnchor {
            slot_id: input.slot_id.clone(),
        });
    }

    let target_mon = find_containing_destination_monitor(
        candidate,
        &effective_destination,
        anchor_monitor,
        env,
    )?;

    // Check collisions against shared occupancy view.
    for occ in &env.occupied_regions {
        if occ.owner_id == input.slot_id {
            continue;
        }
        if rect_intersects(candidate, occ.rect) && !(allow_overlap && occ.allow_overlap) {
            return Err(RelativeSolveError::Collision {
                slot_id: input.slot_id.clone(),
                with_owner_id: occ.owner_id.clone(),
            });
        }
    }

    Ok(RelativeSlotSolution {
        slot_id: input.slot_id.clone(),
        rect: candidate,
        monitor_display_name: target_mon.display_name.clone(),
        allow_overlap,
    })
}

/* ============================ Make-Room Group Solver ============================ */

/// Partition a shared `accepted_envelope` into disjoint inward strips plus the
/// remaining `target_interior` according to `split_precedence`.
pub fn solve_make_room_group(
    input: &MakeRoomGroupInput,
    env: &RelativeSolveEnv,
) -> Result<MakeRoomGroupSolution, RelativeSolveError> {
    let env_rect = input.accepted_envelope;
    if env_rect.w <= 0 || env_rect.h <= 0 {
        return Err(RelativeSolveError::InvalidParameter(
            "MakeRoom accepted_envelope must have positive dimensions".into(),
        ));
    }

    let min_target_w = input.min_target_width_px.max(MIN_TARGET_WIDTH_FLOOR_PX);
    let min_target_h = input.min_target_height_px.max(MIN_TARGET_HEIGHT_FLOOR_PX);

    let anchor_mon = select_anchor_monitor(env_rect, &env.monitors).ok_or_else(|| {
        RelativeSolveError::MonitorUnavailable(
            "MakeRoom anchor does not intersect any active monitor".into(),
        )
    })?;
    let mon_wa = effective_monitor_work_area(anchor_mon, env.primary_effective_work_area);
    if !rect_contains(mon_wa, env_rect) {
        return Err(RelativeSolveError::NoSpace(format!(
            "MakeRoom accepted_envelope {:?} does not fit inside AnchorMonitor '{}' work area {:?}",
            env_rect, anchor_mon.display_name, mon_wa
        )));
    }

    struct ParsedCompanion<'a> {
        index: usize,
        slot_id: &'a str,
        side: DockSide,
        thick_px: i64,
        gap_px: i64,
        min_w: i32,
        min_h: i32,
    }

    let mut parsed = Vec::with_capacity(input.companions.len());
    for (index, comp) in input.companions.iter().enumerate() {
        if !matches!(comp.destination, RelativeDestination::AnchorMonitor) {
            return Err(RelativeSolveError::InvalidParameter(format!(
                "MakeRoom slot '{}' must use AnchorMonitor destination",
                comp.slot_id
            )));
        }
        if comp.min_width_px <= 0 || comp.min_height_px <= 0 {
            return Err(RelativeSolveError::InvalidParameter(format!(
                "MakeRoom slot '{}' min dimensions must be positive",
                comp.slot_id
            )));
        }
        let (side, thickness, gap) = match comp.geometry {
            RelativeGeometry::Edge {
                side,
                relation: EdgeRelation::Inside,
                thickness,
                span: EdgeSpan::Stretch,
                gap,
                ..
            } => (side, thickness, gap),
            _ => {
                return Err(RelativeSolveError::InvalidParameter(format!(
                    "MakeRoom slot '{}' requires Edge + Inside + Stretch",
                    comp.slot_id
                )));
            }
        };
        // Percentage thicknesses & gaps derive strictly from the original/accepted envelope axis.
        let perp_axis = match side {
            DockSide::Top | DockSide::Bottom => env_rect.h,
            DockSide::Left | DockSide::Right => env_rect.w,
        };
        let thick_px = resolve_length_i64(thickness, perp_axis, false)?;
        let gap_px = resolve_length_i64(gap, perp_axis, true)?;
        parsed.push(ParsedCompanion {
            index,
            slot_id: comp.slot_id.as_str(),
            side,
            thick_px,
            gap_px,
            min_w: comp.min_width_px,
            min_h: comp.min_height_px,
        });
    }

    let mut rem_x = i64::from(env_rect.x);
    let mut rem_y = i64::from(env_rect.y);
    let mut rem_r = rect_right_i64(env_rect);
    let mut rem_b = rect_bottom_i64(env_rect);

    let pass_order: [&[DockSide]; 2] = match input.split_precedence {
        MakeRoomSplitPrecedence::TopBottomFirst => [
            &[DockSide::Top, DockSide::Bottom],
            &[DockSide::Left, DockSide::Right],
        ],
        MakeRoomSplitPrecedence::LeftRightFirst => [
            &[DockSide::Left, DockSide::Right],
            &[DockSide::Top, DockSide::Bottom],
        ],
    };

    let mut solved_by_index: Vec<Option<RelativeSlotSolution>> = vec![None; parsed.len()];

    for sides in pass_order {
        for comp in parsed.iter().filter(|c| sides.contains(&c.side)) {
            let rem_w = rem_r - rem_x;
            let rem_h = rem_b - rem_y;
            let strip = match comp.side {
                DockSide::Top => {
                    let s = checked_rect(rem_x, rem_y, rem_w, comp.thick_px)?;
                    rem_y = rem_y
                        .checked_add(comp.thick_px)
                        .and_then(|v| v.checked_add(comp.gap_px))
                        .ok_or(RelativeSolveError::ArithmeticOverflow)?;
                    s
                }
                DockSide::Bottom => {
                    let y = rem_b
                        .checked_sub(comp.thick_px)
                        .ok_or(RelativeSolveError::ArithmeticOverflow)?;
                    let s = checked_rect(rem_x, y, rem_w, comp.thick_px)?;
                    rem_b = y
                        .checked_sub(comp.gap_px)
                        .ok_or(RelativeSolveError::ArithmeticOverflow)?;
                    s
                }
                DockSide::Left => {
                    let s = checked_rect(rem_x, rem_y, comp.thick_px, rem_h)?;
                    rem_x = rem_x
                        .checked_add(comp.thick_px)
                        .and_then(|v| v.checked_add(comp.gap_px))
                        .ok_or(RelativeSolveError::ArithmeticOverflow)?;
                    s
                }
                DockSide::Right => {
                    let x = rem_r
                        .checked_sub(comp.thick_px)
                        .ok_or(RelativeSolveError::ArithmeticOverflow)?;
                    let s = checked_rect(x, rem_y, comp.thick_px, rem_h)?;
                    rem_r = x
                        .checked_sub(comp.gap_px)
                        .ok_or(RelativeSolveError::ArithmeticOverflow)?;
                    s
                }
            };

            if strip.w < comp.min_w || strip.h < comp.min_h {
                return Err(RelativeSolveError::NoSpace(format!(
                    "MakeRoom slot '{}' strip {}x{} is smaller than minimum {}x{}",
                    comp.slot_id, strip.w, strip.h, comp.min_w, comp.min_h
                )));
            }
            if !rect_contains(mon_wa, strip) {
                return Err(RelativeSolveError::NoSpace(format!(
                    "MakeRoom slot '{}' strip {:?} falls outside monitor work area",
                    comp.slot_id, strip
                )));
            }
            for occ in &env.occupied_regions {
                if occ.owner_id == input.anchor_id
                    || input.companions.iter().any(|c| c.slot_id == occ.owner_id)
                {
                    continue;
                }
                if rect_intersects(strip, occ.rect) {
                    return Err(RelativeSolveError::Collision {
                        slot_id: comp.slot_id.to_string(),
                        with_owner_id: occ.owner_id.clone(),
                    });
                }
            }

            solved_by_index[comp.index] = Some(RelativeSlotSolution {
                slot_id: comp.slot_id.to_string(),
                rect: strip,
                monitor_display_name: anchor_mon.display_name.clone(),
                allow_overlap: false,
            });
        }
    }

    let interior_w = rem_r - rem_x;
    let interior_h = rem_b - rem_y;
    if interior_w < i64::from(min_target_w) || interior_h < i64::from(min_target_h) {
        return Err(RelativeSolveError::NoSpace(format!(
            "MakeRoom target interior {}x{} is smaller than minimum {}x{}",
            interior_w, interior_h, min_target_w, min_target_h
        )));
    }
    let target_interior = checked_rect(rem_x, rem_y, interior_w, interior_h)?;
    for occ in &env.occupied_regions {
        if occ.owner_id == input.anchor_id
            || input.companions.iter().any(|c| c.slot_id == occ.owner_id)
        {
            continue;
        }
        if rect_intersects(target_interior, occ.rect) {
            return Err(RelativeSolveError::Collision {
                slot_id: input.anchor_id.clone(),
                with_owner_id: occ.owner_id.clone(),
            });
        }
    }

    let companions = solved_by_index
        .into_iter()
        .map(|s| s.expect("every MakeRoom companion must be assigned"))
        .collect();

    Ok(MakeRoomGroupSolution {
        anchor_id: input.anchor_id.clone(),
        target_interior,
        companions,
        monitor_display_name: anchor_mon.display_name.clone(),
    })
}

/* ============================ Pure Inverse Geometry Helpers ============================ */

/// Round a percentage to 2 decimal places (`0.01%`, which is <= 0.38 px on 4K) so
/// config persistence stays clean while guaranteeing `<= 1 px` roundtrip accuracy.
#[inline]
fn to_length_in_unit(
    px: i64,
    axis_px: i32,
    template: DockLength,
) -> Result<DockLength, RelativeInvertError> {
    if px < 0 || axis_px <= 0 {
        return Err(RelativeInvertError::NotRepresentable(format!(
            "cannot convert length {px} px against axis {axis_px} px"
        )));
    }
    match template {
        DockLength::Px(_) => {
            let v = i32::try_from(px)
                .map_err(|_| RelativeInvertError::NotRepresentable("length overflow".into()))?;
            Ok(DockLength::Px(v))
        }
        DockLength::Percent(_) => {
            let pct = ((px as f64) / f64::from(axis_px)) * 100.0;
            let rounded = ((pct * 100.0).round() / 100.0) as f32;
            if !rounded.is_finite() {
                return Err(RelativeInvertError::NotRepresentable(
                    "non-finite percent".into(),
                ));
            }
            Ok(DockLength::Percent(rounded))
        }
    }
}

#[inline]
fn to_offset_in_unit(
    px: i64,
    axis_px: i32,
    template: DockOffset,
) -> Result<DockOffset, RelativeInvertError> {
    if axis_px <= 0 {
        return Err(RelativeInvertError::NotRepresentable(
            "non-positive axis for offset conversion".into(),
        ));
    }
    match template {
        DockOffset::Px(_) => {
            let v = i32::try_from(px)
                .map_err(|_| RelativeInvertError::NotRepresentable("offset overflow".into()))?;
            Ok(DockOffset::Px(v))
        }
        DockOffset::Percent(_) => {
            let pct = ((px as f64) / f64::from(axis_px)) * 100.0;
            let rounded = ((pct * 100.0).round() / 100.0) as f32;
            if !rounded.is_finite() {
                return Err(RelativeInvertError::NotRepresentable(
                    "non-finite offset percent".into(),
                ));
            }
            Ok(DockOffset::Percent(rounded))
        }
    }
}

/// Invert a landed companion thickness from a coupled `MakeRoom` shared-border resize
/// into the companion's configured `Px`/`Percent` unit against `accepted_envelope`.
pub fn invert_make_room_thickness(
    observed_strip: Rect,
    accepted_envelope: Rect,
    side: DockSide,
    template_thickness: DockLength,
) -> Result<DockLength, RelativeInvertError> {
    if observed_strip.w <= 0 || observed_strip.h <= 0 {
        return Err(RelativeInvertError::InvalidObservedRect);
    }
    let (landed_px, axis_px) = match side {
        DockSide::Left | DockSide::Right => (i64::from(observed_strip.w), accepted_envelope.w),
        DockSide::Top | DockSide::Bottom => (i64::from(observed_strip.h), accepted_envelope.h),
    };
    if landed_px <= 0 {
        return Err(RelativeInvertError::InvalidObservedRect);
    }
    to_length_in_unit(landed_px, axis_px, template_thickness)
}

/// Pure inverse geometry helper shared by `DockCaptureCurrentPosition` and drag-to-learn.
///
/// Strictly preserves placement mode (`Edge` vs `Free`), anchor kind (`App` vs `Monitor`),
/// `side`, `relation`, `span` variant (`Stretch` vs `Length`), `alignment`, `allow_overlap`,
/// and `Px`/`Percent` units. Rejects non-representable observed rects with an explicit error
/// and self-verifies `<= 1 px` roundtrip through the forward solver.
#[allow(clippy::too_many_arguments)]
pub fn invert_relative_geometry(
    slot_id: &str,
    observed: Rect,
    current_geometry: RelativeGeometry,
    anchor: &ResolvedAnchorKind,
    destination: &RelativeDestination,
    min_width_px: i32,
    min_height_px: i32,
    env: &RelativeSolveEnv,
) -> Result<RelativeGeometry, RelativeInvertError> {
    if observed.w <= 0 || observed.h <= 0 {
        return Err(RelativeInvertError::InvalidObservedRect);
    }

    let (is_monitor_anchor, anchor_rect, anchor_monitor, eff_dest) = match anchor {
        ResolvedAnchorKind::Monitor {
            selector,
            on_attach_display_name,
        } => {
            let mon = resolve_monitor_selector(
                selector,
                &env.monitors,
                on_attach_display_name.as_deref(),
            )
            .map_err(|e| RelativeInvertError::OutsideDestination(e.to_string()))?;
            let wa = effective_monitor_work_area(mon, env.primary_effective_work_area);
            (true, wa, mon, RelativeDestination::AnchorMonitor)
        }
        ResolvedAnchorKind::AppObserve { anchor_rect, .. } => {
            let mon = select_anchor_monitor(*anchor_rect, &env.monitors).ok_or_else(|| {
                RelativeInvertError::OutsideDestination("anchor has no monitor".into())
            })?;
            (false, *anchor_rect, mon, destination.clone())
        }
    };

    if observed.w < min_width_px || observed.h < min_height_px {
        return Err(RelativeInvertError::NotRepresentable(format!(
            "observed rect {}x{} is smaller than minimum {}x{}",
            observed.w, observed.h, min_width_px, min_height_px
        )));
    }

    // Destination containment check before inverting.
    find_containing_destination_monitor(observed, &eff_dest, anchor_monitor, env)
        .map_err(|e| RelativeInvertError::OutsideDestination(e.to_string()))?;

    let inverted = match current_geometry {
        RelativeGeometry::Edge {
            side,
            relation,
            thickness: tpl_thickness,
            span: tpl_span,
            alignment,
            along_offset: tpl_along_offset,
            gap: tpl_gap,
        } => {
            if !is_monitor_anchor && relation == EdgeRelation::Inside {
                return Err(RelativeInvertError::MisalignedWithEdge(
                    "Observe App anchor does not support EdgeRelation::Inside".into(),
                ));
            }
            if is_monitor_anchor && relation == EdgeRelation::Outside {
                return Err(RelativeInvertError::MisalignedWithEdge(
                    "Monitor anchor does not support EdgeRelation::Outside".into(),
                ));
            }

            let ax = i64::from(anchor_rect.x);
            let ay = i64::from(anchor_rect.y);
            let ar = rect_right_i64(anchor_rect);
            let ab = rect_bottom_i64(anchor_rect);

            let ox = i64::from(observed.x);
            let oy = i64::from(observed.y);
            let or = rect_right_i64(observed);
            let ob = rect_bottom_i64(observed);

            let horizontal_edge = matches!(side, DockSide::Top | DockSide::Bottom);
            let perp_axis = if horizontal_edge {
                anchor_rect.h
            } else {
                anchor_rect.w
            };
            let along_axis = if horizontal_edge {
                anchor_rect.w
            } else {
                anchor_rect.h
            };

            let (thick_px, gap_px, along_pos_rel, along_len_px) = match (side, relation) {
                (DockSide::Left, EdgeRelation::Outside) => {
                    let gap = ax - or;
                    if gap < 0 {
                        return Err(RelativeInvertError::MisalignedWithEdge(
                            "window is not outside the left edge of anchor".into(),
                        ));
                    }
                    (i64::from(observed.w), gap, oy - ay, i64::from(observed.h))
                }
                (DockSide::Left, EdgeRelation::Inside) => {
                    let gap = ox - ax;
                    if gap < 0 || or > ar {
                        return Err(RelativeInvertError::MisalignedWithEdge(
                            "window is not inside the left edge of anchor".into(),
                        ));
                    }
                    (i64::from(observed.w), gap, oy - ay, i64::from(observed.h))
                }
                (DockSide::Right, EdgeRelation::Outside) => {
                    let gap = ox - ar;
                    if gap < 0 {
                        return Err(RelativeInvertError::MisalignedWithEdge(
                            "window is not outside the right edge of anchor".into(),
                        ));
                    }
                    (i64::from(observed.w), gap, oy - ay, i64::from(observed.h))
                }
                (DockSide::Right, EdgeRelation::Inside) => {
                    let gap = ar - or;
                    if gap < 0 || ox < ax {
                        return Err(RelativeInvertError::MisalignedWithEdge(
                            "window is not inside the right edge of anchor".into(),
                        ));
                    }
                    (i64::from(observed.w), gap, oy - ay, i64::from(observed.h))
                }
                (DockSide::Top, EdgeRelation::Outside) => {
                    let gap = ay - ob;
                    if gap < 0 {
                        return Err(RelativeInvertError::MisalignedWithEdge(
                            "window is not outside the top edge of anchor".into(),
                        ));
                    }
                    (i64::from(observed.h), gap, ox - ax, i64::from(observed.w))
                }
                (DockSide::Top, EdgeRelation::Inside) => {
                    let gap = oy - ay;
                    if gap < 0 || ob > ab {
                        return Err(RelativeInvertError::MisalignedWithEdge(
                            "window is not inside the top edge of anchor".into(),
                        ));
                    }
                    (i64::from(observed.h), gap, ox - ax, i64::from(observed.w))
                }
                (DockSide::Bottom, EdgeRelation::Outside) => {
                    let gap = oy - ab;
                    if gap < 0 {
                        return Err(RelativeInvertError::MisalignedWithEdge(
                            "window is not outside the bottom edge of anchor".into(),
                        ));
                    }
                    (i64::from(observed.h), gap, ox - ax, i64::from(observed.w))
                }
                (DockSide::Bottom, EdgeRelation::Inside) => {
                    let gap = ab - ob;
                    if gap < 0 || oy < ay {
                        return Err(RelativeInvertError::MisalignedWithEdge(
                            "window is not inside the bottom edge of anchor".into(),
                        ));
                    }
                    (i64::from(observed.h), gap, ox - ax, i64::from(observed.w))
                }
            };

            let inv_thickness = to_length_in_unit(thick_px, perp_axis, tpl_thickness)?;
            let inv_gap = to_length_in_unit(gap_px, perp_axis, tpl_gap)?;

            let (inv_span, resolved_along_len) = match tpl_span {
                EdgeSpan::Stretch => {
                    if (along_len_px - i64::from(along_axis)).abs() > 1 {
                        return Err(RelativeInvertError::MisalignedWithEdge(format!(
                            "EdgeSpan::Stretch requires along-edge length {} px (observed {} px)",
                            along_axis, along_len_px
                        )));
                    }
                    (EdgeSpan::Stretch, i64::from(along_axis))
                }
                EdgeSpan::Length(tpl_len) => {
                    let inv_len = to_length_in_unit(along_len_px, along_axis, tpl_len)?;
                    let resolved = resolve_length_i64(inv_len, along_axis, false)
                        .map_err(|e| RelativeInvertError::NotRepresentable(e.to_string()))?;
                    (EdgeSpan::Length(inv_len), resolved)
                }
            };

            let align_frac = match alignment {
                EdgeAlignment::Start => 0.0_f32,
                EdgeAlignment::Center => 0.5_f32,
                EdgeAlignment::End => 1.0_f32,
                EdgeAlignment::Fraction(f) => f,
            };
            let travel = i64::from(along_axis) - resolved_along_len;
            let aligned_travel = ((travel as f64) * f64::from(align_frac)).round() as i64;
            let raw_offset_px = along_pos_rel - aligned_travel;
            let inv_along_offset = to_offset_in_unit(raw_offset_px, along_axis, tpl_along_offset)?;

            RelativeGeometry::Edge {
                side,
                relation,
                thickness: inv_thickness,
                span: inv_span,
                alignment,
                along_offset: inv_along_offset,
                gap: inv_gap,
            }
        }
        RelativeGeometry::Free {
            anchor_point,
            self_point,
            offset_x: tpl_ox,
            offset_y: tpl_oy,
            width: tpl_w,
            height: tpl_h,
            allow_overlap,
        } => {
            if !is_monitor_anchor && !allow_overlap && rect_intersects(observed, anchor_rect) {
                return Err(RelativeInvertError::OverlapWithAnchor);
            }
            let inv_w = to_length_in_unit(i64::from(observed.w), anchor_rect.w, tpl_w)?;
            let inv_h = to_length_in_unit(i64::from(observed.h), anchor_rect.h, tpl_h)?;
            let resolved_w = resolve_length_i64(inv_w, anchor_rect.w, false)
                .map_err(|e| RelativeInvertError::NotRepresentable(e.to_string()))?;
            let resolved_h = resolve_length_i64(inv_h, anchor_rect.h, false)
                .map_err(|e| RelativeInvertError::NotRepresentable(e.to_string()))?;

            let anchor_px_x = round_scaled_i64(anchor_rect.w, anchor_point.x)
                .map_err(|e| RelativeInvertError::NotRepresentable(e.to_string()))?;
            let anchor_px_y = round_scaled_i64(anchor_rect.h, anchor_point.y)
                .map_err(|e| RelativeInvertError::NotRepresentable(e.to_string()))?;
            let self_px_x = round_scaled_i64(resolved_w as i32, self_point.x)
                .map_err(|e| RelativeInvertError::NotRepresentable(e.to_string()))?;
            let self_px_y = round_scaled_i64(resolved_h as i32, self_point.y)
                .map_err(|e| RelativeInvertError::NotRepresentable(e.to_string()))?;

            let raw_ox = i64::from(observed.x) - i64::from(anchor_rect.x) - anchor_px_x + self_px_x;
            let raw_oy = i64::from(observed.y) - i64::from(anchor_rect.y) - anchor_px_y + self_px_y;

            let inv_ox = to_offset_in_unit(raw_ox, anchor_rect.w, tpl_ox)?;
            let inv_oy = to_offset_in_unit(raw_oy, anchor_rect.h, tpl_oy)?;

            RelativeGeometry::Free {
                anchor_point,
                self_point,
                offset_x: inv_ox,
                offset_y: inv_oy,
                width: inv_w,
                height: inv_h,
                allow_overlap,
            }
        }
    };

    // Self-verify <= 1 px roundtrip through the forward solver.
    let verify_input = RelativeSlotInput {
        slot_id: slot_id.to_string(),
        anchor: anchor.clone(),
        geometry: inverted,
        destination: destination.clone(),
        min_width_px,
        min_height_px,
    };
    let roundtrip = solve_relative_slot(&verify_input, env)
        .map_err(|e| RelativeInvertError::NotRepresentable(e.to_string()))?;
    if !rect_within_tolerance(roundtrip.rect, observed, 1) {
        return Err(RelativeInvertError::NotRepresentable(format!(
            "forward roundtrip {:?} drifted > 1 px from observed {:?}",
            roundtrip.rect, observed
        )));
    }
    Ok(inverted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::{DockLength, DockOffset, EdgeAlignment, EdgeRelation, EdgeSpan};

    fn dual_monitor_env() -> RelativeSolveEnv {
        RelativeSolveEnv {
            monitors: vec![
                // Left secondary monitor with negative coordinates (portrait 1080x1920)
                MonitorInfo {
                    display_name: r"\\.\DISPLAY2".into(),
                    monitor_rect: Rect {
                        x: -1080,
                        y: -200,
                        w: 1080,
                        h: 1920,
                    },
                    work_area: Rect {
                        x: -1080,
                        y: -200,
                        w: 1080,
                        h: 1872,
                    },
                    is_primary: false,
                },
                // Primary 4K monitor with gap of 100px to a third monitor on the right
                MonitorInfo {
                    display_name: r"\\.\DISPLAY1".into(),
                    monitor_rect: Rect {
                        x: 0,
                        y: 0,
                        w: 3840,
                        h: 2160,
                    },
                    work_area: Rect {
                        x: 0,
                        y: 0,
                        w: 3840,
                        h: 2112,
                    },
                    is_primary: true,
                },
                // Third monitor separated by a 100px dead gap (x = 3940..5860)
                MonitorInfo {
                    display_name: r"\\.\DISPLAY3".into(),
                    monitor_rect: Rect {
                        x: 3940,
                        y: 0,
                        w: 1920,
                        h: 1080,
                    },
                    work_area: Rect {
                        x: 3940,
                        y: 0,
                        w: 1920,
                        h: 1032,
                    },
                    is_primary: false,
                },
            ],
            primary_effective_work_area: None,
            occupied_regions: Vec::new(),
        }
    }

    #[test]
    fn monitor_relative_free_with_allow_overlap_false_is_valid() {
        let env = dual_monitor_env();
        // Portrait negative-coordinate monitor, Free rect with allow_overlap: false.
        let input = RelativeSlotInput {
            slot_id: "dash".into(),
            anchor: ResolvedAnchorKind::Monitor {
                selector: MonitorSelector::Fixed {
                    display_name: r"\\.\DISPLAY2".into(),
                },
                on_attach_display_name: None,
            },
            geometry: RelativeGeometry::Free {
                anchor_point: PointFraction { x: 0.0, y: 1.0 },
                self_point: PointFraction { x: 0.0, y: 1.0 },
                offset_x: DockOffset::Px(20),
                offset_y: DockOffset::Px(-20),
                width: DockLength::Percent(50.0),
                height: DockLength::Px(400),
                allow_overlap: false,
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
        };
        let sol = solve_relative_slot(&input, &env).expect("monitor containment != anchor overlap");
        assert_eq!(sol.monitor_display_name, r"\\.\DISPLAY2");
        assert_eq!(
            sol.rect,
            Rect {
                x: -1060,
                y: 1252,
                w: 540,
                h: 400,
            }
        );
    }

    #[test]
    fn app_relative_edge_all_four_sides_alignments_and_signed_offsets() {
        let env = dual_monitor_env();
        let anchor_rect = Rect {
            x: 800,
            y: 400,
            w: 1200,
            h: 800,
        };
        let cases = [
            (
                DockSide::Right,
                EdgeSpan::Length(DockLength::Percent(50.0)),
                EdgeAlignment::Center,
                DockOffset::Px(10),
                DockLength::Px(8),
                Rect {
                    x: 2008,
                    y: 610,
                    w: 360,
                    h: 400,
                },
            ),
            (
                DockSide::Left,
                EdgeSpan::Stretch,
                EdgeAlignment::Start,
                DockOffset::Px(0),
                DockLength::Px(12),
                Rect {
                    x: 428,
                    y: 400,
                    w: 360,
                    h: 800,
                },
            ),
            (
                DockSide::Top,
                EdgeSpan::Length(DockLength::Px(600)),
                EdgeAlignment::End,
                DockOffset::Px(-20),
                DockLength::Px(0),
                Rect {
                    x: 1380,
                    y: 40,
                    w: 600,
                    h: 360,
                },
            ),
            (
                DockSide::Bottom,
                EdgeSpan::Length(DockLength::Px(400)),
                EdgeAlignment::Fraction(0.25),
                DockOffset::Px(0),
                DockLength::Px(16),
                Rect {
                    x: 1000,
                    y: 1216,
                    w: 400,
                    h: 360,
                },
            ),
        ];

        for (side, span, alignment, along_offset, gap, expected) in cases {
            let input = RelativeSlotInput {
                slot_id: format!("s-{side:?}"),
                anchor: ResolvedAnchorKind::AppObserve {
                    anchor_id: "ed".into(),
                    anchor_rect,
                },
                geometry: RelativeGeometry::Edge {
                    side,
                    relation: EdgeRelation::Outside,
                    thickness: DockLength::Px(360),
                    span,
                    alignment,
                    along_offset,
                    gap,
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 120,
                min_height_px: 120,
            };
            let sol = solve_relative_slot(&input, &env).unwrap();
            assert_eq!(sol.rect, expected, "mismatch for side {side:?}");
        }
    }

    #[test]
    fn app_relative_free_overlap_and_companion_collision_rules() {
        let mut env = dual_monitor_env();
        let anchor_rect = Rect {
            x: 500,
            y: 300,
            w: 1000,
            h: 700,
        };
        let make_free = |allow_overlap: bool| RelativeSlotInput {
            slot_id: "overlay".into(),
            anchor: ResolvedAnchorKind::AppObserve {
                anchor_id: "vid".into(),
                anchor_rect,
            },
            geometry: RelativeGeometry::Free {
                anchor_point: PointFraction { x: 1.0, y: 0.0 },
                self_point: PointFraction { x: 1.0, y: 0.0 },
                offset_x: DockOffset::Px(-16),
                offset_y: DockOffset::Px(16),
                width: DockLength::Px(300),
                height: DockLength::Px(200),
                allow_overlap,
            },
            destination: RelativeDestination::AnchorMonitor,
            min_width_px: 120,
            min_height_px: 120,
        };

        // App anchor overlap rejected when allow_overlap is false.
        assert!(matches!(
            solve_relative_slot(&make_free(false), &env),
            Err(RelativeSolveError::OverlapWithAnchor { .. })
        ));
        // Accepted when allow_overlap is true.
        let sol = solve_relative_slot(&make_free(true), &env).unwrap();
        assert_eq!(
            sol.rect,
            Rect {
                x: 1184,
                y: 316,
                w: 300,
                h: 200,
            }
        );

        // Collision with another companion that has allow_overlap: false is STILL rejected.
        env.occupied_regions.push(OccupiedRegion {
            owner_id: "other".into(),
            rect: Rect {
                x: 1100,
                y: 300,
                w: 200,
                h: 200,
            },
            allow_overlap: false,
        });
        assert!(matches!(
            solve_relative_slot(&make_free(true), &env),
            Err(RelativeSolveError::Collision { .. })
        ));

        // Permitted only when BOTH companions set allow_overlap: true.
        env.occupied_regions[0].allow_overlap = true;
        assert!(solve_relative_slot(&make_free(true), &env).is_ok());
    }

    #[test]
    fn make_room_top_bottom_first_vs_left_right_first_and_same_side_stacking() {
        let env = dual_monitor_env();
        let envelope = Rect {
            x: 100,
            y: 100,
            w: 1600,
            h: 1000,
        };
        let mk_comp =
            |id: &str, side: DockSide, thick: DockLength, gap: i32| MakeRoomCompanionInput {
                slot_id: id.into(),
                geometry: RelativeGeometry::Edge {
                    side,
                    relation: EdgeRelation::Inside,
                    thickness: thick,
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Center,
                    along_offset: DockOffset::Px(0),
                    gap: DockLength::Px(gap),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 120,
                min_height_px: 120,
            };

        // TopBottomFirst: top strip spans full 1600 width; left/right strips carve remaining height.
        let tb = solve_make_room_group(
            &MakeRoomGroupInput {
                anchor_id: "ed".into(),
                accepted_envelope: envelope,
                split_precedence: MakeRoomSplitPrecedence::TopBottomFirst,
                min_target_width_px: 480,
                min_target_height_px: 320,
                companions: vec![
                    mk_comp("r1", DockSide::Right, DockLength::Percent(20.0), 8), // 320px
                    mk_comp("r2", DockSide::Right, DockLength::Px(200), 8),
                    mk_comp("t1", DockSide::Top, DockLength::Px(150), 10),
                ],
            },
            &env,
        )
        .unwrap();
        // t1 spans full width [100..1700), y=[100..250)
        assert_eq!(
            tb.companions[2].rect,
            Rect {
                x: 100,
                y: 100,
                w: 1600,
                h: 150
            }
        );
        // r1 carves rightmost 320px of remaining height y=[260..1100) (h=840)
        assert_eq!(
            tb.companions[0].rect,
            Rect {
                x: 1380,
                y: 260,
                w: 320,
                h: 840
            }
        );
        // r2 stacks inward of r1 + 8px gap: x=[1172..1372)
        assert_eq!(
            tb.companions[1].rect,
            Rect {
                x: 1172,
                y: 260,
                w: 200,
                h: 840
            }
        );
        // Target interior: x=[100..1164), y=[260..1100) -> 1064x840
        assert_eq!(
            tb.target_interior,
            Rect {
                x: 100,
                y: 260,
                w: 1064,
                h: 840
            }
        );

        // LeftRightFirst: r1 and r2 span full 1000 height; t1 spans remaining interior width.
        let lr = solve_make_room_group(
            &MakeRoomGroupInput {
                anchor_id: "ed".into(),
                accepted_envelope: envelope,
                split_precedence: MakeRoomSplitPrecedence::LeftRightFirst,
                min_target_width_px: 480,
                min_target_height_px: 320,
                companions: vec![
                    mk_comp("r1", DockSide::Right, DockLength::Percent(20.0), 8),
                    mk_comp("r2", DockSide::Right, DockLength::Px(200), 8),
                    mk_comp("t1", DockSide::Top, DockLength::Px(150), 10),
                ],
            },
            &env,
        )
        .unwrap();
        assert_eq!(
            lr.companions[0].rect,
            Rect {
                x: 1380,
                y: 100,
                w: 320,
                h: 1000
            }
        );
        assert_eq!(
            lr.companions[2].rect,
            Rect {
                x: 100,
                y: 100,
                w: 1064,
                h: 150
            }
        );
        assert_eq!(
            lr.target_interior,
            Rect {
                x: 100,
                y: 260,
                w: 1064,
                h: 840
            }
        );
    }

    #[test]
    fn primary_reservations_apply_only_to_primary_and_any_work_area_rejects_dead_gaps() {
        let mut env = dual_monitor_env();
        // Stage 1 ScreenEdge reserved 400px on the right of primary (3840 -> 3440).
        env.primary_effective_work_area = Some(Rect {
            x: 0,
            y: 0,
            w: 3440,
            h: 2112,
        });

        // Secondary monitor is NOT affected by primary_effective_work_area.
        let sec = solve_relative_slot(
            &RelativeSlotInput {
                slot_id: "sec".into(),
                anchor: ResolvedAnchorKind::Monitor {
                    selector: MonitorSelector::Fixed {
                        display_name: r"\\.\DISPLAY3".into(),
                    },
                    on_attach_display_name: None,
                },
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Right,
                    relation: EdgeRelation::Inside,
                    thickness: DockLength::Px(400),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Center,
                    along_offset: DockOffset::Px(0),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 120,
                min_height_px: 120,
            },
            &env,
        )
        .unwrap();
        assert_eq!(
            sec.rect,
            Rect {
                x: 5460,
                y: 0,
                w: 400,
                h: 1032,
            }
        );

        // Missing Fixed monitor fails with MonitorUnavailable (never silently falls back to primary).
        let missing = solve_relative_slot(
            &RelativeSlotInput {
                slot_id: "missing".into(),
                anchor: ResolvedAnchorKind::Monitor {
                    selector: MonitorSelector::Fixed {
                        display_name: r"\\.\DISPLAY99".into(),
                    },
                    on_attach_display_name: None,
                },
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Left,
                    relation: EdgeRelation::Inside,
                    thickness: DockLength::Px(300),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Center,
                    along_offset: DockOffset::Px(0),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 120,
                min_height_px: 120,
            },
            &env,
        );
        assert!(matches!(
            missing,
            Err(RelativeSolveError::MonitorUnavailable(_))
        ));

        // AnyWorkArea rejects a rect spanning the 100px dead gap between DISPLAY1 and DISPLAY3.
        let gap_span = solve_relative_slot(
            &RelativeSlotInput {
                slot_id: "gap".into(),
                anchor: ResolvedAnchorKind::AppObserve {
                    anchor_id: "a".into(),
                    anchor_rect: Rect {
                        x: 2400,
                        y: 100,
                        w: 1000,
                        h: 800,
                    },
                },
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Right,
                    relation: EdgeRelation::Outside,
                    thickness: DockLength::Px(800), // x=3400..4200 spans dead gap & reserved strip
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Center,
                    along_offset: DockOffset::Px(0),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::AnyWorkArea,
                min_width_px: 120,
                min_height_px: 120,
            },
            &env,
        );
        assert!(matches!(gap_span, Err(RelativeSolveError::NoSpace(_))));
    }

    #[test]
    fn inverse_geometry_roundtrips_within_1px_preserving_mode_units_and_rejecting_invalid() {
        let env = dual_monitor_env();
        let anchor_rect = Rect {
            x: 400,
            y: 200,
            w: 1333,
            h: 917,
        };
        let anchor = ResolvedAnchorKind::AppObserve {
            anchor_id: "ed".into(),
            anchor_rect,
        };

        // 1. Edge Outside Percent roundtrip
        let tpl_edge = RelativeGeometry::Edge {
            side: DockSide::Right,
            relation: EdgeRelation::Outside,
            thickness: DockLength::Percent(25.0),
            span: EdgeSpan::Length(DockLength::Percent(60.0)),
            alignment: EdgeAlignment::Center,
            along_offset: DockOffset::Percent(0.0),
            gap: DockLength::Px(8),
        };
        let observed = Rect {
            x: 1749, // gap = 1749 - 1733 = 16
            y: 350,
            w: 444,
            h: 555,
        };
        let inv = invert_relative_geometry(
            "c",
            observed,
            tpl_edge,
            &anchor,
            &RelativeDestination::AnchorMonitor,
            120,
            120,
            &env,
        )
        .unwrap();
        // Mode, side, relation, units preserved:
        assert!(matches!(
            inv,
            RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Outside,
                thickness: DockLength::Percent(_),
                span: EdgeSpan::Length(DockLength::Percent(_)),
                along_offset: DockOffset::Percent(_),
                gap: DockLength::Px(16),
                ..
            }
        ));
        let solved = solve_relative_slot(
            &RelativeSlotInput {
                slot_id: "c".into(),
                anchor: anchor.clone(),
                geometry: inv,
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 120,
                min_height_px: 120,
            },
            &env,
        )
        .unwrap();
        assert!(rect_within_tolerance(solved.rect, observed, 1));

        // 2. Reject wrong side (observed is on the Left while slot is configured Right Outside)
        let wrong_side = Rect {
            x: 50,
            y: 350,
            w: 300,
            h: 500,
        };
        assert!(matches!(
            invert_relative_geometry(
                "c",
                wrong_side,
                tpl_edge,
                &anchor,
                &RelativeDestination::AnchorMonitor,
                120,
                120,
                &env,
            ),
            Err(RelativeInvertError::MisalignedWithEdge(_))
        ));

        // 3. Free mode with allow_overlap: false rejects overlapping observed rect without mutating allow_overlap
        let tpl_free = RelativeGeometry::Free {
            anchor_point: PointFraction { x: 1.0, y: 0.0 },
            self_point: PointFraction { x: 0.0, y: 0.0 },
            offset_x: DockOffset::Px(0),
            offset_y: DockOffset::Px(0),
            width: DockLength::Percent(30.0),
            height: DockLength::Px(400),
            allow_overlap: false,
        };
        let overlapping = Rect {
            x: 1500,
            y: 250,
            w: 400,
            h: 400,
        };
        assert!(matches!(
            invert_relative_geometry(
                "c",
                overlapping,
                tpl_free,
                &anchor,
                &RelativeDestination::AnchorMonitor,
                120,
                120,
                &env,
            ),
            Err(RelativeInvertError::OverlapWithAnchor)
        ));

        // 4. MakeRoom thickness inversion preserves Px vs Percent
        let env_rect = Rect {
            x: 0,
            y: 0,
            w: 1600,
            h: 1000,
        };
        let strip = Rect {
            x: 1200,
            y: 0,
            w: 400,
            h: 1000,
        };
        assert_eq!(
            invert_make_room_thickness(strip, env_rect, DockSide::Right, DockLength::Px(300))
                .unwrap(),
            DockLength::Px(400)
        );
        assert_eq!(
            invert_make_room_thickness(strip, env_rect, DockSide::Right, DockLength::Percent(20.0))
                .unwrap(),
            DockLength::Percent(25.0)
        );
    }

    #[test]
    fn make_room_multi_companion_resolve_skips_sibling_stale_occupied_rects() {
        let mut env = dual_monitor_env();
        let envelope = Rect {
            x: 100,
            y: 100,
            w: 1600,
            h: 1000,
        };
        // Pre-tx occupied rects for both sibling companions in the same MakeRoom group,
        // plus an unrelated slot outside the envelope.
        env.occupied_regions = vec![
            OccupiedRegion {
                owner_id: "left_1".into(),
                rect: Rect {
                    x: 100,
                    y: 100,
                    w: 250,
                    h: 1000,
                },
                allow_overlap: false,
            },
            OccupiedRegion {
                owner_id: "left_2".into(),
                rect: Rect {
                    x: 350,
                    y: 100,
                    w: 250,
                    h: 1000,
                },
                allow_overlap: false,
            },
            OccupiedRegion {
                owner_id: "unrelated".into(),
                rect: Rect {
                    x: 2000,
                    y: 100,
                    w: 300,
                    h: 600,
                },
                allow_overlap: false,
            },
        ];

        // Resize left_1 wider (250 -> 360), so its new strip overlaps left_2's stale pre-tx rect
        // while left_2 shifts inward atomically in the same MakeRoom group solve.
        let sol = solve_make_room_group(
            &MakeRoomGroupInput {
                anchor_id: "ide".into(),
                accepted_envelope: envelope,
                split_precedence: MakeRoomSplitPrecedence::TopBottomFirst,
                min_target_width_px: 480,
                min_target_height_px: 320,
                companions: vec![
                    MakeRoomCompanionInput {
                        slot_id: "left_1".into(),
                        geometry: RelativeGeometry::Edge {
                            side: DockSide::Left,
                            relation: EdgeRelation::Inside,
                            thickness: DockLength::Px(360),
                            span: EdgeSpan::Stretch,
                            alignment: EdgeAlignment::Start,
                            along_offset: DockOffset::Px(0),
                            gap: DockLength::Px(0),
                        },
                        destination: RelativeDestination::AnchorMonitor,
                        min_width_px: 120,
                        min_height_px: 120,
                    },
                    MakeRoomCompanionInput {
                        slot_id: "left_2".into(),
                        geometry: RelativeGeometry::Edge {
                            side: DockSide::Left,
                            relation: EdgeRelation::Inside,
                            thickness: DockLength::Px(250),
                            span: EdgeSpan::Stretch,
                            alignment: EdgeAlignment::Start,
                            along_offset: DockOffset::Px(0),
                            gap: DockLength::Px(0),
                        },
                        destination: RelativeDestination::AnchorMonitor,
                        min_width_px: 120,
                        min_height_px: 120,
                    },
                ],
            },
            &env,
        )
        .expect("sibling stale occupied rects in the same MakeRoom group must not self-collide");

        assert_eq!(sol.companions[0].rect.x, 100);
        assert_eq!(sol.companions[0].rect.w, 360);
        assert_eq!(sol.companions[1].rect.x, 460);
        assert_eq!(sol.companions[1].rect.w, 250);
        assert_eq!(sol.target_interior.x, 710);
        assert_eq!(sol.target_interior.w, 990);
    }

    #[test]
    fn invert_relative_geometry_skips_self_occupied_region_but_rejects_other_slot() {
        let mut env = dual_monitor_env();
        let anchor_rect = Rect {
            x: 400,
            y: 200,
            w: 1200,
            h: 800,
        };
        let anchor = ResolvedAnchorKind::AppObserve {
            anchor_id: "ide".into(),
            anchor_rect,
        };
        let tpl_edge = RelativeGeometry::Edge {
            side: DockSide::Right,
            relation: EdgeRelation::Outside,
            thickness: DockLength::Px(300),
            span: EdgeSpan::Stretch,
            alignment: EdgeAlignment::Start,
            along_offset: DockOffset::Px(0),
            gap: DockLength::Px(8),
        };
        let observed = Rect {
            x: 1608,
            y: 200,
            w: 360,
            h: 800,
        };
        // Live worker env contains the slot's own current occupied rect.
        env.occupied_regions = vec![OccupiedRegion {
            owner_id: "comp_right".into(),
            rect: observed,
            allow_overlap: false,
        }];
        let inv = invert_relative_geometry(
            "comp_right",
            observed,
            tpl_edge,
            &anchor,
            &RelativeDestination::AnchorMonitor,
            120,
            120,
            &env,
        )
        .expect("capture/inversion must skip the slot's own occupied region");
        assert!(matches!(
            inv,
            RelativeGeometry::Edge {
                thickness: DockLength::Px(360),
                ..
            }
        ));

        // A real collision with a DIFFERENT slot must still be rejected.
        env.occupied_regions.push(OccupiedRegion {
            owner_id: "other_slot".into(),
            rect: Rect {
                x: 1700,
                y: 200,
                w: 300,
                h: 400,
            },
            allow_overlap: false,
        });
        assert!(matches!(
            invert_relative_geometry(
                "comp_right",
                observed,
                tpl_edge,
                &anchor,
                &RelativeDestination::AnchorMonitor,
                120,
                120,
                &env,
            ),
            Err(RelativeInvertError::NotRepresentable(_))
        ));
    }
}
