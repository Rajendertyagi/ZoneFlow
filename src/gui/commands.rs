//! View-side command helpers: fire a command through the bridge and
//! surface failures as notifications.

use gpui_kit::component::notification::Notification;
use gpui_kit::component::WindowExt;
use gpui_kit::*;

use crate::api::commands::CommandPayload;
use crate::api::dto::{ApplyResultDto, PreviewDto, StateSnapshot};
use crate::gui::bridge::CommandRequest;
use crate::gui::services::AppServices;
use crate::gui::state::{ApplyDtoOrInactive, StatusTone};
use crate::ui_core::geometry::ZoneRect;
use crate::ui_core::selection::reconcile_selection;

/// Push an error notification through the editor window (no-op when no
/// window is open).
pub fn push_error(app: &mut App, message: &str) {
    set_status_message(app, message, StatusTone::Error);
    push_notification(app, Notification::error(message.to_string()));
}

/// Push an informational notification through the editor window.
pub fn push_info(app: &mut App, message: &str) {
    set_status_message(app, message, StatusTone::Neutral);
    push_notification(app, Notification::info(message.to_string()));
}

/// Mirror the latest notification into the status bar's message segment
/// (Task 7.2): shown until the next notification replaces it.
fn set_status_message(app: &mut App, message: &str, tone: StatusTone) {
    if let Some(services) = app.try_global::<AppServices>() {
        let store = services.app_store.clone();
        store.update(app, |s, cx| {
            s.last_status_message = Some((message.to_string(), tone));
            cx.notify();
        });
    }
}

fn push_notification(app: &mut App, notification: Notification) {
    let Some(handle) = app
        .try_global::<AppServices>()
        .and_then(|s| s.window_handle)
    else {
        return;
    };
    // Defer to the post-update effects phase: from a button handler the
    // window is temporarily taken out of the app map mid-update, so a
    // direct `handle.update` fails with "window not found" and the toast
    // would silently drop (Task 4.3-D). Deferred, it lands the same frame.
    app.defer(move |app| {
        let _ = handle.update(app, |_, window, cx| {
            window.push_notification(notification, cx);
        });
    });
}

/// Send a command and surface failure as an error notification.
///
/// The task is detached on purpose: it holds only a `cmd_requests_tx`
/// clone (never the worker sender — the bridge releases its own in
/// `on_app_quit`), so it cannot leak a worker join.
pub fn run_command(app: &mut App, payload: CommandPayload, what: &'static str) {
    // Settings Apply is a one-shot form submit with no other visible result,
    // so its success announces itself; other commands show their effect in
    // the refreshed snapshot/panels and stay silent on success.
    let announce_settings_saved = matches!(payload, CommandPayload::SettingsApply { .. });
    let Some(tx) = app
        .try_global::<AppServices>()
        .map(|s| s.cmd_requests_tx.clone())
    else {
        return;
    };
    app.spawn(async move |cx| {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if tx
            .send(CommandRequest {
                payload,
                reply: reply_tx,
            })
            .is_err()
        {
            cx.update(|app| push_error(app, &format!("{what} failed: unavailable")));
            return;
        }
        match reply_rx.await {
            Ok(Ok(_)) => {
                if announce_settings_saved {
                    cx.update(|app| push_info(app, "Settings saved."));
                }
            }
            Ok(Err(e)) => {
                let message = format!("{what} failed: {e}");
                cx.update(|app| push_error(app, &message));
            }
            Err(_) => {
                cx.update(|app| push_error(app, &format!("{what} failed: worker unreachable")));
            }
        }
    })
    .detach();
}

/// Fetch the authoritative snapshot and apply it to the AppStore (read-only
/// commands such as the inspector's Console refresh).
///
/// Every caller is user-initiated (Console Refresh, Settings Reload, the
/// wizard's post-apply refresh; `profiles::reload_state` currently has no
/// callers), so a failure toasts once per click instead of leaving stale
/// state silently on screen (Task 4.3-A). There are no periodic/internal
/// callers, so this cannot spam.
pub fn refresh_state(app: &mut App) {
    let Some(tx) = app
        .try_global::<AppServices>()
        .map(|s| s.cmd_requests_tx.clone())
    else {
        push_error(app, "refresh failed: not connected");
        return;
    };
    app.spawn(async move |cx| {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if tx
            .send(CommandRequest {
                payload: CommandPayload::StateGet,
                reply: reply_tx,
            })
            .is_err()
        {
            cx.update(|app| push_error(app, "refresh failed: worker unreachable"));
            return;
        }
        match reply_rx.await {
            Ok(Ok(value)) => match serde_json::from_value::<StateSnapshot>(value) {
                Ok(snapshot) => {
                    if let Some(store) = cx
                        .update(|app| app.try_global::<AppServices>().map(|s| s.app_store.clone()))
                    {
                        store.update(cx, |s, cx| s.apply_snapshot(snapshot, cx));
                    }
                }
                Err(e) => {
                    let message = format!("refresh failed: {e}");
                    cx.update(move |app| push_error(app, &message));
                }
            },
            Ok(Err(e)) => {
                let message = format!("refresh failed: {e}");
                cx.update(move |app| push_error(app, &message));
            }
            Err(_) => cx.update(|app| push_error(app, "refresh failed: worker unreachable")),
        }
    })
    .detach();
}

/// Undo/redo with post-history selection reconciliation (plan §6.10): after
/// the command succeeds, fetch a fresh snapshot and reconcile the canvas
/// selection against it (the bridge applies the same snapshot
/// independently; applying it twice is idempotent).
pub fn run_history(app: &mut App, payload: CommandPayload) {
    let Some((tx, canvas_store)) = app
        .try_global::<AppServices>()
        .map(|s| (s.cmd_requests_tx.clone(), s.canvas_store.clone()))
    else {
        return;
    };
    app.spawn(async move |cx| {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let sent = tx
            .send(CommandRequest {
                payload,
                reply: reply_tx,
            })
            .is_ok();
        match (sent, reply_rx.await) {
            (true, Ok(Ok(_))) => {}
            _ => {
                cx.update(|app| push_error(app, "undo/redo failed"));
                return;
            }
        }

        let (tx2, rx2) = tokio::sync::oneshot::channel();
        let sent = tx
            .send(CommandRequest {
                payload: CommandPayload::StateGet,
                reply: tx2,
            })
            .is_ok();
        if !sent {
            return;
        }
        if let Ok(Ok(value)) = rx2.await {
            if let Ok(snapshot) = serde_json::from_value::<StateSnapshot>(value) {
                let zones: Vec<ZoneRect> = snapshot.zones.iter().map(ZoneRect::from).collect();
                let backend_selected = snapshot.selected_zone;
                canvas_store.update(cx, |c, cx| {
                    c.selected_zone =
                        reconcile_selection(&zones, backend_selected, c.selected_zone);
                    cx.notify();
                });
            }
        }
    })
    .detach();
}

/// Send a command and hand the raw result to `on_value` on the GPUI thread.
///
/// `on_value` is invoked **exactly once on every path**: reply received,
/// reply channel dropped, bridge send failure, or the `AppServices` global
/// (and its sender) unavailable — the failure paths pass an `Err`. Callers
/// may therefore treat the callback as the single settlement point for
/// whatever state they set up before dispatching. Note the
/// services-unavailable path invokes `on_value` synchronously, before this
/// function returns.
pub fn run_command_capture(
    app: &mut App,
    payload: CommandPayload,
    on_value: impl FnOnce(&mut App, Result<serde_json::Value, crate::api::ApiError>) + 'static,
) {
    let Some(tx) = app
        .try_global::<AppServices>()
        .map(|s| s.cmd_requests_tx.clone())
    else {
        on_value(
            app,
            Err(crate::api::ApiError::Internal(
                "command worker unreachable".to_string(),
            )),
        );
        return;
    };
    app.spawn(async move |cx| {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if tx
            .send(CommandRequest {
                payload,
                reply: reply_tx,
            })
            .is_err()
        {
            cx.update(move |app| {
                on_value(
                    app,
                    Err(crate::api::ApiError::Internal(
                        "command worker unreachable".to_string(),
                    )),
                )
            });
            return;
        }
        let result = match reply_rx.await {
            Ok(r) => r,
            Err(_) => Err(crate::api::ApiError::Internal(
                "command worker unreachable".to_string(),
            )),
        };
        cx.update(move |app| on_value(app, result));
    })
    .detach();
}

/// Store an apply/preview reply value into the results panel. Returns
/// `true` when the value was a recognised apply/preview result (inactive
/// marker included); `false` for plain `{ok: true}`-style replies, which
/// callers handle as before (no panel change, no toast).
pub(crate) fn store_apply_result(app: &mut App, value: serde_json::Value) -> bool {
    let Some(results) = app
        .try_global::<AppServices>()
        .map(|s| s.apply_results.clone())
    else {
        return false;
    };
    if value.get("inactive").and_then(serde_json::Value::as_bool) == Some(true) {
        results.update(app, |s, cx| {
            s.apply = Some(ApplyDtoOrInactive::Inactive);
            s.preview = None;
            cx.notify();
        });
        true
    } else if let Ok(apply) = serde_json::from_value::<ApplyResultDto>(value.clone()) {
        results.update(app, |s, cx| {
            s.apply = Some(ApplyDtoOrInactive::Applied(apply));
            s.preview = None;
            cx.notify();
        });
        true
    } else if let Ok(preview) = serde_json::from_value::<PreviewDto>(value) {
        results.update(app, |s, cx| {
            s.preview = Some(preview);
            cx.notify();
        });
        true
    } else {
        false
    }
}

/// Settle a finished apply/preview reply: store it for the results panel
/// (or announce a plain success), or toast the error via `Display`.
fn settle_apply(app: &mut App, result: Result<serde_json::Value, crate::api::ApiError>) {
    match result {
        Ok(value) => {
            if !store_apply_result(app, value) {
                push_info(app, "Operation completed.");
            }
        }
        Err(e) => push_error(app, &format!("operation failed: {e}")),
    }
}

/// Send one command through the bridge and await its reply. `Err(())`
/// means the bridge/worker was unreachable (send failure or dropped reply).
async fn dispatch_apply(
    tx: &tokio::sync::mpsc::UnboundedSender<CommandRequest>,
    payload: CommandPayload,
) -> Result<Result<serde_json::Value, crate::api::ApiError>, ()> {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    tx.send(CommandRequest {
        payload,
        reply: reply_tx,
    })
    .map_err(|_| ())?;
    reply_rx.await.map_err(|_| ())
}

/// Apply / Launch & Arrange / Preview: stores the typed result for the
/// results panel (an inactive marker included) or toasts the error.
///
/// Apply and Launch & Arrange guard the dirty draft worker-side
/// (`guard_dirty`): on `DirtyState` the user is offered Save / Discard /
/// Cancel through the shared dirty-confirm dialog (Task 4.2) — Save
/// persists then retries clean, Discard retries with `discard_dirty`
/// (the draft reverts worker-side, so Launch & Arrange launches from the
/// last saved state, exactly like profile-row Discard), Cancel aborts
/// with the draft untouched. Preview is a read-only dry-run over the
/// draft and never guards, so it passes straight through.
pub fn run_apply(app: &mut App, payload: CommandPayload) {
    let Some((tx, dialogs)) = app
        .try_global::<AppServices>()
        .map(|s| (s.cmd_requests_tx.clone(), s.dialog_service.clone()))
    else {
        return;
    };
    let launch = matches!(payload, CommandPayload::LaunchArrange { .. });
    let discardable = matches!(
        payload,
        CommandPayload::Apply { .. } | CommandPayload::LaunchArrange { .. }
    );
    let retry_payload = move |discard_dirty: bool| {
        if launch {
            CommandPayload::LaunchArrange { discard_dirty }
        } else {
            CommandPayload::Apply { discard_dirty }
        }
    };
    app.spawn(async move |cx| {
        let first = match dispatch_apply(&tx, payload).await {
            Ok(result) => result,
            Err(()) => {
                cx.update(|app| push_error(app, "operation failed: worker unreachable"));
                return;
            }
        };
        if !matches!(first, Err(crate::api::ApiError::DirtyState)) || !discardable {
            cx.update(|app| settle_apply(app, first));
            return;
        }
        // Dirty draft: confirm via the shared dirty dialog, then retry.
        let (confirm_tx, confirm_rx) = tokio::sync::oneshot::channel();
        dialogs.update(cx, |d, cx| {
            d.show_dirty(
                String::new(),
                crate::host::DirtyIntent::Apply,
                confirm_tx,
                cx,
            )
        });
        let outcome = confirm_rx
            .await
            .unwrap_or(crate::host::DirtyOutcome::Cancel);
        let retry = match outcome {
            crate::host::DirtyOutcome::Save => {
                match dispatch_apply(&tx, CommandPayload::Save).await {
                    Ok(Ok(_)) => retry_payload(false),
                    Ok(Err(e)) => {
                        let message = format!("save failed: {e}");
                        cx.update(move |app| push_error(app, &message));
                        return;
                    }
                    Err(()) => {
                        cx.update(|app| push_error(app, "save failed: worker unreachable"));
                        return;
                    }
                }
            }
            crate::host::DirtyOutcome::Discard => retry_payload(true),
            crate::host::DirtyOutcome::Cancel => return,
        };
        match dispatch_apply(&tx, retry).await {
            Ok(result) => cx.update(|app| settle_apply(app, result)),
            Err(()) => cx.update(|app| push_error(app, "operation failed: worker unreachable")),
        }
    })
    .detach();
}

/// Run a command that may answer 409 (dirty draft): confirm, then retry with
/// the discard variant. Used for profile load/select/apply.
pub fn run_discardable(
    app: &mut App,
    payload: CommandPayload,
    retry: CommandPayload,
    what: &'static str,
) {
    let Some((tx, dialogs)) = app
        .try_global::<AppServices>()
        .map(|s| (s.cmd_requests_tx.clone(), s.dialog_service.clone()))
    else {
        return;
    };
    app.spawn(async move |cx| {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if tx
            .send(CommandRequest {
                payload,
                reply: reply_tx,
            })
            .is_err()
        {
            cx.update(|app| push_error(app, "profile action failed: worker unreachable"));
            return;
        }
        match reply_rx.await {
            // ProfileApply replies carry per-zone outcomes: surface them
            // in the results panel exactly like toolbar Apply (Task 4.1).
            // Select/Load replies ({ok:true}) don't parse as apply results
            // and remain silent, as before.
            Ok(Ok(value)) => {
                cx.update(|app| {
                    let _ = store_apply_result(app, value);
                });
            }
            Ok(Err(crate::api::ApiError::DirtyState)) => {
                let (confirm_tx, confirm_rx) = tokio::sync::oneshot::channel();
                dialogs.update(cx, |d, cx| {
                    d.show_confirm(
                        "Unsaved changes",
                        "The selected profile has unsaved changes. Discard them to continue?",
                        "Discard",
                        true,
                        confirm_tx,
                        cx,
                    )
                });
                if matches!(confirm_rx.await, Ok(true)) {
                    let (retry_tx, retry_rx) = tokio::sync::oneshot::channel();
                    match tx.send(CommandRequest {
                        payload: retry,
                        reply: retry_tx,
                    }) {
                        Ok(()) => match retry_rx.await {
                            Ok(Ok(value)) => {
                                cx.update(|app| {
                                    let _ = store_apply_result(app, value);
                                });
                            }
                            Ok(Err(e)) => {
                                let message = format!("retry failed: {e}");
                                cx.update(move |app| push_error(app, &message));
                            }
                            Err(_) => {
                                cx.update(|app| push_error(app, "retry failed: worker unreachable"))
                            }
                        },
                        Err(_) => {
                            cx.update(|app| push_error(app, "retry failed: worker unreachable"))
                        }
                    }
                }
            }
            Ok(Err(e)) => {
                let message = format!("{what} failed: {e}");
                cx.update(move |app| push_error(app, &message));
            }
            Err(_) => {
                cx.update(|app| push_error(app, "worker unreachable"));
            }
        }
    })
    .detach();
}

/// Run a command that needs a clean draft: if dirty, confirm, revert, then run.
pub fn run_with_revert_if_dirty(app: &mut App, payload: CommandPayload, what: &'static str) {
    let dirty = app
        .try_global::<AppServices>()
        .and_then(|s| {
            s.app_store
                .read(app)
                .snapshot
                .as_ref()
                .map(|snap| snap.dirty)
        })
        .unwrap_or(false);
    if !dirty {
        run_command(app, payload, what);
        return;
    }
    let Some((tx, dialogs)) = app
        .try_global::<AppServices>()
        .map(|s| (s.cmd_requests_tx.clone(), s.dialog_service.clone()))
    else {
        return;
    };
    app.spawn(async move |cx| {
        let (confirm_tx, confirm_rx) = tokio::sync::oneshot::channel();
        dialogs.update(cx, |d, cx| {
            d.show_confirm(
                "Unsaved changes",
                "This operation needs a clean draft; your unsaved changes will be discarded.",
                "Discard",
                true,
                confirm_tx,
                cx,
            )
        });
        if !matches!(confirm_rx.await, Ok(true)) {
            return;
        }
        let (revert_tx, revert_rx) = tokio::sync::oneshot::channel();
        if tx
            .send(CommandRequest {
                payload: CommandPayload::Revert,
                reply: revert_tx,
            })
            .is_err()
        {
            cx.update(|app| push_error(app, "revert failed: worker unreachable"));
            return;
        }
        if !matches!(revert_rx.await, Ok(Ok(_))) {
            cx.update(|app| push_error(app, "revert failed; operation cancelled"));
            return;
        }
        let (op_tx, op_rx) = tokio::sync::oneshot::channel();
        if tx
            .send(CommandRequest {
                payload,
                reply: op_tx,
            })
            .is_err()
        {
            let message = format!("{what} failed: worker unreachable");
            cx.update(move |app| push_error(app, &message));
            return;
        }
        match op_rx.await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                let message = format!("{what} failed: {e}");
                cx.update(move |app| push_error(app, &message));
            }
            Err(_) => {
                let message = format!("{what} failed: worker unreachable");
                cx.update(move |app| push_error(app, &message));
            }
        }
    })
    .detach();
}
