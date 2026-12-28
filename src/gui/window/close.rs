use super::options::{open_editor_window, OpenMode};
use super::*;

use crate::gui::settings::SettingsForm;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseDecision {
    Minimize,
    Exit,
}

/// The live settings form registered by the open window, if any.
fn live_settings_form(app: &App) -> Option<Entity<SettingsForm>> {
    app.try_global::<AppServices>()
        .and_then(|s| s.settings_form.clone())
}

/// Resume global hotkeys if a capture is active (Task P2), for paths
/// with no `Window` in hand. Idempotent: the form helper no-ops when
/// no capture is active, so overlapping exit paths (close flow,
/// minimize, window-closed observer) resume exactly once.
fn resume_capture_if_any(app: &mut App) {
    if let Some(form) = live_settings_form(app) {
        form.update(app, |f, cx| f.resume_hotkeys_if_capturing(cx));
    }
}

/// Cancel an active capture with a `Window` in hand (Task P2),
/// restoring the row's pre-capture text as well as resuming.
fn cancel_capture_if_any(window: &mut Window, app: &mut App) {
    if let Some(form) = live_settings_form(app) {
        form.update(app, |f, cx| f.cancel_capture_if_capturing(window, cx));
    }
}

/// Cancel/resume an active capture at the start of the close flow
/// (Task P2): try the tracked window handle first so the row text is
/// restored before pending values are read; fall back to a
/// resume-only when there is no handle (harness, already-closed
/// window) or the handle update fails (window mid-update in a
/// should-close/click handler — those callers cancel with their own
/// `Window` first, so this is only a safety net there).
pub(crate) fn cancel_capture_for_close(app: &mut App) {
    let (form, handle) = match app.try_global::<AppServices>() {
        Some(s) => (s.settings_form.clone(), s.window_handle),
        None => return,
    };
    let Some(form) = form else {
        return;
    };
    if !form.read(app).is_capturing() {
        return;
    }
    let mut cancelled = false;
    if let Some(handle) = handle {
        cancelled = handle
            .update(app, |_, window, cx| {
                form.update(cx, |f, cx| f.cancel_capture_if_capturing(window, cx));
            })
            .is_ok();
    }
    if !cancelled {
        form.update(app, |f, cx| f.resume_hotkeys_if_capturing(cx));
    }
}

/// Show the tray dirty-draft confirmation, opening the window first if
/// needed. On any failure the request is answered Cancel (`false`).
///
/// Exit intent is decided here (Task 1.6): the GUI is the only side that
/// can see unapplied form edits, so when the worker probe is clean AND
/// the live form has nothing pending, answer proceed (`true`) immediately
/// — no dialog and no window open/flash. Any other combination (worker
/// dirty, form pending, or form validation error) falls through to the
/// Exit dialog, whose Save & exit surfaces validation errors visibly.
pub fn show_dirty_confirm(
    app: &mut App,
    profile: &str,
    intent: crate::contracts::ui::DirtyIntent,
    worker_dirty: bool,
    reply: oneshot::Sender<crate::contracts::ui::DirtyOutcome>,
) {
    let (is_open, is_opening, dialog_service, replacing_close) = {
        let Some(s) = app.try_global::<AppServices>() else {
            let _ = reply.send(crate::contracts::ui::DirtyOutcome::Cancel);
            return;
        };
        let replacing_close = matches!(
            s.dialog_service.read(app).current.as_ref(),
            Some(crate::gui::state::DialogState::Close)
        );
        let (is_open, is_opening, dialog_service) =
            (s.window_open, s.window_opening, s.dialog_service.clone());
        // Exit auto-proceed decision needs the form read while `s` is live.
        let form_clean_exit = intent == crate::contracts::ui::DirtyIntent::Exit
            && !worker_dirty
            && match &s.settings_form {
                Some(form) => {
                    matches!(form.read(app).pending_close_values(app), Ok(None))
                }
                None => true,
            };
        if form_clean_exit {
            let _ = reply.send(crate::contracts::ui::DirtyOutcome::Discard);
            return;
        }
        (is_open, is_opening, dialog_service, replacing_close)
    };
    // Replacing the close dialog dismisses the close state machine: re-arm
    // it so a later close request is not vetoed forever.
    if replacing_close {
        app.global_mut::<AppServices>().close_in_progress = false;
    }
    if is_open {
        dialog_service.update(app, |d, cx| {
            d.show_dirty(profile.to_string(), intent, reply, cx)
        });
        return;
    }
    if is_opening {
        // Phase 1: an async open is in flight. Register a waiter; the
        // completion task drains it (Ok → show, Err → Cancel). The reply
        // is never dropped without an answer.
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.global_mut::<AppServices>().open_waiters.push(tx);
        spawn_dirty_waiter(app, rx, profile.to_string(), intent, reply, dialog_service);
        return;
    }
    // Neither open nor opening: start the open FIRST. A synchronous Err
    // (services not ready) answers Cancel immediately with no waiter ever
    // registered. On Ok the waiter is pushed right after spawn — the
    // completion cannot resolve before this turn returns (single GPUI
    // thread), so the drain still reaches it.
    if open_editor_window(app, OpenMode::Normal).is_err() {
        let _ = reply.send(crate::contracts::ui::DirtyOutcome::Cancel);
        return;
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.global_mut::<AppServices>().open_waiters.push(tx);
    spawn_dirty_waiter(app, rx, profile.to_string(), intent, reply, dialog_service);
}

/// Await one open-completion waiter, then show the dirty dialog — but only
/// if the window is still open and the app is not exiting when the waiter
/// wakes (it may have closed between drain and wake). Every path answers
/// the reply exactly once.
fn spawn_dirty_waiter(
    app: &mut App,
    rx: tokio::sync::oneshot::Receiver<Result<(), String>>,
    profile: String,
    intent: crate::contracts::ui::DirtyIntent,
    reply: oneshot::Sender<crate::contracts::ui::DirtyOutcome>,
    dialog_service: Entity<crate::gui::state::DialogService>,
) {
    app.spawn(async move |cx| match rx.await {
        Ok(Ok(())) => {
            cx.update(|app| {
                let window_ready = app
                    .try_global::<AppServices>()
                    .map(|s| s.window_open && !s.exiting)
                    .unwrap_or(false);
                if window_ready {
                    dialog_service.update(app, |d, cx| d.show_dirty(profile, intent, reply, cx));
                } else {
                    let _ = reply.send(crate::contracts::ui::DirtyOutcome::Cancel);
                }
            });
        }
        _ => {
            let _ = reply.send(crate::contracts::ui::DirtyOutcome::Cancel);
        }
    })
    .detach();
}

/// Shared cleanup for a destroyed current/provisional window (Phase 1):
/// the existing window-closed observer bookkeeping verbatim, PLUS opening
/// cleanup (clear `window_opening`, bump the generation, drop `open_task`
/// — cancelling any pending async open — and drain `open_waiters` with
/// Err("window closed")).
///
/// Identity contract: `closing_id` must match the currently stored
/// handle's id (provisional handles count — the builder stores them
/// before any close can be dispatched). A mismatch or no stored handle
/// is a complete no-op, so a stale window's close can neither poison a
/// newer in-flight open nor clear live state. This helper owns ALL
/// clearing; callers must not clear handle/open flags themselves first.
pub(crate) fn cleanup_closed_window(app: &mut App, closing_id: WindowId) {
    let (dialog_service, canvas_store, settings_form, current_id) = {
        let Some(s) = app.try_global::<AppServices>() else {
            return;
        };
        (
            s.dialog_service.clone(),
            s.canvas_store.clone(),
            s.settings_form.clone(),
            s.window_handle.map(|h| h.window_id()),
        )
    };
    if current_id != Some(closing_id) {
        return;
    }
    // Task P2: a capture active when the window dies suspended
    // every global hotkey; resume before the form is dropped
    // below so the tray-running app is never left hotkey-less.
    // No Window survives here, so this is resume-only (the form
    // is dropped right after and never renders again).
    if let Some(form) = settings_form {
        form.update(app, |f, cx| f.resume_hotkeys_if_capturing(cx));
    }
    dialog_service.update(app, |d, _cx| d.resolve_all());
    // A drag in flight when the window dies must not survive into the
    // recreated window as a stuck preview.
    canvas_store.update(app, |c, cx| {
        c.interaction = None;
        c.hover = None;
        c.context_menu = None;
        c.merge_source = None;
        c.merge_armed = false;
        cx.notify();
    });
    let waiters = {
        let s = app.global_mut::<AppServices>();
        s.window_open = false;
        s.window_handle = None;
        s.appearance_sub = None;
        s.close_in_progress = false;
        // The destroyed window's form must not be read as pending edits by
        // a later close (e.g. tray exit while minimized); a recreated
        // window registers its fresh form in RootView::new.
        s.settings_form = None;
        // Opening cleanup: dropping `open_task` cancels the pending
        // async open (sole cancellation mechanism); the generation bump
        // makes any already-resumed completion stale.
        s.window_opening = false;
        s.open_generation = s.open_generation.wrapping_add(1);
        s.open_task = None;
        std::mem::take(&mut s.open_waiters)
    };
    for waiter in waiters {
        let _ = waiter.send(Err("window closed".to_string()));
    }
}

/// Register the app-level window-closed observer exactly once. Clears window
/// bookkeeping and resolves any open dialog (answers Cancel) so no reply
/// channel or stale handle survives a destroyed window. Identity-match
/// only: a stale window's close is a complete no-op (see
/// `cleanup_closed_window`).
pub fn register_window_closed_observer(app: &mut App) -> Subscription {
    app.on_window_closed(|app, window_id| {
        cleanup_closed_window(app, window_id);
    })
}

/* ============================ close flow ================================= */

/// `WM_CLOSE` handler. Always vetoes (`false`) except for a real exit, and
/// drives the close state machine instead.
pub(crate) fn handle_should_close(window: &mut Window, app: &mut App) -> bool {
    let (action, lost) = {
        let Some(s) = app.try_global::<AppServices>() else {
            return true;
        };
        if s.exiting {
            // Already exiting (async save in flight): veto; the save task
            // triggers quit when it completes.
            return false;
        }
        if s.close_in_progress {
            return false;
        }
        let store = s.app_store.read(app);
        (store.close_action(), store.is_lost())
    };
    app.global_mut::<AppServices>().close_in_progress = true;

    if lost {
        // Worker unreachable: skip persist/save and stop directly. Veto the
        // close; the impending app quit tears the window down.
        cancel_capture_if_any(window, app);
        let shutdown = {
            let s = app.global_mut::<AppServices>();
            s.exiting = true;
            s.shutdown.clone()
        };
        shutdown.trigger();
        app.quit();
        return false;
    }

    match action {
        CloseAction::Minimize => {
            // Task P2: cancel with this Window so the row text is
            // restored before `finish_close` reads pending values;
            // the Ask branch below deliberately does not cancel
            // (the window stays open behind the dialog).
            cancel_capture_if_any(window, app);
            finish_close(app, CloseDecision::Minimize, None);
            false
        }
        CloseAction::Exit => {
            cancel_capture_if_any(window, app);
            begin_exit(app, None);
            false
        }
        CloseAction::Ask => {
            let dialog_service = app.global::<AppServices>().dialog_service.clone();
            dialog_service.update(app, |d, cx| d.show_close(cx));
            false
        }
    }
}

/// Begin exit: persist (when `persist` is `Some`), save, then trigger
/// shutdown and quit. Idempotent via the `exiting` flag.
pub fn begin_exit(app: &mut App, persist: Option<CloseAction>) {
    match app.try_global::<AppServices>() {
        Some(s) if !s.exiting => {}
        _ => return,
    }
    app.global_mut::<AppServices>().exiting = true;
    finish_close(app, CloseDecision::Exit, persist);
}

/// Shared async tail of every close decision: apply any pending form edits
/// (Task 1.5-B), optional persist, then Save, then minimize (destroy +
/// remember bounds) or trigger + quit. Skipped entirely when the worker is
/// unreachable (`Lost`), in which case exit still works and minimize still
/// happens.
/// One dispatch+reply step of the close sequence; `true` means aborted
/// (send failed, reply channel dropped, or the worker answered an error).
async fn close_step(
    cmd_requests_tx: &tokio::sync::mpsc::UnboundedSender<CommandRequest>,
    payload: CommandPayload,
) -> bool {
    let (reply_tx, rx) = oneshot::channel();
    if cmd_requests_tx
        .send(CommandRequest {
            payload,
            reply: reply_tx,
        })
        .is_err()
    {
        return true;
    }
    !matches!(rx.await, Ok(Ok(_)))
}

fn finish_close(app: &mut App, decision: CloseDecision, persist: Option<CloseAction>) {
    // Task P2: never enter the async close sequence (which ends in
    // minimize-to-tray or exit) with a capture still suspending every
    // global hotkey. Cancelling here — before pending values are
    // read — also keeps the capturing row's "Press keys…" placeholder
    // out of the pending hotkey map when the window cancel lands.
    cancel_capture_for_close(app);
    let (shutdown, cmd_requests_tx, mut auto_start, lost, pending_result, window_handle) = {
        let Some(s) = app.try_global::<AppServices>() else {
            return;
        };
        let store = s.app_store.read(app);
        let auto_start = store
            .snapshot
            .as_ref()
            .map(|snap| snap.draft.auto_start)
            .unwrap_or(false);
        // Live form edits that differ from the snapshot (Task 1.5-B): read
        // synchronously while the window (and thus the form) is alive.
        // Skipped when Lost — the worker is unreachable and the close
        // proceeds directly, exactly as before.
        let pending_result = if store.is_lost() {
            Ok(None)
        } else {
            match &s.settings_form {
                Some(form) => form.read(app).pending_close_values(app),
                None => Ok(None),
            }
        };
        (
            s.shutdown.clone(),
            s.cmd_requests_tx.clone(),
            auto_start,
            store.is_lost(),
            pending_result,
            s.window_handle,
        )
    };
    // Persist window bounds now (Task F9): the window is still alive
    // and bounds cannot change during the async close sequence.
    if let Some(handle) = window_handle {
        if let Ok(bounds) = handle.update(app, |_, window, _| window.window_bounds()) {
            crate::gui::window_prefs::persist_window_bounds(&bounds);
        }
    }
    let pending = match pending_result {
        Ok(pending) => pending,
        Err(message) => {
            abort_close(app, &format!("{message}. Close aborted. Try again."));
            return;
        }
    };
    let pending_settings = pending.as_ref().and_then(|p| p.settings.clone());
    let pending_profile_hotkeys: Vec<(String, String)> = pending
        .as_ref()
        .map(|p| p.profile_hotkeys.clone())
        .unwrap_or_default();
    let pending_hotkeys = pending.and_then(|p| p.hotkeys);
    // The persist step below writes auto_start from the snapshot; when
    // the form's pending values are being applied first, persist must carry
    // those instead or it would revert them straight back.
    if let Some((_, options)) = &pending_settings {
        auto_start = options.auto_start;
    }

    let task = app.spawn(async move |cx| {
        // Apply any pending form edits, then persist, then Save; abort the
        // close on any failure (plan §5.2): `abort_close` toasts, re-arms
        // the guards, and reopens the close dialog so the user can retry
        // or cancel. Never minimize/exit.
        let mut aborted = false;
        if !lost {
            if let Some((settings, options)) = pending_settings {
                aborted = close_step(
                    &cmd_requests_tx,
                    CommandPayload::SettingsApply { settings, options },
                )
                .await;
            }
            if !aborted {
                if let Some(hotkeys) = pending_hotkeys {
                    aborted =
                        close_step(&cmd_requests_tx, CommandPayload::HotkeysSet { hotkeys }).await;
                }
            }
            if !aborted {
                for (name, binding) in pending_profile_hotkeys {
                    aborted = close_step(
                        &cmd_requests_tx,
                        CommandPayload::SetProfileHotkey { name, binding },
                    )
                    .await;
                    if aborted {
                        break;
                    }
                }
            }
            if !aborted {
                if let Some(action) = persist {
                    aborted = close_step(
                        &cmd_requests_tx,
                        CommandPayload::AppOptionsSet {
                            options: AppOptionsDto {
                                auto_start,
                                close_action: action,
                                ..Default::default()
                            },
                        },
                    )
                    .await;
                }
            }
            if !aborted {
                aborted = close_step(&cmd_requests_tx, CommandPayload::Save).await;
            }
        }
        if aborted {
            tracing::warn!(decision = ?decision, "close aborted: persist/save failed");
            cx.update(|app| abort_close(app, "Could not save settings; close aborted. Try again."));
            return;
        }

        match decision {
            CloseDecision::Exit => {
                shutdown.trigger();
                cx.update(|app| app.quit());
            }
            CloseDecision::Minimize => {
                cx.update(minimize_via_handle);
            }
        }
    });
    app.global_mut::<AppServices>().exit_task = Some(task);
}

/// Abort tail of the close flow after a persist/Save failure. The dialog
/// buttons dismiss the close dialog *before* the async persist+Save runs,
/// so aborting must not just re-arm the flags silently: tell the user, and
/// reopen the close dialog so they can retry Minimize/Exit or Cancel
/// instead of facing a vanished dialog. `exiting` clears so a retry can
/// re-enter `begin_exit`; `close_in_progress` stays set because the
/// reopened dialog now owns the state machine (its Cancel/button handlers
/// clear it, exactly as after `handle_should_close` first showed it). The
/// window was vetoed and never closed, so it simply stays open.
fn abort_close(app: &mut App, message: &str) {
    push_error(app, message);
    let Some(s) = app.try_global::<AppServices>() else {
        return;
    };
    let dialog_service = s.dialog_service.clone();
    app.global_mut::<AppServices>().exiting = false;
    app.global_mut::<AppServices>().close_in_progress = true;
    dialog_service.update(app, |d, cx| d.show_close(cx));
}

/// Minimize with a `Window` in hand (dialog buttons, Lost-state paths):
/// capture bounds, destroy the window, clear bookkeeping.
pub fn minimize_current(window: &mut Window, app: &mut App) {
    // Task P2: destroying the window drops the form; cancel any
    // active capture first so global hotkeys are resumed, not left
    // suspended in the tray.
    cancel_capture_if_any(window, app);
    let bounds = window.window_bounds();
    let closing_id = window.window_handle().window_id();
    window.remove_window();
    if app.try_global::<AppServices>().is_some() {
        let (handle_none, opening) = {
            let s = app.global::<AppServices>();
            (s.window_handle.is_none(), s.window_opening)
        };
        if handle_none && !opening {
            // Harness case (gui-test windows have no tracked handle and
            // no open in flight): keep the existing clears verbatim and
            // do NOT call the helper (there is no closing id to match).
            let s = app.global_mut::<AppServices>();
            // Only keep restorable bounds in memory too (Task P3): a
            // degenerate placement must not replace the last good one.
            // (The sidecar persist above the old code is already skipped
            // on handle-None.)
            if crate::gui::window_prefs::persistable_prefs(&bounds).is_some() {
                s.last_window_bounds = Some(bounds);
            }
            s.window_open = false;
            s.window_handle = None;
            s.close_in_progress = false;
            return;
        }
        {
            let s = app.global_mut::<AppServices>();
            // Persist sidecar (Task F9) only for the tracked production
            // window (harness windows have no handle and must not write).
            if s.window_handle.is_some() {
                crate::gui::window_prefs::persist_window_bounds(&bounds);
            }
            // Only keep restorable bounds in memory too (Task P3): a
            // degenerate placement must not replace the last good one.
            if crate::gui::window_prefs::persistable_prefs(&bounds).is_some() {
                s.last_window_bounds = Some(bounds);
            }
        }
        // The helper owns all clearing (incl. opening cleanup) and
        // identity-checks `closing_id` against the still-stored
        // current/provisional handle.
        cleanup_closed_window(app, closing_id);
    }
}

/// Minimize from an async task (no `Window` borrow): go through the stored
/// handle. A stale handle is cleared and treated as already minimized.
fn minimize_via_handle(app: &mut App) {
    let Some(handle) = app
        .try_global::<AppServices>()
        .and_then(|s| s.window_handle)
    else {
        // No window to destroy, but a capture may still be active
        // (Task P2): resume so the tray app is never hotkey-less.
        // No closing id exists, so the cleanup helper is NOT called
        // (opening state untouched — pre-builder there is no window).
        resume_capture_if_any(app);
        return;
    };
    let closing_id = handle.window_id();
    let form = live_settings_form(app);
    let bounds = handle.update(app, |_, window, cx| {
        // Task P2: cancel with the window before destroying it, so
        // the resume lands even if the closed observer never fires.
        if let Some(form) = &form {
            form.update(cx, |f, cx| f.cancel_capture_if_capturing(window, cx));
        }
        let bounds = window.window_bounds();
        window.remove_window();
        bounds
    });
    match bounds {
        Ok(bounds) => {
            // Handle existed (production path): persist sidecar (Task F9).
            crate::gui::window_prefs::persist_window_bounds(&bounds);
            {
                let s = app.global_mut::<AppServices>();
                if crate::gui::window_prefs::persistable_prefs(&bounds).is_some() {
                    s.last_window_bounds = Some(bounds);
                }
            }
            // The helper owns all clearing (incl. opening cleanup) and
            // identity-checks `closing_id` against the still-stored
            // current/provisional handle.
            cleanup_closed_window(app, closing_id);
        }
        Err(_) => {
            // Stale handle: the window is already gone, so the observer
            // may have dropped the form without resuming (Task P2).
            resume_capture_if_any(app);
            // Full cleanup only when the stale id is still the stored
            // handle (window gone but services still point at it);
            // otherwise a different current window owns the state and
            // must be left untouched.
            let stored_id = app
                .try_global::<AppServices>()
                .and_then(|s| s.window_handle)
                .map(|h| h.window_id());
            if stored_id == Some(closing_id) {
                cleanup_closed_window(app, closing_id);
            }
        }
    }
}

/* ========================= dialog actions ================================ */

/// Dismiss the current dialog UI without touching close state-machine
/// flags. Used when transitioning from the close dialog into an async
/// close action (minimize/exit), where `close_in_progress`/`exiting` must
/// stay set until the action completes or aborts.
fn dismiss_dialog(app: &mut App) {
    if let Some(s) = app.try_global::<AppServices>() {
        let dialog_service = s.dialog_service.clone();
        dialog_service.update(app, |d, _cx| d.resolve_all());
    }
}

/// Close dialog "Cancel": dismiss and re-arm the close state machine.
pub fn close_dialog_cancel(app: &mut App) {
    dismiss_dialog(app);
    if app.try_global::<AppServices>().is_some() {
        app.global_mut::<AppServices>().close_in_progress = false;
    }
}

/// Close dialog "Minimize to tray" (with the remember switch applied).
/// `close_in_progress` stays set across the async persist+Save so a second
/// close request cannot re-enter; it clears on minimize completion or on
/// abort.
pub fn close_dialog_minimize(window: &mut Window, app: &mut App) {
    let (remember, lost) = {
        let Some(s) = app.try_global::<AppServices>() else {
            return;
        };
        let editor = s.editor_store.read(app);
        let store = s.app_store.read(app);
        (editor.close_remember, store.is_lost())
    };
    // Task P2: minimizing to the tray ends any active capture.
    cancel_capture_if_any(window, app);
    dismiss_dialog(app);
    if lost {
        minimize_current(window, app);
        return;
    }
    let persist = if remember {
        Some(CloseAction::Minimize)
    } else {
        Some(CloseAction::Ask)
    };
    finish_close(app, CloseDecision::Minimize, persist);
}

/// Close dialog "Exit" (with the remember switch applied).
pub fn close_dialog_exit(app: &mut App) {
    let (remember, lost) = {
        let Some(s) = app.try_global::<AppServices>() else {
            return;
        };
        let editor = s.editor_store.read(app);
        let store = s.app_store.read(app);
        (editor.close_remember, store.is_lost())
    };
    dismiss_dialog(app);
    if lost {
        let shutdown = {
            let s = app.global_mut::<AppServices>();
            s.exiting = true;
            s.shutdown.clone()
        };
        shutdown.trigger();
        app.quit();
        return;
    }
    let persist = if remember {
        Some(CloseAction::Exit)
    } else {
        Some(CloseAction::Ask)
    };
    begin_exit(app, persist);
}

#[cfg(all(test, feature = "gui-test"))]
mod tests {
    use super::{finish_close, show_dirty_confirm, CloseDecision};
    use crate::config::CloseAction;
    use crate::contracts::ui::DirtyIntent;
    use crate::gui::services::AppServices;
    use crate::gui::state::DialogState;
    use gpui_kit::AppContext;
    use tokio::sync::oneshot;

    /// Task 1.3 regression (#23): when the close flow's persist/Save cannot
    /// be dispatched (dead bridge channel here), `finish_close` must abort
    /// *visibly*: clear `exiting`, keep `close_in_progress` set, and reopen
    /// the close dialog so Minimize/Exit can be retried or Cancelled. The
    /// old abort only re-armed flags and logged — the dialog dismissed by
    /// the button handler stayed gone. (The toast itself needs a window
    /// handle to deliver to and is a no-op in this harness; the reopened
    /// dialog is the observable retry affordance.)
    #[gpui_kit::test]
    fn finish_close_abort_reopens_close_dialog(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let dialog_service = window.update(|_, app| {
            // A command channel whose receiver is already gone: the
            // persist dispatch fails immediately, like a torn-down bridge.
            let (cmd_requests_tx, cmd_requests_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
            drop(cmd_requests_rx);
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            let dialog_service = app.new(|_| crate::gui::state::DialogService::new());
            let app_store = app.new(|_| crate::gui::state::AppStore::new());
            let editor_store = app.new(|_| crate::gui::state::EditorStore::new());
            let canvas_store = app.new(|cx| crate::gui::state::CanvasStore::new(cx));
            let apply_results = app.new(|_| crate::gui::state::ApplyResultsStore::default());
            let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
            app.set_global(AppServices {
                app_store,
                editor_store,
                dialog_service: dialog_service.clone(),
                canvas_store,
                apply_results,
                resizable_state,
                cmd_requests_tx,
                to_ui_tx,
                shutdown,
                startup_failed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                bridge_task: None,
                shutdown_task: None,
                exit_task: None,
                quit_subscription: None,
                window_closed_sub: None,
                appearance_sub: None,
                window_open: true,
                window_handle: None,
                // Mid-close state as the dialog buttons leave it: exit in
                // flight, dialog already dismissed.
                close_in_progress: true,
                exiting: true,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            finish_close(app, CloseDecision::Exit, Some(CloseAction::Exit));
            dialog_service
        });
        window.run_until_parked();
        window.update(|_, app| {
            let s = app.global::<AppServices>();
            assert!(
                !s.exiting,
                "abort must clear exiting so a retry can re-enter"
            );
            assert!(
                s.close_in_progress,
                "the reopened dialog owns the state machine"
            );
            assert!(
                matches!(dialog_service.read(app).current, Some(DialogState::Close)),
                "abort must reopen the close dialog for retry/cancel"
            );
        });
    }

    /// Task 1.5-B: pending form edits are applied through the normal
    /// `SettingsApply` path before the close persist+Save, and the persist
    /// step carries the form's values (not the stale snapshot's), so
    /// closing never silently reverts an autostart/close-action edit. The
    /// form was synced at grid_cols=12; the store snapshot then moved to
    /// grid_cols=9 without a resync, making the live form dirty against
    /// the current snapshot.
    #[gpui_kit::test]
    fn finish_close_applies_pending_form_values_before_persist(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let recorded = window.update(|window, app| {
            let snap = |grid_cols: u32| {
                let mut inner = crate::api::state::Inner::new(crate::config::default_config());
                inner.draft.settings.grid_cols = grid_cols;
                inner.state_snapshot(
                    crate::api::dto::RectDto {
                        x: 0,
                        y: 0,
                        w: 1,
                        h: 1,
                    },
                    &crate::system::HotkeyFailures::default(),
                    false,
                )
            };
            let snap_form = snap(12);
            let snap_store = snap(9);

            // Live bridge channel with a pump that records payloads and
            // answers Ok, like the real bridge forwarding to the worker.
            let (cmd_requests_tx, mut cmd_requests_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorded_pump = recorded.clone();
            app.spawn(async move |_cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    recorded_pump
                        .lock()
                        .unwrap()
                        .push(format!("{:?}", req.payload));
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();

            let app_store = app.new(|_| crate::gui::state::AppStore::new());
            app_store.update(app, |s, _cx| s.snapshot = Some(snap_form.clone()));
            let form = app
                .new(|cx| crate::gui::settings::SettingsForm::new(window, cx, app_store.clone()));
            form.update(app, |f, cx| f.sync(Some(&snap_form), window, cx));
            // Snapshot moves on without the form resyncing: grid_cols 12
            // (form) vs 9 (store) makes the form dirty against the baseline.
            app_store.update(app, |s, _cx| s.snapshot = Some(snap_store));

            let dialog_service = app.new(|_| crate::gui::state::DialogService::new());
            let editor_store = app.new(|_| crate::gui::state::EditorStore::new());
            let canvas_store = app.new(|cx| crate::gui::state::CanvasStore::new(cx));
            let apply_results = app.new(|_| crate::gui::state::ApplyResultsStore::default());
            let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
            app.set_global(AppServices {
                app_store,
                editor_store,
                dialog_service,
                canvas_store,
                apply_results,
                resizable_state,
                cmd_requests_tx,
                to_ui_tx,
                shutdown,
                startup_failed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                bridge_task: None,
                shutdown_task: None,
                exit_task: None,
                quit_subscription: None,
                window_closed_sub: None,
                appearance_sub: None,
                window_open: true,
                window_handle: None,
                close_in_progress: true,
                exiting: false,
                last_window_bounds: None,
                settings_form: Some(form),
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            finish_close(app, CloseDecision::Minimize, Some(CloseAction::Exit));
            recorded
        });
        window.run_until_parked();
        let recorded = recorded.lock().unwrap();
        assert_eq!(
            recorded.len(),
            3,
            "expected SettingsApply + persist + Save, got: {recorded:?}"
        );
        assert!(
            recorded[0].contains("SettingsApply") && recorded[0].contains("grid_cols: 12"),
            "pending form values must apply first, with the form's grid_cols: {}",
            recorded[0]
        );
        assert!(
            recorded[1].contains("AppOptionsSet") && recorded[1].contains("close_action: Exit"),
            "persist must carry the close action: {}",
            recorded[1]
        );
        assert!(
            recorded[2].contains("Save"),
            "Save must run last: {}",
            recorded[2]
        );
    }

    /// Task P2 regression: closing to the tray (the `finish_close`
    /// Minimize path) while a hotkey capture is active must clear the
    /// capture and resume global hotkeys exactly once — the window is
    /// destroyed by the minimize, so without a resume the app would
    /// keep running in the tray with every global hotkey suspended
    /// until restart. The harness window has no tracked handle, so
    /// this exercises the resume-only fallback (the form is dropped
    /// by the window-closed observer right after a real minimize).
    #[gpui_kit::test]
    fn finish_close_minimize_resumes_hotkeys_when_capturing(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let (recorded, form) = window.update(|window, app| {
            gpui_kit::init(app);
            let inner = crate::api::state::Inner::new(crate::config::default_config());
            let snap = inner.state_snapshot(
                crate::api::dto::RectDto {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1040,
                },
                &crate::system::HotkeyFailures::default(),
                false,
            );

            let (cmd_requests_tx, mut cmd_requests_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorded_pump = recorded.clone();
            app.spawn(async move |_cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    recorded_pump
                        .lock()
                        .unwrap()
                        .push(format!("{:?}", req.payload));
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();

            let app_store = app.new(|_| crate::gui::state::AppStore::new());
            app_store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
            let form = app
                .new(|cx| crate::gui::settings::SettingsForm::new(window, cx, app_store.clone()));
            form.update(app, |f, cx| f.sync(Some(&snap), window, cx));

            let dialog_service = app.new(|_| crate::gui::state::DialogService::new());
            let editor_store = app.new(|_| crate::gui::state::EditorStore::new());
            let canvas_store = app.new(|cx| crate::gui::state::CanvasStore::new(cx));
            let apply_results = app.new(|_| crate::gui::state::ApplyResultsStore::default());
            let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
            app.set_global(AppServices {
                app_store,
                editor_store,
                dialog_service,
                canvas_store,
                apply_results,
                resizable_state,
                cmd_requests_tx,
                to_ui_tx,
                shutdown,
                startup_failed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                bridge_task: None,
                shutdown_task: None,
                exit_task: None,
                quit_subscription: None,
                window_closed_sub: None,
                appearance_sub: None,
                window_open: true,
                window_handle: None,
                close_in_progress: true,
                exiting: false,
                last_window_bounds: None,
                settings_form: Some(form.clone()),
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });

            // Arm capture on a Hotkeys row (suspends global hotkeys).
            form.update(app, |f, cx| {
                f.start_capture(
                    crate::gui::settings::CaptureTarget::Global("profile_1".to_string()),
                    window,
                    cx,
                )
            });
            assert!(
                form.read(app).is_capturing(),
                "capture must be active before the close"
            );
            recorded.lock().unwrap().clear();

            finish_close(app, CloseDecision::Minimize, None);
            (recorded.clone(), form)
        });
        window.run_until_parked();
        assert!(
            !window.update(|_, app| form.read(app).is_capturing()),
            "close-to-tray while capturing must clear the capture"
        );
        {
            let recorded = recorded.lock().unwrap();
            assert_eq!(
                recorded
                    .iter()
                    .filter(|p| p.contains("HotkeysResume"))
                    .count(),
                1,
                "close-to-tray while capturing must resume global hotkeys exactly once: {recorded:?}"
            );
        }

        // Second close pass: capture is already cleared, so no second
        // resume may fire.
        window.update(|_, app| {
            finish_close(app, CloseDecision::Minimize, None);
        });
        window.run_until_parked();
        let recorded = recorded.lock().unwrap();
        assert_eq!(
            recorded
                .iter()
                .filter(|p| p.contains("HotkeysResume"))
                .count(),
            1,
            "a repeated close must not resume a second time: {recorded:?}"
        );
    }

    /// Task 1.6: `show_dirty_confirm` is the GUI exit decider. Both-clean
    /// (worker probe clean + no pending form values) answers proceed
    /// immediately with no dialog and no window open; a dirty form, a
    /// dirty worker, or a form validation error falls through to the Exit
    /// dialog instead of silently discarding edits.
    #[gpui_kit::test]
    fn exit_confirm_decides_without_dialog_only_when_both_clean(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        window.update(|window, app| {
            gpui_kit::init(app);
            let snap = |grid_cols: u32, snap_points: Vec<f32>| {
                let mut inner = crate::api::state::Inner::new(crate::config::default_config());
                inner.draft.settings.grid_cols = grid_cols;
                inner.draft.settings.snap_points = snap_points;
                inner.state_snapshot(
                    crate::api::dto::RectDto {
                        x: 0,
                        y: 0,
                        w: 1,
                        h: 1,
                    },
                    &crate::system::HotkeyFailures::default(),
                    false,
                )
            };
            let snap8 = snap(12, vec![25.0, 50.0, 75.0]);
            let snap3 = snap(9, vec![25.0, 50.0, 75.0]);
            let snap_invalid = snap(12, vec![]);

            let (cmd_requests_tx, _cmd_requests_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            let app_store = app.new(|_| crate::gui::state::AppStore::new());
            app_store.update(app, |s, _cx| s.snapshot = Some(snap8.clone()));
            let form = app
                .new(|cx| crate::gui::settings::SettingsForm::new(window, cx, app_store.clone()));
            form.update(app, |f, cx| f.sync(Some(&snap8), window, cx));
            let dialog_service = app.new(|_| crate::gui::state::DialogService::new());
            let editor_store = app.new(|_| crate::gui::state::EditorStore::new());
            let canvas_store = app.new(|cx| crate::gui::state::CanvasStore::new(cx));
            let apply_results = app.new(|_| crate::gui::state::ApplyResultsStore::default());
            let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
            app.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store,
                dialog_service: dialog_service.clone(),
                canvas_store,
                apply_results,
                resizable_state,
                cmd_requests_tx,
                to_ui_tx,
                shutdown,
                startup_failed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                bridge_task: None,
                shutdown_task: None,
                exit_task: None,
                quit_subscription: None,
                window_closed_sub: None,
                appearance_sub: None,
                // Closed-window registration state: no form, no flash allowed.
                window_open: false,
                window_handle: None,
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });

            // Both clean, window closed: proceed immediately, no dialog,
            // and the window must not be opened.
            let (tx, mut rx) = oneshot::channel();
            show_dirty_confirm(app, "", DirtyIntent::Exit, false, tx);
            assert_eq!(
                rx.try_recv(),
                Ok(crate::contracts::ui::DirtyOutcome::Discard)
            );
            assert!(dialog_service.read(app).current.is_none());
            assert!(
                !app.global::<AppServices>().window_open,
                "both-clean exit must not flash/open the window"
            );

            // Form clean but registered, worker clean: still auto-proceed.
            app.global_mut::<AppServices>().settings_form = Some(form.clone());
            let (tx, mut rx) = oneshot::channel();
            show_dirty_confirm(app, "", DirtyIntent::Exit, false, tx);
            assert_eq!(
                rx.try_recv(),
                Ok(crate::contracts::ui::DirtyOutcome::Discard)
            );
            assert!(dialog_service.read(app).current.is_none());

            // From here the dialog cases run with the window "open" so the
            // harness does not need to create a second real window.
            app.global_mut::<AppServices>().window_open = true;

            // Worker clean but form dirty (store moved to grid_cols=9, form at 12):
            // the Exit dialog must show and the reply must stay pending.
            app_store.update(app, |s, _cx| s.snapshot = Some(snap3.clone()));
            let (tx, mut rx) = oneshot::channel();
            show_dirty_confirm(app, "", DirtyIntent::Exit, false, tx);
            assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
            assert!(matches!(
                dialog_service.read(app).current,
                Some(DialogState::DirtyConfirm {
                    intent: DirtyIntent::Exit,
                    ..
                })
            ));

            // Worker dirty alone (form resynced clean) also shows the dialog.
            form.update(app, |f, cx| f.sync(Some(&snap3), window, cx));
            let (tx, mut rx) = oneshot::channel();
            show_dirty_confirm(app, "", DirtyIntent::Exit, true, tx);
            assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
            assert!(matches!(
                dialog_service.read(app).current,
                Some(DialogState::DirtyConfirm {
                    intent: DirtyIntent::Exit,
                    ..
                })
            ));

            // Form validation error (empty snap points seeded into the
            // form): not auto-proceed — the dialog shows so Save & exit
            // surfaces the validation problem instead of exiting silently.
            app_store.update(app, |s, _cx| s.snapshot = Some(snap_invalid.clone()));
            form.update(app, |f, cx| f.sync(Some(&snap_invalid), window, cx));
            let (tx, mut rx) = oneshot::channel();
            show_dirty_confirm(app, "", DirtyIntent::Exit, false, tx);
            assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
            assert!(matches!(
                dialog_service.read(app).current,
                Some(DialogState::DirtyConfirm {
                    intent: DirtyIntent::Exit,
                    ..
                })
            ));
        });
    }
}
