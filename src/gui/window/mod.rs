//! GPUI window lifecycle: open/recreate, tray focus, the close state
//! machine (veto → ask/minimize/exit), and the dirty-confirm dialog entry
//! point used by the bridge.
//!
//! All of this runs on the GPUI main thread. Nothing here joins threads or
//! blocks; the async persist+save sequence runs in a stored task.

use gpui_kit::*;
use tokio::sync::oneshot;

use crate::api::commands::CommandPayload;
use crate::api::dto::AppOptionsDto;
use crate::core::config::CloseAction;
use crate::core::contracts::ui::View;
use crate::gui::bridge::CommandRequest;
use crate::gui::commands::push_error;
use crate::gui::services::AppServices;
use crate::gui::shell::RootView;

mod close;
mod options;

/// Tray/second-instance focus may switch views away from Hotkeys
/// (Task P2): cancel any active capture there too.
pub(crate) use close::cancel_capture_for_close;
/// Caption-bar Close routes through the exact OS-close veto path
/// (Task 7.4 #52): same handler `on_window_should_close` registered.
pub(crate) use close::handle_should_close;
pub use close::{
    begin_exit, close_dialog_cancel, close_dialog_exit, close_dialog_minimize, minimize_current,
    register_window_closed_observer, show_dirty_confirm,
};
pub use options::{focus_or_open, open_editor_window, OpenMode};
