//! Window snapping, multi-zone union drops, unsnap restore, auto-snap, and Snap Assist.

use super::settings::normalize_path_key;
use super::{inactive_result, ok, CommandContext};
use crate::api::dto::RectDto;
use crate::api::state::Inner;
use crate::api::ApiError;
use crate::core::config::AppConfig;
use crate::platform::native::NativeNotifier;
use serde_json::Value;

/// Ids of the zones intersecting `rect` (strict overlap on both axes),
/// in zone order. Extracted from the span validation so `MoveWindowUnion`
/// recording and the snap-assist exclusion share the exact same set.
pub(super) fn intersecting_zone_ids(
    rect: crate::core::engine_core::Rect,
    zones: &[crate::platform::native::OverlayZone],
) -> Vec<i32> {
    zones
        .iter()
        .filter(|zone| {
            let z = zone.rect;
            rect.x < z.x + z.w
                && z.x < rect.x + rect.w
                && rect.y < z.y + z.h
                && z.y < rect.y + rect.h
        })
        .map(|zone| zone.id)
        .collect()
}

/// Bounding-box union of the zones whose ids are in `ids`; `None` when
/// no listed zone exists in `zones`.
pub(super) fn zones_bbox(
    zones: &[crate::platform::native::OverlayZone],
    ids: &[i32],
) -> Option<crate::core::engine_core::Rect> {
    let mut bbox: Option<crate::core::engine_core::Rect> = None;
    for zone in zones {
        if ids.contains(&zone.id) {
            bbox = Some(match bbox {
                None => zone.rect,
                Some(b) => crate::core::engine_core::zones_span_union(b, zone.rect),
            });
        }
    }
    bbox
}

/// Bounding-box union over `(id, rect)` pairs (the `compute_zones`
/// shape) — the applied-profile counterpart of [`zones_bbox`].
pub(super) fn rects_bbox_for_ids(
    zones: &[(i32, crate::core::engine_core::Rect)],
    ids: &[i32],
) -> Option<crate::core::engine_core::Rect> {
    let mut bbox: Option<crate::core::engine_core::Rect> = None;
    for (id, rect) in zones {
        if ids.contains(id) {
            bbox = Some(match bbox {
                None => *rect,
                Some(b) => crate::core::engine_core::zones_span_union(b, *rect),
            });
        }
    }
    bbox
}

/// Whether `target` equals (within ±2 px per edge) the bounding-box union
/// of the zones intersecting it (F6 span validation). Pure so the accept /
/// reject decision is testable without moving a real window. The ±2px
/// per-edge tolerance is normative — not literal equality.
pub(super) fn union_rect_matches_zones(
    target: crate::core::engine_core::Rect,
    zones: &[crate::platform::native::OverlayZone],
) -> bool {
    let ids = intersecting_zone_ids(target, zones);
    let Some(bbox) = zones_bbox(zones, &ids) else {
        return false;
    };
    (target.x - bbox.x).abs() <= 2
        && (target.y - bbox.y).abs() <= 2
        && ((target.x + target.w) - (bbox.x + bbox.w)).abs() <= 2
        && ((target.y + target.h) - (bbox.y + bbox.h)).abs() <= 2
}

/// First zone (in profile order) whose assignment resolves to `exe_path`,
/// with its pixel rect (F7). Pure: matching goes through
/// `engine::resolve_zone_paths` against the single running path, so a
/// path-assigned zone matches only on exact (normalized) equality and an
/// exe-only zone matches on basename — the same strict rules Apply uses.
pub(super) fn auto_snap_zone_for_path(
    cfg: &AppConfig,
    exe_path: &str,
    area: crate::core::engine_core::Rect,
) -> Option<(String, crate::core::engine_core::Rect, i32)> {
    let running = [exe_path.to_string()];
    let normalized_exe = normalize_path_key(exe_path);
    for zone in &cfg.active().zones {
        let candidates = match crate::platform::win32::resolve_zone_paths(zone, &running) {
            crate::platform::win32::ZoneResolution::Resolved { candidates, .. } => candidates,
            _ => continue,
        };
        if candidates
            .iter()
            .any(|c| normalize_path_key(c) == normalized_exe)
        {
            let rect = crate::core::engine_core::zone_pixels(zone, area);
            return Some((zone.label.clone(), rect, zone.id));
        }
    }
    None
}

/// F7 auto-snap execution: snap `hwnd` into its assigned zone in the
/// APPLIED profile. Returns whether the window was snapped. Every
/// failure path (disabled, setting off, elevation-blocked, unknown exe,
/// no matching zone) returns `false` so the native side drops the hwnd
/// from `attempted` and it becomes eligible again on the next SHOW.
pub(super) fn auto_snap_window(inner: &mut Inner, hwnd: isize) -> bool {
    if !inner.layout_enabled
        || !inner.draft.settings.auto_snap_new_windows
        || inner.dock_protected_hwnds().contains(&hwnd)
    {
        return false;
    }
    let h = windows::Win32::Foundation::HWND(hwnd as *mut _);
    if crate::platform::win32::elevation_blocks(h) {
        inner.log(
            "warn",
            format!("Skipped auto-snap for elevated window {hwnd}"),
        );
        return false;
    }
    let pid = crate::platform::win32::window_pid(h);
    let class_name = crate::platform::win32::window_class_name(h);
    if crate::platform::web_panel::is_web_panel_host_window(pid, &class_name) {
        return false;
    }
    let Some(exe_path) = crate::platform::win32::process_path(pid) else {
        return false;
    };
    // Resolve against the APPLIED profile, not the draft's active one.
    let applied = inner.applied_profile.clone();
    let mut cfg = inner.draft.clone();
    cfg.active_profile = applied.clone();
    let Ok(area) = inner.effective_work_area_for_tiling() else {
        inner.log(
            "info",
            format!("Deferred auto-snap for window {hwnd}: dock relayout in progress"),
        );
        return false;
    };
    let (label, rect, zone_ids) = match auto_snap_zone_for_path(&cfg, &exe_path, area) {
        Some((label, rect, zone_id)) => (label, rect, vec![zone_id]),
        None => {
            // Last-known-zone fallback (assignment always wins): when the
            // setting is on, snap into the bounding-box union of the zone
            // set this app was last snapped into under the applied
            // profile. Every remembered id must still exist there.
            if !inner.draft.settings.last_known_zone_snap {
                return false;
            }
            let app_key = crate::api::last_zones::app_key_for_path(&exe_path);
            inner.ensure_last_zones_loaded();
            let Some(remembered) = inner.last_zones.lookup(&applied, &app_key) else {
                return false;
            };
            if remembered.is_empty()
                || !remembered
                    .iter()
                    .all(|id| cfg.active().zones.iter().any(|z| z.id == *id))
            {
                return false;
            }
            let computed = crate::core::engine_core::compute_zones(cfg.active(), area);
            let Some(bbox) = rects_bbox_for_ids(&computed, &remembered) else {
                return false;
            };
            (format!("last zone(s) {remembered:?}"), bbox, remembered)
        }
    };
    // F4: remember the pre-snap rect (first-seen only) before the move.
    inner.unsnap_cache.record(hwnd);
    if crate::platform::win32::window_has_sizebox(h) {
        crate::platform::win32::move_window_with_retries(
            h,
            rect,
            inner.draft.settings.dwm_snap_retries,
        );
    } else {
        // Non-resizable window: move-only, keep size (F7).
        crate::platform::win32::move_window_keep_size(h, rect.x, rect.y);
    }
    inner.log(
        "info",
        format!("Auto-snapped window {hwnd} into zone {label}"),
    );
    // Record on assignment-success AND fallback-success (the fallback
    // re-records the same set, refreshing its eviction recency).
    inner.record_last_zone(&applied, hwnd, &zone_ids);
    true
}

/* ------------------------- snap assist (worker) ------------------------- */

/// Facts about one enumerated real window for the snap-assist decision.
/// Gathered on the worker from `enumerate_real_windows` (visible,
/// non-tool, above the minimum size) plus the cloaked/iconic/elevation
/// probes the pure helpers need. Pure helpers below take these facts so
/// the whole occupancy/candidate matrix is unit-testable without Win32.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct AssistWindowFact {
    pub(super) hwnd: isize,
    pub(super) pid: u32,
    pub(super) rect: crate::core::engine_core::Rect,
    pub(super) title: String,
    pub(super) exe_name: String,
    pub(super) cloaked: bool,
    pub(super) iconic: bool,
    /// Target elevated while we are not (`engine::elevation_blocks`):
    /// such windows are never offered as candidates, but they DO count
    /// toward occupancy (they physically cover space).
    pub(super) elevation_blocked: bool,
}

/// Own-process test mirroring `native_loop::is_own_pid`: pid 0 (query
/// failed) never counts as own.
pub(super) fn assist_is_own(pid: u32, own_pid: u32) -> bool {
    pid != 0 && pid == own_pid
}

/// Eligible snap-assist candidates in enumeration (Z-)order, capped at
/// 6: visible real windows that are not minimized, not cloaked, not
/// ours, not elevation-blocked, and not the just-snapped window.
pub(super) fn assist_candidates(
    facts: &[AssistWindowFact],
    just_snapped: isize,
    own_pid: u32,
    excluded_hwnds: &std::collections::HashSet<isize>,
) -> Vec<crate::platform::native::AssistCandidate> {
    facts
        .iter()
        .filter(|f| {
            !f.cloaked
                && !f.iconic
                && !f.elevation_blocked
                && f.pid != 0
                && !assist_is_own(f.pid, own_pid)
                && f.hwnd != just_snapped
                && !excluded_hwnds.contains(&f.hwnd)
        })
        .take(6)
        .map(|f| crate::platform::native::AssistCandidate {
            hwnd: f.hwnd,
            exe_name: f.exe_name.clone(),
            title: f.title.clone(),
        })
        .collect()
}

/// Whether any window of the occupancy population covers `zone_rect`:
/// its centre lies inside the zone, OR it intersects the zone with
/// intersection area > 50% of the ZONE's area (degenerate zones with
/// area <= 0 skip the intersection test). The population is every
/// enumerated visible real window except cloaked, iconic/minimized,
/// own-pid and the just-snapped window; elevated windows count.
pub(super) fn assist_zone_occupied(
    zone_rect: crate::core::engine_core::Rect,
    facts: &[AssistWindowFact],
    just_snapped: isize,
    own_pid: u32,
    excluded_hwnds: &std::collections::HashSet<isize>,
) -> bool {
    let zone_area = zone_rect.w as i64 * zone_rect.h as i64;
    facts.iter().any(|f| {
        if f.cloaked
            || f.iconic
            || f.hwnd == just_snapped
            || excluded_hwnds.contains(&f.hwnd)
            || assist_is_own(f.pid, own_pid)
        {
            return false;
        }
        let cx = f.rect.x + f.rect.w / 2;
        let cy = f.rect.y + f.rect.h / 2;
        if cx >= zone_rect.x
            && cx < zone_rect.x + zone_rect.w
            && cy >= zone_rect.y
            && cy < zone_rect.y + zone_rect.h
        {
            return true;
        }
        if zone_area <= 0 {
            return false;
        }
        let ix = (f.rect.x + f.rect.w).min(zone_rect.x + zone_rect.w) - f.rect.x.max(zone_rect.x);
        let iy = (f.rect.y + f.rect.h).min(zone_rect.y + zone_rect.h) - f.rect.y.max(zone_rect.y);
        if ix <= 0 || iy <= 0 {
            return false;
        }
        2 * (ix as i64 * iy as i64) > zone_area
    })
}

/// Drag zones that are neither excluded (the just-snapped target zone /
/// intersecting span set — defense in depth on top of occupancy) nor
/// occupied, in zone order.
pub(super) fn empty_assist_zones(
    zones: &[crate::platform::native::OverlayZone],
    facts: &[AssistWindowFact],
    just_snapped: isize,
    own_pid: u32,
    excluded_ids: &[i32],
    excluded_hwnds: &std::collections::HashSet<isize>,
) -> Vec<crate::platform::native::OverlayZone> {
    zones
        .iter()
        .filter(|z| !excluded_ids.contains(&z.id))
        .filter(|z| !assist_zone_occupied(z.rect, facts, just_snapped, own_pid, excluded_hwnds))
        .cloned()
        .collect()
}

/// Pure snap-assist decision: `Some((target_zone, target_rect,
/// candidates))` only when the setting is on, the layout is enabled,
/// at least one candidate exists, and at least one empty zone remains.
/// The target is the first empty zone by zone order.
#[allow(clippy::too_many_arguments)]
pub(super) fn compute_assist_payload(
    snap_assist_on: bool,
    layout_enabled: bool,
    zones: &[crate::platform::native::OverlayZone],
    facts: &[AssistWindowFact],
    just_snapped: isize,
    own_pid: u32,
    excluded_ids: &[i32],
    excluded_hwnds: &std::collections::HashSet<isize>,
) -> Option<(
    i32,
    crate::core::engine_core::Rect,
    Vec<crate::platform::native::AssistCandidate>,
)> {
    if !snap_assist_on || !layout_enabled {
        return None;
    }
    let candidates = assist_candidates(facts, just_snapped, own_pid, excluded_hwnds);
    if candidates.is_empty() {
        return None;
    }
    let empties = empty_assist_zones(
        zones,
        facts,
        just_snapped,
        own_pid,
        excluded_ids,
        excluded_hwnds,
    );
    let target = empties.first()?;
    Some((target.id, target.rect, candidates))
}

/// Shell/desktop window classes that must never count as assist
/// candidates or occupants: the desktop itself (Progman/WorkerW cover
/// the whole screen and would mark every zone occupied) and the
/// taskbar. Mirrors the auto-snap excluded classes in `native_loop`.
pub(super) fn assist_shell_class_excluded(class: &str) -> bool {
    ["Progman", "WorkerW", "Shell_TrayWnd"]
        .iter()
        .any(|c| class.eq_ignore_ascii_case(c))
}

/// Gather assist facts from the live desktop (worker thread).
pub(super) fn gather_assist_facts(min_px: i32) -> Vec<AssistWindowFact> {
    crate::platform::win32::enumerate_real_windows(min_px)
        .into_iter()
        .filter(|w| !assist_shell_class_excluded(&w.class))
        .map(|w| {
            let h = windows::Win32::Foundation::HWND(w.hwnd as *mut _);
            let exe_name = w
                .process_path
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or("")
                .to_string();
            AssistWindowFact {
                hwnd: w.hwnd,
                pid: w.pid,
                rect: w.rect,
                title: w.title,
                exe_name,
                cloaked: crate::platform::win32::is_cloaked(h),
                iconic: crate::platform::win32::is_iconic(h),
                elevation_blocked: crate::platform::win32::elevation_blocks(h),
            }
        })
        .collect()
}

/// Worker snap-assist trigger, called at the MoveWindow/MoveWindowUnion
/// success points only (zone found / union validated + move issued).
/// Sends `ShowSnapAssist` when the pure decision yields a payload.
pub(super) fn maybe_show_snap_assist(
    inner: &Inner,
    notifier: &NativeNotifier,
    zones: &[crate::platform::native::OverlayZone],
    anchor: crate::core::engine_core::Rect,
    excluded_ids: &[i32],
    just_snapped: isize,
) {
    let facts = gather_assist_facts(inner.draft.settings.min_window_px);
    let excluded_hwnds = inner.dock_protected_hwnds();
    let Some((target_zone, target_rect, candidates)) = compute_assist_payload(
        inner.draft.settings.snap_assist,
        inner.layout_enabled,
        zones,
        &facts,
        just_snapped,
        std::process::id(),
        excluded_ids,
        excluded_hwnds,
    ) else {
        return;
    };
    tracing::info!(
        target_zone,
        candidates = candidates.len(),
        "snap assist offered after drag-snap"
    );
    notifier.show_snap_assist(anchor, target_zone, target_rect, candidates);
}

pub(super) fn move_window(
    hwnd: isize,
    zone_id: i32,
    from_assist: bool,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    if !inner.layout_enabled {
        return Ok(inactive_result(inner));
    }
    if inner.dock_protected_hwnds().contains(&hwnd) {
        return ok();
    }
    // Use the same geometry the overlay displayed (Inner::drag_zones),
    // otherwise a Home select can make the drop snap to a different
    // profile's rectangles than the ones the user saw highlighted.
    // The native cached rectangle is NEVER used here: the worker
    // re-derives it from authoritative state at release time and only
    // the selected zone_id crosses the native → worker boundary.
    if inner.effective_work_area_for_tiling().is_err() {
        inner.log("info", "Deferred drag-snap until dock relayout settles");
        return ok();
    }
    let zones = inner.drag_zones();
    if let Some(zone) = zones.iter().find(|z| z.id == zone_id) {
        let target_rect = zone.rect;
        // F4: remember the pre-snap rect (first-seen only) before
        // the move so a later unsnap can restore this size.
        inner.unsnap_cache.record(hwnd);
        crate::platform::win32::move_window_with_retries(
            windows::Win32::Foundation::HWND(hwnd as *mut _),
            target_rect,
            inner.draft.settings.dwm_snap_retries,
        );
        // Last-known-zone memory + snap assist at the success
        // point (zone found + move issued), under the SELECTED
        // profile whose geometry resolved the drop.
        let selected = inner.selected_profile.clone();
        inner.record_last_zone(&selected, hwnd, &[zone_id]);
        if !from_assist {
            maybe_show_snap_assist(inner, &ctx.notifier, &zones, target_rect, &[zone_id], hwnd);
        }
    } else {
        tracing::warn!(zone_id, "drag release referenced an unknown zone");
    }
    ok()
}

pub(super) fn restore_unsnap(hwnd: isize, inner: &mut Inner) -> Result<Value, ApiError> {
    if inner.dock_protected_hwnds().contains(&hwnd) {
        return ok();
    }
    // F4 drop-outside restore: setting on + cache entry + not
    // elevation-blocked → restore the cached size keeping the
    // current top-left and consume the entry. Every other case
    // is a no-op (entry retained).
    if inner.draft.settings.restore_unsnap_size && inner.unsnap_cache.contains(hwnd) {
        let h = windows::Win32::Foundation::HWND(hwnd as *mut _);
        if crate::platform::win32::elevation_blocks(h) {
            tracing::warn!(
                hwnd,
                "skipping unsnap restore for elevated window; cached size kept"
            );
            inner.log(
                "warn",
                format!("Skipped unsnap restore for elevated window {hwnd}"),
            );
        } else if let Some(cached) = inner.unsnap_cache.peek(hwnd) {
            // Peek first: only consume the entry after a successful
            // restore, so a failed placement keeps it for a retry.
            if crate::platform::win32::restore_window_size_keep_top_left(h, cached) {
                inner.unsnap_cache.remove(hwnd);
                inner.log("info", format!("Restored unsnapped window {hwnd} size"));
            } else {
                inner.log(
                    "warn",
                    format!("Unsnapped window {hwnd} restore failed; cached size kept"),
                );
            }
        }
    }
    ok()
}

pub(super) fn unsnap_consumed(hwnd: isize, inner: &mut Inner) -> Result<Value, ApiError> {
    // Stale-entry drop (drag start found the window no longer
    // snapped): remove the worker cache entry so the next
    // successful command's mirror re-push cannot resurrect it.
    // Idempotent — an absent entry is still ok.
    inner.unsnap_cache.remove(hwnd);
    ok()
}

pub(super) fn move_window_union(
    hwnd: isize,
    rect: RectDto,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    if !inner.layout_enabled {
        return Ok(inactive_result(inner));
    }
    if inner.dock_protected_hwnds().contains(&hwnd) {
        return ok();
    }
    // F6: validate against the same authoritative geometry the
    // overlay displayed (selected profile via drag_zones).
    let target = crate::core::engine_core::Rect {
        x: rect.x,
        y: rect.y,
        w: rect.w,
        h: rect.h,
    };
    if inner.effective_work_area_for_tiling().is_err() {
        inner.log("info", "Deferred span-snap until dock relayout settles");
        return ok();
    }
    let zones = inner.drag_zones();
    if !union_rect_matches_zones(target, &zones) {
        tracing::warn!(
            hwnd,
            rect = ?target,
            "span drop rejected: rect is not the bounding box of intersecting zones"
        );
        inner.log(
            "warn",
            "Span drop rejected: target does not match zone bounding box",
        );
        return ok();
    }
    inner.unsnap_cache.record(hwnd);
    crate::platform::win32::move_window_with_retries(
        windows::Win32::Foundation::HWND(hwnd as *mut _),
        target,
        inner.draft.settings.dwm_snap_retries,
    );
    // Last-known-zone memory + snap assist at the success point
    // (union validated + move issued), under the SELECTED
    // profile with the extracted intersecting zone-id set.
    let intersecting = intersecting_zone_ids(target, &zones);
    let selected = inner.selected_profile.clone();
    inner.record_last_zone(&selected, hwnd, &intersecting);
    maybe_show_snap_assist(inner, &ctx.notifier, &zones, target, &intersecting, hwnd);
    ok()
}

pub(super) fn auto_snap_window_cmd(
    hwnd: isize,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    // F7: snap a newly shown window into its assigned zone in the
    // APPLIED profile. Every failure path replies snapped=false so
    // the native side drops the hwnd from `attempted`.
    let snapped = auto_snap_window(inner, hwnd);
    ctx.notifier.auto_snap_result(hwnd, snapped);
    ok()
}
