//! Profile panel helpers: guarded profile actions (prompts/confirmations)
//! and the compact profile thumbnail painter.

use gpui_kit::*;
use tokio::sync::oneshot;

use crate::api::commands::CommandPayload;
use crate::core::config::Profile;
use crate::gui::commands::{run_command, run_discardable};
use crate::gui::services::AppServices;

pub use crate::gui::widgets::profile_thumbnail;

/* ============================== actions ================================== */

pub fn select_profile(app: &mut App, name: &str) {
    run_discardable(
        app,
        CommandPayload::ProfileSelect {
            name: name.to_string(),
            discard_dirty: false,
        },
        CommandPayload::ProfileSelect {
            name: name.to_string(),
            discard_dirty: true,
        },
        name.to_string(),
        "select profile",
    );
}

pub fn load_profile(app: &mut App, name: &str) {
    run_discardable(
        app,
        CommandPayload::ProfileLoad {
            name: name.to_string(),
            discard_dirty: false,
        },
        CommandPayload::ProfileLoad {
            name: name.to_string(),
            discard_dirty: true,
        },
        name.to_string(),
        "load profile",
    );
}

pub fn apply_profile(app: &mut App, name: &str) {
    run_discardable(
        app,
        CommandPayload::ProfileApply {
            name: name.to_string(),
            discard_dirty: false,
        },
        CommandPayload::ProfileApply {
            name: name.to_string(),
            discard_dirty: true,
        },
        name.to_string(),
        "apply profile",
    );
}

pub fn create_profile(app: &mut App, name: String) {
    run_discardable(
        app,
        CommandPayload::ProfileCreate {
            name: name.clone(),
            discard_dirty: false,
        },
        CommandPayload::ProfileCreate {
            name: name.clone(),
            discard_dirty: true,
        },
        name,
        "create profile",
    );
}

// Rename / Duplicate / Delete mutate `draft.profiles` directly worker-side
// (no `guard_dirty`, history-backed so Ctrl+Z undoes them): they dispatch
// straight through, with no clean-draft confirm — unsaved edits in other
// profiles are preserved.
pub fn rename_profile(app: &mut App, name: String, new_name: String) {
    run_command(
        app,
        CommandPayload::ProfileRename { name, new_name },
        "rename profile",
    );
}

pub fn duplicate_profile(app: &mut App, name: String, new_name: String) {
    run_command(
        app,
        CommandPayload::ProfileDuplicate { name, new_name },
        "duplicate profile",
    );
}

pub fn delete_profile(app: &mut App, name: String) {
    run_command(
        app,
        CommandPayload::ProfileDelete { name },
        "delete profile",
    );
}

/* ============================= prompts ================================== */

/// Open the prompt dialog and run `then` with the entered value.
pub fn prompt_then(
    app: &mut App,
    window: &mut Window,
    title: &str,
    initial: &str,
    then: impl FnOnce(&mut App, String) + 'static,
) {
    let Some(dialogs) = app
        .try_global::<AppServices>()
        .map(|s| s.dialog_service.clone())
    else {
        return;
    };
    let rx = dialogs.update(app, |d, cx| d.show_prompt(title, initial, window, cx));
    app.spawn(async move |cx| {
        if let Ok(Some(value)) = rx.await {
            cx.update(move |app| then(app, value));
        }
    })
    .detach();
}

/// Open a confirmation and run `then` only if accepted.
pub fn confirm_then(
    app: &mut App,
    title: &str,
    description: &str,
    confirm_label: &str,
    destructive: bool,
    then: impl FnOnce(&mut App) + 'static,
) {
    let Some(dialogs) = app
        .try_global::<AppServices>()
        .map(|s| s.dialog_service.clone())
    else {
        return;
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    dialogs.update(app, |d, cx| {
        d.show_confirm(title, description, confirm_label, destructive, reply_tx, cx)
    });
    app.spawn(async move |cx| {
        if matches!(reply_rx.await, Ok(true)) {
            cx.update(move |app| then(app));
        }
    })
    .detach();
}

/// Empty-zone count helper for the panel subtitle.
pub fn zone_count(profile: &Profile) -> usize {
    profile.zones.len()
}

/// Dirty/profile guards shared with the panel.
pub fn reload_state(app: &mut App) {
    crate::gui::commands::refresh_state(app);
}
