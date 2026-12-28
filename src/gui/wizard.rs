//! Layout wizard: applies a template to the active profile as ONE
//! worker-side batch command (`WizardApply`, Task 4.5) — atomic
//! (validate-all-then-mutate) with a single undo entry, replacing the
//! old sequential ZoneUpdate/Delete/Create sequence that could leave a
//! half-applied layout behind on mid-sequence failure.

use gpui_kit::*;

use crate::api::commands::CommandPayload;
use crate::api::dto::ZoneDto;
use crate::api::ApiError;
use crate::core::ui_core::geometry::blank_zone;
use crate::core::ui_core::templates::{
    count_assigned_zones_to_remove, template_label, template_rects,
};
use crate::gui::bridge::CommandRequest;
use crate::gui::commands::{push_error, push_info, refresh_state};
use crate::gui::profiles::confirm_then;
use crate::gui::services::AppServices;

/// Apply the wizard's current template. Reads the selections from
/// `EditorStore` and the zones from `AppStore`, confirms an
/// assignment-losing replace if needed, then dispatches the single
/// atomic `WizardApply` batch.
pub fn apply_wizard(app: &mut App) {
    let Some((editor_store, app_store)) = app
        .try_global::<AppServices>()
        .map(|s| (s.editor_store.clone(), s.app_store.clone()))
    else {
        push_error(app, "Still loading — not connected yet.");
        return;
    };
    let (template, cols, rows, replace) = {
        let e = editor_store.read(app);
        (
            e.wizard_template,
            e.wizard_cols,
            e.wizard_rows,
            e.wizard_replace,
        )
    };
    let Some(existing) = app_store
        .read(app)
        .snapshot
        .as_ref()
        .map(|s| s.zones.clone())
    else {
        push_error(app, "Still loading — not connected yet.");
        return;
    };

    let rects = template_rects(template, cols, rows);
    if rects.is_empty() {
        return;
    }
    let zones: Vec<ZoneDto> = rects
        .iter()
        .enumerate()
        .map(|(i, r)| blank_zone(*r, &template_label(template, i)))
        .collect();

    let keep_id = existing.first().map(|z| z.id);
    let assigned = keep_id
        .map(|id| count_assigned_zones_to_remove(&existing, id))
        .unwrap_or(0);

    if replace && assigned > 0 {
        confirm_then(
            app,
            "Replace assigned zones?",
            &format!(
                "This template will delete {assigned} assigned zone{}. You can undo this afterwards with Undo. Continue?",
                if assigned == 1 { "" } else { "s" }
            ),
            "Replace zones",
            true,
            move |app| {
                spawn_apply(app, zones, replace);
            },
        );
    } else {
        spawn_apply(app, zones, replace);
    }
}

/// Dispatch the single atomic batch and surface the outcome: success
/// closes the wizard; failure keeps it open with the worker's actual
/// error text (the worker also records an error log line).
fn spawn_apply(app: &mut App, zones: Vec<ZoneDto>, replace: bool) {
    let Some((tx, editor_store)) = app
        .try_global::<AppServices>()
        .map(|s| (s.cmd_requests_tx.clone(), s.editor_store.clone()))
    else {
        push_error(app, "Still loading — not connected yet.");
        return;
    };
    if editor_store.read(app).wizard_busy {
        return;
    }
    editor_store.update(app, |e, cx| {
        e.wizard_busy = true;
        cx.notify();
    });
    app.spawn(async move |cx| {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let result = match tx.send(CommandRequest {
            payload: CommandPayload::WizardApply { zones, replace },
            reply: reply_tx,
        }) {
            Ok(()) => match reply_rx.await {
                Ok(result) => result,
                Err(_) => Err(ApiError::Internal("worker unreachable".to_string())),
            },
            Err(_) => Err(ApiError::Internal("worker unreachable".to_string())),
        };

        cx.update(move |app| {
            let failed = result.is_err();
            editor_store.update(app, |e, cx| {
                e.wizard_busy = false;
                if !failed {
                    e.wizard_open = false;
                }
                cx.notify();
            });
            match result {
                Ok(_) => push_info(app, "Template applied."),
                Err(e) => push_error(app, &format!("Template failed: {e}")),
            }
            refresh_state(app);
        });
    })
    .detach();
}
