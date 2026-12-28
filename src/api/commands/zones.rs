//! Zone CRUD, split/merge, batch/wizard edits, assignment, and undo/redo commands.

use super::{bad_request, not_found, ok, sync_native_after_draft_restore, CommandContext};
use crate::api::dto::{AssignDto, MergeDto, SplitDto, ZoneDto, ZoneGeometryUpdateDto};
use crate::api::state::Inner;
use crate::api::ApiError;
use crate::core::config::Zone;
use serde_json::{json, Value};

/// Percent-rect overlap test for the wizard's non-replace guard (Task
/// 4.5). Edge-touching rects (shared border) do not overlap. Pure so the
/// boundary semantics are testable without a worker.
pub(super) fn rects_overlap(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)) -> bool {
    let (ax, ay, aw, ah) = a;
    let (bx, by, bw, bh) = b;
    ax < bx + bw && bx < ax + aw && ay < by + bh && by < ay + ah
}

pub(super) fn zones_list(inner: &Inner) -> Result<Value, ApiError> {
    let zones: Vec<ZoneDto> = inner
        .draft
        .active()
        .zones
        .iter()
        .map(ZoneDto::from)
        .collect();
    serde_json::to_value(zones).map_err(|e| ApiError::Internal(e.to_string()))
}

pub(super) fn zone_create(zone: ZoneDto, inner: &mut Inner) -> Result<Value, ApiError> {
    let mut z: Zone = zone.into();
    z.gap = crate::core::config::clamp_gap(z.gap);
    let next = inner
        .draft
        .active()
        .zones
        .iter()
        .map(|z| z.id)
        .max()
        .unwrap_or(0)
        + 1;
    z.id = next;
    inner.draft.active_mut().zones.push(z.clone());
    inner.selected_zone = next;
    inner.push_history();
    inner.log("info", format!("Created zone {next}"));
    serde_json::to_value(ZoneDto::from(&z)).map_err(|e| ApiError::Internal(e.to_string()))
}

pub(super) fn zone_update(id: i32, zone: ZoneDto, inner: &mut Inner) -> Result<Value, ApiError> {
    let mut z: Zone = zone.into();
    z.gap = crate::core::config::clamp_gap(z.gap);
    z.id = id;
    let zones = &mut inner.draft.active_mut().zones;
    let slot = zones
        .iter_mut()
        .find(|z| z.id == id)
        .ok_or_else(|| not_found("zone"))?;
    *slot = z.clone();
    inner.push_history();
    serde_json::to_value(ZoneDto::from(&z)).map_err(|e| ApiError::Internal(e.to_string()))
}

pub(super) fn zone_gap_set_all(gap: i32, inner: &mut Inner) -> Result<Value, ApiError> {
    let gap = crate::core::config::clamp_gap(gap);
    for zone in &mut inner.draft.active_mut().zones {
        zone.gap = gap;
    }
    // Exactly ONE history entry for the whole profile (no-op when
    // nothing changed, like every other mutating command), so a
    // single Undo restores every zone's previous gap.
    inner.push_history();
    inner.log("info", format!("Set all zone gaps to {gap}"));
    ok()
}

pub(super) fn zones_batch_update(
    updates: Vec<ZoneGeometryUpdateDto>,
    inner: &mut Inner,
) -> Result<Value, ApiError> {
    {
        let zones = &mut inner.draft.active_mut().zones;
        // Validate every id before touching anything: a single unknown
        // id must leave the draft completely unchanged (no partial
        // mutation) and must not create an undo point.
        for u in &updates {
            if !zones.iter().any(|z| z.id == u.id) {
                return Err(not_found("zone"));
            }
        }
        for u in &updates {
            if let Some(z) = zones.iter_mut().find(|z| z.id == u.id) {
                z.x = u.x;
                z.y = u.y;
                z.w = u.w;
                z.h = u.h;
            }
        }
    }
    // One history entry for the entire batch, regardless of how many
    // zones were affected. `push_history` is a no-op when nothing
    // actually changed, matching every other mutating command.
    inner.push_history();
    let updated: Vec<ZoneDto> = updates
        .iter()
        .map(|u| {
            inner
                .draft
                .active()
                .zones
                .iter()
                .find(|z| z.id == u.id)
                .map(ZoneDto::from)
                .unwrap()
        })
        .collect();
    serde_json::to_value(updated).map_err(|e| ApiError::Internal(e.to_string()))
}

pub(super) fn wizard_apply(
    template_zones: Vec<ZoneDto>,
    replace: bool,
    inner: &mut Inner,
) -> Result<Value, ApiError> {
    // Validate everything before touching the draft (Task 4.5):
    // a rejected template leaves zones and history untouched.
    if template_zones.is_empty() {
        let e = bad_request("wizard template has no zones");
        inner.log("error", format!("wizard apply failed: {e}"));
        return Err(e);
    }
    if !replace {
        let existing = &inner.draft.active().zones;
        for t in &template_zones {
            if let Some(z) = existing
                .iter()
                .find(|z| rects_overlap((t.x, t.y, t.w, t.h), (z.x, z.y, z.w, z.h)))
            {
                let e = bad_request(format!(
                "template zone \"{}\" overlaps existing zone \"{}\" — enable Replace or move the existing zone",
                t.label, z.label
            ));
                inner.log("error", format!("wizard apply failed: {e}"));
                return Err(e);
            }
        }
    }
    let zones = &mut inner.draft.active_mut().zones;
    let mut next_id = zones.iter().map(|z| z.id).max().unwrap_or(0) + 1;
    let mut selected = -1;
    if replace && !zones.is_empty() {
        // Reuse the first zone in place (geometry + label + gap,
        // mirroring the old GUI sequence's ZoneUpdate), delete
        // the rest, then create the remaining template zones.
        // Fix 3: Zone 1 takes the template gap like zones 2+
        // (uniform "replace with template"), instead of keeping
        // its old gap.
        let first = &template_zones[0];
        zones[0].x = first.x;
        zones[0].y = first.y;
        zones[0].w = first.w;
        zones[0].h = first.h;
        zones[0].label = first.label.clone();
        zones[0].gap = crate::core::config::clamp_gap(first.gap);
        selected = zones[0].id;
        zones.drain(1..);
        for t in template_zones.iter().skip(1) {
            let mut z: Zone = t.clone().into();
            z.gap = crate::core::config::clamp_gap(z.gap);
            z.id = next_id;
            next_id += 1;
            selected = z.id;
            zones.push(z);
        }
    } else {
        for t in &template_zones {
            let mut z: Zone = t.clone().into();
            z.gap = crate::core::config::clamp_gap(z.gap);
            z.id = next_id;
            next_id += 1;
            selected = z.id;
            zones.push(z);
        }
    }
    let count = zones.len();
    inner.selected_zone = selected;
    // One history entry for the whole template (no-op when the
    // resulting draft is unchanged, like every other command).
    inner.push_history();
    inner.log("info", format!("Applied wizard template ({count} zones)"));
    ok()
}

pub(super) fn zone_delete(id: i32, inner: &mut Inner) -> Result<Value, ApiError> {
    let zones = &mut inner.draft.active_mut().zones;
    let pos = zones
        .iter()
        .position(|z| z.id == id)
        .ok_or_else(|| not_found("zone"))?;
    zones.remove(pos);
    if inner.selected_zone == id {
        inner.selected_zone = -1;
    }
    inner.push_history();
    inner.log("info", format!("Deleted zone {id}"));
    ok()
}

pub(super) fn zone_clear(inner: &mut Inner) -> Result<Value, ApiError> {
    let zones = &mut inner.draft.active_mut().zones;
    let count = zones.len();
    zones.clear();
    inner.selected_zone = -1;
    // One history entry for the whole clear (no-op when already
    // empty, like every other mutating command), so Ctrl+Z
    // restores the entire set at once.
    inner.push_history();
    inner.log("info", format!("Cleared {count} zones"));
    ok()
}

pub(super) fn zone_split(id: i32, spec: SplitDto, inner: &mut Inner) -> Result<Value, ApiError> {
    let ratio = spec.ratio.clamp(0.05, 0.95);
    let zones = &mut inner.draft.active_mut().zones;
    let pos = zones
        .iter()
        .position(|z| z.id == id)
        .ok_or_else(|| not_found("zone"))?;
    let original = zones[pos].clone();
    let new_id = zones.iter().map(|z| z.id).max().unwrap_or(0) + 1;
    let mut first = original.clone();
    let mut second = original.clone();
    second.id = new_id;
    if spec.axis.eq_ignore_ascii_case("x") {
        let w1 = original.w * ratio;
        first.w = w1;
        second.x = original.x + w1;
        second.w = original.w - w1;
    } else {
        let h1 = original.h * ratio;
        first.h = h1;
        second.y = original.y + h1;
        second.h = original.h - h1;
    }
    zones[pos] = first.clone();
    zones.insert(pos + 1, second.clone());
    inner.selected_zone = new_id;
    inner.push_history();
    inner.log("info", format!("Split zone {id} into {id} and {new_id}"));
    Ok(json!({
        "first": ZoneDto::from(&first),
        "second": ZoneDto::from(&second),
    }))
}

pub(super) fn zone_merge(spec: MergeDto, inner: &mut Inner) -> Result<Value, ApiError> {
    if spec.source_id == spec.target_id {
        return Err(bad_request("cannot merge a zone into itself"));
    }
    let zones = &mut inner.draft.active_mut().zones;
    let src_pos = zones
        .iter()
        .position(|z| z.id == spec.source_id)
        .ok_or_else(|| not_found("source zone"))?;
    let tgt_pos = zones
        .iter()
        .position(|z| z.id == spec.target_id)
        .ok_or_else(|| not_found("target zone"))?;
    let source = zones[src_pos].clone();
    let mut target = zones[tgt_pos].clone();
    let x = source.x.min(target.x);
    let y = source.y.min(target.y);
    let r = (source.x + source.w).max(target.x + target.w);
    let b = (source.y + source.h).max(target.y + target.h);
    target.x = x;
    target.y = y;
    target.w = r - x;
    target.h = b - y;
    // Remove the higher index first so the other position stays valid.
    let remove_first = src_pos.max(tgt_pos);
    zones.remove(remove_first);
    let keep_pos = src_pos.min(tgt_pos);
    zones[keep_pos] = target.clone();
    if inner.selected_zone == spec.source_id {
        inner.selected_zone = spec.target_id;
    }
    inner.push_history();
    inner.log(
        "info",
        format!("Merged zone {} into {}", spec.source_id, spec.target_id),
    );
    serde_json::to_value(ZoneDto::from(&target)).map_err(|e| ApiError::Internal(e.to_string()))
}

pub(super) fn zone_assign(id: i32, spec: AssignDto, inner: &mut Inner) -> Result<Value, ApiError> {
    let zones = &mut inner.draft.active_mut().zones;
    let z = zones
        .iter_mut()
        .find(|z| z.id == id)
        .ok_or_else(|| not_found("zone"))?;
    // D3: preserve geometry, id and position; reset *all* automation
    // rules to their `Zone::default()` values — including launch mode
    // and the macro key delay, which are application-specific rules too.
    // The application library entry is never touched.
    z.label = spec.label;
    z.exe = spec.exe;
    z.path = spec.path;
    z.launcher_path = spec.launcher_path;
    z.launcher_show_console = spec.launcher_show_console;
    z.launch_mode = crate::core::config::LaunchMode::default();
    z.url.clear();
    z.title_match.clear();
    z.tab_behavior = crate::core::config::TabBehavior::default();
    z.macro_enabled = false;
    z.trigger_title.clear();
    z.macro_text.clear();
    z.notes.clear();
    z.key_delay = crate::core::config::Zone::default().key_delay;
    let dto = ZoneDto::from(&*z);
    inner.push_history();
    inner.log("info", format!("Assigned {} to zone {id}", dto.exe));
    serde_json::to_value(dto).map_err(|e| ApiError::Internal(e.to_string()))
}

pub(super) fn zone_unassign(id: i32, inner: &mut Inner) -> Result<Value, ApiError> {
    let zones = &mut inner.draft.active_mut().zones;
    let z = zones
        .iter_mut()
        .find(|z| z.id == id)
        .ok_or_else(|| not_found("zone"))?;
    // D3: an unassigned zone must be *fully* clean. Reset every
    // automation field to its `Zone::default()` value, mirroring
    // `ZoneAssign` above. A leftover launcher_path would still make
    // `engine_core::launch_spec` return `LaunchSpec::Script` and could
    // execute that script on Apply/hotkey even though the zone shows as
    // unassigned.
    let defaults = crate::core::config::Zone::default();
    z.label.clear();
    z.exe.clear();
    z.path.clear();
    z.launcher_path = defaults.launcher_path;
    z.launcher_show_console = defaults.launcher_show_console;
    z.launch_mode = crate::core::config::LaunchMode::default();
    z.url.clear();
    z.title_match.clear();
    z.tab_behavior = crate::core::config::TabBehavior::default();
    z.macro_enabled = false;
    z.trigger_title.clear();
    z.macro_text.clear();
    z.notes.clear();
    z.key_delay = defaults.key_delay;
    inner.push_history();
    inner.log("info", format!("Cleared assignment on zone {id}"));
    ok()
}

pub(super) fn undo(inner: &mut Inner, ctx: &mut CommandContext<'_>) -> Result<Value, ApiError> {
    if !inner.undo() {
        return Err(bad_request("nothing to undo"));
    }
    // Undo restores a whole draft (settings included) without a
    // save; keep the free-function snapshot mirroring the draft.
    crate::core::config::refresh_loaded_settings(&inner.draft.settings);
    // N2: re-sync native state exactly like Reload.
    sync_native_after_draft_restore(inner, &ctx.notifier);
    inner.log("info", "Undo");
    ok()
}

pub(super) fn redo(inner: &mut Inner, ctx: &mut CommandContext<'_>) -> Result<Value, ApiError> {
    if !inner.redo() {
        return Err(bad_request("nothing to redo"));
    }
    crate::core::config::refresh_loaded_settings(&inner.draft.settings);
    sync_native_after_draft_restore(inner, &ctx.notifier);
    inner.log("info", "Redo");
    ok()
}
