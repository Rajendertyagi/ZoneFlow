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
    /// Non-activating restore for verified ZoneFlow-minimized windows
    /// (`MinimizedByZoneFlow` / `CancellingMinimize`). Called on shutdown even
    /// when `restore_on_exit == false`.
    fn dispatch_restore_minimized(&mut self, _hwnd: isize) {}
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

    fn dispatch_restore_minimized(&mut self, hwnd: isize) {
        let h = windows::Win32::Foundation::HWND(hwnd as *mut _);
        let _ = crate::platform::win32::show_window_async(
            h,
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE,
        );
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

    let total_deadline = ops.now() + SHUTDOWN_TOTAL_BUDGET;
    let restore_on_exit = runtime.applied_dock_global.restore_on_exit;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ShutdownTerminal {
        Restored,
        ConfirmedGone,
        Skipped,
    }
    // Track terminal outcomes across ALL HWNDs so sibling actions produced by
    // `step_verifications` (including the initial quarantine reconciliation pass)
    // are NEVER dropped or double-counted.
    let mut terminals: std::collections::HashMap<isize, ShutdownTerminal> =
        std::collections::HashMap::new();

    // Reconcile any quarantined HWNDs up front before visibility restoration or
    // building the shutdown release set so windows whose hung/out-of-band move
    // already settled or disappeared can unquarantine instead of colliding with
    // out-of-band shutdown calls.
    if !runtime.queue.quarantined_hwnds().is_empty() {
        runtime.force_quarantine_check_now();
        let q_step = step_verifications(
            runtime,
            ownership,
            raw_work_area,
            ops.now(),
            |h| ops.observe(h),
            |id| ops.verify_identity(id),
        );
        for action in q_step.actions {
            match action {
                DockDispatchAction::DispatchMove(mv) if mv.kind.is_restore() => {
                    if restore_on_exit {
                        let orig = runtime.original_state(mv.hwnd, mv.identity_epoch).copied();
                        ops.dispatch_restore(mv.hwnd, orig.as_ref(), mv.desired_visible);
                    } else if terminals
                        .insert(mv.hwnd, ShutdownTerminal::Skipped)
                        .is_none()
                    {
                        summary.skipped += 1;
                    }
                }
                DockDispatchAction::DetachCompleted {
                    hwnd: done_hwnd, ..
                } if terminals
                    .insert(done_hwnd, ShutdownTerminal::Restored)
                    .is_none() =>
                {
                    summary.restored += 1;
                }
                DockDispatchAction::IdentityGone {
                    hwnd: gone_hwnd, ..
                } if terminals
                    .insert(gone_hwnd, ShutdownTerminal::ConfirmedGone)
                    .is_none() =>
                {
                    summary.confirmed_gone += 1;
                }
                _ => {}
            }
        }
    }

    // Always restore verified ZoneFlow-minimized windows (`MinimizedByZoneFlow` /
    // `CancellingMinimize`) before exit, even when `restore_on_exit == false`.
    // Never touch user-minimized windows (only tokens minted by ZoneFlow), and
    // never bypass `PendingMoveQueue` for quarantined or busy HWNDs.
    let zf_minimized = super::group_tx::visibility::collect_zoneflow_minimized_tokens(runtime);
    for (slot_id, tok) in zf_minimized {
        if runtime.queue.is_quarantined(tok.hwnd)
            || runtime
                .queue
                .active(tok.hwnd)
                .is_some_and(|m| !m.kind.is_visibility_follow())
        {
            tracing::warn!(
                slot_id = %slot_id,
                hwnd = tok.hwnd,
                "shutdown visibility restore skipped for active/quarantined HWND; retaining token"
            );
            if terminals
                .insert(tok.hwnd, ShutdownTerminal::Skipped)
                .is_none()
            {
                summary.skipped += 1;
            }
            continue;
        }
        if ops.now() >= total_deadline {
            tracing::warn!(
                slot_id = %slot_id,
                hwnd = tok.hwnd,
                "shutdown budget exhausted before restoring ZoneFlow-minimized window"
            );
            summary.timed_out += 1;
            continue;
        }
        let identity = runtime
            .slots
            .get(&slot_id)
            .and_then(|s| s.attached_identity.clone())
            .or_else(|| {
                runtime
                    .relative_bindings
                    .values()
                    .find(|b| b.hwnd == tok.hwnd && b.identity_epoch == tok.identity_epoch)
                    .map(|b| b.identity.clone())
            });
        let verified = identity
            .as_ref()
            .is_some_and(|id| ops.verify_identity(id) == IdentityVerification::Match);
        if verified {
            ops.dispatch_restore_minimized(tok.hwnd);
            let win_deadline = total_deadline.min(ops.now() + SHUTDOWN_PER_WINDOW_BUDGET);
            let mut settled = false;
            loop {
                if let Some(obs) = ops.observe(tok.hwnd) {
                    if !obs.is_iconic {
                        settled = true;
                        break;
                    }
                } else if identity.as_ref().is_some_and(|id| {
                    ops.verify_identity(id) == IdentityVerification::ConfirmedGoneOrReplaced
                }) {
                    settled = true;
                    break;
                }
                if ops.now() >= win_deadline {
                    break;
                }
                ops.sleep(SHUTDOWN_POLL_STEP);
            }
            if settled {
                runtime.visibility_tokens.remove(&slot_id);
            } else {
                tracing::warn!(
                    slot_id = %slot_id,
                    hwnd = tok.hwnd,
                    "shutdown visibility restore timed out before verifying non-iconic state"
                );
                summary.timed_out += 1;
            }
        }
    }
    // Collect every HWND with an already-active restore transaction (e.g. a
    // DetachRestore/RollbackRestore in flight before shutdown began) so pending
    // restores are NEVER ignored even when `slot.attached_identity` is already cleared
    // or when `restore_on_exit` is false.
    let mut target_map: std::collections::BTreeMap<isize, (String, WindowIdentity, u64, bool)> =
        std::collections::BTreeMap::new();
    for hwnd in runtime.queue.active_hwnds() {
        if let Some(active) = runtime.queue.active(hwnd) {
            if active.kind.is_restore() {
                if let Some((slot_id, identity)) = runtime
                    .transaction_identities
                    .get(&(hwnd, active.identity_epoch))
                    .cloned()
                {
                    target_map.insert(hwnd, (slot_id, identity, active.identity_epoch, true));
                }
            }
        }
    }

    if !restore_on_exit {
        // Respect `DockConfig::restore_on_exit == false`: release ONLY truly idle
        // attached windows (never discarding ownership or exclusions for quarantined
        // windows or windows with active unverified transactions!).
        let slot_entries: Vec<(String, isize)> = runtime
            .slots
            .values()
            .filter_map(|s| s.attached_hwnd().map(|h| (s.slot_id.clone(), h)))
            .collect();
        for (slot_id, hwnd) in slot_entries {
            let slot_quarantined = runtime
                .slots
                .get(&slot_id)
                .is_some_and(|s| s.status == super::DockSlotStatus::Quarantined);
            if slot_quarantined
                || runtime.queue.is_quarantined(hwnd)
                || runtime.queue.active(hwnd).is_some()
            {
                if !target_map.contains_key(&hwnd) {
                    tracing::warn!(
                        slot_id = %slot_id,
                        hwnd,
                        "shutdown (restore_on_exit=false) preserving unresolved ownership for active/quarantined window"
                    );
                    summary.skipped += 1;
                }
                continue;
            }
            ownership.release_hwnd(hwnd);
            if let Some(slot) = runtime.slots.get_mut(&slot_id) {
                slot.attached_identity = None;
                slot.bound_target = None;
                slot.last_landed_rect = None;
                slot.last_landed_generation = None;
                slot.status = super::DockSlotStatus::Disabled;
            }
            runtime
                .committed_reservations
                .retain(|r| r.slot_id != slot_id);
            runtime.occupied_exclusions.remove(&slot_id);
        }
        // Release idle non-quarantined Stage 2 relative bindings (`MakeRoomTarget`
        // anchors + companions) without discarding unresolved/quarantined ownership.
        let idle_rel_keys: Vec<(String, isize)> = runtime
            .relative_bindings
            .iter()
            .filter_map(|(k, b)| {
                if runtime.queue.is_quarantined(b.hwnd) || runtime.queue.active(b.hwnd).is_some() {
                    None
                } else {
                    Some((k.clone(), b.hwnd))
                }
            })
            .collect();
        for (key, hwnd) in idle_rel_keys {
            ownership.release_hwnd(hwnd);
            runtime.relative_bindings.remove(&key);
        }
        runtime.mark_native_sync_dirty();
        if target_map.is_empty() {
            return summary;
        }
    } else {
        for s in runtime.slots.values() {
            if let Some(id) = s.attached_identity.clone() {
                target_map
                    .entry(id.hwnd)
                    .or_insert_with(|| (s.slot_id.clone(), id, s.identity_epoch, false));
            }
        }
        let mut unowned_observe_keys = Vec::new();
        for (key, b) in &runtime.relative_bindings {
            if b.owner_key.is_anchor_group() && !ownership.is_dock_protected(b.hwnd) {
                // Observe anchors are tracked for WinEvent notifications only — never owned or moved.
                unowned_observe_keys.push(key.clone());
                continue;
            }
            target_map
                .entry(b.hwnd)
                .or_insert_with(|| (key.clone(), b.identity.clone(), b.identity_epoch, false));
        }
        for key in unowned_observe_keys {
            runtime.relative_bindings.remove(&key);
        }
    }

    let mut targets: Vec<(String, WindowIdentity, u64, bool)> = target_map.into_values().collect();
    targets.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.hwnd.cmp(&b.1.hwnd)));

    for (slot_id, identity, identity_epoch, already_restoring) in targets {
        let hwnd = identity.hwnd;
        if let Some(done) = terminals.get(&hwnd).copied() {
            match done {
                ShutdownTerminal::Restored => summary.restored += 1,
                ShutdownTerminal::ConfirmedGone => summary.confirmed_gone += 1,
                ShutdownTerminal::Skipped => summary.skipped += 1,
            }
            continue;
        }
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

        // If no restore is already active/queued for `hwnd`, enqueue `DetachRestore`
        // while preserving Milestone 1 per-HWND serialization (never clearing an active
        // transaction without confirmed identity disappearance).
        let already_queued_restore = already_restoring
            || runtime
                .queue
                .active(hwnd)
                .is_some_and(|m| m.kind.is_restore())
            || runtime
                .queue
                .queued(hwnd)
                .is_some_and(|m| m.kind.is_restore());
        if !already_queued_restore {
            let current_visible = ops
                .observe(hwnd)
                .map(|o| o.visible)
                .or_else(|| runtime.slots.get(&slot_id).and_then(|s| s.last_landed_rect))
                .unwrap_or(raw_work_area);
            let is_relative_binding = !runtime.slots.contains_key(&slot_id)
                && runtime.relative_bindings.contains_key(&slot_id);
            let enqueue_res = if is_relative_binding {
                let orig = runtime
                    .original_state(hwnd, identity_epoch)
                    .copied()
                    .unwrap_or_else(|| {
                        OriginalWindowState::from_visible_rect(current_visible, false, false, false)
                    });
                runtime.record_transaction_identity(
                    hwnd,
                    identity_epoch,
                    slot_id.clone(),
                    identity.clone(),
                );
                let tx_id = runtime.next_tx_id();
                let mv = crate::core::dock::PendingMove::new(
                    tx_id,
                    hwnd,
                    orig.visible_rect,
                    orig.visible_rect,
                    current_visible,
                    now,
                    crate::core::dock::DEFAULT_MOVE_MAX_ATTEMPTS,
                )
                .with_kind(MoveKind::DetachRestore)
                .with_expected_state(
                    Some(orig.was_zoomed),
                    Some(orig.was_iconic),
                    Some(orig.was_topmost),
                )
                .with_identity_epoch(identity_epoch);
                Ok(runtime.queue.enqueue(mv).cloned())
            } else {
                detach_slot_with_kind(
                    runtime,
                    &slot_id,
                    raw_work_area,
                    current_visible,
                    MoveKind::DetachRestore,
                    now,
                )
            };
            match enqueue_res {
                Ok(Some(mv)) => {
                    let orig = runtime.original_state(mv.hwnd, mv.identity_epoch).copied();
                    ops.dispatch_restore(mv.hwnd, orig.as_ref(), mv.desired_visible);
                }
                Ok(None) => {}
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
            }
        }

        let win_deadline = (now + SHUTDOWN_PER_WINDOW_BUDGET).min(total_deadline);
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
            // Process EVERY action for EVERY HWND so promoted restores, retries,
            // completions, and quarantine events on sibling windows are NEVER ignored.
            for action in step.actions {
                match action {
                    DockDispatchAction::DispatchMove(mv) if mv.kind.is_restore() => {
                        if restore_on_exit {
                            let orig = runtime.original_state(mv.hwnd, mv.identity_epoch).copied();
                            ops.dispatch_restore(mv.hwnd, orig.as_ref(), mv.desired_visible);
                        } else {
                            terminals
                                .entry(mv.hwnd)
                                .or_insert(ShutdownTerminal::Skipped);
                        }
                    }
                    DockDispatchAction::RetryMove {
                        hwnd: retry_hwnd,
                        next_outer,
                        ..
                    } => {
                        // Shutdown MUST NEVER retry non-restore moves, and when
                        // `restore_on_exit == false` it MUST NEVER dispatch or retry
                        // any restoration moves (stop waiting and preserve ownership).
                        if restore_on_exit {
                            if let Some(active) = runtime.queue.active(retry_hwnd) {
                                if active.kind.is_restore() {
                                    let orig = runtime
                                        .original_state(retry_hwnd, active.identity_epoch)
                                        .copied();
                                    ops.dispatch_restore(retry_hwnd, orig.as_ref(), next_outer);
                                }
                            }
                        } else {
                            terminals
                                .entry(retry_hwnd)
                                .or_insert(ShutdownTerminal::Skipped);
                        }
                    }
                    DockDispatchAction::MoveQuarantined { hwnd: q_hwnd, .. } => {
                        tracing::warn!(
                            hwnd = q_hwnd,
                            "shutdown dock release stopping for window that entered quarantine"
                        );
                        terminals.entry(q_hwnd).or_insert(ShutdownTerminal::Skipped);
                    }
                    DockDispatchAction::DetachCompleted {
                        hwnd: done_hwnd, ..
                    } => {
                        terminals
                            .entry(done_hwnd)
                            .or_insert(ShutdownTerminal::Restored);
                    }
                    DockDispatchAction::IdentityGone {
                        hwnd: gone_hwnd, ..
                    } => {
                        terminals
                            .entry(gone_hwnd)
                            .or_insert(ShutdownTerminal::ConfirmedGone);
                    }
                    DockDispatchAction::MoveCancelled {
                        hwnd: cancel_hwnd, ..
                    } => {
                        terminals
                            .entry(cancel_hwnd)
                            .or_insert(ShutdownTerminal::Skipped);
                    }
                    DockDispatchAction::MoveSettled {
                        hwnd: settled_hwnd,
                        clamped: true,
                        ..
                    } if runtime.queue.active(settled_hwnd).is_none()
                        && runtime.queue.queued(settled_hwnd).is_none() =>
                    {
                        terminals
                            .entry(settled_hwnd)
                            .or_insert(ShutdownTerminal::Skipped);
                    }
                    _ => {}
                }
            }
            if let Some(done) = terminals.get(&hwnd).copied() {
                match done {
                    ShutdownTerminal::Restored => {
                        runtime.relative_bindings.remove(&slot_id);
                        ownership.release_hwnd(hwnd);
                        summary.restored += 1;
                    }
                    ShutdownTerminal::ConfirmedGone => {
                        runtime.relative_bindings.remove(&slot_id);
                        summary.confirmed_gone += 1;
                    }
                    ShutdownTerminal::Skipped => summary.skipped += 1,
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
