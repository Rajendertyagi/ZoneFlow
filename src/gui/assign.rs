//! Guarded app assignment (D3).
//!
//! `ZoneAssign` resets every application-specific rule of the zone, so any
//! assignment that would destroy non-default rules must be confirmed first.
//! The confirmation rides the app's dialog service; the command is sent only
//! after a `true` reply, and `on_done` runs only after a successful assignment.

use gpui_kit::*;

use crate::api::commands::CommandPayload;
use crate::api::dto::AssignDto;
use crate::core::ui_core::workflow::needs_replace_confirmation;
use crate::gui::bridge::CommandRequest;
use crate::gui::commands::{push_error, push_info};
use crate::gui::services::AppServices;

/// Assign an app without a completion callback.
pub fn assign_app_guarded(app: &mut App, zone_id: i32, spec: AssignDto) {
    assign_app_guarded_with(app, zone_id, spec, |_| {});
}

/// Assign (or replace) an app on a zone. If the zone has non-default rules, a
/// replace confirmation is shown first. `on_done` runs on the GPUI thread only
/// after the worker accepted the assignment (so callers can close a dialog
/// without losing context on cancel/failure).
pub fn assign_app_guarded_with(
    app: &mut App,
    zone_id: i32,
    spec: AssignDto,
    on_done: impl FnOnce(&mut App) + 'static,
) {
    let Some((zone, dialog_service, cmd_requests_tx)) = app.try_global::<AppServices>().map(|s| {
        (
            s.app_store
                .read(app)
                .snapshot
                .as_ref()
                .and_then(|snap| snap.zones.iter().find(|z| z.id == zone_id).cloned()),
            s.dialog_service.clone(),
            s.cmd_requests_tx.clone(),
        )
    }) else {
        return;
    };

    let needs_confirm = zone
        .as_ref()
        .map(needs_replace_confirmation)
        .unwrap_or(false);
    let label = zone
        .as_ref()
        .map(|z| {
            if !z.label.is_empty() {
                z.label.clone()
            } else if !z.exe.is_empty() {
                z.exe.clone()
            } else {
                format!("zone {zone_id}")
            }
        })
        .unwrap_or_else(|| format!("zone {zone_id}"));

    app.spawn(async move |cx| {
        if needs_confirm {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            dialog_service.update(cx, |d, cx| d.show_replace(label, reply_tx, cx));
            if !matches!(reply_rx.await, Ok(true)) {
                cx.update(|app| {
                    push_info(app, "Assignment cancelled — the zone is unchanged.");
                });
                return;
            }
        }

        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if cmd_requests_tx
            .send(CommandRequest {
                payload: CommandPayload::ZoneAssign { id: zone_id, spec },
                reply: reply_tx,
            })
            .is_err()
        {
            cx.update(|app| push_error(app, "assign app failed: worker unreachable"));
            return;
        }
        match reply_rx.await {
            Ok(Ok(_)) => {
                cx.update(move |app| on_done(app));
            }
            Ok(Err(e)) => {
                let message = format!("assign app failed: {e}");
                cx.update(move |app| push_error(app, &message));
            }
            Err(_) => {
                cx.update(|app| push_error(app, "assign app failed: worker unreachable"));
            }
        }
    })
    .detach();
}
