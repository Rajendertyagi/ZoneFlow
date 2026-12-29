//! Dedicated command worker thread (thread 2 of the architecture).
//!
//! Owns the authoritative [`Inner`] state and executes synchronous engine
//! calls (including the 8-second launch wait). Never touches Win32 windows or
//! tray/hotkey objects, and never blocks a Tokio worker.

#[cfg(test)]
use super::commands::CommandPayload;
use super::commands::{handle, CommandContext};
use super::state::Inner;
#[cfg(test)]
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
}

/// Evaluate one non-blocking dock verification tick on the worker thread,
/// execute any resulting async placement/retry actions, and flush side effects
/// if any dock state or reservation changed.
fn run_dock_verification_tick(
    inner: &mut Inner,
    notifier: &NativeNotifier,
    sse_tx: &broadcast::Sender<String>,
    last_synced_applied_zones: &mut Vec<crate::core::contracts::dto::RectDto>,
    now: Instant,
) {
    run_dock_verification_tick_with(
        inner,
        notifier,
        sse_tx,
        last_synced_applied_zones,
        now,
        |hwnd| {
            crate::platform::win32::observe_window_state(windows::Win32::Foundation::HWND(
                hwnd as *mut _,
            ))
        },
        crate::platform::win32::verify_window_identity_detailed,
        |hwnd, outer, topmost| {
            let _ = crate::platform::win32::place_window_once(
                windows::Win32::Foundation::HWND(hwnd as *mut _),
                outer,
                topmost,
                true,
            );
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn run_dock_verification_tick_with<FObs, FId, FPlace>(
    inner: &mut Inner,
    notifier: &NativeNotifier,
    sse_tx: &broadcast::Sender<String>,
    last_synced_applied_zones: &mut Vec<crate::core::contracts::dto::RectDto>,
    now: Instant,
    observe: FObs,
    verify_identity: FId,
    mut place_async: FPlace,
) where
    FObs: FnMut(isize) -> Option<crate::core::dock::ObservedWindowState>,
    FId: FnMut(&crate::platform::win32::WindowIdentity) -> crate::platform::win32::IdentityVerification,
    FPlace: FnMut(isize, crate::core::engine_core::Rect, Option<bool>),
{
    let raw_area = inner.raw_work_area();
    let step = super::dock::coordinator::step_verifications(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        &mut inner.dock_quarantined_exclusions,
        now,
        observe,
        verify_identity,
    );

    let mut reservations_changed = false;
    for action in &step.actions {
        match action {
            super::dock::coordinator::DockDispatchAction::DispatchMove(mv) => {
                place_async(mv.hwnd, mv.last_outer, mv.expected_topmost);
            }
            super::dock::coordinator::DockDispatchAction::RetryMove {
                hwnd, next_outer, ..
            } => {
                let topmost = inner
                    .dock_runtime
                    .queue
                    .active(*hwnd)
                    .and_then(|m| m.expected_topmost);
                place_async(*hwnd, *next_outer, topmost);
            }
            super::dock::coordinator::DockDispatchAction::MoveSettled {
                hwnd,
                layout_generation,
                landed,
                stale_generation: false,
                ..
            } if *layout_generation > 0 => {
                match super::dock::relayout::record_relayout_settlement(
                    &mut inner.dock_runtime,
                    raw_area,
                    &inner.dock_quarantined_exclusions,
                    *layout_generation,
                    *hwnd,
                    *landed,
                ) {
                    super::dock::relayout::RelayoutCommitOutcome::ReadyToCommit {
                        generation,
                        next_reservations,
                        ..
                    } => {
                        if inner
                            .replace_dock_reservations(generation, next_reservations)
                            .is_ok()
                        {
                            reservations_changed = true;
                        }
                    }
                    super::dock::relayout::RelayoutCommitOutcome::RollbackRequired { .. } => {
                        super::dock::relayout::abort_relayout_keeping_unresolved_protected(
                            &mut inner.dock_runtime,
                            raw_area,
                            &inner.dock_reservations,
                            &mut inner.dock_in_flight_reservations,
                            &inner.dock_quarantined_exclusions,
                            &mut inner.tiling_deferred_for_relayout,
                            None,
                        );
                        reservations_changed = true;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    if step.state_changed || reservations_changed || inner.dock_ownership.is_dirty() {
        flush_worker_side_effects(
            inner,
            notifier,
            sse_tx,
            last_synced_applied_zones,
            step.state_changed || reservations_changed,
        );
    }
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
            let mut running_cache = None;
            let notifier = Arc::new(notifier);

            // N4 startup sync: seed the native unsnap mirror (and the
            // applied-profile zones it now carries, N1) once, regardless
            // of the dirty flag; later syncs are dirty-gated below.
            let mut last_synced_applied_zones = inner.applied_zone_rects();
            notifier.sync_unsnap_mirror(&inner.unsnap_cache, last_synced_applied_zones.clone());
            inner.unsnap_cache.mark_synced();
            notifier.sync_dock_protected(inner.dock_protected_hwnds());
            inner.dock_ownership.mark_synced();
            loop {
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
                            run_dock_verification_tick(
                                &mut inner,
                                &notifier,
                                &sse_tx,
                                &mut last_synced_applied_zones,
                                now,
                            );
                            continue;
                        }
                        match rx.recv_timeout(deadline.saturating_duration_since(now)) {
                            Ok(cmd) => cmd,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                run_dock_verification_tick(
                                    &mut inner,
                                    &notifier,
                                    &sse_tx,
                                    &mut last_synced_applied_zones,
                                    Instant::now(),
                                );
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
                    flush_worker_side_effects(
                        &mut inner,
                        &notifier,
                        &sse_tx,
                        &mut last_synced_applied_zones,
                        emits_state_change,
                    );
                } else if inner.dock_ownership.is_dirty() {
                    // Backstop: even if a command failed after mutating dock_ownership,
                    // keep the native thread's authoritative protection set synced.
                    notifier.sync_dock_protected(inner.dock_protected_hwnds());
                    inner.dock_ownership.mark_synced();
                }
            }

            tracing::info!("command worker exiting");
            // Dropping `notifier` and `sse_tx` here stops all producers into the
            // native queue before main performs its final drain (§3.6 step 7).
            drop(notifier);
            drop(sse_tx);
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
            assert!(inner.dock_reservations.is_empty());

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
            assert!(inner.dock_reservations.is_empty());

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
            assert!(inner.dock_reservations.is_empty());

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

        inner.dock_ownership.claim_tentative(999, "slot-1", false).unwrap();
        assert!(inner.dock_ownership.is_dirty());

        flush_worker_side_effects(&mut inner, &notifier, &sse_tx, &mut last_zones, true);

        assert!(!inner.dock_ownership.is_dirty());
        let event = sse_rx.try_recv().expect("state-changed broadcast");
        assert!(event.contains("state-changed"));
    }

    #[test]
    fn worker_500_command_burst_does_not_starve_dock_verification() {
        use crate::core::dock::{ObservedWindowState, PendingMove};
        use crate::core::engine_core::Rect;
        use std::time::Duration;

        // Seed an active PendingMove whose next_verify_at is already due, then
        // simulate the worker's starvation-free loop receiving 500 back-to-back
        // commands: verification MUST run BEFORE draining all 500 commands.
        let mut inner = Inner::new(default_config());
        let (sse_tx, mut sse_rx) = broadcast::channel(16);
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(std::sync::OnceLock::new()));
        let mut last_zones = inner.applied_zone_rects();

        let target = Rect {
            x: 1520,
            y: 0,
            w: 400,
            h: 1040,
        };
        let t0 = Instant::now() - Duration::from_millis(200);
        let mv = PendingMove::new(1, 777, Rect { x: 0, y: 0, w: 400, h: 400 }, target, target, t0, 2);
        assert!(inner.dock_runtime.queue.enqueue(mv).is_some());

        let (tx, rx) = mpsc::channel::<Command>();
        for _ in 0..500 {
            let (reply_tx, _reply_rx) = oneshot::channel();
            tx.send(Command {
                payload: CommandPayload::StateGet,
                reply: reply_tx,
            })
            .unwrap();
        }
        drop(tx);

        let mut cmds_processed_before_verify = None;
        let mut cmds_processed = 0usize;
        let mut verify_ticks = 0usize;
        let mut sim_now = t0 + Duration::from_millis(40);

        loop {
            if let Some(deadline) = inner.dock_runtime.next_verify_at() {
                if sim_now >= deadline {
                    run_dock_verification_tick_with(
                        &mut inner,
                        &notifier,
                        &sse_tx,
                        &mut last_zones,
                        sim_now,
                        |_| Some(ObservedWindowState::rect_only(target)),
                        |_| crate::platform::win32::IdentityVerification::Match,
                        |_, _, _| {},
                    );
                    verify_ticks += 1;
                    if !inner.dock_runtime.has_pending_work() && cmds_processed_before_verify.is_none() {
                        cmds_processed_before_verify = Some(cmds_processed);
                    }
                    sim_now += Duration::from_millis(40);
                    continue;
                }
            }
            match rx.try_recv() {
                Ok(_cmd) => {
                    cmds_processed += 1;
                    sim_now += Duration::from_millis(5);
                }
                Err(_) => break,
            }
        }

        assert_eq!(cmds_processed, 500);
        assert!(verify_ticks >= 2, "expected at least 2 verification ticks");
        let before = cmds_processed_before_verify.expect("pending move must settle during burst");
        assert!(
            before < 50,
            "dock verification was starved: settled after {before} commands"
        );
        assert!(sse_rx.try_recv().is_ok(), "verification tick must flush state-changed");
    }
}
