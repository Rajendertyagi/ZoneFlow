//! Bounded serialized dock shutdown release (`ShutdownDockRelease`, §7.3).
//!
//! Runs inside the command worker thread before `drop(notifier)` / `drop(sse_tx)`:
//! 1. Calls `DockRuntime::begin_shutdown()` (`PendingMoveQueue::clear_all_queued()` first,
//!    discarding deferred tiling, busy retries, visibility polls, drag probes, and startup
//!    deadlines).
//! 2. Restores every live, non-quarantined attached dock window through `PendingMoveQueue`
//!    under a strict `1,500 ms` total / `250 ms` per-window budget so hung or elevated
//!    windows never hang application exit.
//! 3. Logs `tracing::warn!` for any window skipped (quarantined or `QueryFailure`) or timed
//!    out, and releases `dock_ownership` ONLY for windows that were actually restored or
//!    confirmed gone.

use super::coordinator::{
    detach_slot_with_kind, handle_identity_verification, step_verifications, DockDispatchAction,
};
use super::DockRuntime;
use crate::core::dock::{DockOwnershipRegistry, MoveKind, ObservedWindowState};
use crate::core::engine_core::Rect;
use crate::platform::win32::{IdentityVerification, OriginalWindowState, WindowIdentity};
use std::time::{Duration, Instant};

/// Maximum total wall-clock budget for restoring all docked windows during shutdown.
pub const SHUTDOWN_TOTAL_BUDGET: Duration = Duration::from_millis(1_500);
/// Maximum per-window verification budget during shutdown.
pub const SHUTDOWN_PER_WINDOW_BUDGET: Duration = Duration::from_millis(250);
/// Poll interval while waiting for one window's shutdown restore to settle.
pub const SHUTDOWN_POLL_STEP: Duration = Duration::from_millis(25);

/// Summary returned by [`run_shutdown_dock_release_with`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShutdownReleaseSummary {
    pub restored: usize,
    pub confirmed_gone: usize,
    pub skipped: usize,
    pub timed_out: usize,
}

/// Platform operations injected into [`run_shutdown_dock_release_with`] so both
/// production shutdown and headless unit tests execute the exact same bounded
/// serialized teardown logic.
pub trait ShutdownRestoreOps {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn sleep(&mut self, dur: Duration) {
        std::thread::sleep(dur);
    }
    fn observe(&self, hwnd: isize) -> Option<ObservedWindowState>;
    fn verify_identity(&self, id: &WindowIdentity) -> IdentityVerification;
    fn dispatch_restore(
        &mut self,
        hwnd: isize,
        original: Option<&OriginalWindowState>,
        target: Rect,
    );
}

/// Production Win32 implementation of [`ShutdownRestoreOps`].
pub struct ProdShutdownRestoreOps;

impl ShutdownRestoreOps for ProdShutdownRestoreOps {
    fn observe(&self, hwnd: isize) -> Option<ObservedWindowState> {
        crate::platform::win32::observe_window_state(windows::Win32::Foundation::HWND(
            hwnd as *mut _,
        ))
    }

    fn verify_identity(&self, id: &WindowIdentity) -> IdentityVerification {
        crate::platform::win32::verify_window_identity_detailed(id)
    }

    fn dispatch_restore(
        &mut self,
        hwnd: isize,
        original: Option<&OriginalWindowState>,
        target: Rect,
    ) {
        let h = windows::Win32::Foundation::HWND(hwnd as *mut _);
        if let Some(orig) = original {
            let _ = crate::platform::win32::restore_window_state_async(h, orig);
        } else {
            let _ = crate::platform::win32::place_window_once(h, target, Some(false), true);
        }
    }
}

/// Execute bounded serialized dock teardown on the worker thread using production Win32 ops.
pub fn run_shutdown_dock_release(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    raw_work_area: Rect,
) -> ShutdownReleaseSummary {
    let mut ops = ProdShutdownRestoreOps;
    run_shutdown_dock_release_with(runtime, ownership, raw_work_area, &mut ops)
}

/// Execute bounded serialized dock teardown with injectable `ops`.
pub fn run_shutdown_dock_release_with<O: ShutdownRestoreOps>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    raw_work_area: Rect,
    ops: &mut O,
) -> ShutdownReleaseSummary {
    // Step 1: Latch shutdown and immediately drop all queued intents, deferred tiling,
    // startup deadlines, visibility transitions, drag probes, and busy-claim retries.
    runtime.begin_shutdown();

    let mut summary = ShutdownReleaseSummary::default();

    // Respect `DockConfig::restore_on_exit`: when disabled, release dock
    // ownership and reservations cleanly without restoring/moving windows.
    if !runtime.applied_dock_global.restore_on_exit {
        let attached_hwnds: Vec<isize> = runtime
            .slots
            .values()
            .filter_map(|s| s.attached_hwnd())
            .collect();
        for hwnd in attached_hwnds {
            ownership.release_hwnd(hwnd);
        }
        for slot in runtime.slots.values_mut() {
            slot.attached_identity = None;
            slot.last_landed_rect = None;
            slot.last_landed_generation = None;
            slot.status = super::DockSlotStatus::Disabled;
        }
        runtime.committed_reservations.clear();
        runtime.occupied_exclusions.clear();
        runtime.mark_native_sync_dirty();
        return summary;
    }

    let total_deadline = ops.now() + SHUTDOWN_TOTAL_BUDGET;

    let mut targets: Vec<(String, WindowIdentity, u64)> = runtime
        .slots
        .values()
        .filter_map(|s| {
            s.attached_identity
                .clone()
                .map(|id| (s.slot_id.clone(), id, s.identity_epoch))
        })
        .collect();
    targets.sort_by(|a, b| a.0.cmp(&b.0));

    for (slot_id, identity, identity_epoch) in targets {
        let hwnd = identity.hwnd;
        let now = ops.now();
        if now >= total_deadline {
            tracing::warn!(
                slot_id = %slot_id,
                hwnd,
                "shutdown dock release total 1500ms budget exhausted; skipping remaining windows"
            );
            summary.timed_out += 1;
            continue;
        }

        // Verify window identity before touching it.
        match ops.verify_identity(&identity) {
            IdentityVerification::ConfirmedGoneOrReplaced => {
                let _ = handle_identity_verification(
                    runtime,
                    ownership,
                    raw_work_area,
                    hwnd,
                    identity_epoch,
                    IdentityVerification::ConfirmedGoneOrReplaced,
                );
                summary.confirmed_gone += 1;
                continue;
            }
            IdentityVerification::QueryFailure => {
                tracing::warn!(
                    slot_id = %slot_id,
                    hwnd,
                    "shutdown dock release skipping window due to identity QueryFailure"
                );
                summary.skipped += 1;
                continue;
            }
            IdentityVerification::Match => {}
        }

        // Never bypass quarantine.
        if runtime.queue.is_quarantined(hwnd) {
            tracing::warn!(
                slot_id = %slot_id,
                hwnd,
                "shutdown dock release skipping quarantined window"
            );
            summary.skipped += 1;
            continue;
        }

        let current_visible = ops
            .observe(hwnd)
            .map(|o| o.visible)
            .or_else(|| runtime.slots.get(&slot_id).and_then(|s| s.last_landed_rect))
            .unwrap_or(raw_work_area);

        // Preserve Milestone 1 per-HWND serialization: NEVER clear an active
        // transaction without confirmed identity disappearance. If an earlier
        // move is still active on `hwnd`, `detach_slot_with_kind` queues
        // `DetachRestore` behind it and `step_verifications` promotes it as
        // soon as the active transaction settles.
        let dispatched = match detach_slot_with_kind(
            runtime,
            &slot_id,
            raw_work_area,
            current_visible,
            MoveKind::DetachRestore,
            now,
        ) {
            Ok(Some(mv)) => Some(mv),
            Ok(None) => None,
            Err(e) => {
                tracing::warn!(
                    slot_id = %slot_id,
                    hwnd,
                    error = %e,
                    "shutdown dock release failed to enqueue restore"
                );
                summary.skipped += 1;
                continue;
            }
        };

        if let Some(mv) = dispatched {
            let orig = runtime.original_state(mv.hwnd, mv.identity_epoch).copied();
            ops.dispatch_restore(mv.hwnd, orig.as_ref(), mv.desired_visible);
        }

        let win_deadline = (now + SHUTDOWN_PER_WINDOW_BUDGET).min(total_deadline);
        let mut settled = false;
        let mut quarantined = false;
        loop {
            let tick_now = ops.now();
            let step = step_verifications(
                runtime,
                ownership,
                raw_work_area,
                tick_now,
                |h| ops.observe(h),
                |id| ops.verify_identity(id),
            );
            for action in step.actions {
                match action {
                    DockDispatchAction::DispatchMove(mv)
                        if mv.hwnd == hwnd && mv.kind.is_restore() =>
                    {
                        let orig = runtime.original_state(mv.hwnd, mv.identity_epoch).copied();
                        ops.dispatch_restore(mv.hwnd, orig.as_ref(), mv.desired_visible);
                    }
                    DockDispatchAction::RetryMove {
                        hwnd: retry_hwnd,
                        next_outer,
                        ..
                    } if retry_hwnd == hwnd => {
                        if runtime
                            .queue
                            .active(hwnd)
                            .is_some_and(|m| m.kind.is_restore())
                        {
                            let orig = runtime.original_state(hwnd, identity_epoch).copied();
                            ops.dispatch_restore(hwnd, orig.as_ref(), next_outer);
                        }
                    }
                    DockDispatchAction::MoveQuarantined { hwnd: q_hwnd, .. } if q_hwnd == hwnd => {
                        tracing::warn!(
                            slot_id = %slot_id,
                            hwnd,
                            "shutdown dock release stopping for window that entered quarantine"
                        );
                        summary.skipped += 1;
                        quarantined = true;
                    }
                    DockDispatchAction::DetachCompleted {
                        hwnd: done_hwnd, ..
                    } if done_hwnd == hwnd => {
                        summary.restored += 1;
                        settled = true;
                    }
                    DockDispatchAction::IdentityGone {
                        hwnd: gone_hwnd, ..
                    } if gone_hwnd == hwnd => {
                        summary.confirmed_gone += 1;
                        settled = true;
                    }
                    _ => {}
                }
            }
            if quarantined {
                break;
            }
            if settled || !ownership.is_dock_protected(hwnd) {
                if !settled {
                    summary.restored += 1;
                }
                break;
            }
            if tick_now >= win_deadline {
                tracing::warn!(
                    slot_id = %slot_id,
                    hwnd,
                    "shutdown dock release per-window 250ms budget expired; skipping"
                );
                summary.timed_out += 1;
                break;
            }
            let remaining = win_deadline.saturating_duration_since(tick_now);
            ops.sleep(SHUTDOWN_POLL_STEP.min(remaining));
        }
    }

    summary
}
