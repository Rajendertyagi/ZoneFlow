//! Dedicated command worker thread (thread 2 of the architecture).
//!
//! Owns the authoritative [`Inner`] state and executes synchronous engine
//! calls (including the 8-second launch wait). Never touches Win32 windows or
//! tray/hotkey objects, and never blocks a Tokio worker.

#[cfg(test)]
use super::commands::CommandPayload;
use super::commands::{handle, CommandContext};
use super::state::Inner;
use super::ApiError;
use crate::core::config::AppConfig;
use crate::platform::native::{NativeNotifier, ShutdownHandle};
use crate::platform::system::HotkeyFailures;
#[cfg(test)]
use serde_json::Value;
use std::sync::mpsc;
use std::sync::Arc;
use tokio::sync::broadcast;
#[cfg(test)]
use tokio::sync::oneshot;

use std::time::Instant;

pub use crate::core::contracts::commands::Command;

/// Synchronize worker-derived side effects (`set_zones`, `sync_unsnap_mirror`,
/// `state-changed` broadcast, and `sync_dock_protected`) to the native thread
/// and UI subscribers. Shared by both command execution and dock verification
/// ticks so neither path can drift out of sync.
pub(crate) fn flush_worker_side_effects(
    inner: &mut Inner,
    notifier: &NativeNotifier,
    sse_tx: &broadcast::Sender<String>,
    last_synced_applied_zones: &mut Vec<crate::core::contracts::dto::RectDto>,
    emits_state_change: bool,
) {
    if emits_state_change {
        notifier.set_zones(inner.drag_zones());
    }
    if let Some(zones) = if emits_state_change || inner.unsnap_cache.dirty {
        Some(inner.applied_zone_rects())
    } else {
        None
    } {
        if inner.unsnap_cache.dirty || zones != *last_synced_applied_zones {
            notifier.sync_unsnap_mirror(&inner.unsnap_cache, zones.clone());
            *last_synced_applied_zones = zones;
            inner.unsnap_cache.mark_synced();
        }
    }
    if emits_state_change {
        let event = serde_json::json!({
            "type": "state-changed",
            "payload": {},
        });
        if let Err(e) = sse_tx.send(event.to_string()) {
            tracing::debug!(error = %e, "no SSE subscribers for state-changed event");
        }
    }
    if inner.dock_ownership.is_dirty() {
        notifier.sync_dock_protected(inner.dock_protected_hwnds());
        inner.dock_ownership.mark_synced();
    }
    publish_dock_native_sync_if_needed(inner, notifier);
}

/// Publish out-of-band dock native sync snapshot + batch credit acks whenever
/// either `dock_runtime` state or producer acks are dirty.
///
/// Must be called unconditionally after command execution (both `Ok` and `Err`)
/// and after every verification tick so native producer batch credits can never
/// stall permanently (§5.3, §7.2).
pub(crate) fn publish_dock_native_sync_if_needed(inner: &mut Inner, notifier: &NativeNotifier) {
    if inner.dock_runtime.needs_native_publish() {
        let match_cfg = inner.matching_dock_config();
        let (snap, acks) = inner.dock_runtime.build_native_sync_snapshot(&match_cfg);
        notifier.publish_dock_sync_and_wake(snap, acks);
    }
}

/// Platform operations used by the worker's dock verification tick and loop.
///
/// Production uses [`ProdDockWorkerOps`] (real Win32 APIs); headless unit tests
/// inject deterministic mocks while executing the exact same production
/// [`run_worker_loop_with`] scheduler.
trait DockWorkerOps {
    fn observe(&self, hwnd: isize) -> Option<crate::core::dock::ObservedWindowState>;
    fn verify_identity(
        &self,
        id: &crate::platform::win32::WindowIdentity,
    ) -> crate::platform::win32::IdentityVerification;
    fn dispatch_move(
        &mut self,
        mv: &crate::core::dock::PendingMove,
        original_state: Option<&crate::platform::win32::OriginalWindowState>,
    );
    fn retry_move(
        &mut self,
        hwnd: isize,
        next_outer: crate::core::engine_core::Rect,
        topmost: Option<bool>,
        kind: crate::core::dock::MoveKind,
        original_state: Option<&crate::platform::win32::OriginalWindowState>,
    );
    fn retry_group_rollback_show_state(
        &mut self,
        _hwnd: isize,
        _expected_zoomed: Option<bool>,
        _expected_iconic: Option<bool>,
    ) {
    }
    fn run_deferred_tiling(
        &mut self,
        inner: &mut Inner,
        notifier: &NativeNotifier,
        op: crate::api::dock::DeferredTilingOp,
        area: crate::core::engine_core::Rect,
    );
    fn probe_movesize(&self, _hwnd: isize) -> crate::platform::win32::MoveSizeProbe {
        crate::platform::win32::MoveSizeProbe::Unavailable
    }
    fn is_lbutton_down(&self) -> bool {
        false
    }
    fn probe_visibility(&self, _hwnd: isize) -> (bool, bool, bool) {
        (true, true, false)
    }
    fn run_shutdown_release(&mut self, _inner: &mut Inner) {}
    fn scan_startup_slot(
        &mut self,
        _inner: &mut Inner,
        _notifier: &NativeNotifier,
        _shutdown: &ShutdownHandle,
        _slot_id: &str,
        _now: Instant,
    ) -> super::commands::DockScanSlotOutcome {
        super::commands::DockScanSlotOutcome::NoMatch
    }
    fn launch_dock_slot(
        &mut self,
        _slot: &crate::core::config::DockSlotConfig,
    ) -> Result<(), String> {
        Ok(())
    }
    fn capture_original(
        &self,
        _hwnd: isize,
    ) -> Option<crate::platform::win32::OriginalWindowState> {
        None
    }
    #[allow(clippy::too_many_arguments)]
    fn attach_pending_manual_window(
        &mut self,
        _inner: &mut Inner,
        _notifier: &NativeNotifier,
        _shutdown: &ShutdownHandle,
        _slot_id: &str,
        _expected_target: &crate::core::config::DockTargetSpec,
        _identity: crate::platform::win32::WindowIdentity,
        _now: Instant,
    ) -> bool {
        false
    }
    fn reconcile_relative_groups(
        &mut self,
        _inner: &mut Inner,
        _notifier: &NativeNotifier,
        _shutdown: &ShutdownHandle,
        _now: Instant,
    ) {
    }
    fn refresh_monitors(&mut self) -> Vec<crate::core::dock::MonitorInfo> {
        Vec::new()
    }
    fn monitor_display_name_for_hwnd(&self, _hwnd: isize) -> Option<String> {
        None
    }
    fn reconcile_relative_groups_with_monitors(
        &mut self,
        inner: &mut Inner,
        notifier: &NativeNotifier,
        shutdown: &ShutdownHandle,
        _monitors: &[crate::core::dock::MonitorInfo],
        now: Instant,
    ) {
        self.reconcile_relative_groups(inner, notifier, shutdown, now);
    }
}

/// Select the Win32 `ShowWindowAsync` command needed to restore a `GroupRollback`
/// participant's pre-transaction minimized/maximized state without activating minimized windows.
fn group_rollback_show_cmd(
    expected_zoomed: Option<bool>,
    expected_iconic: Option<bool>,
) -> Option<windows::Win32::UI::WindowsAndMessaging::SHOW_WINDOW_CMD> {
    if expected_zoomed == Some(true) {
        Some(windows::Win32::UI::WindowsAndMessaging::SW_SHOWMAXIMIZED)
    } else if expected_iconic == Some(true) {
        Some(windows::Win32::UI::WindowsAndMessaging::SW_SHOWMINNOACTIVE)
    } else {
        None
    }
}

struct ProdDockWorkerOps;

impl DockWorkerOps for ProdDockWorkerOps {
    fn observe(&self, hwnd: isize) -> Option<crate::core::dock::ObservedWindowState> {
        crate::platform::win32::observe_window_state(windows::Win32::Foundation::HWND(
            hwnd as *mut _,
        ))
    }

    fn verify_identity(
        &self,
        id: &crate::platform::win32::WindowIdentity,
    ) -> crate::platform::win32::IdentityVerification {
        crate::platform::win32::verify_window_identity_detailed(id)
    }

    fn capture_original(&self, hwnd: isize) -> Option<crate::platform::win32::OriginalWindowState> {
        crate::platform::win32::capture_window_state(windows::Win32::Foundation::HWND(
            hwnd as *mut _,
        ))
    }

    fn dispatch_move(
        &mut self,
        mv: &crate::core::dock::PendingMove,
        original_state: Option<&crate::platform::win32::OriginalWindowState>,
    ) {
        let h = windows::Win32::Foundation::HWND(mv.hwnd as *mut _);
        if mv.kind == crate::core::dock::MoveKind::ClearTopmost {
            let _ = crate::platform::win32::clear_window_topmost_async(h);
            return;
        }
        if mv.kind == crate::core::dock::MoveKind::MinimizeFollow {
            let _ = crate::platform::win32::show_window_async(
                h,
                windows::Win32::UI::WindowsAndMessaging::SW_SHOWMINNOACTIVE,
            );
            return;
        }
        if mv.kind == crate::core::dock::MoveKind::RestoreFollow {
            let _ = crate::platform::win32::show_window_async(
                h,
                windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE,
            );
            let _ = crate::platform::win32::place_window_once(
                h,
                mv.last_outer,
                mv.expected_topmost,
                true,
            );
            return;
        }
        if mv.kind.is_restore() {
            if let Some(orig) = original_state {
                let _ = crate::platform::win32::restore_window_state_async(h, orig);
                return;
            }
        } else if (mv.expected_zoomed == Some(false) || mv.expected_iconic == Some(false))
            && crate::platform::win32::observe_window_state(h)
                .is_some_and(|obs| obs.is_zoomed || obs.is_iconic)
        {
            // Non-activating restore (`SW_SHOWNOACTIVATE`) avoids focus stealing
            // while un-maximizing/un-minimizing before async placement.
            let _ = crate::platform::win32::show_window_async(
                h,
                windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE,
            );
        }
        let _ =
            crate::platform::win32::place_window_once(h, mv.last_outer, mv.expected_topmost, true);
        if mv.kind == crate::core::dock::MoveKind::GroupRollback {
            if let Some(cmd) = group_rollback_show_cmd(mv.expected_zoomed, mv.expected_iconic) {
                let _ = crate::platform::win32::show_window_async(h, cmd);
            }
        }
    }

    fn retry_group_rollback_show_state(
        &mut self,
        hwnd: isize,
        expected_zoomed: Option<bool>,
        expected_iconic: Option<bool>,
    ) {
        if let Some(cmd) = group_rollback_show_cmd(expected_zoomed, expected_iconic) {
            let h = windows::Win32::Foundation::HWND(hwnd as *mut _);
            let _ = crate::platform::win32::show_window_async(h, cmd);
        }
    }

    fn retry_move(
        &mut self,
        hwnd: isize,
        next_outer: crate::core::engine_core::Rect,
        topmost: Option<bool>,
        kind: crate::core::dock::MoveKind,
        original_state: Option<&crate::platform::win32::OriginalWindowState>,
    ) {
        let h = windows::Win32::Foundation::HWND(hwnd as *mut _);
        if kind == crate::core::dock::MoveKind::ClearTopmost {
            let _ = crate::platform::win32::clear_window_topmost_async(h);
            return;
        }
        if kind == crate::core::dock::MoveKind::MinimizeFollow {
            let _ = crate::platform::win32::show_window_async(
                h,
                windows::Win32::UI::WindowsAndMessaging::SW_SHOWMINNOACTIVE,
            );
            return;
        }
        if kind == crate::core::dock::MoveKind::RestoreFollow {
            let _ = crate::platform::win32::show_window_async(
                h,
                windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE,
            );
            let _ = crate::platform::win32::place_window_once(h, next_outer, topmost, true);
            return;
        }
        if kind.is_restore() {
            if let Some(orig) = original_state {
                let _ = crate::platform::win32::restore_window_state_async(h, orig);
                return;
            }
        }
        let _ = crate::platform::win32::place_window_once(h, next_outer, topmost, true);
    }

    fn run_deferred_tiling(
        &mut self,
        inner: &mut Inner,
        notifier: &NativeNotifier,
        op: crate::api::dock::DeferredTilingOp,
        area: crate::core::engine_core::Rect,
    ) {
        if !inner.layout_enabled {
            return;
        }
        match op {
            crate::api::dock::DeferredTilingOp::Retile => {
                let mut cfg = inner.draft.clone();
                cfg.active_profile = inner.selected_profile.clone();
                crate::platform::win32::retile(
                    &cfg,
                    area,
                    inner.dock_ownership.protected_hwnds(),
                    &mut inner.unsnap_cache,
                );
            }
            crate::api::dock::DeferredTilingOp::ApplyProfile { name, launch } => {
                let _ =
                    super::commands::execute_deferred_profile_apply(inner, notifier, &name, launch);
            }
        }
    }

    fn probe_movesize(&self, hwnd: isize) -> crate::platform::win32::MoveSizeProbe {
        crate::platform::win32::probe_window_movesize(windows::Win32::Foundation::HWND(
            hwnd as *mut _,
        ))
    }

    fn is_lbutton_down(&self) -> bool {
        crate::platform::win32::is_left_mouse_button_down()
    }

    fn probe_visibility(&self, hwnd: isize) -> (bool, bool, bool) {
        crate::platform::win32::probe_window_visibility(windows::Win32::Foundation::HWND(
            hwnd as *mut _,
        ))
    }

    fn run_shutdown_release(&mut self, inner: &mut Inner) {
        let raw_area = inner.raw_work_area();
        let _ = super::dock::shutdown::run_shutdown_dock_release(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            raw_area,
        );
    }

    fn scan_startup_slot(
        &mut self,
        inner: &mut Inner,
        notifier: &NativeNotifier,
        shutdown: &ShutdownHandle,
        slot_id: &str,
        now: Instant,
    ) -> super::commands::DockScanSlotOutcome {
        super::commands::scan_existing_windows_for_dock_slot(
            inner, notifier, shutdown, slot_id, now,
        )
    }

    fn launch_dock_slot(
        &mut self,
        slot: &crate::core::config::DockSlotConfig,
    ) -> Result<(), String> {
        crate::platform::win32::launch_dock_target(&slot.target)
    }

    fn attach_pending_manual_window(
        &mut self,
        inner: &mut Inner,
        notifier: &NativeNotifier,
        shutdown: &ShutdownHandle,
        slot_id: &str,
        expected_target: &crate::core::config::DockTargetSpec,
        identity: crate::platform::win32::WindowIdentity,
        now: Instant,
    ) -> bool {
        super::commands::complete_pending_manual_dock_attach(
            inner,
            notifier,
            shutdown,
            slot_id,
            expected_target,
            identity,
            now,
        )
    }

    fn reconcile_relative_groups(
        &mut self,
        inner: &mut Inner,
        notifier: &NativeNotifier,
        shutdown: &ShutdownHandle,
        now: Instant,
    ) {
        let next_dock = inner.matching_dock_config();
        let epoch = inner.dock_runtime.active_apply_epoch();
        super::commands::reconcile_relative_groups_prod(
            inner, notifier, shutdown, &next_dock, epoch, now,
        );
    }

    fn refresh_monitors(&mut self) -> Vec<crate::core::dock::MonitorInfo> {
        crate::platform::win32::monitors::enumerate_monitors()
    }

    fn monitor_display_name_for_hwnd(&self, hwnd: isize) -> Option<String> {
        crate::platform::win32::monitors::monitor_display_name_for_hwnd(hwnd)
    }

    fn reconcile_relative_groups_with_monitors(
        &mut self,
        inner: &mut Inner,
        notifier: &NativeNotifier,
        shutdown: &ShutdownHandle,
        monitors: &[crate::core::dock::MonitorInfo],
        now: Instant,
    ) {
        let next_dock = inner.matching_dock_config();
        let epoch = inner.dock_runtime.active_apply_epoch();
        super::commands::reconcile_relative_groups_prod_with_monitors(
            inner, notifier, shutdown, &next_dock, epoch, monitors, now,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_relayout_outcome<O: DockWorkerOps>(
    inner: &mut Inner,
    shutdown: &ShutdownHandle,
    raw_area: crate::core::engine_core::Rect,
    outcome: super::dock::relayout::RelayoutCommitOutcome,
    now: Instant,
    ops: &mut O,
    reservations_changed: &mut bool,
) {
    if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
        inner.dock_runtime.begin_shutdown();
        return;
    }
    use super::dock::relayout::{replan_after_partial_failure, RelayoutCommitOutcome};
    match outcome {
        RelayoutCommitOutcome::ReadyToCommit {
            generation,
            entries,
            ..
        } => {
            if inner.replace_dock_reservations(generation, entries).is_ok() {
                *reservations_changed = true;
            }
        }
        RelayoutCommitOutcome::ReplanRequired {
            generation,
            failed_slots,
            expanded_requests,
        } => {
            let moves = replan_after_partial_failure(
                &mut inner.dock_runtime,
                raw_area,
                generation,
                &failed_slots,
                &expanded_requests,
                |h| ops.observe(h).map(|o| o.visible).unwrap_or(raw_area),
                now,
            );
            for mv in moves {
                if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
                    inner.dock_runtime.begin_shutdown();
                    return;
                }
                let orig = inner
                    .dock_runtime
                    .original_state(mv.hwnd, mv.identity_epoch)
                    .copied();
                ops.dispatch_move(&mv, orig.as_ref());
            }
            *reservations_changed = true;
        }
        RelayoutCommitOutcome::RollbackRequired {
            generation,
            failed_slots,
            ..
        } => {
            let empty_expand = std::collections::HashMap::new();
            let moves = replan_after_partial_failure(
                &mut inner.dock_runtime,
                raw_area,
                generation,
                &failed_slots,
                &empty_expand,
                |h| ops.observe(h).map(|o| o.visible).unwrap_or(raw_area),
                now,
            );
            for mv in moves {
                if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
                    inner.dock_runtime.begin_shutdown();
                    return;
                }
                let orig = inner
                    .dock_runtime
                    .original_state(mv.hwnd, mv.identity_epoch)
                    .copied();
                ops.dispatch_move(&mv, orig.as_ref());
            }
            *reservations_changed = true;
        }
        RelayoutCommitOutcome::StaleOrInactive | RelayoutCommitOutcome::InProgress { .. } => {}
    }
}

/// Re-solve and dispatch coordinated relayout for any remaining healthy attached
/// slots after a completed rollback/detach frees previously occupied space.
fn replan_remaining_healthy_slots<O: DockWorkerOps>(
    inner: &mut Inner,
    shutdown: &ShutdownHandle,
    raw_area: crate::core::engine_core::Rect,
    now: Instant,
    ops: &mut O,
) {
    if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
        inner.dock_runtime.begin_shutdown();
        return;
    }
    let has_healthy = inner.dock_runtime.last_requests.iter().any(|r| {
        !inner
            .dock_runtime
            .occupied_exclusions
            .contains_key(&r.slot_id)
            && inner.dock_runtime.slots.get(&r.slot_id).is_some_and(|s| {
                s.attached_hwnd().is_some_and(|h| {
                    !inner.dock_runtime.is_hwnd_restoring(h)
                        && inner.dock_runtime.queue.quarantine(h).is_none()
                }) && s.is_relayout_eligible()
            })
    });
    if !has_healthy {
        return;
    }
    let reqs = inner.dock_runtime.last_requests.clone();
    if let Ok(dispatch) = super::dock::relayout::plan_and_dispatch_relayout(
        &mut inner.dock_runtime,
        raw_area,
        &reqs,
        |h| ops.observe(h).map(|o| o.visible).unwrap_or(raw_area),
        now,
    ) {
        for mv in dispatch.dispatched_moves {
            if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
                inner.dock_runtime.begin_shutdown();
                return;
            }
            let orig = inner
                .dock_runtime
                .original_state(mv.hwnd, mv.identity_epoch)
                .copied();
            ops.dispatch_move(&mv, orig.as_ref());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_dispatch_pending_manual_attach<O: DockWorkerOps>(
    inner: &mut Inner,
    notifier: &NativeNotifier,
    shutdown: &ShutdownHandle,
    slot_id: Option<&str>,
    now: Instant,
    ops: &mut O,
    state_changed: &mut bool,
) {
    if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
        return;
    }
    let Some(sid) = slot_id else {
        return;
    };
    let pending = inner.dock_runtime.slots.get_mut(sid).and_then(|rt| {
        if rt.attached_hwnd().is_none()
            && rt.status != crate::api::dock::DockSlotStatus::Quarantined
        {
            rt.pending_manual_attach.take()
        } else {
            None
        }
    });
    if let Some((expected_target, identity)) = pending {
        if ops.attach_pending_manual_window(
            inner,
            notifier,
            shutdown,
            sid,
            &expected_target,
            identity,
            now,
        ) {
            *state_changed = true;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_rebind_deferred_screen_edge_slot<O: DockWorkerOps>(
    inner: &mut Inner,
    notifier: &NativeNotifier,
    shutdown: &ShutdownHandle,
    slot_id: Option<&str>,
    now: Instant,
    ops: &mut O,
    state_changed: &mut bool,
) {
    if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
        return;
    }
    let Some(sid) = slot_id else {
        return;
    };
    let match_cfg = inner.matching_dock_config();
    let is_unattached_screen_edge = match_cfg.enabled
        && match_cfg
            .slots
            .iter()
            .any(|s| s.id == sid && s.enabled && s.is_screen_edge())
        && inner.dock_runtime.slots.get(sid).is_none_or(|rt| {
            rt.attached_hwnd().is_none()
                && rt.status != crate::api::dock::DockSlotStatus::Quarantined
        });
    if is_unattached_screen_edge
        && ops.scan_startup_slot(inner, notifier, shutdown, sid, now)
            == super::commands::DockScanSlotOutcome::Claimed
    {
        *state_changed = true;
    }
}

/// Evaluate one non-blocking dock verification tick on the worker thread,
/// execute any resulting async placement/retry/restore/replan actions, and
/// flush side effects if any dock state or reservation changed.
#[allow(clippy::too_many_arguments)]
fn run_dock_verification_tick_with<O: DockWorkerOps>(
    inner: &mut Inner,
    notifier: &NativeNotifier,
    shutdown: &ShutdownHandle,
    sse_tx: &broadcast::Sender<String>,
    last_synced_applied_zones: &mut Vec<crate::core::contracts::dto::RectDto>,
    now: Instant,
    ops: &mut O,
) {
    if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
        inner.dock_runtime.begin_shutdown();
        publish_dock_native_sync_if_needed(inner, notifier);
        return;
    }
    #[cfg(feature = "bench-counters")]
    super::dock::bench_inc_verify_wakeups();

    use super::dock::coordinator::DockDispatchAction;
    use super::dock::events::UserMoveSizeOutcome;
    use super::dock::group_tx::{
        advance_active_group_tx_on_failed, advance_active_group_tx_on_settled,
        handle_active_group_tx_on_identity_gone, on_visibility_identity_gone,
        reconcile_suspended_move_after_resume, IdentityCheckOutcome,
    };
    use super::dock::relayout::{record_relayout_settlement, record_relayout_slot_failed};

    // Pause gate: while system_suspended or session_locked, never treat in-flight deadlines as
    // hung-app timeouts and never dispatch new moves.
    if let Some(native_dpi) = notifier.native_dpi_status() {
        let combined = inner.dpi_awareness.combine(native_dpi);
        if combined != inner.dpi_awareness {
            inner.dpi_awareness = combined;
            inner.dock_runtime.mark_sse_state_dirty();
        }
    }
    if inner.dock_runtime.system_suspended || inner.dock_runtime.session_locked {
        let _ = inner.dock_runtime.suspend_expired_moves_during_pause(now);
        return;
    }

    // One-shot topology settle debounce: fires once after !system_suspended && !session_locked.
    // Captures a single refreshed monitor snapshot reused across ScreenEdge + Relative reconciliation.
    let mut state_changed = false;
    let mut topology_monitors: Option<Vec<crate::core::dock::MonitorInfo>> = None;
    let mut relative_reconcile_needed = false;
    if inner.dock_runtime.poll_topology_settle(now).is_some() {
        let monitors = ops.refresh_monitors();
        if !monitors.is_empty() {
            inner.dock_runtime.cached_monitors = monitors.clone();
            topology_monitors = Some(monitors);
            relative_reconcile_needed = true;
        } else {
            tracing::warn!(
                "topology settle refreshed an empty monitor snapshot; skipping relative reconciliation this tick"
            );
        }
        state_changed = true;
    }
    if inner.dock_runtime.is_dispatch_paused() {
        return;
    }

    // Reconcile any anchor visibility-follow intents preserved while dispatch was paused
    // (session lock / power suspend / topology settle) using fresh 5-field identity and live
    // post-resume window state before normal verification stepping.
    if !inner.dock_runtime.deferred_anchor_visibility.is_empty() {
        let dock_cfg = inner.effective_runtime_dock_config();
        let raw_vis = topology_monitors
            .as_deref()
            .and_then(|ms| ms.iter().find(|m| m.is_primary).or_else(|| ms.first()))
            .map(|m| m.work_area)
            .unwrap_or_else(|| inner.raw_work_area());
        let vis_moves = super::dock::events::reconcile_deferred_anchor_visibility(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            &dock_cfg,
            raw_vis,
            now,
            |h| ops.observe(h),
            |id| ops.verify_identity(id),
        );
        for mv in vis_moves {
            let orig = inner
                .dock_runtime
                .original_state(mv.hwnd, mv.identity_epoch)
                .copied();
            ops.dispatch_move(&mv, orig.as_ref());
            state_changed = true;
        }
    }

    // Post-resume reconciliation of any SuspendedPendingVerify moves before normal stepping:
    // verifies identity and extends observation without redispatching over unresolved async moves,
    // and routes PriorSettled / Quarantined / ReleasedGone into active group transactions and
    // visibility tokens so resumed group transactions never stall.
    let raw_area = topology_monitors
        .as_deref()
        .and_then(|ms| ms.iter().find(|m| m.is_primary).or_else(|| ms.first()))
        .map(|m| m.work_area)
        .unwrap_or_else(|| inner.raw_work_area());
    let mut reservations_changed = false;
    let mut resume_actions: Vec<DockDispatchAction> = Vec::new();
    let suspended_entries = inner.dock_runtime.queue.suspended_hwnd_epochs();
    for (hwnd, identity_epoch) in suspended_entries {
        let suspended_snap = inner
            .dock_runtime
            .queue
            .suspended_pending_verify(hwnd)
            .cloned();
        let prior_slot_meta = super::dock::coordinator::find_slot_for_hwnd_epoch(
            &inner.dock_runtime,
            hwnd,
            identity_epoch,
        );
        let prior_slot_id = prior_slot_meta.as_ref().map(|(sid, _)| sid.clone());
        let id_check = prior_slot_meta
            .as_ref()
            .and_then(|(_, id)| id.as_ref())
            .map(|id| ops.verify_identity(id))
            .map(|v| match v {
                crate::platform::win32::IdentityVerification::Match => {
                    IdentityCheckOutcome::ConfirmedSame
                }
                crate::platform::win32::IdentityVerification::ConfirmedGoneOrReplaced => {
                    IdentityCheckOutcome::GoneOrReplaced
                }
                crate::platform::win32::IdentityVerification::QueryFailure => {
                    IdentityCheckOutcome::QueryFailure
                }
            })
            .unwrap_or(IdentityCheckOutcome::ConfirmedSame);
        let observed = ops.observe(hwnd);
        let resume_action = reconcile_suspended_move_after_resume(
            &mut inner.dock_runtime.queue,
            &mut inner.dock_ownership,
            hwnd,
            identity_epoch,
            id_check,
            observed,
            now,
        );
        match resume_action {
            super::dock::group_tx::SuspendedReconcileAction::PriorSettled {
                hwnd,
                tx_id,
                promoted,
            } => {
                if let Some(obs) = observed {
                    let prior_kind = suspended_snap
                        .as_ref()
                        .map(|m| m.kind)
                        .unwrap_or(crate::core::dock::MoveKind::AttachOrRelayout);
                    let prior_apply_epoch =
                        suspended_snap.as_ref().map(|m| m.apply_epoch).unwrap_or(0);
                    let prior_layout_gen = suspended_snap
                        .as_ref()
                        .map(|m| m.layout_generation)
                        .unwrap_or(0);
                    let mut settle_out =
                        super::dock::coordinator::VerificationStepResult::default();
                    if prior_kind.is_restore() {
                        let promoted_dispatch = match promoted.as_ref() {
                            Some(next_mv) => {
                                super::dock::coordinator::PromotedMoveDispatch::CallerVerifies {
                                    kind: next_mv.kind,
                                    identity_epoch: next_mv.identity_epoch,
                                }
                            }
                            None => super::dock::coordinator::PromotedMoveDispatch::None,
                        };
                        super::dock::coordinator::complete_restore_settlement(
                            &mut inner.dock_runtime,
                            &mut inner.dock_ownership,
                            raw_area,
                            prior_slot_id,
                            hwnd,
                            identity_epoch,
                            prior_apply_epoch,
                            tx_id,
                            prior_kind,
                            false,
                            obs.visible,
                            promoted_dispatch,
                            &mut settle_out,
                        );
                    } else {
                        super::dock::coordinator::complete_non_restore_settlement(
                            &mut inner.dock_runtime,
                            raw_area,
                            prior_slot_id,
                            hwnd,
                            prior_apply_epoch,
                            tx_id,
                            prior_layout_gen,
                            obs.visible,
                            false,
                            None,
                            &mut settle_out,
                        );
                    }
                    resume_actions.extend(settle_out.actions);
                }
                if let Some(next_mv) = promoted {
                    let next_slot_meta = super::dock::coordinator::find_slot_for_hwnd_epoch(
                        &inner.dock_runtime,
                        next_mv.hwnd,
                        next_mv.identity_epoch,
                    );
                    let promoted_slot_id = next_slot_meta.as_ref().map(|(sid, _)| sid.clone());
                    let next_identity = next_slot_meta.and_then(|(_, id)| id);
                    match next_identity.as_ref().map(|id| ops.verify_identity(id)) {
                        Some(crate::platform::win32::IdentityVerification::Match) => {
                            resume_actions.push(DockDispatchAction::DispatchMove(next_mv));
                            reservations_changed = true;
                        }
                        Some(
                            crate::platform::win32::IdentityVerification::ConfirmedGoneOrReplaced,
                        ) => {
                            let mut gone_out =
                                super::dock::coordinator::VerificationStepResult::default();
                            super::dock::coordinator::complete_identity_gone(
                                &mut inner.dock_runtime,
                                &mut inner.dock_ownership,
                                raw_area,
                                promoted_slot_id,
                                next_mv.hwnd,
                                next_mv.identity_epoch,
                                next_mv.layout_generation,
                                Some((next_mv.tx_id, next_mv.apply_epoch)),
                                |h| ops.observe(h),
                                |id| ops.verify_identity(id),
                                now,
                                &mut gone_out,
                            );
                            resume_actions.extend(gone_out.actions);
                        }
                        Some(crate::platform::win32::IdentityVerification::QueryFailure) => {
                            // Transient identity-query failure: retain the promoted move in
                            // `queue.active` as `awaiting_dispatch` so bounded ticks retry
                            // identity verification and dispatch once `Match` returns (or
                            // cancel cleanly at `deadline` if QueryFailure persists).
                            let _ = super::dock::coordinator::handle_identity_verification(
                                &mut inner.dock_runtime,
                                &mut inner.dock_ownership,
                                raw_area,
                                next_mv.hwnd,
                                next_mv.identity_epoch,
                                crate::platform::win32::IdentityVerification::QueryFailure,
                            );
                            if let Some(m) = inner.dock_runtime.queue.active_mut(next_mv.hwnd) {
                                m.awaiting_dispatch = true;
                                m.next_verify_at = (now
                                    + std::time::Duration::from_millis(
                                        crate::core::dock::DEFAULT_VERIFY_INTERVAL_MS,
                                    ))
                                .min(m.deadline);
                            }
                            reservations_changed = true;
                        }
                        None => {
                            let _ = inner.dock_runtime.queue.clear_if_identity_gone_scoped(
                                next_mv.hwnd,
                                next_mv.tx_id,
                                next_mv.identity_epoch,
                                false,
                            );
                            inner.dock_runtime.prune_superseded_in_flight();
                            inner.dock_runtime.prune_stale_transaction_identities();
                            resume_actions.push(DockDispatchAction::MoveCancelled {
                                slot_id: promoted_slot_id,
                                tx_id: next_mv.tx_id,
                                hwnd: next_mv.hwnd,
                                layout_generation: next_mv.layout_generation,
                            });
                        }
                    }
                }
            }
            super::dock::group_tx::SuspendedReconcileAction::Quarantined { hwnd, tx_id } => {
                inner
                    .dock_runtime
                    .schedule_quarantine_check(now + super::dock::QUARANTINE_RECONCILE_INTERVAL);
                resume_actions.push(DockDispatchAction::MoveQuarantined {
                    slot_id: prior_slot_id,
                    tx_id,
                    hwnd,
                    layout_generation: suspended_snap
                        .as_ref()
                        .map(|m| m.layout_generation)
                        .unwrap_or(0),
                    exclusion: None,
                });
            }
            super::dock::group_tx::SuspendedReconcileAction::ReleasedGone { hwnd } => {
                let mut gone_out = super::dock::coordinator::VerificationStepResult::default();
                super::dock::coordinator::complete_identity_gone(
                    &mut inner.dock_runtime,
                    &mut inner.dock_ownership,
                    raw_area,
                    prior_slot_id,
                    hwnd,
                    identity_epoch,
                    suspended_snap
                        .as_ref()
                        .map(|m| m.layout_generation)
                        .unwrap_or(0),
                    suspended_snap.as_ref().map(|m| (m.tx_id, m.apply_epoch)),
                    |h| ops.observe(h),
                    |id| ops.verify_identity(id),
                    now,
                    &mut gone_out,
                );
                resume_actions.extend(gone_out.actions);
            }
            super::dock::group_tx::SuspendedReconcileAction::ExtendedObservation { .. }
            | super::dock::group_tx::SuspendedReconcileAction::NoOp => {}
        }
        state_changed = true;
    }

    let step = super::dock::coordinator::step_verifications(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        raw_area,
        now,
        |h| ops.observe(h),
        |id| ops.verify_identity(id),
    );

    state_changed |= step.state_changed;

    let active_group_tx_is_superseded =
        |runtime: &super::dock::DockRuntime, hwnd: isize, tx_id: Option<u64>| -> bool {
            runtime.active_group_transactions.values().any(|tx| {
                let matches_tx = match tx_id {
                    Some(tid) => tx.tracks_move(hwnd, tid),
                    None => tx.active_tx_id_for_hwnd(hwnd).is_some(),
                };
                matches_tx
                    && (tx.stale_generation_aborted
                        || tx.key.topology_gen != runtime.topology_gen
                        || (tx.key.apply_epoch != 0 && tx.key.apply_epoch != runtime.apply_epoch))
            })
        };

    for action in resume_actions.into_iter().chain(step.actions) {
        if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
            inner.dock_runtime.begin_shutdown();
            break;
        }
        match action {
            DockDispatchAction::DispatchMove(mv) => {
                let orig = if mv.kind.is_group_rollback() {
                    None
                } else {
                    inner
                        .dock_runtime
                        .original_state(mv.hwnd, mv.identity_epoch)
                        .copied()
                };
                ops.dispatch_move(&mv, orig.as_ref());
            }
            DockDispatchAction::RetryMove {
                hwnd, next_outer, ..
            } => {
                let (topmost, kind, identity_epoch, expected_zoomed, expected_iconic) = inner
                    .dock_runtime
                    .queue
                    .active(hwnd)
                    .map(|m| {
                        (
                            m.expected_topmost,
                            m.kind,
                            m.identity_epoch,
                            m.expected_zoomed,
                            m.expected_iconic,
                        )
                    })
                    .unwrap_or((
                        None,
                        crate::core::dock::MoveKind::AttachOrRelayout,
                        0,
                        None,
                        None,
                    ));
                let orig = if kind.is_group_rollback() {
                    None
                } else {
                    inner
                        .dock_runtime
                        .original_state(hwnd, identity_epoch)
                        .copied()
                };
                ops.retry_move(hwnd, next_outer, topmost, kind, orig.as_ref());
                if kind == crate::core::dock::MoveKind::GroupRollback {
                    ops.retry_group_rollback_show_state(hwnd, expected_zoomed, expected_iconic);
                }
            }
            DockDispatchAction::MoveSettled {
                slot_id: _,
                tx_id,
                hwnd,
                layout_generation,
                landed,
                clamped,
                stale_generation,
            } => {
                // Route into any active Stage 2 group transaction tracking (hwnd, tx_id),
                // including stale generations so superseded transactions drain/roll back and
                // trigger automatic reconciliation of the newer Apply once rollback completes.
                let active_groups_before = inner.dock_runtime.active_group_transactions.len();
                let was_superseded =
                    active_group_tx_is_superseded(&inner.dock_runtime, hwnd, Some(tx_id));
                let (group_matched, group_moves) = advance_active_group_tx_on_settled(
                    &mut inner.dock_runtime,
                    &mut inner.dock_ownership,
                    hwnd,
                    tx_id,
                    landed,
                    clamped,
                    |id| ops.verify_identity(id),
                    |h| ops.observe(h).map(|o| o.visible),
                    now,
                );
                if group_matched {
                    for mv in group_moves {
                        let orig = if mv.kind.is_group_rollback() {
                            None
                        } else {
                            inner
                                .dock_runtime
                                .original_state(mv.hwnd, mv.identity_epoch)
                                .copied()
                        };
                        ops.dispatch_move(&mv, orig.as_ref());
                    }
                    if was_superseded
                        && inner.dock_runtime.active_group_transactions.len() < active_groups_before
                    {
                        relative_reconcile_needed = true;
                    }
                    let committed_geom_saves =
                        std::mem::take(&mut inner.dock_runtime.committed_relative_geometry_saves);
                    for (geom_slot_id, geom) in committed_geom_saves {
                        if let Err(e) = inner.save_relative_geometry_only(&geom_slot_id, geom) {
                            tracing::warn!(
                                slot_id = %geom_slot_id,
                                error = %e,
                                "relative drag geometry save failed after group commit"
                            );
                        }
                    }
                    reservations_changed = true;
                    state_changed = true;
                }

                // Route into any visibility-follow token tracking (hwnd, tx_id).
                if !stale_generation && layout_generation > 0 {
                    let outcome = record_relayout_settlement(
                        &mut inner.dock_runtime,
                        raw_area,
                        layout_generation,
                        hwnd,
                        landed,
                        clamped,
                    );
                    handle_relayout_outcome(
                        inner,
                        shutdown,
                        raw_area,
                        outcome,
                        now,
                        ops,
                        &mut reservations_changed,
                    );
                }
            }
            DockDispatchAction::MoveQuarantined {
                slot_id,
                tx_id,
                hwnd,
                layout_generation,
                ..
            } => {
                let active_groups_before = inner.dock_runtime.active_group_transactions.len();
                let was_superseded =
                    active_group_tx_is_superseded(&inner.dock_runtime, hwnd, Some(tx_id));
                let (group_matched, rb_moves) = advance_active_group_tx_on_failed(
                    &mut inner.dock_runtime,
                    &mut inner.dock_ownership,
                    hwnd,
                    tx_id,
                    false,
                    true,
                    |id| ops.verify_identity(id),
                    |h| ops.observe(h).map(|o| o.visible),
                    now,
                );
                if group_matched {
                    for mv in rb_moves {
                        let orig = if mv.kind.is_group_rollback() {
                            None
                        } else {
                            inner
                                .dock_runtime
                                .original_state(mv.hwnd, mv.identity_epoch)
                                .copied()
                        };
                        ops.dispatch_move(&mv, orig.as_ref());
                    }
                    if was_superseded
                        && inner.dock_runtime.active_group_transactions.len() < active_groups_before
                    {
                        relative_reconcile_needed = true;
                    }
                    state_changed = true;
                }
                if let Some(sid) = slot_id.as_deref() {
                    if let Some(rt) = inner.dock_runtime.slots.get_mut(sid) {
                        if rt.status == crate::api::dock::DockSlotStatus::Quarantined {
                            rt.pending_manual_attach = None;
                        }
                    }
                }
                let outcome = record_relayout_slot_failed(
                    &mut inner.dock_runtime,
                    raw_area,
                    layout_generation,
                    hwnd,
                    slot_id.as_deref(),
                );
                handle_relayout_outcome(
                    inner,
                    shutdown,
                    raw_area,
                    outcome,
                    now,
                    ops,
                    &mut reservations_changed,
                );
                reservations_changed = true;
            }
            DockDispatchAction::MoveCancelled {
                slot_id,
                tx_id,
                hwnd,
                layout_generation,
            } => {
                let active_groups_before = inner.dock_runtime.active_group_transactions.len();
                let was_superseded =
                    active_group_tx_is_superseded(&inner.dock_runtime, hwnd, Some(tx_id));
                let (group_matched, rb_moves) = advance_active_group_tx_on_failed(
                    &mut inner.dock_runtime,
                    &mut inner.dock_ownership,
                    hwnd,
                    tx_id,
                    false,
                    false,
                    |id| ops.verify_identity(id),
                    |h| ops.observe(h).map(|o| o.visible),
                    now,
                );
                if group_matched {
                    for mv in rb_moves {
                        let orig = if mv.kind.is_group_rollback() {
                            None
                        } else {
                            inner
                                .dock_runtime
                                .original_state(mv.hwnd, mv.identity_epoch)
                                .copied()
                        };
                        ops.dispatch_move(&mv, orig.as_ref());
                    }
                    if was_superseded
                        && inner.dock_runtime.active_group_transactions.len() < active_groups_before
                    {
                        relative_reconcile_needed = true;
                    }
                    state_changed = true;
                }
                if let Some(sid) = slot_id.as_deref() {
                    if let Some(rt) = inner.dock_runtime.slots.get_mut(sid) {
                        if rt.status == crate::api::dock::DockSlotStatus::Quarantined {
                            rt.pending_manual_attach = None;
                        }
                    }
                }
                let outcome = record_relayout_slot_failed(
                    &mut inner.dock_runtime,
                    raw_area,
                    layout_generation,
                    hwnd,
                    slot_id.as_deref(),
                );
                handle_relayout_outcome(
                    inner,
                    shutdown,
                    raw_area,
                    outcome,
                    now,
                    ops,
                    &mut reservations_changed,
                );
                reservations_changed = true;
            }
            DockDispatchAction::IdentityGone {
                slot_id,
                hwnd,
                layout_generation,
            } => {
                if let Some(sid) = slot_id.as_deref() {
                    let _ = on_visibility_identity_gone(&mut inner.dock_runtime, sid, hwnd);
                } else {
                    let matching_vis_slots: Vec<String> = inner
                        .dock_runtime
                        .visibility_tokens
                        .iter()
                        .filter(|(_, tok)| tok.hwnd == hwnd)
                        .map(|(sid, _)| sid.clone())
                        .collect();
                    for sid in matching_vis_slots {
                        let _ = on_visibility_identity_gone(&mut inner.dock_runtime, &sid, hwnd);
                    }
                }
                let (group_matched, rb_moves) = handle_active_group_tx_on_identity_gone(
                    &mut inner.dock_runtime,
                    &mut inner.dock_ownership,
                    hwnd,
                    |id| ops.verify_identity(id),
                    |h| ops.observe(h).map(|o| o.visible),
                    now,
                );
                if group_matched {
                    for mv in rb_moves {
                        let orig = if mv.kind.is_group_rollback() {
                            None
                        } else {
                            inner
                                .dock_runtime
                                .original_state(mv.hwnd, mv.identity_epoch)
                                .copied()
                        };
                        ops.dispatch_move(&mv, orig.as_ref());
                    }
                    state_changed = true;
                }
                let outcome = record_relayout_slot_failed(
                    &mut inner.dock_runtime,
                    raw_area,
                    layout_generation,
                    hwnd,
                    slot_id.as_deref(),
                );
                handle_relayout_outcome(
                    inner,
                    shutdown,
                    raw_area,
                    outcome,
                    now,
                    ops,
                    &mut reservations_changed,
                );
                // If the previous window closed during DetachRestore, complete any deferred
                // manual attachment queued for this slot now that the slot is free.
                try_dispatch_pending_manual_attach(
                    inner,
                    notifier,
                    shutdown,
                    slot_id.as_deref(),
                    now,
                    ops,
                    &mut state_changed,
                );
                try_rebind_deferred_screen_edge_slot(
                    inner,
                    notifier,
                    shutdown,
                    slot_id.as_deref(),
                    now,
                    ops,
                    &mut state_changed,
                );
                relative_reconcile_needed = true;
                reservations_changed = true;
            }
            DockDispatchAction::DetachCompleted { slot_id, .. } => {
                replan_remaining_healthy_slots(inner, shutdown, raw_area, now, ops);
                try_dispatch_pending_manual_attach(
                    inner,
                    notifier,
                    shutdown,
                    slot_id.as_deref(),
                    now,
                    ops,
                    &mut state_changed,
                );
                try_rebind_deferred_screen_edge_slot(
                    inner,
                    notifier,
                    shutdown,
                    slot_id.as_deref(),
                    now,
                    ops,
                    &mut state_changed,
                );
                relative_reconcile_needed = true;
                reservations_changed = true;
            }
            DockDispatchAction::QuarantineReconciled { .. } => {
                reservations_changed = true;
            }
            DockDispatchAction::ReconcileRelayoutNeeded { slot_id, hwnd } => {
                let saved_ex = slot_id
                    .as_deref()
                    .and_then(|sid| inner.dock_runtime.occupied_exclusions.remove(sid));
                let reqs = inner.dock_runtime.last_requests.clone();
                let reqs_contain_slot = slot_id
                    .as_deref()
                    .is_some_and(|sid| reqs.iter().any(|r| r.slot_id == sid));
                let mut scheduled = false;
                if reqs_contain_slot {
                    if let Ok(dispatch) = super::dock::relayout::plan_and_dispatch_relayout(
                        &mut inner.dock_runtime,
                        raw_area,
                        &reqs,
                        |h| ops.observe(h).map(|o| o.visible).unwrap_or(raw_area),
                        now,
                    ) {
                        for mv in dispatch.dispatched_moves {
                            if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down()
                            {
                                inner.dock_runtime.begin_shutdown();
                                break;
                            }
                            let orig = inner
                                .dock_runtime
                                .original_state(mv.hwnd, mv.identity_epoch)
                                .copied();
                            ops.dispatch_move(&mv, orig.as_ref());
                        }
                        scheduled = inner.dock_runtime.queue.active(hwnd).is_some()
                            || inner.dock_runtime.queue.queued(hwnd).is_some();
                    }
                }
                if !scheduled
                    && !shutdown.is_shutting_down()
                    && !inner.dock_runtime.is_shutting_down()
                {
                    if let (Some(sid), Some(ex)) = (slot_id.as_ref(), saved_ex) {
                        inner
                            .dock_runtime
                            .occupied_exclusions
                            .insert(sid.clone(), ex);
                    }
                    if let Some(sid) = slot_id.as_deref() {
                        let current = ops.observe(hwnd).map(|o| o.visible).unwrap_or(raw_area);
                        if let Ok(Some(mv)) = crate::api::dock::coordinator::detach_slot_with_kind(
                            &mut inner.dock_runtime,
                            sid,
                            raw_area,
                            current,
                            crate::core::dock::MoveKind::RollbackRestore,
                            now,
                        ) {
                            let orig = inner
                                .dock_runtime
                                .original_state(mv.hwnd, mv.identity_epoch)
                                .copied();
                            ops.dispatch_move(&mv, orig.as_ref());
                        }
                    }
                    inner.dock_runtime.refresh_tiling_deferred(raw_area);
                }
                reservations_changed = true;
            }
        }
    }

    if let Some(ref monitors) = topology_monitors {
        if !shutdown.is_shutting_down()
            && !inner.dock_runtime.is_shutting_down()
            && !inner.dock_runtime.is_dispatch_paused()
        {
            let eff_cfg = inner.effective_runtime_dock_config();
            inner
                .dock_runtime
                .refresh_slot_requests_for_work_area(&eff_cfg, raw_area);
            replan_remaining_healthy_slots(inner, shutdown, raw_area, now, ops);
            inner.dock_runtime.refresh_tiling_deferred(raw_area);
            reservations_changed = true;
            state_changed = true;
        }
        let _ = monitors;
    }
    if relative_reconcile_needed
        && !shutdown.is_shutting_down()
        && !inner.dock_runtime.is_shutting_down()
        && !inner.dock_runtime.is_dispatch_paused()
    {
        let match_cfg = inner.matching_dock_config();
        if match_cfg.enabled
            && (!match_cfg.app_anchors.is_empty()
                || match_cfg
                    .slots
                    .iter()
                    .any(|s| s.enabled && !s.is_screen_edge()))
        {
            if let Some(ref monitors) = topology_monitors {
                ops.reconcile_relative_groups_with_monitors(
                    inner, notifier, shutdown, monitors, now,
                );
            } else {
                ops.reconcile_relative_groups(inner, notifier, shutdown, now);
            }
            reservations_changed = true;
        }
    }
    // Step bounded drag-end recovery probes, delayed visibility transitions,
    // busy-claim retries, and startup deadlines — all gated on live shutdown (§5.3, §6.2, §7.2).
    if !shutdown.is_shutting_down() && !inner.dock_runtime.is_shutting_down() {
        let applied_cfg = inner.effective_runtime_dock_config();
        let relative_drag_count_before = inner.dock_runtime.active_relative_movesize_hwnds.len();
        let (drag_outcomes, drag_changed) = super::dock::events::step_drag_recovery_probes(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            &applied_cfg,
            raw_area,
            now,
            |h| ops.probe_movesize(h),
            |h| ops.observe(h),
            || ops.is_lbutton_down(),
        );
        let mut relative_drag_recovered =
            inner.dock_runtime.active_relative_movesize_hwnds.len() < relative_drag_count_before;
        if drag_changed {
            state_changed = true;
        }
        let mut need_replan = false;
        for outcome in drag_outcomes {
            match outcome {
                UserMoveSizeOutcome::Resized {
                    slot_id,
                    landed_px,
                    axis_extent_px,
                } => {
                    let _ = inner.save_dock_geometry_only(&slot_id, landed_px, axis_extent_px);
                    inner
                        .dock_runtime
                        .update_slot_requested_px(&slot_id, landed_px);
                    need_replan = true;
                }
                UserMoveSizeOutcome::Undocked {
                    slot_id,
                    floating_rect,
                } => {
                    let _ = inner.save_dock_floating_rect_only(&slot_id, floating_rect);
                    need_replan = true;
                }
                UserMoveSizeOutcome::SnapBack { .. } => {
                    need_replan = true;
                }
                UserMoveSizeOutcome::RelativeCompleted {
                    hwnd,
                    binding_epoch,
                } => {
                    if !shutdown.is_shutting_down()
                        && !inner.dock_runtime.is_shutting_down()
                        && !inner.dock_runtime.is_dispatch_paused()
                    {
                        if inner.dock_runtime.cached_monitors.is_empty() {
                            let fresh = ops.refresh_monitors();
                            if !fresh.is_empty() {
                                inner.dock_runtime.cached_monitors = fresh;
                            }
                        }
                        let eff_work_area = inner.effective_work_area();
                        if let super::dock::events::RelativeDragOutcome::Undocked {
                            slot_id,
                            floating_rect,
                            save_floating_rect,
                        } = super::dock::events::stage_relative_drag_completion_with_undock(
                            &mut inner.dock_runtime,
                            Some(&mut inner.dock_ownership),
                            &applied_cfg,
                            eff_work_area,
                            hwnd,
                            binding_epoch,
                            |h| ops.observe(h),
                            |id| ops.verify_identity(id),
                            Vec::new,
                            |h| ops.monitor_display_name_for_hwnd(h),
                        ) {
                            if save_floating_rect {
                                if let Err(e) =
                                    inner.save_dock_floating_rect_only(&slot_id, floating_rect)
                                {
                                    tracing::warn!(
                                        slot_id = %slot_id,
                                        error = %e,
                                        "relative dock floating rect save failed"
                                    );
                                }
                            }
                            notifier.sync_dock_protected(inner.dock_ownership.protected_hwnds());
                            inner.dock_runtime.mark_sse_state_dirty();
                            notifier.rebuild_menu(inner.tray_menu_state());
                        }
                    }
                    relative_drag_recovered = true;
                }
            }
        }
        let topmost_moves = super::dock::coordinator::flush_pending_topmost_clears(
            &mut inner.dock_runtime,
            |id| ops.verify_identity(id),
            now,
        );
        for mv in topmost_moves {
            ops.dispatch_move(&mv, None);
        }
        if need_replan && !shutdown.is_shutting_down() && !inner.dock_runtime.is_shutting_down() {
            replan_remaining_healthy_slots(inner, shutdown, raw_area, now, ops);
            reservations_changed = true;
        }
        if relative_drag_recovered
            && !shutdown.is_shutting_down()
            && !inner.dock_runtime.is_shutting_down()
            && !inner.dock_runtime.is_dispatch_paused()
        {
            ops.reconcile_relative_groups(inner, notifier, shutdown, now);
            reservations_changed = true;
        }
    }

    if !shutdown.is_shutting_down() && !inner.dock_runtime.is_shutting_down() {
        let (vis_relayout, vis_changed) = super::dock::events::step_visibility_transitions(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            raw_area,
            now,
            |h| ops.probe_visibility(h),
            |id| ops.verify_identity(id),
        );
        if vis_changed {
            state_changed = true;
        }
        if vis_relayout && !shutdown.is_shutting_down() && !inner.dock_runtime.is_shutting_down() {
            replan_remaining_healthy_slots(inner, shutdown, raw_area, now, ops);
            reservations_changed = true;
        }
    }

    if !shutdown.is_shutting_down() && !inner.dock_runtime.is_shutting_down() {
        let match_cfg = inner.matching_dock_config();
        let busy_moves = super::dock::events::step_busy_claims(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            &match_cfg,
            raw_area,
            now,
            |id| ops.verify_identity(id),
            |h| ops.capture_original(h),
            |ownership, hwnd, slot_id| {
                let was_dirty = ownership.is_dirty();
                let prev_protected = ownership.is_dock_protected(hwnd);
                ownership.claim_tentative(hwnd, slot_id, false)?;
                if !notifier.try_claim_dock_protected(hwnd) {
                    if !prev_protected {
                        ownership.release_hwnd(hwnd);
                        if !was_dirty {
                            ownership.mark_synced();
                        }
                    }
                    return Err("native_mutation_in_progress".to_string());
                }
                if !was_dirty {
                    ownership.mark_synced();
                }
                Ok(())
            },
            |ownership, hwnd| {
                ownership.release_hwnd(hwnd);
                notifier.sync_dock_protected(ownership.protected_hwnds());
                ownership.mark_synced();
            },
            |h| ops.observe(h).map(|o| o.visible).unwrap_or(raw_area),
        );
        let mut dispatched_busy = false;
        for mv in busy_moves {
            if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
                inner.dock_runtime.begin_shutdown();
                break;
            }
            let orig = inner
                .dock_runtime
                .original_state(mv.hwnd, mv.identity_epoch)
                .copied();
            ops.dispatch_move(&mv, orig.as_ref());
            dispatched_busy = true;
            state_changed = true;
        }
        if dispatched_busy {
            reservations_changed = true;
        }
    }

    if !shutdown.is_shutting_down() && !inner.dock_runtime.is_shutting_down() {
        let already_bound_relative: Vec<String> = inner
            .dock_runtime
            .slots
            .values()
            .filter(|s| {
                s.startup_match_deadline.is_some()
                    && inner
                        .dock_runtime
                        .relative_bindings
                        .contains_key(&s.slot_id)
            })
            .map(|s| s.slot_id.clone())
            .collect();
        for sid in already_bound_relative {
            if let Some(slot) = inner.dock_runtime.slots.get_mut(&sid) {
                slot.startup_match_deadline = None;
                state_changed = true;
            }
            inner.dock_runtime.mark_native_sync_dirty();
        }
        let expired_sids: Vec<String> = inner
            .dock_runtime
            .slots
            .values()
            .filter(|s| {
                s.attached_hwnd().is_none()
                    && !inner
                        .dock_runtime
                        .relative_bindings
                        .contains_key(&s.slot_id)
                    && s.startup_match_deadline.is_some_and(|d| now >= d)
            })
            .map(|s| s.slot_id.clone())
            .collect();
        let mut pre_claimed = std::collections::HashSet::new();
        for sid in &expired_sids {
            if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
                inner.dock_runtime.begin_shutdown();
                break;
            }
            let active_in_group_tx = inner
                .dock_runtime
                .active_group_transactions
                .values()
                .any(|tx| tx.participants.iter().any(|p| p.id == *sid));
            if active_in_group_tx
                || inner
                    .dock_runtime
                    .busy_claims
                    .iter()
                    .any(|b| b.slot_id == *sid)
            {
                pre_claimed.insert(sid.clone());
                continue;
            }
            if matches!(
                ops.scan_startup_slot(inner, notifier, shutdown, sid, now),
                super::commands::DockScanSlotOutcome::Claimed
                    | super::commands::DockScanSlotOutcome::BusyRetry
            ) {
                pre_claimed.insert(sid.clone());
                state_changed = true;
            }
        }
        if !shutdown.is_shutting_down()
            && !inner.dock_runtime.is_shutting_down()
            && super::dock::events::step_startup_deadlines(
                &mut inner.dock_runtime,
                now,
                |_, sid| pre_claimed.contains(sid),
            )
        {
            for sid in &expired_sids {
                let timed_out = inner
                    .dock_runtime
                    .slots
                    .get(sid)
                    .is_some_and(|s| s.status == super::dock::DockSlotStatus::LaunchTimedOut);
                if timed_out {
                    if let Some(prev_cfg) = inner.dock_runtime.applied_dock_slots.get(sid).cloned()
                    {
                        let _ = inner
                            .dock_runtime
                            .ensure_slot_and_request(&prev_cfg, raw_area);
                    } else {
                        inner
                            .dock_runtime
                            .last_requests
                            .retain(|r| r.slot_id != *sid);
                    }
                }
            }
            state_changed = true;
        }
    }

    if !shutdown.is_shutting_down()
        && !inner.dock_runtime.is_shutting_down()
        && super::commands::reconcile_auto_retile_if_settled(inner, raw_area)
    {
        reservations_changed = true;
    }

    if !shutdown.is_shutting_down()
        && !inner.dock_runtime.is_shutting_down()
        && inner.dock_runtime.deferred_tiling_op.is_some()
    {
        if let Ok(area) = inner.effective_work_area_for_tiling() {
            if let Some(op) = inner.dock_runtime.deferred_tiling_op.take() {
                ops.run_deferred_tiling(inner, notifier, op, area);
                reservations_changed = true;
            }
        }
    }

    if state_changed || reservations_changed || inner.dock_ownership.is_dirty() {
        flush_worker_side_effects(
            inner,
            notifier,
            sse_tx,
            last_synced_applied_zones,
            state_changed || reservations_changed,
        );
    }
    // Always publish any pending native dock state/acks even if no SSE state change fired.
    publish_dock_native_sync_if_needed(inner, notifier);
}

/// Initialize enabled Applied dock slots on worker startup (§6.2):
/// seeds slot state & requests, attaches already-running matching windows for
/// `auto_attach_on_startup || auto_launch_on_startup` slots, launches missing
/// `auto_launch_on_startup` targets, and arms `startup_match_deadline`.
fn initialize_dock_startup_with<O: DockWorkerOps>(
    inner: &mut Inner,
    notifier: &NativeNotifier,
    shutdown: &ShutdownHandle,
    now: Instant,
    ops: &mut O,
) {
    if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
        return;
    }
    let applied_cfg = inner.applied_dock_config();
    if !applied_cfg.enabled {
        return;
    }
    let raw = inner.raw_work_area();
    for slot_cfg in &applied_cfg.slots {
        if !slot_cfg.enabled {
            continue;
        }
        let _ = inner.dock_runtime.ensure_slot_and_request(slot_cfg, raw);
    }
    // Arm `EVENT_OBJECT_SHOW` BEFORE scanning/launching startup targets so fast-starting
    // applications launched below cannot race ahead of hook installation (§6.2).
    inner.dock_runtime.set_startup_scan_active(true);
    publish_dock_native_sync_if_needed(inner, notifier);

    // 1. ScreenEdge startup scan & launch (preserves exact Stage 1 semantics).
    for slot_cfg in &applied_cfg.slots {
        if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
            inner.dock_runtime.begin_shutdown();
            break;
        }
        if !slot_cfg.enabled || !slot_cfg.is_screen_edge() {
            continue;
        }
        if !slot_cfg.auto_attach_on_startup && !slot_cfg.auto_launch_on_startup {
            continue;
        }
        let already_attached = inner
            .dock_runtime
            .slots
            .get(&slot_cfg.id)
            .is_some_and(|s| s.attached_hwnd().is_some());
        if already_attached {
            continue;
        }
        let outcome = ops.scan_startup_slot(inner, notifier, shutdown, &slot_cfg.id, now);
        if outcome == super::commands::DockScanSlotOutcome::NoMatch
            && slot_cfg.auto_launch_on_startup
        {
            match ops.launch_dock_slot(slot_cfg) {
                Ok(()) => {
                    if let Some(slot) = inner.dock_runtime.slots.get_mut(&slot_cfg.id) {
                        slot.startup_match_deadline =
                            Some(now + super::dock::STARTUP_MATCH_DEADLINE);
                        slot.last_error = None;
                    }
                    // Immediate post-launch matching check so fast-starting apps whose
                    // window already appeared are claimed without waiting for the 10 s
                    // pre-timeout scan.
                    let _ = ops.scan_startup_slot(inner, notifier, shutdown, &slot_cfg.id, now);
                }
                Err(e) => {
                    if let Some(slot) = inner.dock_runtime.slots.get_mut(&slot_cfg.id) {
                        slot.last_error = Some(e.clone());
                    }
                    tracing::warn!(slot_id = %slot_cfg.id, error = %e, "startup dock target launch failed");
                }
            }
        }
    }

    // 2. Relative startup attach & launch parity: reconcile eligible Relative slots first
    //    (while `startup_scan_active == true`), then launch any still-unbound non-ambiguous
    //    `auto_launch_on_startup` Relative companions and re-reconcile immediately.
    let has_startup_relative = applied_cfg.slots.iter().any(|s| {
        s.enabled && !s.is_screen_edge() && (s.auto_attach_on_startup || s.auto_launch_on_startup)
    });
    if has_startup_relative
        && !shutdown.is_shutting_down()
        && !inner.dock_runtime.is_shutting_down()
    {
        ops.reconcile_relative_groups(inner, notifier, shutdown, now);
        let mut launched_any_relative = false;
        for slot_cfg in &applied_cfg.slots {
            if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
                inner.dock_runtime.begin_shutdown();
                break;
            }
            if !slot_cfg.enabled || slot_cfg.is_screen_edge() || !slot_cfg.auto_launch_on_startup {
                continue;
            }
            let bound_or_active = inner
                .dock_runtime
                .relative_bindings
                .contains_key(&slot_cfg.id)
                || inner
                    .dock_runtime
                    .active_group_transactions
                    .values()
                    .any(|tx| tx.participants.iter().any(|p| p.id == slot_cfg.id));
            let suppressed_or_quarantined =
                inner.dock_runtime.slots.get(&slot_cfg.id).is_some_and(|s| {
                    s.auto_reattach_suppressed
                        || s.status == super::dock::DockSlotStatus::Quarantined
                });
            if bound_or_active || suppressed_or_quarantined {
                continue;
            }
            // Verify zero matching windows exist before launching so blocked/ambiguous/
            // anchor-missing Relative slots never launch duplicate applications.
            let scan_outcome = ops.scan_startup_slot(inner, notifier, shutdown, &slot_cfg.id, now);
            if scan_outcome == super::commands::DockScanSlotOutcome::NoMatch {
                match ops.launch_dock_slot(slot_cfg) {
                    Ok(()) => {
                        if let Some(slot) = inner.dock_runtime.slots.get_mut(&slot_cfg.id) {
                            slot.startup_match_deadline =
                                Some(now + super::dock::STARTUP_MATCH_DEADLINE);
                            slot.last_error = None;
                        }
                        launched_any_relative = true;
                    }
                    Err(e) => {
                        if let Some(slot) = inner.dock_runtime.slots.get_mut(&slot_cfg.id) {
                            slot.last_error = Some(e.clone());
                        }
                        tracing::warn!(slot_id = %slot_cfg.id, error = %e, "startup relative dock target launch failed");
                    }
                }
            }
        }
        if launched_any_relative
            && !shutdown.is_shutting_down()
            && !inner.dock_runtime.is_shutting_down()
        {
            ops.reconcile_relative_groups(inner, notifier, shutdown, now);
        }
    }

    inner.dock_runtime.set_startup_scan_active(false);
    inner.dock_runtime.mark_native_sync_dirty();
    inner.dock_runtime.mark_sse_state_dirty();
}

/// Production command worker event loop.
///
/// Extracted so both `spawn_worker` and unit tests execute the exact same
/// starvation-free deadline scheduler and command dispatch path.
#[allow(clippy::too_many_arguments)]
fn run_worker_loop_with<O: DockWorkerOps>(
    rx: mpsc::Receiver<Command>,
    mut inner: Inner,
    sse_tx: broadcast::Sender<String>,
    notifier: NativeNotifier,
    shutdown: ShutdownHandle,
    hotkey_failures: HotkeyFailures,
    ops: &mut O,
) -> Inner {
    let mut running_cache = None;
    let notifier = Arc::new(notifier);

    // N4 startup sync: seed the native unsnap mirror (and the
    // applied-profile zones it now carries, N1) once, regardless
    // of the dirty flag; later syncs are dirty-gated below.
    let mut last_synced_applied_zones = inner.applied_zone_rects();
    notifier.sync_unsnap_mirror(&inner.unsnap_cache, last_synced_applied_zones.clone());
    inner.unsnap_cache.mark_synced();
    initialize_dock_startup_with(&mut inner, &notifier, &shutdown, Instant::now(), ops);
    inner.dock_runtime.last_retiled_effective_area = Some(inner.effective_work_area());
    notifier.sync_dock_protected(inner.dock_protected_hwnds());
    inner.dock_ownership.mark_synced();
    inner.dock_runtime.mark_native_sync_dirty();
    publish_dock_native_sync_if_needed(&mut inner, &notifier);
    let mut last_synced_tray_menu = inner.tray_menu_state();
    if !last_synced_tray_menu.dock_slots.is_empty() {
        notifier.rebuild_menu(last_synced_tray_menu.clone());
    }
    loop {
        if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
            inner.dock_runtime.begin_shutdown();
            break;
        }

        // Starvation-free scheduling: when dock verification or quarantine
        // reconciliation is pending, check deadlines BEFORE pulling the next
        // command so a burst of back-to-back commands never starves verification.
        let cmd = match inner.dock_runtime.next_verify_at() {
            None => match rx.recv() {
                Ok(cmd) => cmd,
                Err(_) => break,
            },
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    run_dock_verification_tick_with(
                        &mut inner,
                        &notifier,
                        &shutdown,
                        &sse_tx,
                        &mut last_synced_applied_zones,
                        now,
                        ops,
                    );
                    let next_menu = inner.tray_menu_state();
                    if next_menu != last_synced_tray_menu {
                        notifier.rebuild_menu(next_menu.clone());
                        last_synced_tray_menu = next_menu;
                    }
                    continue;
                }
                match rx.recv_timeout(deadline.saturating_duration_since(now)) {
                    Ok(cmd) => cmd,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        run_dock_verification_tick_with(
                            &mut inner,
                            &notifier,
                            &shutdown,
                            &sse_tx,
                            &mut last_synced_applied_zones,
                            Instant::now(),
                            ops,
                        );
                        let next_menu = inner.tray_menu_state();
                        if next_menu != last_synced_tray_menu {
                            notifier.rebuild_menu(next_menu.clone());
                            last_synced_tray_menu = next_menu;
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        };

        // Capture before `cmd.payload` is moved into `handle`. Read-only
        // commands (e.g. StateGet) must not broadcast `state-changed`,
        // otherwise a client refreshing on that event feeds back into
        // another event forever (idle-CPU loop).
        let emits_state_change = cmd.payload.emits_state_change();
        let mut ctx = CommandContext {
            notifier: notifier.clone(),
            shutdown: shutdown.clone(),
            running_cache: &mut running_cache,
            hotkey_failures: hotkey_failures.clone(),
        };
        let result = handle(cmd.payload, &mut inner, &mut ctx);
        let succeeded = result.is_ok();
        // A dropped receiver means no UI is listening - normal.
        if cmd.reply.send(result).is_err() {
            tracing::debug!("command reply receiver was dropped");
        }
        if succeeded {
            if !shutdown.is_shutting_down() && !inner.dock_runtime.is_shutting_down() {
                let raw_area = inner.raw_work_area();
                let _ = super::commands::reconcile_auto_retile_if_settled(&mut inner, raw_area);
                if inner.dock_runtime.deferred_tiling_op.is_some() {
                    if let Ok(area) = inner.effective_work_area_for_tiling() {
                        if let Some(op) = inner.dock_runtime.deferred_tiling_op.take() {
                            ops.run_deferred_tiling(&mut inner, &notifier, op, area);
                        }
                    }
                }
            }
            let sse_emit = emits_state_change || inner.dock_runtime.take_sse_state_dirty();
            flush_worker_side_effects(
                &mut inner,
                &notifier,
                &sse_tx,
                &mut last_synced_applied_zones,
                sse_emit,
            );
            if sse_emit {
                let next_menu = inner.tray_menu_state();
                if next_menu != last_synced_tray_menu {
                    notifier.rebuild_menu(next_menu.clone());
                    last_synced_tray_menu = next_menu;
                }
            }
        } else {
            if inner.dock_ownership.is_dirty() {
                // Backstop: even if a command failed after mutating dock_ownership,
                // keep the native thread's authoritative protection set synced.
                notifier.sync_dock_protected(inner.dock_protected_hwnds());
                inner.dock_ownership.mark_synced();
            }
            // Unconditionally publish dock producer acks/sync even when `handle()`
            // returns `Err(...)` so native batch delivery can never stall (§5.3).
            publish_dock_native_sync_if_needed(&mut inner, &notifier);
        }
    }

    if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
        inner.dock_runtime.begin_shutdown();
        while let Ok(buffered) = rx.try_recv() {
            let _ = buffered
                .reply
                .send(Err(ApiError::Internal("shutdown_in_progress".into())));
        }
    }

    if inner
        .dock_runtime
        .slots
        .values()
        .any(|s| s.attached_hwnd().is_some())
        || !inner.dock_runtime.relative_bindings.is_empty()
        || !inner.dock_runtime.visibility_tokens.is_empty()
        || !inner.dock_ownership.is_empty()
        || inner.dock_runtime.has_pending_work()
    {
        ops.run_shutdown_release(&mut inner);
        notifier.sync_dock_protected(inner.dock_protected_hwnds());
        inner.dock_ownership.mark_synced();
        publish_dock_native_sync_if_needed(&mut inner, &notifier);
    }

    tracing::info!("command worker exiting");
    // Dropping `notifier` and `sse_tx` here stops all producers into the
    // native queue before main performs its final drain (§3.6 step 7).
    drop(notifier);
    drop(sse_tx);
    inner
}

/// Spawn the worker. It exits when every `Command` sender is dropped (main
/// drops its clone at shutdown step 7, after all HTTP handlers have finished).
/// Returns `Err` only if the OS thread itself cannot be spawned.
#[allow(clippy::too_many_arguments)]
pub fn spawn_worker(
    rx: mpsc::Receiver<Command>,
    cfg: AppConfig,
    sse_tx: broadcast::Sender<String>,
    notifier: NativeNotifier,
    shutdown: ShutdownHandle,
    hotkey_failures: HotkeyFailures,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("zoneflow-worker".into())
        .spawn(move || {
            let mut inner = Inner::new(cfg);
            let worker_dpi = crate::platform::win32::verify_thread_per_monitor_v2_awareness();
            inner.dpi_awareness = worker_dpi;
            if !worker_dpi.is_verified() {
                tracing::warn!(
                    "zoneflow-worker thread is not running under Per-Monitor V2 DPI awareness"
                );
            }
            let mut ops = ProdDockWorkerOps;
            let _ = run_worker_loop_with(
                rx,
                inner,
                sse_tx,
                notifier,
                shutdown,
                hotkey_failures,
                &mut ops,
            );
        })
}

/// Spawn the worker with an explicit config file path (isolated from `%APPDATA%`)
/// and return the final [`Inner`] state on thread exit for E2E post-shutdown assertions.
#[allow(clippy::too_many_arguments)]
pub fn spawn_worker_with_config_path(
    rx: mpsc::Receiver<Command>,
    cfg: AppConfig,
    config_path: std::path::PathBuf,
    sse_tx: broadcast::Sender<String>,
    notifier: NativeNotifier,
    shutdown: ShutdownHandle,
    hotkey_failures: HotkeyFailures,
) -> std::io::Result<std::thread::JoinHandle<Inner>> {
    std::thread::Builder::new()
        .name("zoneflow-worker".into())
        .spawn(move || {
            let mut inner = Inner::with_config_path(cfg, config_path);
            let worker_dpi = crate::platform::win32::verify_thread_per_monitor_v2_awareness();
            inner.dpi_awareness = worker_dpi;
            if !worker_dpi.is_verified() {
                tracing::warn!(
                    "zoneflow-worker thread is not running under Per-Monitor V2 DPI awareness"
                );
            }
            let mut ops = ProdDockWorkerOps;
            run_worker_loop_with(
                rx,
                inner,
                sse_tx,
                notifier,
                shutdown,
                hotkey_failures,
                &mut ops,
            )
        })
}

/* --------------------------------- tests --------------------------------- */

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::default_config;
    use crate::platform::native::{HwndSend, NativeQueue, SharedEvent};

    #[test]
    fn worker_replies_and_exits_when_senders_drop() {
        let (tx, rx) = mpsc::channel::<Command>();
        let (sse_tx, _sse_rx) = broadcast::channel(16);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );
        let worker = spawn_worker(
            rx,
            default_config(),
            sse_tx,
            notifier,
            shutdown,
            Arc::new(std::sync::Mutex::new(Vec::new())),
        )
        .expect("spawn worker");

        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(Command {
            payload: CommandPayload::StatusGet,
            reply: reply_tx,
        })
        .unwrap();
        let value = reply_rx.blocking_recv().unwrap().unwrap();
        assert!(value["enabled"].as_bool().unwrap());

        drop(tx);
        worker.join().unwrap();
    }

    /// A read-only `StateGet` must produce no SSE frame, while a mutation
    /// (`Disable`) produces exactly one. A trailing `StateGet` after each
    /// command acts as a deterministic barrier: the worker processes commands
    /// in order, so receiving that barrier's reply proves the preceding
    /// command's loop body (including the emission decision) has completed —
    /// no sleeps or yields needed.
    #[test]
    fn read_only_commands_emit_no_sse_event_but_mutations_do() {
        let (tx, rx) = mpsc::channel::<Command>();
        let (sse_tx, mut sse_rx) = broadcast::channel(16);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );
        let worker = spawn_worker(
            rx,
            default_config(),
            sse_tx,
            notifier,
            shutdown,
            Arc::new(std::sync::Mutex::new(Vec::new())),
        )
        .expect("spawn worker");

        fn send(tx: &mpsc::Sender<Command>, payload: CommandPayload) -> Result<Value, ApiError> {
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(Command {
                payload,
                reply: reply_tx,
            })
            .unwrap();
            reply_rx.blocking_recv().unwrap()
        }

        // Two read-only commands; the second is the barrier.
        send(&tx, CommandPayload::StateGet).unwrap();
        send(&tx, CommandPayload::StateGet).unwrap();
        assert!(
            matches!(
                sse_rx.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ),
            "StateGet must not emit a state-changed event"
        );

        // A mutation emits exactly one event; a trailing read-only command is
        // the barrier proving the emission has already happened.
        send(&tx, CommandPayload::Disable).unwrap();
        send(&tx, CommandPayload::StateGet).unwrap();
        let frame = sse_rx
            .try_recv()
            .expect("Disable must emit one state-changed event");
        let parsed: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(parsed["type"], "state-changed");
        assert!(
            matches!(
                sse_rx.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ),
            "Disable must emit exactly one event"
        );

        // The native completion ack (U-03) must emit exactly one state-changed
        // frame so clients refresh the shared failure slot *after* registration
        // finishes. A trailing StateGet is the barrier proving the emission has
        // happened. If the ack were misclassified as read-only, try_recv would
        // return Empty and this test would fail.
        send(&tx, CommandPayload::HotkeyRegistrationFinished).unwrap();
        send(&tx, CommandPayload::StateGet).unwrap();
        let frame = sse_rx.try_recv().expect(
            "HotkeyRegistrationFinished must emit one post-registration state-changed event",
        );
        let parsed: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(parsed["type"], "state-changed");
        assert!(
            matches!(
                sse_rx.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ),
            "HotkeyRegistrationFinished must emit exactly one event"
        );

        drop(tx);
        worker.join().unwrap();
    }

    /// F4 Pass 3 + N4: the worker pushes the full unsnap-cache mirror
    /// once at startup, and afterwards only when the cache is dirty —
    /// a read-only `StateGet` (which mutates nothing) must not re-push
    /// it. A trailing `StateGet` is the barrier proving the preceding
    /// command's post-success syncs have been queued.
    #[test]
    fn unsnap_mirror_syncs_at_startup_then_only_when_dirty() {
        use crate::platform::native::NativeMessage;
        let (tx, rx) = mpsc::channel::<Command>();
        let (sse_tx, _sse_rx) = broadcast::channel(16);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue.clone(),
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );
        let worker = spawn_worker(
            rx,
            default_config(),
            sse_tx,
            notifier,
            shutdown,
            Arc::new(std::sync::Mutex::new(Vec::new())),
        )
        .expect("spawn worker");

        fn send(tx: &mpsc::Sender<Command>, payload: CommandPayload) {
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(Command {
                payload,
                reply: reply_tx,
            })
            .unwrap();
            reply_rx.blocking_recv().unwrap().unwrap();
        }

        // Startup sync: the mirror is queued before any command runs.
        // A first read-only command acts as the barrier proving the
        // worker thread has started and queued it.
        send(&tx, CommandPayload::StateGet);
        let drained = queue.drain();
        assert!(
            drained
                .iter()
                .any(|m| matches!(m, NativeMessage::UnsnapMirror { .. })),
            "startup must push an UnsnapMirror: {drained:?}"
        );

        // N4 dirty gate: a further read-only command (no cache mutation)
        // must NOT re-push the mirror. Disable also mutates no cache
        // entry, so it must not push one either.
        queue.drain();
        send(&tx, CommandPayload::Disable);
        send(&tx, CommandPayload::StateGet); // barrier
        let drained = queue.drain();
        assert!(
            !drained
                .iter()
                .any(|m| matches!(m, NativeMessage::UnsnapMirror { .. })),
            "clean-cache commands must not re-push the mirror (N4): {drained:?}"
        );

        drop(tx);
        worker.join().unwrap();
    }

    /// Perf H2: the worker pushes overlay zones only after a mutating
    /// command. A read-only `StateGet` (fired on every broadcast refresh)
    /// must not recompute + re-push identical geometry; a mutation
    /// (`Disable`) must push exactly one `SetZones`. Trailing `StateGet`s
    /// are barriers proving the preceding command's post-success syncs ran.
    #[test]
    fn zones_sync_only_after_mutating_commands() {
        use crate::platform::native::NativeMessage;
        let (tx, rx) = mpsc::channel::<Command>();
        let (sse_tx, _sse_rx) = broadcast::channel(16);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue.clone(),
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );
        let worker = spawn_worker(
            rx,
            default_config(),
            sse_tx,
            notifier,
            shutdown,
            Arc::new(std::sync::Mutex::new(Vec::new())),
        )
        .expect("spawn worker");

        fn send(tx: &mpsc::Sender<Command>, payload: CommandPayload) {
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(Command {
                payload,
                reply: reply_tx,
            })
            .unwrap();
            reply_rx.blocking_recv().unwrap().unwrap();
        }

        // Barrier: startup done. Read-only commands push no zones.
        send(&tx, CommandPayload::StateGet);
        queue.drain();
        send(&tx, CommandPayload::StateGet);
        send(&tx, CommandPayload::StateGet); // barrier
        let drained = queue.drain();
        assert!(
            !drained
                .iter()
                .any(|m| matches!(m, NativeMessage::SetZones { .. })),
            "read-only commands must not push zones (H2): {drained:?}"
        );

        // A mutation pushes zones exactly once.
        send(&tx, CommandPayload::Disable);
        send(&tx, CommandPayload::StateGet); // barrier
        let drained = queue.drain();
        let zones_pushes = drained
            .iter()
            .filter(|m| matches!(m, NativeMessage::SetZones { .. }))
            .count();
        assert_eq!(
            zones_pushes, 1,
            "a mutating command must push zones exactly once: {drained:?}"
        );

        drop(tx);
        worker.join().unwrap();
    }

    #[test]
    fn unsnap_mirror_resyncs_when_applied_zones_change_without_cache_mutation() {
        use crate::platform::native::NativeMessage;
        let (tx, rx) = mpsc::channel::<Command>();
        let (sse_tx, _sse_rx) = broadcast::channel(16);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue.clone(),
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );
        let mut cfg = default_config();
        let active = cfg.active_profile.clone();
        if let Some(profile) = cfg.profiles.get_mut(&active) {
            profile.zones.push(crate::core::config::Zone {
                id: 1,
                label: "Main".into(),
                x: 0.0,
                y: 0.0,
                w: 50.0,
                h: 100.0,
                gap: 0,
                ..Default::default()
            });
        }
        let worker = spawn_worker(
            rx,
            cfg,
            sse_tx,
            notifier,
            shutdown,
            Arc::new(std::sync::Mutex::new(Vec::new())),
        )
        .expect("spawn worker");

        fn send(tx: &mpsc::Sender<Command>, payload: CommandPayload) {
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(Command {
                payload,
                reply: reply_tx,
            })
            .unwrap();
            reply_rx.blocking_recv().unwrap().unwrap();
        }

        // Startup must push UnsnapMirror and initialize the shared
        // dock-protected set synchronously on the queue.
        send(&tx, CommandPayload::StateGet);
        let startup = queue.drain();
        assert!(
            queue.dock_protected_snapshot().is_empty(),
            "startup dock_protected set should start empty when no docks are active"
        );
        let initial_zones = startup.iter().find_map(|m| match m {
            NativeMessage::UnsnapMirror { applied_zones, .. } => Some(applied_zones.clone()),
            _ => None,
        });
        assert!(initial_zones.is_some(), "startup must push UnsnapMirror");

        // Changing zone gaps mutates applied_zones geometry without touching
        // unsnap_cache; the worker must still re-push UnsnapMirror with the
        // updated rectangles so native drag-start unsnap never sees stale zones.
        send(&tx, CommandPayload::ZoneGapSetAll { gap: 24 });
        send(&tx, CommandPayload::StateGet); // barrier
        let after_gap = queue.drain();
        let updated_zones = after_gap.iter().find_map(|m| match m {
            NativeMessage::UnsnapMirror { applied_zones, .. } => Some(applied_zones.clone()),
            _ => None,
        });
        assert!(
            updated_zones.is_some(),
            "applied_zones change must resync UnsnapMirror even when unsnap_cache is clean: {after_gap:?}"
        );
        assert_ne!(
            updated_zones, initial_zones,
            "resynced UnsnapMirror must carry the updated applied_zones geometry"
        );

        drop(tx);
        worker.join().unwrap();
    }

    #[test]
    fn dock_ownership_pre_mutation_sync_and_validated_reservation_commit() {
        use crate::core::dock::{DockReservation, DockReservationError, DockSide};
        use crate::core::engine_core::Rect;
        use crate::platform::native::NativeQueue;
        use std::sync::OnceLock;

        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
        let mut inner = Inner::new(crate::core::config::default_config());

        // Pre-mutation claim publishes protection synchronously before any Win32 call.
        inner
            .claim_dock_tentative(777, "slot-0", false, &notifier)
            .expect("tentative claim must succeed");
        assert!(queue.is_dock_protected(777));
        assert!(!inner.dock_ownership.is_dirty());
        assert_eq!(queue.len(), 0);

        // Release publishes synchronously as well.
        inner.release_dock_slot("slot-0", &notifier);
        assert!(!queue.is_dock_protected(777));

        // Non-blocking per-HWND busy deferral: while native mutation is active
        // on 888, claiming 888 defers immediately while claiming 999 succeeds.
        let native_guard = queue
            .try_begin_native_mutation(888)
            .expect("unprotected hwnd 888 must acquire native guard");
        assert_eq!(
            inner.claim_dock_tentative(888, "slot-busy", false, &notifier),
            Err("native_mutation_in_progress".to_string())
        );
        assert!(!inner.dock_ownership.is_dock_protected(888));
        assert!(!queue.is_dock_protected(888));
        inner
            .claim_dock_tentative(999, "slot-other", false, &notifier)
            .expect("unrelated hwnd 999 must claim immediately while 888 is busy");
        assert!(queue.is_dock_protected(999));
        drop(native_guard);
        inner
            .claim_dock_tentative(888, "slot-busy", false, &notifier)
            .expect("hwnd 888 must claim once native mutation guard drops");
        inner.release_dock_slot("slot-busy", &notifier);
        inner.release_dock_slot("slot-other", &notifier);

        // Reservation validation rejects oversized, overlapping, and off-strip dock geometry.
        let raw = inner.raw_work_area();
        if raw.w >= 800 && raw.h >= 600 {
            let oversized = DockReservation {
                side: DockSide::Right,
                extent_px: raw.w,
            };
            assert!(matches!(
                inner.commit_dock_reservation(
                    oversized,
                    Rect {
                        x: raw.x,
                        y: raw.y,
                        w: raw.w,
                        h: raw.h,
                    }
                ),
                Err(DockReservationError::ExceedsTilingFloor { .. })
            ));
            assert!(inner.dock_runtime.committed_reservations.is_empty());

            let candidate = DockReservation {
                side: DockSide::Right,
                extent_px: 200,
            };
            // Actual dock rect wider than reserved extent overlaps the effective work area.
            let overlapping_actual = Rect {
                x: raw.x + raw.w - 300,
                y: raw.y,
                w: 300,
                h: raw.h,
            };
            assert!(matches!(
                inner.commit_dock_reservation(candidate, overlapping_actual),
                Err(DockReservationError::OverlapsEffectiveWorkArea { .. })
            ));
            assert!(inner.dock_runtime.committed_reservations.is_empty());

            // Off-screen actual dock rect (disjoint from tiling area, but not in reserved strip)
            // must be rejected so phantom reservations cannot be committed.
            let offscreen_actual = Rect {
                x: raw.x - 400,
                y: raw.y,
                w: 200,
                h: raw.h,
            };
            assert!(matches!(
                inner.commit_dock_reservation(candidate, offscreen_actual),
                Err(DockReservationError::OutsideReservedStrip { .. })
            ));
            assert!(inner.dock_runtime.committed_reservations.is_empty());

            // Valid actual dock rect within the intended right strip commits cleanly.
            let valid_actual = Rect {
                x: raw.x + raw.w - 200,
                y: raw.y,
                w: 200,
                h: raw.h,
            };
            let eff = inner
                .commit_dock_reservation(candidate, valid_actual)
                .expect("valid dock reservation must commit");
            assert_eq!(eff.w, raw.w - 200);
            assert_eq!(inner.effective_work_area(), eff);
        }
    }

    #[test]
    fn flush_worker_side_effects_syncs_dock_protected_and_state_changed() {
        let mut inner = Inner::new(default_config());
        let (sse_tx, mut sse_rx) = broadcast::channel(16);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let mut last_zones = inner.applied_zone_rects();

        inner
            .dock_ownership
            .claim_tentative(999, "slot-1", false)
            .unwrap();
        assert!(inner.dock_ownership.is_dirty());

        flush_worker_side_effects(&mut inner, &notifier, &sse_tx, &mut last_zones, true);

        assert!(!inner.dock_ownership.is_dirty());
        let event = sse_rx.try_recv().expect("state-changed broadcast");
        assert!(event.contains("state-changed"));
    }

    struct MockDockWorkerOps {
        observed: std::collections::HashMap<isize, crate::core::dock::ObservedWindowState>,
        identity_result: crate::platform::win32::IdentityVerification,
        dispatched_restores: Vec<(isize, Option<crate::platform::win32::OriginalWindowState>)>,
        deferred_ops: Vec<(
            crate::api::dock::DeferredTilingOp,
            crate::core::engine_core::Rect,
        )>,
    }

    impl MockDockWorkerOps {
        fn new() -> Self {
            Self {
                observed: std::collections::HashMap::new(),
                identity_result: crate::platform::win32::IdentityVerification::Match,
                dispatched_restores: Vec::new(),
                deferred_ops: Vec::new(),
            }
        }
    }

    impl DockWorkerOps for MockDockWorkerOps {
        fn observe(&self, hwnd: isize) -> Option<crate::core::dock::ObservedWindowState> {
            self.observed.get(&hwnd).copied()
        }

        fn verify_identity(
            &self,
            _id: &crate::platform::win32::WindowIdentity,
        ) -> crate::platform::win32::IdentityVerification {
            self.identity_result
        }

        fn dispatch_move(
            &mut self,
            mv: &crate::core::dock::PendingMove,
            original_state: Option<&crate::platform::win32::OriginalWindowState>,
        ) {
            if mv.kind.is_restore() {
                self.dispatched_restores
                    .push((mv.hwnd, original_state.copied()));
            }
        }

        fn retry_move(
            &mut self,
            hwnd: isize,
            _next_outer: crate::core::engine_core::Rect,
            _topmost: Option<bool>,
            kind: crate::core::dock::MoveKind,
            original_state: Option<&crate::platform::win32::OriginalWindowState>,
        ) {
            if kind.is_restore() {
                self.dispatched_restores
                    .push((hwnd, original_state.copied()));
            }
        }

        fn run_deferred_tiling(
            &mut self,
            _inner: &mut Inner,
            _notifier: &NativeNotifier,
            op: crate::api::dock::DeferredTilingOp,
            area: crate::core::engine_core::Rect,
        ) {
            self.deferred_ops.push((op, area));
        }
    }

    #[test]
    fn worker_500_command_burst_does_not_starve_dock_verification() {
        use crate::core::dock::{ObservedWindowState, PendingMove};
        use crate::core::engine_core::Rect;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        // Execute the PRODUCTION `run_worker_loop_with` scheduler against a 500-command
        // burst while a due PendingMove is active: verification MUST preempt the burst
        // before commands finish draining and settle cleanly.
        let mut inner = Inner::new(default_config());
        let (sse_tx, mut sse_rx) = broadcast::channel(16);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );

        let target = Rect {
            x: 1520,
            y: 0,
            w: 400,
            h: 1040,
        };
        let t0 = Instant::now() - Duration::from_millis(200);
        let mv = PendingMove::new(
            1,
            777,
            Rect {
                x: 0,
                y: 0,
                w: 400,
                h: 400,
            },
            target,
            target,
            t0,
            2,
        );
        assert!(inner.dock_runtime.queue.enqueue(mv).is_some());

        let (tx, rx) = mpsc::channel::<Command>();
        let mut replies = Vec::with_capacity(500);
        for _ in 0..500 {
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(Command {
                payload: CommandPayload::StateGet,
                reply: reply_tx,
            })
            .unwrap();
            replies.push(reply_rx);
        }

        let observe_count = Arc::new(AtomicUsize::new(0));
        let observe_count_clone = observe_count.clone();
        struct CountingOps {
            target: Rect,
            observe_count: Arc<AtomicUsize>,
        }
        impl DockWorkerOps for CountingOps {
            fn observe(&self, _hwnd: isize) -> Option<ObservedWindowState> {
                self.observe_count.fetch_add(1, Ordering::SeqCst);
                Some(ObservedWindowState::rect_only(self.target))
            }
            fn verify_identity(
                &self,
                _id: &crate::platform::win32::WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                _mv: &PendingMove,
                _orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _hwnd: isize,
                _next_outer: Rect,
                _topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
        }

        let handle = std::thread::spawn(move || {
            let mut ops = CountingOps {
                target,
                observe_count: observe_count_clone,
            };
            run_worker_loop_with(
                rx,
                inner,
                sse_tx,
                notifier,
                shutdown,
                Arc::new(std::sync::Mutex::new(Vec::new())),
                &mut ops,
            )
        });

        // Wait for all 500 commands to complete; first verification tick must already
        // have preempted the burst before command #1 ran.
        for r in replies {
            assert!(r.blocking_recv().unwrap().is_ok());
        }
        assert!(
            observe_count.load(Ordering::SeqCst) >= 1,
            "production scheduler must run due verification before draining 500 commands"
        );

        // Keep channel open briefly so the second verification tick settles the move.
        let deadline = Instant::now() + Duration::from_millis(250);
        while observe_count.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(tx);
        let final_inner = handle.join().unwrap();

        assert!(!final_inner.dock_runtime.has_pending_work());
        assert!(observe_count.load(Ordering::SeqCst) >= 2);
        assert!(
            sse_rx.try_recv().is_ok(),
            "verification settlement must flush state-changed"
        );
    }

    #[test]
    fn persistent_query_failure_does_not_busy_loop_or_starve_commands() {
        use crate::api::dock::{DockSlotStatus, ManagedSlotRuntime};
        use crate::core::dock::{DockSide, PendingMove};
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{IdentityVerification, WindowIdentity};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let mut inner = Inner::new(default_config());
        let (sse_tx, _sse_rx) = broadcast::channel(16);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );

        let origin = Rect {
            x: 100,
            y: 100,
            w: 400,
            h: 400,
        };
        let target = Rect {
            x: 1520,
            y: 0,
            w: 400,
            h: 1040,
        };
        let epoch = inner.dock_runtime.next_identity_epoch();
        let mut slot = ManagedSlotRuntime::new("s1", DockSide::Right, true);
        slot.status = DockSlotStatus::RelayoutInFlight;
        slot.identity_epoch = epoch;
        slot.attached_identity = Some(WindowIdentity {
            hwnd: 555,
            pid: 99,
            process_creation_time: 1099,
            exe_path_normalized: "c:\\apps\\tool.exe".into(),
            class_name: "ToolWnd".into(),
        });
        inner.dock_runtime.slots.insert("s1".into(), slot);
        inner
            .dock_ownership
            .claim_tentative(555, "s1", false)
            .unwrap();

        // Start 500ms ago so deadline expires in ~100ms.
        let t0 = Instant::now() - Duration::from_millis(500);
        let mv = PendingMove::new(1, 555, origin, target, target, t0, 2).with_identity_epoch(epoch);
        assert!(inner.dock_runtime.queue.enqueue(mv).is_some());

        let (tx, rx) = mpsc::channel::<Command>();
        let mut replies = Vec::new();
        for _ in 0..20 {
            let (reply_tx, reply_rx) = oneshot::channel();
            tx.send(Command {
                payload: CommandPayload::StateGet,
                reply: reply_tx,
            })
            .unwrap();
            replies.push(reply_rx);
        }

        let verify_calls = Arc::new(AtomicUsize::new(0));
        let verify_calls_clone = verify_calls.clone();
        struct FailingIdOps {
            verify_calls: Arc<AtomicUsize>,
        }
        impl DockWorkerOps for FailingIdOps {
            fn observe(&self, _hwnd: isize) -> Option<crate::core::dock::ObservedWindowState> {
                None
            }
            fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
                self.verify_calls.fetch_add(1, Ordering::SeqCst);
                IdentityVerification::QueryFailure
            }
            fn dispatch_move(
                &mut self,
                _mv: &PendingMove,
                _orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _hwnd: isize,
                _next_outer: Rect,
                _topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
        }

        let handle = std::thread::spawn(move || {
            let mut ops = FailingIdOps {
                verify_calls: verify_calls_clone,
            };
            run_worker_loop_with(
                rx,
                inner,
                sse_tx,
                notifier,
                shutdown,
                Arc::new(std::sync::Mutex::new(Vec::new())),
                &mut ops,
            )
        });

        // All 20 commands must complete immediately (no starvation).
        for r in replies {
            assert!(r.blocking_recv().unwrap().is_ok());
        }
        // Let the ~100ms deadline elapse so the move quarantines cleanly.
        std::thread::sleep(Duration::from_millis(160));
        drop(tx);
        let final_inner = handle.join().unwrap();

        let calls = verify_calls.load(Ordering::SeqCst);
        assert!(
            (1..=25).contains(&calls),
            "persistent QueryFailure must advance timers rather than busy-looping (saw {calls} calls)"
        );
        assert!(final_inner.dock_runtime.queue.is_quarantined(555));
        assert!(
            final_inner.dock_ownership.is_dock_protected(555),
            "QueryFailure must fail closed and preserve ownership"
        );
    }

    #[test]
    fn worker_detach_restoration_passes_original_state_and_releases_ownership() {
        use crate::api::dock::coordinator::detach_slot;
        use crate::api::dock::{DockSlotStatus, ManagedSlotRuntime, OriginalWindowState};
        use crate::core::dock::{DockSide, ObservedWindowState};
        use crate::core::engine_core::Rect;
        use crate::platform::win32::WindowIdentity;
        use std::time::Duration;

        let mut inner = Inner::new(default_config());
        let (sse_tx, _sse_rx) = broadcast::channel(16);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue.clone(),
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );
        let mut last_zones = inner.applied_zone_rects();

        let orig_rect = Rect {
            x: 120,
            y: 80,
            w: 900,
            h: 700,
        };
        let dock_rect = Rect {
            x: 1520,
            y: 0,
            w: 400,
            h: 1040,
        };
        let orig_state = OriginalWindowState::from_visible_rect(orig_rect, true, false, false);
        let epoch = inner.dock_runtime.next_identity_epoch();
        let mut slot = ManagedSlotRuntime::new("s1", DockSide::Right, true);
        slot.status = DockSlotStatus::Attached;
        slot.identity_epoch = epoch;
        slot.attached_identity = Some(WindowIdentity {
            hwnd: 777,
            pid: 42,
            process_creation_time: 1042,
            exe_path_normalized: "c:\\apps\\tool.exe".into(),
            class_name: "ToolWnd".into(),
        });
        inner.dock_runtime.slots.insert("s1".into(), slot);
        inner
            .dock_runtime
            .capture_original_state_once(777, epoch, orig_state);
        inner
            .claim_dock_tentative(777, "s1", false, &notifier)
            .unwrap();

        let t0 = Instant::now();
        let raw = inner.raw_work_area();
        let mv = detach_slot(&mut inner.dock_runtime, "s1", raw, dock_rect, t0)
            .unwrap()
            .expect("detach move dispatched");
        assert!(mv.kind.is_restore());

        let mut ops = MockDockWorkerOps::new();
        // Partially-applied intermediate rect settles twice -> triggers RetryMove
        // passing the preserved OriginalWindowState to restore_window_state_async.
        let partial_rect = Rect {
            x: 200,
            y: 100,
            w: 800,
            h: 600,
        };
        ops.observed.insert(
            777,
            ObservedWindowState::new(partial_rect, true, false, false),
        );
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t0 + Duration::from_millis(40),
            &mut ops,
        );
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t0 + Duration::from_millis(80),
            &mut ops,
        );
        assert_eq!(ops.dispatched_restores.len(), 1);
        assert_eq!(ops.dispatched_restores[0].0, 777);
        assert_eq!(ops.dispatched_restores[0].1, Some(orig_state));

        // Next two ticks: window lands at restored rect + zoomed=true + topmost=false.
        ops.observed
            .insert(777, ObservedWindowState::new(orig_rect, true, false, false));
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t0 + Duration::from_millis(160),
            &mut ops,
        );
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t0 + Duration::from_millis(200),
            &mut ops,
        );

        assert!(!inner.dock_ownership.is_dock_protected(777));
        assert!(!queue.is_dock_protected(777));
        assert!(inner.dock_runtime.original_state(777, epoch).is_none());
        assert_eq!(
            inner.dock_runtime.slots["s1"].status,
            DockSlotStatus::Disabled
        );
    }

    #[test]
    fn tiling_and_auto_snap_defer_during_unsafe_relayout_and_resume_on_settle() {
        use crate::api::dock::relayout::plan_and_dispatch_relayout;
        use crate::api::dock::{DockSlotStatus, ManagedSlotRuntime};
        use crate::core::dock::{
            DockLayoutRequest, DockSide, ObservedWindowState, SlotDockReservation,
        };
        use crate::core::engine_core::Rect;
        use crate::platform::win32::WindowIdentity;
        use std::time::Duration;

        let mut cfg = default_config();
        cfg.settings.auto_snap_new_windows = true;
        let mut inner = Inner::new(cfg);
        let raw = inner.raw_work_area();
        if raw.w < 1000 || raw.h < 600 {
            return;
        }
        let (sse_tx, _sse_rx) = broadcast::channel(16);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );
        let mut last_zones = inner.applied_zone_rects();

        // Pick a wide dock extent (> (raw.w - 480) / 2) so Left -> Right transition
        // temporarily violates the 480px tiling floor and must defer tiling.
        let wide_px = ((raw.w - 480) / 2 + 60).min(raw.w - 480);
        let old_rect = Rect {
            x: raw.x,
            y: raw.y,
            w: wide_px,
            h: raw.h,
        };
        let new_rect = Rect {
            x: raw.x + raw.w - wide_px,
            y: raw.y,
            w: wide_px,
            h: raw.h,
        };

        let epoch = inner.dock_runtime.next_identity_epoch();
        let mut slot = ManagedSlotRuntime::new("wide", DockSide::Left, true);
        slot.status = DockSlotStatus::Attached;
        slot.identity_epoch = epoch;
        slot.attached_identity = Some(WindowIdentity {
            hwnd: 808,
            pid: 55,
            process_creation_time: 1055,
            exe_path_normalized: "c:\\apps\\wide.exe".into(),
            class_name: "WideWnd".into(),
        });
        inner.dock_runtime.slots.insert("wide".into(), slot);
        inner
            .dock_runtime
            .committed_reservations
            .push(SlotDockReservation {
                slot_id: "wide".into(),
                side: DockSide::Left,
                extent_px: wide_px,
                gap_px: 0,
            });

        let t0 = Instant::now();
        let reqs = vec![DockLayoutRequest {
            slot_id: "wide".into(),
            side: DockSide::Right,
            requested_px: wide_px,
            min_px: 200,
            max_px: wide_px,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        }];
        let dispatch =
            plan_and_dispatch_relayout(&mut inner.dock_runtime, raw, &reqs, |_| old_rect, t0)
                .expect("wide relayout plan");
        assert!(dispatch.tiling_deferred);
        assert!(inner.is_tiling_deferred_for_dock_relayout());
        assert!(inner.effective_work_area_for_tiling().is_err());
        assert!(inner.drag_zones().is_empty());
        assert!(inner.applied_zone_rects().is_empty());

        // Simulate deferred retile request while relayout is in flight.
        inner.dock_runtime.deferred_tiling_op = Some(crate::api::dock::DeferredTilingOp::Retile);

        // Settle the Right move across two verification ticks -> deferral clears
        // and the deferred retile executes with the new safe work area.
        let mut ops = MockDockWorkerOps::new();
        ops.observed
            .insert(808, ObservedWindowState::new(new_rect, false, false, false));
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t0 + Duration::from_millis(40),
            &mut ops,
        );
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t0 + Duration::from_millis(80),
            &mut ops,
        );

        assert!(!inner.is_tiling_deferred_for_dock_relayout());
        assert!(inner.dock_runtime.deferred_tiling_op.is_none());
        assert_eq!(ops.deferred_ops.len(), 1);
        assert_eq!(
            ops.deferred_ops[0].0,
            crate::api::dock::DeferredTilingOp::Retile
        );
        assert_eq!(ops.deferred_ops[0].1.w, raw.w - wide_px);
    }

    #[test]
    fn deferred_profile_apply_preserves_launch_semantics_and_metadata_via_production_worker() {
        use crate::api::dock::relayout::plan_and_dispatch_relayout;
        use crate::api::dock::{DeferredTilingOp, DockSlotStatus, ManagedSlotRuntime};
        use crate::api::dto::ApplyIntent;
        use crate::core::config::Profile;
        use crate::core::dock::{
            DockLayoutRequest, DockSide, ObservedWindowState, SlotDockReservation,
        };
        use crate::core::engine_core::Rect;
        use crate::platform::win32::WindowIdentity;
        use std::time::Duration;

        let mut cfg = default_config();
        cfg.profiles.insert(
            "Coding".into(),
            Profile {
                name: "Coding".into(),
                hotkey: String::new(),
                zones: Vec::new(),
            },
        );
        let mut inner = Inner::new(cfg);
        let raw = inner.raw_work_area();
        if raw.w < 1000 || raw.h < 600 {
            return;
        }
        let (sse_tx, _sse_rx) = broadcast::channel(16);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );

        let wide_px = ((raw.w - 480) / 2 + 60).min(raw.w - 480);
        let old_rect = Rect {
            x: raw.x,
            y: raw.y,
            w: wide_px,
            h: raw.h,
        };
        let new_rect = Rect {
            x: raw.x + raw.w - wide_px,
            y: raw.y,
            w: wide_px,
            h: raw.h,
        };

        let epoch = inner.dock_runtime.next_identity_epoch();
        let mut slot = ManagedSlotRuntime::new("wide", DockSide::Left, true);
        slot.status = DockSlotStatus::Attached;
        slot.identity_epoch = epoch;
        slot.attached_identity = Some(WindowIdentity {
            hwnd: 909,
            pid: 66,
            process_creation_time: 1066,
            exe_path_normalized: "c:\\apps\\wide.exe".into(),
            class_name: "WideWnd".into(),
        });
        inner.dock_runtime.slots.insert("wide".into(), slot);
        inner
            .dock_runtime
            .committed_reservations
            .push(SlotDockReservation {
                slot_id: "wide".into(),
                side: DockSide::Left,
                extent_px: wide_px,
                gap_px: 0,
            });

        let t0 = Instant::now();
        let reqs = vec![DockLayoutRequest {
            slot_id: "wide".into(),
            side: DockSide::Right,
            requested_px: wide_px,
            min_px: 200,
            max_px: wide_px,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: false,
        }];
        let dispatch =
            plan_and_dispatch_relayout(&mut inner.dock_runtime, raw, &reqs, |_| old_rect, t0)
                .expect("wide relayout plan");
        assert!(dispatch.tiling_deferred);

        // Run through the PRODUCTION `run_worker_loop_with` scheduler with a custom
        // `DockWorkerOps` that delegates `run_deferred_tiling` to the real
        // `execute_deferred_profile_apply` path so we verify full end-to-end semantics.
        struct DeferredApplyProdOps {
            target: Rect,
            captured_ops: Arc<std::sync::Mutex<Vec<DeferredTilingOp>>>,
        }
        impl DockWorkerOps for DeferredApplyProdOps {
            fn observe(&self, _hwnd: isize) -> Option<ObservedWindowState> {
                Some(ObservedWindowState::new(self.target, false, false, false))
            }
            fn verify_identity(
                &self,
                _id: &WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                _mv: &crate::core::dock::PendingMove,
                _orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _hwnd: isize,
                _next_outer: Rect,
                _topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                inner: &mut Inner,
                notifier: &NativeNotifier,
                op: DeferredTilingOp,
                _area: Rect,
            ) {
                self.captured_ops.lock().unwrap().push(op.clone());
                if let DeferredTilingOp::ApplyProfile { name, launch } = op {
                    let _ = crate::api::commands::execute_deferred_profile_apply(
                        inner, notifier, &name, launch,
                    );
                }
            }
        }

        let captured_ops = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_clone = captured_ops.clone();
        let (tx, rx) = mpsc::channel::<Command>();
        let handle = std::thread::spawn(move || {
            let mut ops = DeferredApplyProdOps {
                target: new_rect,
                captured_ops: captured_clone,
            };
            run_worker_loop_with(
                rx,
                inner,
                sse_tx,
                notifier,
                shutdown,
                Arc::new(std::sync::Mutex::new(Vec::new())),
                &mut ops,
            )
        });

        // 1. Select "Coding" profile, then invoke LaunchArrange while relayout is deferred.
        let (sel_tx, sel_rx) = oneshot::channel();
        tx.send(Command {
            payload: CommandPayload::ProfileSelect {
                name: "Coding".into(),
                discard_dirty: false,
            },
            reply: sel_tx,
        })
        .unwrap();
        assert!(sel_rx.blocking_recv().unwrap().is_ok());

        let (la_tx, la_rx) = oneshot::channel();
        tx.send(Command {
            payload: CommandPayload::LaunchArrange {
                discard_dirty: false,
            },
            reply: la_tx,
        })
        .unwrap();
        let la_res = la_rx.blocking_recv().unwrap();
        assert!(
            la_res.is_err(),
            "LaunchArrange must defer while relayout is unsafe"
        );

        // 2. Wait for production worker verification ticks to settle the dock move
        //    and execute the deferred ApplyProfile { name: "Coding", launch: true }.
        let deadline = Instant::now() + Duration::from_millis(400);
        while captured_ops.lock().unwrap().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(tx);
        let final_inner = handle.join().unwrap();

        let ops_ran = captured_ops.lock().unwrap();
        assert_eq!(
            *ops_ran,
            vec![DeferredTilingOp::ApplyProfile {
                name: "Coding".into(),
                launch: true,
            }],
            "deferred profile apply must preserve target profile name and launch=true semantics"
        );
        assert_eq!(final_inner.applied_profile, "Coding");
        let last_apply = final_inner
            .last_apply
            .as_ref()
            .expect("last_apply recorded after deferred profile apply");
        assert_eq!(last_apply.profile, "Coding");
        assert_eq!(last_apply.intent, ApplyIntent::LaunchArrange);
    }

    #[test]
    fn worker_quarantine_reconciliation_conflict_reaches_terminal_outcome() {
        use super::super::dock::coordinator::enqueue_slot_move;
        use super::super::dock::{
            DockSlotStatus, ManagedSlotRuntime, QUARANTINE_RECONCILE_INTERVAL,
        };
        use crate::core::dock::{
            DockLayoutRequest, DockSide, MoveKind, ObservedWindowState, SlotDockReservation,
        };
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{OriginalWindowState, WindowIdentity};
        use std::time::Duration;

        // Case A: Conflict with existing committed reservation -> ReconcileRelayoutNeeded
        // MUST include the reconciled slot in plan_and_dispatch_relayout and drive it to a
        // terminal state (Attached or Disabled) rather than stranding it in RelayoutInFlight.
        let mut inner = Inner::new(default_config());
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _) = broadcast::channel::<String>(16);
        let mut last_zones = inner.applied_zone_rects();
        let raw = inner.raw_work_area();
        // Choose two side widths whose sum leaves < MIN_EFFECTIVE_W (640px)
        // on any host monitor resolution, guaranteeing a real conflict.
        let conflict_w = ((raw.w - 640) / 2 + 100).max(400);

        let s2_rect = Rect {
            x: raw.x,
            y: raw.y,
            w: conflict_w,
            h: raw.h,
        };
        let s1_target = Rect {
            x: raw.x + raw.w - conflict_w,
            y: raw.y,
            w: conflict_w,
            h: raw.h,
        };
        let s1_orig = Rect {
            x: raw.x + 200,
            y: raw.y + 200,
            w: 500,
            h: 400,
        };

        let mut slot2 = ManagedSlotRuntime::new("s2", DockSide::Left, true);
        slot2.status = DockSlotStatus::Attached;
        slot2.identity_epoch = inner.dock_runtime.next_identity_epoch();
        slot2.attached_identity = Some(WindowIdentity {
            hwnd: 912,
            pid: 12,
            process_creation_time: 1012,
            exe_path_normalized: "c:\\apps\\s2.exe".into(),
            class_name: "S2".into(),
        });
        slot2.last_landed_rect = Some(s2_rect);
        inner.dock_runtime.slots.insert("s2".into(), slot2);
        inner
            .dock_runtime
            .committed_reservations
            .push(SlotDockReservation {
                slot_id: "s2".into(),
                side: DockSide::Left,
                extent_px: conflict_w,
                gap_px: 0,
            });

        let epoch1 = inner.dock_runtime.next_identity_epoch();
        let mut slot1 = ManagedSlotRuntime::new("s1", DockSide::Right, true);
        slot1.status = DockSlotStatus::RelayoutInFlight;
        slot1.identity_epoch = epoch1;
        slot1.attached_identity = Some(WindowIdentity {
            hwnd: 911,
            pid: 11,
            process_creation_time: 1011,
            exe_path_normalized: "c:\\apps\\s1.exe".into(),
            class_name: "S1".into(),
        });
        inner.dock_runtime.slots.insert("s1".into(), slot1);
        inner.dock_runtime.capture_original_state_once(
            911,
            epoch1,
            OriginalWindowState::from_visible_rect(s1_orig, false, false, false),
        );
        inner
            .claim_dock_tentative(911, "s1", false, &notifier)
            .unwrap();
        inner
            .claim_dock_tentative(912, "s2", false, &notifier)
            .unwrap();
        inner.dock_runtime.last_requests = vec![
            DockLayoutRequest {
                slot_id: "s2".into(),
                side: DockSide::Left,
                requested_px: conflict_w,
                min_px: conflict_w,
                max_px: conflict_w,
                gap_px: 0,
                is_percent: false,
                reserve_space: true,
                allow_min_size_expand: false,
            },
            DockLayoutRequest {
                slot_id: "s1".into(),
                side: DockSide::Right,
                requested_px: conflict_w,
                min_px: conflict_w,
                max_px: conflict_w,
                gap_px: 0,
                is_percent: false,
                reserve_space: true,
                allow_min_size_expand: false,
            },
        ];

        let t0 = Instant::now();
        let _ = enqueue_slot_move(
            &mut inner.dock_runtime,
            911,
            s1_orig,
            s1_target,
            s1_target,
            Some(false),
            Some(false),
            None,
            0,
            epoch1,
            MoveKind::AttachOrRelayout,
            t0,
        )
        .expect("enqueued");

        let mut ops = MockDockWorkerOps::new();
        ops.observed.insert(
            911,
            ObservedWindowState::new(
                Rect {
                    x: raw.x + raw.w - 300,
                    y: raw.y,
                    w: 300,
                    h: raw.h,
                },
                false,
                false,
                false,
            ),
        );
        ops.observed
            .insert(912, ObservedWindowState::new(s2_rect, false, false, false));

        // 1. Timeout s1 into quarantine.
        let t_timeout = t0 + Duration::from_millis(700);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t_timeout,
            &mut ops,
        );
        assert!(inner.dock_runtime.queue.is_quarantined(911));

        // 2. Reconcile s1 at conflict_w -> conflicts with s2's conflict_w (< 640px left).
        //    Worker MUST handle ReconcileRelayoutNeeded and schedule a move for s1 (shed via
        //    display-shrink DetachRestore because s1 is lower priority).
        ops.observed.insert(
            911,
            ObservedWindowState::new(s1_target, false, false, false),
        );
        let t_rec = t_timeout + QUARANTINE_RECONCILE_INTERVAL + Duration::from_millis(10);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t_rec,
            &mut ops,
        );
        assert!(
            inner.dock_runtime.queue.active(911).is_some(),
            "reconciled conflicting slot MUST NOT be stranded without an active move"
        );
        assert!(inner
            .dock_runtime
            .queue
            .active(911)
            .unwrap()
            .kind
            .is_restore());

        // 3. Verify restore completes cleanly to terminal Disabled state with no leftover exclusion.
        ops.observed
            .insert(911, ObservedWindowState::new(s1_orig, false, false, false));
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t_rec + Duration::from_millis(40),
            &mut ops,
        );
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t_rec + Duration::from_millis(80),
            &mut ops,
        );
        assert_eq!(
            inner.dock_runtime.slots["s1"].status,
            DockSlotStatus::Disabled
        );
        assert!(!inner.dock_runtime.occupied_exclusions.contains_key("s1"));
        assert!(!inner.dock_ownership.is_dock_protected(911));
        assert_eq!(
            inner.effective_work_area_checked().unwrap().w,
            raw.w - conflict_w
        );
    }

    #[test]
    fn worker_completed_rollback_triggers_relayout_for_remaining_healthy_slots() {
        use super::super::dock::relayout::plan_and_dispatch_relayout;
        use super::super::dock::{DockSlotStatus, ManagedSlotRuntime};
        use crate::core::dock::{DockLayoutRequest, DockSide, ObservedWindowState};
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{OriginalWindowState, WindowIdentity};
        use std::time::Duration;

        let mut inner = Inner::new(default_config());
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _) = broadcast::channel::<String>(16);
        let mut last_zones = inner.applied_zone_rects();
        let raw = inner.raw_work_area();

        let orig_s1 = Rect {
            x: raw.x + 100,
            y: raw.y + 100,
            w: 500,
            h: 400,
        };
        let orig_s2 = Rect {
            x: raw.x + 650,
            y: raw.y + 100,
            w: 400,
            h: 400,
        };

        // Top owns horizontal corners; Left yields the top corner (`y = raw.y + top_h`).
        let epoch1 = inner.dock_runtime.next_identity_epoch();
        let mut slot1 = ManagedSlotRuntime::new("s1", DockSide::Top, true);
        slot1.status = DockSlotStatus::Attached;
        slot1.identity_epoch = epoch1;
        slot1.attached_identity = Some(WindowIdentity {
            hwnd: 921,
            pid: 21,
            process_creation_time: 1021,
            exe_path_normalized: "c:\\apps\\s1.exe".into(),
            class_name: "S1".into(),
        });
        inner.dock_runtime.slots.insert("s1".into(), slot1);
        inner.dock_runtime.capture_original_state_once(
            921,
            epoch1,
            OriginalWindowState::from_visible_rect(orig_s1, false, false, false),
        );
        inner
            .claim_dock_tentative(921, "s1", false, &notifier)
            .unwrap();

        let epoch2 = inner.dock_runtime.next_identity_epoch();
        let mut slot2 = ManagedSlotRuntime::new("s2", DockSide::Left, true);
        slot2.status = DockSlotStatus::Attached;
        slot2.identity_epoch = epoch2;
        slot2.attached_identity = Some(WindowIdentity {
            hwnd: 922,
            pid: 22,
            process_creation_time: 1022,
            exe_path_normalized: "c:\\apps\\s2.exe".into(),
            class_name: "S2".into(),
        });
        inner.dock_runtime.slots.insert("s2".into(), slot2);
        inner.dock_runtime.capture_original_state_once(
            922,
            epoch2,
            OriginalWindowState::from_visible_rect(orig_s2, false, false, false),
        );
        inner
            .claim_dock_tentative(922, "s2", false, &notifier)
            .unwrap();

        let reqs = vec![
            DockLayoutRequest {
                slot_id: "s1".into(),
                side: DockSide::Top,
                requested_px: 160,
                min_px: 120,
                max_px: 240,
                gap_px: 0,
                is_percent: false,
                reserve_space: true,
                allow_min_size_expand: false,
            },
            DockLayoutRequest {
                slot_id: "s2".into(),
                side: DockSide::Left,
                requested_px: 260,
                min_px: 200,
                max_px: 400,
                gap_px: 0,
                is_percent: false,
                reserve_space: true,
                allow_min_size_expand: false,
            },
        ];

        let t0 = Instant::now();
        let d1 = plan_and_dispatch_relayout(
            &mut inner.dock_runtime,
            raw,
            &reqs,
            |h| if h == 921 { orig_s1 } else { orig_s2 },
            t0,
        )
        .unwrap();
        let target_s2_g1 = d1
            .dispatched_moves
            .iter()
            .find(|m| m.hwnd == 922)
            .unwrap()
            .desired_visible;
        assert_eq!(target_s2_g1.y, raw.y + 160);
        assert_eq!(target_s2_g1.h, raw.h - 160);

        // 1. s1 clamps to 280px tall (exceeds 160px, allow_min_size_expand=false -> blocked_min_size)
        //    while s2 lands cleanly at target_s2_g1.
        let clamped_s1 = Rect {
            x: raw.x,
            y: raw.y,
            w: raw.w,
            h: 280,
        };
        let mut ops = MockDockWorkerOps::new();
        ops.observed.insert(
            921,
            ObservedWindowState::new(clamped_s1, false, false, false),
        );
        ops.observed.insert(
            922,
            ObservedWindowState::new(target_s2_g1, false, false, false),
        );

        // Drive s1 through max attempts until ClampedByApp settles at h=280 and drains Gen 1.
        // Each retry posts a new async move; simulate the app responding and re-clamping
        // around its 280px minimum height on each attempt (282 -> 281 -> 280).
        let clamp_heights = [282, 281, 280];
        let mut t = t0;
        for &h in &clamp_heights {
            let rect = Rect {
                x: raw.x,
                y: raw.y,
                w: raw.w,
                h,
            };
            ops.observed
                .insert(921, ObservedWindowState::new(rect, false, false, false));
            for _ in 0..2 {
                t += Duration::from_millis(40);
                run_dock_verification_tick_with(
                    &mut inner,
                    &notifier,
                    &shutdown,
                    &sse_tx,
                    &mut last_zones,
                    t,
                    &mut ops,
                );
            }
            if inner.dock_runtime.occupied_exclusions.contains_key("s1") {
                break;
            }
        }
        // Intermediate state: s1 is undergoing RollbackRestore with 280px exclusion,
        // and G+1 placed s2 AROUND s1's 280px top strip (y = raw.y + 280, h = raw.h - 280)!
        assert!(inner.dock_runtime.occupied_exclusions.contains_key("s1"));
        assert_eq!(inner.dock_runtime.occupied_exclusions["s1"].extent_px, 280);
        let s2_g2_move = inner
            .dock_runtime
            .queue
            .active(922)
            .expect("s2 G+1 move active")
            .clone();
        assert_eq!(s2_g2_move.desired_visible.y, raw.y + 280);
        assert_eq!(s2_g2_move.desired_visible.h, raw.h - 280);

        // Settle s2 at its G+1 shrunk placement while s1 is still restoring.
        ops.observed.insert(
            922,
            ObservedWindowState::new(s2_g2_move.desired_visible, false, false, false),
        );
        t += Duration::from_millis(40);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t,
            &mut ops,
        );
        t += Duration::from_millis(40);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t,
            &mut ops,
        );
        assert!(inner.dock_runtime.active_relayout.is_none());
        assert_eq!(
            inner.dock_runtime.slots["s2"].last_landed_rect,
            Some(s2_g2_move.desired_visible)
        );

        // 2. Now s1's RollbackRestore completes at orig_s1!
        //    Worker MUST automatically trigger a new relayout so healthy s2 reclaims y=raw.y, h=raw.h!
        ops.observed
            .insert(921, ObservedWindowState::new(orig_s1, false, false, false));
        t += Duration::from_millis(40);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t,
            &mut ops,
        );
        t += Duration::from_millis(40);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t,
            &mut ops,
        );

        assert_eq!(
            inner.dock_runtime.slots["s1"].status,
            DockSlotStatus::Degraded
        );
        assert!(inner.dock_runtime.occupied_exclusions.is_empty());
        let s2_reclaim = inner
            .dock_runtime
            .queue
            .active(922)
            .expect("completed rollback MUST trigger relayout for healthy s2")
            .clone();
        assert_eq!(s2_reclaim.desired_visible.x, raw.x);
        assert_eq!(s2_reclaim.desired_visible.y, raw.y);
        assert_eq!(s2_reclaim.desired_visible.w, 260);
        assert_eq!(s2_reclaim.desired_visible.h, raw.h);

        // 3. Settle s2 at its reclaimed full-height left strip -> commits cleanly!
        ops.observed.insert(
            922,
            ObservedWindowState::new(s2_reclaim.desired_visible, false, false, false),
        );
        t += Duration::from_millis(40);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t,
            &mut ops,
        );
        t += Duration::from_millis(40);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t,
            &mut ops,
        );

        assert_eq!(
            inner.dock_runtime.slots["s2"].status,
            DockSlotStatus::Attached
        );
        assert_eq!(inner.dock_runtime.committed_reservations.len(), 1);
        assert_eq!(inner.dock_runtime.committed_reservations[0].slot_id, "s2");
        assert!(inner.dock_runtime.in_flight_by_gen.is_empty());
        assert_eq!(
            inner.effective_work_area_checked().unwrap(),
            Rect {
                x: raw.x + 260,
                y: raw.y,
                w: raw.w - 260,
                h: raw.h,
            }
        );
    }

    #[test]
    fn worker_query_failure_cancelled_move_resolves_pending_relayout_and_commits_sibling() {
        use super::super::dock::coordinator::attach_slot;
        use super::super::dock::relayout::plan_and_dispatch_relayout;
        use super::super::dock::{DockSlotStatus, ManagedSlotRuntime};
        use crate::core::dock::{
            DockLayoutRequest, DockSide, MoveKind, ObservedWindowState, PendingMove,
        };
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{IdentityVerification, OriginalWindowState, WindowIdentity};
        use std::collections::HashMap;
        use std::time::Duration;

        let mut inner = Inner::new(default_config());
        let raw = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        inner.raw_work_area_override = Some(raw);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _) = broadcast::channel::<String>(16);
        let mut last_zones = inner.applied_zone_rects();
        inner.dock_runtime.slots.insert(
            "s1".into(),
            ManagedSlotRuntime::new("s1", DockSide::Right, true),
        );
        inner.dock_runtime.slots.insert(
            "s2".into(),
            ManagedSlotRuntime::new("s2", DockSide::Left, true),
        );

        let mk_id = |hwnd: isize, pid: u32| WindowIdentity {
            hwnd,
            pid,
            process_creation_time: 1000 + pid as u64,
            exe_path_normalized: "c:\\apps\\test.exe".into(),
            class_name: "TestWin".into(),
        };
        let orig_rect = Rect {
            x: raw.x + 400,
            y: raw.y + 120,
            w: 500,
            h: 400,
        };
        let orig = OriginalWindowState::from_visible_rect(orig_rect, false, false, false);

        let s1_init = Rect {
            x: raw.x + raw.w - 320,
            y: raw.y,
            w: 320,
            h: raw.h,
        };
        let s2_init = Rect {
            x: raw.x,
            y: raw.y,
            w: 260,
            h: raw.h,
        };
        let mut t = Instant::now();
        let _ = attach_slot(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            "s1",
            mk_id(931, 6101),
            orig,
            s1_init,
            s1_init,
            None,
            t,
        )
        .unwrap();
        let _ = attach_slot(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            "s2",
            mk_id(932, 6102),
            orig,
            s2_init,
            s2_init,
            None,
            t,
        )
        .unwrap();

        // Queue recycled-HWND epoch (PID 6109) on s1 while old epoch (PID 6101) is active,
        // and plan coordinated relayout Gen 1 for both slots.
        t += Duration::from_millis(10);
        let _ = attach_slot(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            "s1",
            mk_id(931, 6109),
            orig,
            s1_init,
            s1_init,
            None,
            t,
        )
        .unwrap();
        let reqs = vec![
            DockLayoutRequest {
                slot_id: "s1".into(),
                side: DockSide::Right,
                requested_px: 320,
                min_px: 200,
                max_px: 600,
                gap_px: 0,
                is_percent: false,
                reserve_space: true,
                allow_min_size_expand: false,
            },
            DockLayoutRequest {
                slot_id: "s2".into(),
                side: DockSide::Left,
                requested_px: 260,
                min_px: 200,
                max_px: 600,
                gap_px: 0,
                is_percent: false,
                reserve_space: true,
                allow_min_size_expand: false,
            },
        ];
        let _ = plan_and_dispatch_relayout(
            &mut inner.dock_runtime,
            raw,
            &reqs,
            |_| orig_rect,
            t + Duration::from_millis(5),
        )
        .unwrap();

        struct QueryFailMockOps {
            observed: HashMap<isize, ObservedWindowState>,
            dispatched: Vec<isize>,
        }
        impl DockWorkerOps for QueryFailMockOps {
            fn observe(&self, hwnd: isize) -> Option<ObservedWindowState> {
                self.observed.get(&hwnd).copied()
            }
            fn verify_identity(&self, id: &WindowIdentity) -> IdentityVerification {
                if id.hwnd == 931 && id.pid == 6101 {
                    IdentityVerification::ConfirmedGoneOrReplaced
                } else if id.hwnd == 931 && id.pid == 6109 {
                    IdentityVerification::QueryFailure
                } else {
                    IdentityVerification::Match
                }
            }
            fn dispatch_move(
                &mut self,
                mv: &PendingMove,
                _original_state: Option<&OriginalWindowState>,
            ) {
                self.dispatched.push(mv.hwnd);
            }
            fn retry_move(
                &mut self,
                hwnd: isize,
                _next_outer: Rect,
                _topmost: Option<bool>,
                _kind: MoveKind,
                _original_state: Option<&OriginalWindowState>,
            ) {
                self.dispatched.push(hwnd);
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
        }

        let s2_rect = Rect {
            x: raw.x,
            y: raw.y,
            w: 260,
            h: raw.h,
        };
        let mut ops = QueryFailMockOps {
            observed: HashMap::from([(
                932,
                ObservedWindowState::new(s2_rect, false, false, false),
            )]),
            dispatched: Vec::new(),
        };

        // Ticks 1..=4:
        // - Tick 1: old epoch on 931 is ConfirmedGoneOrReplaced -> queued recycled 931 hits
        //   QueryFailure -> emits MoveCancelled -> worker records relayout failure for s1.
        // - s2 finishes its initial attach move, promotes Gen 1, and settles Gen 1 -> Gen 1
        //   resolves as ReplanRequired -> worker replans s2 into Gen 2 without dispatching
        //   any unverified move for 931.
        for _ in 0..4 {
            t += Duration::from_millis(40);
            run_dock_verification_tick_with(
                &mut inner,
                &notifier,
                &shutdown,
                &sse_tx,
                &mut last_zones,
                t,
                &mut ops,
            );
        }
        assert!(
            !ops.dispatched.contains(&931),
            "worker must never dispatch an unverified move or rollback for QueryFailure hwnd 931"
        );
        assert_eq!(
            inner.dock_runtime.slots["s1"].last_error.as_deref(),
            Some("identity_query_failed")
        );
        assert!(
            inner
                .dock_runtime
                .active_relayout
                .as_ref()
                .is_some_and(|r| r.generation == 2),
            "worker must advance from cancelled Gen 1 to replanned Gen 2 for healthy sibling s2"
        );

        // Settle s2 in Gen 2 -> commits cleanly!
        for _ in 0..2 {
            t += Duration::from_millis(40);
            run_dock_verification_tick_with(
                &mut inner,
                &notifier,
                &shutdown,
                &sse_tx,
                &mut last_zones,
                t,
                &mut ops,
            );
        }
        assert!(inner.dock_runtime.active_relayout.is_none());
        assert_eq!(
            inner.dock_runtime.slots["s2"].status,
            DockSlotStatus::Attached
        );
        assert_eq!(inner.dock_runtime.committed_reservations.len(), 1);
        assert_eq!(inner.dock_runtime.committed_reservations[0].slot_id, "s2");
        assert_eq!(
            inner.effective_work_area_checked().unwrap(),
            Rect {
                x: raw.x + 260,
                y: raw.y,
                w: raw.w - 260,
                h: raw.h,
            }
        );
    }

    #[test]
    fn worker_publishes_dock_batch_acks_even_when_command_fails_or_shutting_down() {
        let mut inner = Inner::new(default_config());
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue.clone(),
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );
        // Trigger shutdown BEFORE handling DockGeometryBatch -> handle() returns Err("shutdown_in_progress"),
        // yet MUST still record and publish the geometry ack gen so native producer never stalls (§5.3).
        shutdown.trigger();
        let mut running_cache = None;
        let mut ctx = CommandContext {
            notifier: Arc::new(notifier.clone()),
            shutdown,
            running_cache: &mut running_cache,
            hotkey_failures: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        let res = handle(
            CommandPayload::DockGeometryBatch {
                gen: 7,
                updates: vec![(101, 1)],
            },
            &mut inner,
            &mut ctx,
        );
        assert!(res.is_err(), "command during shutdown must return Err");
        publish_dock_native_sync_if_needed(&mut inner, &notifier);
        assert_eq!(
            queue.dock_acks_snapshot().geometry_ack_gen,
            7,
            "failed dock batch command must still publish its ack gen out-of-band"
        );
    }

    #[test]
    fn mid_verification_shutdown_blocks_retries_relayouts_and_deferred_tiling() {
        use crate::core::dock::{ObservedWindowState, PendingMove};
        use crate::core::engine_core::Rect;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let mut inner = Inner::new(default_config());
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _) = broadcast::channel::<String>(16);
        let mut last_zones = inner.applied_zone_rects();

        let target = Rect {
            x: 1520,
            y: 0,
            w: 400,
            h: 1040,
        };
        let wrong = Rect {
            x: 1400,
            y: 0,
            w: 520,
            h: 1040,
        };
        let t0 = Instant::now();
        let mv = PendingMove::new(1, 777, wrong, target, target, t0, 2);
        inner.dock_runtime.queue.enqueue(mv);
        inner.dock_runtime.deferred_tiling_op = Some(crate::api::dock::DeferredTilingOp::Retile);

        struct MidShutdownOps {
            shutdown: ShutdownHandle,
            wrong: Rect,
            retries: Arc<AtomicUsize>,
            deferred: Arc<AtomicUsize>,
        }
        impl DockWorkerOps for MidShutdownOps {
            fn observe(&self, _hwnd: isize) -> Option<ObservedWindowState> {
                // Trigger shutdown right in the middle of verification observation!
                self.shutdown.trigger();
                Some(ObservedWindowState::rect_only(self.wrong))
            }
            fn verify_identity(
                &self,
                _id: &crate::platform::win32::WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                _mv: &PendingMove,
                _orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
                self.retries.fetch_add(1, Ordering::SeqCst);
            }
            fn retry_move(
                &mut self,
                _hwnd: isize,
                _next_outer: Rect,
                _topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
                self.retries.fetch_add(1, Ordering::SeqCst);
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
                self.deferred.fetch_add(1, Ordering::SeqCst);
            }
        }

        let retries = Arc::new(AtomicUsize::new(0));
        let deferred = Arc::new(AtomicUsize::new(0));
        let mut ops = MidShutdownOps {
            shutdown: shutdown.clone(),
            wrong,
            retries: retries.clone(),
            deferred: deferred.clone(),
        };

        // Tick 1 triggers shutdown inside observe(); Tick 2 must also bail immediately.
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t0 + Duration::from_millis(40),
            &mut ops,
        );
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t0 + Duration::from_millis(80),
            &mut ops,
        );
        assert!(inner.dock_runtime.is_shutting_down());
        assert_eq!(
            retries.load(Ordering::SeqCst),
            0,
            "mid-verification shutdown must block all retries and relayout dispatches"
        );
        assert_eq!(
            deferred.load(Ordering::SeqCst),
            0,
            "mid-verification shutdown must block deferred tiling"
        );
    }

    #[test]
    fn worker_loop_shutdown_drain_rejects_buffered_commands_and_runs_shutdown_release() {
        use crate::api::dock::{DockSlotStatus, ManagedSlotRuntime};
        use crate::core::dock::DockSide;
        use crate::platform::win32::WindowIdentity;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut inner = Inner::new(default_config());
        let mut slot = ManagedSlotRuntime::new("s1", DockSide::Right, true);
        slot.status = DockSlotStatus::Attached;
        slot.identity_epoch = 1;
        slot.attached_identity = Some(WindowIdentity {
            hwnd: 999,
            pid: 42,
            process_creation_time: 1042,
            exe_path_normalized: "c:\\apps\\dock.exe".into(),
            class_name: "DockWnd".into(),
        });
        inner.dock_runtime.slots.insert("s1".into(), slot);

        let (tx, rx) = mpsc::channel::<Command>();
        let (sse_tx, _) = broadcast::channel::<String>(16);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );

        // Buffer two commands, then trigger shutdown before worker loop iterates.
        let (r1_tx, r1_rx) = oneshot::channel();
        tx.send(Command {
            payload: CommandPayload::StateGet,
            reply: r1_tx,
        })
        .unwrap();
        let (r2_tx, r2_rx) = oneshot::channel();
        tx.send(Command {
            payload: CommandPayload::Disable,
            reply: r2_tx,
        })
        .unwrap();
        shutdown.trigger();

        let release_calls = Arc::new(AtomicUsize::new(0));
        struct ShutdownTrackingOps {
            release_calls: Arc<AtomicUsize>,
        }
        impl DockWorkerOps for ShutdownTrackingOps {
            fn observe(&self, _hwnd: isize) -> Option<crate::core::dock::ObservedWindowState> {
                None
            }
            fn verify_identity(
                &self,
                _id: &WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                _mv: &crate::core::dock::PendingMove,
                _orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _hwnd: isize,
                _next_outer: crate::core::engine_core::Rect,
                _topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: crate::core::engine_core::Rect,
            ) {
            }
            fn run_shutdown_release(&mut self, inner: &mut Inner) {
                self.release_calls.fetch_add(1, Ordering::SeqCst);
                inner.dock_runtime.begin_shutdown();
            }
        }

        let mut ops = ShutdownTrackingOps {
            release_calls: release_calls.clone(),
        };
        let _final_inner = run_worker_loop_with(
            rx,
            inner,
            sse_tx,
            notifier,
            shutdown,
            Arc::new(std::sync::Mutex::new(Vec::new())),
            &mut ops,
        );

        assert!(
            r1_rx.blocking_recv().unwrap().is_err(),
            "buffered command 1 must be drain-rejected on shutdown"
        );
        assert!(
            r2_rx.blocking_recv().unwrap().is_err(),
            "buffered command 2 must be drain-rejected on shutdown"
        );
        assert_eq!(
            release_calls.load(Ordering::SeqCst),
            1,
            "worker exit must invoke run_shutdown_release when slots are attached"
        );
    }

    #[test]
    fn drag_recovery_resize_updates_last_requests_and_pre_timeout_scan_claims_slot() {
        use crate::api::dock::{DockSlotStatus, ManagedSlotRuntime};
        use crate::core::config::{DockSizeUnit, DockSlotConfig};
        use crate::core::dock::{DockLayoutRequest, DockSide, ObservedWindowState};
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{MoveSizeProbe, WindowIdentity};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let raw = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        let mut cfg = default_config();
        cfg.dock.enabled = true;
        let slot_cfg = DockSlotConfig {
            id: "s-drag".into(),
            side: DockSide::Right,
            size_unit: DockSizeUnit::Px,
            size_value: 320.0,
            min_size_px: 200,
            max_size_px: 700,
            learn_size_on_drag: true,
            ..DockSlotConfig::default()
        };
        cfg.dock.slots.push(slot_cfg);

        let mut inner = Inner::new(cfg);
        inner.raw_work_area_override = Some(raw);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _) = broadcast::channel::<String>(16);
        let mut last_zones = inner.applied_zone_rects();

        let t0 = Instant::now();
        // Slot 1: in_user_movesize with 1 prior inactive streak; resized from 320px to 460px.
        let mut s_drag = ManagedSlotRuntime::new("s-drag", DockSide::Right, true);
        s_drag.status = DockSlotStatus::Attached;
        s_drag.identity_epoch = 1;
        s_drag.attached_identity = Some(WindowIdentity {
            hwnd: 501,
            pid: 51,
            process_creation_time: 1051,
            exe_path_normalized: "c:\\apps\\dock.exe".into(),
            class_name: "DockWnd".into(),
        });
        s_drag.last_landed_rect = Some(Rect {
            x: 1600,
            y: 0,
            w: 320,
            h: 1040,
        });
        s_drag.in_user_movesize = true;
        s_drag.movesize_inactive_streak = 1;
        s_drag.next_movesize_probe_at = Some(t0);
        inner.dock_runtime.slots.insert("s-drag".into(), s_drag);
        inner.dock_runtime.last_requests.push(DockLayoutRequest {
            slot_id: "s-drag".into(),
            side: DockSide::Right,
            requested_px: 320,
            min_px: 200,
            max_px: 700,
            gap_px: 0,
            reserve_space: true,
            is_percent: false,
            allow_min_size_expand: true,
        });

        // Slot 2: expired startup_match_deadline -> pre-timeout scan must run and claim it.
        let mut s_start = ManagedSlotRuntime::new("s-start", DockSide::Left, true);
        s_start.status = DockSlotStatus::Watching;
        s_start.startup_match_deadline = Some(t0);
        inner.dock_runtime.slots.insert("s-start".into(), s_start);

        let scan_calls = Arc::new(AtomicUsize::new(0));
        struct RecoveryAndScanOps {
            resized_rect: Rect,
            scan_calls: Arc<AtomicUsize>,
        }
        impl DockWorkerOps for RecoveryAndScanOps {
            fn observe(&self, _hwnd: isize) -> Option<ObservedWindowState> {
                Some(ObservedWindowState::rect_only(self.resized_rect))
            }
            fn verify_identity(
                &self,
                _id: &WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                _mv: &crate::core::dock::PendingMove,
                _orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _hwnd: isize,
                _next_outer: Rect,
                _topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
            fn probe_movesize(&self, _hwnd: isize) -> MoveSizeProbe {
                MoveSizeProbe::Inactive
            }
            fn scan_startup_slot(
                &mut self,
                inner: &mut Inner,
                _notifier: &NativeNotifier,
                _shutdown: &ShutdownHandle,
                slot_id: &str,
                _now: Instant,
            ) -> crate::api::commands::DockScanSlotOutcome {
                self.scan_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(slot) = inner.dock_runtime.slots.get_mut(slot_id) {
                    slot.startup_match_deadline = None;
                    slot.status = DockSlotStatus::Attached;
                }
                crate::api::commands::DockScanSlotOutcome::Claimed
            }
        }

        let mut ops = RecoveryAndScanOps {
            resized_rect: Rect {
                x: 1460,
                y: 0,
                w: 460,
                h: 1040,
            },
            scan_calls: scan_calls.clone(),
        };

        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t0 + Duration::from_millis(10),
            &mut ops,
        );

        assert_eq!(
            inner.dock_runtime.last_requests[0].requested_px, 460,
            "drag-end recovery must update last_requests to the newly learned width"
        );
        assert_eq!(
            scan_calls.load(Ordering::SeqCst),
            1,
            "expired startup slot must invoke pre-timeout scan"
        );
        assert_eq!(
            inner.dock_runtime.slots["s-start"].status,
            DockSlotStatus::Attached,
            "successful pre-timeout scan must prevent LaunchTimedOut"
        );
    }

    #[test]
    fn worker_startup_launches_auto_launch_dock_slot_and_arms_deadline() {
        use crate::core::config::{DockConfig, DockSlotConfig, DockTargetSpec};
        use crate::core::dock::DockSide;
        use std::sync::Mutex;

        let mut cfg = default_config();
        cfg.dock = DockConfig {
            enabled: true,
            slots: vec![DockSlotConfig {
                id: "s-launch".into(),
                enabled: true,
                side: DockSide::Right,
                size_value: 320.0,
                auto_launch_on_startup: true,
                target: DockTargetSpec {
                    exe_path: "C:\\Apps\\Tool.exe".into(),
                    ..DockTargetSpec::default()
                },
                ..DockSlotConfig::default()
            }],
            ..DockConfig::default()
        };

        let inner = Inner::new(cfg);
        let (tx, rx) = mpsc::channel::<Command>();
        let (sse_tx, _sse_rx) = broadcast::channel(16);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let (sse_stop_tx, _sse_stop_rx) = tokio::sync::watch::channel(false);
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            sse_stop_tx,
        );
        let launched = Arc::new(Mutex::new(Vec::<String>::new()));

        struct StartupLaunchOps {
            launched: Arc<Mutex<Vec<String>>>,
        }
        impl DockWorkerOps for StartupLaunchOps {
            fn observe(&self, _: isize) -> Option<crate::core::dock::ObservedWindowState> {
                None
            }
            fn verify_identity(
                &self,
                _: &crate::platform::win32::WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                _: &crate::core::dock::PendingMove,
                _: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _: isize,
                _: crate::core::engine_core::Rect,
                _: Option<bool>,
                _: crate::core::dock::MoveKind,
                _: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _: &mut Inner,
                _: &NativeNotifier,
                _: crate::api::dock::DeferredTilingOp,
                _: crate::core::engine_core::Rect,
            ) {
            }
            fn launch_dock_slot(
                &mut self,
                slot: &crate::core::config::DockSlotConfig,
            ) -> Result<(), String> {
                self.launched.lock().unwrap().push(slot.id.clone());
                Ok(())
            }
        }

        drop(tx);
        let mut ops = StartupLaunchOps {
            launched: launched.clone(),
        };
        let final_inner = run_worker_loop_with(
            rx,
            inner,
            sse_tx,
            notifier,
            shutdown,
            Arc::new(std::sync::Mutex::new(Vec::new())),
            &mut ops,
        );

        assert_eq!(
            *launched.lock().unwrap(),
            vec!["s-launch".to_string()],
            "worker startup must launch auto_launch_on_startup dock slot"
        );
        assert!(
            final_inner.dock_runtime.slots["s-launch"]
                .startup_match_deadline
                .is_some(),
            "worker startup must arm startup_match_deadline after launching"
        );
    }

    #[test]
    fn apply_and_reload_commands_reconcile_live_docks_with_epoch_tracking() {
        use crate::core::config::{DockConfig, DockSlotConfig};
        use crate::core::dock::DockSide;
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{OriginalWindowState, WindowIdentity};

        let mut cfg = default_config();
        cfg.dock = DockConfig {
            enabled: true,
            slots: vec![DockSlotConfig {
                id: "s1".into(),
                enabled: true,
                side: DockSide::Left,
                size_value: 320.0,
                reserve_space: true,
                ..DockSlotConfig::default()
            }],
            ..DockConfig::default()
        };

        let tmp_path = std::env::temp_dir().join(format!(
            "zoneflow_apply_reload_dock_{}.json",
            std::process::id()
        ));
        crate::core::config::save_config_to(&tmp_path, &cfg).expect("write initial cfg");

        let mut inner = Inner::new(cfg.clone());
        inner.save_path = Some(tmp_path.clone());
        let raw = inner.raw_work_area();
        let strip = inner
            .dock_runtime
            .ensure_slot_and_request(&cfg.dock.slots[0], raw);
        let id = WindowIdentity {
            hwnd: 601,
            pid: 60,
            process_creation_time: 600,
            exe_path_normalized: "c:/apps/test.exe".into(),
            class_name: "TestClass".into(),
        };
        let _ = crate::api::dock::coordinator::bind_slot_window(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            "s1",
            id,
            OriginalWindowState::from_visible_rect(strip, false, false, false),
            Instant::now(),
        )
        .expect("bind s1");
        inner.dock_runtime.slots.get_mut("s1").unwrap().status =
            crate::api::dock::DockSlotStatus::Attached;

        // Modify draft dock width to 440px and save so Apply is clean.
        inner.draft.dock.slots[0].size_value = 440.0;
        inner.save().expect("save updated draft");

        let (tx, rx) = mpsc::channel::<Command>();
        let (sse_tx, _sse_rx) = broadcast::channel(16);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let (sse_stop_tx, _sse_stop_rx) = tokio::sync::watch::channel(false);
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            sse_stop_tx,
        );

        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(Command {
            payload: CommandPayload::Apply {
                discard_dirty: false,
            },
            reply: reply_tx,
        })
        .unwrap();

        // Also write a disk config disabling s1 and send Action::Reload.
        let mut disk_cfg = inner.draft.clone();
        disk_cfg.dock.slots[0].enabled = false;
        crate::core::config::save_config_to(&tmp_path, &disk_cfg).expect("write reload cfg");
        let (reload_tx, reload_rx) = oneshot::channel();
        tx.send(Command {
            payload: CommandPayload::Action(crate::platform::system::Action::Reload),
            reply: reload_tx,
        })
        .unwrap();
        drop(tx);

        struct NoopOps;
        impl DockWorkerOps for NoopOps {
            fn observe(&self, _: isize) -> Option<crate::core::dock::ObservedWindowState> {
                None
            }
            fn verify_identity(
                &self,
                _: &WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                _: &crate::core::dock::PendingMove,
                _: Option<&OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _: isize,
                _: Rect,
                _: Option<bool>,
                _: crate::core::dock::MoveKind,
                _: Option<&OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _: &mut Inner,
                _: &NativeNotifier,
                _: crate::api::dock::DeferredTilingOp,
                _: Rect,
            ) {
            }
        }

        let mut ops = NoopOps;
        let final_inner = run_worker_loop_with(
            rx,
            inner,
            sse_tx,
            notifier,
            shutdown,
            Arc::new(std::sync::Mutex::new(Vec::new())),
            &mut ops,
        );

        let _ = reply_rx.blocking_recv();
        let _ = reload_rx.blocking_recv();
        assert!(
            final_inner.dock_runtime.apply_epoch() >= 2,
            "Apply and Reload must each advance apply_epoch"
        );
        assert!(
            final_inner
                .dock_runtime
                .pending_apply_removals
                .contains_key("s1"),
            "Reload disabling attached slot s1 must stage pending removal until detach verifies"
        );
        assert!(
            final_inner
                .dock_runtime
                .applied_dock_slots
                .contains_key("s1"),
            "Reload must not prematurely clear applied_dock_slots before detach verifies"
        );
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn auto_retile_on_dock_change_triggers_retile_when_effective_work_area_changes() {
        use crate::core::config::{DockConfig, DockSlotConfig};
        use crate::core::dock::{DockSide, ObservedWindowState};
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{OriginalWindowState, WindowIdentity};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let t0 = Instant::now();
        let mut cfg = default_config();
        cfg.dock = DockConfig {
            enabled: true,
            auto_retile_on_dock_change: true,
            slots: vec![DockSlotConfig {
                id: "s1".into(),
                enabled: true,
                side: DockSide::Left,
                size_value: 320.0,
                gap_px: 0,
                reserve_space: true,
                ..DockSlotConfig::default()
            }],
            ..DockConfig::default()
        };
        let mut inner = Inner::new(cfg);
        let raw = inner.raw_work_area();
        let strip = inner
            .dock_runtime
            .ensure_slot_and_request(&inner.applied_dock_config().slots[0], raw);
        let id = WindowIdentity {
            hwnd: 777,
            pid: 77,
            process_creation_time: 777,
            exe_path_normalized: "c:/apps/test.exe".into(),
            class_name: "TestClass".into(),
        };
        let _ = crate::api::dock::coordinator::bind_slot_window(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            "s1",
            id,
            OriginalWindowState::from_visible_rect(strip, false, false, false),
            t0,
        )
        .expect("bind");
        let reqs = inner.dock_runtime.last_requests.clone();
        let _ = crate::api::dock::relayout::plan_and_dispatch_relayout(
            &mut inner.dock_runtime,
            raw,
            &reqs,
            |_| strip,
            t0,
        )
        .expect("relayout");

        let (sse_tx, _sse_rx) = broadcast::channel(16);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let (sse_stop_tx, _sse_stop_rx) = tokio::sync::watch::channel(false);
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            sse_stop_tx,
        );
        let mut last_zones = Vec::new();
        let retile_count = Arc::new(AtomicUsize::new(0));

        struct RetileOps {
            strip: Rect,
            retile_count: Arc<AtomicUsize>,
        }
        impl DockWorkerOps for RetileOps {
            fn observe(&self, _: isize) -> Option<ObservedWindowState> {
                Some(ObservedWindowState {
                    visible: self.strip,
                    is_zoomed: false,
                    is_iconic: false,
                    is_topmost: false,
                    is_visible: true,
                })
            }
            fn verify_identity(
                &self,
                _: &WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                _: &crate::core::dock::PendingMove,
                _: Option<&OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _: isize,
                _: Rect,
                _: Option<bool>,
                _: crate::core::dock::MoveKind,
                _: Option<&OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _: &mut Inner,
                _: &NativeNotifier,
                op: crate::api::dock::DeferredTilingOp,
                _: Rect,
            ) {
                if matches!(op, crate::api::dock::DeferredTilingOp::Retile) {
                    self.retile_count.fetch_add(1, Ordering::SeqCst);
                }
            }
        }

        let mut ops = RetileOps {
            strip,
            retile_count: retile_count.clone(),
        };
        // Two verification ticks settle the move and commit the left reservation, shrinking effective_work_area().
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t0 + Duration::from_millis(60),
            &mut ops,
        );
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t0 + Duration::from_millis(120),
            &mut ops,
        );
        assert_eq!(
            retile_count.load(Ordering::SeqCst),
            1,
            "auto_retile_on_dock_change must trigger DeferredTilingOp::Retile when effective_work_area changes"
        );
    }

    #[test]
    fn reaudit_p2_work_area_resize_refreshes_percent_slots_and_auto_retiles_without_inflight() {
        use crate::core::config::{AppConfig, DockConfig, DockSizeUnit, DockSlotConfig};
        use crate::core::dock::DockSide;
        use crate::core::engine_core::Rect;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let mut inner = Inner::new(AppConfig::default());
        inner.layout_enabled = true;
        let s1 = DockSlotConfig {
            id: "s1".into(),
            side: DockSide::Left,
            enabled: true,
            size_unit: DockSizeUnit::Percent,
            size_value: 20.0,
            ..DockSlotConfig::default()
        };
        let dock_cfg = DockConfig {
            enabled: true,
            auto_retile_on_dock_change: true,
            slots: vec![s1],
            ..DockConfig::default()
        };
        inner.draft.dock = dock_cfg.clone();
        inner.dock_runtime.applied_dock_global = dock_cfg.clone();
        inner
            .dock_runtime
            .applied_dock_slots
            .insert("s1".into(), dock_cfg.slots[0].clone());

        let old_raw = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        let new_raw = Rect {
            x: 0,
            y: 0,
            w: 2560,
            h: 1400,
        };
        inner.raw_work_area_override = Some(old_raw);
        let _ = inner
            .dock_runtime
            .ensure_slot_and_request(&dock_cfg.slots[0], old_raw);
        assert_eq!(inner.dock_runtime.last_requests[0].requested_px, 384);
        inner.dock_runtime.last_retiled_effective_area = Some(inner.effective_work_area());

        let (sse_tx, _sse_rx) = broadcast::channel(8);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let (sse_stop_tx, _sse_stop_rx) = tokio::sync::watch::channel(false);
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            sse_stop_tx,
        );

        // Simulate display/work-area resize with no in-flight dock moves.
        inner.raw_work_area_override = Some(new_raw);
        crate::api::commands::reconcile_work_area_change(&mut inner, &shutdown);

        assert_eq!(
            inner.dock_runtime.last_requests[0].requested_px, 512,
            "work-area resize must recompute Percent slot requested_px (20% of 2560 = 512)"
        );
        assert_eq!(
            inner.dock_runtime.deferred_tiling_op,
            Some(crate::api::dock::DeferredTilingOp::Retile),
            "settled work-area resize must queue DeferredTilingOp::Retile when auto_retile_on_dock_change is enabled"
        );

        let mut last_zones = Vec::new();
        let retile_count = Arc::new(AtomicUsize::new(0));

        struct NoopRetileOps {
            retile_count: Arc<AtomicUsize>,
        }
        impl DockWorkerOps for NoopRetileOps {
            fn observe(&self, _: isize) -> Option<crate::core::dock::ObservedWindowState> {
                None
            }
            fn verify_identity(
                &self,
                _: &crate::platform::win32::WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                _: &crate::core::dock::PendingMove,
                _: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _: isize,
                _: Rect,
                _: Option<bool>,
                _: crate::core::dock::MoveKind,
                _: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _: &mut Inner,
                _: &NativeNotifier,
                op: crate::api::dock::DeferredTilingOp,
                _: Rect,
            ) {
                if matches!(op, crate::api::dock::DeferredTilingOp::Retile) {
                    self.retile_count.fetch_add(1, Ordering::SeqCst);
                }
            }
        }

        let mut ops = NoopRetileOps {
            retile_count: retile_count.clone(),
        };
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            Instant::now(),
            &mut ops,
        );
        assert_eq!(
            retile_count.load(Ordering::SeqCst),
            1,
            "worker verification tick must execute queued auto-retile even when in_flight_by_gen was empty"
        );
    }

    #[test]
    fn reaudit9b_p1_startup_arms_show_hook_before_launch_and_skips_duplicate_launch_when_blocked_or_busy(
    ) {
        use crate::api::commands::DockScanSlotOutcome;
        use crate::core::config::{DockConfig, DockSlotConfig, DockTargetSpec};
        use crate::core::dock::DockSide;
        use crate::core::engine_core::Rect;
        use crate::platform::native::{HwndSend, NativeQueue, SharedEvent};

        let mut cfg = default_config();
        let make_slot = |id: &str, exe: &str| DockSlotConfig {
            id: id.into(),
            side: DockSide::Left,
            enabled: true,
            auto_attach_on_startup: true,
            auto_launch_on_startup: true,
            target: DockTargetSpec {
                exe_path: exe.into(),
                ..DockTargetSpec::default()
            },
            ..DockSlotConfig::default()
        };
        let s_ambig = make_slot("s_ambig", "ambig.exe");
        let s_busy = make_slot("s_busy", "busy.exe");
        let s_missing = make_slot("s_missing", "missing.exe");
        cfg.dock = DockConfig {
            enabled: true,
            slots: vec![s_ambig, s_busy, s_missing],
            ..DockConfig::default()
        };

        let mut inner = Inner::new(cfg);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let (sse_stop_tx, _sse_stop_rx) = tokio::sync::watch::channel(false);
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            sse_stop_tx,
        );

        struct StartupCheckOps {
            native_gen_at_first_scan: Option<u64>,
            launched_slots: Vec<String>,
        }

        impl DockWorkerOps for StartupCheckOps {
            fn observe(&self, _: isize) -> Option<crate::core::dock::ObservedWindowState> {
                None
            }
            fn verify_identity(
                &self,
                _: &crate::platform::win32::WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                _: &crate::core::dock::PendingMove,
                _: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _: isize,
                _: Rect,
                _: Option<bool>,
                _: crate::core::dock::MoveKind,
                _: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _: &mut Inner,
                _: &NativeNotifier,
                _: crate::api::dock::DeferredTilingOp,
                _: Rect,
            ) {
            }
            fn scan_startup_slot(
                &mut self,
                inner: &mut Inner,
                _notifier: &NativeNotifier,
                _shutdown: &ShutdownHandle,
                slot_id: &str,
                _now: Instant,
            ) -> DockScanSlotOutcome {
                if self.native_gen_at_first_scan.is_none() {
                    self.native_gen_at_first_scan = Some(inner.dock_runtime.native_state_gen);
                }
                match slot_id {
                    "s_ambig" => DockScanSlotOutcome::ExistingBlocked,
                    "s_busy" => DockScanSlotOutcome::BusyRetry,
                    "s_missing" => DockScanSlotOutcome::NoMatch,
                    _ => DockScanSlotOutcome::NoMatch,
                }
            }
            fn launch_dock_slot(&mut self, slot: &DockSlotConfig) -> Result<(), String> {
                self.launched_slots.push(slot.id.clone());
                Ok(())
            }
        }

        let mut ops = StartupCheckOps {
            native_gen_at_first_scan: None,
            launched_slots: Vec::new(),
        };
        initialize_dock_startup_with(&mut inner, &notifier, &shutdown, Instant::now(), &mut ops);

        assert!(
            ops.native_gen_at_first_scan.unwrap_or(0) >= 1,
            "EVENT_OBJECT_SHOW native sync must be published BEFORE scanning/launching startup targets"
        );
        assert_eq!(
            ops.launched_slots,
            vec!["s_missing".to_string()],
            "startup must launch ONLY NoMatch slots — never duplicate-launch ExistingBlocked or BusyRetry slots"
        );
        assert!(inner.dock_runtime.slots["s_missing"]
            .startup_match_deadline
            .is_some());
        assert!(inner.dock_runtime.slots["s_ambig"]
            .startup_match_deadline
            .is_none());
        assert!(inner.dock_runtime.slots["s_busy"]
            .startup_match_deadline
            .is_none());
    }

    #[test]
    fn reaudit0e_p2_startup_runs_immediate_post_launch_matching_check() {
        use crate::api::commands::DockScanSlotOutcome;
        use crate::core::config::{DockConfig, DockSlotConfig, DockTargetSpec};
        use crate::core::dock::DockSide;
        use crate::core::engine_core::Rect;
        use crate::platform::native::{HwndSend, NativeQueue, SharedEvent};

        let mut cfg = default_config();
        let s_fast = DockSlotConfig {
            id: "s_fast".into(),
            side: DockSide::Left,
            enabled: true,
            auto_attach_on_startup: false,
            auto_launch_on_startup: true,
            auto_reattach: false,
            target: DockTargetSpec {
                exe_path: "fast_app.exe".into(),
                ..DockTargetSpec::default()
            },
            ..DockSlotConfig::default()
        };
        cfg.dock = DockConfig {
            enabled: true,
            slots: vec![s_fast],
            ..DockConfig::default()
        };

        let mut inner = Inner::new(cfg);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let (sse_stop_tx, _sse_stop_rx) = tokio::sync::watch::channel(false);
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            sse_stop_tx,
        );

        struct PostLaunchScanOps {
            events: Vec<String>,
            launched: bool,
        }
        impl DockWorkerOps for PostLaunchScanOps {
            fn observe(&self, _: isize) -> Option<crate::core::dock::ObservedWindowState> {
                None
            }
            fn verify_identity(
                &self,
                _: &crate::platform::win32::WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                _: &crate::core::dock::PendingMove,
                _: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _: isize,
                _: Rect,
                _: Option<bool>,
                _: crate::core::dock::MoveKind,
                _: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _: &mut Inner,
                _: &NativeNotifier,
                _: crate::api::dock::DeferredTilingOp,
                _: Rect,
            ) {
            }
            fn scan_startup_slot(
                &mut self,
                inner: &mut Inner,
                _notifier: &NativeNotifier,
                _shutdown: &ShutdownHandle,
                slot_id: &str,
                _now: Instant,
            ) -> DockScanSlotOutcome {
                if !self.launched {
                    self.events.push(format!("pre_scan:{slot_id}"));
                    DockScanSlotOutcome::NoMatch
                } else {
                    self.events.push(format!("post_scan:{slot_id}"));
                    if let Some(slot) = inner.dock_runtime.slots.get_mut(slot_id) {
                        slot.startup_match_deadline = None;
                    }
                    DockScanSlotOutcome::Claimed
                }
            }
            fn launch_dock_slot(&mut self, slot: &DockSlotConfig) -> Result<(), String> {
                self.launched = true;
                self.events.push(format!("launch:{}", slot.id));
                Ok(())
            }
        }

        let mut ops = PostLaunchScanOps {
            events: Vec::new(),
            launched: false,
        };
        initialize_dock_startup_with(&mut inner, &notifier, &shutdown, Instant::now(), &mut ops);

        assert_eq!(
            ops.events,
            vec![
                "pre_scan:s_fast".to_string(),
                "launch:s_fast".to_string(),
                "post_scan:s_fast".to_string(),
            ],
            "startup must perform an immediate post-launch matching scan right after launching"
        );
        // After startup finishes and post-launch scan claimed the slot, watching_show must be false.
        let applied = inner.applied_dock_config();
        let (sync, _) = inner.dock_runtime.build_native_sync_snapshot(&applied);
        assert!(
            !sync.expect("native sync snapshot").2,
            "watching_show must clear once startup scan finishes and no deadline/auto_reattach remains"
        );
    }

    #[test]
    fn reaudit41c_p1_startup_timeout_with_busy_window_clears_deadline_and_preserves_retry_budget() {
        use crate::api::commands::DockScanSlotOutcome;
        use crate::api::dock::events::queue_busy_claim_retry;
        use crate::core::config::{DockConfig, DockSlotConfig, DockTargetSpec};
        use crate::core::dock::DockSide;
        use crate::core::engine_core::Rect;
        use crate::platform::native::{HwndSend, NativeNotifier, NativeQueue, SharedEvent};
        use crate::platform::win32::{OriginalWindowState, WindowIdentity};
        use std::time::Duration;

        let old_slot = DockSlotConfig {
            id: "s_busy".into(),
            side: DockSide::Left,
            enabled: true,
            auto_attach_on_startup: true,
            auto_launch_on_startup: true,
            target: DockTargetSpec {
                exe_path: "old_app.exe".into(),
                ..DockTargetSpec::default()
            },
            ..DockSlotConfig::default()
        };
        let mut cfg = default_config();
        cfg.dock = DockConfig {
            enabled: true,
            slots: vec![old_slot],
            ..DockConfig::default()
        };

        let mut inner = Inner::new(cfg);
        let raw = inner.raw_work_area();
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let (sse_stop_tx, _sse_stop_rx) = tokio::sync::watch::channel(false);
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::<HwndSend>::new()),
            sse_stop_tx,
        );
        let (sse_tx, _sse_rx) = tokio::sync::broadcast::channel::<String>(16);
        let mut last_synced = Vec::new();

        // Stage a new Apply epoch updating s_busy from old_app.exe -> new_app.exe with an
        // expired startup_match_deadline (t0).
        let new_target = DockTargetSpec {
            exe_path: "new_app.exe".into(),
            ..DockTargetSpec::default()
        };
        let new_slot = DockSlotConfig {
            id: "s_busy".into(),
            side: DockSide::Left,
            enabled: true,
            auto_attach_on_startup: true,
            auto_launch_on_startup: true,
            target: new_target.clone(),
            ..DockSlotConfig::default()
        };
        let next_dock = DockConfig {
            enabled: true,
            slots: vec![new_slot.clone()],
            ..DockConfig::default()
        };
        let _epoch = inner.begin_dock_apply_epoch(&next_dock);
        let _ = inner.dock_runtime.ensure_slot_and_request(&new_slot, raw);
        let t0 = Instant::now();
        inner
            .dock_runtime
            .slots
            .get_mut("s_busy")
            .unwrap()
            .startup_match_deadline = Some(t0);

        // Hold native dock protection on hwnd 9801 so step_busy_claims always hits busy retry.
        assert!(notifier.try_claim_dock_protected(9801));

        struct BusyTimeoutOps {
            scan_calls: usize,
            target: DockTargetSpec,
        }
        impl DockWorkerOps for BusyTimeoutOps {
            fn observe(&self, _: isize) -> Option<crate::core::dock::ObservedWindowState> {
                None
            }
            fn verify_identity(
                &self,
                _: &WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn capture_original(&self, _: isize) -> Option<OriginalWindowState> {
                None
            }
            fn dispatch_move(
                &mut self,
                _: &crate::core::dock::PendingMove,
                _: Option<&OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _: isize,
                _: Rect,
                _: Option<bool>,
                _: crate::core::dock::MoveKind,
                _: Option<&OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _: &mut Inner,
                _: &NativeNotifier,
                _: crate::api::dock::DeferredTilingOp,
                _: Rect,
            ) {
            }
            fn scan_startup_slot(
                &mut self,
                inner: &mut Inner,
                _notifier: &NativeNotifier,
                _shutdown: &ShutdownHandle,
                slot_id: &str,
                now: Instant,
            ) -> DockScanSlotOutcome {
                self.scan_calls += 1;
                let id = WindowIdentity {
                    hwnd: 9801,
                    pid: 7701,
                    process_creation_time: 12345,
                    class_name: "BusyClass".into(),
                    exe_path_normalized: "c:\\apps\\new_app.exe".into(),
                };
                queue_busy_claim_retry(
                    &mut inner.dock_runtime,
                    slot_id.to_string(),
                    self.target.clone(),
                    id,
                    now,
                );
                DockScanSlotOutcome::BusyRetry
            }
            fn launch_dock_slot(&mut self, _: &DockSlotConfig) -> Result<(), String> {
                Ok(())
            }
        }

        let mut ops = BusyTimeoutOps {
            scan_calls: 0,
            target: new_target.clone(),
        };

        // Tick 1 at t0: expired startup deadline triggers pre-timeout scan -> BusyRetry.
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_synced,
            t0,
            &mut ops,
        );
        assert_eq!(ops.scan_calls, 1);
        assert!(
            inner.dock_runtime.slots["s_busy"]
                .startup_match_deadline
                .is_none(),
            "startup_match_deadline MUST be cleared after transferring to PendingBusyClaim so worker cannot hot-spin"
        );
        assert_eq!(inner.dock_runtime.busy_claims.len(), 1);
        let initial_deadline = inner.dock_runtime.busy_claims[0].deadline;
        let next_wake = inner
            .dock_runtime
            .next_verify_at()
            .expect("busy claim wakeup deadline must be scheduled");
        assert!(
            next_wake > t0,
            "next_verify_at must advance past now (no 0ms spin)"
        );

        // Duplicate queue_busy_claim_retry for the same (slot_id, hwnd, target) must NOT reset budget.
        let dup_id = WindowIdentity {
            hwnd: 9801,
            pid: 7701,
            process_creation_time: 12345,
            class_name: "BusyClass".into(),
            exe_path_normalized: "c:\\apps\\new_app.exe".into(),
        };
        queue_busy_claim_retry(
            &mut inner.dock_runtime,
            "s_busy".to_string(),
            new_target,
            dup_id,
            t0 + Duration::from_secs(5),
        );
        assert_eq!(
            inner.dock_runtime.busy_claims[0].deadline, initial_deadline,
            "re-queuing an identical busy claim must preserve its original retry deadline"
        );

        // Advance time through the finite busy-claim budget; scan_startup_slot must never re-run,
        // and exhaustion must fail the pending Apply entry while preserving old_app.exe.
        let mut now = next_wake;
        for _ in 0..10 {
            run_dock_verification_tick_with(
                &mut inner,
                &notifier,
                &shutdown,
                &sse_tx,
                &mut last_synced,
                now,
                &mut ops,
            );
            if inner.dock_runtime.busy_claims.is_empty() {
                break;
            }
            now = inner
                .dock_runtime
                .next_verify_at()
                .unwrap_or(now + Duration::from_secs(1));
        }

        assert_eq!(
            ops.scan_calls, 1,
            "expired startup scan must not re-fire while busy claim is retrying"
        );
        assert!(
            inner.dock_runtime.busy_claims.is_empty(),
            "busy claim must exhaust its finite retry budget"
        );
        assert!(
            inner.dock_runtime.slots["s_busy"].attached_hwnd().is_none(),
            "exhausted busy claim must leave slot unattached"
        );
        assert!(
            inner.dock_runtime.pending_apply_slots.is_empty(),
            "exhausted busy claim must fail its pending Apply entry"
        );
        assert_eq!(
            inner.applied_dock_config().slots[0].target.exe_path,
            "old_app.exe",
            "prior applied config must be preserved when busy claim exhausts"
        );
        assert_eq!(
            inner.matching_dock_config().slots[0].target.exe_path,
            "old_app.exe",
            "matching_dock_config must revert to prior applied config after busy claim exhausts"
        );
    }

    /// Re-audit P1 #3 regression:
    /// 1. `DockAttachWindow` is idempotent when the selected window is already attached.
    /// 2. `DockAttachWindow` queues `pending_manual_attach` when a previous window has an
    ///    in-flight `DetachRestore`, and `run_dock_verification_tick_with` invokes
    ///    `attach_pending_manual_window` ONLY after `DetachCompleted` clears the old attachment.
    /// 3. Toggling the slot off before `DetachCompleted` clears `pending_manual_attach` so
    ///    no stale attach fires after detach settles.
    #[test]
    fn reaudit_m3_picker_attach_idempotent_and_queues_after_active_detach() {
        use crate::api::commands::{handle, CommandContext};
        use crate::api::dock::{DockSlotStatus, ManagedSlotRuntime};
        use crate::core::config::{default_config, DockSlotConfig, DockTargetSpec};
        use crate::core::contracts::commands::CommandPayload;
        use crate::core::contracts::dto::WindowIdentityDto;
        use crate::core::dock::{DockSide, MoveKind, ObservedWindowState, PendingMove};
        use crate::core::engine_core::Rect;
        use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
        use crate::platform::system::HotkeyFailures;
        use crate::platform::win32::{IdentityVerification, OriginalWindowState, WindowIdentity};
        use std::sync::{Arc, OnceLock};
        use std::time::Duration;

        struct DetachAttachOps {
            old_hwnd: isize,
            old_orig_rect: Rect,
            attached_calls: Vec<(String, DockTargetSpec, WindowIdentity)>,
        }
        impl DockWorkerOps for DetachAttachOps {
            fn observe(&self, hwnd: isize) -> Option<ObservedWindowState> {
                if hwnd == self.old_hwnd {
                    Some(ObservedWindowState {
                        visible: self.old_orig_rect,
                        is_visible: true,
                        is_iconic: false,
                        is_zoomed: false,
                        is_topmost: false,
                    })
                } else {
                    None
                }
            }
            fn verify_identity(&self, id: &WindowIdentity) -> IdentityVerification {
                if id.hwnd == self.old_hwnd {
                    IdentityVerification::Match
                } else {
                    IdentityVerification::ConfirmedGoneOrReplaced
                }
            }
            fn dispatch_move(
                &mut self,
                _mv: &PendingMove,
                _original_state: Option<&OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _hwnd: isize,
                _next_outer: Rect,
                _topmost: Option<bool>,
                _kind: MoveKind,
                _original_state: Option<&OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
            fn attach_pending_manual_window(
                &mut self,
                inner: &mut Inner,
                _notifier: &NativeNotifier,
                _shutdown: &ShutdownHandle,
                slot_id: &str,
                expected_target: &DockTargetSpec,
                identity: WindowIdentity,
                _now: Instant,
            ) -> bool {
                // Must only be called AFTER the previous window finished detaching.
                assert!(
                    inner.dock_runtime.slots[slot_id].attached_hwnd().is_none(),
                    "attach_pending_manual_window must run only after old window detached"
                );
                self.attached_calls
                    .push((slot_id.to_string(), expected_target.clone(), identity));
                true
            }
        }

        let mut cfg = default_config();
        cfg.dock.enabled = true;
        let mut inner = Inner::new(cfg);
        inner.dock_runtime.applied_dock_global.enabled = true;

        let new_target = DockTargetSpec {
            exe_path: r"C:\Apps\NewTarget.exe".into(),
            ..Default::default()
        };
        let slot_cfg = DockSlotConfig {
            id: "s-swap".into(),
            name: "Swap".into(),
            side: DockSide::Right,
            enabled: true,
            target: new_target.clone(),
            ..DockSlotConfig::default()
        };
        inner
            .dock_runtime
            .applied_dock_slots
            .insert(slot_cfg.id.clone(), slot_cfg.clone());

        let old_hwnd: isize = 0x7101;
        let old_id = WindowIdentity {
            hwnd: old_hwnd,
            pid: 701,
            process_creation_time: 100,
            exe_path_normalized: r"c:\apps\old.exe".into(),
            class_name: "OldClass".into(),
        };
        let new_id = WindowIdentity {
            hwnd: 0x7202,
            pid: 702,
            process_creation_time: 200,
            exe_path_normalized: r"c:\apps\newtarget.exe".into(),
            class_name: "NewClass".into(),
        };
        let old_orig_rect = Rect {
            x: 100,
            y: 100,
            w: 600,
            h: 400,
        };
        let now = Instant::now();

        let mut rt = ManagedSlotRuntime::new(slot_cfg.id.clone(), DockSide::Right, true);
        rt.status = DockSlotStatus::Attached;
        rt.attached_identity = Some(old_id.clone());
        rt.identity_epoch = 1;
        rt.pending_manual_attach = Some((new_target.clone(), new_id.clone()));
        inner.dock_runtime.slots.insert(slot_cfg.id.clone(), rt);
        inner.dock_runtime.capture_original_state_once(
            old_hwnd,
            1,
            OriginalWindowState {
                placement: Default::default(),
                visible_rect: old_orig_rect,
                was_topmost: false,
                was_zoomed: false,
                was_iconic: false,
            },
        );
        let _ = inner
            .dock_ownership
            .claim_tentative(old_hwnd, &slot_cfg.id, false);

        let raw_area = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let mv = crate::api::dock::coordinator::detach_slot_with_kind(
            &mut inner.dock_runtime,
            &slot_cfg.id,
            raw_area,
            old_orig_rect,
            MoveKind::DetachRestore,
            now,
        )
        .expect("detach_slot_with_kind")
        .expect("detach move");
        assert_eq!(mv.hwnd, old_hwnd);
        let verify_now = now + Duration::from_millis(50);

        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _) = tokio::sync::broadcast::channel(8);
        let mut last_synced = Vec::new();
        let mut ops = DetachAttachOps {
            old_hwnd,
            old_orig_rect,
            attached_calls: Vec::new(),
        };

        // Stepping verification settles DetachRestore -> DetachCompleted -> triggers deferred manual attach.
        for step in 0..4 {
            run_dock_verification_tick_with(
                &mut inner,
                &notifier,
                &shutdown,
                &sse_tx,
                &mut last_synced,
                verify_now + Duration::from_millis(step * 50),
                &mut ops,
            );
            if !ops.attached_calls.is_empty() {
                break;
            }
        }
        assert_eq!(ops.attached_calls.len(), 1);
        assert_eq!(ops.attached_calls[0].0, slot_cfg.id);
        assert_eq!(ops.attached_calls[0].1, new_target);
        assert_eq!(ops.attached_calls[0].2, new_id);
        assert!(inner.dock_runtime.slots[&slot_cfg.id]
            .pending_manual_attach
            .is_none());

        // Live-desktop check: if a live window is available, verify DockAttachWindow command
        // handles (a) already-attached idempotently, (b) queued_after_detach when detaching,
        // and (c) error when another window is attached and NOT detaching.
        if let Some(lw) = crate::platform::win32::enumerate_live_dock_candidates(1)
            .into_iter()
            .next()
        {
            let mut live_slot = slot_cfg.clone();
            live_slot.target = DockTargetSpec {
                exe_path: lw.identity.exe_path_normalized.clone(),
                ..Default::default()
            };
            inner
                .dock_runtime
                .applied_dock_slots
                .insert(live_slot.id.clone(), live_slot.clone());

            let mut running_cache = None;
            let mut ctx = CommandContext {
                notifier: notifier.clone(),
                shutdown: shutdown.clone(),
                running_cache: &mut running_cache,
                hotkey_failures: HotkeyFailures::default(),
            };
            let lw_dto = WindowIdentityDto {
                hwnd: lw.identity.hwnd,
                pid: lw.identity.pid,
                process_creation_time: lw.identity.process_creation_time,
                exe_path_normalized: lw.identity.exe_path_normalized.clone(),
                class_name: lw.identity.class_name.clone(),
            };

            // (a) Already attached to the exact selected window -> idempotent Ok.
            {
                let slot_rt = inner.dock_runtime.slots.get_mut(&live_slot.id).unwrap();
                slot_rt.attached_identity = Some(lw.identity.clone());
                slot_rt.status = DockSlotStatus::Attached;
            }
            let res_same = handle(
                CommandPayload::DockAttachWindow {
                    slot_id: live_slot.id.clone(),
                    identity: lw_dto.clone(),
                },
                &mut inner,
                &mut ctx,
            );
            assert!(
                res_same.is_ok(),
                "DockAttachWindow must succeed idempotently when selected window is already attached: {res_same:?}"
            );

            // (b) Another window is attached and NOT detaching -> Err.
            let other_hwnd = lw.identity.hwnd.wrapping_add(0x1000);
            {
                let slot_rt = inner.dock_runtime.slots.get_mut(&live_slot.id).unwrap();
                slot_rt.attached_identity = Some(WindowIdentity {
                    hwnd: other_hwnd,
                    pid: 888,
                    process_creation_time: 1,
                    exe_path_normalized: r"c:\apps\other.exe".into(),
                    class_name: "Other".into(),
                });
            }
            let res_busy = handle(
                CommandPayload::DockAttachWindow {
                    slot_id: live_slot.id.clone(),
                    identity: lw_dto.clone(),
                },
                &mut inner,
                &mut ctx,
            );
            assert!(
                res_busy.is_err(),
                "DockAttachWindow must reject when a non-detaching window is attached"
            );

            // (c) Other window has an active DetachRestore -> Ok(queued_after_detach: true) + pending_manual_attach set.
            inner.dock_runtime.capture_original_state_once(
                other_hwnd,
                1,
                OriginalWindowState {
                    placement: Default::default(),
                    visible_rect: old_orig_rect,
                    was_topmost: false,
                    was_zoomed: false,
                    was_iconic: false,
                },
            );
            let _ = crate::api::dock::coordinator::detach_slot_with_kind(
                &mut inner.dock_runtime,
                &live_slot.id,
                raw_area,
                old_orig_rect,
                MoveKind::DetachRestore,
                now,
            )
            .expect("detach other window");
            let res_queued = handle(
                CommandPayload::DockAttachWindow {
                    slot_id: live_slot.id.clone(),
                    identity: lw_dto,
                },
                &mut inner,
                &mut ctx,
            )
            .expect("DockAttachWindow must queue behind active DetachRestore");
            assert_eq!(res_queued["queued_after_detach"], serde_json::json!(true));
            assert_eq!(
                inner.dock_runtime.slots[&live_slot.id]
                    .pending_manual_attach
                    .as_ref()
                    .map(|(_, id)| id.hwnd),
                Some(lw.identity.hwnd)
            );

            // Toggling slot off cancels pending_manual_attach immediately.
            handle(
                CommandPayload::DockToggleSlot {
                    slot_id: live_slot.id.clone(),
                },
                &mut inner,
                &mut ctx,
            )
            .expect("toggle off");
            assert!(inner.dock_runtime.slots[&live_slot.id]
                .pending_manual_attach
                .is_none());
        }
    }

    /// Re-audit `17e0335` P1 #1 regression: if the previous window closes (`IdentityGone`)
    /// while `DetachRestore` is in flight, `run_dock_verification_tick_with` must complete
    /// the deferred `pending_manual_attach` instead of leaving it stranded.
    #[test]
    fn reaudit17e_deferred_manual_attach_completes_when_previous_window_closes_mid_detach() {
        use crate::api::dock::{DockSlotStatus, ManagedSlotRuntime};
        use crate::core::config::{default_config, DockSlotConfig, DockTargetSpec};
        use crate::core::dock::{DockSide, MoveKind, ObservedWindowState, PendingMove};
        use crate::core::engine_core::Rect;
        use crate::platform::native::{NativeNotifier, NativeQueue, SharedEvent, ShutdownHandle};
        use crate::platform::win32::{IdentityVerification, OriginalWindowState, WindowIdentity};
        use std::sync::{Arc, OnceLock};
        use std::time::Duration;

        struct ClosedWindowOps {
            attached_calls: Vec<(String, DockTargetSpec, WindowIdentity)>,
        }
        impl DockWorkerOps for ClosedWindowOps {
            fn observe(&self, _hwnd: isize) -> Option<ObservedWindowState> {
                None
            }
            fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
                IdentityVerification::ConfirmedGoneOrReplaced
            }
            fn dispatch_move(
                &mut self,
                _mv: &PendingMove,
                _original_state: Option<&OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _hwnd: isize,
                _next_outer: Rect,
                _topmost: Option<bool>,
                _kind: MoveKind,
                _original_state: Option<&OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
            fn attach_pending_manual_window(
                &mut self,
                inner: &mut Inner,
                _notifier: &NativeNotifier,
                _shutdown: &ShutdownHandle,
                slot_id: &str,
                expected_target: &DockTargetSpec,
                identity: WindowIdentity,
                _now: Instant,
            ) -> bool {
                assert!(
                    inner.dock_runtime.slots[slot_id].attached_hwnd().is_none(),
                    "deferred attach must run only after closed window is cleared"
                );
                self.attached_calls
                    .push((slot_id.to_string(), expected_target.clone(), identity));
                true
            }
        }

        let mut cfg = default_config();
        cfg.dock.enabled = true;
        let mut inner = Inner::new(cfg);
        inner.dock_runtime.applied_dock_global.enabled = true;

        let new_target = DockTargetSpec {
            exe_path: r"C:\Apps\Replacement.exe".into(),
            ..Default::default()
        };
        let slot_cfg = DockSlotConfig {
            id: "s-close-mid-detach".into(),
            name: "SwapClose".into(),
            side: DockSide::Right,
            enabled: true,
            target: new_target.clone(),
            ..DockSlotConfig::default()
        };
        inner
            .dock_runtime
            .applied_dock_slots
            .insert(slot_cfg.id.clone(), slot_cfg.clone());

        let old_hwnd: isize = 0x7301;
        let old_id = WindowIdentity {
            hwnd: old_hwnd,
            pid: 731,
            process_creation_time: 100,
            exe_path_normalized: r"c:\apps\old.exe".into(),
            class_name: "OldClass".into(),
        };
        let new_id = WindowIdentity {
            hwnd: 0x7402,
            pid: 742,
            process_creation_time: 200,
            exe_path_normalized: r"c:\apps\replacement.exe".into(),
            class_name: "NewClass".into(),
        };
        let orig_rect = Rect {
            x: 100,
            y: 100,
            w: 600,
            h: 400,
        };
        let raw_area = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let now = Instant::now();

        let mut rt = ManagedSlotRuntime::new(slot_cfg.id.clone(), DockSide::Right, true);
        rt.status = DockSlotStatus::Attached;
        rt.attached_identity = Some(old_id);
        rt.identity_epoch = 1;
        rt.pending_manual_attach = Some((new_target.clone(), new_id.clone()));
        inner.dock_runtime.slots.insert(slot_cfg.id.clone(), rt);
        inner.dock_runtime.capture_original_state_once(
            old_hwnd,
            1,
            OriginalWindowState {
                placement: Default::default(),
                visible_rect: orig_rect,
                was_topmost: false,
                was_zoomed: false,
                was_iconic: false,
            },
        );
        let _ = inner
            .dock_ownership
            .claim_tentative(old_hwnd, &slot_cfg.id, false);
        let _ = crate::api::dock::coordinator::detach_slot_with_kind(
            &mut inner.dock_runtime,
            &slot_cfg.id,
            raw_area,
            orig_rect,
            MoveKind::DetachRestore,
            now,
        )
        .expect("detach")
        .expect("move");

        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _) = tokio::sync::broadcast::channel(8);
        let mut last_synced = Vec::new();
        let mut ops = ClosedWindowOps {
            attached_calls: Vec::new(),
        };

        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_synced,
            now + Duration::from_millis(50),
            &mut ops,
        );

        assert_eq!(
            ops.attached_calls.len(),
            1,
            "IdentityGone during DetachRestore must complete deferred manual attach"
        );
        assert_eq!(ops.attached_calls[0].0, slot_cfg.id);
        assert_eq!(ops.attached_calls[0].1, new_target);
        assert_eq!(ops.attached_calls[0].2, new_id);
        assert!(
            inner.dock_runtime.slots[&slot_cfg.id]
                .pending_manual_attach
                .is_none(),
            "pending_manual_attach must not remain stranded after IdentityGone"
        );
    }

    #[test]
    fn worker_step_drives_group_tx_multi_wave_commit_and_promotes_pending_anchor() {
        use crate::api::dock::group_tx::{
            ActiveGroupTransaction, GroupParticipantRole, GroupParticipantSpec, GroupTxKey,
        };
        use crate::core::config::{
            AppAnchorConfig, AppAnchorMode, DockAnchorTargetSpec, DockConfig,
            MakeRoomSplitPrecedence,
        };
        use crate::core::engine_core::Rect;
        use std::sync::OnceLock;
        use std::time::Duration;

        struct GroupWorkerOps {
            rects: std::collections::HashMap<isize, Rect>,
            dispatched: Vec<(isize, Rect)>,
        }

        impl DockWorkerOps for GroupWorkerOps {
            fn observe(&self, hwnd: isize) -> Option<crate::core::dock::ObservedWindowState> {
                self.rects
                    .get(&hwnd)
                    .copied()
                    .map(crate::core::dock::ObservedWindowState::rect_only)
            }
            fn verify_identity(
                &self,
                _id: &crate::platform::win32::WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn capture_original(
                &self,
                _hwnd: isize,
            ) -> Option<crate::platform::win32::OriginalWindowState> {
                None
            }
            fn dispatch_move(
                &mut self,
                mv: &crate::core::dock::PendingMove,
                _orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
                self.dispatched.push((mv.hwnd, mv.desired_visible));
                self.rects.insert(mv.hwnd, mv.desired_visible);
            }
            fn retry_move(
                &mut self,
                hwnd: isize,
                next_outer: Rect,
                _topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
                self.dispatched.push((hwnd, next_outer));
                self.rects.insert(hwnd, next_outer);
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
        }

        let t0 = Instant::now();
        let mut cfg = AppConfig::default();
        cfg.dock.enabled = true;
        let mut inner = Inner::new(cfg);

        let mut next = DockConfig {
            enabled: true,
            ..Default::default()
        };
        next.app_anchors.push(AppAnchorConfig {
            id: "ide".into(),
            name: "IDE".into(),
            matcher: DockAnchorTargetSpec {
                exe_path: "code.exe".into(),
                ..Default::default()
            },
            mode: AppAnchorMode::MakeRoom,
            split_precedence: MakeRoomSplitPrecedence::TopBottomFirst,
            min_target_width_px: 480,
            min_target_height_px: 320,
        });
        let ep1 = inner.begin_dock_apply_epoch(&next);
        assert!(inner.applied_dock_config().app_anchors.is_empty());

        let pre_target = Rect {
            x: 0,
            y: 0,
            w: 1000,
            h: 800,
        };
        let new_target = Rect {
            x: 0,
            y: 0,
            w: 700,
            h: 800,
        };
        let pre_comp = Rect {
            x: 1100,
            y: 0,
            w: 300,
            h: 800,
        };
        let new_comp = Rect {
            x: 700,
            y: 0,
            w: 300,
            h: 800,
        };

        let cur_topo = inner.dock_runtime.topology_gen;
        let (tx, w0) = ActiveGroupTransaction::start(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            GroupTxKey {
                group_id: "ide".into(),
                topology_gen: cur_topo,
                layout_generation: 0,
                apply_epoch: ep1,
            },
            vec![
                GroupParticipantSpec {
                    id: "ide".into(),
                    role: GroupParticipantRole::MakeRoomTarget {
                        anchor_id: "ide".into(),
                    },
                    hwnd: 6001,
                    identity: crate::platform::win32::WindowIdentity {
                        hwnd: 6001,
                        pid: 6001,
                        process_creation_time: 100,
                        exe_path_normalized: "code.exe".into(),
                        class_name: "Chrome_WidgetWin_1".into(),
                    },
                    identity_epoch: 1,
                    pre_tx_rect: pre_target,
                    pre_tx_state: crate::api::dock::group_tx::PreTxWindowState::default(),
                    original_state: None,
                    pre_tx_accepted_envelope: Some(pre_target),
                    target_rect: new_target,
                    expected_topmost: None,
                    cross_monitor: false,
                    on_primary_monitor: true,
                },
                GroupParticipantSpec {
                    id: "comp_1".into(),
                    role: GroupParticipantRole::Companion {
                        slot_id: "comp_1".into(),
                        allow_overlap: false,
                    },
                    hwnd: 6002,
                    identity: crate::platform::win32::WindowIdentity {
                        hwnd: 6002,
                        pid: 6002,
                        process_creation_time: 100,
                        exe_path_normalized: "term.exe".into(),
                        class_name: "CASCADIA_HOSTING_WINDOW_CLASS".into(),
                    },
                    identity_epoch: 1,
                    pre_tx_rect: pre_comp,
                    pre_tx_state: crate::api::dock::group_tx::PreTxWindowState::default(),
                    original_state: None,
                    pre_tx_accepted_envelope: None,
                    target_rect: new_comp,
                    expected_topmost: None,
                    cross_monitor: false,
                    on_primary_monitor: true,
                },
            ],
            &[],
            &[],
            Some(pre_target),
            Some(pre_target),
            |_| crate::platform::win32::IdentityVerification::Match,
            t0,
        )
        .expect("start 2-wave group tx");
        assert_eq!(w0.len(), 1);
        assert_eq!(w0[0].hwnd, 6001);
        inner
            .dock_runtime
            .active_group_transactions
            .insert("ide".into(), tx);

        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _) = tokio::sync::broadcast::channel(8);
        let mut last_synced = Vec::new();
        let mut ops = GroupWorkerOps {
            rects: std::collections::HashMap::from([(6001, new_target), (6002, pre_comp)]),
            dispatched: Vec::new(),
        };

        // Tick 1: Wave 0 (6001) enters Settling; Tick 2: Wave 0 settles -> Wave 1 (6002) dispatched!
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_synced,
            t0 + Duration::from_millis(50),
            &mut ops,
        );
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_synced,
            t0 + Duration::from_millis(110),
            &mut ops,
        );
        assert!(
            ops.dispatched
                .iter()
                .any(|&(h, r)| h == 6002 && r == new_comp),
            "production worker tick must dispatch Wave 1 companion move after Wave 0 settles"
        );

        // Tick 3 + Tick 4: Wave 1 (6002) enters Settling and commits -> pending anchor promoted!
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_synced,
            t0 + Duration::from_millis(170),
            &mut ops,
        );
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_synced,
            t0 + Duration::from_millis(230),
            &mut ops,
        );

        assert!(inner.dock_runtime.active_group_transactions.is_empty());
        assert_eq!(inner.applied_dock_config().app_anchors.len(), 1);
        assert_eq!(inner.applied_dock_config().app_anchors[0].id, "ide");
        assert_eq!(
            inner
                .dock_runtime
                .relative_occupancy
                .get("comp_1")
                .and_then(|e| e.committed_rect),
            Some(new_comp)
        );
    }

    #[test]
    fn dock_apply_rejects_invalid_v4_config_via_validate_strict() {
        use crate::core::config::{
            AnchorMaximizePolicy, DockAnchorRef, DockConfig, DockLength, DockOffset, DockPlacement,
            DockSlotConfig, EdgeAlignment, EdgeRelation, EdgeSpan, RelativeDestination,
            RelativeGeometry,
        };
        use crate::core::engine_core::Rect;
        use std::sync::OnceLock;

        let mut cfg = AppConfig::default();
        cfg.dock.enabled = true;
        let mut inner = Inner::new(cfg);

        // Invalid: Monitor + EdgeRelation::Outside must be rejected by DockApply.
        let mut bad_dock = DockConfig {
            enabled: true,
            ..Default::default()
        };
        let bad_slot = DockSlotConfig {
            id: "bad_rel".into(),
            enabled: true,
            placement: DockPlacement::Relative {
                anchor: DockAnchorRef::Monitor {
                    selector: crate::core::config::MonitorSelector::Primary,
                },
                geometry: RelativeGeometry::Edge {
                    side: crate::core::dock::DockSide::Right,
                    relation: EdgeRelation::Outside,
                    thickness: DockLength::Px(300),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Start,
                    along_offset: DockOffset::Px(0),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 200,
                min_height_px: 200,
                hide_with_target: false,
                on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
            },
            ..DockSlotConfig::default()
        };
        bad_dock.slots.push(bad_slot.clone());
        inner.draft.dock = bad_dock;

        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let mut running_cache = None;
        let mut ctx = crate::api::commands::CommandContext {
            notifier,
            shutdown,
            running_cache: &mut running_cache,
            hotkey_failures: Default::default(),
        };
        let err = crate::api::commands::handle(
            crate::api::commands::CommandPayload::DockApply,
            &mut inner,
            &mut ctx,
        );
        assert!(
            err.is_err(),
            "production DockApply must invoke validate_strict and reject Monitor + Outside"
        );

        // Relative slot must ALSO be rejected from ScreenEdge placement & validation paths.
        let raw = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        let strip = inner.dock_runtime.ensure_slot_and_request(&bad_slot, raw);
        assert_eq!(strip, Rect::default());
        assert!(inner.dock_runtime.last_requests.is_empty());
        assert!(inner
            .dock_runtime
            .validate_candidate_slot_attach(&bad_slot, raw)
            .is_err());
    }

    #[test]
    fn prod_reconcile_relative_groups_initiates_and_worker_commits_make_room_and_observe() {
        use crate::api::dock::group_tx::{
            reconcile_relative_groups_for_config, ResolvedRelativeWindow,
        };
        use crate::core::config::{
            AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, DockAnchorRef,
            DockAnchorTargetSpec, DockConfig, DockLength, DockOffset, DockPlacement,
            DockSlotConfig, EdgeAlignment, EdgeRelation, EdgeSpan, MakeRoomSplitPrecedence,
            RelativeDestination, RelativeGeometry,
        };
        use crate::core::dock::{MonitorInfo, MoveKind};
        use crate::core::engine_core::Rect;
        use std::sync::OnceLock;

        struct ProdGroupOps {
            rects: std::collections::HashMap<isize, Rect>,
            dispatched: Vec<(isize, Rect, MoveKind, bool)>,
        }
        impl DockWorkerOps for ProdGroupOps {
            fn observe(&self, hwnd: isize) -> Option<crate::core::dock::ObservedWindowState> {
                self.rects
                    .get(&hwnd)
                    .copied()
                    .map(crate::core::dock::ObservedWindowState::rect_only)
            }
            fn verify_identity(
                &self,
                _id: &crate::platform::win32::WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn capture_original(
                &self,
                _hwnd: isize,
            ) -> Option<crate::platform::win32::OriginalWindowState> {
                None
            }
            fn dispatch_move(
                &mut self,
                mv: &crate::core::dock::PendingMove,
                orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
                self.dispatched
                    .push((mv.hwnd, mv.desired_visible, mv.kind, orig.is_some()));
                self.rects.insert(mv.hwnd, mv.desired_visible);
            }
            fn retry_move(
                &mut self,
                hwnd: isize,
                next_outer: Rect,
                _topmost: Option<bool>,
                kind: MoveKind,
                orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
                self.dispatched
                    .push((hwnd, next_outer, kind, orig.is_some()));
                self.rects.insert(hwnd, next_outer);
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
        }

        let t0 = Instant::now();
        let mut cfg = AppConfig::default();
        cfg.dock.enabled = true;
        let mut inner = Inner::new(cfg);

        let mut next = DockConfig {
            enabled: true,
            ..Default::default()
        };
        next.app_anchors.push(AppAnchorConfig {
            id: "ide".into(),
            name: "IDE".into(),
            matcher: DockAnchorTargetSpec {
                exe_path: "code.exe".into(),
                ..Default::default()
            },
            mode: AppAnchorMode::MakeRoom,
            split_precedence: MakeRoomSplitPrecedence::TopBottomFirst,
            min_target_width_px: 480,
            min_target_height_px: 320,
        });
        next.slots.push(DockSlotConfig {
            id: "term_right".into(),
            enabled: true,
            placement: DockPlacement::Relative {
                anchor: DockAnchorRef::App {
                    anchor_id: "ide".into(),
                },
                geometry: RelativeGeometry::Edge {
                    side: crate::core::dock::DockSide::Right,
                    relation: EdgeRelation::Inside,
                    thickness: DockLength::Px(300),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Start,
                    along_offset: DockOffset::Px(0),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 200,
                min_height_px: 200,
                hide_with_target: false,
                on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
            },
            ..DockSlotConfig::default()
        });
        assert!(next.validate_strict().is_ok());

        let ep1 = inner.begin_dock_apply_epoch(&next);
        let mon = MonitorInfo {
            display_name: "\\\\.\\DISPLAY1".into(),
            monitor_rect: Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
            work_area: Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1040,
            },
            is_primary: true,
        };
        let pre_anchor = Rect {
            x: 0,
            y: 0,
            w: 1200,
            h: 900,
        };
        let pre_comp = Rect {
            x: 1300,
            y: 0,
            w: 300,
            h: 900,
        };
        let anchor_id = crate::platform::win32::WindowIdentity {
            hwnd: 7101,
            pid: 7101,
            process_creation_time: 10,
            exe_path_normalized: "code.exe".into(),
            class_name: "Chrome_WidgetWin_1".into(),
        };
        let comp_id = crate::platform::win32::WindowIdentity {
            hwnd: 7102,
            pid: 7102,
            process_creation_time: 11,
            exe_path_normalized: "wt.exe".into(),
            class_name: "CASCADIA_HOSTING_WINDOW_CLASS".into(),
        };

        // Production initiation path (Finding #1):
        let w0 = reconcile_relative_groups_for_config(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            &next,
            ep1,
            std::slice::from_ref(&mon),
            Some(mon.work_area),
            |_| {
                Some(ResolvedRelativeWindow {
                    identity: anchor_id.clone(),
                    identity_epoch: 1,
                    current_rect: pre_anchor,
                    pre_tx_state: crate::api::dock::group_tx::PreTxWindowState::default(),
                    original_state: None,
                    origin_monitor: Some(mon.display_name.clone()),
                })
            },
            |_| {
                Some(ResolvedRelativeWindow {
                    identity: comp_id.clone(),
                    identity_epoch: 1,
                    current_rect: pre_comp,
                    pre_tx_state: crate::api::dock::group_tx::PreTxWindowState::default(),
                    original_state: None,
                    origin_monitor: Some(mon.display_name.clone()),
                })
            },
            |_| crate::platform::win32::IdentityVerification::Match,
            t0,
        );
        assert_eq!(w0.len(), 1);
        assert_eq!(w0[0].hwnd, 7101);
        assert_eq!(
            w0[0].desired_visible,
            Rect {
                x: 0,
                y: 0,
                w: 900,
                h: 900
            }
        );
        assert!(inner
            .dock_runtime
            .active_group_transactions
            .contains_key("ide"));

        let mut ops = ProdGroupOps {
            rects: std::collections::HashMap::from([
                (7101, w0[0].desired_visible),
                (7102, pre_comp),
            ]),
            dispatched: Vec::new(),
        };
        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _) = tokio::sync::broadcast::channel(8);
        let mut last_synced = Vec::new();

        // 4 ticks: Wave 0 settles -> Wave 1 dispatched -> Wave 1 settles -> Committed!
        for step in [50_u64, 110, 170, 230] {
            run_dock_verification_tick_with(
                &mut inner,
                &notifier,
                &shutdown,
                &sse_tx,
                &mut last_synced,
                t0 + std::time::Duration::from_millis(step),
                &mut ops,
            );
        }
        assert!(inner.dock_runtime.active_group_transactions.is_empty());
        assert_eq!(inner.applied_dock_config().app_anchors.len(), 1);
        assert_eq!(inner.applied_dock_config().app_anchors[0].id, "ide");
        assert!(ops.dispatched.iter().any(|&(h, r, _, _)| {
            h == 7102
                && r == Rect {
                    x: 900,
                    y: 0,
                    w: 300,
                    h: 900,
                }
        }));
    }

    #[test]
    fn worker_clamped_group_move_triggers_group_rollback_without_floating_original_state() {
        use crate::api::dock::group_tx::{
            ActiveGroupTransaction, GroupParticipantRole, GroupParticipantSpec, GroupTxKey,
        };
        use crate::core::dock::MoveKind;
        use crate::core::engine_core::Rect;
        use std::sync::OnceLock;

        struct ClampOps {
            rects: std::collections::HashMap<isize, Rect>,
            /// (hwnd, desired_visible, kind, passed_original_state)
            dispatched: Vec<(isize, Rect, MoveKind, bool)>,
            clamp_hwnd: isize,
            clamped_rect: Rect,
        }
        impl DockWorkerOps for ClampOps {
            fn observe(&self, hwnd: isize) -> Option<crate::core::dock::ObservedWindowState> {
                self.rects
                    .get(&hwnd)
                    .copied()
                    .map(crate::core::dock::ObservedWindowState::rect_only)
            }
            fn verify_identity(
                &self,
                _id: &crate::platform::win32::WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn capture_original(
                &self,
                _hwnd: isize,
            ) -> Option<crate::platform::win32::OriginalWindowState> {
                None
            }
            fn dispatch_move(
                &mut self,
                mv: &crate::core::dock::PendingMove,
                orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
                self.dispatched
                    .push((mv.hwnd, mv.desired_visible, mv.kind, orig.is_some()));
                if mv.hwnd == self.clamp_hwnd && mv.kind == MoveKind::AttachOrRelayout {
                    self.rects.insert(mv.hwnd, self.clamped_rect);
                } else {
                    self.rects.insert(mv.hwnd, mv.desired_visible);
                }
            }
            fn retry_move(
                &mut self,
                hwnd: isize,
                next_outer: Rect,
                _topmost: Option<bool>,
                kind: MoveKind,
                orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
                self.dispatched
                    .push((hwnd, next_outer, kind, orig.is_some()));
                if hwnd == self.clamp_hwnd && kind == MoveKind::AttachOrRelayout {
                    self.clamped_rect.w += 2;
                    self.rects.insert(hwnd, self.clamped_rect);
                } else {
                    self.rects.insert(hwnd, next_outer);
                }
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
        }

        let t0 = Instant::now();
        let mut cfg = AppConfig::default();
        cfg.dock.enabled = true;
        let mut inner = Inner::new(cfg);

        // Pre-populate a floating original_state for (7201, 1) to prove Finding #5:
        // MoveKind::GroupRollback MUST pass original_state = None, NOT floating state!
        inner.dock_runtime.original_states.insert(
            (7201, 1),
            crate::platform::win32::OriginalWindowState {
                placement: Default::default(),
                visible_rect: Rect {
                    x: 50,
                    y: 50,
                    w: 400,
                    h: 400,
                },
                was_zoomed: false,
                was_iconic: false,
                was_topmost: false,
            },
        );

        let pre_target = Rect {
            x: 0,
            y: 0,
            w: 1000,
            h: 800,
        };
        let new_target = Rect {
            x: 0,
            y: 0,
            w: 700,
            h: 800,
        };
        let clamped_target = Rect {
            x: 0,
            y: 0,
            w: 850, // App refuses to shrink below 850px!
            h: 800,
        };
        let pre_comp = Rect {
            x: 1100,
            y: 0,
            w: 300,
            h: 800,
        };
        let new_comp = Rect {
            x: 700,
            y: 0,
            w: 300,
            h: 800,
        };

        let topo = inner.dock_runtime.topology_gen;
        let (tx, w0) = ActiveGroupTransaction::start(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            GroupTxKey {
                group_id: "ide".into(),
                topology_gen: topo,
                layout_generation: 0,
                apply_epoch: 0,
            },
            vec![
                GroupParticipantSpec {
                    id: "ide".into(),
                    role: GroupParticipantRole::MakeRoomTarget {
                        anchor_id: "ide".into(),
                    },
                    hwnd: 7201,
                    identity: crate::platform::win32::WindowIdentity {
                        hwnd: 7201,
                        pid: 7201,
                        process_creation_time: 10,
                        exe_path_normalized: "code.exe".into(),
                        class_name: "Wnd".into(),
                    },
                    identity_epoch: 1,
                    pre_tx_rect: pre_target,
                    pre_tx_state: crate::api::dock::group_tx::PreTxWindowState::default(),
                    original_state: None,
                    pre_tx_accepted_envelope: Some(pre_target),
                    target_rect: new_target,
                    expected_topmost: None,
                    cross_monitor: false,
                    on_primary_monitor: true,
                },
                GroupParticipantSpec {
                    id: "comp_1".into(),
                    role: GroupParticipantRole::Companion {
                        slot_id: "comp_1".into(),
                        allow_overlap: false,
                    },
                    hwnd: 7202,
                    identity: crate::platform::win32::WindowIdentity {
                        hwnd: 7202,
                        pid: 7202,
                        process_creation_time: 11,
                        exe_path_normalized: "wt.exe".into(),
                        class_name: "Wnd".into(),
                    },
                    identity_epoch: 1,
                    pre_tx_rect: pre_comp,
                    pre_tx_state: crate::api::dock::group_tx::PreTxWindowState::default(),
                    original_state: None,
                    pre_tx_accepted_envelope: None,
                    target_rect: new_comp,
                    expected_topmost: None,
                    cross_monitor: false,
                    on_primary_monitor: true,
                },
            ],
            &[],
            &[],
            Some(pre_target),
            Some(pre_target),
            |_| crate::platform::win32::IdentityVerification::Match,
            t0,
        )
        .expect("start tx");
        assert_eq!(w0.len(), 1);
        inner
            .dock_runtime
            .active_group_transactions
            .insert("ide".into(), tx);

        let mut ops = ClampOps {
            rects: std::collections::HashMap::from([(7201, clamped_target), (7202, pre_comp)]),
            dispatched: Vec::new(),
            clamp_hwnd: 7201,
            clamped_rect: clamped_target,
        };
        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _) = tokio::sync::broadcast::channel(8);
        let mut last_synced = Vec::new();

        // Advance ticks so 7201 exhausts retries at clamped_target -> MoveSettled { clamped: true }.
        // Finding #3: MUST NOT dispatch Wave 1 (7202)! Must trigger GroupRollback on 7201!
        // Finding #5: GroupRollback dispatch MUST pass original_state = None (false)!
        for step in (50_u64..=1200).step_by(60) {
            run_dock_verification_tick_with(
                &mut inner,
                &notifier,
                &shutdown,
                &sse_tx,
                &mut last_synced,
                t0 + std::time::Duration::from_millis(step),
                &mut ops,
            );
        }

        assert!(
            !ops.dispatched.iter().any(|&(h, _, _, _)| h == 7202),
            "clamped Wave 0 move must NEVER advance barrier to Wave 1 companion 7202"
        );
        assert!(
            ops.dispatched.iter().any(|&(h, r, kind, had_orig)| {
                h == 7201 && r == pre_target && kind == MoveKind::GroupRollback && !had_orig
            }),
            "clamped group move must roll back to pre_tx_rect via MoveKind::GroupRollback with original_state = None"
        );
        assert!(inner.dock_runtime.active_group_transactions.is_empty());
        assert_eq!(ops.rects.get(&7201).copied(), Some(pre_target));
    }

    #[test]
    fn worker_resume_recovery_routes_prior_settled_into_group_tx_barrier() {
        use crate::api::dock::group_tx::{
            ActiveGroupTransaction, GroupParticipantRole, GroupParticipantSpec, GroupTxKey,
        };
        use crate::core::engine_core::Rect;
        use std::sync::OnceLock;

        struct ResumeOps {
            rects: std::collections::HashMap<isize, Rect>,
            dispatched: Vec<(isize, Rect)>,
        }
        impl DockWorkerOps for ResumeOps {
            fn observe(&self, hwnd: isize) -> Option<crate::core::dock::ObservedWindowState> {
                self.rects
                    .get(&hwnd)
                    .copied()
                    .map(crate::core::dock::ObservedWindowState::rect_only)
            }
            fn verify_identity(
                &self,
                _id: &crate::platform::win32::WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn capture_original(
                &self,
                _hwnd: isize,
            ) -> Option<crate::platform::win32::OriginalWindowState> {
                None
            }
            fn dispatch_move(
                &mut self,
                mv: &crate::core::dock::PendingMove,
                _orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
                self.dispatched.push((mv.hwnd, mv.desired_visible));
                self.rects.insert(mv.hwnd, mv.desired_visible);
            }
            fn retry_move(
                &mut self,
                hwnd: isize,
                next_outer: Rect,
                _topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _orig: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
                self.dispatched.push((hwnd, next_outer));
                self.rects.insert(hwnd, next_outer);
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
        }

        let t0 = Instant::now();
        let mut cfg = AppConfig::default();
        cfg.dock.enabled = true;
        let mut inner = Inner::new(cfg);

        let pre_target = Rect {
            x: 0,
            y: 0,
            w: 1000,
            h: 800,
        };
        let new_target = Rect {
            x: 0,
            y: 0,
            w: 700,
            h: 800,
        };
        let pre_comp = Rect {
            x: 1100,
            y: 0,
            w: 300,
            h: 800,
        };
        let new_comp = Rect {
            x: 700,
            y: 0,
            w: 300,
            h: 800,
        };

        let topo = inner.dock_runtime.topology_gen;
        let (tx, w0) = ActiveGroupTransaction::start(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            GroupTxKey {
                group_id: "ide".into(),
                topology_gen: topo,
                layout_generation: 0,
                apply_epoch: 0,
            },
            vec![
                GroupParticipantSpec {
                    id: "ide".into(),
                    role: GroupParticipantRole::MakeRoomTarget {
                        anchor_id: "ide".into(),
                    },
                    hwnd: 7301,
                    identity: crate::platform::win32::WindowIdentity {
                        hwnd: 7301,
                        pid: 7301,
                        process_creation_time: 10,
                        exe_path_normalized: "code.exe".into(),
                        class_name: "Wnd".into(),
                    },
                    identity_epoch: 1,
                    pre_tx_rect: pre_target,
                    pre_tx_state: crate::api::dock::group_tx::PreTxWindowState::default(),
                    original_state: None,
                    pre_tx_accepted_envelope: Some(pre_target),
                    target_rect: new_target,
                    expected_topmost: None,
                    cross_monitor: false,
                    on_primary_monitor: true,
                },
                GroupParticipantSpec {
                    id: "comp_1".into(),
                    role: GroupParticipantRole::Companion {
                        slot_id: "comp_1".into(),
                        allow_overlap: false,
                    },
                    hwnd: 7302,
                    identity: crate::platform::win32::WindowIdentity {
                        hwnd: 7302,
                        pid: 7302,
                        process_creation_time: 11,
                        exe_path_normalized: "wt.exe".into(),
                        class_name: "Wnd".into(),
                    },
                    identity_epoch: 1,
                    pre_tx_rect: pre_comp,
                    pre_tx_state: crate::api::dock::group_tx::PreTxWindowState::default(),
                    original_state: None,
                    pre_tx_accepted_envelope: None,
                    target_rect: new_comp,
                    expected_topmost: None,
                    cross_monitor: false,
                    on_primary_monitor: true,
                },
            ],
            &[],
            &[],
            Some(pre_target),
            Some(pre_target),
            |_| crate::platform::win32::IdentityVerification::Match,
            t0,
        )
        .expect("start tx");
        inner
            .dock_runtime
            .active_group_transactions
            .insert("ide".into(), tx);

        // Suspend while Wave 0 (7301) is in-flight -> transitions to SuspendedPendingVerify.
        assert!(inner
            .dock_runtime
            .queue
            .suspend_active_for_verify(7301, w0[0].tx_id));
        // Resume with 7301 already settled at new_target:
        let mut ops = ResumeOps {
            rects: std::collections::HashMap::from([(7301, new_target), (7302, pre_comp)]),
            dispatched: Vec::new(),
        };
        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _) = tokio::sync::broadcast::channel(8);
        let mut last_synced = Vec::new();

        // First tick after resume reconciles SuspendedPendingVerify -> PriorSettled
        // and MUST route into group_tx to dispatch Wave 1 (7302) instead of stalling!
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_synced,
            t0 + std::time::Duration::from_millis(100),
            &mut ops,
        );
        assert!(
            ops.dispatched
                .iter()
                .any(|&(h, r)| h == 7302 && r == new_comp),
            "resume recovery PriorSettled must advance active_group_transactions to Wave 1"
        );
    }

    #[test]
    fn strict_v4_validation_blocks_profile_apply_apply_and_launch_arrange() {
        use crate::core::config::{
            AnchorMaximizePolicy, DockAnchorRef, DockConfig, DockLength, DockOffset, DockPlacement,
            DockSlotConfig, EdgeAlignment, EdgeRelation, EdgeSpan, RelativeDestination,
            RelativeGeometry,
        };
        use std::sync::OnceLock;

        let mut bad_dock = DockConfig {
            enabled: true,
            ..Default::default()
        };
        bad_dock.slots.push(DockSlotConfig {
            id: "bad_rel".into(),
            enabled: true,
            placement: DockPlacement::Relative {
                anchor: DockAnchorRef::Monitor {
                    selector: crate::core::config::MonitorSelector::Primary,
                },
                geometry: RelativeGeometry::Edge {
                    side: crate::core::dock::DockSide::Right,
                    relation: EdgeRelation::Outside,
                    thickness: DockLength::Px(300),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Start,
                    along_offset: DockOffset::Px(0),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 200,
                min_height_px: 200,
                hide_with_target: false,
                on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
            },
            ..DockSlotConfig::default()
        });

        let mut cfg = AppConfig::default();
        cfg.dock.enabled = true;
        let mut inner = Inner::new(cfg);
        inner.draft.dock = bad_dock;

        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let mut running_cache = None;
        let mut ctx = crate::api::commands::CommandContext {
            notifier,
            shutdown,
            running_cache: &mut running_cache,
            hotkey_failures: Default::default(),
        };

        let profile_name = inner.draft.profiles.keys().next().cloned().unwrap();
        assert!(
            crate::api::commands::handle(
                crate::api::commands::CommandPayload::ProfileApply {
                    name: profile_name,
                    discard_dirty: false,
                },
                &mut inner,
                &mut ctx,
            )
            .is_err(),
            "ProfileApply must reject invalid v4 dock config via validate_strict"
        );
        assert!(
            crate::api::commands::handle(
                crate::api::commands::CommandPayload::Apply {
                    discard_dirty: false,
                },
                &mut inner,
                &mut ctx,
            )
            .is_err(),
            "Apply must reject invalid v4 dock config via validate_strict"
        );
        assert!(
            crate::api::commands::handle(
                crate::api::commands::CommandPayload::LaunchArrange {
                    discard_dirty: false,
                },
                &mut inner,
                &mut ctx,
            )
            .is_err(),
            "LaunchArrange must reject invalid v4 dock config via validate_strict"
        );
    }

    #[test]
    fn prod_full_relative_lifecycle_apply_settlement_reapply_rollback_and_removal() {
        use crate::api::dock::group_tx::{
            advance_active_group_tx_on_failed, advance_active_group_tx_on_settled,
            reconcile_relative_groups_for_config_with_native_gate, PreTxWindowState,
            ResolvedRelativeWindow,
        };
        use crate::core::config::{
            AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, AppConfig, DockAnchorRef,
            DockAnchorTargetSpec, DockConfig, DockLength, DockOffset, DockPlacement,
            DockSlotConfig, DockTargetSpec, EdgeAlignment, EdgeRelation, EdgeSpan,
            MakeRoomSplitPrecedence, RelativeDestination, RelativeGeometry,
        };
        use crate::core::dock::{DockSide, MonitorInfo, ObservedWindowState};
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{IdentityVerification, OriginalWindowState, WindowIdentity};
        use std::time::Duration;

        let mut inner = Inner::new(AppConfig::default());
        let raw = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        let mon = MonitorInfo {
            display_name: r"\\.\DISPLAY1".into(),
            work_area: raw,
            monitor_rect: Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
            is_primary: true,
        };
        let t0 = Instant::now();

        let anchor_ident = WindowIdentity {
            hwnd: 9101,
            pid: 19101,
            process_creation_time: 1001,
            class_name: "Editor".into(),
            exe_path_normalized: "editor.exe".into(),
        };
        let comp_ident = WindowIdentity {
            hwnd: 9102,
            pid: 19102,
            process_creation_time: 1002,
            class_name: "Chat".into(),
            exe_path_normalized: "chat.exe".into(),
        };
        let orig_anchor_rect = Rect {
            x: 0,
            y: 0,
            w: 1000,
            h: 800,
        };
        let orig_comp_rect = Rect {
            x: 1200,
            y: 100,
            w: 300,
            h: 800,
        };
        let orig_anchor_state =
            OriginalWindowState::from_visible_rect(orig_anchor_rect, false, false, false);
        let orig_comp_state =
            OriginalWindowState::from_visible_rect(orig_comp_rect, false, false, false);

        let build_dock = |comp_width: i32| {
            let mut dock = DockConfig {
                enabled: true,
                ..DockConfig::default()
            };
            dock.app_anchors.push(AppAnchorConfig {
                id: "anchor_life".into(),
                name: "Editor".into(),
                matcher: DockAnchorTargetSpec {
                    exe_path: "editor.exe".into(),
                    ..Default::default()
                },
                mode: AppAnchorMode::MakeRoom,
                split_precedence: MakeRoomSplitPrecedence::LeftRightFirst,
                min_target_width_px: 400,
                min_target_height_px: 300,
            });
            dock.slots.push(DockSlotConfig {
                id: "comp_life".into(),
                enabled: true,
                always_on_top: true,
                target: DockTargetSpec {
                    exe_path: "chat.exe".into(),
                    ..Default::default()
                },
                placement: DockPlacement::Relative {
                    anchor: DockAnchorRef::App {
                        anchor_id: "anchor_life".into(),
                    },
                    geometry: RelativeGeometry::Edge {
                        side: DockSide::Right,
                        relation: EdgeRelation::Inside,
                        thickness: DockLength::Px(comp_width),
                        span: EdgeSpan::Stretch,
                        alignment: EdgeAlignment::Start,
                        along_offset: DockOffset::Px(0),
                        gap: DockLength::Px(0),
                    },
                    destination: RelativeDestination::AnchorMonitor,
                    hide_with_target: false,
                    on_anchor_maximize: AnchorMaximizePolicy::default(),
                    min_width_px: 200,
                    min_height_px: 200,
                },
                ..DockSlotConfig::default()
            });
            dock
        };

        // --- Phase 1: Apply -> Settlement (2 waves: Wave 0 anchor, Wave 1 companion) ---
        let dock_v1 = build_dock(300);
        let epoch1 = inner.begin_dock_apply_epoch(&dock_v1);
        let w0_moves = reconcile_relative_groups_for_config_with_native_gate(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            &dock_v1,
            epoch1,
            std::slice::from_ref(&mon),
            Some(raw),
            |_| {
                Some(ResolvedRelativeWindow {
                    identity: anchor_ident.clone(),
                    identity_epoch: 0,
                    current_rect: orig_anchor_rect,
                    pre_tx_state: PreTxWindowState::default(),
                    original_state: Some(orig_anchor_state),
                    origin_monitor: Some(mon.display_name.clone()),
                })
            },
            |_| {
                Some(ResolvedRelativeWindow {
                    identity: comp_ident.clone(),
                    identity_epoch: 0,
                    current_rect: orig_comp_rect,
                    pre_tx_state: PreTxWindowState::default(),
                    original_state: Some(orig_comp_state),
                    origin_monitor: Some(mon.display_name.clone()),
                })
            },
            |_| IdentityVerification::Match,
            |_| true,
            t0,
        );
        assert_eq!(w0_moves.len(), 1);
        let w0_mv = &w0_moves[0];
        assert_eq!(w0_mv.hwnd, 9101);
        let anchor_epoch = w0_mv.identity_epoch;
        let comp_epoch = inner
            .dock_runtime
            .active_group_transactions
            .get("anchor_life")
            .unwrap()
            .participants
            .iter()
            .find(|p| p.hwnd == 9102)
            .unwrap()
            .identity_epoch;

        // Both Wave 0 AND Wave 1 OriginalWindowStates must be captured before Wave 0 settles.
        assert_eq!(
            inner.dock_runtime.original_state(9101, anchor_epoch),
            Some(&orig_anchor_state)
        );
        assert_eq!(
            inner.dock_runtime.original_state(9102, comp_epoch),
            Some(&orig_comp_state)
        );

        // Settle Wave 0 via production `step_verifications`.
        let expected_interior_v1 = Rect {
            x: 0,
            y: 0,
            w: 700,
            h: 800,
        };
        let expected_comp_v1 = Rect {
            x: 700,
            y: 0,
            w: 300,
            h: 800,
        };
        let t1 = t0 + Duration::from_millis(60);
        let obs_w0 = |h: isize| {
            Some(ObservedWindowState {
                visible: if h == 9101 {
                    expected_interior_v1
                } else {
                    orig_comp_rect
                },
                is_zoomed: false,
                is_iconic: false,
                is_topmost: false,
                is_visible: true,
            })
        };
        let _ = crate::api::dock::coordinator::step_verifications(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            raw,
            t1,
            obs_w0,
            |_| IdentityVerification::Match,
        );
        let t1b = t1 + Duration::from_millis(30);
        let step0 = crate::api::dock::coordinator::step_verifications(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            raw,
            t1b,
            obs_w0,
            |_| IdentityVerification::Match,
        );
        assert!(step0.actions.iter().any(|a| matches!(
            a,
            crate::api::dock::coordinator::DockDispatchAction::MoveSettled { hwnd: 9101, .. }
        )));
        // Neither anchor nor companion may promote before the whole group commits.
        assert!(!inner
            .dock_runtime
            .applied_dock_anchors
            .contains_key("anchor_life"));
        assert!(!inner
            .dock_runtime
            .applied_dock_slots
            .contains_key("comp_life"));

        let (_, w1_moves) = advance_active_group_tx_on_settled(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            9101,
            w0_mv.tx_id,
            expected_interior_v1,
            false,
            |_| IdentityVerification::Match,
            |_| None,
            t1,
        );
        assert_eq!(w1_moves.len(), 1);
        let w1_mv = &w1_moves[0];
        assert_eq!(w1_mv.hwnd, 9102);

        // Settle Wave 1 via production `step_verifications`: coordinator MUST NOT prematurely
        // promote `comp_life` before `advance_active_group_tx_on_settled` commits the group!
        let t2 = t1b + Duration::from_millis(60);
        let obs_w1 = |h: isize| {
            Some(ObservedWindowState {
                visible: if h == 9102 {
                    expected_comp_v1
                } else {
                    expected_interior_v1
                },
                is_zoomed: false,
                is_iconic: false,
                is_topmost: h == 9102,
                is_visible: true,
            })
        };
        let _ = crate::api::dock::coordinator::step_verifications(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            raw,
            t2,
            obs_w1,
            |_| IdentityVerification::Match,
        );
        let t2b = t2 + Duration::from_millis(30);
        let step1 = crate::api::dock::coordinator::step_verifications(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            raw,
            t2b,
            obs_w1,
            |_| IdentityVerification::Match,
        );
        assert!(step1.actions.iter().any(|a| matches!(
            a,
            crate::api::dock::coordinator::DockDispatchAction::MoveSettled { hwnd: 9102, .. }
        )));
        assert!(
            !inner.dock_runtime.applied_dock_slots.contains_key("comp_life"),
            "coordinator::step_verifications must defer Relative slot promotion to atomic group commit"
        );

        let (_, after_commit) = advance_active_group_tx_on_settled(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            9102,
            w1_mv.tx_id,
            expected_comp_v1,
            false,
            |_| IdentityVerification::Match,
            |_| None,
            t2,
        );
        assert!(after_commit.is_empty());
        assert!(inner
            .dock_runtime
            .applied_dock_anchors
            .contains_key("anchor_life"));
        assert!(inner
            .dock_runtime
            .applied_dock_slots
            .contains_key("comp_life"));
        assert!(inner
            .dock_runtime
            .relative_bindings
            .contains_key("anchor_life"));
        assert!(inner
            .dock_runtime
            .relative_bindings
            .contains_key("comp_life"));
        assert_eq!(
            inner
                .dock_runtime
                .make_room_accepted_envelopes
                .get("anchor_life"),
            Some(&orig_anchor_rect)
        );
        // Pruning after settlement must preserve OriginalWindowState for committed relative bindings.
        inner.dock_runtime.prune_stale_transaction_identities();
        assert_eq!(
            inner.dock_runtime.original_state(9101, anchor_epoch),
            Some(&orig_anchor_state)
        );
        assert_eq!(
            inner.dock_runtime.original_state(9102, comp_epoch),
            Some(&orig_comp_state)
        );

        // --- Phase 2: Re-Apply -> Wave 1 failure -> Rollback preserves Epoch 1 + OriginalWindowState ---
        let dock_v2 = build_dock(350);
        let epoch2 = inner.begin_dock_apply_epoch(&dock_v2);
        let t3 = t2 + Duration::from_millis(60);
        let re_moves = reconcile_relative_groups_for_config_with_native_gate(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            &dock_v2,
            epoch2,
            std::slice::from_ref(&mon),
            Some(raw),
            |_| {
                Some(ResolvedRelativeWindow {
                    identity: anchor_ident.clone(),
                    identity_epoch: 0,
                    current_rect: expected_interior_v1,
                    pre_tx_state: PreTxWindowState::default(),
                    original_state: Some(OriginalWindowState::from_visible_rect(
                        expected_interior_v1,
                        false,
                        false,
                        false,
                    )),
                    origin_monitor: Some(mon.display_name.clone()),
                })
            },
            |_| {
                Some(ResolvedRelativeWindow {
                    identity: comp_ident.clone(),
                    identity_epoch: 0,
                    current_rect: expected_comp_v1,
                    pre_tx_state: PreTxWindowState {
                        is_zoomed: false,
                        is_iconic: false,
                        is_topmost: true,
                    },
                    original_state: Some(OriginalWindowState::from_visible_rect(
                        expected_comp_v1,
                        false,
                        false,
                        true,
                    )),
                    origin_monitor: Some(mon.display_name.clone()),
                })
            },
            |_| IdentityVerification::Match,
            |_| true,
            t3,
        );
        assert_eq!(re_moves.len(), 1);
        assert_eq!(
            re_moves[0].identity_epoch, anchor_epoch,
            "re-Apply must reuse existing identity_epoch so original pre-dock state is preserved"
        );
        assert_eq!(
            inner.dock_runtime.original_state(9101, anchor_epoch),
            Some(&orig_anchor_state),
            "re-Apply must NEVER overwrite original pre-dock OriginalWindowState"
        );
        // Settle Wave 0 of Epoch 2, then fail Wave 1 -> rollback restores Wave 0 to expected_interior_v1.
        let expected_interior_v2 = Rect {
            x: 0,
            y: 0,
            w: 650,
            h: 800,
        };
        let _ = inner.dock_runtime.queue.clear_if_identity_gone_scoped(
            9101,
            re_moves[0].tx_id,
            anchor_epoch,
            false,
        );
        let (_, re_w1) = advance_active_group_tx_on_settled(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            9101,
            re_moves[0].tx_id,
            expected_interior_v2,
            false,
            |_| IdentityVerification::Match,
            |_| None,
            t3 + Duration::from_millis(20),
        );
        assert_eq!(re_w1.len(), 1);
        let _ = inner.dock_runtime.queue.clear_if_identity_gone_scoped(
            9102,
            re_w1[0].tx_id,
            comp_epoch,
            false,
        );
        let (_, rb_moves) = advance_active_group_tx_on_failed(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            9102,
            re_w1[0].tx_id,
            false,
            true,
            |_| IdentityVerification::Match,
            |h| (h == 9101).then_some(expected_interior_v2),
            t3 + Duration::from_millis(40),
        );
        assert_eq!(rb_moves.len(), 1);
        assert_eq!(rb_moves[0].kind, crate::core::dock::MoveKind::GroupRollback);
        assert_eq!(rb_moves[0].desired_visible, expected_interior_v1);
        // Settle rollback move cleanly.
        let _ = inner.dock_runtime.queue.clear_if_identity_gone_scoped(
            9101,
            rb_moves[0].tx_id,
            anchor_epoch,
            false,
        );
        let _ = advance_active_group_tx_on_settled(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            9101,
            rb_moves[0].tx_id,
            expected_interior_v1,
            false,
            |_| IdentityVerification::Match,
            |_| None,
            t3 + Duration::from_millis(60),
        );
        assert!(inner.dock_runtime.active_group_transactions.is_empty());
        assert!(
            inner.dock_ownership.is_dock_protected(9101)
                && inner.dock_ownership.is_dock_protected(9102)
        );

        // --- Phase 3: Removal -> DetachRestore via PendingMoveQueue -> verified settlement ---
        let empty_dock = DockConfig {
            enabled: true,
            ..DockConfig::default()
        };
        let epoch3 = inner.begin_dock_apply_epoch(&empty_dock);
        let t4 = t3 + Duration::from_millis(100);
        let detach_anchor = crate::api::dock::coordinator::detach_relative_binding(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            "anchor_life",
            expected_interior_v1,
            epoch3,
            |_| IdentityVerification::Match,
            t4,
        )
        .expect("anchor removal must enqueue DetachRestore");
        let detach_comp = crate::api::dock::coordinator::detach_relative_binding(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            "comp_life",
            expected_comp_v1,
            epoch3,
            |_| IdentityVerification::Match,
            t4,
        )
        .expect("companion removal must enqueue DetachRestore");
        assert_eq!(detach_anchor.desired_visible, orig_anchor_rect);
        assert_eq!(detach_comp.desired_visible, orig_comp_rect);

        // While DetachRestore moves are in-flight, ownership and applied configs remain protected!
        assert!(inner.dock_ownership.is_dock_protected(9101));
        assert!(inner.dock_ownership.is_dock_protected(9102));
        assert!(inner
            .dock_runtime
            .applied_dock_anchors
            .contains_key("anchor_life"));
        assert!(inner
            .dock_runtime
            .applied_dock_slots
            .contains_key("comp_life"));

        // Verify both DetachRestore moves through production `step_verifications`.
        let t5 = t4 + Duration::from_millis(60);
        let obs_restore = |h: isize| {
            Some(ObservedWindowState {
                visible: if h == 9101 {
                    orig_anchor_rect
                } else {
                    orig_comp_rect
                },
                is_zoomed: false,
                is_iconic: false,
                is_topmost: false,
                is_visible: true,
            })
        };
        let _ = crate::api::dock::coordinator::step_verifications(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            raw,
            t5,
            obs_restore,
            |_| IdentityVerification::Match,
        );
        let t5b = t5 + Duration::from_millis(30);
        let _step_restore = crate::api::dock::coordinator::step_verifications(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            raw,
            t5b,
            obs_restore,
            |_| IdentityVerification::Match,
        );
        assert!(
            !inner.dock_ownership.is_dock_protected(9101)
                && !inner.dock_ownership.is_dock_protected(9102),
            "ownership must be released only after verified DetachRestore settlement"
        );
        assert!(inner.dock_runtime.relative_bindings.is_empty());
        assert!(inner.dock_runtime.relative_occupancy.is_empty());
        assert!(inner.dock_runtime.make_room_accepted_envelopes.is_empty());
        assert!(!inner
            .dock_runtime
            .applied_dock_anchors
            .contains_key("anchor_life"));
        assert!(!inner
            .dock_runtime
            .applied_dock_slots
            .contains_key("comp_life"));
    }

    #[test]
    fn worker_auto_restarts_deferred_relative_replacement_after_detach_restore() {
        use crate::api::dock::coordinator::detach_relative_binding;
        use crate::api::dock::group_tx::{
            reconcile_relative_groups_for_config_with_native_gate, PreTxWindowState,
            ResolvedRelativeWindow,
        };
        use crate::api::dock::RelativeBinding;
        use crate::core::config::{
            AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, AppConfig, DockAnchorRef,
            DockAnchorTargetSpec, DockConfig, DockLength, DockOffset, DockPlacement,
            DockSlotConfig, DockTargetSpec, EdgeAlignment, EdgeRelation, EdgeSpan,
            MakeRoomSplitPrecedence, RelativeDestination, RelativeGeometry,
        };
        use crate::core::dock::{DockOwnerKey, DockSide, MonitorInfo, ObservedWindowState};
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{IdentityVerification, OriginalWindowState, WindowIdentity};
        use std::collections::HashMap;

        let raw = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        let monitors = vec![MonitorInfo {
            display_name: r"\\.\DISPLAY1".into(),
            monitor_rect: Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
            work_area: raw,
            is_primary: true,
        }];

        let ident = |hwnd: isize| WindowIdentity {
            hwnd,
            pid: hwnd as u32,
            process_creation_time: 100,
            exe_path_normalized: format!("app_{hwnd}.exe"),
            class_name: "TestWindow".into(),
        };

        struct AutoRebindOps {
            rects: HashMap<isize, Rect>,
            monitors: Vec<MonitorInfo>,
            raw: Rect,
            reconcile_calls: usize,
            dispatched: Vec<(isize, u64)>,
        }

        impl DockWorkerOps for AutoRebindOps {
            fn observe(&self, hwnd: isize) -> Option<ObservedWindowState> {
                self.rects
                    .get(&hwnd)
                    .copied()
                    .map(ObservedWindowState::rect_only)
            }
            fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
                IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                mv: &crate::core::dock::PendingMove,
                _original_state: Option<&OriginalWindowState>,
            ) {
                self.dispatched.push((mv.hwnd, mv.tx_id));
                self.rects.insert(mv.hwnd, mv.desired_visible);
            }
            fn retry_move(
                &mut self,
                hwnd: isize,
                next_outer: Rect,
                _topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _original_state: Option<&OriginalWindowState>,
            ) {
                self.rects.insert(hwnd, next_outer);
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
            fn reconcile_relative_groups(
                &mut self,
                inner: &mut Inner,
                notifier: &NativeNotifier,
                shutdown: &ShutdownHandle,
                now: Instant,
            ) {
                if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
                    return;
                }
                self.reconcile_calls += 1;
                let next_dock = inner.matching_dock_config();
                let epoch = inner.dock_runtime.apply_epoch;
                let raw = self.raw;
                let moves = reconcile_relative_groups_for_config_with_native_gate(
                    &mut inner.dock_runtime,
                    &mut inner.dock_ownership,
                    &next_dock,
                    epoch,
                    &self.monitors,
                    Some(raw),
                    |_| {
                        Some(ResolvedRelativeWindow {
                            identity: WindowIdentity {
                                hwnd: 9100,
                                pid: 9100,
                                process_creation_time: 100,
                                exe_path_normalized: "app_9100.exe".into(),
                                class_name: "TestWindow".into(),
                            },
                            identity_epoch: 0,
                            current_rect: Rect {
                                x: 0,
                                y: 0,
                                w: 700,
                                h: 800,
                            },
                            pre_tx_state: PreTxWindowState::default(),
                            original_state: None,
                            origin_monitor: Some(r"\\.\DISPLAY1".into()),
                        })
                    },
                    |_| {
                        Some(ResolvedRelativeWindow {
                            identity: WindowIdentity {
                                hwnd: 9102,
                                pid: 9102,
                                process_creation_time: 100,
                                exe_path_normalized: "app_9102.exe".into(),
                                class_name: "TestWindow".into(),
                            },
                            identity_epoch: 0,
                            current_rect: Rect {
                                x: 1200,
                                y: 100,
                                w: 300,
                                h: 500,
                            },
                            pre_tx_state: PreTxWindowState::default(),
                            original_state: Some(OriginalWindowState::from_visible_rect(
                                Rect {
                                    x: 1200,
                                    y: 100,
                                    w: 300,
                                    h: 500,
                                },
                                false,
                                false,
                                false,
                            )),
                            origin_monitor: Some(r"\\.\DISPLAY1".into()),
                        })
                    },
                    |_| IdentityVerification::Match,
                    |hwnd| notifier.try_claim_dock_protected(hwnd),
                    now,
                );
                for mv in moves {
                    let orig = if mv.kind.is_group_rollback() {
                        None
                    } else {
                        inner
                            .dock_runtime
                            .original_state(mv.hwnd, mv.identity_epoch)
                            .copied()
                    };
                    self.dispatch_move(&mv, orig.as_ref());
                }
            }
        }

        use std::sync::OnceLock;
        use std::time::Duration;
        let mut inner = Inner::new(AppConfig::default());
        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _sse_rx) = broadcast::channel::<String>(16);
        let mut last_zones = Vec::new();
        let t0 = Instant::now();

        let old_orig = Rect {
            x: 50,
            y: 50,
            w: 320,
            h: 420,
        };
        let old_epoch = inner.dock_runtime.next_identity_epoch();
        inner.dock_runtime.capture_original_state_once(
            9101,
            old_epoch,
            OriginalWindowState::from_visible_rect(old_orig, false, false, false),
        );
        inner
            .dock_ownership
            .claim_tentative_owner(9101, DockOwnerKey::Slot("comp_swap".into()))
            .unwrap();
        inner
            .dock_ownership
            .commit_owner(&DockOwnerKey::Slot("comp_swap".into()));
        inner.dock_runtime.relative_bindings.insert(
            "comp_swap".into(),
            RelativeBinding {
                owner_key: DockOwnerKey::Slot("comp_swap".into()),
                hwnd: 9101,
                identity_epoch: old_epoch,
                identity: ident(9101),
            },
        );

        let dock_new = DockConfig {
            enabled: true,
            app_anchors: vec![AppAnchorConfig {
                id: "anc_swap".into(),
                name: "Browser".into(),
                matcher: DockAnchorTargetSpec {
                    exe_path: "browser.exe".into(),
                    ..Default::default()
                },
                mode: AppAnchorMode::Observe,
                split_precedence: MakeRoomSplitPrecedence::LeftRightFirst,
                min_target_width_px: 400,
                min_target_height_px: 300,
            }],
            slots: vec![DockSlotConfig {
                id: "comp_swap".into(),
                enabled: true,
                target: DockTargetSpec {
                    exe_path: "new_app.exe".into(),
                    ..Default::default()
                },
                placement: DockPlacement::Relative {
                    anchor: DockAnchorRef::App {
                        anchor_id: "anc_swap".into(),
                    },
                    geometry: RelativeGeometry::Edge {
                        relation: EdgeRelation::Outside,
                        side: DockSide::Right,
                        thickness: DockLength::Px(300),
                        span: EdgeSpan::Stretch,
                        alignment: EdgeAlignment::Start,
                        along_offset: DockOffset::default(),
                        gap: DockLength::Px(0),
                    },
                    destination: RelativeDestination::AnchorMonitor,
                    min_width_px: 200,
                    min_height_px: 200,
                    hide_with_target: false,
                    on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
                },
                ..DockSlotConfig::default()
            }],
            ..DockConfig::default()
        };
        let _epoch = inner.begin_dock_apply_epoch(&dock_new);

        let detach_mv = detach_relative_binding(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            "comp_swap",
            Rect {
                x: 700,
                y: 0,
                w: 300,
                h: 800,
            },
            0,
            |_| IdentityVerification::Match,
            t0,
        )
        .expect("old window 9101 must enqueue DetachRestore");

        let mut ops = AutoRebindOps {
            rects: HashMap::from([(9101, detach_mv.desired_visible)]),
            monitors,
            raw,
            reconcile_calls: 0,
            dispatched: Vec::new(),
        };

        // Initial reconcile during Apply is deferred because 9101 is still restoring.
        ops.reconcile_relative_groups(&mut inner, &notifier, &shutdown, t0);
        assert_eq!(ops.reconcile_calls, 1);
        assert!(inner.dock_runtime.active_group_transactions.is_empty());
        assert!(ops.dispatched.is_empty());

        // Drive ONLY the production worker verification ticks — NO manual reconcile call!
        let t1 = t0 + Duration::from_millis(60);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t1,
            &mut ops,
        );
        let t2 = t1 + Duration::from_millis(30);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t2,
            &mut ops,
        );

        // DetachCompleted must have automatically restarted reconciliation and dispatched 9102!
        assert_eq!(
            ops.reconcile_calls, 2,
            "worker must automatically restart deferred Relative reconciliation on DetachCompleted"
        );
        assert!(!inner.dock_ownership.is_dock_protected(9101));
        assert!(ops.dispatched.iter().any(|(h, _)| *h == 9102));
        assert!(inner
            .dock_runtime
            .active_group_transactions
            .contains_key("anc_swap"));

        // Two more worker ticks settle 9102 and commit the replacement automatically.
        let t3 = t2 + Duration::from_millis(60);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t3,
            &mut ops,
        );
        let t4 = t3 + Duration::from_millis(30);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t4,
            &mut ops,
        );

        assert!(inner.dock_runtime.active_group_transactions.is_empty());
        assert_eq!(
            inner
                .dock_runtime
                .relative_bindings
                .get("comp_swap")
                .map(|b| b.hwnd),
            Some(9102)
        );
        assert!(inner.dock_runtime.pending_apply_slots.is_empty());
        assert!(inner.dock_runtime.pending_apply_anchors.is_empty());
        assert!(inner
            .dock_runtime
            .applied_dock_slots
            .contains_key("comp_swap"));
        assert!(inner
            .dock_runtime
            .applied_dock_anchors
            .contains_key("anc_swap"));
    }

    #[test]
    fn prod_reconcile_live_docks_settles_anchor_only_config_without_relative_slots() {
        use crate::core::config::{
            AppAnchorConfig, AppAnchorMode, AppConfig, DockAnchorTargetSpec, DockConfig,
            MakeRoomSplitPrecedence,
        };

        let mut cfg = AppConfig::default();
        cfg.dock = DockConfig {
            enabled: true,
            app_anchors: vec![AppAnchorConfig {
                id: "anc_only".into(),
                name: "AnchorOnly".into(),
                matcher: DockAnchorTargetSpec {
                    exe_path: "notepad.exe".into(),
                    ..Default::default()
                },
                mode: AppAnchorMode::Observe,
                split_precedence: MakeRoomSplitPrecedence::LeftRightFirst,
                min_target_width_px: 400,
                min_target_height_px: 300,
            }],
            slots: Vec::new(),
            ..DockConfig::default()
        };

        use std::sync::OnceLock;
        let mut inner = Inner::new(AppConfig::default());
        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let t0 = Instant::now();

        // Production command path: reconcile_live_docks_for_config -> reconcile_relative_groups_prod.
        crate::api::commands::reconcile_live_docks_for_config(
            &mut inner, &notifier, &shutdown, &cfg.dock, false, t0, true,
        );

        assert!(
            inner.dock_runtime.pending_apply_anchors.is_empty(),
            "anchor-only config with zero Relative slots must settle pending_apply_anchors"
        );
        assert!(
            inner
                .dock_runtime
                .applied_dock_anchors
                .contains_key("anc_only"),
            "anchor-only config must promote anc_only into applied_dock_anchors"
        );
    }

    #[test]
    fn worker_resume_promoted_move_verifies_identity_before_dispatch() {
        use crate::core::config::AppConfig;
        use crate::core::dock::{DockOwnerKey, MoveKind, ObservedWindowState, PendingMove};
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{IdentityVerification, OriginalWindowState, WindowIdentity};
        use std::collections::HashMap;

        struct ResumeVerifyOps {
            observed: HashMap<isize, ObservedWindowState>,
            id_results: HashMap<(isize, u32), IdentityVerification>,
            dispatched: Vec<(isize, u64)>,
        }

        impl DockWorkerOps for ResumeVerifyOps {
            fn observe(&self, hwnd: isize) -> Option<ObservedWindowState> {
                self.observed.get(&hwnd).copied()
            }
            fn verify_identity(&self, id: &WindowIdentity) -> IdentityVerification {
                self.id_results
                    .get(&(id.hwnd, id.pid))
                    .copied()
                    .unwrap_or(IdentityVerification::Match)
            }
            fn dispatch_move(
                &mut self,
                mv: &PendingMove,
                _original_state: Option<&OriginalWindowState>,
            ) {
                self.dispatched.push((mv.hwnd, mv.tx_id));
            }
            fn retry_move(
                &mut self,
                _hwnd: isize,
                _next_outer: Rect,
                _topmost: Option<bool>,
                _kind: MoveKind,
                _original_state: Option<&OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
        }

        let make_id = |hwnd: isize, pid: u32| WindowIdentity {
            hwnd,
            pid,
            process_creation_time: 100,
            exe_path_normalized: format!("app_{pid}.exe"),
            class_name: "TestWindow".into(),
        };

        let target1 = Rect {
            x: 0,
            y: 0,
            w: 300,
            h: 800,
        };
        let target2 = Rect {
            x: 100,
            y: 0,
            w: 300,
            h: 800,
        };

        use std::sync::OnceLock;
        use std::time::Duration;
        let mut inner = Inner::new(AppConfig::default());
        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _sse_rx) = broadcast::channel::<String>(16);
        let mut last_zones = Vec::new();
        let t0 = Instant::now();

        let mut ops = ResumeVerifyOps {
            observed: HashMap::new(),
            id_results: HashMap::new(),
            dispatched: Vec::new(),
        };

        // Case A (9201): promoted move identity is ConfirmedGoneOrReplaced -> must NOT dispatch, must release ownership.
        // Case B (9202): promoted move identity hits transient QueryFailure -> must NOT dispatch or discard;
        //                retained as awaiting_dispatch and automatically dispatches once Match returns.
        // Case C (9203): promoted move identity is Match -> MUST dispatch immediately.
        // Case D (9204): promoted move identity hits persistent QueryFailure -> never dispatches,
        //                cancels cleanly at deadline while preserving ownership.
        for &(hwnd, slot_id, promoted_verdict) in &[
            (
                9201_isize,
                "s_gone",
                IdentityVerification::ConfirmedGoneOrReplaced,
            ),
            (
                9202_isize,
                "s_qf_recover",
                IdentityVerification::QueryFailure,
            ),
            (9203_isize, "s_ok", IdentityVerification::Match),
            (
                9204_isize,
                "s_qf_expire",
                IdentityVerification::QueryFailure,
            ),
        ] {
            let ep1 = inner.dock_runtime.next_identity_epoch();
            let ep2 = inner.dock_runtime.next_identity_epoch();
            let id1 = make_id(hwnd, (hwnd * 10 + 1) as u32);
            let id2 = make_id(hwnd, (hwnd * 10 + 2) as u32);
            inner
                .dock_runtime
                .record_transaction_identity(hwnd, ep1, slot_id.into(), id1.clone());
            inner
                .dock_runtime
                .record_transaction_identity(hwnd, ep2, slot_id.into(), id2.clone());
            inner
                .dock_ownership
                .claim_tentative_owner(hwnd, DockOwnerKey::Slot(slot_id.into()))
                .unwrap();

            let tx1 = inner.dock_runtime.next_tx_id();
            let mut m1 = PendingMove::new(tx1, hwnd, target1, target1, target1, t0, 3);
            m1.identity_epoch = ep1;
            m1.expected_zoomed = Some(false);
            m1.expected_iconic = Some(false);
            let _ = inner.dock_runtime.queue.enqueue(m1);
            assert!(inner
                .dock_runtime
                .queue
                .suspend_active_for_verify(hwnd, tx1));

            let tx2 = inner.dock_runtime.next_tx_id();
            let mut m2 = PendingMove::new(tx2, hwnd, target1, target2, target2, t0, 3);
            m2.identity_epoch = ep2;
            m2.expected_zoomed = Some(false);
            m2.expected_iconic = Some(false);
            assert!(inner.dock_runtime.queue.enqueue(m2).is_none());

            ops.observed
                .insert(hwnd, ObservedWindowState::rect_only(target1));
            ops.id_results
                .insert((hwnd, id1.pid), IdentityVerification::Match);
            ops.id_results.insert((hwnd, id2.pid), promoted_verdict);
        }

        let t1 = t0 + Duration::from_millis(50);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t1,
            &mut ops,
        );

        // Case A: ConfirmedGoneOrReplaced -> NOT dispatched, queue cleared, ownership released.
        assert!(
            !ops.dispatched.iter().any(|(h, _)| *h == 9201),
            "ConfirmedGoneOrReplaced promoted move must NEVER dispatch"
        );
        assert!(inner.dock_runtime.queue.active(9201).is_none());
        assert!(!inner.dock_ownership.is_dock_protected(9201));

        // Case B: transient QueryFailure -> NOT dispatched, RETAINED as awaiting_dispatch, ownership preserved.
        assert!(
            !ops.dispatched.iter().any(|(h, _)| *h == 9202),
            "QueryFailure promoted move must NOT dispatch while identity query fails"
        );
        assert!(
            inner
                .dock_runtime
                .queue
                .active(9202)
                .is_some_and(|m| m.awaiting_dispatch),
            "transient QueryFailure must retain promoted move for bounded recovery"
        );
        assert!(inner.dock_ownership.is_dock_protected(9202));

        // Case C: Match -> dispatched immediately and active in queue.
        assert!(
            ops.dispatched.iter().any(|(h, _)| *h == 9203),
            "Match promoted move must dispatch"
        );
        assert!(inner
            .dock_runtime
            .queue
            .active(9203)
            .is_some_and(|m| !m.awaiting_dispatch));

        // Case D: persistent QueryFailure -> retained as awaiting_dispatch before deadline.
        assert!(!ops.dispatched.iter().any(|(h, _)| *h == 9204));
        assert!(inner
            .dock_runtime
            .queue
            .active(9204)
            .is_some_and(|m| m.awaiting_dispatch));

        // Now transient QueryFailure on 9202 clears -> Match on next bounded tick dispatches 9202!
        ops.id_results
            .insert((9202, (9202 * 10 + 2) as u32), IdentityVerification::Match);
        let t2 = t1 + Duration::from_millis(40);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t2,
            &mut ops,
        );
        assert!(
            ops.dispatched.iter().any(|(h, _)| *h == 9202),
            "recovered promoted move must automatically dispatch once Match returns"
        );
        assert!(inner
            .dock_runtime
            .queue
            .active(9202)
            .is_some_and(|m| !m.awaiting_dispatch));
        // Case D still un-dispatched before deadline.
        assert!(!ops.dispatched.iter().any(|(h, _)| *h == 9204));
        assert!(inner.dock_runtime.queue.active(9204).is_some());

        // Advance past bounded deadline -> Case D cancels cleanly without dispatching and preserves ownership.
        let t3 = t1 + Duration::from_millis(700);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t3,
            &mut ops,
        );
        assert!(
            !ops.dispatched.iter().any(|(h, _)| *h == 9204),
            "persistent QueryFailure promoted move must NEVER dispatch"
        );
        assert!(
            inner.dock_runtime.queue.active(9204).is_none(),
            "persistent QueryFailure awaiting_dispatch move must cancel cleanly at deadline"
        );
        assert!(inner.dock_ownership.is_dock_protected(9204));
    }

    #[test]
    fn worker_resume_settled_detach_runs_full_cleanup_and_restarts_deferred_replacement() {
        use crate::api::dock::coordinator::detach_relative_binding;
        use crate::api::dock::group_tx::{
            reconcile_relative_groups_for_config_with_native_gate, PreTxWindowState,
            ResolvedRelativeWindow,
        };
        use crate::api::dock::RelativeBinding;
        use crate::core::config::{
            AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, AppConfig, DockAnchorRef,
            DockAnchorTargetSpec, DockConfig, DockLength, DockOffset, DockPlacement,
            DockSlotConfig, DockTargetSpec, EdgeAlignment, EdgeRelation, EdgeSpan,
            MakeRoomSplitPrecedence, RelativeDestination, RelativeGeometry,
        };
        use crate::core::dock::{DockOwnerKey, DockSide, MonitorInfo, ObservedWindowState};
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{IdentityVerification, OriginalWindowState, WindowIdentity};
        use std::collections::HashMap;
        use std::sync::OnceLock;
        use std::time::Duration;

        let raw = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let monitors = vec![MonitorInfo {
            display_name: r"\\.\DISPLAY1".into(),
            monitor_rect: raw,
            work_area: raw,
            is_primary: true,
        }];
        let ident = |hwnd: isize| WindowIdentity {
            hwnd,
            pid: hwnd as u32,
            process_creation_time: 100,
            exe_path_normalized: format!("app_{hwnd}.exe"),
            class_name: "TestWindow".into(),
        };

        struct ResumeDetachOps {
            rects: HashMap<isize, Rect>,
            monitors: Vec<MonitorInfo>,
            raw: Rect,
            reconcile_calls: usize,
            dispatched: Vec<(isize, u64)>,
        }

        impl DockWorkerOps for ResumeDetachOps {
            fn observe(&self, hwnd: isize) -> Option<ObservedWindowState> {
                self.rects
                    .get(&hwnd)
                    .copied()
                    .map(ObservedWindowState::rect_only)
            }
            fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
                IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                mv: &crate::core::dock::PendingMove,
                _original_state: Option<&OriginalWindowState>,
            ) {
                self.dispatched.push((mv.hwnd, mv.tx_id));
                self.rects.insert(mv.hwnd, mv.desired_visible);
            }
            fn retry_move(
                &mut self,
                hwnd: isize,
                next_outer: Rect,
                _topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _original_state: Option<&OriginalWindowState>,
            ) {
                self.rects.insert(hwnd, next_outer);
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
            fn reconcile_relative_groups(
                &mut self,
                inner: &mut Inner,
                notifier: &NativeNotifier,
                shutdown: &ShutdownHandle,
                now: Instant,
            ) {
                if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
                    return;
                }
                self.reconcile_calls += 1;
                let next_dock = inner.matching_dock_config();
                let epoch = inner.dock_runtime.apply_epoch;
                let raw = self.raw;
                let moves = reconcile_relative_groups_for_config_with_native_gate(
                    &mut inner.dock_runtime,
                    &mut inner.dock_ownership,
                    &next_dock,
                    epoch,
                    &self.monitors,
                    Some(raw),
                    |_| {
                        Some(ResolvedRelativeWindow {
                            identity: WindowIdentity {
                                hwnd: 9300,
                                pid: 9300,
                                process_creation_time: 100,
                                exe_path_normalized: "app_9300.exe".into(),
                                class_name: "TestWindow".into(),
                            },
                            identity_epoch: 0,
                            current_rect: Rect {
                                x: 0,
                                y: 0,
                                w: 700,
                                h: 800,
                            },
                            pre_tx_state: PreTxWindowState::default(),
                            original_state: None,
                            origin_monitor: Some(r"\\.\DISPLAY1".into()),
                        })
                    },
                    |_| {
                        Some(ResolvedRelativeWindow {
                            identity: WindowIdentity {
                                hwnd: 9302,
                                pid: 9302,
                                process_creation_time: 100,
                                exe_path_normalized: "app_9302.exe".into(),
                                class_name: "TestWindow".into(),
                            },
                            identity_epoch: 0,
                            current_rect: Rect {
                                x: 1100,
                                y: 100,
                                w: 300,
                                h: 500,
                            },
                            pre_tx_state: PreTxWindowState::default(),
                            original_state: Some(OriginalWindowState::from_visible_rect(
                                Rect {
                                    x: 1100,
                                    y: 100,
                                    w: 300,
                                    h: 500,
                                },
                                false,
                                false,
                                false,
                            )),
                            origin_monitor: Some(r"\\.\DISPLAY1".into()),
                        })
                    },
                    |id| self.verify_identity(id),
                    |hw| {
                        let _ = notifier;
                        let _ = hw;
                        true
                    },
                    now,
                );
                for mv in moves {
                    let orig = if mv.kind.is_group_rollback() {
                        None
                    } else {
                        inner
                            .dock_runtime
                            .original_state(mv.hwnd, mv.identity_epoch)
                            .copied()
                    };
                    self.dispatch_move(&mv, orig.as_ref());
                }
            }
        }

        let mut inner = Inner::new(AppConfig::default());
        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _sse_rx) = broadcast::channel::<String>(16);
        let mut last_zones = Vec::new();
        let t0 = Instant::now();

        let old_orig = Rect {
            x: 60,
            y: 60,
            w: 320,
            h: 420,
        };
        let old_epoch = inner.dock_runtime.next_identity_epoch();
        inner.dock_runtime.capture_original_state_once(
            9301,
            old_epoch,
            OriginalWindowState::from_visible_rect(old_orig, false, false, false),
        );
        inner
            .dock_ownership
            .claim_tentative_owner(9301, DockOwnerKey::Slot("comp_res".into()))
            .unwrap();
        inner
            .dock_ownership
            .commit_owner(&DockOwnerKey::Slot("comp_res".into()));
        inner.dock_runtime.relative_bindings.insert(
            "comp_res".into(),
            RelativeBinding {
                owner_key: DockOwnerKey::Slot("comp_res".into()),
                hwnd: 9301,
                identity_epoch: old_epoch,
                identity: ident(9301),
            },
        );

        let dock_new = DockConfig {
            enabled: true,
            app_anchors: vec![AppAnchorConfig {
                id: "anc_res".into(),
                name: "Browser".into(),
                matcher: DockAnchorTargetSpec {
                    exe_path: "browser.exe".into(),
                    ..Default::default()
                },
                mode: AppAnchorMode::Observe,
                split_precedence: MakeRoomSplitPrecedence::LeftRightFirst,
                min_target_width_px: 400,
                min_target_height_px: 300,
            }],
            slots: vec![DockSlotConfig {
                id: "comp_res".into(),
                enabled: true,
                target: DockTargetSpec {
                    exe_path: "new_app.exe".into(),
                    ..Default::default()
                },
                placement: DockPlacement::Relative {
                    anchor: DockAnchorRef::App {
                        anchor_id: "anc_res".into(),
                    },
                    geometry: RelativeGeometry::Edge {
                        relation: EdgeRelation::Outside,
                        side: DockSide::Right,
                        thickness: DockLength::Px(300),
                        span: EdgeSpan::Stretch,
                        alignment: EdgeAlignment::Start,
                        along_offset: DockOffset::default(),
                        gap: DockLength::Px(0),
                    },
                    destination: RelativeDestination::AnchorMonitor,
                    min_width_px: 200,
                    min_height_px: 200,
                    hide_with_target: false,
                    on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
                },
                ..DockSlotConfig::default()
            }],
            ..DockConfig::default()
        };
        let _epoch = inner.begin_dock_apply_epoch(&dock_new);

        let detach_mv = detach_relative_binding(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            "comp_res",
            Rect {
                x: 700,
                y: 0,
                w: 300,
                h: 800,
            },
            0,
            |_| IdentityVerification::Match,
            t0,
        )
        .expect("old window 9301 must enqueue DetachRestore");

        // Suspend the in-flight DetachRestore while paused.
        assert!(inner
            .dock_runtime
            .queue
            .suspend_active_for_verify(9301, detach_mv.tx_id));

        let mut ops = ResumeDetachOps {
            rects: HashMap::from([(9301, detach_mv.desired_visible)]),
            monitors,
            raw,
            reconcile_calls: 0,
            dispatched: Vec::new(),
        };

        // Single resume tick: PriorSettled on suspended DetachRestore must run full detach
        // cleanup (release 9301 ownership, clear old relative_binding) AND auto-restart 9302!
        let t1 = t0 + Duration::from_millis(60);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t1,
            &mut ops,
        );

        assert!(
            !inner.dock_ownership.is_dock_protected(9301),
            "completed suspended DetachRestore must release old ownership"
        );
        assert_eq!(
            ops.reconcile_calls, 1,
            "completed suspended DetachRestore must auto-trigger relative reconciliation"
        );
        assert!(ops.dispatched.iter().any(|(h, _)| *h == 9302));

        // Two more ticks settle 9302 and commit the replacement automatically.
        let t2 = t1 + Duration::from_millis(60);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t2,
            &mut ops,
        );
        let t3 = t2 + Duration::from_millis(30);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t3,
            &mut ops,
        );

        assert!(inner.dock_runtime.active_group_transactions.is_empty());
        assert_eq!(
            inner
                .dock_runtime
                .relative_bindings
                .get("comp_res")
                .map(|b| b.hwnd),
            Some(9302)
        );
        assert!(inner.dock_runtime.pending_apply_slots.is_empty());
        assert!(inner.dock_runtime.pending_apply_anchors.is_empty());
    }

    #[test]
    fn worker_superseded_group_rollback_completion_auto_reconciles_newer_apply() {
        use crate::api::dock::group_tx::{
            reconcile_relative_groups_for_config_with_native_gate, PreTxWindowState,
            ResolvedRelativeWindow,
        };
        use crate::core::config::{
            AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, AppConfig, DockAnchorRef,
            DockAnchorTargetSpec, DockConfig, DockLength, DockOffset, DockPlacement,
            DockSlotConfig, DockTargetSpec, EdgeAlignment, EdgeRelation, EdgeSpan,
            MakeRoomSplitPrecedence, RelativeDestination, RelativeGeometry,
        };
        use crate::core::dock::{DockSide, MonitorInfo, ObservedWindowState};
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{IdentityVerification, OriginalWindowState, WindowIdentity};
        use std::collections::HashMap;
        use std::sync::OnceLock;
        use std::time::Duration;

        let raw = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let monitors = vec![MonitorInfo {
            display_name: r"\\.\DISPLAY1".into(),
            monitor_rect: raw,
            work_area: raw,
            is_primary: true,
        }];

        struct SupersedeOps {
            rects: HashMap<isize, Rect>,
            monitors: Vec<MonitorInfo>,
            raw: Rect,
            reconcile_calls: usize,
            dispatched: Vec<(isize, u64)>,
        }

        impl DockWorkerOps for SupersedeOps {
            fn observe(&self, hwnd: isize) -> Option<ObservedWindowState> {
                self.rects
                    .get(&hwnd)
                    .copied()
                    .map(ObservedWindowState::rect_only)
            }
            fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
                IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                mv: &crate::core::dock::PendingMove,
                _original_state: Option<&OriginalWindowState>,
            ) {
                self.dispatched.push((mv.hwnd, mv.tx_id));
                self.rects.insert(mv.hwnd, mv.desired_visible);
            }
            fn retry_move(
                &mut self,
                hwnd: isize,
                next_outer: Rect,
                _topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _original_state: Option<&OriginalWindowState>,
            ) {
                self.rects.insert(hwnd, next_outer);
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
            fn reconcile_relative_groups(
                &mut self,
                inner: &mut Inner,
                notifier: &NativeNotifier,
                shutdown: &ShutdownHandle,
                now: Instant,
            ) {
                if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
                    return;
                }
                self.reconcile_calls += 1;
                let next_dock = inner.matching_dock_config();
                let epoch = inner.dock_runtime.apply_epoch;
                let raw = self.raw;
                let moves = reconcile_relative_groups_for_config_with_native_gate(
                    &mut inner.dock_runtime,
                    &mut inner.dock_ownership,
                    &next_dock,
                    epoch,
                    &self.monitors,
                    Some(raw),
                    |_| {
                        Some(ResolvedRelativeWindow {
                            identity: WindowIdentity {
                                hwnd: 9400,
                                pid: 9400,
                                process_creation_time: 100,
                                exe_path_normalized: "browser.exe".into(),
                                class_name: "TestWindow".into(),
                            },
                            identity_epoch: 0,
                            current_rect: Rect {
                                x: 0,
                                y: 0,
                                w: 700,
                                h: 800,
                            },
                            pre_tx_state: PreTxWindowState::default(),
                            original_state: None,
                            origin_monitor: Some(r"\\.\DISPLAY1".into()),
                        })
                    },
                    |slot| {
                        let (hwnd, exe, rect) = if slot.target.exe_path == "app_v1.exe" {
                            (
                                9401_isize,
                                "app_v1.exe",
                                Rect {
                                    x: 1000,
                                    y: 50,
                                    w: 300,
                                    h: 500,
                                },
                            )
                        } else {
                            (
                                9402_isize,
                                "app_v2.exe",
                                Rect {
                                    x: 1200,
                                    y: 80,
                                    w: 320,
                                    h: 520,
                                },
                            )
                        };
                        Some(ResolvedRelativeWindow {
                            identity: WindowIdentity {
                                hwnd,
                                pid: hwnd as u32,
                                process_creation_time: 100,
                                exe_path_normalized: exe.into(),
                                class_name: "TestWindow".into(),
                            },
                            identity_epoch: 0,
                            current_rect: rect,
                            pre_tx_state: PreTxWindowState::default(),
                            original_state: Some(OriginalWindowState::from_visible_rect(
                                rect, false, false, false,
                            )),
                            origin_monitor: Some(r"\\.\DISPLAY1".into()),
                        })
                    },
                    |id| self.verify_identity(id),
                    |hw| {
                        let _ = notifier;
                        let _ = hw;
                        true
                    },
                    now,
                );
                for mv in moves {
                    let orig = if mv.kind.is_group_rollback() {
                        None
                    } else {
                        inner
                            .dock_runtime
                            .original_state(mv.hwnd, mv.identity_epoch)
                            .copied()
                    };
                    self.dispatch_move(&mv, orig.as_ref());
                }
            }
        }

        let make_dock = |exe: &str, thickness: i32| DockConfig {
            enabled: true,
            app_anchors: vec![AppAnchorConfig {
                id: "anc_sup".into(),
                name: "Browser".into(),
                matcher: DockAnchorTargetSpec {
                    exe_path: "browser.exe".into(),
                    ..Default::default()
                },
                mode: AppAnchorMode::Observe,
                split_precedence: MakeRoomSplitPrecedence::LeftRightFirst,
                min_target_width_px: 400,
                min_target_height_px: 300,
            }],
            slots: vec![DockSlotConfig {
                id: "comp_sup".into(),
                enabled: true,
                target: DockTargetSpec {
                    exe_path: exe.into(),
                    ..Default::default()
                },
                placement: DockPlacement::Relative {
                    anchor: DockAnchorRef::App {
                        anchor_id: "anc_sup".into(),
                    },
                    geometry: RelativeGeometry::Edge {
                        relation: EdgeRelation::Outside,
                        side: DockSide::Right,
                        thickness: DockLength::Px(thickness),
                        span: EdgeSpan::Stretch,
                        alignment: EdgeAlignment::Start,
                        along_offset: DockOffset::default(),
                        gap: DockLength::Px(0),
                    },
                    destination: RelativeDestination::AnchorMonitor,
                    min_width_px: 200,
                    min_height_px: 200,
                    hide_with_target: false,
                    on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
                },
                ..DockSlotConfig::default()
            }],
            ..DockConfig::default()
        };

        let mut inner = Inner::new(AppConfig::default());
        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _sse_rx) = broadcast::channel::<String>(16);
        let mut last_zones = Vec::new();
        let t0 = Instant::now();

        let mut ops = SupersedeOps {
            rects: HashMap::new(),
            monitors,
            raw,
            reconcile_calls: 0,
            dispatched: Vec::new(),
        };

        // Apply #1: starts group tx moving 9401 (in-flight).
        let dock_v1 = make_dock("app_v1.exe", 300);
        let _ep1 = inner.begin_dock_apply_epoch(&dock_v1);
        ops.reconcile_relative_groups(&mut inner, &notifier, &shutdown, t0);
        assert_eq!(ops.reconcile_calls, 1);
        assert!(ops.dispatched.iter().any(|(h, _)| *h == 9401));
        assert!(inner
            .dock_runtime
            .active_group_transactions
            .contains_key("anc_sup"));

        // Apply #2 supersedes Apply #1 while 9401 is still in-flight!
        let dock_v2 = make_dock("app_v2.exe", 360);
        let _ep2 = inner.begin_dock_apply_epoch(&dock_v2);

        // Drive ONLY production worker ticks — NO manual reconcile_relative_groups call!
        // Ticks 1-2: 9401's forward move settles -> detects stale apply_epoch -> dispatches GroupRollback.
        let t1 = t0 + Duration::from_millis(60);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t1,
            &mut ops,
        );
        let t2 = t1 + Duration::from_millis(30);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t2,
            &mut ops,
        );
        assert!(
            inner
                .dock_runtime
                .queue
                .active(9401)
                .is_some_and(|m| m.kind.is_group_rollback()),
            "superseded Apply #1 must dispatch GroupRollback for 9401"
        );
        assert_eq!(
            ops.reconcile_calls, 1,
            "newer Apply #2 must not start before superseded rollback completes"
        );

        // Ticks 3-4: 9401's GroupRollback settles -> superseded group tx finishes ->
        // worker MUST automatically reconcile Apply #2 and dispatch 9402!
        let t3 = t2 + Duration::from_millis(60);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t3,
            &mut ops,
        );
        let t4 = t3 + Duration::from_millis(30);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t4,
            &mut ops,
        );

        assert_eq!(
            ops.reconcile_calls, 2,
            "superseded group rollback completion must automatically trigger reconciliation of Apply #2"
        );
        assert!(!inner.dock_ownership.is_dock_protected(9401));
        assert!(ops.dispatched.iter().any(|(h, _)| *h == 9402));

        // Ticks 5-6: 9402 settles and commits Apply #2 cleanly!
        let t5 = t4 + Duration::from_millis(60);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t5,
            &mut ops,
        );
        let t6 = t5 + Duration::from_millis(30);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t6,
            &mut ops,
        );

        assert!(inner.dock_runtime.active_group_transactions.is_empty());
        assert_eq!(
            inner
                .dock_runtime
                .relative_bindings
                .get("comp_sup")
                .map(|b| b.hwnd),
            Some(9402)
        );
        assert!(inner.dock_runtime.pending_apply_slots.is_empty());
        assert!(inner.dock_runtime.pending_apply_anchors.is_empty());
        assert!(inner
            .dock_runtime
            .applied_dock_slots
            .contains_key("comp_sup"));
        assert!(inner
            .dock_runtime
            .applied_dock_anchors
            .contains_key("anc_sup"));
    }

    #[test]
    fn worker_resumed_screen_edge_apply_promotes_slot_and_clears_exclusion() {
        use crate::api::dock::coordinator::attach_slot;
        use crate::api::dock::{DockSlotStatus, ManagedSlotRuntime};
        use crate::core::config::{
            AppConfig, DockConfig, DockPlacement, DockSlotConfig, DockTargetSpec,
        };
        use crate::core::dock::{DockSide, ObservedWindowState, QuarantinedExclusion};
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{IdentityVerification, OriginalWindowState, WindowIdentity};
        use std::collections::HashMap;
        use std::sync::OnceLock;
        use std::time::Duration;

        struct ScreenEdgeResumeOps {
            rects: HashMap<isize, Rect>,
        }

        impl DockWorkerOps for ScreenEdgeResumeOps {
            fn observe(&self, hwnd: isize) -> Option<ObservedWindowState> {
                self.rects
                    .get(&hwnd)
                    .copied()
                    .map(ObservedWindowState::rect_only)
            }
            fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
                IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                _mv: &crate::core::dock::PendingMove,
                _orig: Option<&OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _hwnd: isize,
                _next_outer: Rect,
                _expected_topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _orig: Option<&OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
        }

        let dock_cfg = DockConfig {
            enabled: true,
            slots: vec![DockSlotConfig {
                id: "se_resume".into(),
                enabled: true,
                target: DockTargetSpec {
                    exe_path: "notes.exe".into(),
                    ..Default::default()
                },
                placement: DockPlacement::ScreenEdge,
                side: DockSide::Right,
                size_value: 320.0,
                reserve_space: true,
                ..DockSlotConfig::default()
            }],
            ..DockConfig::default()
        };

        let mut inner = Inner::new(AppConfig::default());
        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _sse_rx) = broadcast::channel::<String>(16);
        let mut last_zones = Vec::new();
        let t0 = Instant::now();

        let ep = inner.begin_dock_apply_epoch(&dock_cfg);
        assert!(inner
            .dock_runtime
            .pending_apply_slots
            .contains_key("se_resume"));
        assert!(!inner
            .dock_runtime
            .applied_dock_slots
            .contains_key("se_resume"));

        let hwnd = 9501_isize;
        let id = WindowIdentity {
            hwnd,
            pid: 9501,
            process_creation_time: 100,
            exe_path_normalized: "notes.exe".into(),
            class_name: "TestWindow".into(),
        };
        let origin = Rect {
            x: 100,
            y: 100,
            w: 600,
            h: 500,
        };
        let target = Rect {
            x: 1600,
            y: 0,
            w: 320,
            h: 1080,
        };
        let orig = OriginalWindowState::from_visible_rect(origin, false, false, false);
        inner.dock_runtime.slots.insert(
            "se_resume".into(),
            ManagedSlotRuntime::new("se_resume", DockSide::Right, true),
        );
        let mv = attach_slot(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            "se_resume",
            id,
            orig,
            target,
            target,
            None,
            t0,
        )
        .expect("attach ScreenEdge slot")
        .expect("move active");
        if let Some(active) = inner.dock_runtime.queue.active_mut(hwnd) {
            active.apply_epoch = ep;
        }
        inner
            .dock_runtime
            .update_pending_apply_tx_for_epoch("se_resume", ep, mv.tx_id);
        inner.dock_runtime.occupied_exclusions.insert(
            "se_resume".into(),
            QuarantinedExclusion {
                slot_id: "se_resume".into(),
                side: DockSide::Right,
                extent_px: 320,
            },
        );
        assert!(inner
            .dock_runtime
            .queue
            .suspend_active_for_verify(hwnd, mv.tx_id));

        let mut ops = ScreenEdgeResumeOps {
            rects: HashMap::from([(hwnd, target)]),
        };
        let t1 = t0 + Duration::from_millis(60);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t1,
            &mut ops,
        );

        let slot = inner
            .dock_runtime
            .slots
            .get("se_resume")
            .expect("slot exists");
        assert_eq!(slot.status, DockSlotStatus::Attached);
        assert_eq!(slot.last_landed_rect, Some(target));
        assert!(
            !inner
                .dock_runtime
                .occupied_exclusions
                .contains_key("se_resume"),
            "verified resumed ScreenEdge settlement must clear prior occupied exclusion"
        );
        assert!(
            inner.dock_runtime.pending_apply_slots.is_empty(),
            "resumed ScreenEdge settlement must settle pending_apply_slots"
        );
        assert!(
            inner
                .dock_runtime
                .applied_dock_slots
                .contains_key("se_resume"),
            "resumed ScreenEdge settlement must promote slot into applied_dock_slots"
        );
    }

    #[test]
    fn worker_resumed_destroyed_window_runs_full_coordinator_cleanup() {
        use crate::api::dock::coordinator::attach_slot;
        use crate::api::dock::{DockSlotStatus, ManagedSlotRuntime};
        use crate::core::config::AppConfig;
        use crate::core::dock::{
            DockSide, ObservedWindowState, QuarantinedExclusion, SlotDockReservation,
        };
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{IdentityVerification, OriginalWindowState, WindowIdentity};
        use std::sync::OnceLock;
        use std::time::Duration;

        struct GoneResumeOps;

        impl DockWorkerOps for GoneResumeOps {
            fn observe(&self, _hwnd: isize) -> Option<ObservedWindowState> {
                None
            }
            fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
                IdentityVerification::ConfirmedGoneOrReplaced
            }
            fn dispatch_move(
                &mut self,
                _mv: &crate::core::dock::PendingMove,
                _orig: Option<&OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _hwnd: isize,
                _next_outer: Rect,
                _expected_topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _orig: Option<&OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
        }

        let mut inner = Inner::new(AppConfig::default());
        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _sse_rx) = broadcast::channel::<String>(16);
        let mut last_zones = Vec::new();
        let t0 = Instant::now();

        let hwnd = 9601_isize;
        let id = WindowIdentity {
            hwnd,
            pid: 9601,
            process_creation_time: 100,
            exe_path_normalized: "gone.exe".into(),
            class_name: "TestWindow".into(),
        };
        let origin = Rect {
            x: 100,
            y: 100,
            w: 600,
            h: 500,
        };
        let target = Rect {
            x: 1600,
            y: 0,
            w: 320,
            h: 1080,
        };
        let orig = OriginalWindowState::from_visible_rect(origin, false, false, false);
        inner.dock_runtime.slots.insert(
            "se_gone".into(),
            ManagedSlotRuntime::new("se_gone", DockSide::Right, true),
        );
        let mv = attach_slot(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            "se_gone",
            id,
            orig,
            target,
            target,
            None,
            t0,
        )
        .expect("attach ScreenEdge slot")
        .expect("move active");
        let epoch = inner
            .dock_runtime
            .slots
            .get("se_gone")
            .expect("slot exists")
            .identity_epoch;
        inner
            .dock_runtime
            .committed_reservations
            .push(SlotDockReservation {
                slot_id: "se_gone".into(),
                side: DockSide::Right,
                extent_px: 320,
                gap_px: 0,
            });
        inner.dock_runtime.occupied_exclusions.insert(
            "se_gone".into(),
            QuarantinedExclusion {
                slot_id: "se_gone".into(),
                side: DockSide::Right,
                extent_px: 320,
            },
        );
        assert!(inner
            .dock_runtime
            .queue
            .suspend_active_for_verify(hwnd, mv.tx_id));

        let mut ops = GoneResumeOps;
        let t1 = t0 + Duration::from_millis(60);
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t1,
            &mut ops,
        );

        let slot = inner
            .dock_runtime
            .slots
            .get("se_gone")
            .expect("slot exists");
        assert_eq!(slot.status, DockSlotStatus::Watching);
        assert!(slot.attached_identity.is_none());
        assert!(slot.bound_target.is_none());
        assert!(slot.last_landed_rect.is_none());
        assert!(!inner
            .dock_runtime
            .occupied_exclusions
            .contains_key("se_gone"));
        assert!(inner
            .dock_runtime
            .committed_reservations
            .iter()
            .all(|r| r.slot_id != "se_gone"));
        assert!(inner.dock_runtime.original_state(hwnd, epoch).is_none());
        assert!(!inner
            .dock_runtime
            .transaction_identities
            .contains_key(&(hwnd, epoch)));
        assert!(!inner.dock_ownership.is_dock_protected(hwnd));
    }

    #[test]
    fn worker_resumed_relative_group_waits_for_full_commit_and_rolls_back_on_identity_loss() {
        use crate::api::dock::group_tx::{
            reconcile_relative_groups_for_config_with_native_gate, PreTxWindowState,
            ResolvedRelativeWindow,
        };
        use crate::core::config::{
            AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, AppConfig, DockAnchorRef,
            DockAnchorTargetSpec, DockConfig, DockLength, DockOffset, DockPlacement,
            DockSlotConfig, DockTargetSpec, EdgeAlignment, EdgeRelation, EdgeSpan,
            MakeRoomSplitPrecedence, RelativeDestination, RelativeGeometry,
        };
        use crate::core::dock::{DockSide, MonitorInfo, ObservedWindowState};
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{IdentityVerification, OriginalWindowState, WindowIdentity};
        use std::collections::{HashMap, HashSet};
        use std::sync::OnceLock;
        use std::time::Duration;

        struct RelResumeOps {
            rects: HashMap<isize, Rect>,
            gone: HashSet<isize>,
            monitors: Vec<MonitorInfo>,
            raw: Rect,
            dispatched: Vec<(isize, crate::core::dock::MoveKind)>,
        }

        impl DockWorkerOps for RelResumeOps {
            fn observe(&self, hwnd: isize) -> Option<ObservedWindowState> {
                if self.gone.contains(&hwnd) {
                    return None;
                }
                self.rects
                    .get(&hwnd)
                    .copied()
                    .map(ObservedWindowState::rect_only)
            }
            fn verify_identity(&self, id: &WindowIdentity) -> IdentityVerification {
                if self.gone.contains(&id.hwnd) {
                    IdentityVerification::ConfirmedGoneOrReplaced
                } else {
                    IdentityVerification::Match
                }
            }
            fn dispatch_move(
                &mut self,
                mv: &crate::core::dock::PendingMove,
                _orig: Option<&OriginalWindowState>,
            ) {
                self.dispatched.push((mv.hwnd, mv.kind));
                self.rects.insert(mv.hwnd, mv.desired_visible);
            }
            fn retry_move(
                &mut self,
                hwnd: isize,
                next_outer: Rect,
                _expected_topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _orig: Option<&OriginalWindowState>,
            ) {
                self.rects.insert(hwnd, next_outer);
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
            fn reconcile_relative_groups(
                &mut self,
                inner: &mut Inner,
                _notifier: &NativeNotifier,
                shutdown: &ShutdownHandle,
                now: Instant,
            ) {
                if shutdown.is_shutting_down() || inner.dock_runtime.is_shutting_down() {
                    return;
                }
                let match_cfg = inner.matching_dock_config();
                let epoch = inner.dock_runtime.apply_epoch;
                let raw = self.raw;
                let moves = reconcile_relative_groups_for_config_with_native_gate(
                    &mut inner.dock_runtime,
                    &mut inner.dock_ownership,
                    &match_cfg,
                    epoch,
                    &self.monitors,
                    Some(raw),
                    |_anchor| {
                        Some(ResolvedRelativeWindow {
                            identity: WindowIdentity {
                                hwnd: 9700,
                                pid: 9700,
                                process_creation_time: 100,
                                exe_path_normalized: "browser.exe".into(),
                                class_name: "TestWindow".into(),
                            },
                            identity_epoch: 0,
                            current_rect: Rect {
                                x: 0,
                                y: 0,
                                w: 900,
                                h: 800,
                            },
                            pre_tx_state: PreTxWindowState::default(),
                            original_state: None,
                            origin_monitor: Some(r"\\.\DISPLAY1".into()),
                        })
                    },
                    |slot| {
                        let (hwnd, exe, rect) = if slot.id == "comp_a" {
                            (
                                9701_isize,
                                "comp_a.exe",
                                Rect {
                                    x: 1000,
                                    y: 40,
                                    w: 300,
                                    h: 500,
                                },
                            )
                        } else {
                            (
                                9702_isize,
                                "comp_b.exe",
                                Rect {
                                    x: 1350,
                                    y: 40,
                                    w: 300,
                                    h: 500,
                                },
                            )
                        };
                        Some(ResolvedRelativeWindow {
                            identity: WindowIdentity {
                                hwnd,
                                pid: hwnd as u32,
                                process_creation_time: 100,
                                exe_path_normalized: exe.into(),
                                class_name: "TestWindow".into(),
                            },
                            identity_epoch: 0,
                            current_rect: rect,
                            pre_tx_state: PreTxWindowState::default(),
                            original_state: Some(OriginalWindowState::from_visible_rect(
                                rect, false, false, false,
                            )),
                            origin_monitor: Some(r"\\.\DISPLAY1".into()),
                        })
                    },
                    |id| self.verify_identity(id),
                    |_hw| true,
                    now,
                );
                for mv in moves {
                    let orig = if mv.kind.is_group_rollback() {
                        None
                    } else {
                        inner
                            .dock_runtime
                            .original_state(mv.hwnd, mv.identity_epoch)
                            .copied()
                    };
                    self.dispatch_move(&mv, orig.as_ref());
                }
            }
        }

        let raw = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        };
        let monitors = vec![MonitorInfo {
            display_name: r"\\.\DISPLAY1".into(),
            monitor_rect: raw,
            work_area: raw,
            is_primary: true,
        }];
        let dock_cfg = DockConfig {
            enabled: true,
            app_anchors: vec![AppAnchorConfig {
                id: "anc_rel_res".into(),
                name: "Browser".into(),
                matcher: DockAnchorTargetSpec {
                    exe_path: "browser.exe".into(),
                    ..Default::default()
                },
                mode: AppAnchorMode::Observe,
                split_precedence: MakeRoomSplitPrecedence::LeftRightFirst,
                min_target_width_px: 400,
                min_target_height_px: 300,
            }],
            slots: vec![
                DockSlotConfig {
                    id: "comp_a".into(),
                    enabled: true,
                    target: DockTargetSpec {
                        exe_path: "comp_a.exe".into(),
                        ..Default::default()
                    },
                    placement: DockPlacement::Relative {
                        anchor: DockAnchorRef::App {
                            anchor_id: "anc_rel_res".into(),
                        },
                        geometry: RelativeGeometry::Edge {
                            relation: EdgeRelation::Outside,
                            side: DockSide::Right,
                            thickness: DockLength::Px(300),
                            span: EdgeSpan::Stretch,
                            alignment: EdgeAlignment::Start,
                            along_offset: DockOffset::default(),
                            gap: DockLength::Px(0),
                        },
                        destination: RelativeDestination::AnchorMonitor,
                        min_width_px: 200,
                        min_height_px: 200,
                        hide_with_target: false,
                        on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
                    },
                    ..DockSlotConfig::default()
                },
                DockSlotConfig {
                    id: "comp_b".into(),
                    enabled: true,
                    target: DockTargetSpec {
                        exe_path: "comp_b.exe".into(),
                        ..Default::default()
                    },
                    placement: DockPlacement::Relative {
                        anchor: DockAnchorRef::App {
                            anchor_id: "anc_rel_res".into(),
                        },
                        geometry: RelativeGeometry::Edge {
                            relation: EdgeRelation::Outside,
                            side: DockSide::Bottom,
                            thickness: DockLength::Px(240),
                            span: EdgeSpan::Stretch,
                            alignment: EdgeAlignment::Start,
                            along_offset: DockOffset::default(),
                            gap: DockLength::Px(0),
                        },
                        destination: RelativeDestination::AnchorMonitor,
                        min_width_px: 200,
                        min_height_px: 200,
                        hide_with_target: false,
                        on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
                    },
                    ..DockSlotConfig::default()
                },
            ],
            ..DockConfig::default()
        };

        // Scenario A: partial resumed settlement must NOT promote comp_a early;
        // both members commit atomically once comp_b also settles.
        {
            let mut inner = Inner::new(AppConfig::default());
            let queue = Arc::new(NativeQueue::new());
            let hwnd_lock = Arc::new(OnceLock::new());
            let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
            let shutdown = ShutdownHandle::new(
                queue,
                SharedEvent::new_test(),
                hwnd_lock,
                tokio::sync::watch::Sender::new(false),
            );
            let (sse_tx, _sse_rx) = broadcast::channel::<String>(16);
            let mut last_zones = Vec::new();
            let t0 = Instant::now();
            let mut ops = RelResumeOps {
                rects: HashMap::new(),
                gone: HashSet::new(),
                monitors: monitors.clone(),
                raw,
                dispatched: Vec::new(),
            };

            let _ep = inner.begin_dock_apply_epoch(&dock_cfg);
            ops.reconcile_relative_groups(&mut inner, &notifier, &shutdown, t0);
            let mv_a = inner
                .dock_runtime
                .queue
                .active(9701)
                .cloned()
                .expect("comp_a active");
            let mv_b = inner
                .dock_runtime
                .queue
                .active(9702)
                .cloned()
                .expect("comp_b active");
            assert!(inner
                .dock_runtime
                .queue
                .suspend_active_for_verify(9701, mv_a.tx_id));
            assert!(inner
                .dock_runtime
                .queue
                .suspend_active_for_verify(9702, mv_b.tx_id));

            // 9701 is already at target (PriorSettled); 9702 is still at origin (ExtendedObservation).
            ops.rects.insert(9701, mv_a.desired_visible);
            ops.rects.insert(
                9702,
                Rect {
                    x: 1350,
                    y: 40,
                    w: 300,
                    h: 500,
                },
            );

            let t1 = t0 + Duration::from_millis(60);
            run_dock_verification_tick_with(
                &mut inner,
                &notifier,
                &shutdown,
                &sse_tx,
                &mut last_zones,
                t1,
                &mut ops,
            );
            assert!(
                inner
                    .dock_runtime
                    .active_group_transactions
                    .contains_key("anc_rel_res"),
                "group transaction must stay active until comp_b also settles"
            );
            assert!(
                !inner.dock_runtime.applied_dock_slots.contains_key("comp_a"),
                "resumed Relative companion must NOT be promoted before atomic group commit"
            );
            assert!(inner
                .dock_runtime
                .pending_apply_slots
                .contains_key("comp_a"));

            // Now 9702 reaches its target and settles over two verification ticks.
            ops.rects.insert(9702, mv_b.desired_visible);
            let t2 = t1 + Duration::from_millis(60);
            run_dock_verification_tick_with(
                &mut inner,
                &notifier,
                &shutdown,
                &sse_tx,
                &mut last_zones,
                t2,
                &mut ops,
            );
            let t3 = t2 + Duration::from_millis(30);
            run_dock_verification_tick_with(
                &mut inner,
                &notifier,
                &shutdown,
                &sse_tx,
                &mut last_zones,
                t3,
                &mut ops,
            );
            assert!(inner.dock_runtime.active_group_transactions.is_empty());
            assert!(inner.dock_runtime.applied_dock_slots.contains_key("comp_a"));
            assert!(inner.dock_runtime.applied_dock_slots.contains_key("comp_b"));
            assert!(inner
                .dock_runtime
                .applied_dock_anchors
                .contains_key("anc_rel_res"));
            assert!(inner.dock_runtime.pending_apply_slots.is_empty());
            assert!(inner.dock_runtime.pending_apply_anchors.is_empty());
        }

        // Scenario B: one suspended Relative group member is destroyed while suspended ->
        // coordinator cleanup runs for the gone HWND and the surviving sibling rolls back.
        {
            let mut inner = Inner::new(AppConfig::default());
            let queue = Arc::new(NativeQueue::new());
            let hwnd_lock = Arc::new(OnceLock::new());
            let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
            let shutdown = ShutdownHandle::new(
                queue,
                SharedEvent::new_test(),
                hwnd_lock,
                tokio::sync::watch::Sender::new(false),
            );
            let (sse_tx, _sse_rx) = broadcast::channel::<String>(16);
            let mut last_zones = Vec::new();
            let t0 = Instant::now();
            let mut ops = RelResumeOps {
                rects: HashMap::new(),
                gone: HashSet::new(),
                monitors,
                raw,
                dispatched: Vec::new(),
            };

            let _ep = inner.begin_dock_apply_epoch(&dock_cfg);
            ops.reconcile_relative_groups(&mut inner, &notifier, &shutdown, t0);
            let mv_a = inner
                .dock_runtime
                .queue
                .active(9701)
                .cloned()
                .expect("comp_a active");
            let mv_b = inner
                .dock_runtime
                .queue
                .active(9702)
                .cloned()
                .expect("comp_b active");
            assert!(inner
                .dock_runtime
                .queue
                .suspend_active_for_verify(9701, mv_a.tx_id));
            assert!(inner
                .dock_runtime
                .queue
                .suspend_active_for_verify(9702, mv_b.tx_id));

            // 9701 is destroyed while suspended; 9702 landed at target.
            ops.gone.insert(9701);
            ops.rects.insert(9702, mv_b.desired_visible);

            let t1 = t0 + Duration::from_millis(60);
            run_dock_verification_tick_with(
                &mut inner,
                &notifier,
                &shutdown,
                &sse_tx,
                &mut last_zones,
                t1,
                &mut ops,
            );
            assert!(inner
                .dock_runtime
                .original_state(9701, mv_a.identity_epoch)
                .is_none());
            assert!(!inner
                .dock_runtime
                .transaction_identities
                .contains_key(&(9701, mv_a.identity_epoch)));
            assert!(!inner.dock_ownership.is_dock_protected(9701));
            assert!(
                ops.dispatched
                    .iter()
                    .any(|(h, k)| *h == 9702 && k.is_group_rollback()),
                "surviving Relative sibling must receive GroupRollback when suspended peer is destroyed"
            );
            assert!(
                inner.dock_runtime.applied_dock_slots.is_empty(),
                "failed Relative group must not promote Apply"
            );
        }
    }

    #[test]
    fn m3a_ind_audit_p1_relative_startup_and_reattach_policy_parity() {
        use crate::api::dock::group_tx::{
            reconcile_relative_groups_for_config, PreTxWindowState, ResolvedRelativeWindow,
        };
        use crate::core::config::{
            DockAnchorRef, DockLength, DockPlacement, DockSlotConfig, EdgeAlignment, EdgeRelation,
            EdgeSpan, MonitorSelector, RelativeDestination, RelativeGeometry,
        };
        use crate::core::dock::{DockSide, MonitorInfo};
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{IdentityVerification, WindowIdentity};
        use std::collections::HashSet;
        use std::sync::OnceLock;

        struct RelStartupOps {
            monitors: Vec<MonitorInfo>,
            raw: Rect,
            reconcile_calls: usize,
            launched_slots: Vec<String>,
            running_slots: HashSet<String>,
        }

        impl DockWorkerOps for RelStartupOps {
            fn observe(&self, _hwnd: isize) -> Option<crate::core::dock::ObservedWindowState> {
                None
            }

            fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
                IdentityVerification::Match
            }

            fn dispatch_move(
                &mut self,
                _mv: &crate::core::dock::PendingMove,
                _original_state: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }

            fn retry_move(
                &mut self,
                _hwnd: isize,
                _next_outer: Rect,
                _expected_topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _original_state: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }

            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }

            fn scan_startup_slot(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _shutdown: &ShutdownHandle,
                slot_id: &str,
                _now: Instant,
            ) -> super::super::commands::DockScanSlotOutcome {
                if self.running_slots.contains(slot_id) {
                    super::super::commands::DockScanSlotOutcome::ExistingBlocked
                } else {
                    super::super::commands::DockScanSlotOutcome::NoMatch
                }
            }

            fn launch_dock_slot(&mut self, slot: &DockSlotConfig) -> Result<(), String> {
                self.launched_slots.push(slot.id.clone());
                self.running_slots.insert(slot.id.clone());
                Ok(())
            }

            fn reconcile_relative_groups(
                &mut self,
                inner: &mut Inner,
                _notifier: &NativeNotifier,
                _shutdown: &ShutdownHandle,
                now: Instant,
            ) {
                self.reconcile_calls += 1;
                let cfg = inner.applied_dock_config();
                let running = self.running_slots.clone();
                let _ = reconcile_relative_groups_for_config(
                    &mut inner.dock_runtime,
                    &mut inner.dock_ownership,
                    &cfg,
                    0,
                    &self.monitors,
                    Some(self.raw),
                    |_| None,
                    |slot| {
                        if !running.contains(&slot.id) {
                            return None;
                        }
                        let hwnd = match slot.id.as_str() {
                            "rel-attach" => 9801,
                            "rel-launch" => 9802,
                            "rel-manual" => 9803,
                            _ => return None,
                        };
                        Some(ResolvedRelativeWindow {
                            identity: WindowIdentity {
                                hwnd,
                                pid: hwnd as u32,
                                process_creation_time: 100,
                                exe_path_normalized: format!(r"c:\apps\{}.exe", slot.id),
                                class_name: "RelWnd".into(),
                            },
                            identity_epoch: 0,
                            current_rect: Rect {
                                x: 100,
                                y: 100,
                                w: 300,
                                h: 400,
                            },
                            pre_tx_state: PreTxWindowState::default(),
                            original_state: None,
                            origin_monitor: Some(r"\\.\DISPLAY1".into()),
                        })
                    },
                    |_| IdentityVerification::Match,
                    now,
                );
            }
        }

        let make_rel =
            |id: &str, side: DockSide, auto_attach: bool, auto_launch: bool| DockSlotConfig {
                id: id.into(),
                enabled: true,
                auto_attach_on_startup: auto_attach,
                auto_launch_on_startup: auto_launch,
                auto_reattach: false,
                placement: DockPlacement::Relative {
                    anchor: DockAnchorRef::Monitor {
                        selector: MonitorSelector::Primary,
                    },
                    geometry: RelativeGeometry::Edge {
                        side,
                        relation: EdgeRelation::Inside,
                        thickness: DockLength::Px(260),
                        span: EdgeSpan::Stretch,
                        alignment: EdgeAlignment::Start,
                        along_offset: Default::default(),
                        gap: DockLength::Px(0),
                    },
                    destination: RelativeDestination::default(),
                    on_anchor_maximize: Default::default(),
                    hide_with_target: Default::default(),
                    min_width_px: 100,
                    min_height_px: 100,
                },
                ..DockSlotConfig::default()
            };

        let mut cfg = default_config();
        cfg.dock.enabled = true;
        cfg.dock
            .slots
            .push(make_rel("rel-attach", DockSide::Left, true, false));
        cfg.dock
            .slots
            .push(make_rel("rel-launch", DockSide::Right, false, true));
        cfg.dock
            .slots
            .push(make_rel("rel-manual", DockSide::Top, false, false));

        let mut inner = Inner::new(cfg.clone());
        inner.dock_runtime.applied_dock_global.enabled = true;
        for s in &cfg.dock.slots {
            inner
                .dock_runtime
                .applied_dock_slots
                .insert(s.id.clone(), s.clone());
        }

        let raw = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        let monitors = vec![MonitorInfo {
            display_name: r"\\.\DISPLAY1".into(),
            monitor_rect: raw,
            work_area: raw,
            is_primary: true,
        }];
        let mut running = HashSet::new();
        running.insert("rel-attach".into());
        running.insert("rel-manual".into());
        let mut ops = RelStartupOps {
            monitors,
            raw,
            reconcile_calls: 0,
            launched_slots: Vec::new(),
            running_slots: running,
        };
        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = NativeNotifier::new(queue.clone(), hwnd_lock.clone());
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let t0 = Instant::now();

        initialize_dock_startup_with(&mut inner, &notifier, &shutdown, t0, &mut ops);

        assert_eq!(
            ops.launched_slots,
            vec!["rel-launch".to_string()],
            "only unbound auto_launch_on_startup Relative slot should be launched"
        );
        assert!(
            ops.reconcile_calls >= 2,
            "startup should reconcile Relative slots before and immediately after launch"
        );
        assert!(
            inner
                .dock_runtime
                .slots
                .get("rel-launch")
                .and_then(|s| s.startup_match_deadline)
                .is_some(),
            "launched Relative slot must have startup_match_deadline armed"
        );
        assert!(
            inner
                .dock_runtime
                .active_group_transactions
                .values()
                .any(|tx| tx.participants.iter().any(|p| p.id == "rel-attach")),
            "auto_attach_on_startup Relative slot must start group tx during startup scan"
        );
        assert!(
            !inner
                .dock_runtime
                .active_group_transactions
                .values()
                .any(|tx| tx.participants.iter().any(|p| p.id == "rel-manual")),
            "Relative slot with startup flags=false and auto_reattach=false must NOT attach at startup"
        );
    }

    #[test]
    fn m3a_reaudit_p1_relative_startup_deadline_clears_on_bound_and_runs_final_scan() {
        use crate::api::dock::group_tx::{
            reconcile_relative_groups_for_config, PreTxWindowState, ResolvedRelativeWindow,
        };
        use crate::core::config::{
            DockAnchorRef, DockLength, DockPlacement, DockSlotConfig, DockTargetSpec,
            EdgeAlignment, EdgeRelation, EdgeSpan, MonitorSelector, RelativeDestination,
            RelativeGeometry,
        };
        use crate::core::dock::{DockOwnerKey, DockSide, MonitorInfo};
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{IdentityVerification, WindowIdentity};
        use std::time::Duration;

        let t0 = Instant::now();
        let raw = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        let monitors = vec![MonitorInfo {
            display_name: r"\\.\DISPLAY1".into(),
            monitor_rect: raw,
            work_area: raw,
            is_primary: true,
        }];
        let mut cfg = default_config();
        cfg.dock.enabled = true;
        let slot_bound = DockSlotConfig {
            id: "rel-bound".into(),
            enabled: true,
            auto_launch_on_startup: true,
            auto_reattach: false,
            target: DockTargetSpec {
                exe_path: "bound.exe".into(),
                ..DockTargetSpec::default()
            },
            placement: DockPlacement::Relative {
                anchor: DockAnchorRef::Monitor {
                    selector: MonitorSelector::Primary,
                },
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Left,
                    relation: EdgeRelation::Inside,
                    thickness: DockLength::Px(260),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Start,
                    along_offset: Default::default(),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::default(),
                on_anchor_maximize: Default::default(),
                hide_with_target: Default::default(),
                min_width_px: 100,
                min_height_px: 100,
            },
            ..DockSlotConfig::default()
        };
        let slot_final = DockSlotConfig {
            id: "rel-final".into(),
            target: DockTargetSpec {
                exe_path: "final.exe".into(),
                ..DockTargetSpec::default()
            },
            placement: DockPlacement::Relative {
                anchor: DockAnchorRef::Monitor {
                    selector: MonitorSelector::Primary,
                },
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Right,
                    relation: EdgeRelation::Inside,
                    thickness: DockLength::Px(260),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Start,
                    along_offset: Default::default(),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::default(),
                on_anchor_maximize: Default::default(),
                hide_with_target: Default::default(),
                min_width_px: 100,
                min_height_px: 100,
            },
            ..slot_bound.clone()
        };
        cfg.dock.slots.push(slot_bound.clone());
        cfg.dock.slots.push(slot_final.clone());
        let mut inner = Inner::new(cfg.clone());

        // Part A: Already-bound Relative slot with an expired startup_match_deadline must clear
        //         the deadline without ever transitioning to LaunchTimedOut.
        let _ = inner.dock_runtime.ensure_slot_and_request(&slot_bound, raw);
        inner
            .dock_runtime
            .slots
            .get_mut("rel-bound")
            .unwrap()
            .startup_match_deadline = Some(t0);
        inner.dock_runtime.relative_bindings.insert(
            "rel-bound".into(),
            crate::api::dock::RelativeBinding {
                owner_key: DockOwnerKey::Slot("rel-bound".into()),
                hwnd: 9911,
                identity_epoch: 1,
                identity: WindowIdentity {
                    hwnd: 9911,
                    pid: 111,
                    process_creation_time: 100,
                    exe_path_normalized: "bound.exe".into(),
                    class_name: "BoundClass".into(),
                },
            },
        );
        let t_expired = t0 + Duration::from_secs(12);
        let changed = crate::api::dock::events::step_startup_deadlines(
            &mut inner.dock_runtime,
            t_expired,
            |_, _| false,
        );
        assert!(changed);
        let bound_rt = &inner.dock_runtime.slots["rel-bound"];
        assert!(
            bound_rt.startup_match_deadline.is_none(),
            "expired deadline on already-bound Relative slot must be cleared"
        );
        assert_ne!(
            bound_rt.status,
            crate::api::dock::DockSlotStatus::LaunchTimedOut,
            "already-bound Relative slot must never be marked LaunchTimedOut"
        );

        // Part B: Unbound Relative slot whose deadline has just reached `now >= deadline`
        //         must still be eligible during the final pre-timeout scan.
        let _ = inner.dock_runtime.ensure_slot_and_request(&slot_final, raw);
        inner
            .dock_runtime
            .slots
            .get_mut("rel-final")
            .unwrap()
            .startup_match_deadline = Some(t0);
        inner.dock_runtime.set_startup_scan_active(false);
        let moves = reconcile_relative_groups_for_config(
            &mut inner.dock_runtime,
            &mut inner.dock_ownership,
            &cfg.dock,
            0,
            &monitors,
            Some(raw),
            |_| None,
            |s| {
                if s.id == "rel-final" {
                    Some(ResolvedRelativeWindow {
                        identity: WindowIdentity {
                            hwnd: 9912,
                            pid: 112,
                            process_creation_time: 200,
                            exe_path_normalized: "final.exe".into(),
                            class_name: "FinalClass".into(),
                        },
                        identity_epoch: 0,
                        current_rect: Rect {
                            x: 1200,
                            y: 0,
                            w: 400,
                            h: 600,
                        },
                        pre_tx_state: PreTxWindowState::default(),
                        original_state: None,
                        origin_monitor: Some(r"\\.\DISPLAY1".into()),
                    })
                } else {
                    None
                }
            },
            |_| IdentityVerification::Match,
            t_expired,
        );
        assert!(
            !moves.is_empty(),
            "Relative slot must still be eligible for its final pre-timeout startup scan at now >= deadline"
        );
    }

    #[test]
    fn m3a_reaudit_p1_relative_startup_does_not_duplicate_launch_blocked_existing_window() {
        use crate::core::config::{
            DockAnchorRef, DockLength, DockPlacement, DockSlotConfig, DockTargetSpec,
            EdgeAlignment, EdgeRelation, EdgeSpan, RelativeDestination, RelativeGeometry,
        };
        use crate::core::dock::DockSide;
        use crate::core::engine_core::Rect;
        use std::sync::OnceLock;

        struct BlockedRelStartupOps {
            launched_slots: Vec<String>,
        }

        impl DockWorkerOps for BlockedRelStartupOps {
            fn observe(&self, _hwnd: isize) -> Option<crate::core::dock::ObservedWindowState> {
                None
            }
            fn verify_identity(
                &self,
                _id: &crate::platform::win32::WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                _mv: &crate::core::dock::PendingMove,
                _original_state: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _hwnd: isize,
                _next_outer: Rect,
                _expected_topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _original_state: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
            fn scan_startup_slot(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _shutdown: &ShutdownHandle,
                _slot_id: &str,
                _now: Instant,
            ) -> super::super::commands::DockScanSlotOutcome {
                // Matching window already exists, but docking is blocked (e.g. anchor missing).
                super::super::commands::DockScanSlotOutcome::ExistingBlocked
            }
            fn launch_dock_slot(&mut self, slot: &DockSlotConfig) -> Result<(), String> {
                self.launched_slots.push(slot.id.clone());
                Ok(())
            }
            fn reconcile_relative_groups(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _shutdown: &ShutdownHandle,
                _now: Instant,
            ) {
                // Anchor not running -> cannot bind, leaving slot unbound and non-Ambiguous.
            }
        }

        let mut cfg = default_config();
        cfg.dock.enabled = true;
        cfg.dock.slots.push(DockSlotConfig {
            id: "rel-blocked".into(),
            enabled: true,
            auto_launch_on_startup: true,
            auto_reattach: false,
            target: DockTargetSpec {
                exe_path: "already_running.exe".into(),
                ..DockTargetSpec::default()
            },
            placement: DockPlacement::Relative {
                anchor: DockAnchorRef::App {
                    anchor_id: "missing-anchor".into(),
                },
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Right,
                    relation: EdgeRelation::Outside,
                    thickness: DockLength::Px(260),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Start,
                    along_offset: Default::default(),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::default(),
                on_anchor_maximize: Default::default(),
                hide_with_target: Default::default(),
                min_width_px: 100,
                min_height_px: 100,
            },
            ..DockSlotConfig::default()
        });
        let mut inner = Inner::new(cfg.clone());
        inner.dock_runtime.applied_dock_global.enabled = true;
        for s in &cfg.dock.slots {
            inner
                .dock_runtime
                .applied_dock_slots
                .insert(s.id.clone(), s.clone());
        }
        let mut ops = BlockedRelStartupOps {
            launched_slots: Vec::new(),
        };
        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = NativeNotifier::new(queue.clone(), hwnd_lock.clone());
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );

        initialize_dock_startup_with(&mut inner, &notifier, &shutdown, Instant::now(), &mut ops);

        assert!(
            ops.launched_slots.is_empty(),
            "startup must NOT launch a duplicate app when a matching window already exists but docking is blocked"
        );
    }

    #[test]
    fn m3a_full_audit_suppressed_relative_slot_not_launched_at_startup() {
        use crate::core::config::{
            DockAnchorRef, DockLength, DockPlacement, DockSlotConfig, DockTargetSpec,
            EdgeAlignment, EdgeRelation, EdgeSpan, MonitorSelector, RelativeDestination,
            RelativeGeometry,
        };
        use crate::core::dock::DockSide;
        use crate::core::engine_core::Rect;
        use std::sync::OnceLock;

        struct SuppressedRelOps {
            launched_slots: Vec<String>,
        }

        impl DockWorkerOps for SuppressedRelOps {
            fn observe(&self, _hwnd: isize) -> Option<crate::core::dock::ObservedWindowState> {
                None
            }
            fn verify_identity(
                &self,
                _id: &crate::platform::win32::WindowIdentity,
            ) -> crate::platform::win32::IdentityVerification {
                crate::platform::win32::IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                _mv: &crate::core::dock::PendingMove,
                _original_state: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                _hwnd: isize,
                _next_outer: Rect,
                _expected_topmost: Option<bool>,
                _kind: crate::core::dock::MoveKind,
                _original_state: Option<&crate::platform::win32::OriginalWindowState>,
            ) {
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
            fn scan_startup_slot(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _shutdown: &ShutdownHandle,
                _slot_id: &str,
                _now: Instant,
            ) -> super::super::commands::DockScanSlotOutcome {
                // Suppressed slots are skipped by `is_slot_match_eligible`, yielding NoMatch.
                super::super::commands::DockScanSlotOutcome::NoMatch
            }
            fn launch_dock_slot(&mut self, slot: &DockSlotConfig) -> Result<(), String> {
                self.launched_slots.push(slot.id.clone());
                Ok(())
            }
            fn reconcile_relative_groups(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _shutdown: &ShutdownHandle,
                _now: Instant,
            ) {
            }
        }

        let mut cfg = default_config();
        cfg.dock.enabled = true;
        let slot_cfg = DockSlotConfig {
            id: "rel-suppressed".into(),
            enabled: true,
            auto_launch_on_startup: true,
            auto_reattach: false,
            target: DockTargetSpec {
                exe_path: "suppressed.exe".into(),
                ..DockTargetSpec::default()
            },
            placement: DockPlacement::Relative {
                anchor: DockAnchorRef::Monitor {
                    selector: MonitorSelector::Primary,
                },
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Right,
                    relation: EdgeRelation::Inside,
                    thickness: DockLength::Px(260),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Start,
                    along_offset: Default::default(),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::default(),
                on_anchor_maximize: Default::default(),
                hide_with_target: Default::default(),
                min_width_px: 100,
                min_height_px: 100,
            },
            ..DockSlotConfig::default()
        };
        cfg.dock.slots.push(slot_cfg.clone());
        let mut inner = Inner::new(cfg.clone());
        inner.dock_runtime.applied_dock_global.enabled = true;
        inner
            .dock_runtime
            .applied_dock_slots
            .insert(slot_cfg.id.clone(), slot_cfg.clone());
        let _ = inner
            .dock_runtime
            .ensure_slot_and_request(&slot_cfg, inner.raw_work_area());
        inner
            .dock_runtime
            .slots
            .get_mut("rel-suppressed")
            .unwrap()
            .auto_reattach_suppressed = true;

        let mut ops = SuppressedRelOps {
            launched_slots: Vec::new(),
        };
        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = NativeNotifier::new(queue.clone(), hwnd_lock.clone());
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );

        initialize_dock_startup_with(&mut inner, &notifier, &shutdown, Instant::now(), &mut ops);

        assert!(
            ops.launched_slots.is_empty(),
            "suppressed/released Relative slot must NEVER be auto-launched"
        );
    }

    #[test]
    fn group_rollback_retry_repeats_show_state_for_minimized_and_maximized_windows() {
        use crate::core::config::AppConfig;
        use crate::core::dock::{MoveKind, ObservedWindowState, PendingMove};
        use crate::core::engine_core::Rect;
        use crate::platform::win32::{IdentityVerification, OriginalWindowState, WindowIdentity};
        use std::collections::HashMap;
        use std::sync::OnceLock;
        use std::time::Duration;
        use windows::Win32::UI::WindowsAndMessaging::{SW_SHOWMAXIMIZED, SW_SHOWMINNOACTIVE};

        // Verify the Win32 command helper preserves non-activating minimize and maximized restore.
        assert_eq!(
            group_rollback_show_cmd(Some(true), Some(false)),
            Some(SW_SHOWMAXIMIZED)
        );
        assert_eq!(
            group_rollback_show_cmd(Some(false), Some(true)),
            Some(SW_SHOWMINNOACTIVE)
        );
        assert_eq!(group_rollback_show_cmd(Some(false), Some(false)), None);

        struct RollbackRetryOps {
            observed: HashMap<isize, ObservedWindowState>,
            retry_moves: Vec<(isize, Rect, MoveKind)>,
            retry_show_states: Vec<(isize, Option<bool>, Option<bool>)>,
        }

        impl DockWorkerOps for RollbackRetryOps {
            fn observe(&self, hwnd: isize) -> Option<ObservedWindowState> {
                self.observed.get(&hwnd).copied()
            }
            fn verify_identity(&self, _id: &WindowIdentity) -> IdentityVerification {
                IdentityVerification::Match
            }
            fn dispatch_move(
                &mut self,
                _mv: &PendingMove,
                _original_state: Option<&OriginalWindowState>,
            ) {
            }
            fn retry_move(
                &mut self,
                hwnd: isize,
                next_outer: Rect,
                _topmost: Option<bool>,
                kind: MoveKind,
                _original_state: Option<&OriginalWindowState>,
            ) {
                self.retry_moves.push((hwnd, next_outer, kind));
            }
            fn retry_group_rollback_show_state(
                &mut self,
                hwnd: isize,
                expected_zoomed: Option<bool>,
                expected_iconic: Option<bool>,
            ) {
                self.retry_show_states
                    .push((hwnd, expected_zoomed, expected_iconic));
                if let Some(obs) = self.observed.get_mut(&hwnd) {
                    if expected_zoomed == Some(true) {
                        obs.is_zoomed = true;
                        obs.is_iconic = false;
                    } else if expected_iconic == Some(true) {
                        obs.is_iconic = true;
                        obs.is_zoomed = false;
                    }
                }
            }
            fn run_deferred_tiling(
                &mut self,
                _inner: &mut Inner,
                _notifier: &NativeNotifier,
                _op: crate::api::dock::DeferredTilingOp,
                _area: Rect,
            ) {
            }
        }

        let rect = Rect {
            x: 100,
            y: 100,
            w: 600,
            h: 400,
        };
        let t0 = Instant::now();
        let mut inner = Inner::new(AppConfig::default());
        let queue = Arc::new(NativeQueue::new());
        let hwnd_lock = Arc::new(OnceLock::new());
        let notifier = Arc::new(NativeNotifier::new(queue.clone(), hwnd_lock.clone()));
        let shutdown = ShutdownHandle::new(
            queue,
            SharedEvent::new_test(),
            hwnd_lock,
            tokio::sync::watch::Sender::new(false),
        );
        let (sse_tx, _sse_rx) = broadcast::channel::<String>(16);
        let mut last_zones = Vec::new();

        for &(hwnd, slot_id, exp_zoomed, exp_iconic) in &[
            (9851_isize, "rb_max", true, false),
            (9852_isize, "rb_min", false, true),
        ] {
            let ep = inner.dock_runtime.next_identity_epoch();
            inner.dock_runtime.record_transaction_identity(
                hwnd,
                ep,
                slot_id.into(),
                WindowIdentity {
                    hwnd,
                    pid: hwnd as u32,
                    process_creation_time: 100,
                    exe_path_normalized: format!("{slot_id}.exe"),
                    class_name: "TestWnd".into(),
                },
            );
            let tx_id = inner.dock_runtime.next_tx_id();
            let mv = PendingMove::new(tx_id, hwnd, rect, rect, rect, t0, 3)
                .with_kind(MoveKind::GroupRollback)
                .with_expected_state(Some(exp_zoomed), Some(exp_iconic), Some(false))
                .with_identity_epoch(ep);
            assert!(inner.dock_runtime.queue.enqueue(mv).is_some());
        }

        // Attempt 1 did NOT restore minimized/maximized state yet (both still normal).
        let mut ops = RollbackRetryOps {
            observed: HashMap::from([
                (9851, ObservedWindowState::new(rect, false, false, false)),
                (9852, ObservedWindowState::new(rect, false, false, false)),
            ]),
            retry_moves: Vec::new(),
            retry_show_states: Vec::new(),
        };

        // Tick 1: both emit RetryMove -> both retry_move AND retry_group_rollback_show_state run.
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t0 + Duration::from_millis(50),
            &mut ops,
        );
        assert!(ops
            .retry_moves
            .iter()
            .any(|&(h, r, k)| h == 9851 && r == rect && k == MoveKind::GroupRollback));
        assert!(ops
            .retry_moves
            .iter()
            .any(|&(h, r, k)| h == 9852 && r == rect && k == MoveKind::GroupRollback));
        assert!(ops
            .retry_show_states
            .contains(&(9851, Some(true), Some(false))));
        assert!(ops
            .retry_show_states
            .contains(&(9852, Some(false), Some(true))));

        // Ticks 2 & 3: with show-state now restored by the retry, both settle cleanly.
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t0 + Duration::from_millis(90),
            &mut ops,
        );
        run_dock_verification_tick_with(
            &mut inner,
            &notifier,
            &shutdown,
            &sse_tx,
            &mut last_zones,
            t0 + Duration::from_millis(130),
            &mut ops,
        );
        assert!(inner.dock_runtime.queue.active(9851).is_none());
        assert!(inner.dock_runtime.queue.active(9852).is_none());
        assert!(!inner.dock_runtime.queue.is_quarantined(9851));
        assert!(!inner.dock_runtime.queue.is_quarantined(9852));
    }
}
