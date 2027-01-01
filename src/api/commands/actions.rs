//! Hotkey and tray `Action` command handling.

use super::profiles::apply_profile;
use super::{
    enable_and_reapply, guard_dirty, inactive_result, not_found, ok,
    reconcile_live_docks_for_config, sync_native_after_draft_restore, CommandContext,
};
use crate::api::state::Inner;
use crate::api::ApiError;
use crate::platform::system::Action;
use serde_json::Value;

/// Handle an `Action` produced by `System::poll()` on the native thread.
pub(super) fn handle_action(
    action: Action,
    inner: &mut Inner,
    ctx: &mut CommandContext<'_>,
) -> Result<Value, ApiError> {
    match action {
        Action::Exit => {
            ctx.shutdown.trigger();
            ok()
        }
        // Tray editor actions never reach the worker (the native loop
        // forwards them to the GPUI side); keep the match exhaustive.
        Action::ShowSettings | Action::OpenEditor => ok(),
        Action::ToggleEnabled => {
            if inner.layout_enabled {
                // enabled → disabled: just flip + notify, no apply (D4).
                inner.layout_enabled = false;
                ctx.notifier.set_toggle_label(false);
                ctx.notifier.rebuild_menu(inner.tray_menu_state());
                // Snap assist must never survive a layout disable.
                ctx.notifier.hide_snap_assist();
                inner.log("info", "Layout disabled (runtime only)");
            } else {
                // disabled → enabled: same re-apply path as the UI Enable
                // command, so the tray and UI verbs behave identically (F6).
                enable_and_reapply(inner, ctx);
            }
            ok()
        }
        Action::DockToggleAll => super::dock::toggle_all_docks(None, inner, ctx),
        Action::DockToggleSlot(slot_id) => super::dock::toggle_dock_slot(slot_id, None, inner, ctx),
        Action::ProfileApply(name) => {
            // Defense in depth: the native loop now sends the guarded
            // `ProfileApply` command, but any other caller of this legacy
            // action must not silently overwrite a dirty draft either (D2).
            guard_dirty(inner, false)?;
            if !inner.draft.profiles.contains_key(&name) {
                inner.log(
                    "error",
                    format!("apply profile {name} failed: profile not found"),
                );
                return Err(not_found("profile"));
            }
            if !inner.layout_enabled {
                inner.selected_profile = name.clone();
                ctx.notifier.rebuild_menu(inner.tray_menu_state());
                inner.record_apply_inactive();
                return Ok(inactive_result(inner));
            }
            let next_dock = inner.draft.dock.clone();
            super::validate_dock_for_apply(&next_dock)?;
            inner.selected_profile = name.clone();
            reconcile_live_docks_for_config(
                inner,
                &ctx.notifier,
                &ctx.shutdown,
                &next_dock,
                false,
                std::time::Instant::now(),
                true,
            );
            let result = match apply_profile(inner, &name, false) {
                Ok(result) => result,
                Err(e) => {
                    inner.log("error", format!("apply profile {name} failed: {e}"));
                    return Err(e);
                }
            };
            // F5 HUD: show the profile name + mini zone preview after a
            // successful apply on this direct-Action path. (The native
            // loop routes tray clicks and profile hotkeys through the
            // guarded ProfileApply command and shows the HUD itself on
            // the Ok reply; GUI Apply never shows it.)
            let hud_zones: Vec<crate::core::ui_core::geometry::RectPct> = inner
                .draft
                .profiles
                .get(&name)
                .map(|p| {
                    p.zones
                        .iter()
                        .map(|z| crate::core::ui_core::geometry::RectPct {
                            x: z.x,
                            y: z.y,
                            w: z.w,
                            h: z.h,
                        })
                        .collect()
                })
                .unwrap_or_default();
            ctx.notifier.show_profile_hud(&name, hud_zones);
            // Feature A: flash the applied zones alongside the HUD on
            // this direct-Action path (GUI Apply never shows either).
            ctx.notifier.flash_zones();
            ctx.notifier.rebuild_menu(inner.tray_menu_state());
            Ok(serde_json::to_value(result).map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        Action::Reload => {
            inner.reload_from_disk();
            inner.dock_runtime.clear_runtime_overrides();
            let reloaded_dock = inner.draft.dock.clone();
            if let Err(e) = reloaded_dock.validate_strict() {
                inner.log(
                    "error",
                    format!("Reloaded dock configuration failed strict validation: {e}"),
                );
            } else {
                reconcile_live_docks_for_config(
                    inner,
                    &ctx.notifier,
                    &ctx.shutdown,
                    &reloaded_dock,
                    true,
                    std::time::Instant::now(),
                    true,
                );
            }
            // every full-state refresh the native side caches (§3.3 step 4).
            sync_native_after_draft_restore(inner, &ctx.notifier);
            inner.log("info", "Reloaded config from disk");
            ok()
        }
        Action::LaunchApp(i) => {
            if !inner.layout_enabled {
                return Ok(inactive_result(inner));
            }
            let mut cfg = inner.draft.clone();
            cfg.active_profile = inner.selected_profile.clone();
            if let Some(z) = cfg.active().zones.get(i).cloned() {
                let Ok(area) = inner.effective_work_area_for_tiling() else {
                    inner.log("warn", "Deferred hotkey launch until dock relayout settles");
                    return ok();
                };
                let rect = crate::core::engine_core::zone_pixels(&z, area);
                let execution = crate::platform::win32::execute_zone_with_config(
                    &z,
                    rect,
                    &cfg,
                    true,
                    inner.dock_ownership.protected_hwnds(),
                    &mut inner.unsnap_cache,
                );
                // Last-known-zone memory on success, under the SELECTED
                // profile (the one whose zone geometry was used).
                if let crate::platform::win32::ZoneExecution::Snapped { hwnd, .. } = &execution {
                    let snapped_hwnd = *hwnd;
                    let selected = inner.selected_profile.clone();
                    inner.record_last_zone(&selected, snapped_hwnd, &[z.id]);
                }
                if execution.is_success() {
                    inner.log("info", execution.message().to_string());
                } else {
                    tracing::warn!(message = execution.message(), "hotkey launch failed");
                    // Hotkey-initiated: the reply is dropped native-side, so
                    // the snapshot log (Console tab) is the user channel.
                    inner.log(
                        "error",
                        format!("hotkey launch failed: {}", execution.message()),
                    );
                }
            }
            ok()
        }
        Action::Retile => {
            if !inner.layout_enabled {
                return Ok(inactive_result(inner));
            }
            let mut cfg = inner.draft.clone();
            cfg.active_profile = inner.selected_profile.clone();
            let Ok(area) = inner.effective_work_area_for_tiling() else {
                inner.dock_runtime.deferred_tiling_op =
                    Some(crate::api::dock::DeferredTilingOp::Retile);
                inner.log("info", "Deferred retile until dock relayout settles");
                return ok();
            };
            crate::platform::win32::retile(
                &cfg,
                area,
                inner.dock_ownership.protected_hwnds(),
                &mut inner.unsnap_cache,
            );
            ok()
        }
        Action::CycleNext => {
            if !inner.layout_enabled {
                return Ok(inactive_result(inner));
            }
            let mut cfg = inner.draft.clone();
            cfg.active_profile = inner.selected_profile.clone();
            let selected = inner.selected_profile.clone();
            let Ok(area) = inner.effective_work_area_for_tiling() else {
                inner.log("info", "Deferred zone cycle until dock relayout settles");
                return ok();
            };
            if let Some((hwnd, zone_id)) = crate::platform::win32::cycle_zone(
                &cfg,
                area,
                inner.dock_ownership.protected_hwnds(),
                true,
                &mut inner.unsnap_cache,
            ) {
                inner.record_last_zone(&selected, hwnd, &[zone_id]);
            }
            ok()
        }
        Action::CyclePrev => {
            if !inner.layout_enabled {
                return Ok(inactive_result(inner));
            }
            let mut cfg = inner.draft.clone();
            cfg.active_profile = inner.selected_profile.clone();
            let selected = inner.selected_profile.clone();
            let Ok(area) = inner.effective_work_area_for_tiling() else {
                inner.log("info", "Deferred zone cycle until dock relayout settles");
                return ok();
            };
            if let Some((hwnd, zone_id)) = crate::platform::win32::cycle_zone(
                &cfg,
                area,
                inner.dock_ownership.protected_hwnds(),
                false,
                &mut inner.unsnap_cache,
            ) {
                inner.record_last_zone(&selected, hwnd, &[zone_id]);
            }
            ok()
        }
        Action::CycleAxis(dx, dy) => {
            if !inner.layout_enabled {
                return Ok(inactive_result(inner));
            }
            let mut cfg = inner.draft.clone();
            cfg.active_profile = inner.selected_profile.clone();
            let selected = inner.selected_profile.clone();
            let Ok(area) = inner.effective_work_area_for_tiling() else {
                inner.log("info", "Deferred zone cycle until dock relayout settles");
                return ok();
            };
            if let Some((hwnd, zone_id)) = crate::platform::win32::cycle_zone_axis(
                &cfg,
                area,
                inner.dock_ownership.protected_hwnds(),
                dx,
                dy,
                &mut inner.unsnap_cache,
            ) {
                inner.record_last_zone(&selected, hwnd, &[zone_id]);
            }
            ok()
        }
        Action::StartupAutoApply => {
            // F2: one-shot startup apply. Silent no-op unless the user
            // opted in AND the layout is enabled; a dirty draft at startup
            // (should not happen, but never error-noise on boot) logs info
            // and skips. Otherwise the exact GUI LaunchArrange path.
            if !inner.draft.settings.auto_launch_on_startup || !inner.layout_enabled {
                return ok();
            }
            if inner.is_dirty() {
                tracing::info!("startup auto-apply skipped: draft has unsaved changes");
                inner.log("info", "Startup auto-apply skipped: unsaved changes");
                return ok();
            }
            let next_dock = inner.draft.dock.clone();
            super::validate_dock_for_apply(&next_dock)?;
            reconcile_live_docks_for_config(
                inner,
                &ctx.notifier,
                &ctx.shutdown,
                &next_dock,
                true,
                std::time::Instant::now(),
                true,
            );
            let name = inner.selected_profile.clone();
            let result = match apply_profile(inner, &name, true) {
                Ok(result) => result,
                Err(e) => {
                    inner.log("error", format!("startup auto-apply failed: {e}"));
                    return Err(e);
                }
            };
            ctx.notifier.rebuild_menu(inner.tray_menu_state());
            Ok(serde_json::to_value(result).map_err(|e| ApiError::Internal(e.to_string()))?)
        }
        Action::CycleWindowInZone(delta) => {
            // F3: mirrors Retile — inactive (ok) while disabled.
            if !inner.layout_enabled {
                return Ok(inactive_result(inner));
            }
            let mut cfg = inner.draft.clone();
            cfg.active_profile = inner.selected_profile.clone();
            let Ok(area) = inner.effective_work_area_for_tiling() else {
                inner.log(
                    "info",
                    "Deferred zone window cycle until dock relayout settles",
                );
                return ok();
            };
            crate::platform::win32::cycle_window_in_zone(
                &cfg,
                area,
                inner.dock_protected_hwnds(),
                delta,
            );
            ok()
        }
        Action::Maximize => {
            if inner.layout_enabled {
                crate::platform::win32::maximize_active(inner.dock_protected_hwnds());
            }
            ok()
        }
        Action::Restore => {
            if inner.layout_enabled {
                let mut cfg = inner.draft.clone();
                cfg.active_profile = inner.selected_profile.clone();
                let Ok(area) = inner.effective_work_area_for_tiling() else {
                    inner.log("info", "Deferred restore until dock relayout settles");
                    return ok();
                };
                let outcome = crate::platform::win32::restore_active(
                    &cfg,
                    area,
                    inner.dock_ownership.protected_hwnds(),
                    &mut inner.unsnap_cache,
                );
                if outcome == crate::platform::win32::RestoreOutcome::UnsnapRestored {
                    inner.log("info", "Restored window to pre-snap size");
                } else if outcome == crate::platform::win32::RestoreOutcome::UnsnapBlockedElevated {
                    inner.log("warn", "Skipped unsnap restore for elevated window");
                }
            }
            ok()
        }
    }
}
