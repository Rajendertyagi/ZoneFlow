//! GPUI-side state entities: the authoritative snapshot mirror, editor-local
//! UI state, and the dialog service.
//!
//! The command worker stays authoritative; [`AppStore`] only mirrors its
//! `StateSnapshot` for rendering. Local form drafts live in the views and
//! are editing buffers, exactly as in the Svelte app.

use gpui_kit::*;
use tokio::sync::oneshot;

use crate::api::dto::{ApplyResultDto, PreviewDto, StateSnapshot};
use crate::core::config::CloseAction;
use crate::core::contracts::ui::{DirtyIntent, View};
use crate::core::engine_core::SharedBoundary;
use crate::core::ui_core::geometry::{Axis2, Edge, RectPct, ZoneRect};
use crate::core::ui_core::templates::TemplateId;

mod app_store;
mod canvas_store;
mod dialog;
mod editor_store;

pub use app_store::{AppStore, ConnectionState, StatusTone};
pub use canvas_store::{
    ApplyDtoOrInactive, ApplyResultsStore, CanvasMode, CanvasStore, ContextMenuState, Interaction,
};
pub use dialog::{DialogService, DialogState};
pub use editor_store::{EditorStore, PickerTarget};
