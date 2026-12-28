//! The in-process bridge between GPUI (main thread) and the backend.
//!
//! Two foreground tasks, both stored in `AppServices` (never detached):
//! - the shutdown watcher: awaits the `stop` watch and quits the app;
//! - the bridge loop: forwards view commands to the worker, refreshes the
//!   snapshot on `state-changed`, and routes native `UiEvent`s.
//!
//! GPUI tasks borrow no tokio runtime: `tokio::sync` channels are plain
//! futures here. `tokio::time` is never used (no reactor on this thread).

use std::sync::mpsc as std_mpsc;

use gpui_kit::*;
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::api::commands::CommandPayload;
use crate::api::dto::StateSnapshot;
use crate::api::worker::Command;
use crate::api::ApiError;
use crate::core::contracts::ui::UiEvent;
use crate::core::ui_core::geometry::RectPct;
use crate::gui::state::{AppStore, ApplyDtoOrInactive, CanvasStore};

/// A view-originated command plus its answer channel. The bridge forwards
/// this oneshot sender straight into the worker `Command`, so the view's
/// own task awaits the result — no per-command bridge tasks, no extra
/// `cmd_tx` holders.
pub struct CommandRequest {
    pub payload: CommandPayload,
    pub reply: oneshot::Sender<Result<Value, ApiError>>,
}

/// Inputs for the bridge task. `events_rx` must already be subscribed
/// before this is spawned (subscribe → initial `StateGet` → loop).
///
/// `cmd_tx` is a shared slot: GPUI does not guarantee foreground-task
/// futures are dropped when the app quits, so the bridge's sender is
/// released explicitly from `on_app_quit` (see `gui::mod::bootstrap`)
/// instead of relying on task teardown to close the worker channel.
pub type BridgeCmdTx = std::sync::Arc<std::sync::Mutex<Option<std_mpsc::Sender<Command>>>>;

pub struct BridgeDeps {
    pub cmd_tx: BridgeCmdTx,
    pub events_rx: broadcast::Receiver<String>,
    pub to_ui_rx: mpsc::UnboundedReceiver<UiEvent>,
    pub cmd_requests_rx: mpsc::UnboundedReceiver<CommandRequest>,
    pub app_store: Entity<AppStore>,
    pub canvas_store: Entity<CanvasStore>,
}

/// Send a command through the shared bridge slot. Returns the command back
/// on failure (slot taken during app quit, or the worker channel closed) so
/// the caller can answer its waiter; `None` means sent.
fn send_command(slot: &BridgeCmdTx, cmd: Command) -> Option<Command> {
    let guard = slot.lock().unwrap_or_else(|p| p.into_inner());
    match guard.as_ref() {
        Some(sender) => match sender.send(cmd) {
            Ok(()) => None,
            Err(e) => Some(e.0),
        },
        None => Some(cmd),
    }
}

type RefreshReceiver = oneshot::Receiver<Result<Value, ApiError>>;

fn set_lost(store: &Entity<AppStore>, cx: &mut AsyncApp) {
    store.update(cx, |s, cx| s.set_lost(cx));
}

/// Start a snapshot refresh unless one is already in flight (then mark the
/// request pending so exactly one follow-up fetch happens).
fn request_refresh(
    cmd_tx: &BridgeCmdTx,
    app_store: &Entity<AppStore>,
    refresh_rx: &mut Option<RefreshReceiver>,
    refresh_pending: &mut bool,
    cx: &mut AsyncApp,
) {
    if refresh_rx.is_some() {
        *refresh_pending = true;
        return;
    }
    let (reply_tx, reply_rx) = oneshot::channel();
    let cmd = Command {
        payload: CommandPayload::StateGet,
        reply: reply_tx,
    };
    match send_command(cmd_tx, cmd) {
        None => *refresh_rx = Some(reply_rx),
        Some(_) => set_lost(app_store, cx),
    }
}

/// Spawn the shutdown watcher: quit the GPUI app when shutdown fires,
/// including the case where it already fired before this task ran.
pub fn spawn_watcher(app: &mut App, mut stop_rx: watch::Receiver<bool>) -> Task<()> {
    app.spawn(async move |cx| {
        // `changed()` would miss an already-fired shutdown (it only wakes
        // on the *next* change), so check the current value first.
        if !*stop_rx.borrow() {
            // Err = sender dropped, which also means shutting down.
            let _ = stop_rx.wait_for(|v| *v).await;
        }
        cx.update(|app| app.quit());
    })
}

/// Spawn the bridge loop task.
pub fn spawn_bridge(app: &mut App, deps: BridgeDeps) -> Task<()> {
    let BridgeDeps {
        cmd_tx,
        mut events_rx,
        mut to_ui_rx,
        mut cmd_requests_rx,
        app_store,
        canvas_store,
    } = deps;

    app.spawn(async move |cx| {
        let mut refresh_rx: Option<RefreshReceiver> = None;
        let mut refresh_pending = false;
        let mut events_dead = false;
        let mut to_ui_dead = false;
        let mut cmd_dead = false;
        // Profile-switch detection: selection is local canvas state and must
        // clear when the active profile changes (zone ids are per-profile
        // and collide across profiles).
        let mut last_profile: Option<String> = None;
        // Last apply-result sequence synced into the results panel
        // (Task 4.1): tray-originated applies surface here exactly like
        // toolbar applies.
        let mut last_apply_seq: u64 = 0;

        // Initial snapshot (the broadcast subscription already exists).
        request_refresh(&cmd_tx, &app_store, &mut refresh_rx, &mut refresh_pending, cx);

        loop {
            tokio::select! {
                biased;

                // --- in-flight StateGet reply (stored receiver arm) ---
                res = async {
                    match refresh_rx.as_mut() {
                        Some(rx) => Some(rx.await),
                        None => std::future::pending().await,
                    }
                } => {
                    refresh_rx = None;
                    match res {
                        Some(Ok(Ok(value))) => {
                            match serde_json::from_value::<StateSnapshot>(value) {
                                Ok(snapshot) => {
                                    let profile_changed = last_profile.is_some()
                                        && last_profile.as_deref()
                                            != Some(snapshot.draft.active_profile.as_str());
                                    last_profile =
                                        Some(snapshot.draft.active_profile.clone());
                                    let snapshot_rects: Vec<(i32, RectPct)> = snapshot
                                        .zones
                                        .iter()
                                        .map(|z| {
                                            (
                                                z.id,
                                                RectPct {
                                                    x: z.x,
                                                    y: z.y,
                                                    w: z.w,
                                                    h: z.h,
                                                },
                                            )
                                        })
                                        .collect();
                                    let apply_sync = (
                                        snapshot.last_apply_seq,
                                        snapshot.last_apply.clone(),
                                        snapshot.last_apply_inactive,
                                    );
                                    app_store.update(cx, |s, cx| s.apply_snapshot(snapshot, cx));
                                    if apply_sync.0 != last_apply_seq {
                                        last_apply_seq = apply_sync.0;
                                        cx.update(|app| {
                                            if let Some(results) = app
                                                .try_global::<crate::gui::services::AppServices>()
                                                .map(|s| s.apply_results.clone())
                                            {
                                                let (inactive, dto) =
                                                    (apply_sync.2, apply_sync.1.clone());
                                                results.update(app, |s, cx| {
                                                    if inactive {
                                                        s.apply =
                                                            Some(ApplyDtoOrInactive::Inactive);
                                                    } else if let Some(dto) = dto {
                                                        s.apply =
                                                            Some(ApplyDtoOrInactive::Applied(dto));
                                                    }
                                                    s.preview = None;
                                                    cx.notify();
                                                });
                                            }
                                            if let Some(dto) = &apply_sync.1 {
                                                if dto.failed > 0 {
                                                    crate::gui::commands::push_error(
                                                        app,
                                                        &format!(
                                                            "apply failed: {}",
                                                            dto.message
                                                        ),
                                                    );
                                                }
                                            }
                                        });
                                    }
                                    // A fresh snapshot supersedes optimistic
                                    // rects it already reflects; rects it does
                                    // not reflect yet (an unrelated/coalesced
                                    // refresh racing our commit) stay until
                                    // the committing snapshot lands or the
                                    // ack fails. Profile switches also clear
                                    // the local selection.
                                    let needs_canvas_update = profile_changed
                                        || !canvas_store
                                            .read_with(cx, |c, _cx| !c.optimistic.is_empty());
                                    if needs_canvas_update {
                                        canvas_store.update(cx, |c, cx| {
                                            if profile_changed {
                                                c.selected_zone = None;
                                            }
                                            c.optimistic.retain(|(id, rect)| {
                                                !snapshot_rects
                                                    .iter()
                                                    .any(|(sid, srect)| sid == id && srect == rect)
                                            });
                                            cx.notify();
                                        });
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!(error = %e, "snapshot parse failed");
                                    set_lost(&app_store, cx);
                                }
                            }
                        }
                        Some(Ok(Err(e))) => {
                            tracing::warn!(error = ?e, "StateGet failed");
                            set_lost(&app_store, cx);
                        }
                        // Sender dropped (worker died mid-refresh): clear the
                        // slot above already happened; do not retry until the
                        // next state-changed.
                        Some(Err(_)) => set_lost(&app_store, cx),
                        None => {}
                    }
                    if refresh_pending {
                        refresh_pending = false;
                        request_refresh(&cmd_tx, &app_store, &mut refresh_rx, &mut refresh_pending, cx);
                    }
                }

                // --- worker state-change broadcasts ---
                frame = async {
                    if events_dead {
                        std::future::pending().await
                    } else {
                        events_rx.recv().await
                    }
                } => {
                    match frame {
                        Ok(text) => {
                            if text.contains("state-changed") {
                                // Coalesce: drain everything pending, fetch once.
                                while events_rx.try_recv().is_ok() {}
                                request_refresh(&cmd_tx, &app_store, &mut refresh_rx, &mut refresh_pending, cx);
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            request_refresh(&cmd_tx, &app_store, &mut refresh_rx, &mut refresh_pending, cx);
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            events_dead = true;
                            set_lost(&app_store, cx);
                        }
                    }
                }

                // --- native thread events ---
                ev = async {
                    if to_ui_dead {
                        std::future::pending().await
                    } else {
                        to_ui_rx.recv().await
                    }
                } => {
                    match ev {
                        Some(UiEvent::FocusEditor { view }) => {
                            cx.update(|app| crate::gui::window::focus_or_open(app, view));
                        }
                        Some(UiEvent::ShutdownRequested) => {
                            cx.update(|app| app.quit());
                        }
                        Some(UiEvent::NativeReady) => {
                            // Registration is complete; re-fetch so the
                            // hotkey failure list is final.
                            request_refresh(&cmd_tx, &app_store, &mut refresh_rx, &mut refresh_pending, cx);
                        }
                        Some(UiEvent::DirtyConfirm {
                            profile,
                            intent,
                            worker_dirty,
                            reply,
                        }) => {
                            cx.update(|app| {
                                crate::gui::window::show_dirty_confirm(
                                    app,
                                    &profile,
                                    intent,
                                    worker_dirty,
                                    reply,
                                )
                            });
                        }
                        None => {
                            to_ui_dead = true;
                        }
                    }
                }

                // --- view-originated commands ---
                req = async {
                    if cmd_dead {
                        std::future::pending().await
                    } else {
                        cmd_requests_rx.recv().await
                    }
                } => {
                    match req {
                        Some(request) => {
                            let cmd = Command {
                                payload: request.payload,
                                reply: request.reply,
                            };
                            if let Some(cmd) = send_command(&cmd_tx, cmd) {
                                let _ = cmd.reply.send(Err(ApiError::Internal(
                                    "command worker unreachable".to_string(),
                                )));
                                set_lost(&app_store, cx);
                            }
                        }
                        None => {
                            cmd_dead = true;
                        }
                    }
                }
            }
        }
    })
}
