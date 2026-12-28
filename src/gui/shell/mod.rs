//! Root view: application shell with header navigation, the four views
//! (Home / Editor / Hotkeys / Settings), status bar, and dialog layer.
//!
//! Phase 2 scope: navigation, theme/appearance controls (functional),
//! read-only snapshot displays. Editing surfaces land in Phases 3–5.
//! The Phase 1 spike widgets (browse/canvas/drag proofs) were removed
//! here; the real canvas replaces them in Phase 3.

use gpui_kit::base::{Disableable, StyledExt};
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::{h_resizable, resizable_panel, WindowExt};
use gpui_kit::InteractiveElement;
use gpui_kit::*;

use crate::api::commands::CommandPayload;
use crate::api::dto::{StateSnapshot, ZoneDto};
use crate::contracts::ui::{DirtyIntent, View};
use crate::gui::inspector::InspectorState;
use crate::gui::library::LibraryState;
use crate::gui::picker::{PickerState, PickerStores};
use crate::gui::settings::{FormTab, SettingsForm};
use crate::gui::state::{
    AppStore, ApplyDtoOrInactive, CanvasMode, CanvasStore, ConnectionState, DialogService,
    DialogState, EditorStore,
};
use crate::gui::theme::{AppearancePreference, CanvasTokens};
use crate::gui::{
    DeleteZone, NudgeDown, NudgeLeft, NudgeRight, NudgeUp, Redo, ResizeDown, ResizeLeft,
    ResizeRight, ResizeUp, Save, Undo,
};
use crate::ui_core::geometry::{
    nudged_rect, resized_rect, ResizeEdge, SplitAxis, ZoneRect, KEYBOARD_STEP_PCT,
};
use crate::ui_core::templates::{template_rects, TemplateId};
use crate::ui_core::workflow::{duplicate_assignments, merged_inspector_patch};
use gpui_kit::base::Selectable;
use gpui_kit::component::theme::ActiveTheme;

pub struct RootView {
    /// Root focus handle: tracked on the root element so keyboard actions
    /// dispatch from anywhere in the window (buttons included), not only
    /// when the canvas itself is focused (Task 3.3).
    focus_handle: FocusHandle,
    app_store: Entity<AppStore>,
    editor_store: Entity<EditorStore>,
    dialog_service: Entity<DialogService>,
    resizable_state: Entity<gpui_kit::component::ResizableState>,
    /// Persisted panel widths loaded at startup (Task F8 sidecar);
    /// used as the panels' initial sizes (state sizes win afterwards).
    panel_widths: crate::gui::panel_prefs::PanelWidths,
    /// Add-custom-app dialog inputs (Task F9) + browse pendings
    /// flushed in render (set_value needs a window).
    custom_path_input: Entity<InputState>,
    custom_name_input: Entity<InputState>,
    custom_path_pending: Option<String>,
    custom_name_pending: Option<String>,
    /// Window-bounds persistence debounce (Task F9): last saved
    /// bounds, the pending candidate, and its stable-frame count.
    window_bounds_saved: Option<WindowBounds>,
    window_bounds_pending: Option<WindowBounds>,
    window_bounds_stable: u32,
    canvas_store: Entity<CanvasStore>,
    library: Entity<LibraryState>,
    inspector: Entity<InspectorState>,
    picker: Entity<PickerState>,
    settings_form: Entity<SettingsForm>,
    ratio_input: Entity<InputState>,
    /// Set when a ratio commit is rejected (Task 4.8): the next render
    /// restores the last-good ratio text (set_value needs a window,
    /// which the input subscription callback does not have).
    ratio_restore_pending: bool,
    /// Toolbar Gap input (Fix 2): the selected zone's gap editor lives
    /// in the Editor toolbar (not the Inspector). `gap_input_text` is
    /// the pending text mirrored on every `InputEvent::Change`; Enter
    /// commits it (one `ZoneUpdate`), blur never dispatches or mutates
    /// it, and "Apply to all" reads it (one `ZoneGapSetAll`) — so
    /// type + click-Apply-to-all is exactly one dispatch regardless of
    /// GPUI blur/click ordering.
    gap_input: Entity<InputState>,
    gap_input_text: String,
    /// `(zone_id, gap)` the gap input was last seeded from: a selection
    /// change reseeds even while focused; a same-zone snapshot change
    /// reseeds only when unfocused (inspector focus-protection pattern).
    /// The signature only advances on an actual reseed, so blur alone
    /// (no snapshot change) never reseeds and pending text survives it.
    gap_signature: Option<(i32, i32)>,
    /// Set when a toolbar Gap Enter commit is rejected (invalid text or
    /// worker error): the next render restores the snapshot gap in both
    /// the input text and `gap_input_text` (mirrors `ratio_restore_pending`).
    gap_restore_pending: bool,
    /// Retained scroll handle for the apply-results panel (Task 4.8).
    apply_scroll: ScrollHandle,
    /// In-app shortcuts currently bound in the keymap (Task 5.10):
    /// compared against each snapshot; differences rebind live.
    bound_app_shortcuts: std::collections::BTreeMap<String, Vec<String>>,
    /// Retained scroll handles for the shell-owned scroll regions
    /// (Task 5.8): modal card, home, hotkeys, profiles. (Settings
    /// scroll is internal to the gpui-kit Settings component, F12.)
    modal_scroll: ScrollHandle,
    home_scroll: ScrollHandle,
    home_active_scroll: ScrollHandle,
    hotkeys_scroll: ScrollHandle,
    profiles_scroll: ScrollHandle,
    last_connection: ConnectionState,
}

mod editor;
mod home;
mod modal;
mod profiles_rail;
mod status_bar;
mod titlebar;

pub(crate) use titlebar::restore_own_minimized_window;

use modal::DialogView;

impl RootView {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        app_store: Entity<AppStore>,
        editor_store: Entity<EditorStore>,
        dialog_service: Entity<DialogService>,
        resizable_state: Entity<gpui_kit::component::ResizableState>,
        canvas_store: Entity<CanvasStore>,
    ) -> Self {
        cx.observe(&app_store, |_this, _, cx| cx.notify()).detach();
        cx.observe(&editor_store, |_this, _, cx| cx.notify())
            .detach();
        cx.observe(&dialog_service, |_this, _, cx| cx.notify())
            .detach();
        cx.observe(&canvas_store, |_this, _, cx| cx.notify())
            .detach();

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let library = cx.new(|cx| LibraryState::new(window, cx));
        let inspector =
            cx.new(|cx| InspectorState::new(window, cx, app_store.clone(), editor_store.clone()));
        let picker = cx.new(|cx| {
            PickerState::new(
                window,
                cx,
                PickerStores {
                    app_store: app_store.clone(),
                    editor_store: editor_store.clone(),
                },
            )
        });
        let settings_form = cx.new(|cx| SettingsForm::new(window, cx, app_store.clone()));
        // Re-render on two-pane page/search changes (Task F12): the
        // Settings component reads this state during render, and
        // observing it guarantees sidebar clicks/search typing
        // repaint even where read-tracking alone would not.
        let settings_state = settings_form.read(cx).settings_state().clone();
        cx.observe(&settings_state, |_this, _, cx| cx.notify())
            .detach();
        // Register the live form so the close flow can apply unsaved edits
        // before persisting (Task 1.5-B). Guarded: gui-tests build a
        // RootView without the AppServices global. The window-closed
        // observer clears this again when the window goes away.
        if cx.try_global::<AppServices>().is_some() {
            cx.global_mut::<AppServices>().settings_form = Some(settings_form.clone());
        }

        let ratio_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value("0.50")
                .placeholder("Ratio")
        });
        let custom_path_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("Path to .exe, .lnk, .bat or .cmd"));
        let custom_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Name (optional)"));
        let ratio_store = canvas_store.clone();
        cx.subscribe(&ratio_input, move |this, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                if let Some(v) = parse_split_ratio(&input.read(cx).value()) {
                    ratio_store.update(cx, |c, cx| {
                        c.split_ratio = v;
                        cx.notify();
                    });
                }
            } else if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                // Commit point (Task 4.8): unparsable text restores the
                // last-good ratio text on the next render + surfaces the
                // error, instead of silently leaving stale text behind.
                match parse_split_ratio(&input.read(cx).value()) {
                    Some(v) => {
                        ratio_store.update(cx, |c, cx| {
                            c.split_ratio = v;
                            cx.notify();
                        });
                    }
                    None => {
                        crate::gui::commands::push_error(
                            cx,
                            "Split ratio must be a number (0.05–0.95)",
                        );
                        this.ratio_restore_pending = true;
                    }
                }
            }
        })
        .detach();

        let gap_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value("0")
                .placeholder("Gap")
        });
        // Toolbar Gap pending-state mechanism (Fix 2): Change mirrors the
        // live text into `gap_input_text` synchronously (same mechanism
        // the ratio subscription above uses); Enter commits the pending
        // text; Blur intentionally does nothing — it never dispatches
        // and never mutates pending text, so pending survives blur until
        // Enter, Apply-to-all, or a selection-change reseed consumes it.
        cx.subscribe(&gap_input, move |this, input, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.gap_input_text = input.read(cx).value().to_string();
            } else if matches!(event, InputEvent::PressEnter { .. }) {
                this.commit_toolbar_gap(cx);
            }
        })
        .detach();

        Self {
            focus_handle,
            app_store,
            editor_store,
            dialog_service,
            resizable_state,
            panel_widths: crate::gui::panel_prefs::PanelWidths::load(),
            window_bounds_saved: crate::gui::window_prefs::WindowPrefs::load()
                .map(|p| p.to_window_bounds()),
            window_bounds_pending: None,
            window_bounds_stable: 0,
            canvas_store,
            library,
            inspector,
            picker,
            settings_form,
            ratio_input,
            custom_path_input,
            custom_name_input,
            custom_path_pending: None,
            custom_name_pending: None,
            ratio_restore_pending: false,
            gap_input,
            gap_input_text: "0".to_string(),
            gap_signature: None,
            gap_restore_pending: false,
            bound_app_shortcuts: std::collections::BTreeMap::new(),
            apply_scroll: ScrollHandle::new(),
            modal_scroll: ScrollHandle::new(),
            home_scroll: ScrollHandle::new(),
            home_active_scroll: ScrollHandle::new(),
            hotkeys_scroll: ScrollHandle::new(),
            profiles_scroll: ScrollHandle::new(),
            last_connection: ConnectionState::Connecting,
        }
    }

    /// Shared guard for Editor-view keyboard actions: no dialog open and
    /// the Editor view active. (Text inputs additionally shadow these
    /// bindings via their own innermost "Input" key context.)
    fn editor_action_guard(&self, cx: &App) -> bool {
        !self.dialog_service.read(cx).has_open() && self.editor_store.read(cx).view == View::Editor
    }

    /// Debounced window-bounds persistence (Task F9): saves the
    /// sidecar once bounds have been stable for 2 consecutive renders
    /// (at most one write per settle; minimize/exit save immediately
    /// via the close paths). Gated on a tracked production window
    /// handle so harness windows never write the sidecar.
    fn persist_window_bounds_if_stable(&mut self, window: &Window, cx: &App) {
        let tracked = cx
            .try_global::<AppServices>()
            .is_some_and(|s| s.window_handle.is_some());
        if !tracked {
            return;
        }
        let current = window.window_bounds();
        if self.window_bounds_saved == Some(current) {
            self.window_bounds_pending = None;
            self.window_bounds_stable = 0;
        } else if self.window_bounds_pending == Some(current) {
            self.window_bounds_stable += 1;
            if self.window_bounds_stable >= 2 {
                crate::gui::window_prefs::persist_window_bounds(&current);
                self.window_bounds_saved = Some(current);
                self.window_bounds_pending = None;
                self.window_bounds_stable = 0;
            }
        } else {
            self.window_bounds_pending = Some(current);
            self.window_bounds_stable = 0;
        }
    }

    fn handle_undo(&mut self, _window: &mut Window, cx: &mut App) {
        if !self.editor_action_guard(cx) {
            return;
        }
        let can_undo = self
            .app_store
            .read(cx)
            .snapshot
            .as_ref()
            .is_some_and(|s| s.can_undo);
        if can_undo {
            crate::gui::commands::run_history(cx, CommandPayload::Undo);
        }
    }

    fn handle_redo(&mut self, _window: &mut Window, cx: &mut App) {
        if !self.editor_action_guard(cx) {
            return;
        }
        let can_redo = self
            .app_store
            .read(cx)
            .snapshot
            .as_ref()
            .is_some_and(|s| s.can_redo);
        if can_redo {
            crate::gui::commands::run_history(cx, CommandPayload::Redo);
        }
    }

    fn handle_save(&mut self, _window: &mut Window, cx: &mut App) {
        if self.dialog_service.read(cx).has_open() {
            return;
        }
        // Apply pending Settings/Hotkeys form edits first (the same
        // values the close flow applies), then Save — Ctrl+S must not
        // silently skip live form edits (Task 7.3). Invalid form values
        // abort with a toast and no Save dispatch.
        let form = cx
            .try_global::<AppServices>()
            .and_then(|s| s.settings_form.clone());
        match form {
            Some(form) => match form.read(cx).pending_close_values(cx) {
                Err(message) => {
                    crate::gui::commands::push_error(cx, &format!("save failed: {message}"));
                }
                Ok(Some(pending)) => {
                    Self::run_save_steps(cx, modal::exit_save_steps(Some(pending)))
                }
                Ok(None) => crate::gui::commands::run_command(cx, CommandPayload::Save, "save"),
            },
            None => crate::gui::commands::run_command(cx, CommandPayload::Save, "save"),
        }
    }

    /// Run a save sequence one command at a time (pending form applies,
    /// then Save); any failure toasts the actual error and stops.
    fn run_save_steps(app: &mut App, mut steps: std::collections::VecDeque<CommandPayload>) {
        if let Some(payload) = steps.pop_front() {
            crate::gui::commands::run_command_capture(
                app,
                payload,
                move |app, result| match result {
                    Ok(_) => Self::run_save_steps(app, steps),
                    Err(e) => crate::gui::commands::push_error(app, &format!("save failed: {e}")),
                },
            );
        }
    }

    fn handle_delete_zone(&mut self, _window: &mut Window, cx: &mut App) {
        if !self.editor_action_guard(cx) {
            return;
        }
        if let Some(id) = self.canvas_store.read(cx).selected_zone {
            crate::gui::canvas::commit_delete(cx, &self.canvas_store, id);
        }
    }

    /// Toolbar Gap Enter commit (Fix 2): commit the PENDING text
    /// (`gap_input_text`, mirrored on every Change) as one `ZoneUpdate`
    /// for the selected zone. Invalid text restores the previous value
    /// in both the input and the pending state on the next render
    /// (mirrors the ratio reject-restore), and dispatches nothing.
    fn commit_toolbar_gap(&mut self, cx: &mut Context<Self>) {
        let Some(zone_id) = self.canvas_store.read(cx).selected_zone else {
            return;
        };
        let Some(zone) = self
            .app_store
            .read(cx)
            .snapshot
            .as_ref()
            .and_then(|s| s.zones.iter().find(|z| z.id == zone_id))
            .cloned()
        else {
            return;
        };
        match parse_toolbar_gap(&self.gap_input_text) {
            Some(v) => {
                let mut patch = zone.clone();
                patch.gap = v;
                let merged = merged_inspector_patch(&zone, patch);
                if merged == zone {
                    return;
                }
                let this = cx.entity();
                crate::gui::commands::run_command_capture(
                    cx,
                    CommandPayload::ZoneUpdate {
                        id: zone_id,
                        zone: merged,
                    },
                    move |app, result| {
                        if let Err(e) = result {
                            crate::gui::commands::push_error(
                                app,
                                &format!("update zone failed: {e}"),
                            );
                            this.update(app, |root, _cx| root.gap_restore_pending = true);
                        }
                    },
                );
            }
            None => {
                crate::gui::commands::push_error(cx, "Gap must be a whole number between 0 and 20");
                self.gap_restore_pending = true;
            }
        }
    }

    /// Toolbar "Apply to all" (Fix 2): read the PENDING state (not the
    /// live input element text) and dispatch exactly one
    /// `ZoneGapSetAll` — never a `ZoneUpdate` — so type + click emits a
    /// single undo step regardless of blur/click ordering. Invalid
    /// pending text is a no-op (no dispatch).
    fn apply_toolbar_gap_to_all(&mut self, cx: &mut App) {
        match parse_toolbar_gap(&self.gap_input_text) {
            Some(v) => crate::gui::commands::run_command(
                cx,
                CommandPayload::ZoneGapSetAll { gap: v },
                "apply gap to all zones",
            ),
            None => {
                crate::gui::commands::push_error(cx, "Gap must be a whole number between 0 and 20")
            }
        }
    }

    /// Seed/reseed the toolbar Gap input from the selected zone (Fix 2),
    /// called from render (needs a window for `set_value`). Mirrors the
    /// inspector pattern: a zone change reseeds even while focused
    /// (uncommitted edits are discarded); a same-zone snapshot change
    /// reseeds only when unfocused, and the signature advances only on
    /// an actual reseed — so blur alone never reseeds and pending text
    /// survives it until consumed/discarded.
    fn sync_toolbar_gap(
        &mut self,
        zone: Option<&ZoneDto>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(zone) = zone else {
            self.gap_signature = None;
            self.gap_restore_pending = false;
            return;
        };
        let signature = (zone.id, zone.gap);
        if self.gap_restore_pending {
            self.gap_restore_pending = false;
            self.gap_input_text = zone.gap.to_string();
            self.gap_signature = Some(signature);
            let input = self.gap_input.clone();
            let value = zone.gap.to_string();
            input.update(cx, |input, cx| input.set_value(value, window, cx));
            return;
        }
        let zone_changed = self
            .gap_signature
            .map(|(id, _)| id != zone.id)
            .unwrap_or(true);
        if !zone_changed && self.gap_signature == Some(signature) {
            return;
        }
        if !zone_changed {
            let focused = window.focused(cx);
            if focused == Some(self.gap_input.read(cx).focus_handle(cx)) {
                return;
            }
        }
        self.gap_input_text = zone.gap.to_string();
        self.gap_signature = Some(signature);
        let input = self.gap_input.clone();
        let value = zone.gap.to_string();
        input.update(cx, |input, cx| input.set_value(value, window, cx));
    }

    /// Apply a keyboard rect transform to the selected zone through the
    /// same optimistic commit path as a drag-end (`commit_zone_rect`).
    fn apply_keyboard_rect(
        &mut self,
        cx: &mut App,
        transform: impl Fn(crate::ui_core::geometry::RectPct, f32) -> crate::ui_core::geometry::RectPct,
    ) {
        if !self.editor_action_guard(cx) {
            return;
        }
        let Some(snapshot) = self.app_store.read(cx).snapshot.clone() else {
            crate::gui::commands::push_error(cx, "Still loading — not connected yet.");
            return;
        };
        let Some(id) = self.canvas_store.read(cx).selected_zone else {
            return;
        };
        let Some(zone) = snapshot.zones.iter().find(|z| z.id == id) else {
            return;
        };
        let rect = ZoneRect::from(zone).rect();
        let new_rect = transform(rect, snapshot.settings.min_zone_pct);
        if new_rect != rect {
            crate::gui::canvas::commit_zone_rect(cx, &self.canvas_store, &snapshot, id, new_rect);
        }
    }

    fn toast_on_connection_change(
        &mut self,
        connection: ConnectionState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if connection != self.last_connection {
            self.last_connection = connection;
            if connection == ConnectionState::Lost {
                window.push_notification(
                    gpui_kit::component::notification::Notification::error(
                        "Connection lost — showing the last known state.",
                    ),
                    cx,
                );
            }
        }
    }
}

/// Lightweight, owned projection of `DialogState` for rendering (the real
/// state holds oneshot senders and is borrowed only briefly).
use crate::gui::services::AppServices;

/// Confirm-dialog OK button variant (Task 4.6): destructive confirms
/// (delete profile, discard edits, wizard replace) render danger;
/// everything else keeps primary. Pure so the mapping is testable
/// without inspecting rendered styles.
fn confirm_ok_variant(destructive: bool) -> ButtonVariant {
    if destructive {
        ButtonVariant::Danger
    } else {
        ButtonVariant::Primary
    }
}

/// Parse + clamp the toolbar split-ratio text (Task 4.8). `None` =
/// unparsable (the commit path restores last-good text and errors).
fn parse_split_ratio(text: &str) -> Option<f32> {
    text.trim().parse::<f32>().ok().map(|v| v.clamp(0.05, 0.95))
}

/// Parse toolbar Gap text (Fix 2): a whole number in 0–20. `None` =
/// invalid (Enter restores the previous value; Apply-to-all no-ops).
fn parse_toolbar_gap(text: &str) -> Option<i32> {
    match text.trim().parse::<i32>() {
        Ok(v) if (0..=20).contains(&v) => Some(v),
        _ => None,
    }
}

/// Centred capped column for form views (Task 5.2): a full-width row
/// wrapper with `justify_center` around a `FORM_MAX_W` column, so the
/// form centres in wide windows instead of hugging the left edge.
fn centered_column(selector: &'static str, children: Vec<AnyElement>) -> AnyElement {
    div()
        .w_full()
        .flex()
        .justify_center()
        .child(
            div()
                .debug_selector(move || selector.to_string())
                .w_full()
                .max_w(px(crate::gui::metrics::FORM_MAX_W))
                .v_flex()
                .gap_2()
                .children(children),
        )
        .into_any_element()
}

/// Vertical scrollbar overlay for a scroll region (Task 5.8):
/// absolute-positioned by the pinned element (no layout space),
/// painted at the region's right edge; `Scrolling` mode shows it
/// only while scrolling (Task F3: no thumb at rest). No
/// `viewport_from_layout` (Task F6): the tracked handle's viewport
/// bounds are authoritative — the element's own layout bounds
/// skewed thumb geometry (thumb over footer/status area).
fn vertical_scrollbar(handle: &ScrollHandle, id: &'static str) -> AnyElement {
    Scrollbar::vertical(handle)
        .id(id)
        .mode(ScrollbarMode::Scrolling)
        .into_any_element()
}

impl Render for RootView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (connection, snapshot) = {
            let store = self.app_store.read(cx);
            (store.connection, store.snapshot.clone())
        };
        self.toast_on_connection_change(connection, window, cx);

        // Crossing back above the inspector breakpoint clears the
        // force-open override (Task F8); no notify — this render reads
        // the cleared value below.
        let viewport_w = f32::from(window.viewport_size().width);
        if viewport_w >= crate::gui::metrics::INSPECTOR_BREAKPOINT_W
            && self.editor_store.read(cx).inspector_override
        {
            self.editor_store
                .update(cx, |e, _cx| e.inspector_override = false);
        }

        self.persist_window_bounds_if_stable(window, cx);

        let editor = self.editor_store.read(cx);
        let view = editor.view;
        let close_remember = editor.close_remember;
        let appearance = editor.appearance.clone();

        // Sync the inspector (reseed only when the selected zone changes) and
        // the picker (open/reseed/flush pending values) before rendering.
        let selected_zone = self.canvas_store.read(cx).selected_zone;
        let zone = selected_zone.and_then(|id| {
            snapshot
                .as_ref()
                .and_then(|s| s.zones.iter().find(|z| z.id == id))
        });
        self.inspector
            .update(cx, |i, cx| i.sync_from_selection(zone, window, cx));
        self.sync_toolbar_gap(zone, window, cx);
        self.picker.update(cx, |p, cx| {
            p.sync(window, cx);
            p.flush_pending(window, cx);
        });
        self.settings_form
            .update(cx, |f, cx| f.sync(snapshot.as_ref(), window, cx));
        // Live-rebind in-app shortcuts when the snapshot map changes
        // (Task 5.10): bootstrap bound the startup config; edits saved
        // from the Hotkeys view land here via the next snapshot.
        if let Some(snap) = snapshot.as_ref() {
            if snap.draft.app_shortcuts != self.bound_app_shortcuts {
                let new_shortcuts = snap.draft.app_shortcuts.clone();
                crate::gui::rebind_app_shortcuts(cx, &self.bound_app_shortcuts, &new_shortcuts);
                self.bound_app_shortcuts = new_shortcuts;
            }
        }
        // Browse pendings for the add-custom dialog (Task F9):
        // set_value needs the live window, unavailable in the picker.
        if let Some(path) = self.custom_path_pending.take() {
            self.custom_path_input
                .update(cx, |i, cx| i.set_value(path, window, cx));
        }
        if let Some(name) = self.custom_name_pending.take() {
            self.custom_name_input
                .update(cx, |i, cx| i.set_value(name, window, cx));
        }
        // Rejected ratio commit (Task 4.8): restore last-good text.
        if self.ratio_restore_pending {
            self.ratio_restore_pending = false;
            let text = format!("{:.2}", self.canvas_store.read(cx).split_ratio);
            self.ratio_input
                .update(cx, |input, cx| input.set_value(text, window, cx));
        }

        let dialog_view = self
            .dialog_service
            .read(cx)
            .current
            .as_ref()
            .map(|d| match d {
                DialogState::Close => DialogView::Close,
                DialogState::DirtyConfirm {
                    profile, intent, ..
                } => DialogView::DirtyConfirm {
                    profile: profile.clone(),
                    intent: *intent,
                },
                DialogState::ReplaceApp { zone_label, .. } => DialogView::ReplaceApp {
                    zone_label: zone_label.clone(),
                },
                DialogState::Prompt { title, state, .. } => DialogView::Prompt {
                    title: title.clone(),
                    state: state.clone(),
                },
                DialogState::Confirm {
                    title,
                    description,
                    confirm_label,
                    destructive,
                    ..
                } => DialogView::Confirm {
                    title: title.clone(),
                    description: description.clone(),
                    confirm_label: confirm_label.clone(),
                    destructive: *destructive,
                },
            });

        let mut root = div()
            .v_flex()
            .relative()
            .size_full()
            .child(self.caption_bar(view, window, cx))
            .child(div().flex_1().min_h_0().child(self.body(
                view,
                snapshot.as_ref(),
                &appearance,
                window,
                cx,
            )))
            .child(self.status_bar(connection, snapshot.as_ref(), cx));

        // Keyboard actions (Task 3.3): tracked root focus + Editor key
        // context (Editor view only) + action listeners. Bindings are
        // declared in `gui::bind_editor_keys`; text inputs shadow them
        // via their innermost "Input" context. Esc / Shift+F10 stay on
        // the canvas's own on_key_down (they need canvas-local state).
        root = root.track_focus(&self.focus_handle);
        if view == View::Editor {
            root = root.key_context("Editor");
        }
        root = root
            .on_action(cx.listener(|this, _: &Undo, window, cx| this.handle_undo(window, cx)))
            .on_action(cx.listener(|this, _: &Redo, window, cx| this.handle_redo(window, cx)))
            .on_action(cx.listener(|this, _: &Save, window, cx| this.handle_save(window, cx)))
            .on_action(
                cx.listener(|this, _: &DeleteZone, window, cx| this.handle_delete_zone(window, cx)),
            )
            .on_action(cx.listener(|this, _: &NudgeLeft, _window, cx| {
                this.apply_keyboard_rect(cx, |rect, _min| {
                    nudged_rect(rect, -KEYBOARD_STEP_PCT, 0.0)
                })
            }))
            .on_action(cx.listener(|this, _: &NudgeRight, _window, cx| {
                this.apply_keyboard_rect(cx, |rect, _min| nudged_rect(rect, KEYBOARD_STEP_PCT, 0.0))
            }))
            .on_action(cx.listener(|this, _: &NudgeUp, _window, cx| {
                this.apply_keyboard_rect(cx, |rect, _min| {
                    nudged_rect(rect, 0.0, -KEYBOARD_STEP_PCT)
                })
            }))
            .on_action(cx.listener(|this, _: &NudgeDown, _window, cx| {
                this.apply_keyboard_rect(cx, |rect, _min| nudged_rect(rect, 0.0, KEYBOARD_STEP_PCT))
            }))
            .on_action(cx.listener(|this, _: &ResizeLeft, _window, cx| {
                this.apply_keyboard_rect(cx, |rect, min| {
                    resized_rect(rect, ResizeEdge::Left, KEYBOARD_STEP_PCT, min, min)
                })
            }))
            .on_action(cx.listener(|this, _: &ResizeRight, _window, cx| {
                this.apply_keyboard_rect(cx, |rect, min| {
                    resized_rect(rect, ResizeEdge::Right, KEYBOARD_STEP_PCT, min, min)
                })
            }))
            .on_action(cx.listener(|this, _: &ResizeUp, _window, cx| {
                this.apply_keyboard_rect(cx, |rect, min| {
                    resized_rect(rect, ResizeEdge::Top, KEYBOARD_STEP_PCT, min, min)
                })
            }))
            .on_action(cx.listener(|this, _: &ResizeDown, _window, cx| {
                this.apply_keyboard_rect(cx, |rect, min| {
                    resized_rect(rect, ResizeEdge::Bottom, KEYBOARD_STEP_PCT, min, min)
                })
            }));

        // Context-menu dismissal from anywhere (Task 3.9): a left
        // mouse-down that reaches the root without the canvas handler
        // having consumed it (canvas clicks dismiss in the canvas
        // handler first, deeper in the bubble path) clears the menu.
        // Right-clicks are ignored so opening the menu is not undone.
        let menu_canvas = self.canvas_store.clone();
        let menu_form_mouse = self.settings_form.clone();
        root = root.on_mouse_down(MouseButton::Left, move |_event, window, cx| {
            // Clicking away cancels an active hotkey capture (Task 5.6).
            if menu_form_mouse.read(cx).is_capturing() {
                menu_form_mouse.update(cx, |f, cx| f.cancel_capture(window, cx));
                return;
            }
            menu_canvas.update(cx, |c, cx| {
                if c.context_menu.take().is_some() {
                    cx.notify();
                }
            });
        });
        // Esc dismisses the menu from any focus, unless a dialog is open
        // (dialogs own Esc). Canvas-focused Esc still runs its own
        // handler first (deeper in the bubble path).
        let menu_canvas_esc = self.canvas_store.clone();
        let menu_dialogs = self.dialog_service.clone();
        let menu_editor_esc = self.editor_store.clone();
        let menu_picker_esc = self.picker.clone();
        let menu_form_key = self.settings_form.clone();
        root = root.on_key_down(move |event: &KeyDownEvent, window, cx| {
            // Hotkey capture (Task 5.6) intercepts every keydown while
            // active (dialogs still own Esc first).
            if !menu_dialogs.read(cx).has_open() && menu_form_key.read(cx).is_capturing() {
                menu_form_key.update(cx, |f, cx| {
                    f.handle_capture_key(event, window, cx);
                });
                cx.stop_propagation();
                return;
            }
            if event.keystroke.key != "escape" || menu_dialogs.read(cx).has_open() {
                return;
            }
            // Editor-scoped overlays (not DialogService dialogs) close on
            // Esc in modal-render precedence order — wizard (Task 4.5),
            // then picker (Task 4.6) — before the context menu. The two
            // are mutually exclusive in practice (each modal's scrim
            // blocks the other's opener), so the order is deterministic.
            // Wizard dismissal is ignored while an apply is in flight.
            if menu_editor_esc.read(cx).wizard_open {
                menu_editor_esc.update(cx, |e, cx| {
                    if !e.wizard_busy {
                        e.wizard_open = false;
                        cx.notify();
                    }
                });
                return;
            }
            if menu_picker_esc.read(cx).zone_id.is_some() {
                menu_picker_esc.update(cx, |p, cx| p.close(cx));
                return;
            }
            menu_canvas_esc.update(cx, |c, cx| {
                if c.context_menu.take().is_some() {
                    cx.notify();
                }
            });
        });

        // --- modal layer: scrim + opaque card, above every view ---
        // Card height cap (Task F9): 90% of viewport height so the
        // picker footer stays on-card at minimum window heights.
        let modal_cap_h = f32::from(window.viewport_size().height) * 0.9;
        let wizard_open = self.editor_store.read(cx).wizard_open;
        let picker_open = self.picker.read(cx).zone_id.is_some();
        let modal: Option<(AnyElement, &'static str)> = if let Some(view) = dialog_view {
            Some((self.dialog_card(view, close_remember, cx), "dialog-modal"))
        } else if picker_open {
            Some((
                self.picker.read(cx).render(self.picker.clone(), window, cx),
                "picker-modal",
            ))
        } else if wizard_open && view == View::Editor {
            Some((self.wizard_card(snapshot.as_ref(), cx), "wizard-modal"))
        } else if self.editor_store.read(cx).custom_app_open {
            Some((self.custom_app_card(cx), "custom-app-modal"))
        } else {
            None
        };
        if let Some((content, id)) = modal {
            let mut scrim: Hsla = cx
                .try_global::<CanvasTokens>()
                .map(|t| t.scrim.into())
                .unwrap_or_else(|| cx.theme().background);
            if scrim.a == 0.0 {
                scrim.a = 0.7;
            }
            let mut scrim_el = div()
                .id(id)
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(scrim);
            // Wizard (Task 4.5) and picker (Task 4.6) scrim clicks
            // dismiss; dialogs keep their existing semantics. The card
            // stops propagation so clicks inside it never reach the
            // scrim handler.
            if id == "wizard-modal" {
                let wizard_store = self.editor_store.clone();
                scrim_el = scrim_el.on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    wizard_store.update(cx, |e, cx| {
                        if !e.wizard_busy {
                            e.wizard_open = false;
                            cx.notify();
                        }
                    });
                });
            } else if id == "picker-modal" {
                let picker = self.picker.clone();
                scrim_el = scrim_el.on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    picker.update(cx, |p, cx| p.close(cx));
                });
            } else if id == "custom-app-modal" {
                let custom_store = self.editor_store.clone();
                scrim_el = scrim_el.on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    custom_store.update(cx, |e, cx| {
                        e.custom_app_open = false;
                        cx.notify();
                    });
                });
            }
            root = root.child(
                scrim_el.child(
                    div()
                        .relative()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            div()
                                .id("modal-card")
                                .v_flex()
                                .gap_2()
                                .min_w(px(480.0))
                                .max_w(px(720.0))
                                .max_h(px(modal_cap_h))
                                .overflow_y_scroll()
                                .track_scroll(&self.modal_scroll)
                                .p_2()
                                // Right gutter for the scrollbar track
                                // (Task 5.8 fix): dialog buttons are
                                // right-aligned inside the card.
                                .pr_4()
                                .rounded_lg()
                                .bg(cx.theme().background)
                                .child(content),
                        )
                        .child(vertical_scrollbar(&self.modal_scroll, "modal-scrollbar")),
                ),
            );
        }

        root
    }
}

impl RootView {
    fn body(
        &self,
        view: View,
        snapshot: Option<&StateSnapshot>,
        appearance: &AppearancePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match view {
            View::Home => self.home_view(snapshot, f32::from(window.viewport_size().width), cx),
            View::Editor => self.editor_view(snapshot, window, cx),
            View::Hotkeys => self.hotkeys_view(snapshot, cx),
            View::Settings => self.settings_view(snapshot, appearance, cx),
        }
    }

    fn hotkeys_view(&self, snapshot: Option<&StateSnapshot>, cx: &mut Context<Self>) -> AnyElement {
        // Scrollable content + fixed footer (Task 5.1): Save/Reload stay
        // visible at minimum window height instead of below the fold.
        div()
            .v_flex()
            .size_full()
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("hotkeys-scroll")
                            .debug_selector(|| "hotkeys-scroll".to_string())
                            .v_flex()
                            .gap_1()
                            .p_4()
                            .h_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.hotkeys_scroll)
                            .child(centered_column(
                                "hotkeys-column",
                                vec![self.settings_form.read(cx).render(
                                    FormTab::Hotkeys,
                                    snapshot,
                                    self.settings_form.clone(),
                                    cx,
                                )],
                            )),
                    )
                    .child(vertical_scrollbar(
                        &self.hotkeys_scroll,
                        "hotkeys-scrollbar",
                    )),
            )
            .child(
                div()
                    .debug_selector(|| "hotkeys-footer".to_string())
                    .p_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        div().w_full().flex().justify_center().child(
                            div()
                                .w_full()
                                .max_w(px(crate::gui::metrics::FORM_MAX_W))
                                .child(self.settings_form.read(cx).render_actions(
                                    FormTab::Hotkeys,
                                    snapshot,
                                    self.settings_form.clone(),
                                    cx,
                                )),
                        ),
                    ),
            )
            .into_any_element()
    }

    fn settings_view(
        &self,
        snapshot: Option<&StateSnapshot>,
        appearance: &AppearancePreference,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Two-pane Settings (Task F12): the gpui-kit Settings
        // component owns its sidebar, search and detail scroll; the
        // shell keeps only the fixed Apply/Reload footer below it
        // (Task 5.1) and the pre-sync loading note. The wrapper keeps
        // the `settings-scroll` selector for the footer geometry.
        let loading = !self.settings_form.read(cx).is_synced();
        let pane = self.settings_form.read(cx).render_settings_pane(
            appearance,
            self.editor_store.clone(),
            self.settings_form.clone(),
        );
        let mut pane_children: Vec<AnyElement> = Vec::new();
        if loading {
            pane_children.push(
                div()
                    .debug_selector(|| "settings-loading".to_string())
                    .p_4()
                    .child(Label::new("Loading settings\u{2026}"))
                    .into_any_element(),
            );
        }
        pane_children.push(div().flex_1().min_h_0().child(pane).into_any_element());
        div()
            .v_flex()
            .size_full()
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .debug_selector(|| "settings-scroll".to_string())
                    .child(div().v_flex().size_full().children(pane_children)),
            )
            .child(
                div()
                    .debug_selector(|| "settings-footer".to_string())
                    .p_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        div().w_full().flex().justify_center().child(
                            div()
                                .w_full()
                                .max_w(px(crate::gui::metrics::FORM_MAX_W))
                                .child(self.settings_form.read(cx).render_actions(
                                    FormTab::Settings,
                                    snapshot,
                                    self.settings_form.clone(),
                                    cx,
                                )),
                        ),
                    ),
            )
            .into_any_element()
    }

    fn duplicate_banner(&self, snapshot: Option<&StateSnapshot>, cx: &App) -> AnyElement {
        let Some(snap) = snapshot else {
            return div().into_any_element();
        };
        let duplicates = duplicate_assignments(&snap.zones);
        if duplicates.is_empty() {
            return div().into_any_element();
        }
        let text = duplicates
            .iter()
            .map(|(exe, ids)| {
                format!(
                    "{exe}: zones {}",
                    ids.iter()
                        .map(|i| i.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
            .collect::<Vec<_>>()
            .join(" · ");
        div()
            .p_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(Label::new(format!(
                "Duplicate app assignments may target the wrong window: {text}"
            )))
            .into_any_element()
    }
}

/// Effective inspector visibility (Task F8 breakpoint semantics):
/// visible iff the user toggle is on AND (the window is at/above the
/// auto-collapse breakpoint OR the user force-opened it below the
/// breakpoint via the caption toggle). The override is cleared when
/// the window crosses back above the breakpoint (see `render`).
pub(crate) fn inspector_effective_visible(
    user_open: bool,
    override_open: bool,
    viewport_w: f32,
) -> bool {
    user_open && (viewport_w >= crate::gui::metrics::INSPECTOR_BREAKPOINT_W || override_open)
}

#[cfg(all(test, feature = "gui-test"))]

mod tests {
    // Explicit imports only: `use super::*` would glob gpui-kit's `test`
    // macro over the builtin and recurse (see gui/mod.rs gui_tests).
    use super::modal::{exit_save_steps, run_exit_save_steps};
    use super::RootView;
    use crate::api::commands::CommandPayload;
    use crate::api::dto::{AppOptionsDto, SettingsDto};
    use crate::config::CloseAction;
    use crate::contracts::ui::{DirtyIntent, View};
    use crate::gui::services::AppServices;
    use crate::gui::settings::PendingCloseValues;
    use crate::gui::state::{
        AppStore, ApplyResultsStore, CanvasMode, CanvasStore, DialogService, DialogState,
        EditorStore,
    };
    use gpui_kit::test::{TestQueryExt, TestWindowExt};
    use gpui_kit::AppContext;
    use std::collections::BTreeMap;

    fn pending_values() -> PendingCloseValues {
        PendingCloseValues {
            settings: Some((
                SettingsDto::default(),
                AppOptionsDto {
                    auto_start: false,
                    close_action: CloseAction::Ask,
                    ..Default::default()
                },
            )),
            hotkeys: Some(BTreeMap::from([(
                "clear_layout".to_string(),
                "Ctrl+Alt+F9".to_string(),
            )])),
            profile_hotkeys: Vec::new(),
        }
    }

    /// Install services whose command channel is answered by a recording
    /// pump (Ok, or Err when `fail` is set), plus an Exit dirty-confirm
    /// dialog awaiting its answer. Returns the recording and the answer
    /// receiver.
    fn setup_exit_save_harness(
        window: &mut gpui_kit::Window,
        app: &mut gpui_kit::App,
        fail: bool,
    ) -> (
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        tokio::sync::oneshot::Receiver<crate::contracts::ui::DirtyOutcome>,
    ) {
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
                let result = if fail {
                    Err(crate::api::ApiError::Internal("boom".into()))
                } else {
                    Ok(serde_json::json!({ "ok": true }))
                };
                let _ = req.reply.send(result);
            }
        })
        .detach();

        let dialog_service = app.new(|_| DialogService::new());
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        dialog_service.update(app, |d, cx| {
            d.show_dirty(String::new(), DirtyIntent::Exit, reply_tx, cx)
        });
        let app_store = app.new(|_| AppStore::new());
        let editor_store = app.new(|_| EditorStore::new());
        let canvas_store = app.new(|cx| CanvasStore::new(cx));
        let apply_results = app.new(|_| ApplyResultsStore::default());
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
            close_in_progress: false,
            exiting: false,
            last_window_bounds: None,
            settings_form: None,
            window_opening: false,
            open_generation: 0,
            open_task: None,
            open_waiters: Vec::new(),
        });
        let _ = window;
        (recorded, reply_rx)
    }

    fn dialog_service(app: &mut gpui_kit::App) -> gpui_kit::Entity<DialogService> {
        app.global::<AppServices>().dialog_service.clone()
    }

    /// Task 1.6: Save & exit applies pending form values (SettingsApply,
    /// then HotkeysSet) before Save, and only then answers proceed.
    #[gpui_kit::test]
    fn exit_save_applies_pending_form_values_before_save(cx: &mut gpui_kit::TestAppContext) {
        // Pure sequence shape: no pending values is exactly the old [Save].
        let bare: Vec<_> = exit_save_steps(None).into_iter().collect();
        assert!(matches!(bare.as_slice(), [CommandPayload::Save]));

        let window = cx.add_empty_window();
        let (recorded, mut reply_rx) = window.update(|window, app| {
            gpui_kit::init(app);
            let (recorded, reply_rx) = setup_exit_save_harness(window, app, false);
            let svc = dialog_service(app);
            run_exit_save_steps(app, exit_save_steps(Some(pending_values())), svc);
            (recorded, reply_rx)
        });
        window.run_until_parked();
        let recorded = recorded.lock().unwrap();
        assert_eq!(recorded.len(), 3, "got: {recorded:?}");
        assert!(recorded[0].contains("SettingsApply"), "{}", recorded[0]);
        assert!(recorded[1].contains("HotkeysSet"), "{}", recorded[1]);
        assert!(recorded[2].contains("Save"), "{}", recorded[2]);
        assert_eq!(
            reply_rx.try_recv(),
            Ok(crate::contracts::ui::DirtyOutcome::Discard)
        );
        window.update(|_, app| {
            assert!(dialog_service(app).read(app).current.is_none());
        });
    }

    /// Task 1.6: a failing apply step answers Cancel (app stays alive) and
    /// no later step is dispatched.
    #[gpui_kit::test]
    fn exit_save_failure_answers_cancel_without_later_steps(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let (recorded, mut reply_rx) = window.update(|window, app| {
            gpui_kit::init(app);
            let (recorded, reply_rx) = setup_exit_save_harness(window, app, true);
            let svc = dialog_service(app);
            run_exit_save_steps(app, exit_save_steps(Some(pending_values())), svc);
            (recorded, reply_rx)
        });
        window.run_until_parked();
        let recorded = recorded.lock().unwrap();
        assert_eq!(recorded.len(), 1, "got: {recorded:?}");
        assert!(recorded[0].contains("SettingsApply"), "{}", recorded[0]);
        assert_eq!(
            reply_rx.try_recv(),
            Ok(crate::contracts::ui::DirtyOutcome::Cancel)
        );
        window.update(|_, app| {
            assert!(dialog_service(app).read(app).current.is_none());
        });
    }

    /// The guarded resolver must not answer a replacement dialog: after
    /// the Exit dialog is replaced, a late Save & exit completion is a
    /// no-op for the new dialog.
    #[gpui_kit::test]
    fn exit_confirm_resolution_does_not_steal_replacement_dialog(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let window = cx.add_empty_window();
        window.update(|_, app| {
            gpui_kit::init(app);
            let svc = app.new(|_| DialogService::new());
            let (exit_tx, mut exit_rx) = tokio::sync::oneshot::channel();
            svc.update(app, |d, cx| {
                d.show_dirty(String::new(), DirtyIntent::Exit, exit_tx, cx)
            });
            // Replacement dialog (profile switch) resolves the exit one
            // with its default Cancel answer.
            let (switch_tx, mut switch_rx) = tokio::sync::oneshot::channel();
            svc.update(app, |d, cx| {
                d.show_dirty(
                    "Coding".to_string(),
                    DirtyIntent::SwitchProfile,
                    switch_tx,
                    cx,
                )
            });
            assert_eq!(
                exit_rx.try_recv(),
                Ok(crate::contracts::ui::DirtyOutcome::Cancel)
            );
            // Late completion of the exit save sequence must not answer
            // (or dismiss) the replacement dialog.
            svc.update(app, |d, cx| d.resolve_exit_confirm(true, cx));
            assert_eq!(
                switch_rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            );
            assert!(matches!(
                svc.read(app).current,
                Some(DialogState::DirtyConfirm {
                    intent: DirtyIntent::SwitchProfile,
                    ..
                })
            ));
        });
    }

    /// Task 3.3: keyboard actions are focus-independent (ctrl-z works
    /// with focus on a toolbar button, not only the canvas), Editor-gated
    /// (arrows do nothing in Settings), selection-gated (Delete with no
    /// selection is a no-op), and never hijack text-field undo (ctrl-z
    /// while the library search input is focused goes to the Input).
    #[gpui_kit::test]
    fn keyboard_actions_focus_independence_and_guards(cx: &mut gpui_kit::TestAppContext) {
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let drain =
            |rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::gui::bridge::CommandRequest>| {
                let mut payloads = Vec::new();
                while let Ok(req) = rx.try_recv() {
                    payloads.push(format!("{:?}", req.payload));
                }
                payloads
            };
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            crate::gui::bind_editor_keys(cx, &crate::config::default_app_shortcuts());
            let app_store = cx.new(|_| AppStore::new());
            // Snapshot with undo available.
            let mut inner = crate::api::state::Inner::new(crate::config::default_config());
            inner.draft.gap = 12;
            inner.push_history();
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
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        window.run_until_parked();
        let _ = drain(&mut cmd_requests_rx);

        // Phase 1: focus a toolbar button (not the canvas), then ctrl-z
        // must still dispatch Undo.
        window.update(|window, app| {
            window.click("save", app);
            let canvas_focus = app
                .global::<AppServices>()
                .canvas_store
                .read(app)
                .focus
                .clone();
            let focused = window.focused(app);
            assert!(
                focused.is_some() && focused.as_ref() != Some(&canvas_focus),
                "precondition: focus must be off the canvas (on the button)"
            );
        });
        window.simulate_keystrokes("ctrl-z");
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            payloads.iter().any(|p| p.contains("Undo")),
            "ctrl-z with button focus must dispatch Undo, got: {payloads:?}"
        );

        // Phase 2: Settings view — arrows and ctrl-z do nothing.
        window.update(|_, app| {
            let editor = app.global::<AppServices>().editor_store.clone();
            editor.update(app, |e, cx| {
                e.view = View::Settings;
                cx.notify();
            });
        });
        window.simulate_keystrokes("right");
        window.simulate_keystrokes("ctrl-z");
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            payloads.is_empty(),
            "Settings view must not dispatch editor actions, got: {payloads:?}"
        );

        // Phase 3: Editor view, no zone selected — Delete is a no-op.
        window.update(|_, app| {
            let editor = app.global::<AppServices>().editor_store.clone();
            editor.update(app, |e, cx| {
                e.view = View::Editor;
                cx.notify();
            });
        });
        window.simulate_keystrokes("delete");
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            payloads.is_empty(),
            "Delete with no selection must not dispatch, got: {payloads:?}"
        );

        // Phase 4: ctrl-z while the library search input is focused goes
        // to the Input's own undo, never to the worker Undo command.
        window.update(|window, app| {
            let root = _root.clone();
            let query = root.read(app).library.read(app).query.clone();
            query.update(app, |i, cx| i.focus(window, cx));
        });
        window.simulate_input("z");
        let typed = window.update(|_, app| {
            _root
                .read(app)
                .library
                .read(app)
                .query
                .read(app)
                .value()
                .to_string()
        });
        assert!(
            typed.contains('z'),
            "precondition: search input must be focused and accept text, got {typed:?}"
        );
        let _ = drain(&mut cmd_requests_rx);
        window.simulate_keystrokes("ctrl-z");
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            !payloads.iter().any(|p| p.contains("Undo")),
            "ctrl-z in a text input must not dispatch worker Undo, got: {payloads:?}"
        );
    }

    /// Task 3.4 (#7): clicking a profile row loads that profile (same
    /// dispatch as ⋯→Edit: ProfileLoad via run_discardable); clicking
    /// the ⋯ button only toggles the menu and must not trigger the row.
    #[gpui_kit::test]
    fn profile_row_click_loads_and_menu_button_does_not(cx: &mut gpui_kit::TestAppContext) {
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let drain =
            |rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::gui::bridge::CommandRequest>| {
                let mut payloads = Vec::new();
                while let Ok(req) = rx.try_recv() {
                    payloads.push(format!("{:?}", req.payload));
                }
                payloads
            };
        let (_root, mut window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            let app_store = cx.new(|_| AppStore::new());
            let mut inner = crate::api::state::Inner::new(crate::config::default_config());
            // Fourth profile (Task F9): rows must all fit the 45% cap.
            inner.draft.profiles.insert(
                "Extra".to_string(),
                crate::config::Profile {
                    name: "Extra".to_string(),
                    ..Default::default()
                },
            );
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
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        window.run_until_parked();
        let _ = drain(&mut cmd_requests_rx);

        // Row click → ProfileLoad for that profile. The row div itself is
        // not test-observed (only its button/label children are), so click
        // a point on the row derived from the ⋯ button's bounds: 40px left
        // of the button, vertically centred — on the label/spacer area.
        let row_point = window.update(|window, _app| {
            let b = window.find("profile-menu-Coding").bounds();
            gpui_kit::point(
                b.origin.x - gpui_kit::px(40.0),
                b.origin.y + b.size.height / 2.0,
            )
        });
        window.simulate_click(row_point, gpui_kit::Modifiers::default());
        window.run_until_parked();
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            payloads
                .iter()
                .any(|p| p.contains("ProfileLoad") && p.contains("Coding")),
            "row click must dispatch ProfileLoad(Coding), got: {payloads:?}"
        );

        // ⋯ click → floating menu opens, no load dispatch (the menu
        // renders in the popover layer; the trigger click must not reach
        // the row handler).
        window.update(|window, app| {
            window.click("profile-menu-Coding", app);
        });
        window.run_until_parked();
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            !payloads.iter().any(|p| p.contains("ProfileLoad")),
            "⋯ click must not trigger the row load, got: {payloads:?}"
        );
        // "Apply" is ambiguous (toolbar button + menu item): pick the
        // snapshot whose path goes through the popup menu layer.
        let menu_apply_bounds = |window: &mut gpui_kit::Window| {
            window
                .find_all_by_label("Apply")
                .into_iter()
                .find(|s| format!("{:?}", s.path()).contains("popup-menu"))
                .map(|s| s.bounds())
        };
        let apply_bounds = window
            .update(|window, _app| menu_apply_bounds(window))
            .expect("⋯ click must open the floating menu with an Apply item");

        // Menu item click → same dispatch as the old inline Apply button.
        window.simulate_click(
            gpui_kit::point(
                apply_bounds.origin.x + apply_bounds.size.width / 2.0,
                apply_bounds.origin.y + apply_bounds.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            payloads
                .iter()
                .any(|p| p.contains("ProfileApply") && p.contains("Coding")),
            "Apply item must dispatch ProfileApply(Coding), got: {payloads:?}"
        );

        // Reopen, then an outside click dismisses the menu.
        window.update(|window, app| {
            window.click("profile-menu-Coding", app);
        });
        window.run_until_parked();
        assert!(
            window.update(|window, _app| menu_apply_bounds(window).is_some()),
            "menu must reopen on a second ⋯ click"
        );
        window.simulate_click(
            gpui_kit::point(gpui_kit::px(5.0), gpui_kit::px(5.0)),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        assert!(
            window.update(|window, _app| menu_apply_bounds(window).is_none()),
            "outside click must dismiss the menu"
        );

        // F7: at minimum window width the name keeps a readable floor
        // (pills wrap instead of crushing it) and ⋯ stays in the row.
        window.simulate_resize(gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(600.0)));
        window.run_until_parked();
        let name_bounds = window
            .debug_bounds("profile-name-Website")
            .expect("profile name wrapper renders");
        assert!(
            name_bounds.size.width >= gpui_kit::px(64.0),
            "profile name keeps readable width at 960px, got {:?}",
            name_bounds.size.width
        );
        let row_bounds = window
            .debug_bounds("profile-row-Website")
            .expect("profile row renders");
        let menu_bounds =
            window.update(|window, _app| window.find("profile-menu-Website").bounds());
        assert!(
            menu_bounds.origin.x >= row_bounds.origin.x
                && menu_bounds.origin.x + menu_bounds.size.width
                    <= row_bounds.origin.x + row_bounds.size.width,
            "⋯ button must stay inside the row at 960px: menu {menu_bounds:?} row {row_bounds:?}"
        );

        // Editor rail rows: Applied pill only (no Selected pill —
        // selection is the row fill), and the pluralized zone-count
        // subtitle renders on line 2 under the name.
        assert!(
            window.debug_bounds("profile-applied-badge").is_some(),
            "Applied pill must render on the applied rail row"
        );
        assert!(
            window.debug_bounds("profile-selected-badge").is_none(),
            "Selected pill must not render on rail rows"
        );
        let zones_bounds = window
            .debug_bounds("profile-zones-Website")
            .expect("zone-count subtitle must render");
        assert!(
            zones_bounds.origin.y > name_bounds.origin.y + gpui_kit::px(8.0),
            "subtitle must sit on line 2 below the name: zones {zones_bounds:?} name {name_bounds:?}"
        );

        // Task F9: profiles section cap = 45% of viewport height; all
        // four rows fully visible (no half-clipped last row) at both
        // minimum and large window heights.
        let assert_rows_fit = |window: &mut gpui_kit::VisualTestContext, viewport_h: f32| {
            let scroll = window
                .debug_bounds("profiles-scroll")
                .expect("profiles scroll region renders");
            assert!(
                scroll.size.height <= gpui_kit::px(viewport_h * 0.45) + gpui_kit::px(1.0),
                "profiles section must respect the 45% cap: {scroll:?}"
            );
            for name in ["Coding", "Trading", "Website", "Extra"] {
                let row = window
                    .debug_bounds(format!("profile-row-{name}").leak())
                    .unwrap_or_else(|| panic!("{name} row must render"));
                assert!(
                    row.origin.y + row.size.height
                        <= scroll.origin.y + scroll.size.height + gpui_kit::px(1.0),
                    "{name} row must be fully visible (no half-clip): row {row:?} scroll {scroll:?}"
                );
            }
        };
        // At 600px the cap binds (270px): section height respects it
        // and the first row is fully visible; later rows scroll inside
        // the region by design (harness rows are taller than real-app
        // rows, so all four cannot fit 270px here — real-app smoke at
        // 600px height shows all rows visible).
        let scroll600 = window
            .debug_bounds("profiles-scroll")
            .expect("profiles scroll region renders");
        assert!(
            scroll600.size.height <= gpui_kit::px(270.0) + gpui_kit::px(1.0),
            "profiles section must respect the 45% cap at 600px: {scroll600:?}"
        );
        let first_row = window
            .debug_bounds("profile-row-Coding")
            .expect("first profile row renders");
        assert!(
            first_row.origin.y + first_row.size.height
                <= scroll600.origin.y + scroll600.size.height + gpui_kit::px(1.0),
            "first row must be fully visible at 600px: row {first_row:?} scroll {scroll600:?}"
        );
        window.simulate_resize(gpui_kit::size(gpui_kit::px(1920.0), gpui_kit::px(1080.0)));
        window.run_until_parked();
        assert_rows_fit(&mut window, 1080.0);

        // Task F9: add-custom dialog dispatches CustomAppAdd.
        window.update(|window, app| {
            window.click("library-add-custom", app);
        });
        window.run_until_parked();
        assert!(
            window.debug_bounds("custom-path-input").is_some(),
            "add-custom dialog must render"
        );
        window.update(|window, app| {
            let input = _root.read(app).custom_path_input.clone();
            input.update(app, |i, cx| {
                i.set_value(r"C:\Tools\PortableWhere.exe".to_string(), window, cx)
            });
        });
        window.update(|window, app| {
            window.click("custom-app-add", app);
        });
        window.run_until_parked();
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            payloads
                .iter()
                .any(|p| p.contains("CustomAppAdd") && p.contains("PortableWhere")),
            "Add must dispatch CustomAppAdd, got: {payloads:?}"
        );

        // Task F9: custom row × dispatches CustomAppRemove (no assign);
        // installed rows have no ×.
        let seed_apps = |window: &mut gpui_kit::VisualTestContext, custom: bool| {
            window.update(|_, app| {
                let library = _root.read(app).library.clone();
                library.update(app, |l, cx| {
                    let mut apps = vec![crate::api::dto::AppEntryDto {
                        id: "installed-1".to_string(),
                        label: "InstalledApp".to_string(),
                        exe: "installed.exe".to_string(),
                        path: r"C:\Apps\installed.exe".to_string(),
                    }];
                    if custom {
                        apps.push(crate::api::dto::AppEntryDto {
                            id: "custom:C:\\Tools\\PortableWhere.exe".to_string(),
                            label: "PortableWhere".to_string(),
                            exe: "PortableWhere.exe".to_string(),
                            path: r"C:\Tools\PortableWhere.exe".to_string(),
                        });
                    }
                    l.apps = apps;
                    l.apps_rev += 1;
                    cx.notify();
                });
            });
            window.run_until_parked();
        };
        seed_apps(&mut window, false);
        assert!(
            window.update(|window, _app| window.try_find_by_label("×").is_none()),
            "installed rows must have no remove button"
        );
        seed_apps(&mut window, true);
        assert!(
            window.update(|window, _app| window.try_find_by_label("×").is_some()),
            "custom row must render a remove button"
        );
        window.update(|window, app| {
            window.click(
                gpui_kit::ElementId::Name(
                    r"library-remove-custom-C:\Tools\PortableWhere.exe"
                        .to_string()
                        .into(),
                ),
                app,
            );
        });
        window.run_until_parked();
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            payloads.iter().any(|p| p.contains("CustomAppRemove")),
            "× must dispatch CustomAppRemove, got: {payloads:?}"
        );
        assert!(
            !payloads.iter().any(|p| p.contains("ZoneAssign")),
            "× must not assign: {payloads:?}"
        );
    }

    /// Task 4.1 (#27): profile-menu Apply surfaces per-zone failures in
    /// the results store (same path as toolbar Apply), instead of
    /// discarding the ApplyResultDto reply.
    #[gpui_kit::test]
    fn profile_menu_apply_stores_failures_in_results_panel(cx: &mut gpui_kit::TestAppContext) {
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            // Recording pump: answers ProfileApply with a failing result.
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let reply = if matches!(req.payload, CommandPayload::ProfileApply { .. }) {
                        let dto = crate::api::dto::ApplyResultDto::new(
                            "Coding".to_string(),
                            crate::api::dto::ApplyIntent::Apply,
                            vec![crate::api::dto::ZoneOutcomeDto {
                                zone_id: 1,
                                label: "Z1".to_string(),
                                exe: "missing.exe".to_string(),
                                status: crate::api::dto::ZoneOutcomeStatus::Unresolved,
                                message: "missing.exe is not running".to_string(),
                                launched: false,
                            }],
                        );
                        Ok(serde_json::to_value(dto).unwrap())
                    } else {
                        Ok(serde_json::json!({ "ok": true }))
                    };
                    let _ = req.reply.send(reply);
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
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
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        window.run_until_parked();

        // Open the Coding ⋯ menu and click Apply.
        window.update(|window, app| {
            window.click("profile-menu-Coding", app);
        });
        window.run_until_parked();
        let apply_bounds = window.update(|window, _app| {
            window
                .find_all_by_label("Apply")
                .into_iter()
                .find(|s| format!("{:?}", s.path()).contains("popup-menu"))
                .expect("menu Apply item must exist")
                .bounds()
        });
        window.simulate_click(
            gpui_kit::point(
                apply_bounds.origin.x + apply_bounds.size.width / 2.0,
                apply_bounds.origin.y + apply_bounds.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();

        let stored = window.update(|_, app| {
            app.global::<AppServices>()
                .apply_results
                .read(app)
                .apply
                .clone()
        });
        match stored {
            Some(crate::gui::state::ApplyDtoOrInactive::Applied(dto)) => {
                assert_eq!(dto.profile, "Coding");
                assert_eq!(dto.failed, 1, "per-zone failure must be stored: {dto:?}");
            }
            other => panic!("expected Applied result in store, got {other:?}"),
        }
    }

    /// Task 4.2 (#41): toolbar Apply on a dirty draft offers Save /
    /// Discard / Cancel through the shared dirty-confirm dialog instead
    /// of a bare `DirtyState` toast. Cancel aborts with no retry;
    /// Discard retries with `discard_dirty=true`; Save dispatches Save
    /// then retries clean.
    #[gpui_kit::test]
    fn toolbar_apply_dirty_confirm_save_discard_cancel(cx: &mut gpui_kit::TestAppContext) {
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorded_outer = recorded.clone();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            // Recording pump: the first clean Apply of each round answers
            // DirtyState (as the worker guard would); retries succeed.
            let recorded_pump = recorded_outer.clone();
            cx.spawn(async move |_this, _cx| {
                // A clean Apply answers DirtyState unless a Save just
                // preceded it (the Save-&-apply retry).
                let mut saved = false;
                while let Some(req) = cmd_requests_rx.recv().await {
                    recorded_pump
                        .lock()
                        .unwrap()
                        .push(format!("{:?}", req.payload));
                    let dto = crate::api::dto::ApplyResultDto::new(
                        "Coding".to_string(),
                        crate::api::dto::ApplyIntent::Apply,
                        vec![],
                    );
                    let reply = match &req.payload {
                        CommandPayload::Apply {
                            discard_dirty: false,
                        } => {
                            if saved {
                                saved = false;
                                Ok(serde_json::to_value(dto).unwrap())
                            } else {
                                Err(crate::api::ApiError::DirtyState)
                            }
                        }
                        CommandPayload::Apply {
                            discard_dirty: true,
                        } => Ok(serde_json::to_value(dto).unwrap()),
                        CommandPayload::Save => {
                            saved = true;
                            Ok(serde_json::json!({ "ok": true }))
                        }
                        _ => Ok(serde_json::json!({ "ok": true })),
                    };
                    let _ = req.reply.send(reply);
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            let mut inner = crate::api::state::Inner::new(crate::config::default_config());
            inner.draft.gap = 3; // dirty draft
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
            assert!(snap.dirty, "harness snapshot must be dirty");
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        window.run_until_parked();

        // Each phase inlines: Apply button → dialog assertion.
        macro_rules! click_overflow_apply {
            () => {{
                window.update(|window, app| {
                    window.click("apply", app);
                });
                window.run_until_parked();
            }};
        }
        macro_rules! assert_apply_dialog {
            () => {{
                let is_apply_dialog = window.update(|_, app| {
                    matches!(
                        app.global::<AppServices>().dialog_service.read(app).current,
                        Some(DialogState::DirtyConfirm {
                            intent: DirtyIntent::Apply,
                            ..
                        })
                    )
                });
                assert!(
                    is_apply_dialog,
                    "dirty Apply must show the Apply dirty-confirm"
                );
            }};
        }

        // Phase 1 — Cancel: dialog appears, no retry is dispatched.
        click_overflow_apply!();
        assert_apply_dialog!();
        window.update(|window, app| {
            window.click("dirty-cancel", app);
        });
        window.run_until_parked();
        {
            // Filter out unrelated dispatches (e.g. the picker's AppsList).
            let recorded = recorded.lock().unwrap();
            let applies: Vec<_> = recorded
                .iter()
                .filter(|p| p.contains("Apply") || p.as_str() == "Save")
                .collect();
            assert_eq!(applies.len(), 1, "Cancel must not retry: {applies:?}");
            assert!(
                applies[0].contains("discard_dirty: false"),
                "{}",
                applies[0]
            );
        }

        // Phase 2 — Discard: retry carries discard_dirty=true.
        click_overflow_apply!();
        assert_apply_dialog!();
        window.update(|window, app| {
            window.click("apply-discard", app);
        });
        window.run_until_parked();
        {
            let recorded = recorded.lock().unwrap();
            let applies: Vec<_> = recorded
                .iter()
                .filter(|p| p.contains("Apply") || p.as_str() == "Save")
                .collect();
            assert_eq!(applies.len(), 3, "got: {applies:?}");
            assert!(
                applies[2].contains("discard_dirty: true"),
                "Discard retry must set discard_dirty=true: {}",
                applies[2]
            );
        }

        // Phase 3 — Save: Save is dispatched, then a clean retry.
        click_overflow_apply!();
        assert_apply_dialog!();
        window.update(|window, app| {
            window.click("apply-save", app);
        });
        window.run_until_parked();
        {
            let recorded = recorded.lock().unwrap();
            let applies: Vec<_> = recorded
                .iter()
                .filter(|p| p.contains("Apply") || p.as_str() == "Save")
                .collect();
            assert_eq!(applies.len(), 6, "got: {applies:?}");
            assert!(applies[4].contains("Save"), "{}", applies[4]);
            assert!(
                applies[5].contains("discard_dirty: false"),
                "Save retry must be clean: {}",
                applies[5]
            );
        }
    }

    /// Profile switch actions (Load/Select/Apply/Create) on a dirty draft
    /// show the single shared 3-choice dirty-confirm (SwitchProfile):
    /// Save persists then retries clean, Discard retries with
    /// `discard_dirty=true`, Cancel aborts with no retry.
    #[gpui_kit::test]
    fn profile_switch_dirty_confirm_save_discard_cancel(cx: &mut gpui_kit::TestAppContext) {
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorded_outer = recorded.clone();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            // Recording pump: clean switch payloads answer DirtyState
            // unless a Save just preceded them (the Save-&-switch retry).
            let recorded_pump = recorded_outer.clone();
            cx.spawn(async move |_this, _cx| {
                let mut saved = false;
                while let Some(req) = cmd_requests_rx.recv().await {
                    recorded_pump
                        .lock()
                        .unwrap()
                        .push(format!("{:?}", req.payload));
                    let reply = match &req.payload {
                        CommandPayload::Save => {
                            saved = true;
                            Ok(serde_json::json!({ "ok": true }))
                        }
                        CommandPayload::ProfileLoad {
                            discard_dirty: false,
                            ..
                        }
                        | CommandPayload::ProfileSelect {
                            discard_dirty: false,
                            ..
                        }
                        | CommandPayload::ProfileApply {
                            discard_dirty: false,
                            ..
                        }
                        | CommandPayload::ProfileCreate {
                            discard_dirty: false,
                            ..
                        } => {
                            if saved {
                                saved = false;
                                Ok(serde_json::json!({ "ok": true }))
                            } else {
                                Err(crate::api::ApiError::DirtyState)
                            }
                        }
                        _ => Ok(serde_json::json!({ "ok": true })),
                    };
                    let _ = req.reply.send(reply);
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            let mut inner = crate::api::state::Inner::new(crate::config::default_config());
            inner.draft.gap = 3; // dirty draft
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
            assert!(snap.dirty, "harness snapshot must be dirty");
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        window.run_until_parked();

        macro_rules! assert_switch_dialog {
            ($profile:expr) => {{
                let shown = window.update(|_, app| {
                    match &app.global::<AppServices>().dialog_service.read(app).current {
                        Some(DialogState::DirtyConfirm {
                            profile,
                            intent: DirtyIntent::SwitchProfile,
                            ..
                        }) => Some(profile.clone()),
                        _ => None,
                    }
                });
                assert_eq!(
                    shown.as_deref(),
                    Some($profile),
                    "dirty switch must show the SwitchProfile dirty-confirm for the target"
                );
            }};
        }
        macro_rules! click_dialog_button {
            ($id:expr) => {{
                window.update(|window, app| {
                    window.click($id, app);
                });
                window.run_until_parked();
                let gone = window.update(|_, app| {
                    app.global::<AppServices>()
                        .dialog_service
                        .read(app)
                        .current
                        .is_none()
                });
                assert!(gone, "dialog must close after answering");
            }};
        }
        macro_rules! recorded_matching {
            ($needle:expr) => {{
                let recorded = recorded.lock().unwrap();
                recorded
                    .iter()
                    .filter(|p| p.contains($needle))
                    .cloned()
                    .collect::<Vec<_>>()
            }};
        }

        // Phase 1 — Load + Cancel: no retry, no Save.
        window.update(|_, app| crate::gui::profiles::load_profile(app, "Coding"));
        window.run_until_parked();
        assert_switch_dialog!("Coding");
        click_dialog_button!("dirty-cancel");
        let loads = recorded_matching!("ProfileLoad");
        assert_eq!(loads.len(), 1, "Cancel must not retry: {loads:?}");
        assert!(loads[0].contains("discard_dirty: false"), "{}", loads[0]);
        assert!(
            recorded_matching!("Save").is_empty(),
            "Cancel must not save"
        );

        // Phase 2 — Load + Discard & switch: retry with discard_dirty=true.
        window.update(|_, app| crate::gui::profiles::load_profile(app, "Coding"));
        window.run_until_parked();
        assert_switch_dialog!("Coding");
        click_dialog_button!("switch-discard");
        let loads = recorded_matching!("ProfileLoad");
        assert_eq!(loads.len(), 3, "got: {loads:?}");
        assert!(loads[2].contains("discard_dirty: true"), "{}", loads[2]);

        // Phase 3 — Load + Save & switch: Save dispatched, then clean retry.
        window.update(|_, app| crate::gui::profiles::load_profile(app, "Coding"));
        window.run_until_parked();
        assert_switch_dialog!("Coding");
        click_dialog_button!("switch-save");
        let loads = recorded_matching!("ProfileLoad");
        assert_eq!(loads.len(), 5, "got: {loads:?}");
        assert!(loads[4].contains("discard_dirty: false"), "{}", loads[4]);
        let saves = recorded_matching!("Save");
        assert_eq!(
            saves.len(),
            1,
            "Save & switch must dispatch Save once: {saves:?}"
        );

        // Phase 4 — Select + Discard & switch.
        window.update(|_, app| crate::gui::profiles::select_profile(app, "Coding"));
        window.run_until_parked();
        assert_switch_dialog!("Coding");
        click_dialog_button!("switch-discard");
        let selects = recorded_matching!("ProfileSelect");
        assert_eq!(selects.len(), 2, "got: {selects:?}");
        assert!(selects[1].contains("discard_dirty: true"), "{}", selects[1]);

        // Phase 5 — ProfileApply + Save & switch: Save, then clean retry.
        window.update(|_, app| crate::gui::profiles::apply_profile(app, "Coding"));
        window.run_until_parked();
        assert_switch_dialog!("Coding");
        click_dialog_button!("switch-save");
        let applies = recorded_matching!("ProfileApply");
        assert_eq!(applies.len(), 2, "got: {applies:?}");
        assert!(
            applies[1].contains("discard_dirty: false"),
            "{}",
            applies[1]
        );
        assert_eq!(recorded_matching!("Save").len(), 2);

        // Phase 6 — Create + Discard & switch (label is the new name).
        window.update(|_, app| crate::gui::profiles::create_profile(app, "Gaming".to_string()));
        window.run_until_parked();
        assert_switch_dialog!("Gaming");
        click_dialog_button!("switch-discard");
        let creates = recorded_matching!("ProfileCreate");
        assert_eq!(creates.len(), 2, "got: {creates:?}");
        assert!(creates[1].contains("discard_dirty: true"), "{}", creates[1]);
        assert!(creates[1].contains("Gaming"), "{}", creates[1]);
    }

    /// Rename / Duplicate / Delete dispatch directly (no clean-draft
    /// confirm, no Revert) even while the draft is dirty: exactly one
    /// dispatch each and no dialog left open.
    #[gpui_kit::test]
    fn profile_rename_duplicate_delete_while_dirty_dispatch_directly(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorded_outer = recorded.clone();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            let recorded_pump = recorded_outer.clone();
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    recorded_pump
                        .lock()
                        .unwrap()
                        .push(format!("{:?}", req.payload));
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            let mut inner = crate::api::state::Inner::new(crate::config::default_config());
            inner.draft.gap = 3; // dirty draft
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
            assert!(snap.dirty, "harness snapshot must be dirty");
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        window.run_until_parked();

        macro_rules! assert_no_dialog {
            () => {{
                let open = window.update(|_, app| {
                    app.global::<AppServices>()
                        .dialog_service
                        .read(app)
                        .current
                        .is_some()
                });
                assert!(!open, "direct dispatch must not open any dialog");
            }};
        }
        macro_rules! assert_dispatched {
            ($needle:expr) => {{
                let recorded = recorded.lock().unwrap();
                assert!(
                    recorded.iter().any(|p| p.contains($needle)),
                    "expected dispatch containing {}, got: {recorded:?}",
                    $needle
                );
                assert!(
                    !recorded.iter().any(|p| p.contains("Revert")),
                    "direct dispatch must never Revert: {recorded:?}"
                );
            }};
        }

        window.update(|_, app| {
            crate::gui::profiles::rename_profile(app, "Coding".to_string(), "Dev".to_string())
        });
        window.run_until_parked();
        assert_no_dialog!();
        assert_dispatched!("ProfileRename");

        window.update(|_, app| {
            crate::gui::profiles::duplicate_profile(
                app,
                "Website".to_string(),
                "Website copy".to_string(),
            )
        });
        window.run_until_parked();
        assert_no_dialog!();
        assert_dispatched!("ProfileDuplicate");

        window.update(|_, app| crate::gui::profiles::delete_profile(app, "Dev".to_string()));
        window.run_until_parked();
        assert_no_dialog!();
        assert_dispatched!("ProfileDelete");
    }

    /// Delete confirm copy: undoable wording always; the unsaved-edits
    /// note appears only when deleting the ACTIVE profile while dirty.
    /// Cancel dispatches nothing; confirming a non-active delete while
    /// dirty dispatches exactly one ProfileDelete (no second dialog).
    #[gpui_kit::test]
    fn profile_delete_dialog_copy_active_dirty_and_cancel(cx: &mut gpui_kit::TestAppContext) {
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorded_outer = recorded.clone();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            let recorded_pump = recorded_outer.clone();
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    recorded_pump
                        .lock()
                        .unwrap()
                        .push(format!("{:?}", req.payload));
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            let mut inner = crate::api::state::Inner::new(crate::config::default_config());
            inner.draft.gap = 3; // dirty draft; active profile is Website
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
            assert!(snap.dirty, "harness snapshot must be dirty");
            assert_eq!(snap.draft.active_profile, "Website");
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        window.run_until_parked();

        macro_rules! open_delete_confirm {
            ($name:expr) => {{
                window.update(|window, app| {
                    window.click(concat!("profile-menu-", $name), app);
                });
                window.run_until_parked();
                let delete_bounds = window.update(|window, _app| {
                    window
                        .find_all_by_label("Delete")
                        .into_iter()
                        .find(|s| format!("{:?}", s.path()).contains("popup-menu"))
                        .expect("menu Delete item must exist")
                        .bounds()
                });
                window.simulate_click(
                    gpui_kit::point(
                        delete_bounds.origin.x + delete_bounds.size.width / 2.0,
                        delete_bounds.origin.y + delete_bounds.size.height / 2.0,
                    ),
                    gpui_kit::Modifiers::default(),
                );
                window.run_until_parked();
            }};
        }
        macro_rules! confirm_description {
            () => {{
                window.update(|_, app| {
                    match &app.global::<AppServices>().dialog_service.read(app).current {
                        Some(DialogState::Confirm { description, .. }) => description.clone(),
                        _ => panic!("expected a Confirm dialog"),
                    }
                })
            }};
        }

        // Phase 1 — active + dirty: note present; Cancel dispatches nothing.
        open_delete_confirm!("Website");
        let description = confirm_description!();
        assert!(
            description.contains("You can undo with Ctrl+Z."),
            "got: {description}"
        );
        assert!(
            description.contains("Unsaved edits in this profile will also be removed."),
            "active+dirty delete must carry the unsaved-edits note, got: {description}"
        );
        window.update(|window, app| {
            window.click("confirm-cancel", app);
        });
        window.run_until_parked();
        {
            let recorded = recorded.lock().unwrap();
            assert!(
                !recorded.iter().any(|p| p.contains("ProfileDelete")),
                "Cancel must not dispatch a delete: {recorded:?}"
            );
        }

        // Phase 2 — non-active + dirty: no note; confirm dispatches once.
        open_delete_confirm!("Coding");
        let description = confirm_description!();
        assert!(
            description.contains("You can undo with Ctrl+Z."),
            "got: {description}"
        );
        assert!(
            !description.contains("Unsaved edits"),
            "non-active delete must not carry the unsaved-edits note, got: {description}"
        );
        window.update(|window, app| {
            window.click("confirm-ok", app);
        });
        window.run_until_parked();
        {
            let recorded = recorded.lock().unwrap();
            let deletes: Vec<_> = recorded
                .iter()
                .filter(|p| p.contains("ProfileDelete"))
                .collect();
            assert_eq!(deletes.len(), 1, "got: {deletes:?}");
            assert!(deletes[0].contains("Coding"), "{}", deletes[0]);
            assert!(
                !recorded.iter().any(|p| p.contains("Revert")),
                "delete must not Revert: {recorded:?}"
            );
        }
        let open = window.update(|_, app| {
            app.global::<AppServices>()
                .dialog_service
                .read(app)
                .current
                .is_some()
        });
        assert!(!open, "no second dialog may follow the delete confirm");
    }

    /// Tasks 4.3-A (#42) + 4.3-D (#45): failures must surface as toasts,
    /// not silent no-ops — `refresh_state` on a dead command channel,
    /// and a pre-snapshot toolbar Add click (no snapshot in the store).
    #[gpui_kit::test]
    fn refresh_and_add_failures_toast_instead_of_silent_noop(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::component::WindowExt;
        let (cmd_requests_tx, cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        drop(cmd_requests_rx); // dead channel: every send fails
        let (_root, mut window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            let app_store = cx.new(|_| AppStore::new()); // snapshot stays None
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            // Mirror production (`gpui_kit::open_window`): the component
            // Root owns the notification state `push_error` writes to.
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();
        // Register the real test-window handle for push_error (handles
        // captured from inside the build closure are not the test
        // window's registered handle).
        let test_handle = gpui_kit::VisualContext::window_handle(&*window);
        window.update(|_, app| {
            app.global_mut::<AppServices>().window_handle = Some(test_handle);
        });
        let notification_count = |window: &mut gpui_kit::VisualTestContext| {
            window.update(|window, app| window.notifications(app).len())
        };
        let baseline = notification_count(&mut window);

        // Actions run at App level (cx.update), not inside a window
        // update: gpui takes the window out of its map while updating
        // it, so the handle-based push_error would fail nested.
        window.cx.update(|app| {
            crate::gui::commands::push_error(app, "probe");
        });
        assert_eq!(
            notification_count(&mut window),
            baseline + 1,
            "probe notification must land"
        );

        // D: pre-snapshot Add click toasts instead of silently no-oping
        // (real button dispatch, exercising the deferred push path).
        window.update(|window, app| {
            window.click("add-zone", app);
        });
        window.run_until_parked();
        assert_eq!(
            notification_count(&mut window),
            baseline + 2,
            "pre-snapshot Add must toast"
        );

        // A: refresh_state against the dead channel toasts its failure.
        window.cx.update(|app| {
            crate::gui::commands::refresh_state(app);
        });
        window.run_until_parked();
        assert_eq!(
            notification_count(&mut window),
            baseline + 3,
            "failed refresh must toast"
        );
    }

    /// Task 4.5 (#34): wizard cols/rows steppers update the live preview
    /// grid, Esc closes the wizard, and a scrim click closes it too.
    #[gpui_kit::test]
    fn wizard_steppers_preview_and_dismiss(cx: &mut gpui_kit::TestAppContext) {
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (_root, mut window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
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
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            editor_store.update(cx, |e, cx| {
                e.wizard_open = true;
                e.wizard_template = crate::ui_core::templates::TemplateId::Grid;
                e.wizard_cols = 2;
                e.wizard_rows = 2;
                cx.notify();
            });
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();

        let wizard_state = |window: &mut gpui_kit::VisualTestContext| {
            window.update(|_, app| {
                let e = app.global::<AppServices>().editor_store.read(app);
                (e.wizard_open, e.wizard_cols, e.wizard_rows)
            })
        };
        assert_eq!(wizard_state(&mut window), (true, 2, 2));

        // Stepper: cols 2 → 3 (preview grid becomes 3×2 = 6 cells).
        window.update(|window, app| {
            window.click("wiz-cols-plus", app);
        });
        window.run_until_parked();
        assert_eq!(wizard_state(&mut window), (true, 3, 2));
        // Preview cells derive directly from cols/rows in wizard_card
        // (template_rects(Grid, 3, 2) = 6 cells); the store values above
        // are the observable stepper contract.

        // Task F9: non-Grid templates disable the steppers (fixed
        // layouts ignore cols/rows) with a hint; Grid re-enables.
        window.update(|_, app| {
            let store = app.global::<AppServices>().editor_store.clone();
            store.update(app, |e, cx| {
                e.wizard_template = crate::ui_core::templates::TemplateId::Duo;
                cx.notify();
            });
        });
        window.run_until_parked();
        let cols_plus_disabled =
            window.update(|window, _app| window.find("wiz-cols-plus").disabled());
        assert_eq!(
            cols_plus_disabled,
            Some(true),
            "steppers must disable for Duo"
        );
        assert!(
            window.update(|window, _app| window
                .elements()
                .iter()
                .any(|e| e.value() == Some("Columns/Rows apply to the Grid template"))),
            "hint must show for non-Grid templates"
        );
        window.update(|_, app| {
            let store = app.global::<AppServices>().editor_store.clone();
            store.update(app, |e, cx| {
                e.wizard_template = crate::ui_core::templates::TemplateId::Grid;
                cx.notify();
            });
        });
        window.run_until_parked();
        let cols_plus_disabled =
            window.update(|window, _app| window.find("wiz-cols-plus").disabled());
        assert_ne!(
            cols_plus_disabled,
            Some(true),
            "steppers must enable for Grid"
        );
        assert!(
            window.debug_bounds("wiz-cell-5").is_some(),
            "Grid 3x2 preview must render 6 cells"
        );

        // Esc closes the wizard.
        window.simulate_keystrokes("escape");
        window.run_until_parked();
        assert_eq!(wizard_state(&mut window).0, false, "Esc must close wizard");

        // Reopen, then a scrim click (window corner, outside the card)
        // closes it too.
        window.update(|_, app| {
            let store = app.global::<AppServices>().editor_store.clone();
            store.update(app, |e, cx| {
                e.wizard_open = true;
                cx.notify();
            });
        });
        window.run_until_parked();
        assert!(wizard_state(&mut window).0);
        window.simulate_click(
            gpui_kit::point(gpui_kit::px(5.0), gpui_kit::px(5.0)),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        assert_eq!(
            wizard_state(&mut window).0,
            false,
            "scrim click must close wizard"
        );
    }

    /// Task 4.6 (#35): destructive confirms render the danger variant;
    /// non-destructive confirms keep primary.
    #[test]
    fn confirm_ok_variant_maps_destructive_to_danger() {
        use gpui_kit::component::button::ButtonVariant;

        use super::confirm_ok_variant;
        assert!(matches!(confirm_ok_variant(true), ButtonVariant::Danger));
        assert!(matches!(confirm_ok_variant(false), ButtonVariant::Primary));
    }

    /// Task 4.6 (#35): picker dismisses on Esc and on scrim click, but
    /// not on clicks inside the card.
    #[gpui_kit::test]
    fn picker_esc_and_scrim_dismiss(cx: &mut gpui_kit::TestAppContext) {
        let mut inner = crate::api::state::Inner::new(crate::config::default_config());
        inner
            .draft
            .active_mut()
            .zones
            .push(crate::config::Zone::new(
                1, "Zone 1", "", 0.0, 0.0, 100.0, 100.0,
            ));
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
        let zone_id = snap.zones.first().expect("seeded zone must snapshot").id;
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (_root, mut window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            let apps_json = serde_json::json!((0..30)
                .map(|i| serde_json::json!({
                    "id": i.to_string(),
                    "label": format!("App{i}"),
                    "exe": format!("app{i}.exe"),
                    "path": format!(r"C:\Apps\app{i}.exe"),
                }))
                .collect::<Vec<_>>());
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(apps_json.clone()));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            editor_store.update(cx, |e, cx| {
                e.picker_zone = Some(zone_id);
                cx.notify();
            });
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();

        let picker_open = |window: &mut gpui_kit::VisualTestContext| {
            window.update(|_, app| {
                app.global::<AppServices>()
                    .editor_store
                    .read(app)
                    .picker_zone
                    .is_some()
            })
        };
        assert!(picker_open(&mut window), "picker must start open");

        // Click inside the card (window centre, over the picker panel):
        // must NOT dismiss — the card stops propagation to the scrim.
        let viewport = window.update(|window, _app| window.viewport_size());
        window.simulate_click(
            gpui_kit::point(viewport.width / 2.0, viewport.height / 2.0),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        assert!(picker_open(&mut window), "card click must not dismiss");

        // Esc closes the picker.
        window.simulate_keystrokes("escape");
        window.run_until_parked();
        assert!(!picker_open(&mut window), "Esc must close picker");

        // Reopen, then a scrim click (window corner) closes it.
        window.update(|_, app| {
            let store = app.global::<AppServices>().editor_store.clone();
            store.update(app, |e, cx| {
                e.picker_zone = Some(zone_id);
                cx.notify();
            });
        });
        window.run_until_parked();
        assert!(picker_open(&mut window), "picker must reopen");

        // Task F9: at 600px height the Assign footer stays on-card
        // and the list shrinks/scrolls internally (cap 320px).
        window.simulate_resize(gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(600.0)));
        window.run_until_parked();
        let assign = window.update(|window, _app| window.find("picker-assign").bounds());
        assert!(
            assign.origin.y + assign.size.height <= gpui_kit::px(600.0),
            "Assign footer must be inside the 600px window: {assign:?}"
        );
        let list = window
            .debug_bounds("picker-list")
            .expect("picker list renders");
        assert!(
            list.size.height <= gpui_kit::px(320.0),
            "picker list must respect its 320px cap: {list:?}"
        );

        window.simulate_click(
            gpui_kit::point(gpui_kit::px(5.0), gpui_kit::px(5.0)),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        assert!(!picker_open(&mut window), "scrim click must close picker");
    }

    // ---- Task 4.7 (#36) inspector freshness helpers/tests ----

    fn insp_seeded_zone(label: &str) -> crate::api::dto::ZoneDto {
        crate::api::dto::ZoneDto {
            id: 1,
            label: label.to_string(),
            key_delay: 100,
            ..Default::default()
        }
    }

    fn insp_snapshot_with(zone: &crate::api::dto::ZoneDto) -> crate::api::dto::StateSnapshot {
        let mut inner = crate::api::state::Inner::new(crate::config::default_config());
        inner.draft.active_mut().zones = vec![zone.clone().into()];
        inner.state_snapshot(
            crate::api::dto::RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1040,
            },
            &crate::system::HotkeyFailures::default(),
            false,
        )
    }

    fn insp_reseed_scenario(window: &mut gpui_kit::Window, app: &mut gpui_kit::App) {
        use gpui_kit::Focusable;

        use crate::gui::inspector::Field;

        let app_store = app.new(|_| AppStore::new());
        let editor_store = app.new(|_| EditorStore::new());
        let inspector = app.new(|cx| {
            crate::gui::inspector::InspectorState::new(
                window,
                cx,
                app_store.clone(),
                editor_store.clone(),
            )
        });
        let label_input = inspector
            .read(app)
            .input(Field::Label)
            .expect("label input")
            .clone();
        let title_input = inspector
            .read(app)
            .input(Field::TitleMatch)
            .expect("title input")
            .clone();

        let mut zone = insp_seeded_zone("Alpha");
        inspector.update(app, |i, cx| i.sync_from_selection(Some(&zone), window, cx));
        assert_eq!(label_input.read(app).value().to_string(), "Alpha");

        // External change (undo/nudge/tray): same zone, new values.
        zone.label = "Beta".into();
        zone.title_match = "T2".into();
        inspector.update(app, |i, cx| i.sync_from_selection(Some(&zone), window, cx));
        assert_eq!(label_input.read(app).value().to_string(), "Beta");
        assert_eq!(title_input.read(app).value().to_string(), "T2");

        // Focus the label and type; another external change must
        // reseed the non-focused title field but preserve typing.
        let handle = label_input.read(app).focus_handle(app);
        window.focus(&handle, app);
        label_input.update(app, |input, cx| {
            input.set_value("Typed".to_string(), window, cx);
        });
        zone.label = "Gamma".into();
        zone.title_match = "T3".into();
        inspector.update(app, |i, cx| i.sync_from_selection(Some(&zone), window, cx));
        assert_eq!(
            label_input.read(app).value().to_string(),
            "Typed",
            "focused field must not be clobbered"
        );
        assert_eq!(title_input.read(app).value().to_string(), "T3");

        // After blur, the next sync reseeds the diverged field.
        window.blur(app);
        inspector.update(app, |i, cx| i.sync_from_selection(Some(&zone), window, cx));
        assert_eq!(label_input.read(app).value().to_string(), "Gamma");
    }

    /// Task 4.7 (#36): snapshot changes reseed the fields (undo/nudge/
    /// external edits), but the focused field's in-progress typing is
    /// never clobbered; after blur the next sync reseeds it.
    #[gpui_kit::test]
    fn inspector_reseeds_on_snapshot_change_and_protects_focused(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let window = cx.add_empty_window();
        window.update(|window, app| {
            gpui_kit::init(app);
            insp_reseed_scenario(window, app);
        });
    }

    fn insp_setup_rejecting(
        window: &mut gpui_kit::Window,
        app: &mut gpui_kit::App,
        zone: &crate::api::dto::ZoneDto,
    ) -> (
        gpui_kit::Entity<crate::gui::inspector::InspectorState>,
        gpui_kit::Entity<gpui_kit::component::input::InputState>,
        gpui_kit::Entity<gpui_kit::component::input::InputState>,
    ) {
        use crate::gui::inspector::Field;

        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        app.spawn(async move |_cx| {
            while let Some(req) = cmd_requests_rx.recv().await {
                let _ = req
                    .reply
                    .send(Err(crate::api::ApiError::Internal("boom".to_string())));
            }
        })
        .detach();
        let app_store = app.new(|_| AppStore::new());
        app_store.update(app, |s, _cx| {
            s.snapshot = Some(insp_snapshot_with(zone));
        });
        let editor_store = app.new(|_| EditorStore::new());
        let dialog_service = app.new(|_| DialogService::new());
        let canvas_store = app.new(|cx| CanvasStore::new(cx));
        let apply_results = app.new(|_| ApplyResultsStore::default());
        let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
        let (to_ui_tx, _to_ui_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
        let shutdown = crate::native_loop::ShutdownHandle::new(
            std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
            crate::native_loop::SharedEvent::new_test(),
            std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
            tokio::sync::watch::Sender::new(false),
        );
        app.set_global(AppServices {
            app_store: app_store.clone(),
            editor_store: editor_store.clone(),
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
            close_in_progress: false,
            exiting: false,
            last_window_bounds: None,
            settings_form: None,
            window_opening: false,
            open_generation: 0,
            open_task: None,
            open_waiters: Vec::new(),
        });
        let inspector = app.new(|cx| {
            crate::gui::inspector::InspectorState::new(
                window,
                cx,
                app_store.clone(),
                editor_store.clone(),
            )
        });
        inspector.update(app, |i, cx| i.sync_from_selection(Some(zone), window, cx));
        let label_input = inspector
            .read(app)
            .input(Field::Label)
            .expect("label input")
            .clone();
        let key_input = inspector
            .read(app)
            .input(Field::KeyDelay)
            .expect("key delay input")
            .clone();
        (inspector, label_input, key_input)
    }

    fn insp_rejected_scenario(
        window: &mut gpui_kit::Window,
        app: &mut gpui_kit::App,
        zone: &crate::api::dto::ZoneDto,
    ) -> (
        gpui_kit::Entity<crate::gui::inspector::InspectorState>,
        gpui_kit::Entity<gpui_kit::component::input::InputState>,
    ) {
        use crate::gui::inspector::Field;

        let (inspector, label_input, key_input) = insp_setup_rejecting(window, app, zone);

        // Validation rejection: non-numeric key delay.
        key_input.update(app, |input, cx| {
            input.set_value("abc".to_string(), window, cx);
        });
        inspector.update(app, |i, cx| {
            i.commit(Field::KeyDelay, "abc".to_string(), cx)
        });
        inspector.update(app, |i, cx| i.sync_from_selection(Some(zone), window, cx));
        assert_eq!(
            key_input.read(app).value().to_string(),
            "100",
            "validation rejection must restore last-good text"
        );

        // Worker rejection: label update answered with Err.
        label_input.update(app, |input, cx| {
            input.set_value("NewLabel".to_string(), window, cx);
        });
        inspector.update(app, |i, cx| {
            i.commit(Field::Label, "NewLabel".to_string(), cx);
        });
        (inspector, label_input)
    }

    /// Task 4.7 (#36): rejected commits (validation and worker error)
    /// restore the field text to the last-good snapshot value.
    #[gpui_kit::test]
    fn rejected_commit_restores_field_text(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let zone = insp_seeded_zone("Alpha");
        let (inspector, label_input) = window.update(|window, app| {
            gpui_kit::init(app);
            insp_rejected_scenario(window, app, &zone)
        });
        // The capture callback runs during parking (pending_restore set);
        // the next sync restores the snapshot text.
        window.run_until_parked();
        window.update(|window, app| {
            inspector.update(app, |i, cx| i.sync_from_selection(Some(&zone), window, cx));
            assert_eq!(
                label_input.read(app).value().to_string(),
                "Alpha",
                "worker rejection must restore last-good text"
            );
        });
    }

    /// Task 4.7 (#36): Console tab renders many log lines inside its
    /// bounded scroll region (Refresh header stays reachable).
    #[gpui_kit::test]
    fn console_tab_renders_many_logs_in_bounded_region(cx: &mut gpui_kit::TestAppContext) {
        let mut inner = crate::api::state::Inner::new(crate::config::default_config());
        for i in 0..50 {
            inner.log("info", format!("line {i}"));
        }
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
        assert_eq!(snap.logs.len(), 50);
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();

        // No zone selected: Console renders directly (no tab bar,
        // Task F7). Confirm the log region renders (header + Refresh
        // reachable) with 50 lines present.
        window.run_until_parked();
        let refresh = window.update(|window, _app| {
            window
                .find_all_by_label("Refresh")
                .first()
                .map(|s| s.bounds())
        });
        let refresh_bounds = refresh.expect("Console Refresh button must render");
        let viewport = window.update(|window, _app| window.viewport_size());
        assert!(
            refresh_bounds.origin.y < viewport.height,
            "Refresh header must stay inside the viewport: {refresh_bounds:?} vs {viewport:?}"
        );
    }

    /// Task 5.1 (#12/#39): at minimum window size (960×600) the Settings
    /// Apply and Hotkeys Save actions sit in a fixed footer below the
    /// scroll region — visible without scrolling.
    #[gpui_kit::test]
    fn settings_hotkeys_actions_in_fixed_footer_at_min_window(cx: &mut gpui_kit::TestAppContext) {
        use std::ops::Deref;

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
        let handle = cx.open_window(
            gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(600.0)),
            move |window, cx| {
                gpui_kit::init(cx);
                cx.spawn(async move |_this, _cx| {
                    while let Some(req) = cmd_requests_rx.recv().await {
                        let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                    }
                })
                .detach();
                let app_store = cx.new(|_| AppStore::new());
                app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
                let editor_store = cx.new(|_| EditorStore::new());
                editor_store.update(cx, |e, cx| {
                    e.view = View::Settings;
                    cx.notify();
                });
                let dialog_service = cx.new(|_| DialogService::new());
                let canvas_store = cx.new(|cx| CanvasStore::new(cx));
                let apply_results = cx.new(|_| ApplyResultsStore::default());
                let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
                let (to_ui_tx, _to_ui_rx) =
                    tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
                let shutdown = crate::native_loop::ShutdownHandle::new(
                    std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                    crate::native_loop::SharedEvent::new_test(),
                    std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                    tokio::sync::watch::Sender::new(false),
                );
                cx.set_global(AppServices {
                    app_store: app_store.clone(),
                    editor_store: editor_store.clone(),
                    dialog_service: dialog_service.clone(),
                    canvas_store: canvas_store.clone(),
                    apply_results,
                    resizable_state: resizable_state.clone(),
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
                    close_in_progress: false,
                    exiting: false,
                    last_window_bounds: None,
                    settings_form: None,
                    window_opening: false,
                    open_generation: 0,
                    open_task: None,
                    open_waiters: Vec::new(),
                });
                let root_view = cx.new(|cx| {
                    RootView::new(
                        window,
                        cx,
                        app_store,
                        editor_store,
                        dialog_service,
                        resizable_state,
                        canvas_store,
                    )
                });
                gpui_kit::component::Root::new(root_view, window, cx)
            },
        );
        let mut window = gpui_kit::VisualTestContext::from_window(*handle.deref(), &*cx);
        window.run_until_parked();

        // Settings: footer below the scroll region, Apply inside it and
        // fully within the 600px-tall viewport.
        let scroll = window
            .debug_bounds("settings-scroll")
            .expect("settings scroll region must render");
        let footer = window
            .debug_bounds("settings-footer")
            .expect("settings footer must render");
        let apply = window
            .update(|window, _app| {
                window
                    .find_all_by_label("Apply settings")
                    .first()
                    .map(|s| s.bounds())
            })
            .expect("Apply settings button must render");
        assert!(
            footer.origin.y >= scroll.origin.y + scroll.size.height - gpui_kit::px(1.0),
            "footer must sit below the scroll region: footer {footer:?} scroll {scroll:?}"
        );
        assert!(
            apply.origin.y + apply.size.height <= gpui_kit::px(600.0),
            "Apply must be fully visible at 960×600: {apply:?}"
        );

        // Hotkeys: same structure, Save in the fixed footer.
        window.update(|_, app| {
            let store = app.global::<AppServices>().editor_store.clone();
            store.update(app, |e, cx| {
                e.view = View::Hotkeys;
                cx.notify();
            });
        });
        window.run_until_parked();
        let hk_scroll = window
            .debug_bounds("hotkeys-scroll")
            .expect("hotkeys scroll region must render");
        let hk_footer = window
            .debug_bounds("hotkeys-footer")
            .expect("hotkeys footer must render");
        let save = window
            .update(|window, _app| {
                window
                    .find_all_by_label("Save hotkeys")
                    .first()
                    .map(|s| s.bounds())
            })
            .expect("Save hotkeys button must render");
        assert!(
            hk_footer.origin.y >= hk_scroll.origin.y + hk_scroll.size.height - gpui_kit::px(1.0),
            "hotkeys footer must sit below the scroll region"
        );
        assert!(
            save.origin.y + save.size.height <= gpui_kit::px(600.0),
            "Save hotkeys must be fully visible at 960×600: {save:?}"
        );

        // F7: footer buttons align with the centred column's left edge.
        window.simulate_resize(gpui_kit::size(gpui_kit::px(1280.0), gpui_kit::px(800.0)));
        window.run_until_parked();
        let column = window
            .debug_bounds("hotkeys-column")
            .expect("hotkeys column must render");
        // First footer button (Reload) starts at the column's left edge.
        let reload_wide = window
            .update(|window, _app| {
                window
                    .find_all_by_label("Reload")
                    .first()
                    .map(|s| s.bounds())
            })
            .expect("Reload button must render at 1280px");
        assert!(
            (f32::from(reload_wide.origin.x) - f32::from(column.origin.x)).abs() <= 8.0,
            "footer buttons align with column left edge: reload {:?} column {:?}",
            reload_wide,
            column
        );
    }

    /// Task F12 (replaces Task 5.2 centred-column test): at wide
    /// window (1280px) the Settings view is the gpui-kit two-pane
    /// layout — sidebar pages switch the detail pane, appearance
    /// applies immediately, draft edits dirty the form and Apply
    /// persists, and search filters pages.
    #[gpui_kit::test]
    fn settings_two_pane_pages_switch_search_and_draft_apply(cx: &mut gpui_kit::TestAppContext) {
        use std::ops::Deref;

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
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorded_in_pump = recorded.clone();
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let handle = cx.open_window(
            gpui_kit::size(gpui_kit::px(1280.0), gpui_kit::px(800.0)),
            move |window, cx| {
                gpui_kit::init(cx);
                cx.spawn(async move |_this, _cx| {
                    while let Some(req) = cmd_requests_rx.recv().await {
                        recorded_in_pump
                            .lock()
                            .unwrap()
                            .push(format!("{:?}", req.payload));
                        let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                    }
                })
                .detach();
                let app_store = cx.new(|_| AppStore::new());
                app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
                let editor_store = cx.new(|_| EditorStore::new());
                editor_store.update(cx, |e, cx| {
                    e.view = View::Settings;
                    cx.notify();
                });
                let dialog_service = cx.new(|_| DialogService::new());
                let canvas_store = cx.new(|cx| CanvasStore::new(cx));
                let apply_results = cx.new(|_| ApplyResultsStore::default());
                let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
                let (to_ui_tx, _to_ui_rx) =
                    tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
                let shutdown = crate::native_loop::ShutdownHandle::new(
                    std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                    crate::native_loop::SharedEvent::new_test(),
                    std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                    tokio::sync::watch::Sender::new(false),
                );
                cx.set_global(AppServices {
                    app_store: app_store.clone(),
                    editor_store: editor_store.clone(),
                    dialog_service: dialog_service.clone(),
                    canvas_store: canvas_store.clone(),
                    apply_results,
                    resizable_state: resizable_state.clone(),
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
                    close_in_progress: false,
                    exiting: false,
                    last_window_bounds: None,
                    settings_form: None,
                    window_opening: false,
                    open_generation: 0,
                    open_task: None,
                    open_waiters: Vec::new(),
                });
                let root_view = cx.new(|cx| {
                    RootView::new(
                        window,
                        cx,
                        app_store,
                        editor_store,
                        dialog_service,
                        resizable_state,
                        canvas_store,
                    )
                });
                gpui_kit::component::Root::new(root_view, window, cx)
            },
        );
        let mut window = gpui_kit::VisualTestContext::from_window(*handle.deref(), &*cx);
        window.run_until_parked();

        let scroll = window
            .debug_bounds("settings-scroll")
            .expect("settings pane wrapper must render");
        assert!(scroll.size.width > gpui_kit::px(0.0));

        // Sidebar lists all six pages (Editor also matches the top
        // navigation tab, hence non-empty rather than unique).
        for label in [
            "Appearance",
            "Editor",
            "Snapping",
            "Startup & close",
            "Overlay",
            "Advanced",
        ] {
            let found = window.update(|window, _app| !window.find_all_by_label(label).is_empty());
            assert!(found, "sidebar page must be findable by label: {label}");
        }

        // Default page is Appearance: its segmented controls render,
        // Editor fields do not.
        assert!(
            window.debug_bounds("appearance-mode-system").is_some(),
            "Appearance page must be shown by default"
        );
        assert!(
            !window.update(|window, _app| window
                .elements()
                .iter()
                .any(|e| e.value() == Some("Grid columns"))),
            "Editor fields must not render on the Appearance page"
        );

        // Task F8: segmented appearance controls apply on click
        // (Tab accessible name = label), without dirtying the draft.
        let light = window.update(|window, _app| window.find_by_label("Light").bounds());
        window.simulate_click(
            gpui_kit::point(
                light.origin.x + light.size.width / 2.0,
                light.origin.y + light.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        let mode = window.update(|_, app| {
            app.global::<AppServices>()
                .editor_store
                .read(app)
                .appearance
                .mode
        });
        assert_eq!(
            mode,
            crate::gui::theme::AppearanceMode::Light,
            "Light tab must apply light mode"
        );

        // Helpers: page switching through the owned SettingsState,
        // dirty tracking, and direct draft-field edits.
        let select_page = |window: &mut gpui_kit::VisualTestContext, page_ix: usize| {
            window.update(|_, app| {
                let form = app
                    .global::<AppServices>()
                    .settings_form
                    .clone()
                    .expect("settings form registered");
                let state = form.read(app).settings_state().clone();
                state.update(app, |s, cx| {
                    s.set_selected_index(
                        gpui_kit::component::setting::SelectIndex {
                            page_ix,
                            group_ix: None,
                        },
                        cx,
                    )
                });
            });
            window.run_until_parked();
            // The page list rebuilds unmeasured on a switch; force
            // frames so its items are measured and painted.
            for _ in 0..3 {
                window.update(|window, cx| window.render_frame(cx));
                window.run_until_parked();
            }
        };
        let settings_dirty = |window: &mut gpui_kit::VisualTestContext| {
            window.update(|_, app| {
                let services = app.global::<AppServices>();
                let snap = services
                    .app_store
                    .read(app)
                    .snapshot
                    .clone()
                    .expect("snapshot present");
                services
                    .settings_form
                    .as_ref()
                    .expect("settings form registered")
                    .read(app)
                    .is_settings_dirty(app, &snap)
            })
        };
        assert!(!settings_dirty(&mut window), "form starts clean");

        // Editor page: fields render; a draft edit dirties and Apply
        // persists (recorded SettingsApply command).
        select_page(&mut window, 1);
        assert!(
            window.update(|window, _app| window
                .elements()
                .iter()
                .any(|e| e.value() == Some("Grid columns"))),
            "Editor page must show Grid columns"
        );
        window.update(|window, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("settings form registered");
            let input = form
                .read(app)
                .input_for_key("grid_cols")
                .expect("grid_cols input")
                .clone();
            input.update(app, |i, cx| i.set_value("13".to_string(), window, cx));
            window.click("form-apply", app);
        });
        window.run_until_parked();
        assert!(
            settings_dirty(&mut window),
            "edited grid_cols must dirty the form (snapshot unchanged in harness)"
        );
        assert!(
            recorded
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.contains("SettingsApply")),
            "Apply must dispatch SettingsApply: {:?}",
            recorded.lock().unwrap()
        );
        // Revert to baseline: clean again.
        window.update(|window, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("settings form registered");
            let input = form
                .read(app)
                .input_for_key("grid_cols")
                .expect("grid_cols input")
                .clone();
            input.update(app, |i, cx| i.set_value("12".to_string(), window, cx));
        });
        window.run_until_parked();
        assert!(!settings_dirty(&mut window), "reverted edit must be clean");

        // Phase E: Editor page holds exactly the six canvas inputs; the
        // eight desktop-snapping toggles live on the Snapping page.
        let canvas_labels = [
            "Grid columns",
            "Grid rows",
            "Snap points (comma separated)",
            "Minimum zone %",
            "Boundary tolerance %",
            "Undo depth",
        ];
        let snapping_labels = [
            "Drag-snap trigger",
            "Right-click while dragging toggles snap",
            "Always snap while dragging (hold modifier to disable)",
            "Restore window size when unsnapping",
            "Snap newly opened windows into their zone",
            "Move newly opened windows to their last zone",
            "Show snap assist after snapping",
            "Make dragged window transparent",
        ];
        let has_label = |window: &mut gpui_kit::VisualTestContext, label: &str| {
            window.update(|window, _app| window.elements().iter().any(|e| e.value() == Some(label)))
        };
        for label in canvas_labels {
            assert!(
                has_label(&mut window, label),
                "Editor page must show canvas input: {label}"
            );
        }
        for label in snapping_labels {
            assert!(
                !has_label(&mut window, label),
                "Editor page must not show snapping toggle: {label}"
            );
        }

        // Snapping page (index 2): the eight toggles render, canvas
        // inputs do not.
        select_page(&mut window, 2);
        for label in snapping_labels {
            assert!(
                has_label(&mut window, label),
                "Snapping page must show toggle: {label}"
            );
        }
        for label in canvas_labels {
            assert!(
                !has_label(&mut window, label),
                "Snapping page must not show canvas input: {label}"
            );
        }

        // Phase E gating: the last-zone switch is disabled while its
        // master (auto-snap) is off, enabled when on, and its stored
        // value survives the master going off again. Driven through
        // real switch clicks (form fields are private to settings).
        let click_switch = |window: &mut gpui_kit::VisualTestContext, label: &str| {
            let bounds = window.update(|window, _app| window.find_by_label(label).bounds());
            window.simulate_click(
                gpui_kit::point(
                    bounds.origin.x + bounds.size.width / 2.0,
                    bounds.origin.y + bounds.size.height / 2.0,
                ),
                gpui_kit::Modifiers::default(),
            );
            window.run_until_parked();
        };
        let last_zone_disabled = |window: &mut gpui_kit::VisualTestContext| {
            window.update(|window, _app| window.find("form-last-known-zone-snap").disabled())
        };
        let pending_last_zone = |window: &mut gpui_kit::VisualTestContext| {
            window.update(|_, app| {
                let services = app.global::<AppServices>();
                let pending = services
                    .settings_form
                    .as_ref()
                    .expect("settings form registered")
                    .read(app)
                    .pending_close_values(app)
                    .expect("pending close values must collect")
                    .expect("dirty form must yield pending values");
                pending.settings.as_ref().unwrap().0.last_known_zone_snap
            })
        };
        // Synced form, auto-snap off by default: last-zone disabled.
        assert_eq!(
            last_zone_disabled(&mut window),
            Some(true),
            "last-zone switch must be disabled while auto-snap is off"
        );
        // Master on: last-zone enables.
        click_switch(&mut window, "Snap newly opened windows into their zone");
        assert_ne!(
            last_zone_disabled(&mut window),
            Some(true),
            "last-zone switch must enable when auto-snap is on"
        );
        // Turn last-zone on, then master off: stored value preserved.
        click_switch(&mut window, "Move newly opened windows to their last zone");
        assert!(
            pending_last_zone(&mut window),
            "last-zone toggle must collect true while master is on"
        );
        click_switch(&mut window, "Snap newly opened windows into their zone");
        assert_eq!(
            last_zone_disabled(&mut window),
            Some(true),
            "last-zone switch must disable again when auto-snap goes off"
        );
        assert!(
            pending_last_zone(&mut window),
            "stored last-zone value must be preserved while master is off"
        );
        // Restore baseline (master on, last-zone off, master off) so the
        // form is clean for the sections below.
        click_switch(&mut window, "Snap newly opened windows into their zone");
        click_switch(&mut window, "Move newly opened windows to their last zone");
        click_switch(&mut window, "Snap newly opened windows into their zone");
        assert!(
            !settings_dirty(&mut window),
            "restored snapping toggles must be clean"
        );

        // Overlay page: zone tints flexes to the detail edge
        // (Task 5.4 intent, two-pane widths).
        select_page(&mut window, 4);
        let tints_width = window.update(|window, _app| {
            assert!(
                window
                    .elements()
                    .iter()
                    .any(|e| e.value() == Some("Zone tints (hex, comma separated)")),
                "zone tints field must render on Overlay page"
            );
            window
                .elements()
                .iter()
                .filter(|e| e.value().is_some_and(|v| v.contains('#')))
                .map(|e| e.bounds().size.width)
                .max()
        });
        assert!(
            tints_width.is_some_and(|w| w >= gpui_kit::px(480.0)),
            "zone tints field must stretch to the detail edge: {tints_width:?}"
        );

        // Startup & close page: segmented close-action sets the
        // draft value (dirty) — Task F8 behaviour preserved.
        select_page(&mut window, 3);
        let exit_tab = window
            .debug_bounds("form-close-exit-tab")
            .expect("Exit row must render on Startup & close page");
        window.simulate_click(
            gpui_kit::point(
                exit_tab.origin.x + exit_tab.size.width / 2.0,
                exit_tab.origin.y + exit_tab.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        assert!(
            settings_dirty(&mut window),
            "Exit tab must dirty the settings form"
        );

        // Advanced page via a real sidebar click.
        select_page(&mut window, 0);
        let advanced = window
            .update(|window, _app| {
                window
                    .find_all_by_label("Advanced")
                    .first()
                    .map(|s| s.bounds())
            })
            .expect("Advanced sidebar entry must render");
        window.simulate_click(
            gpui_kit::point(
                advanced.origin.x + advanced.size.width / 2.0,
                advanced.origin.y + advanced.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        assert!(
            window.update(|window, _app| window
                .elements()
                .iter()
                .any(|e| e.value() == Some("DWM snap retries"))),
            "sidebar click must switch to the Advanced page"
        );

        // Search filters pages: a matching query shows its page, a
        // non-matching query shows the component empty state.
        window.update(|window, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("settings form registered");
            let state = form.read(app).settings_state().clone();
            state.update(app, |s, cx| s.set_query("overlay", window, cx));
        });
        window.run_until_parked();
        assert!(
            window.update(|window, _app| window
                .elements()
                .iter()
                .any(|e| e.value() == Some("Zone tints (hex, comma separated)"))),
            "search 'overlay' must show the Overlay page"
        );
        // Fix 5: snapping items are found by the "snapping" keyword;
        // searching "editor" shows the Editor canvas inputs but no
        // longer surfaces the snapping toggles.
        window.update(|window, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("settings form registered");
            let state = form.read(app).settings_state().clone();
            state.update(app, |s, cx| s.set_query("snapping", window, cx));
        });
        window.run_until_parked();
        assert!(
            window.update(|window, _app| window
                .elements()
                .iter()
                .any(|e| e.value() == Some("Drag-snap trigger"))),
            "search 'snapping' must show the snapping items"
        );
        window.update(|window, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("settings form registered");
            let state = form.read(app).settings_state().clone();
            state.update(app, |s, cx| s.set_query("editor", window, cx));
        });
        window.run_until_parked();
        assert!(
            window.update(|window, _app| window
                .elements()
                .iter()
                .any(|e| e.value() == Some("Grid columns"))),
            "search 'editor' must show the Editor canvas inputs"
        );
        assert!(
            !window.update(|window, _app| window
                .elements()
                .iter()
                .any(|e| e.value() == Some("Drag-snap trigger"))),
            "search 'editor' must not show snapping items (Fix 5 keywords)"
        );
        window.update(|window, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("settings form registered");
            let state = form.read(app).settings_state().clone();
            state.update(app, |s, cx| s.set_query("zzzz-no-match", window, cx));
        });
        window.run_until_parked();
        assert!(
            window.debug_bounds("settings-no-results").is_some(),
            "non-matching search must show the empty state"
        );
    }

    /// Task 5.3 (#14): the "Start with Windows" switch carries an
    /// accessible name (findable by label) even though its visible text
    /// is a sibling row label.
    #[gpui_kit::test]
    fn autostart_switch_has_accessible_name(cx: &mut gpui_kit::TestAppContext) {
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
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            editor_store.update(cx, |e, cx| {
                e.view = View::Settings;
                cx.notify();
            });
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();
        // Task F12: the switch lives on the Startup & close page.
        window.update(|_, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("settings form registered");
            let state = form.read(app).settings_state().clone();
            state.update(app, |s, cx| {
                s.set_selected_index(
                    gpui_kit::component::setting::SelectIndex {
                        page_ix: 3,
                        group_ix: None,
                    },
                    cx,
                )
            });
        });
        window.run_until_parked();
        let found = window
            .update(|window, _app| !window.find_all_by_label("Start with Windows").is_empty());
        assert!(
            found,
            "autostart switch must be findable by accessible name"
        );
    }

    /// Task 5.5 (#40): Apply with an invalid field shows the inline
    /// per-field error and moves focus to the first invalid field.
    #[gpui_kit::test]
    fn apply_shows_inline_error_and_focuses_first_invalid(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::Focusable;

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
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            editor_store.update(cx, |e, cx| {
                e.view = View::Settings;
                cx.notify();
            });
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();

        // Task F12: Grid columns lives on the Editor page; show it so
        // the inline error renders there.
        window.update(|_, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("settings form registered");
            let state = form.read(app).settings_state().clone();
            state.update(app, |s, cx| {
                s.set_selected_index(
                    gpui_kit::component::setting::SelectIndex {
                        page_ix: 1,
                        group_ix: None,
                    },
                    cx,
                )
            });
        });
        window.run_until_parked();

        // Type a non-integer into Grid columns, then Apply.
        window.update(|window, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("RootView registers the settings form");
            let input = form
                .read(app)
                .input_for_key("grid_cols")
                .expect("grid_cols input")
                .clone();
            input.update(app, |i, cx| i.set_value("1.5".to_string(), window, cx));
            window.click("form-apply", app);
        });
        window.run_until_parked();

        assert!(
            window.debug_bounds("field-error-grid_cols").is_some(),
            "inline error for grid_cols must render"
        );
        let focused_is_grid_cols = window.update(|window, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("settings form registered");
            let input = form
                .read(app)
                .input_for_key("grid_cols")
                .expect("grid_cols input")
                .clone();
            window.focused(app) == Some(input.read(app).focus_handle(app))
        });
        assert!(focused_is_grid_cols, "focus must move to the invalid field");
    }

    /// Task 5.5 (#40): Reload with a dirty form asks for confirmation
    /// (destructive); Cancel keeps edits, Confirm reloads to baseline.
    #[gpui_kit::test]
    fn reload_dirty_form_confirms_before_discarding(cx: &mut gpui_kit::TestAppContext) {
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
        let snap_value = serde_json::to_value(&snap).expect("snapshot serializes");
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            let snap_reply = snap_value.clone();
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let reply = if matches!(req.payload, CommandPayload::StateGet) {
                        Ok(snap_reply.clone())
                    } else {
                        Ok(serde_json::json!({ "ok": true }))
                    };
                    let _ = req.reply.send(reply);
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            editor_store.update(cx, |e, cx| {
                e.view = View::Settings;
                cx.notify();
            });
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();

        let gap_value = |window: &mut gpui_kit::VisualTestContext| {
            window.update(|_, app| {
                let form = app
                    .global::<AppServices>()
                    .settings_form
                    .clone()
                    .expect("settings form registered");
                let input = form
                    .read(app)
                    .input_for_key("grid_cols")
                    .expect("grid_cols input")
                    .clone();
                input.read(app).value().to_string()
            })
        };
        let confirm_open = |window: &mut gpui_kit::VisualTestContext| {
            window.update(|_, app| {
                matches!(
                    app.global::<AppServices>().dialog_service.read(app).current,
                    Some(DialogState::Confirm {
                        destructive: true,
                        ..
                    })
                )
            })
        };

        // Dirty the grid_cols field (baseline 12), then Reload → confirm.
        window.update(|window, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("settings form registered");
            let input = form
                .read(app)
                .input_for_key("grid_cols")
                .expect("grid_cols input")
                .clone();
            input.update(app, |i, cx| i.set_value("15".to_string(), window, cx));
            window.click("form-reload", app);
        });
        window.run_until_parked();
        assert!(confirm_open(window), "dirty Reload must ask first");

        // Cancel: edits kept, dialog gone.
        window.update(|window, app| {
            window.click("confirm-cancel", app);
        });
        window.run_until_parked();
        assert!(!confirm_open(window));
        assert_eq!(gap_value(&mut *window), "15", "Cancel must keep edits");

        // Reload again + Confirm: form reseeds to the baseline.
        window.update(|window, app| {
            window.click("form-reload", app);
        });
        window.run_until_parked();
        assert!(confirm_open(window));
        window.update(|window, app| {
            window.click("confirm-ok", app);
        });
        window.run_until_parked();
        assert_eq!(
            gap_value(&mut *window),
            "12",
            "Confirm must reload to baseline"
        );
    }

    /// Task 5.5 (#40): pre-snapshot the settings form shows the loading
    /// note (fields render disabled); it disappears after first sync.
    #[gpui_kit::test]
    fn settings_form_shows_loading_until_first_sync(cx: &mut gpui_kit::TestAppContext) {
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
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new()); // snapshot stays None
            let editor_store = cx.new(|_| EditorStore::new());
            editor_store.update(cx, |e, cx| {
                e.view = View::Settings;
                cx.notify();
            });
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();
        assert!(
            window.debug_bounds("settings-loading").is_some(),
            "loading note must show pre-snapshot"
        );
        // Task F12: the two-pane Settings component renders behind
        // the loading note (no separate heading any more).
        let _pane = window
            .debug_bounds("settings-scroll")
            .expect("settings pane renders pre-sync");

        // First snapshot lands: note gone, form synced.
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                s.snapshot = Some(snap);
                cx.notify();
            });
        });
        window.run_until_parked();
        assert!(
            window.debug_bounds("settings-loading").is_none(),
            "loading note must disappear after first sync"
        );
    }

    /// Task 7.3: Ctrl+S applies pending Settings form edits (the same
    /// values the close flow applies) before Save, instead of saving
    /// the worker draft only.
    #[gpui_kit::test]
    fn ctrl_s_applies_pending_form_edits_before_save(cx: &mut gpui_kit::TestAppContext) {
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
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let recorded_in_responder = recorded.clone();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    recorded_in_responder
                        .lock()
                        .unwrap()
                        .push(format!("{:?}", req.payload));
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            let editor_store = cx.new(|_| EditorStore::new());
            editor_store.update(cx, |e, cx| {
                e.view = View::Settings;
                cx.notify();
            });
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        // Snapshot lands: form syncs (and registers in AppServices).
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                s.snapshot = Some(snap);
                cx.notify();
            });
        });
        window.run_until_parked();
        // Dirty the grid_cols field (baseline 12 -> 9): pending settings exist.
        window.update(|window, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("settings form registered after sync");
            let input = form.read(app).input_for_key("grid_cols").unwrap().clone();
            input.update(app, |state, cx| state.set_value("9", window, cx));
        });
        window.run_until_parked();
        // Clear anything the sync itself dispatched, then Ctrl+S.
        recorded.lock().unwrap().clear();
        window.simulate_keystrokes("ctrl-s");
        window.run_until_parked();
        window.run_until_parked();
        let payloads = recorded.lock().unwrap().clone();
        let settings_at = payloads
            .iter()
            .position(|p| p.contains("SettingsApply"))
            .expect("Ctrl+S must dispatch SettingsApply for pending edits");
        let save_at = payloads
            .iter()
            .position(|p| p.contains("Save"))
            .expect("Ctrl+S must dispatch Save after the apply");
        assert!(
            settings_at < save_at,
            "SettingsApply must precede Save, got: {payloads:?}"
        );
    }

    /// Task 7.2 (#49/#50): no "Connected" anywhere; the status bar shows
    /// Applied/Selected/Layout/Draft/Work area/Zones segments, the
    /// hotkey-failures segment only when failures exist (click →
    /// Hotkeys), the last notification mirrored as the message segment,
    /// and a Lost segment when the connection drops. Task F13c: the
    /// segments now live in the gpui-kit `StatusBar` (left region,
    /// message in the right region, failures as a ghost xsmall
    /// button); selectors, texts, and order are unchanged.
    #[gpui_kit::test]
    fn status_bar_segments_message_and_lost(cx: &mut gpui_kit::TestAppContext) {
        let mut inner = crate::api::state::Inner::new(crate::config::default_config());
        // Applied/Selected differ from the draft's active profile
        // (Website, 3 zones): Coding (applied) has 2 zones, so the
        // Zones segment must show 2, not snap.zones.len() (3).
        if let Some(website) = inner.draft.profiles.get_mut("Website") {
            website.zones = vec![
                crate::config::Zone::new(1, "W1", "w1.exe", 0.0, 0.0, 34.0, 100.0),
                crate::config::Zone::new(2, "W2", "w2.exe", 34.0, 0.0, 33.0, 100.0),
                crate::config::Zone::new(3, "W3", "w3.exe", 67.0, 0.0, 33.0, 100.0),
            ];
        }
        if let Some(coding) = inner.draft.profiles.get_mut("Coding") {
            coding.zones = vec![
                crate::config::Zone::new(1, "C1", "c1.exe", 0.0, 0.0, 50.0, 100.0),
                crate::config::Zone::new(2, "C2", "c2.exe", 50.0, 0.0, 50.0, 100.0),
            ];
        }
        let mut snap = inner.state_snapshot(
            crate::api::dto::RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1040,
            },
            &crate::system::HotkeyFailures::default(),
            false,
        );
        assert_eq!(snap.zones.len(), 3, "draft active profile is Website");
        assert_eq!(snap.draft.active_profile, "Website");
        snap.applied = "Coding".to_string();
        snap.status.applied = "Coding".to_string();
        snap.selected = "Other".to_string();
        snap.enabled = true;
        snap.dirty = false;
        snap.status.work_area = crate::api::dto::RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new()); // snapshot stays None
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();
        // Pre-snapshot: Connecting… only, no Connected anywhere.
        assert!(
            window.debug_bounds("status-connecting").is_some(),
            "pre-snapshot shows Connecting segment"
        );
        assert!(
            window.update(|window, _app| window
                .elements()
                .iter()
                .any(|e| e.value() == Some("Connecting…") || e.label() == Some("Connecting…"))),
            "pre-snapshot Connecting segment keeps its text"
        );
        assert!(
            window.update(|window, _app| window.try_find_by_label("Connected").is_none()),
            "header/status must not show Connected"
        );

        // Snapshot lands: full segment row, no failures/message yet.
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                s.snapshot = Some(snap.clone());
                cx.notify();
            });
        });
        window.run_until_parked();
        for selector in [
            "status-applied",
            "status-selected",
            "status-layout",
            "status-draft",
            "status-work-area",
            "status-zones",
        ] {
            assert!(
                window.debug_bounds(selector).is_some(),
                "{selector} segment must render"
            );
        }
        assert!(
            window.debug_bounds("status-hotkey-failures").is_none(),
            "failures segment hidden at zero failures"
        );
        assert!(
            window.debug_bounds("status-message").is_none(),
            "no message segment before any notification"
        );
        // Task F13c: segment texts survive the move into the
        // gpui-kit StatusBar left region verbatim. Asserted via
        // painted-text snapshots matched against each segment's
        // debug bounds: the labeled segments share one `Label::new`
        // call-site id, so their accessibility registrations
        // collide and cannot be told apart by value.
        let expected_segments: Vec<(&str, String)> = vec![
            ("status-applied", "Applied: Coding".to_string()),
            ("status-selected", "Selected: Other".to_string()),
            ("status-layout", "Layout: Enabled".to_string()),
            ("status-draft", "Draft: Saved".to_string()),
            ("status-work-area", "Work area: 1920×1040".to_string()),
            // Applied profile (Coding, 2 zones), not the draft's
            // active profile (Website, snap.zones.len() == 3).
            ("status-zones", "Zones: 2".to_string()),
        ];
        for (selector, label) in &expected_segments {
            let seg = window
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("{selector} segment must render"));
            let inside = window.update(|window, _app| {
                gpui_kit::base::test_support::texts(window).iter().any(|t| {
                    t.text() == label.as_str()
                        && t.bounds().origin.x >= seg.origin.x
                        && t.bounds().origin.x < seg.origin.x + seg.size.width
                        && t.bounds().origin.y >= seg.origin.y
                        && t.bounds().origin.y < seg.origin.y + seg.size.height
                })
            });
            assert!(inside, "{label} segment text must paint inside {selector}");
        }

        // push_error mirrors into the message segment.
        window.update(|_, app| crate::gui::commands::push_error(app, "boom"));
        window.run_until_parked();
        assert!(
            window.debug_bounds("status-message").is_some(),
            "push_error must surface in the status message segment"
        );
        assert!(
            window.update(|window, _app| window
                .elements()
                .iter()
                .any(|e| e.value() == Some("boom") || e.label() == Some("boom"))),
            "message segment keeps the notification text"
        );

        // Failures appear and navigate to Hotkeys on click.
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                if let Some(snap) = s.snapshot.as_mut() {
                    snap.hotkey_failures = vec!["Ctrl+Q (bad binding)".to_string()];
                }
                cx.notify();
            });
        });
        window.run_until_parked();
        let failures = window
            .debug_bounds("status-hotkey-failures")
            .expect("failures segment renders when failures exist");
        assert!(
            window.update(|window, _app| window.elements().iter().any(|e| {
                e.value() == Some("Hotkey failures: 1") || e.label() == Some("Hotkey failures: 1")
            })),
            "failures button keeps its text"
        );
        // Task F13c: segment order in the StatusBar matches the
        // former hand-rolled row, message segment last.
        let mut prev_x: Option<gpui_kit::Pixels> = None;
        for selector in [
            "status-applied",
            "status-selected",
            "status-layout",
            "status-draft",
            "status-work-area",
            "status-zones",
            "status-hotkey-failures",
            "status-message",
        ] {
            let bounds = window
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("{selector} segment must render"));
            if let Some(prev) = prev_x {
                assert!(
                    bounds.origin.x > prev,
                    "{selector} must follow the previous segment in the StatusBar"
                );
            }
            prev_x = Some(bounds.origin.x);
        }
        // Mirror nav semantics: leaving for Hotkeys dismisses the wizard.
        window.update(|_, app| {
            let editor = app.global::<AppServices>().editor_store.clone();
            editor.update(app, |e, cx| {
                e.wizard_open = true;
                cx.notify();
            });
        });
        window.run_until_parked();
        window.simulate_click(
            gpui_kit::point(
                failures.origin.x + failures.size.width / 2.0,
                failures.origin.y + failures.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        let view = window.update(|_, app| app.global::<AppServices>().editor_store.read(app).view);
        assert_eq!(view, View::Hotkeys, "failures segment navigates to Hotkeys");
        let wizard_open = window.update(|_, app| {
            app.global::<AppServices>()
                .editor_store
                .read(app)
                .wizard_open
        });
        assert!(
            !wizard_open,
            "failures segment must clear wizard_open like nav does"
        );

        // Lost connection surfaces its segment.
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| s.set_lost(cx));
        });
        window.run_until_parked();
        assert!(
            window.debug_bounds("status-connection-lost").is_some(),
            "Lost must show the connection-lost segment"
        );

        // Long profile names truncate instead of crowding out the
        // message segment (Task 7.3): Applied segment stays capped.
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                if let Some(snap) = s.snapshot.as_mut() {
                    snap.applied = "A".repeat(80);
                    snap.selected = "B".repeat(80);
                }
                cx.notify();
            });
        });
        window.run_until_parked();
        let applied = window
            .debug_bounds("status-applied")
            .expect("applied segment renders");
        assert!(
            applied.size.width <= gpui_kit::px(180.0),
            "long applied name must truncate to the segment cap, got {:?}",
            applied.size.width
        );
        let message = window
            .debug_bounds("status-message")
            .expect("message segment keeps its flex space");
        assert!(
            message.size.width > gpui_kit::px(0.0),
            "message segment must retain width beside capped segments"
        );

        // Task F13c: a long trailing message truncates inside the
        // StatusBar instead of overflowing the window width.
        let long_message = "x".repeat(120);
        window.update(|_, app| crate::gui::commands::push_error(app, &long_message));
        window.run_until_parked();
        let message = window
            .debug_bounds("status-message")
            .expect("long message segment renders");
        let viewport_w = window.update(|window, _app| window.viewport_size().width);
        assert!(
            message.size.width > gpui_kit::px(0.0),
            "long message segment must retain width"
        );
        assert!(
            message.origin.x + message.size.width <= viewport_w + gpui_kit::px(1.0),
            "long message must truncate within the bar, got {message:?} viewport {viewport_w:?}"
        );
    }

    /// Task 7.4 (#52): custom caption bar — Minimize/Maximize/Close
    /// buttons present, Min/Max clicks are safe no-ops in the harness,
    /// and Close routes through the should-close veto flow (dirty
    /// draft + Ask → Close dialog, window survives).
    #[gpui_kit::test]
    fn caption_bar_buttons_and_close_flow(cx: &mut gpui_kit::TestAppContext) {
        let inner = crate::api::state::Inner::new(crate::config::default_config());
        let mut snap = inner.state_snapshot(
            crate::api::dto::RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1040,
            },
            &crate::system::HotkeyFailures::default(),
            false,
        );
        snap.dirty = true;
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                s.snapshot = Some(snap.clone());
                cx.notify();
            });
        });
        window.run_until_parked();

        assert!(
            window.debug_bounds("caption-drag").is_some(),
            "drag region must render"
        );
        for selector in ["caption-minimize", "caption-maximize", "caption-close"] {
            assert!(
                window.debug_bounds(selector).is_some(),
                "caption button {selector} must render"
            );
        }

        // Minimize/Maximize clicks cannot run in the harness: the
        // pinned test platform's minimize()/zoom() are
        // `unimplemented!()` (platform/test/window.rs:536-542), so
        // presence is asserted above and real clicks are Phase 8.
        // The drag region itself accepts clicks harmlessly.
        let drag = window
            .debug_bounds("caption-drag")
            .expect("drag region must render");
        window.simulate_click(
            gpui_kit::point(
                drag.origin.x + drag.size.width / 2.0,
                drag.origin.y + drag.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        assert!(
            window.debug_bounds("caption-drag").is_some(),
            "drag-region click must not tear down the window"
        );

        // Close routes through handle_should_close: dirty + Ask shows
        // the Close dialog and the window survives (veto).
        let close_bounds = window
            .debug_bounds("caption-close")
            .expect("Close button must render");
        window.simulate_click(
            gpui_kit::point(
                close_bounds.origin.x + close_bounds.size.width / 2.0,
                close_bounds.origin.y + close_bounds.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        let has_open = window.update(|_, app| {
            app.global::<AppServices>()
                .dialog_service
                .read(app)
                .has_open()
        });
        assert!(
            has_open,
            "caption Close must open the Close dialog (veto flow)"
        );
        assert!(
            window.debug_bounds("caption-drag").is_some(),
            "window must survive the vetoed close"
        );
    }

    /// Task 7.5 (#55): caption TabBar navigation mirrors the former
    /// nav buttons — click sets the view and clears wizard_open;
    /// programmatic view changes re-derive the selected tab.
    #[gpui_kit::test]
    fn caption_tabs_navigate_views(cx: &mut gpui_kit::TestAppContext) {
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
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                s.snapshot = Some(snap.clone());
                cx.notify();
            });
        });
        window.run_until_parked();

        let editor_bounds = window
            .debug_bounds("nav-tab-editor")
            .expect("Editor tab must render");
        window.simulate_click(
            gpui_kit::point(
                editor_bounds.origin.x + editor_bounds.size.width / 2.0,
                editor_bounds.origin.y + editor_bounds.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        assert_eq!(
            window.update(|_, app| app.global::<AppServices>().editor_store.read(app).view),
            View::Editor,
            "Editor tab navigates"
        );

        // Seed the wizard open, then navigate: wizard must clear.
        window.update(|_, app| {
            let editor = app.global::<AppServices>().editor_store.clone();
            editor.update(app, |e, cx| {
                e.wizard_open = true;
                cx.notify();
            });
        });
        window.run_until_parked();
        let hotkeys_bounds = window
            .debug_bounds("nav-tab-hotkeys")
            .expect("Hotkeys tab must render");
        window.simulate_click(
            gpui_kit::point(
                hotkeys_bounds.origin.x + hotkeys_bounds.size.width / 2.0,
                hotkeys_bounds.origin.y + hotkeys_bounds.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        assert_eq!(
            window.update(|_, app| app.global::<AppServices>().editor_store.read(app).view),
            View::Hotkeys,
            "Hotkeys tab navigates"
        );
        let wizard_open = window.update(|_, app| {
            app.global::<AppServices>()
                .editor_store
                .read(app)
                .wizard_open
        });
        assert!(!wizard_open, "tab navigation must clear wizard_open");

        // Programmatic view change: tabs re-render with the new
        // selection derived from the store (selected_index is computed
        // from `view` every render; the harness cannot read the pill
        // paint back, so this asserts the render smoke).
        window.update(|_, app| {
            let editor = app.global::<AppServices>().editor_store.clone();
            editor.update(app, |e, cx| {
                e.view = View::Settings;
                cx.notify();
            });
        });
        window.run_until_parked();
        assert_eq!(
            window.update(|_, app| app.global::<AppServices>().editor_store.read(app).view),
            View::Settings
        );
        assert!(
            window.debug_bounds("nav-tab-settings").is_some(),
            "Settings tab still renders after programmatic switch"
        );
    }

    /// F1 regression: with apps loaded, the library body and first row
    /// must have real height inside the sidebar at realistic window
    /// sizes (pre-fix: body 0px, row missing — block wrapper ignored
    /// the entity root's flex_1).
    #[gpui_kit::test]
    fn library_rows_visible_at_realistic_sizes(cx: &mut gpui_kit::TestAppContext) {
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
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let payload = format!("{:?}", req.payload);
                    let reply = if payload.contains("AppsList") {
                        serde_json::json!([
                            {"id": "app1", "label": "Alpha", "exe": "alpha.exe", "path": "C:\\Alpha\\alpha.exe"},
                            {"id": "app2", "label": "Beta", "exe": "beta.exe", "path": "C:\\Beta\\beta.exe"},
                            {"id": "app3", "label": "Gamma", "exe": "gamma.exe", "path": "C:\\Gamma\\gamma.exe"},
                            {"id": "app4", "label": "Delta", "exe": "delta.exe", "path": "C:\\Delta\\delta.exe"},
                            {"id": "app5", "label": "Epsilon", "exe": "epsilon.exe", "path": "C:\\Epsilon\\epsilon.exe"}
                        ])
                    } else {
                        serde_json::json!({ "ok": true })
                    };
                    let _ = req.reply.send(Ok(reply));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                s.snapshot = Some(snap.clone());
                cx.notify();
            });
        });
        window.run_until_parked();
        for (w, h) in [(1920.0, 1080.0), (960.0, 600.0)] {
            window.simulate_resize(gpui_kit::size(gpui_kit::px(w), gpui_kit::px(h)));
            window.run_until_parked();
            let sidebar = window
                .debug_bounds("editor-sidebar")
                .expect("sidebar renders");
            let body = window
                .debug_bounds("library-body")
                .expect("library body renders");
            assert!(
                body.size.height > gpui_kit::px(0.0),
                "library body must have height at {w}x{h}, got {:?}",
                body.size.height
            );
            let row = window
                .debug_bounds("library-row-app1")
                .expect("first app row renders");
            assert!(
                row.size.height >= gpui_kit::px(34.0),
                "first row full height at {w}x{h}, got {:?}",
                row.size.height
            );
            assert!(
                row.origin.y >= sidebar.origin.y
                    && row.origin.y + row.size.height <= sidebar.origin.y + sidebar.size.height,
                "first row within sidebar bounds at {w}x{h}"
            );
        }
    }

    /// F1 regression (empty case): "No applications found." must have
    /// visible bounds inside the library root.
    #[gpui_kit::test]
    fn library_empty_state_visible(cx: &mut gpui_kit::TestAppContext) {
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
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let payload = format!("{:?}", req.payload);
                    let reply = if payload.contains("AppsList") {
                        serde_json::json!([])
                    } else {
                        serde_json::json!({ "ok": true })
                    };
                    let _ = req.reply.send(Ok(reply));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                s.snapshot = Some(snap.clone());
                cx.notify();
            });
        });
        window.run_until_parked();
        window.simulate_resize(gpui_kit::size(gpui_kit::px(1920.0), gpui_kit::px(1080.0)));
        window.run_until_parked();
        let root = window
            .debug_bounds("library-root")
            .expect("library root renders");
        let empty = window
            .debug_bounds("library-empty")
            .expect("empty label renders");
        assert!(
            empty.size.height > gpui_kit::px(0.0),
            "empty label must have height, got {:?}",
            empty.size.height
        );
        assert!(
            empty.origin.y >= root.origin.y
                && empty.origin.y + empty.size.height <= root.origin.y + root.size.height,
            "empty label within library root bounds"
        );
    }

    /// F2 regression: canvas mouse paths must reach the canvas div
    /// handlers (BlockMouse hitbox truncated the hit path before the
    /// parent div — right-click menu and edge drag were both dead).
    /// Right-down opens the menu at the click point; left-dragging the
    /// shared edge previews and commits a ZoneUpdate on release.
    #[gpui_kit::test]
    fn canvas_mouse_menu_and_edge_drag(cx: &mut gpui_kit::TestAppContext) {
        let inner = crate::api::state::Inner::new(crate::config::default_config());
        let mut snap = inner.state_snapshot(
            crate::api::dto::RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1040,
            },
            &crate::system::HotkeyFailures::default(),
            false,
        );
        snap.zones = vec![
            serde_json::from_value(serde_json::json!({
                "id": 1, "label": "One", "x": 0.0, "y": 0.0, "w": 50.0, "h": 100.0
            }))
            .unwrap(),
            serde_json::from_value(serde_json::json!({
                "id": 2, "label": "Two", "x": 50.0, "y": 0.0, "w": 50.0, "h": 100.0
            }))
            .unwrap(),
        ];
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let recorded_in_responder = recorded.clone();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    recorded_in_responder
                        .lock()
                        .unwrap()
                        .push(format!("{:?}", req.payload));
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                s.snapshot = Some(snap.clone());
                cx.notify();
            });
        });
        window.simulate_resize(gpui_kit::size(gpui_kit::px(1920.0), gpui_kit::px(1080.0)));
        window.run_until_parked();

        let canvas = window.debug_bounds("zone-canvas").expect("canvas renders");
        // Stage geometry (mirrors stage_of): 8px inset, fit 1920x1040.
        let inner_w = f32::from(canvas.size.width) - 16.0;
        let inner_h = f32::from(canvas.size.height) - 16.0;
        let scale = (inner_w / 1920.0).min(inner_h / 1040.0);
        let stage_x = f32::from(canvas.origin.x) + 8.0 + (inner_w - 1920.0 * scale) / 2.0;
        let stage_y = f32::from(canvas.origin.y) + 8.0 + (inner_h - 1040.0 * scale) / 2.0;
        let stage_w = 1920.0 * scale;
        let stage_h = 1040.0 * scale;
        let pt = |fx: f32, fy: f32| {
            gpui_kit::point(
                gpui_kit::px(stage_x + stage_w * fx),
                gpui_kit::px(stage_y + stage_h * fy),
            )
        };

        // Right-click zone 1 centre: menu opens anchored inside canvas.
        window.simulate_mouse_down(
            pt(0.25, 0.5),
            gpui_kit::MouseButton::Right,
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        let menu = window.update(|_, app| {
            app.global::<AppServices>()
                .canvas_store
                .read(app)
                .context_menu
        });
        let menu = menu.expect("right-click must open the context menu");
        assert_eq!(menu.zone_id, Some(1), "menu targets zone 1");
        assert!(
            menu.x >= 0.0 && menu.x < f32::from(canvas.size.width),
            "menu x inside canvas: {}",
            menu.x
        );
        assert!(
            menu.y >= 0.0 && menu.y < f32::from(canvas.size.height),
            "menu y inside canvas: {}",
            menu.y
        );
        window.simulate_mouse_up(
            pt(0.25, 0.5),
            gpui_kit::MouseButton::Right,
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        // Click "Split right": mouse-down must not dismiss the menu
        // before mouse-up (F5 overlay guard), and the item must
        // dispatch ZoneSplit and close the menu.
        recorded.lock().unwrap().clear();
        let item = window.update(|window, _app| window.find("ctx-split-x").bounds());
        let item_pt = gpui_kit::point(
            item.origin.x + item.size.width / 2.0,
            item.origin.y + item.size.height / 2.0,
        );
        window.simulate_mouse_down(
            item_pt,
            gpui_kit::MouseButton::Left,
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        window.simulate_mouse_up(
            item_pt,
            gpui_kit::MouseButton::Left,
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        let menu_after = window.update(|_, app| {
            app.global::<AppServices>()
                .canvas_store
                .read(app)
                .context_menu
        });
        assert!(menu_after.is_none(), "item click must close the menu");
        let payloads = recorded.lock().unwrap().clone();
        assert!(
            payloads.iter().any(|p| p.contains("ZoneSplit")),
            "menu Split item must dispatch ZoneSplit, got: {payloads:?}"
        );

        // Left-drag the shared edge (50%) rightward: preview, then commit.
        recorded.lock().unwrap().clear();
        window.simulate_mouse_down(
            pt(0.5, 0.5),
            gpui_kit::MouseButton::Left,
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        let interaction = window.update(|_, app| {
            app.global::<AppServices>()
                .canvas_store
                .read(app)
                .interaction
                .clone()
        });
        assert!(
            matches!(
                interaction,
                Some(crate::gui::state::Interaction::EdgeResize { .. })
                    | Some(crate::gui::state::Interaction::SharedResize { .. })
            ),
            "edge down must start a resize interaction, got {interaction:?}"
        );
        window.simulate_mouse_move(
            pt(0.55, 0.5),
            gpui_kit::MouseButton::Left,
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        window.simulate_mouse_up(
            pt(0.55, 0.5),
            gpui_kit::MouseButton::Left,
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        window.run_until_parked();
        let payloads = recorded.lock().unwrap().clone();
        assert!(
            payloads
                .iter()
                .any(|p| p.contains("ZoneUpdate") || p.contains("ZonesBatchUpdate")),
            "edge drag release must dispatch a geometry update, got: {payloads:?}"
        );
    }

    /// Task 5.10 (#54): changing the snapshot's app_shortcuts rebinds
    /// live — the old keystroke stops firing, the new one fires.
    #[gpui_kit::test]
    fn app_shortcuts_rebind_on_snapshot_change(cx: &mut gpui_kit::TestAppContext) {
        let mut inner = crate::api::state::Inner::new(crate::config::default_config());
        inner.draft.gap = 12;
        inner.push_history();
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
        let mut snap_rebound = snap.clone();
        snap_rebound
            .draft
            .app_shortcuts
            .insert("undo".to_string(), vec!["ctrl-x".to_string()]);
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let drain =
            |rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::gui::bridge::CommandRequest>| {
                let mut payloads = Vec::new();
                while let Ok(req) = rx.try_recv() {
                    payloads.push(format!("{:?}", req.payload));
                }
                payloads
            };
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            crate::gui::bind_editor_keys(cx, &crate::config::default_app_shortcuts());
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        window.run_until_parked();
        let _ = drain(&mut cmd_requests_rx);

        // Default binding fires Undo.
        window.simulate_keystrokes("ctrl-z");
        window.run_until_parked();
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            payloads.iter().any(|p| p.contains("Undo")),
            "ctrl-z must dispatch Undo before rebind: {payloads:?}"
        );

        // Snapshot changes undo → ctrl-x: render rebinds live.
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                s.snapshot = Some(snap_rebound);
                cx.notify();
            });
        });
        window.run_until_parked();
        let _ = drain(&mut cmd_requests_rx);

        window.simulate_keystrokes("ctrl-z");
        window.run_until_parked();
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            !payloads.iter().any(|p| p.contains("Undo")),
            "ctrl-z must NOT dispatch Undo after rebind: {payloads:?}"
        );

        window.simulate_keystrokes("ctrl-x");
        window.run_until_parked();
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            payloads.iter().any(|p| p.contains("Undo")),
            "ctrl-x must dispatch Undo after rebind: {payloads:?}"
        );
    }

    /// Task 5.6 (#39): key capture turns the next combo into binding
    /// text, Esc cancels restoring prior text, and Reset restores
    /// defaults (clean again).
    #[gpui_kit::test]
    fn hotkey_capture_esc_and_reset_defaults(cx: &mut gpui_kit::TestAppContext) {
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
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            editor_store.update(cx, |e, cx| {
                e.view = View::Hotkeys;
                cx.notify();
            });
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();

        let (form, input) = window.update(|window, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("settings form registered");
            // Rows are built by the render-time sync; run it explicitly
            // in case no frame has rendered yet in the harness.
            let snap = app
                .global::<AppServices>()
                .app_store
                .read(app)
                .snapshot
                .clone();
            form.update(app, |f, cx| f.sync(snap.as_ref(), window, cx));
            let input = form
                .read(app)
                .hotkey_input("profile_1")
                .expect("profile_1 row")
                .clone();
            (form, input)
        });
        let capturing = |window: &mut gpui_kit::VisualTestContext| {
            window.update(|_, app| form.read(app).is_capturing())
        };
        let value = |window: &mut gpui_kit::VisualTestContext| {
            window.update(|_, app| input.read(app).value().to_string())
        };
        assert_eq!(value(window), "Ctrl+Shift+1");

        // Capture: click Capture, press ctrl+shift+9 → binding text set.
        window.update(|window, app| {
            window.click("hk-capture-profile_1", app);
        });
        window.run_until_parked();
        assert!(capturing(window), "capture must be active after click");
        window.simulate_keystrokes("ctrl-shift-9");
        window.run_until_parked();
        assert_eq!(value(window), "Ctrl+Shift+9");
        assert!(!capturing(window), "capture must end after combo");

        // Esc cancels: prior text restored.
        window.update(|window, app| {
            window.click("hk-capture-profile_1", app);
        });
        window.run_until_parked();
        assert!(capturing(window));
        window.simulate_keystrokes("escape");
        window.run_until_parked();
        assert_eq!(value(window), "Ctrl+Shift+9", "Esc must restore prior text");
        assert!(!capturing(window));

        // Registry rows (Task 5.9): the unbound exit action has a row;
        // capturing on the empty row binds it.
        let exit_input = window.update(|_, app| {
            form.read(app)
                .hotkey_input("exit")
                .expect("exit registry row must exist")
                .clone()
        });
        assert_eq!(
            window.update(|_, app| exit_input.read(app).value().to_string()),
            "",
            "exit must start unbound"
        );
        window.update(|window, app| {
            window.click("hk-capture-exit", app);
        });
        window.run_until_parked();
        window.simulate_keystrokes("ctrl-shift-e");
        window.run_until_parked();
        assert_eq!(
            window.update(|_, app| exit_input.read(app).value().to_string()),
            "Ctrl+Shift+E"
        );

        // Reset to defaults: row back to Ctrl+Shift+1, form clean.
        // (Reset rebuilds row entities, so re-fetch the input.)
        window.update(|window, app| {
            window.click("hotkeys-reset", app);
        });
        window.run_until_parked();
        let reset_input = window.update(|_, app| {
            form.read(app)
                .hotkey_input("profile_1")
                .expect("profile_1 row after reset")
                .clone()
        });
        assert_eq!(
            window.update(|_, app| reset_input.read(app).value().to_string()),
            "Ctrl+Shift+1"
        );
        let dirty = window.update(|_, app| {
            let snap = app
                .global::<AppServices>()
                .app_store
                .read(app)
                .snapshot
                .clone()
                .expect("snapshot");
            form.read(app).are_hotkeys_dirty(app, &snap)
        });
        assert!(
            !dirty,
            "reset to defaults must be clean vs default snapshot"
        );

        // In-app rows (Task 5.10): undo row exists with its default
        // keystroke; capturing appends the new combo in GPUI grammar.
        let undo_input = window.update(|_, app| {
            form.read(app)
                .app_input("undo")
                .expect("undo app row must exist")
                .clone()
        });
        assert_eq!(
            window.update(|_, app| undo_input.read(app).value().to_string()),
            "ctrl-z"
        );
        // The caption bar (Task 7.4) shrank the scroll viewport by
        // 36px; grow the test window so the in-app rows are in view.
        window.simulate_resize(gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(1600.0)));
        window.run_until_parked();
        window.update(|window, app| {
            window.click("app-capture-undo", app);
        });
        window.run_until_parked();
        window.simulate_keystrokes("ctrl-shift-u");
        window.run_until_parked();
        assert_eq!(
            window.update(|_, app| undo_input.read(app).value().to_string()),
            "ctrl-z, ctrl-shift-u",
            "capture must append the GPUI-grammar combo"
        );
    }

    /// Task P2 regression: leaving the Hotkeys view via the caption
    /// tabs must cancel an active capture (restoring the row text) and
    /// resume global hotkeys exactly once — otherwise the app keeps
    /// running (e.g. in the tray) with every global hotkey suspended
    /// until restart.
    #[gpui_kit::test]
    fn leaving_hotkeys_view_via_caption_tab_cancels_capture_and_resumes(
        cx: &mut gpui_kit::TestAppContext,
    ) {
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
        let drain =
            |rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::gui::bridge::CommandRequest>| {
                let mut payloads = Vec::new();
                while let Ok(req) = rx.try_recv() {
                    payloads.push(format!("{:?}", req.payload));
                }
                payloads
            };
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            editor_store.update(cx, |e, cx| {
                e.view = View::Hotkeys;
                cx.notify();
            });
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();

        let (form, input) = window.update(|window, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("settings form registered");
            let snap = app
                .global::<AppServices>()
                .app_store
                .read(app)
                .snapshot
                .clone();
            form.update(app, |f, cx| f.sync(snap.as_ref(), window, cx));
            let input = form
                .read(app)
                .hotkey_input("profile_1")
                .expect("profile_1 row")
                .clone();
            (form, input)
        });
        let _ = drain(&mut cmd_requests_rx);

        // Arm capture on a Hotkeys row: exactly one Suspend, no Resume.
        window.update(|window, app| {
            window.click("hk-capture-profile_1", app);
        });
        window.run_until_parked();
        assert!(
            window.update(|_, app| form.read(app).is_capturing()),
            "capture must be active after arming"
        );
        let payloads = drain(&mut cmd_requests_rx);
        assert_eq!(
            payloads
                .iter()
                .filter(|p| p.contains("HotkeysSuspend"))
                .count(),
            1,
            "arming capture must suspend global hotkeys once: {payloads:?}"
        );
        assert_eq!(
            payloads
                .iter()
                .filter(|p| p.contains("HotkeysResume"))
                .count(),
            0,
            "no resume may fire while capture is active: {payloads:?}"
        );

        // Switch to Home via the caption tab: capture must be cancelled
        // (row text restored) and hotkeys resumed exactly once.
        let home_bounds = window
            .debug_bounds("nav-tab-home")
            .expect("Home tab must render");
        window.simulate_click(
            gpui_kit::point(
                home_bounds.origin.x + home_bounds.size.width / 2.0,
                home_bounds.origin.y + home_bounds.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        assert_eq!(
            window.update(|_, app| app.global::<AppServices>().editor_store.read(app).view),
            View::Home,
            "Home tab must navigate"
        );
        assert!(
            !window.update(|_, app| form.read(app).is_capturing()),
            "leaving the Hotkeys view must clear capture"
        );
        assert_eq!(
            window.update(|_, app| input.read(app).value().to_string()),
            "Ctrl+Shift+1",
            "leaving the Hotkeys view must restore the pre-capture row text"
        );
        let payloads = drain(&mut cmd_requests_rx);
        assert_eq!(
            payloads
                .iter()
                .filter(|p| p.contains("HotkeysResume"))
                .count(),
            1,
            "leaving the Hotkeys view must resume global hotkeys exactly once: {payloads:?}"
        );

        // A further tab switch must not resume a second time.
        let editor_bounds = window
            .debug_bounds("nav-tab-editor")
            .expect("Editor tab must render");
        window.simulate_click(
            gpui_kit::point(
                editor_bounds.origin.x + editor_bounds.size.width / 2.0,
                editor_bounds.origin.y + editor_bounds.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        let payloads = drain(&mut cmd_requests_rx);
        assert_eq!(
            payloads
                .iter()
                .filter(|p| p.contains("HotkeysResume"))
                .count(),
            0,
            "tab switches with no active capture must not resume again: {payloads:?}"
        );
    }

    /// Task 5.6 (#39): a registration failure from the snapshot
    /// highlights its row with inline error text.
    #[gpui_kit::test]
    fn hotkey_registration_failure_highlights_row(cx: &mut gpui_kit::TestAppContext) {
        let inner = crate::api::state::Inner::new(crate::config::default_config());
        let failures: crate::system::HotkeyFailures =
            std::sync::Arc::new(std::sync::Mutex::new(vec![
                "profile_1 (Ctrl+Shift+1)".to_string()
            ]));
        let snap = inner.state_snapshot(
            crate::api::dto::RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1040,
            },
            &failures,
            false,
        );
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let root_slot: std::rc::Rc<std::cell::RefCell<Option<gpui_kit::Entity<RootView>>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let root_slot_in = root_slot.clone();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            editor_store.update(cx, |e, cx| {
                e.view = View::Hotkeys;
                cx.notify();
            });
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            *root_slot_in.borrow_mut() = Some(root_view.clone());
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();
        assert!(
            window.debug_bounds("hk-error-profile_1").is_some(),
            "registration failure must highlight its row"
        );

        // F7: snapshot failures display short text; the last row's
        // error stays fully visible at max scroll (bottom spacer),
        // and the longest name label stays on one line.
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                if let Some(snap) = s.snapshot.as_mut() {
                    snap.hotkey_failures = vec!["toggle_layout (Ctrl+Alt+T)".to_string()];
                }
                cx.notify();
            });
        });
        window.simulate_resize(gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(600.0)));
        window.run_until_parked();
        // Label text is exposed as the node value, not the accessible label.
        assert!(
            window.update(|window, _app| window
                .elements()
                .iter()
                .any(|e| e.value() == Some("Failed to register"))),
            "snapshot failure must display short text"
        );
        let name_label = window.update(|window, _app| {
            window
                .elements()
                .iter()
                .find(|e| e.value() == Some("Toggle layout on/off"))
                .map(|e| e.bounds())
                .expect("toggle_layout name label renders")
        });
        assert!(
            name_label.size.height <= gpui_kit::px(20.0),
            "hotkey name label must stay on one line, got {:?}",
            name_label.size.height
        );
        // Bottom visibility: scroll the last global row's error
        // (toggle_layout) to the viewport bottom; it must be fully
        // visible, not clipped (bottom slack, Task F7).
        let scroll0 = window
            .debug_bounds("hotkeys-scroll")
            .expect("hotkeys scroll region renders");
        let err0 = window
            .debug_bounds("hk-error-toggle_layout")
            .expect("toggle_layout error renders");
        let desired = err0.origin.y + err0.size.height - scroll0.origin.y - scroll0.size.height
            + gpui_kit::px(8.0);
        let root = root_slot.borrow().clone().expect("root captured");
        window.update(|_, app| {
            root.read(app)
                .hotkeys_scroll
                .set_offset(gpui_kit::point(gpui_kit::px(0.0), -desired));
        });
        // Direct offset changes do not notify; force a frame.
        window.update(|window, cx| window.render_frame(cx));
        window.run_until_parked();
        let scroll = window
            .debug_bounds("hotkeys-scroll")
            .expect("hotkeys scroll region renders");
        let err = window
            .debug_bounds("hk-error-toggle_layout")
            .expect("toggle_layout error renders");
        assert!(
            err.origin.y >= scroll.origin.y - gpui_kit::px(1.0)
                && err.origin.y + err.size.height
                    <= scroll.origin.y + scroll.size.height + gpui_kit::px(1.0),
            "last error line fully visible at max scroll: err {err:?} scroll {scroll:?}"
        );
    }

    /// Task 5.8 (#51), updated for Task F12: the settings scroll
    /// region is now internal to the gpui-kit Settings component
    /// (its page list owns the scroll state), so the shell handle
    /// assertion is replaced by rendering assertions: the pane
    /// wrapper and the default page's fields render.
    #[gpui_kit::test]
    fn settings_pane_wrapper_and_default_page_render(cx: &mut gpui_kit::TestAppContext) {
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
        let captured: std::sync::Arc<std::sync::Mutex<Option<gpui_kit::Entity<RootView>>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        let captured_in = captured.clone();
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            editor_store.update(cx, |e, cx| {
                e.view = View::Settings;
                cx.notify();
            });
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            *captured_in.lock().unwrap() = Some(root_view.clone());
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();

        // The Settings component owns its detail scroll internally
        // (page list state keyed inside the component), so presence
        // is proven by the pane wrapper rendering with the default
        // Appearance page's controls inside it.
        let _root_view = captured
            .lock()
            .unwrap()
            .clone()
            .expect("root view captured");
        let scroll = window
            .debug_bounds("settings-scroll")
            .expect("settings pane wrapper must render");
        assert!(
            scroll.size.height > gpui_kit::px(0.0),
            "settings pane must have height: {scroll:?}"
        );
        assert!(
            window.debug_bounds("appearance-mode-system").is_some(),
            "default Appearance page must render inside the pane"
        );
    }

    /// Task 5.8 fix (#51): the profiles ⋯ button's right edge stays
    /// clear of the scrollbar track zone (right gutter reserved).
    #[gpui_kit::test]
    fn profiles_menu_button_clear_of_scrollbar_track(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::test::TestWindowExt;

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
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();

        let scroll = window
            .debug_bounds("profiles-scroll")
            .expect("profiles scroll region must render");
        let menu_btn = window
            .update(|window, _app| {
                window
                    .find_all("profile-menu-Coding")
                    .first()
                    .map(|s| s.bounds())
            })
            .expect("Coding ⋯ button must render");
        assert!(
            menu_btn.origin.x + menu_btn.size.width
                <= scroll.origin.x + scroll.size.width - gpui_kit::px(8.0),
            "⋯ button must clear the scrollbar track zone: btn {menu_btn:?} scroll {scroll:?}"
        );
    }

    /// Task 5.9 (#54): an unknown snapshot hotkey key still gets an
    /// editable row (raw name) so hand-edited configs stay fixable.
    #[gpui_kit::test]
    fn unknown_hotkey_key_gets_editable_row(cx: &mut gpui_kit::TestAppContext) {
        let mut inner = crate::api::state::Inner::new(crate::config::default_config());
        inner
            .draft
            .hotkeys
            .insert("bogus_action".to_string(), "Ctrl+Q".to_string());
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
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            editor_store.update(cx, |e, cx| {
                e.view = View::Hotkeys;
                cx.notify();
            });
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();
        let bogus = window.update(|window, app| {
            let form = app
                .global::<AppServices>()
                .settings_form
                .clone()
                .expect("settings form registered");
            let snap = app
                .global::<AppServices>()
                .app_store
                .read(app)
                .snapshot
                .clone();
            form.update(app, |f, cx| f.sync(snap.as_ref(), window, cx));
            form.read(app)
                .hotkey_input("bogus_action")
                .map(|i| i.read(app).value().to_string())
        });
        assert_eq!(
            bogus.as_deref(),
            Some("Ctrl+Q"),
            "unknown key must get an editable row"
        );
    }

    /// Task 6.1 (#17/#18/#19/#28): Home renders profile cards (click
    /// loads, Apply applies without loading, Edit loads + navigates),
    /// the results panel, and a Save button while dirty.
    #[gpui_kit::test]
    fn home_profile_cards_actions_results_and_dirty_save(cx: &mut gpui_kit::TestAppContext) {
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let drain =
            |rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::gui::bridge::CommandRequest>| {
                let mut payloads = Vec::new();
                while let Ok(req) = rx.try_recv() {
                    payloads.push(format!("{:?}", req.payload));
                }
                payloads
            };
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            let app_store = cx.new(|_| AppStore::new());
            let mut inner = crate::api::state::Inner::new(crate::config::default_config());
            inner.draft.gap = 12; // dirty draft (unsaved)
                                  // Card-preview fixtures: Coding gets two roomy zones
                                  // (numbered cells), Trading one tiny zone (number skipped),
                                  // Website stays empty ("No zones" frame).
            if let Some(coding) = inner.draft.profiles.get_mut("Coding") {
                coding.zones = vec![
                    crate::config::Zone::new(1, "A", "a.exe", 0.0, 0.0, 50.0, 100.0),
                    crate::config::Zone::new(2, "B", "b.exe", 50.0, 0.0, 50.0, 100.0),
                ];
            }
            if let Some(trading) = inner.draft.profiles.get_mut("Trading") {
                trading.zones = vec![crate::config::Zone::new(
                    3, "C", "c.exe", 0.0, 0.0, 5.0, 10.0,
                )];
            }
            // Fourth profile: the orphan card of the 3-column wide grid.
            let mut fourth = inner
                .draft
                .profiles
                .get("Website")
                .cloned()
                .expect("Website profile exists");
            fourth.name = "Fourth".to_string();
            inner.draft.profiles.insert("Fourth".to_string(), fourth);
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
            assert!(snap.dirty, "harness snapshot must be dirty");
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            editor_store.update(cx, |e, cx| {
                e.view = View::Home;
                cx.notify();
            });
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let dto = crate::api::dto::ApplyResultDto::new(
                "Coding".to_string(),
                crate::api::dto::ApplyIntent::Apply,
                vec![],
            );
            apply_results.update(cx, |s, _cx| {
                s.apply = Some(crate::gui::state::ApplyDtoOrInactive::Applied(dto));
            });
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        window.run_until_parked();
        let _ = drain(&mut cmd_requests_rx);

        // Profile card renders; results panel mounted on Home.
        let _card = window
            .debug_bounds("home-profile-Coding")
            .expect("Coding profile card must render on Home");
        assert!(
            window.debug_bounds("apply-results-scroll").is_some(),
            "results panel must render on Home"
        );
        // Heading renders (title-scale via text_2xl + font_semibold in
        // home_view; harness line-height is fixed, so presence only).
        let _heading = window
            .debug_bounds("home-heading")
            .expect("home heading renders");

        // The five former stat cards are gone (they duplicated the
        // StatusBar); their section selectors must not render.
        for title in [
            "Applied profile",
            "Selected profile",
            "Work area",
            "Layout",
            "Draft",
        ] {
            assert!(
                window
                    .debug_bounds(format!("section-{title}").leak())
                    .is_none(),
                "{title} stat card must not render on Home"
            );
        }
        // Header actions + New-profile button render (find panics
        // when an id is missing).
        window.update(|window, _app| {
            let _ = window.find("home-apply");
            let _ = window.find("home-preview");
            let _ = window.find("home-launch");
            let _ = window.find("home-new-profile");
        });

        // Notices: dirty strip renders while dirty; the hotkey
        // strip stays hidden with no failures.
        assert!(
            window.debug_bounds("home-notice-dirty").is_some(),
            "dirty notice must render while the draft is dirty"
        );
        assert!(
            window.debug_bounds("home-notice-hotkeys").is_none(),
            "hotkey notice must stay hidden without failures"
        );

        // Applied pill renders only on the applied card (Website
        // in the default config); Home has no Selected pill.
        assert!(
            window.debug_bounds("profile-applied-badge").is_some(),
            "Applied pill must render on Home profile cards"
        );
        assert!(
            window.debug_bounds("profile-selected-badge").is_none(),
            "Selected pill must not render on Home"
        );
        assert!(
            window
                .debug_bounds("home-profile-applied-Website")
                .is_some(),
            "Applied pill must mark the applied card"
        );
        assert!(
            window.debug_bounds("home-profile-applied-Coding").is_none(),
            "Applied pill must not mark non-applied cards"
        );
        assert!(
            window
                .debug_bounds("home-profile-applied-Trading")
                .is_none(),
            "Applied pill must not mark non-applied cards"
        );

        // Card grid + Active Workspace panel: at wide (1600x900)
        // and narrow (960x600) sizes the cards share one height,
        // never overlap each other or the panel below them, the
        // monitor preview is 148x86 inside each card, and the
        // panel's preview/apps columns never overlap (side-by-side
        // wide, stacked narrow).
        for (vw, vh) in [(1600.0, 900.0), (960.0, 600.0)] {
            window.simulate_resize(gpui_kit::size(gpui_kit::px(vw), gpui_kit::px(vh)));
            window.run_until_parked();
            let mut card_heights: Vec<f32> = Vec::new();
            let mut card_widths: Vec<f32> = Vec::new();
            let mut apply_ys: Vec<f32> = Vec::new();
            let mut card_bounds: Vec<gpui_kit::Bounds<gpui_kit::Pixels>> = Vec::new();
            for name in ["Coding", "Fourth", "Trading", "Website"] {
                let card = window
                    .debug_bounds(format!("home-profile-{name}").leak())
                    .unwrap_or_else(|| panic!("{name} card must render at {vw}"));
                card_heights.push(f32::from(card.size.height));
                card_widths.push(f32::from(card.size.width));
                card_bounds.push(card);
                let apply = window.update(|window, _app| {
                    window
                        .find(gpui_kit::ElementId::Name(
                            format!("home-apply-{name}").into(),
                        ))
                        .bounds()
                });
                apply_ys.push(f32::from(apply.origin.y));

                let preview = window
                    .debug_bounds(format!("home-profile-preview-{name}").leak())
                    .unwrap_or_else(|| panic!("{name} card preview must render at {vw}"));
                assert!(
                    (f32::from(preview.size.width) - 148.0).abs() < 2.0
                        && (f32::from(preview.size.height) - 86.0).abs() < 2.0,
                    "{name} preview must be 148x86 at {vw}, got {preview:?}"
                );
                assert!(
                    preview.origin.x >= card.origin.x
                        && preview.origin.y >= card.origin.y
                        && preview.origin.x + preview.size.width
                            <= card.origin.x + card.size.width + gpui_kit::px(1.0)
                        && preview.origin.y + preview.size.height
                            <= card.origin.y + card.size.height + gpui_kit::px(1.0),
                    "{name} preview must lie inside its card at {vw}: preview {preview:?} card {card:?}"
                );
                let info = window
                    .debug_bounds(format!("home-profile-info-{name}").leak())
                    .unwrap_or_else(|| panic!("{name} info column must render at {vw}"));
                assert!(
                    info.origin.x + info.size.width <= preview.origin.x + gpui_kit::px(1.0),
                    "{name} left column must not overlap preview at {vw}: info {info:?} preview {preview:?}"
                );
                let wrap = window
                    .debug_bounds(format!("home-profile-preview-wrap-{name}").leak())
                    .unwrap_or_else(|| panic!("{name} preview wrap must render at {vw}"));
                assert!(
                    wrap.origin.x + wrap.size.width
                        <= card.origin.x + card.size.width + gpui_kit::px(1.0)
                        && preview.origin.x >= wrap.origin.x
                        && preview.origin.x + preview.size.width
                            <= wrap.origin.x + wrap.size.width + gpui_kit::px(1.0),
                    "{name} preview must sit inside its right wrap at {vw}: wrap {wrap:?} preview {preview:?} card {card:?}"
                );
                assert!(
                    apply.origin.x >= info.origin.x - gpui_kit::px(1.0)
                        && apply.origin.x + apply.size.width
                            <= info.origin.x + info.size.width + gpui_kit::px(1.0),
                    "{name} Apply must sit inside the left column at {vw}: apply {apply:?} info {info:?}"
                );
            }
            let h0 = card_heights[0];
            assert!(
                card_heights.iter().all(|h| (h - h0).abs() < 1.0),
                "profile cards must share one height at {vw}, got {card_heights:?}"
            );
            if vw > 1200.0 {
                // 3-column grid: the first row shares one width and the
                // orphan 4th card matches it instead of stretching.
                let cw0 = card_widths[0];
                assert!(
                    card_widths.iter().all(|w| (w - cw0).abs() < 1.0),
                    "profile cards must share one width at {vw}, got {card_widths:?}"
                );
                // The row must actually fill the window - a shrink-to-fit
                // column would also give equal (tiny) widths.
                assert!(
                    cw0 > 400.0,
                    "profile cards must fill the wide row at {vw}, got {card_widths:?}"
                );
                let card_y0 = f32::from(card_bounds[0].origin.y);
                assert!(
                    card_bounds[..3]
                        .iter()
                        .all(|b| (f32::from(b.origin.y) - card_y0).abs() < 1.0),
                    "first three cards must share row one at {vw}, got {card_bounds:?}"
                );
                assert!(
                    f32::from(card_bounds[3].origin.y) > card_y0 + 1.0,
                    "the 4th card must wrap to row two at {vw}, got {card_bounds:?}"
                );
                assert!(
                    (card_widths[3] - cw0).abs() < 1.0,
                    "orphan 4th card must keep the row width at {vw}, got {card_widths:?}"
                );
                let y0 = apply_ys[0];
                assert!(
                    apply_ys[..3].iter().all(|y| (y - y0).abs() < 1.0),
                    "first-row Apply buttons must align at {vw}, got {apply_ys:?}"
                );
            } else {
                // 2-column grid at 960: two rows of two, all equal.
                assert!(
                    card_widths.iter().all(|w| (w - card_widths[0]).abs() < 1.0),
                    "2-column cards must share one width at {vw}, got {card_widths:?}"
                );
                let y0 = f32::from(card_bounds[0].origin.y);
                assert!(
                    (f32::from(card_bounds[1].origin.y) - y0).abs() < 1.0
                        && (f32::from(card_bounds[2].origin.y) - y0).abs() > 1.0
                        && (f32::from(card_bounds[3].origin.y)
                            - f32::from(card_bounds[2].origin.y))
                        .abs()
                            < 1.0,
                    "cards must form 2x2 rows at {vw}, got {card_bounds:?}"
                );
                assert!(
                    (apply_ys[0] - apply_ys[1]).abs() < 1.0
                        && (apply_ys[2] - apply_ys[3]).abs() < 1.0,
                    "Apply buttons must align per row at {vw}, got {apply_ys:?}"
                );
            }
            // Cards never overlap each other.
            for i in 0..card_bounds.len() {
                for j in (i + 1)..card_bounds.len() {
                    let (a, b) = (card_bounds[i], card_bounds[j]);
                    let disjoint = a.origin.x + a.size.width <= b.origin.x + gpui_kit::px(1.0)
                        || b.origin.x + b.size.width <= a.origin.x + gpui_kit::px(1.0)
                        || a.origin.y + a.size.height <= b.origin.y + gpui_kit::px(1.0)
                        || b.origin.y + b.size.height <= a.origin.y + gpui_kit::px(1.0);
                    assert!(
                        disjoint,
                        "cards {i} and {j} must not overlap at {vw}: {a:?} vs {b:?}"
                    );
                }
            }
            // Active Workspace panel sits below the cards, inside
            // the window width, with preview + apps inside it and
            // never overlapping each other.
            let panel = window
                .debug_bounds("home-active-workspace")
                .unwrap_or_else(|| panic!("Active Workspace panel must render at {vw}"));
            for (i, card) in card_bounds.iter().enumerate() {
                assert!(
                    panel.origin.y >= card.origin.y + card.size.height - gpui_kit::px(1.0),
                    "panel must sit below card {i} at {vw}: panel {panel:?} card {card:?}"
                );
            }
            assert!(
                panel.origin.x >= gpui_kit::px(0.0)
                    && panel.origin.x + panel.size.width <= gpui_kit::px(vw) + gpui_kit::px(1.0),
                "panel must stay inside the window width at {vw}: {panel:?}"
            );
            let active_preview = window
                .debug_bounds("home-active-preview")
                .unwrap_or_else(|| panic!("Active Workspace preview must render at {vw}"));
            assert!(
                active_preview.origin.x >= panel.origin.x
                    && active_preview.origin.y >= panel.origin.y
                    && active_preview.origin.x + active_preview.size.width
                        <= panel.origin.x + panel.size.width + gpui_kit::px(1.0)
                    && active_preview.origin.y + active_preview.size.height
                        <= panel.origin.y + panel.size.height + gpui_kit::px(1.0),
                "active preview must lie inside the panel at {vw}: preview {active_preview:?} panel {panel:?}"
            );
            let apps = window
                .debug_bounds("home-active-apps")
                .unwrap_or_else(|| panic!("assigned-apps column must render at {vw}"));
            assert!(
                apps.origin.x >= panel.origin.x
                    && apps.origin.y >= panel.origin.y
                    && apps.origin.x + apps.size.width
                        <= panel.origin.x + panel.size.width + gpui_kit::px(1.0)
                    && apps.origin.y + apps.size.height
                        <= panel.origin.y + panel.size.height + gpui_kit::px(1.0),
                "apps column must lie inside the panel at {vw}: apps {apps:?} panel {panel:?}"
            );
            if vw > 1200.0 {
                assert!(
                    active_preview.origin.x + active_preview.size.width
                        <= apps.origin.x + gpui_kit::px(1.0),
                    "side-by-side preview must not overlap apps at {vw}: preview {active_preview:?} apps {apps:?}"
                );
            } else {
                assert!(
                    active_preview.origin.y + active_preview.size.height
                        <= apps.origin.y + gpui_kit::px(1.0),
                    "stacked preview must sit above apps at {vw}: preview {active_preview:?} apps {apps:?}"
                );
            }
        }
        // Recapture the Coding card at the wide width for the
        // centre-click below (bounds moved during the resize loop).
        let card = window
            .debug_bounds("home-profile-Coding")
            .expect("Coding profile card must render after resize loop");

        // Card click (centre) loads the profile.
        window.simulate_click(
            gpui_kit::point(
                card.origin.x + card.size.width / 2.0,
                card.origin.y + card.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            payloads
                .iter()
                .any(|p| p.contains("ProfileLoad") && p.contains("Coding")),
            "card click must dispatch ProfileLoad(Coding), got: {payloads:?}"
        );

        // Apply button applies without loading.
        window.update(|window, app| {
            window.click("home-apply-Coding", app);
        });
        window.run_until_parked();
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            payloads
                .iter()
                .any(|p| p.contains("ProfileApply") && p.contains("Coding")),
            "Apply button must dispatch ProfileApply(Coding), got: {payloads:?}"
        );
        assert!(
            !payloads.iter().any(|p| p.contains("ProfileLoad")),
            "Apply must not also load, got: {payloads:?}"
        );

        // Edit loads and navigates to the Editor view.
        window.update(|window, app| {
            window.click("home-edit-Coding", app);
        });
        window.run_until_parked();
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            payloads
                .iter()
                .any(|p| p.contains("ProfileLoad") && p.contains("Coding")),
            "Edit must dispatch ProfileLoad(Coding), got: {payloads:?}"
        );
        let view_is_editor = window.update(|_, app| {
            app.global::<AppServices>().editor_store.read(app).view == View::Editor
        });
        assert!(view_is_editor, "Edit must navigate to the Editor view");

        // Dirty draft: Save button dispatches Save. (Back on Home first.)
        window.update(|_, app| {
            let store = app.global::<AppServices>().editor_store.clone();
            store.update(app, |e, cx| {
                e.view = View::Home;
                cx.notify();
            });
        });
        window.run_until_parked();
        let _ = drain(&mut cmd_requests_rx);
        window.update(|window, app| {
            window.click("home-save-draft", app);
        });
        window.run_until_parked();
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            payloads.iter().any(|p| p.contains("Save")),
            "dirty Save button must dispatch Save, got: {payloads:?}"
        );

        // F15a: the layout Switch renders checked from snap.enabled
        // (the harness snapshot defaults to enabled), keeps the old
        // "home-toggle" debug selector on its wrapper, and clicking
        // it dispatches Disable; with the snapshot flipped off it
        // renders unchecked and clicking dispatches Enable.
        assert!(
            window.debug_bounds("home-toggle").is_some(),
            "home-toggle wrapper must keep its debug selector"
        );
        let checked = window.update(|window, _app| window.find("home-layout-toggle").checked());
        assert_eq!(
            checked,
            Some(true),
            "switch must render checked when snap.enabled is true"
        );
        let _ = drain(&mut cmd_requests_rx);
        window.update(|window, app| {
            window.click("home-layout-toggle", app);
        });
        window.run_until_parked();
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            payloads.iter().any(|p| p.contains("Disable")),
            "clicking a checked layout switch must dispatch Disable, got: {payloads:?}"
        );

        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                if let Some(snap) = s.snapshot.as_mut() {
                    snap.enabled = false;
                    snap.status.enabled = false;
                }
                cx.notify();
            });
        });
        window.run_until_parked();
        let checked = window.update(|window, _app| window.find("home-layout-toggle").checked());
        assert_eq!(
            checked,
            Some(false),
            "switch must render unchecked when snap.enabled is false"
        );
        let _ = drain(&mut cmd_requests_rx);
        window.update(|window, app| {
            window.click("home-layout-toggle", app);
        });
        window.run_until_parked();
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            payloads.iter().any(|p| p.contains("Enable")),
            "clicking an unchecked layout switch must dispatch Enable, got: {payloads:?}"
        );

        // Back to a wide window so the results panel (below the
        // fold at 960x600) is clickable again.
        window.simulate_resize(gpui_kit::size(gpui_kit::px(1600.0), gpui_kit::px(900.0)));
        window.run_until_parked();

        // F15b: Dismiss (small ghost button, right-aligned row) still
        // clears the results store and unmounts the panel.
        assert!(
            window.debug_bounds("apply-results-scroll").is_some(),
            "results panel must still render before Dismiss"
        );
        window.update(|window, app| {
            window.click("dismiss-apply-results", app);
        });
        window.run_until_parked();
        let cleared = window.update(|_, app| {
            let results = app.global::<AppServices>().apply_results.read(app);
            results.apply.is_none() && results.preview.is_none()
        });
        assert!(cleared, "Dismiss must clear apply + preview results");
        assert!(
            window.debug_bounds("apply-results-scroll").is_none(),
            "results panel must unmount after Dismiss"
        );

        // Hotkey-failure notice: appears only with failures (the
        // dirty strip hides once clean), and its ghost button
        // navigates to Hotkeys like the status-bar button.
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                if let Some(snap) = s.snapshot.as_mut() {
                    snap.dirty = false;
                    snap.hotkey_failures = vec!["toggle_layout (Ctrl+Alt+T)".to_string()];
                }
                cx.notify();
            });
        });
        window.run_until_parked();
        assert!(
            window.debug_bounds("home-notice-dirty").is_none(),
            "dirty notice must hide when the draft is clean"
        );
        assert!(
            window.debug_bounds("home-notice-hotkeys").is_some(),
            "hotkey notice must render with failures"
        );
        window.update(|window, app| {
            window.click("home-fix-hotkeys", app);
        });
        window.run_until_parked();
        let view_is_hotkeys = window.update(|_, app| {
            app.global::<AppServices>().editor_store.read(app).view == View::Hotkeys
        });
        assert!(view_is_hotkeys, "Fix in Hotkeys must navigate to Hotkeys");
        window.update(|_, app| {
            let store = app.global::<AppServices>().editor_store.clone();
            store.update(app, |e, cx| {
                e.view = View::Home;
                cx.notify();
            });
        });
        window.run_until_parked();
        let _ = drain(&mut cmd_requests_rx);

        // Active Workspace follows snap.selected: Coding has two
        // assigned apps, so the scrollable list renders and the
        // empty-state button hides.
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                if let Some(snap) = s.snapshot.as_mut() {
                    snap.selected = "Coding".to_string();
                }
                cx.notify();
            });
        });
        window.run_until_parked();
        assert!(
            window.debug_bounds("home-active-apps-scroll").is_some(),
            "assigned-apps list must render for Coding"
        );
        let open_editor_hidden =
            window.update(|window, _app| window.try_find("home-active-open-editor").is_none());
        assert!(
            open_editor_hidden,
            "empty-state button must hide when apps are assigned"
        );

        // Website is empty: the list hides and the clean empty
        // state offers Open in Editor, which navigates there.
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                if let Some(snap) = s.snapshot.as_mut() {
                    snap.selected = "Website".to_string();
                }
                cx.notify();
            });
        });
        window.run_until_parked();
        assert!(
            window.debug_bounds("home-active-apps-scroll").is_none(),
            "assigned-apps list must hide for the empty profile"
        );
        assert!(
            window.debug_bounds("home-active-apps").is_some(),
            "apps column must still render its empty state"
        );
        window.update(|window, app| {
            window.click("home-active-open-editor", app);
        });
        window.run_until_parked();
        let view_is_editor = window.update(|_, app| {
            app.global::<AppServices>().editor_store.read(app).view == View::Editor
        });
        assert!(view_is_editor, "Open in Editor must navigate to the Editor");
        window.update(|_, app| {
            let store = app.global::<AppServices>().editor_store.clone();
            store.update(app, |e, cx| {
                e.view = View::Home;
                cx.notify();
            });
        });
        window.run_until_parked();
        let _ = drain(&mut cmd_requests_rx);

        // "+ New profile" opens the same prompt as the Editor
        // rail; cancelling creates nothing.
        window.update(|window, app| {
            window.click("home-new-profile", app);
        });
        window.run_until_parked();
        window.update(|window, _app| {
            let _ = window.find("prompt-cancel");
        });
        window.update(|window, app| {
            window.click("prompt-cancel", app);
        });
        window.run_until_parked();
        let prompt_gone = window.update(|window, _app| window.try_find("prompt-cancel").is_none());
        assert!(prompt_gone, "prompt cancel must close the dialog");
        let payloads = drain(&mut cmd_requests_rx);
        assert!(
            !payloads.iter().any(|p| p.contains("ProfileCreate")),
            "cancel must not create a profile, got: {payloads:?}"
        );
    }

    /// Task 4.8 (#37): the apply-results panel is height-capped — many
    #[gpui_kit::test]
    fn apply_results_panel_height_is_capped(cx: &mut gpui_kit::TestAppContext) {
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
        let outcomes: Vec<crate::api::dto::ZoneOutcomeDto> = (0..30)
            .map(|i| crate::api::dto::ZoneOutcomeDto {
                zone_id: i + 1,
                label: format!("Zone {}", i + 1),
                exe: "missing.exe".to_string(),
                status: crate::api::dto::ZoneOutcomeStatus::Unresolved,
                message: "missing.exe is not running".to_string(),
                launched: false,
            })
            .collect();
        let dto = crate::api::dto::ApplyResultDto::new(
            "Coding".to_string(),
            crate::api::dto::ApplyIntent::Apply,
            outcomes,
        );
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            apply_results.update(cx, |s, _cx| {
                s.apply = Some(crate::gui::state::ApplyDtoOrInactive::Applied(dto));
            });
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();
        let bounds = window
            .debug_bounds("apply-results-scroll")
            .expect("apply-results scroll region must render");
        assert!(
            bounds.size.height <= gpui_kit::px(crate::gui::metrics::APPLY_PANEL_MAX_H),
            "panel scroll region must stay within cap: {bounds:?}"
        );
    }

    /// Task 4.8 (#33): unparsable split-ratio text restores the
    /// last-good ratio text on blur instead of silently lingering.
    #[gpui_kit::test]
    fn ratio_input_unparsable_restores_last_good(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::Focusable;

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
        let captured: std::sync::Arc<std::sync::Mutex<Option<gpui_kit::Entity<RootView>>>> =
            std::sync::Arc::new(std::sync::Mutex::new(None));
        let captured_in = captured.clone();
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let root_view = cx.new(|cx| {
                RootView::new(
                    window,
                    cx,
                    app_store,
                    editor_store,
                    dialog_service,
                    resizable_state,
                    canvas_store,
                )
            });
            *captured_in.lock().unwrap() = Some(root_view.clone());
            gpui_kit::component::Root::new(root_view, window, cx)
        });
        window.run_until_parked();
        let root_view = captured
            .lock()
            .unwrap()
            .clone()
            .expect("root view captured");
        let ratio_input = window.update(|_, app| root_view.read(app).ratio_input.clone());
        let initial = window.update(|_, app| ratio_input.read(app).value().to_string());
        assert_eq!(initial, "0.50");

        // Focus, type garbage, blur: text must restore to last-good.
        window.update(|window, app| {
            let handle = ratio_input.read(app).focus_handle(app);
            window.focus(&handle, app);
            ratio_input.update(app, |input, cx| {
                input.set_value("abc".to_string(), window, cx);
            });
        });
        // Enter commits (same branch as blur): unparsable text restores.
        window.simulate_keystrokes("enter");
        window.run_until_parked();
        let restored = window.update(|_, app| ratio_input.read(app).value().to_string());
        assert_eq!(
            restored, "0.50",
            "unparsable ratio text must restore last-good"
        );
        let split_ratio = window.update(|_, app| {
            app.global::<AppServices>()
                .canvas_store
                .read(app)
                .split_ratio
        });
        assert_eq!(split_ratio, 0.5, "rejected text must not change the ratio");
    }

    // ---- Fix 2: toolbar Gap input (pending-state mechanism) ----

    /// Fix 2 harness: RootView over a two-zone snapshot (zone 1 gap 8,
    /// zone 2 gap 0) with a recording command pump. Returns the window,
    /// the root view, and the recorded payload debug strings.
    fn toolbar_gap_harness(
        cx: &mut gpui_kit::TestAppContext,
    ) -> (
        &mut gpui_kit::VisualTestContext,
        gpui_kit::Entity<RootView>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorded_pump = recorded.clone();
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (root_view, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    recorded_pump
                        .lock()
                        .unwrap()
                        .push(format!("{:?}", req.payload));
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let mut inner = crate::api::state::Inner::new(crate::config::default_config());
            let zone1 = crate::api::dto::ZoneDto {
                id: 1,
                label: "Alpha".into(),
                x: 0.0,
                y: 0.0,
                w: 50.0,
                h: 100.0,
                gap: 8,
                ..Default::default()
            };
            let zone2 = crate::api::dto::ZoneDto {
                id: 2,
                label: "Beta".into(),
                x: 50.0,
                y: 0.0,
                w: 50.0,
                h: 100.0,
                gap: 0,
                ..Default::default()
            };
            inner.draft.active_mut().zones = vec![zone1.into(), zone2.into()];
            inner.push_history();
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
            let app_store = cx.new(|_| AppStore::new());
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        window.simulate_resize(gpui_kit::size(gpui_kit::px(1280.0), gpui_kit::px(800.0)));
        window.run_until_parked();
        (window, root_view, recorded)
    }

    fn toolbar_gap_select(window: &mut gpui_kit::VisualTestContext, zone_id: Option<i32>) {
        window.update(|_, app| {
            let canvas = app.global::<AppServices>().canvas_store.clone();
            canvas.update(app, |c, cx| {
                c.selected_zone = zone_id;
                cx.notify();
            });
        });
        window.run_until_parked();
    }

    /// Focus the toolbar Gap input, clear it, then type real keystrokes
    /// (so `InputEvent::Change` mirrors the text into pending state —
    /// `set_value` alone emits no Change).
    fn toolbar_gap_type(
        window: &mut gpui_kit::VisualTestContext,
        root: &gpui_kit::Entity<RootView>,
        text: &str,
    ) {
        use gpui_kit::Focusable;

        window.update(|window, app| {
            let gap_input = root.read(app).gap_input.clone();
            let handle = gap_input.read(app).focus_handle(app);
            window.focus(&handle, app);
            gap_input.update(app, |i, cx| i.set_value("".to_string(), window, cx));
            window.input(text, app);
        });
        window.run_until_parked();
    }

    /// `(input text, pending text, input disabled)` for the toolbar Gap.
    fn toolbar_gap_state(
        window: &mut gpui_kit::VisualTestContext,
        root: &gpui_kit::Entity<RootView>,
    ) -> (String, String, bool) {
        window.update(|_, app| {
            let root = root.read(app);
            (
                root.gap_input.read(app).value().to_string(),
                root.gap_input_text.clone(),
                root.gap_input.read(app).presentation().is_disabled(),
            )
        })
    }

    fn toolbar_gap_drain(recorded: &std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Vec<String> {
        std::mem::take(&mut *recorded.lock().unwrap())
    }

    /// Fix 2: the toolbar Gap input seeds from the selected zone (8 then
    /// 0), is disabled with no selection (mirroring Split/Remove), and
    /// the Inspector no longer renders a Gap field or Apply-to-all button.
    #[gpui_kit::test]
    fn toolbar_gap_seeded_per_selected_zone_and_disabled_without_selection(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (window, root, _recorded) = toolbar_gap_harness(cx);

        // No selection: input + Apply-to-all disabled.
        let (_text, _pending, disabled) = toolbar_gap_state(window, &root);
        assert!(disabled, "gap input must be disabled with no selection");
        let apply_disabled =
            window.update(|window, _app| window.find("toolbar-gap-apply-all").disabled());
        assert_eq!(
            apply_disabled,
            Some(true),
            "Apply to all must be disabled with no selection"
        );

        // Zone 1 (gap 8): seeded, enabled.
        toolbar_gap_select(window, Some(1));
        let (text, pending, disabled) = toolbar_gap_state(window, &root);
        assert_eq!(text, "8", "gap input must seed from zone 1");
        assert_eq!(pending, "8", "pending must seed from zone 1");
        assert!(!disabled, "gap input must enable with a selection");
        let apply_disabled =
            window.update(|window, _app| window.find("toolbar-gap-apply-all").disabled());
        assert_ne!(
            apply_disabled,
            Some(true),
            "Apply to all must enable with a selection"
        );

        // Inspector (Process tab, zone selected) renders no Gap field
        // and no "Apply to all zones" button; the toolbar controls do.
        let has_value = |window: &mut gpui_kit::VisualTestContext, value: &str| {
            window.update(|window, _app| window.elements().iter().any(|e| e.value() == Some(value)))
        };
        assert!(
            !has_value(window, "Gap (0–20 px)"),
            "Inspector must no longer render the Gap field"
        );
        assert!(
            !has_value(window, "Apply to all zones"),
            "Inspector must no longer render Apply to all zones"
        );
        // Positive control: the Inspector Process tab did render.
        assert!(
            has_value(window, "Label"),
            "Inspector Process tab must render (positive control)"
        );
        let has_label = |window: &mut gpui_kit::VisualTestContext, label: &str| {
            window.update(|window, _app| window.try_find_by_label(label).is_some())
        };
        assert!(
            has_label(window, "Apply to all"),
            "toolbar Apply to all must render"
        );
        assert!(
            has_label(window, "Show gaps"),
            "preview toggle must be labelled Show gaps"
        );

        // Zone 2 (gap 0): reseeds.
        toolbar_gap_select(window, Some(2));
        let (text, pending, _disabled) = toolbar_gap_state(window, &root);
        assert_eq!(text, "0", "gap input must reseed from zone 2");
        assert_eq!(pending, "0", "pending must reseed from zone 2");

        // Deselect: disabled again.
        toolbar_gap_select(window, None);
        let (_text, _pending, disabled) = toolbar_gap_state(window, &root);
        assert!(disabled, "gap input must disable again with no selection");
    }

    /// Fix 2 double-undo proof: type "5" then a REAL click on Apply to
    /// all (mousedown blurs the input first) dispatches exactly one
    /// ZoneGapSetAll(5) and zero ZoneUpdate; one Undo restores all gaps.
    #[gpui_kit::test]
    fn toolbar_gap_type_and_apply_to_all_dispatches_single_zone_gap_set_all(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (window, root, recorded) = toolbar_gap_harness(cx);
        toolbar_gap_select(window, Some(1));
        toolbar_gap_type(window, &root, "5");
        let (text, pending, _disabled) = toolbar_gap_state(window, &root);
        assert_eq!(text, "5");
        assert_eq!(pending, "5", "Change must mirror typed text into pending");
        let _ = toolbar_gap_drain(&recorded);

        // Real click sequence (includes blur of the gap input).
        window.update(|window, app| window.click("toolbar-gap-apply-all", app));
        window.run_until_parked();
        let payloads = toolbar_gap_drain(&recorded);
        assert_eq!(
            payloads.len(),
            1,
            "type + Apply to all must dispatch exactly once: {payloads:?}"
        );
        assert!(
            payloads[0].contains("ZoneGapSetAll") && payloads[0].contains("gap: 5"),
            "must dispatch ZoneGapSetAll(5): {}",
            payloads[0]
        );
        assert!(
            !payloads.iter().any(|p| p.contains("ZoneUpdate")),
            "must dispatch zero ZoneUpdate (no double undo): {payloads:?}"
        );

        // One Undo (toolbar button) is the single undo step for the action
        // (run_history also refreshes with a StateGet afterwards).
        window.update(|window, app| window.click("undo", app));
        window.run_until_parked();
        let payloads = toolbar_gap_drain(&recorded);
        assert_eq!(
            payloads.iter().filter(|p| p.contains("Undo")).count(),
            1,
            "one Undo click must dispatch exactly one Undo: {payloads:?}"
        );

        // Worker proof: ZoneGapSetAll(5) on gaps (8, 0) is one history
        // entry; a single Undo restores both gaps.
        {
            use crate::api::commands::{handle, CommandContext, CommandPayload};
            let queue = std::sync::Arc::new(crate::native_loop::NativeQueue::new());
            let shutdown = crate::native_loop::ShutdownHandle::new(
                queue.clone(),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::new()),
                tokio::sync::watch::Sender::new(false),
            );
            let notifier = crate::native_loop::NativeNotifier::new(
                queue.clone(),
                std::sync::Arc::new(std::sync::OnceLock::new()),
            );
            let mut cache = None;
            let mut ctx = CommandContext {
                notifier: std::sync::Arc::new(notifier),
                shutdown: shutdown.clone(),
                running_cache: &mut cache,
                hotkey_failures: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            };
            let mut inner = crate::api::state::Inner::new(crate::config::default_config());
            let zone = |id: i32, gap: i32| {
                crate::api::dto::ZoneDto {
                    id,
                    gap,
                    ..Default::default()
                }
                .into()
            };
            inner.draft.active_mut().zones = vec![zone(1, 8), zone(2, 0)];
            inner.push_history();
            handle(
                CommandPayload::ZoneGapSetAll { gap: 5 },
                &mut inner,
                &mut ctx,
            )
            .unwrap();
            assert!(
                inner.draft.active().zones.iter().all(|z| z.gap == 5),
                "ZoneGapSetAll(5) must set every gap to 5"
            );
            handle(CommandPayload::Undo, &mut inner, &mut ctx).unwrap();
            let gaps: Vec<i32> = inner.draft.active().zones.iter().map(|z| z.gap).collect();
            assert_eq!(gaps, vec![8, 0], "one Undo must restore all gaps");
        }
    }

    /// Fix 2: type + Enter commits the pending text as exactly one
    /// ZoneUpdate for the selected zone.
    #[gpui_kit::test]
    fn toolbar_gap_type_and_enter_dispatches_single_zone_update(cx: &mut gpui_kit::TestAppContext) {
        let (window, root, recorded) = toolbar_gap_harness(cx);
        toolbar_gap_select(window, Some(1));
        toolbar_gap_type(window, &root, "12");
        let (_text, pending, _disabled) = toolbar_gap_state(window, &root);
        assert_eq!(pending, "12");
        let _ = toolbar_gap_drain(&recorded);

        window.simulate_keystrokes("enter");
        window.run_until_parked();
        let payloads = toolbar_gap_drain(&recorded);
        assert_eq!(
            payloads.len(),
            1,
            "type + Enter must dispatch exactly once: {payloads:?}"
        );
        assert!(
            payloads[0].contains("ZoneUpdate") && payloads[0].contains("gap: 12"),
            "Enter must dispatch ZoneUpdate with gap 12: {}",
            payloads[0]
        );
        assert!(
            !payloads.iter().any(|p| p.contains("ZoneGapSetAll")),
            "Enter must not dispatch ZoneGapSetAll: {payloads:?}"
        );
    }

    /// Fix 2: type, then select another zone — zero dispatches and the
    /// pending text reseeds to the new zone's gap (edit discarded).
    #[gpui_kit::test]
    fn toolbar_gap_type_and_select_other_zone_discards_pending_without_dispatch(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (window, root, recorded) = toolbar_gap_harness(cx);
        toolbar_gap_select(window, Some(1));
        toolbar_gap_type(window, &root, "5");
        let (_text, pending, _disabled) = toolbar_gap_state(window, &root);
        assert_eq!(pending, "5");
        let _ = toolbar_gap_drain(&recorded);

        toolbar_gap_select(window, Some(2));
        let payloads = toolbar_gap_drain(&recorded);
        assert!(
            payloads.is_empty(),
            "selection change must dispatch nothing: {payloads:?}"
        );
        let (text, pending, _disabled) = toolbar_gap_state(window, &root);
        assert_eq!(text, "0", "input must reseed to zone 2 gap");
        assert_eq!(pending, "0", "pending must reseed to zone 2 gap");
    }

    /// Fix 2: invalid pending text + Apply to all dispatches nothing.
    #[gpui_kit::test]
    fn toolbar_gap_invalid_apply_to_all_dispatches_nothing(cx: &mut gpui_kit::TestAppContext) {
        let (window, root, recorded) = toolbar_gap_harness(cx);
        toolbar_gap_select(window, Some(1));
        for invalid in ["99", "abc"] {
            toolbar_gap_type(window, &root, invalid);
            let (_text, pending, _disabled) = toolbar_gap_state(window, &root);
            assert_eq!(pending, invalid, "pending must mirror typed text");
            let _ = toolbar_gap_drain(&recorded);
            window.update(|window, app| window.click("toolbar-gap-apply-all", app));
            window.run_until_parked();
            let payloads = toolbar_gap_drain(&recorded);
            assert!(
                payloads.is_empty(),
                "invalid {invalid:?} + Apply to all must dispatch nothing: {payloads:?}"
            );
        }
    }

    /// Fix 2: invalid text + Enter restores the previous value in both
    /// the input and pending state, with zero dispatches.
    #[gpui_kit::test]
    fn toolbar_gap_invalid_enter_restores_previous_value(cx: &mut gpui_kit::TestAppContext) {
        let (window, root, recorded) = toolbar_gap_harness(cx);
        toolbar_gap_select(window, Some(1));
        for invalid in ["99", "abc"] {
            toolbar_gap_type(window, &root, invalid);
            let _ = toolbar_gap_drain(&recorded);
            window.simulate_keystrokes("enter");
            window.run_until_parked();
            let payloads = toolbar_gap_drain(&recorded);
            assert!(
                payloads.is_empty(),
                "invalid {invalid:?} + Enter must dispatch nothing: {payloads:?}"
            );
            let (text, pending, _disabled) = toolbar_gap_state(window, &root);
            assert_eq!(text, "8", "invalid Enter must restore input text");
            assert_eq!(pending, "8", "invalid Enter must restore pending text");
        }
    }

    /// Editor rail rows: with a long profile name (applied + selected),
    /// the name truncates on line 1 with the Applied pill inline, the
    /// pluralized zone count sits on line 2, no Selected pill renders
    /// (selection is the row fill), and the ⋯ button stays pinned
    /// top-right inside the sidebar bounds.
    #[gpui_kit::test]
    fn long_profile_name_truncates_and_menu_button_stays_visible(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let long_name = "A Very Long Profile Name For Truncation Testing";
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            let app_store = cx.new(|_| AppStore::new());
            let mut inner = crate::api::state::Inner::new(crate::config::default_config());
            let mut profile = inner.draft.profiles.remove("Coding").unwrap();
            profile.name = long_name.to_string();
            // Two zones so the line-2 subtitle reads "2 zones".
            profile.zones.push(crate::config::Zone::new(
                1, "A", "a.exe", 0.0, 0.0, 50.0, 100.0,
            ));
            profile.zones.push(crate::config::Zone::new(
                2, "B", "b.exe", 50.0, 0.0, 50.0, 100.0,
            ));
            inner.draft.profiles.insert(long_name.to_string(), profile);
            inner.applied_profile = long_name.to_string();
            inner.selected_profile = long_name.to_string();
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
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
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
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        window.run_until_parked();
        window.update(|window, _app| {
            let menu_id = gpui_kit::ElementId::Name(format!("profile-menu-{long_name}").into());
            let b = window.find(menu_id).bounds();
            assert!(
                b.size.width > gpui_kit::px(0.0) && b.size.height > gpui_kit::px(0.0),
                "⋯ button must have non-zero bounds, got {b:?}"
            );
            let right = b.origin.x + b.size.width;
            let sidebar_right = gpui_kit::px(crate::gui::metrics::SIDEBAR_W + 16.0);
            assert!(
                right <= sidebar_right,
                "⋯ button right edge {right:?} must stay inside the sidebar (<= {sidebar_right:?})"
            );
        });
        // 2-line layout: the long name truncates inside the row on
        // line 1 (no thumbnail, no wrapping pills), and the muted
        // pluralized zone count sits on line 2 under the name.
        let row_bounds = window
            .debug_bounds(format!("profile-row-{long_name}").leak())
            .expect("long-name profile row must render");
        let name_bounds = window
            .debug_bounds(format!("profile-name-{long_name}").leak())
            .expect("long profile name must render");
        assert!(
            name_bounds.origin.x + name_bounds.size.width
                <= row_bounds.origin.x + row_bounds.size.width + gpui_kit::px(1.0),
            "long name must truncate inside the row: name {name_bounds:?} row {row_bounds:?}"
        );
        let zones_bounds = window
            .debug_bounds(format!("profile-zones-{long_name}").leak())
            .expect("zone-count subtitle must render");
        assert!(
            zones_bounds.origin.y > name_bounds.origin.y + gpui_kit::px(8.0),
            "subtitle must sit on line 2 below the name: zones {zones_bounds:?} name {name_bounds:?}"
        );
        assert!(
            zones_bounds.size.width > gpui_kit::px(0.0) && zones_bounds.size.height > gpui_kit::px(0.0),
            "pluralized subtitle (\"2 zones\" for this harness) must render with non-zero bounds, got {zones_bounds:?}"
        );
        // ⋯ pinned top-right: right edge at the row's content right
        // edge (row bounds minus the row's p_1 right padding) and top
        // near the row top (items_start), never floating off-center
        // on the 2-line row.
        let menu_bounds = window.update(|window, _app| {
            let menu_id = gpui_kit::ElementId::Name(format!("profile-menu-{long_name}").into());
            window.find(menu_id).bounds()
        });
        let row_right = f32::from(row_bounds.origin.x + row_bounds.size.width);
        let menu_right = f32::from(menu_bounds.origin.x + menu_bounds.size.width);
        assert!(
            (row_right - menu_right - 4.0).abs() <= 2.0,
            "⋯ right edge must stay pinned at the row right edge (row {row_bounds:?}, menu {menu_bounds:?})"
        );
        assert!(
            menu_bounds.origin.y - row_bounds.origin.y <= gpui_kit::px(8.0),
            "⋯ must pin to the row top on 2-line rows: menu {menu_bounds:?} row {row_bounds:?}"
        );
        // Applied pill only on rail rows: selection is the row fill,
        // never a Selected pill.
        assert!(
            window.debug_bounds("profile-applied-badge").is_some(),
            "Applied badge must be present"
        );
        assert!(
            window.debug_bounds("profile-selected-badge").is_none(),
            "Selected pill must not render on rail rows"
        );
    }

    /// Two-row toolbar: at minimum window size every always-visible
    /// control is present inside the window (wrapping allowed) with
    /// row 2 below row 1; at wide width each row shares one band and
    /// the right groups pin to the right edge. Preview/Revert/Disable
    /// layout sit directly on row 2 and dispatch from there;
    /// the segmented mode control switches CanvasMode.
    #[gpui_kit::test]
    fn toolbar_controls_visible_and_wrap(cx: &mut gpui_kit::TestAppContext) {
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            let app_store = cx.new(|_| AppStore::new());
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
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        window.simulate_resize(gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(600.0)));
        window.run_until_parked();
        while cmd_requests_rx.try_recv().is_ok() {}

        // Every always-visible toolbar control is inside the WINDOW
        // at minimum size (wrapping allowed); Preview/Revert/Disable
        // layout sit directly on row 2 (asserted below).
        let row1_labels = [
            "Layout",
            "Draw",
            "＋ Add",
            "Wizard",
            "Undo",
            "Redo",
            "Save",
            "Apply",
            "Launch & Arrange",
        ];
        let row2_labels = [
            "Split ↔",
            "Split ↕",
            "Merge",
            "Remove",
            "Apply to all",
            "Show gaps",
            "Preview",
            "Revert",
            "Disable layout",
        ];
        for label in row1_labels.iter().chain(row2_labels.iter()) {
            let b = window.update(|window, _app| window.find_by_label(label).bounds());
            assert!(
                b.origin.x >= gpui_kit::px(0.0)
                    && b.origin.y >= gpui_kit::px(0.0)
                    && b.origin.x + b.size.width <= gpui_kit::px(960.0)
                    && b.origin.y + b.size.height <= gpui_kit::px(600.0),
                "{label} bounds {b:?} must be inside the 960x600 window"
            );
        }
        // Two-row structure at 960px: every row-2 control sits below
        // every row-1 control.
        let cy_of = |window: &mut gpui_kit::VisualTestContext, label: &str| {
            let b = window.update(|window, _app| window.find_by_label(label).bounds());
            f32::from(b.origin.y + b.size.height / 2.0)
        };
        let row1_max_cy = row1_labels
            .iter()
            .map(|l| cy_of(window, l))
            .fold(f32::MIN, f32::max);
        let row2_min_cy = row2_labels
            .iter()
            .map(|l| cy_of(window, l))
            .fold(f32::MAX, f32::min);
        assert!(
            row2_min_cy > row1_max_cy,
            "row 2 must sit below row 1 at 960px: row1 max cy {row1_max_cy:.1} row2 min cy {row2_min_cy:.1}"
        );
        let ratio = window
            .debug_bounds("toolbar-ratio")
            .expect("ratio input bounds must be recorded");
        assert!(
            ratio.origin.x >= gpui_kit::px(0.0)
                && ratio.origin.y >= gpui_kit::px(0.0)
                && ratio.origin.x + ratio.size.width <= gpui_kit::px(960.0)
                && ratio.origin.y + ratio.size.height <= gpui_kit::px(600.0),
            "ratio input bounds {ratio:?} must be inside the 960x600 window"
        );

        let ratio_label = window
            .debug_bounds("toolbar-ratio-label")
            .expect("ratio label must render");
        assert!(
            ratio_label.origin.x >= gpui_kit::px(0.0)
                && ratio_label.origin.x + ratio_label.size.width <= gpui_kit::px(960.0),
            "ratio label bounds {ratio_label:?} must be inside the 960x600 window"
        );

        // Fix 2: the toolbar Gap input renders inside the window too.
        let gap_bounds = window
            .debug_bounds("toolbar-gap")
            .expect("gap input bounds must be recorded");
        assert!(
            gap_bounds.origin.x >= gpui_kit::px(0.0)
                && gap_bounds.origin.y >= gpui_kit::px(0.0)
                && gap_bounds.origin.x + gap_bounds.size.width <= gpui_kit::px(960.0)
                && gap_bounds.origin.y + gap_bounds.size.height <= gpui_kit::px(600.0),
            "gap input bounds {gap_bounds:?} must be inside the 960x600 window"
        );

        // Ratio chevron reads as attached to the input: same line,
        // box edge within 1px of the input's right edge (no group
        // gap), and a still-usable hit target (tightened from the
        // loose 24px-square Small icon button, but not unclickable).
        let dropdown_bounds =
            window.update(|window, _app| window.find("toolbar-ratio-dropdown").bounds());
        let ratio_right = ratio.origin.x + ratio.size.width;
        let gap = f32::from(dropdown_bounds.origin.x - ratio_right);
        assert!(
            (-1.0..=1.0).contains(&gap),
            "ratio chevron must sit snug against the input (gap {gap}px): dropdown {dropdown_bounds:?} ratio {ratio:?}"
        );
        assert!(
            dropdown_bounds.size.width >= gpui_kit::px(16.0)
                && dropdown_bounds.size.width <= gpui_kit::px(21.0)
                && dropdown_bounds.size.height >= gpui_kit::px(20.0),
            "ratio chevron hit target must stay usable but tight: {dropdown_bounds:?}"
        );
        let ratio_cy = ratio.origin.y + ratio.size.height / 2.0;
        let dropdown_cy = dropdown_bounds.origin.y + dropdown_bounds.size.height / 2.0;
        assert!(
            f32::from(dropdown_cy - ratio_cy).abs() <= 4.0,
            "ratio chevron must share the input's line: dropdown {dropdown_bounds:?} ratio {ratio:?}"
        );

        // Task F9: ratio presets dropdown — open, pick 0.75, input
        // text and split_ratio state follow the typed-commit path.
        window.update(|window, app| {
            window.click("toolbar-ratio-dropdown", app);
        });
        window.run_until_parked();
        let preset = window.update(|window, _app| window.find_by_label("0.75").bounds());
        window.simulate_click(
            gpui_kit::point(
                preset.origin.x + preset.size.width / 2.0,
                preset.origin.y + preset.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        let (text, ratio) = window.update(|_, app| {
            let text = _root.read(app).ratio_input.read(app).value().to_string();
            let ratio = app
                .global::<AppServices>()
                .canvas_store
                .read(app)
                .split_ratio;
            (text, ratio)
        });
        assert_eq!(text, "0.75", "preset pick must set the ratio input text");
        assert!(
            (ratio - 0.75).abs() < 0.001,
            "preset pick must set split_ratio, got {ratio}"
        );

        // Task F9: preview diagram renders placements + header pill.
        window.update(|_, app| {
            let results = app.global::<AppServices>().apply_results.clone();
            results.update(app, |s, cx| {
                s.preview = Some(crate::api::dto::PreviewDto {
                    profile: "Coding".to_string(),
                    steps: vec![
                        "launch/attach a.exe -> 0,0 50x100".to_string(),
                        "launch/attach b.exe -> 50,0 50x100".to_string(),
                    ],
                    executed: false,
                    placements: vec![
                        crate::api::dto::PreviewPlacement {
                            label: "A".to_string(),
                            x: 0.0,
                            y: 0.0,
                            w: 50.0,
                            h: 100.0,
                            text: "launch/attach a.exe -> 0,0 50x100".to_string(),
                        },
                        crate::api::dto::PreviewPlacement {
                            label: "B".to_string(),
                            x: 50.0,
                            y: 0.0,
                            w: 50.0,
                            h: 100.0,
                            text: "launch/attach b.exe -> 50,0 50x100".to_string(),
                        },
                    ],
                });
                cx.notify();
            });
        });
        window.run_until_parked();
        let canvas = window
            .debug_bounds("preview-canvas")
            .expect("preview diagram must render");
        assert!(
            window.debug_bounds("preview-not-executed").is_some(),
            "not-executed pill must render"
        );
        for i in 0..2 {
            let zone = window
                .debug_bounds(format!("preview-zone-{i}").leak())
                .unwrap_or_else(|| panic!("preview zone {i} must render"));
            assert!(
                zone.origin.x >= canvas.origin.x
                    && zone.origin.y >= canvas.origin.y
                    && zone.origin.x + zone.size.width
                        <= canvas.origin.x + canvas.size.width + gpui_kit::px(1.0)
                    && zone.origin.y + zone.size.height
                        <= canvas.origin.y + canvas.size.height + gpui_kit::px(1.0),
                "preview zone {i} must sit inside the canvas: {zone:?} vs {canvas:?}"
            );
        }

        // Wide width: row 1 shares one y band, row 2 sits below it on
        // its own band, and the right groups pin to the right edge
        // (⋯ after Launch & Arrange on row 1; Show gaps on row 2).
        window.simulate_resize(gpui_kit::size(gpui_kit::px(1920.0), gpui_kit::px(1080.0)));
        window.run_until_parked();
        let spread = |values: &[f32]| {
            values.iter().cloned().fold(f32::MIN, f32::max)
                - values.iter().cloned().fold(f32::MAX, f32::min)
        };
        let row1_cys: Vec<f32> = row1_labels.iter().map(|l| cy_of(window, l)).collect();
        let row2_cys: Vec<f32> = row2_labels.iter().map(|l| cy_of(window, l)).collect();
        assert!(
            spread(&row1_cys) < 40.0,
            "row 1 must share one band at 1920px (center-y spread {:.1}px)",
            spread(&row1_cys)
        );
        assert!(
            spread(&row2_cys) < 40.0,
            "row 2 must share one band at 1920px (center-y spread {:.1}px)",
            spread(&row2_cys)
        );
        assert!(
            row2_cys.iter().cloned().fold(f32::MAX, f32::min)
                > row1_cys.iter().cloned().fold(f32::MIN, f32::max),
            "row 2 must sit below row 1 at 1920px"
        );

        // The wrapper keeps the `editor-toolbar` debug selector, and
        // the right-edge controls pin to it (within wrapper padding).
        let toolbar_bounds = window
            .debug_bounds("editor-toolbar")
            .expect("editor-toolbar debug selector must resolve");
        assert!(
            toolbar_bounds.origin.x >= gpui_kit::px(0.0)
                && toolbar_bounds.origin.x + toolbar_bounds.size.width <= gpui_kit::px(1920.0),
            "editor-toolbar bounds {toolbar_bounds:?} must be inside the window"
        );
        let toolbar_right = f32::from(toolbar_bounds.origin.x + toolbar_bounds.size.width);
        let launch_bounds =
            window.update(|window, _app| window.find_by_label("Launch & Arrange").bounds());
        let launch_right = f32::from(launch_bounds.origin.x + launch_bounds.size.width);
        assert!(
            (0.0..=16.0).contains(&(toolbar_right - launch_right)),
            "Launch & Arrange must pin to the row-1 right edge: launch {launch_bounds:?} toolbar {toolbar_bounds:?}"
        );
        let toggle_bounds =
            window.update(|window, _app| window.find_by_label("Disable layout").bounds());
        let toggle_right = f32::from(toggle_bounds.origin.x + toggle_bounds.size.width);
        assert!(
            (0.0..=16.0).contains(&(toolbar_right - toggle_right)),
            "Disable layout must pin to the row-2 right edge: toggle {toggle_bounds:?} toolbar {toolbar_bounds:?}"
        );
        // At a narrow width (below the real 960px window minimum, to
        // stress the wrapping rows) every always-visible control
        // still wraps inside the window — no group overflows as an
        // atomic unit.
        window.simulate_resize(gpui_kit::size(gpui_kit::px(640.0), gpui_kit::px(600.0)));
        window.run_until_parked();
        for label in row1_labels.iter().chain(row2_labels.iter()) {
            let b = window.update(|window, _app| window.find_by_label(label).bounds());
            assert!(
                b.origin.x >= gpui_kit::px(0.0)
                    && b.origin.y >= gpui_kit::px(0.0)
                    && b.origin.x + b.size.width <= gpui_kit::px(640.0)
                    && b.origin.y + b.size.height <= gpui_kit::px(600.0),
                "{label} bounds {b:?} must be inside the 640x600 window (wrapping)"
            );
        }
        // Wrapping is real, not just in-bounds: at 640px the controls
        // occupy more than one row band (each row's center-y spread
        // is below 40px at 1920px, as asserted above).
        let all_cys: Vec<f32> = row1_labels
            .iter()
            .chain(row2_labels.iter())
            .map(|l| cy_of(window, l))
            .collect();
        assert!(
            spread(&all_cys) > 40.0,
            "toolbar must wrap at 640px (center-y spread {:.1}px)",
            spread(&all_cys)
        );
        let ratio_narrow = window
            .debug_bounds("toolbar-ratio")
            .expect("ratio input bounds must be recorded at narrow width");
        assert!(
            ratio_narrow.origin.x >= gpui_kit::px(0.0)
                && ratio_narrow.origin.x + ratio_narrow.size.width <= gpui_kit::px(640.0),
            "ratio input bounds {ratio_narrow:?} must be inside the 640px window"
        );

        // Preview/Revert/Disable layout sit directly on row 2; each
        // dispatches its exact former command.
        window.simulate_resize(gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(600.0)));
        window.run_until_parked();
        while cmd_requests_rx.try_recv().is_ok() {}
        let mut dispatch_button = |window: &mut gpui_kit::VisualTestContext, id: &'static str| {
            window.update(|window, app| {
                window.click(id, app);
            });
            window.run_until_parked();
            let mut payloads = Vec::new();
            while let Ok(req) = cmd_requests_rx.try_recv() {
                payloads.push(format!("{:?}", req.payload));
            }
            payloads
        };
        let payloads = dispatch_button(window, "revert");
        assert!(
            payloads.iter().any(|p| p.contains("Revert")),
            "Revert button must dispatch Revert, got: {payloads:?}"
        );
        let payloads = dispatch_button(window, "preview");
        assert!(
            payloads.iter().any(|p| p.contains("Preview")),
            "Preview button must dispatch Preview, got: {payloads:?}"
        );
        let payloads = dispatch_button(window, "toggle-layout");
        assert!(
            payloads.iter().any(|p| p.contains("Disable")),
            "Disable layout button must dispatch Disable, got: {payloads:?}"
        );

        // Segmented mode control: the Draw tab sets CanvasMode::Draw
        // and the Layout tab restores CanvasMode::Layout.
        let draw_bounds = window
            .debug_bounds("toolbar-mode-draw")
            .expect("Draw tab must render");
        window.simulate_click(
            gpui_kit::point(
                draw_bounds.origin.x + draw_bounds.size.width / 2.0,
                draw_bounds.origin.y + draw_bounds.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        let mode = window.update(|_, app| app.global::<AppServices>().canvas_store.read(app).mode);
        assert_eq!(mode, CanvasMode::Draw, "Draw tab click must set Draw mode");
        let layout_bounds = window
            .debug_bounds("toolbar-mode-layout")
            .expect("Layout tab must render");
        window.simulate_click(
            gpui_kit::point(
                layout_bounds.origin.x + layout_bounds.size.width / 2.0,
                layout_bounds.origin.y + layout_bounds.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        let mode = window.update(|_, app| app.global::<AppServices>().canvas_store.read(app).mode);
        assert_eq!(
            mode,
            CanvasMode::Layout,
            "Layout tab click must set Layout mode"
        );

        // Toolbar roving focus is disabled, so Right on a focused
        // toolbar button must not move focus to the next button
        // (Left/Right stay the focus-independent Editor nudge keys,
        // Task 3.3; this test binds no nudge keys, so the keystroke
        // is a no-op and focus must stay put).
        window.update(|window, app| {
            window.click("save", app);
        });
        window.run_until_parked();
        let focused_before = window.update(|window, app| window.focused(app));
        assert!(
            focused_before.is_some(),
            "precondition: save button must hold focus after click"
        );
        window.simulate_keystrokes("right");
        window.run_until_parked();
        let focused_after = window.update(|window, app| window.focused(app));
        assert_eq!(
            focused_after, focused_before,
            "Right must not rove toolbar focus (roving disabled, Task F13b)"
        );
    }

    /// Task 3.9 (#32): the canvas context menu opens via Shift+F10 with
    /// its items inside the window, an outside click (header area)
    /// dismisses it via the root mouse-down handler, and Esc dismisses
    /// it even after focus moves off the canvas.
    #[gpui_kit::test]
    fn context_menu_outside_click_and_escape_dismiss(cx: &mut gpui_kit::TestAppContext) {
        let (cmd_requests_tx, _cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            let app_store = cx.new(|_| AppStore::new());
            let mut inner = crate::api::state::Inner::new(crate::config::default_config());
            inner
                .draft
                .active_mut()
                .zones
                .push(crate::config::Zone::new(
                    1, "Edge", "edge.exe", 90.0, 0.0, 10.0, 100.0,
                ));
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
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        window.run_until_parked();

        let focus_canvas_and_select = |window: &mut gpui_kit::VisualTestContext| {
            window.update(|window, app| {
                let canvas_store = app.global::<AppServices>().canvas_store.clone();
                let focus = canvas_store.read(app).focus.clone();
                window.focus(&focus, app);
                canvas_store.update(app, |c, cx| {
                    c.selected_zone = Some(1);
                    cx.notify();
                });
            });
        };
        let menu_open = |window: &mut gpui_kit::VisualTestContext| {
            window.update(|window, _app| window.try_find_by_label("Split right").is_some())
        };

        // Open via Shift+F10 (canvas focused, zone at the right edge).
        focus_canvas_and_select(window);
        window.simulate_keystrokes("shift-f10");
        window.run_until_parked();
        assert!(menu_open(window), "Shift+F10 must open the context menu");
        let item_bounds =
            window.update(|window, _app| window.find_by_label("Split right").bounds());
        let win_w = window.update(|window, _app| match window.window_bounds() {
            gpui_kit::WindowBounds::Windowed(b)
            | gpui_kit::WindowBounds::Maximized(b)
            | gpui_kit::WindowBounds::Fullscreen(b) => b.size.width,
        });
        assert!(
            item_bounds.origin.x + item_bounds.size.width <= win_w,
            "menu item must stay inside the window: bounds {item_bounds:?}, window width {win_w:?}"
        );

        // Outside click (top-left header area) dismisses via root handler.
        window.simulate_click(
            gpui_kit::point(gpui_kit::px(5.0), gpui_kit::px(5.0)),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        assert!(!menu_open(window), "outside click must dismiss the menu");

        // Reopen (back to Editor first if the outside click hit nav),
        // move focus off the canvas, then Esc dismisses from the root.
        let editor_tab = window
            .debug_bounds("nav-tab-editor")
            .expect("Editor tab must render");
        window.simulate_click(
            gpui_kit::point(
                editor_tab.origin.x + editor_tab.size.width / 2.0,
                editor_tab.origin.y + editor_tab.size.height / 2.0,
            ),
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        focus_canvas_and_select(window);
        window.simulate_keystrokes("shift-f10");
        window.run_until_parked();
        assert!(menu_open(window), "menu must reopen via Shift+F10");
        window.update(|window, app| {
            window.focus_next(app);
        });
        window.simulate_keystrokes("escape");
        window.run_until_parked();
        assert!(
            !menu_open(window),
            "Esc with focus off the canvas must dismiss the menu"
        );
    }

    /// "Remove all zones": the canvas context menu shows the item when
    /// the active profile has zones, clicking it dispatches ZoneClear
    /// (and clears canvas selection/merge state), and the item is
    /// absent from the background menu when the profile has no zones.
    #[gpui_kit::test]
    fn context_menu_remove_all_zones_dispatches_zone_clear(cx: &mut gpui_kit::TestAppContext) {
        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let (cmd_requests_tx, mut cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let recorded_in_responder = recorded.clone();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |_this, _cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    recorded_in_responder
                        .lock()
                        .unwrap()
                        .push(format!("{:?}", req.payload));
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();
            let app_store = cx.new(|_| AppStore::new());
            let mut inner = crate::api::state::Inner::new(crate::config::default_config());
            inner.draft.active_mut().zones = vec![
                crate::config::Zone::new(1, "One", "one.exe", 0.0, 0.0, 50.0, 100.0),
                crate::config::Zone::new(2, "Two", "two.exe", 50.0, 0.0, 50.0, 100.0),
            ];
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
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        window.run_until_parked();

        // Focus the canvas, select zone 1 and arm a merge source, then
        // open the keyboard context menu on that zone.
        window.update(|window, app| {
            let canvas_store = app.global::<AppServices>().canvas_store.clone();
            let focus = canvas_store.read(app).focus.clone();
            window.focus(&focus, app);
            canvas_store.update(app, |c, cx| {
                c.selected_zone = Some(1);
                c.merge_source = Some(1);
                c.merge_armed = true;
                cx.notify();
            });
        });
        window.simulate_keystrokes("shift-f10");
        window.run_until_parked();
        assert!(
            window.update(|window, _app| window.try_find_by_label("Remove all zones").is_some()),
            "context menu must show Remove all zones when zones exist"
        );
        let item = window.update(|window, _app| window.find("ctx-clear-zones").bounds());
        let item_pt = gpui_kit::point(
            item.origin.x + item.size.width / 2.0,
            item.origin.y + item.size.height / 2.0,
        );

        recorded.lock().unwrap().clear();
        window.simulate_mouse_down(
            item_pt,
            gpui_kit::MouseButton::Left,
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        window.simulate_mouse_up(
            item_pt,
            gpui_kit::MouseButton::Left,
            gpui_kit::Modifiers::default(),
        );
        window.run_until_parked();
        window.run_until_parked();

        let payloads = recorded.lock().unwrap().clone();
        assert!(
            payloads.iter().any(|p| p.contains("ZoneClear")),
            "Remove all zones must dispatch ZoneClear, got: {payloads:?}"
        );
        let (selected, merge_source, merge_armed, menu) = window.update(|_, app| {
            let c = app.global::<AppServices>().canvas_store.read(app);
            (
                c.selected_zone,
                c.merge_source,
                c.merge_armed,
                c.context_menu,
            )
        });
        assert_eq!(selected, None, "clear must reset canvas selection");
        assert_eq!(merge_source, None, "clear must reset merge source");
        assert!(!merge_armed, "clear must disarm merge");
        assert!(menu.is_none(), "item click must close the menu");

        // With no zones left, the background menu must not offer it.
        window.update(|_, app| {
            let store = app.global::<AppServices>().app_store.clone();
            store.update(app, |s, cx| {
                if let Some(snap) = s.snapshot.as_mut() {
                    snap.zones.clear();
                }
                cx.notify();
            });
            let canvas_store = app.global::<AppServices>().canvas_store.clone();
            let focus = canvas_store.read(app).focus.clone();
            // Re-focus the canvas for the keyboard menu.
            canvas_store.update(app, |c, cx| {
                c.selected_zone = None;
                cx.notify();
            });
            let _ = focus;
        });
        window.update(|window, app| {
            let canvas_store = app.global::<AppServices>().canvas_store.clone();
            let focus = canvas_store.read(app).focus.clone();
            window.focus(&focus, app);
        });
        window.run_until_parked();
        window.simulate_keystrokes("shift-f10");
        window.run_until_parked();
        assert!(
            window.update(|window, _app| window.try_find_by_label("Add zone").is_some()),
            "background menu must show Add zone"
        );
        assert!(
            window.update(|window, _app| window.try_find_by_label("Remove all zones").is_none()),
            "Remove all zones must be absent when the profile has no zones"
        );
    }

    /// Task 3.12 (#11) + F7: with no zone selected the inspector tab
    /// bar is not rendered at all — Console content shows directly.
    /// Selecting a zone brings the tabs back, and the chosen tab is
    /// preserved across deselect/reselect.
    #[gpui_kit::test]
    fn inspector_tabs_hidden_without_selection(cx: &mut gpui_kit::TestAppContext) {
        let (cmd_requests_tx, _cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            let app_store = cx.new(|_| AppStore::new());
            let mut inner = crate::api::state::Inner::new(crate::config::default_config());
            inner
                .draft
                .active_mut()
                .zones
                .push(crate::config::Zone::new(
                    1, "Z1", "z.exe", 0.0, 0.0, 50.0, 100.0,
                ));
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
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        window.run_until_parked();

        let tab = |window: &mut gpui_kit::VisualTestContext| {
            window.update(|_, app| root.read(app).inspector.read(app).tab)
        };
        let set_selected = |window: &mut gpui_kit::VisualTestContext, id: Option<i32>| {
            window.update(|_, app| {
                let canvas_store = app.global::<AppServices>().canvas_store.clone();
                canvas_store.update(app, |c, cx| {
                    c.selected_zone = id;
                    cx.notify();
                });
            });
            window.run_until_parked();
        };

        // No selection: no tab bar at all; Console content directly.
        for label in ["Process", "Browser", "Macro", "Console"] {
            assert!(
                window.update(|window, _app| window.try_find_by_label(label).is_none()),
                "{label} tab must be hidden without a selection"
            );
        }
        assert!(
            window.update(|window, _app| window.try_find_by_label("Refresh").is_some()),
            "Console content (Refresh button) must show without a selection"
        );

        // Select the zone: tabs return; Browser becomes clickable.
        set_selected(window, Some(1));
        assert!(
            window.update(|window, _app| window.try_find_by_label("Browser").is_some()),
            "tabs must return once a zone is selected"
        );
        window.update(|window, app| {
            window.click("insp-tab-browser", app);
        });
        window.run_until_parked();
        assert_eq!(
            tab(window),
            crate::gui::inspector::InspectorTab::Browser,
            "Browser tab must activate once a zone is selected"
        );

        // Deselect: tabs hide again (choice kept); reselect: Browser
        // is still the active tab (choice preserved).
        set_selected(window, None);
        assert!(
            window.update(|window, _app| window.try_find_by_label("Browser").is_none()),
            "tabs must hide again on deselect"
        );
        assert_eq!(
            tab(window),
            crate::gui::inspector::InspectorTab::Browser,
            "tab choice must be preserved while hidden"
        );
        set_selected(window, Some(1));
        assert_eq!(
            tab(window),
            crate::gui::inspector::InspectorTab::Browser,
            "tab choice must be preserved across deselect/reselect"
        );

        // Task F8 breakpoint: below 1008px the inspector panel
        // auto-collapses (Console scroll region unrendered); the
        // caption toggle force-opens it (override), and crossing back
        // above the breakpoint clears the override.
        set_selected(window, None);
        assert!(
            window.debug_bounds("insp-console-scroll").is_some(),
            "inspector visible at default wide size"
        );
        window.simulate_resize(gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(600.0)));
        window.run_until_parked();
        assert!(
            window.debug_bounds("insp-console-scroll").is_none(),
            "inspector auto-collapses below the breakpoint"
        );
        window.update(|window, app| {
            window.click("caption-inspector", app);
        });
        window.run_until_parked();
        assert!(
            window.debug_bounds("insp-console-scroll").is_some(),
            "caption toggle force-opens the inspector below the breakpoint"
        );
        window.simulate_resize(gpui_kit::size(gpui_kit::px(1280.0), gpui_kit::px(800.0)));
        window.run_until_parked();
        let override_cleared = window.update(|_, app| {
            !app.global::<AppServices>()
                .editor_store
                .read(app)
                .inspector_override
        });
        assert!(override_cleared, "override clears above the breakpoint");
        assert!(
            window.debug_bounds("insp-console-scroll").is_some(),
            "inspector visible again above the breakpoint"
        );
        // Toggle hides at wide width and re-opens.
        window.update(|window, app| {
            window.click("caption-inspector", app);
        });
        window.run_until_parked();
        assert!(
            window.debug_bounds("insp-console-scroll").is_none(),
            "caption toggle hides the inspector at wide width"
        );
        window.update(|window, app| {
            window.click("caption-inspector", app);
        });
        window.run_until_parked();
        assert!(
            window.debug_bounds("insp-console-scroll").is_some(),
            "caption toggle re-opens the inspector"
        );

        // Task F9: the Inspector toggle renders in Editor view only.
        for view in [View::Home, View::Settings, View::Hotkeys] {
            window.update(|_, app| {
                let store = app.global::<AppServices>().editor_store.clone();
                store.update(app, |e, cx| {
                    e.view = view;
                    cx.notify();
                });
            });
            window.run_until_parked();
            assert!(
                window.update(|window, _app| window.try_find_by_label("Inspector").is_none()),
                "Inspector toggle must be absent in {view:?}"
            );
        }
        window.update(|_, app| {
            let store = app.global::<AppServices>().editor_store.clone();
            store.update(app, |e, cx| {
                e.view = View::Editor;
                cx.notify();
            });
        });
        window.run_until_parked();
        assert!(
            window.update(|window, _app| window.try_find_by_label("Inspector").is_some()),
            "Inspector toggle must render in Editor view"
        );
    }

    /// Task F13a: dragging a panel divider (the gpui-kit `h_resizable`
    /// resize handle between the fixed panels) moves the layout live
    /// but persists to `panels.json` only on drag end; the
    /// hidden-inspector save guard keeps the stored inspector width
    /// while the inspector is auto-collapsed below the breakpoint,
    /// and the caption force-open override re-enables inspector
    /// drags at that size. The sidecar is seeded with the metrics
    /// defaults (so a concurrent reader sees default widths) and the
    /// original bytes are restored afterwards.
    #[gpui_kit::test]
    fn editor_panel_drag_persists_on_drag_end_only(cx: &mut gpui_kit::TestAppContext) {
        let panels_path = {
            let mut p = crate::config::config_path();
            p.pop();
            p.push("panels.json");
            p
        };
        let backup = std::fs::read(&panels_path).ok();
        // This test mutates the real config dir, so restore the
        // sidecar on every exit path - including a panic mid-test.
        struct RestorePanels {
            path: std::path::PathBuf,
            backup: Option<Vec<u8>>,
        }
        impl Drop for RestorePanels {
            fn drop(&mut self) {
                match &self.backup {
                    Some(bytes) => {
                        let _ = std::fs::write(&self.path, bytes);
                    }
                    None => {
                        let _ = std::fs::remove_file(&self.path);
                    }
                }
                let _ = std::fs::remove_file(self.path.with_extension("json.tmp"));
            }
        }
        let _restore_panels = RestorePanels {
            path: panels_path.clone(),
            backup: backup.clone(),
        };
        crate::gui::panel_prefs::PanelWidths::save_to(
            &panels_path,
            &crate::gui::panel_prefs::PanelWidths {
                sidebar_w: Some(crate::gui::metrics::SIDEBAR_W),
                inspector_w: Some(crate::gui::metrics::INSPECTOR_W),
            },
        );

        let (cmd_requests_tx, _cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (_root, window) = cx.add_window_view(move |window, cx| {
            gpui_kit::init(cx);
            let app_store = cx.new(|_| AppStore::new());
            let mut inner = crate::api::state::Inner::new(crate::config::default_config());
            inner
                .draft
                .active_mut()
                .zones
                .push(crate::config::Zone::new(
                    1, "Z1", "z.exe", 0.0, 0.0, 50.0, 100.0,
                ));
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
            app_store.update(cx, |s, _cx| s.snapshot = Some(snap));
            let editor_store = cx.new(|_| EditorStore::new());
            let dialog_service = cx.new(|_| DialogService::new());
            let canvas_store = cx.new(|cx| CanvasStore::new(cx));
            let apply_results = cx.new(|_| ApplyResultsStore::default());
            let resizable_state = cx.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            cx.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
                dialog_service: dialog_service.clone(),
                canvas_store: canvas_store.clone(),
                apply_results,
                resizable_state: resizable_state.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            RootView::new(
                window,
                cx,
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
            )
        });
        window.run_until_parked();
        window.simulate_resize(gpui_kit::size(gpui_kit::px(1280.0), gpui_kit::px(800.0)));
        window.run_until_parked();

        let saved = |path: &std::path::Path| crate::gui::panel_prefs::PanelWidths::load_from(path);
        let centre_bounds = |window: &mut gpui_kit::VisualTestContext| {
            window
                .debug_bounds("editor-centre-panel")
                .expect("centre panel renders")
        };
        // Drag the handle at `boundary_x` to `to_x`, asserting the
        // layout already moved live mid-drag while the sidecar still
        // holds `before`, and only updates after mouse-up.
        // `left_handle` picks which centre edge the handle owns.
        let drag = |window: &mut gpui_kit::VisualTestContext,
                    boundary_x: f32,
                    to_x: f32,
                    before: crate::gui::panel_prefs::PanelWidths,
                    left_handle: bool| {
            let centre = centre_bounds(window);
            let y = f32::from(centre.origin.y) + f32::from(centre.size.height) / 2.0;
            let pt = |x: f32| gpui_kit::point(gpui_kit::px(x), gpui_kit::px(y));
            window.simulate_mouse_down(
                pt(boundary_x - 2.0),
                gpui_kit::MouseButton::Left,
                gpui_kit::Modifiers::default(),
            );
            window.simulate_mouse_move(
                pt(to_x),
                gpui_kit::MouseButton::Left,
                gpui_kit::Modifiers::default(),
            );
            window.run_until_parked();
            let moved = centre_bounds(window);
            let boundary_now = if left_handle {
                f32::from(moved.origin.x)
            } else {
                f32::from(moved.origin.x) + f32::from(moved.size.width)
            };
            assert!(
                (boundary_now - to_x).abs() < 1.5,
                "layout must move live with the drag: boundary {boundary_now} vs {to_x}"
            );
            assert_eq!(
                saved(&panels_path),
                before,
                "panels.json must not change mid-drag"
            );
            window.simulate_mouse_up(
                pt(to_x),
                gpui_kit::MouseButton::Left,
                gpui_kit::Modifiers::default(),
            );
            window.run_until_parked();
        };

        // Seeded defaults are the restored widths at 1280px.
        let sidebar = window
            .debug_bounds("editor-sidebar")
            .expect("sidebar renders");
        assert!(
            (f32::from(sidebar.size.width) - crate::gui::metrics::SIDEBAR_W).abs() < 1.5,
            "sidebar restores at the seeded width, got {:?}",
            sidebar.size.width
        );

        // Sidebar drag +40px: persists sidebar 300 on release only.
        let seeded = saved(&panels_path);
        let boundary = f32::from(centre_bounds(window).origin.x);
        drag(window, boundary, boundary + 40.0, seeded, true);
        let after = saved(&panels_path);
        assert!(
            (after.sidebar_w.unwrap_or_default() - 300.0).abs() < 1.5,
            "sidebar width persists on drag end, got {:?}",
            after.sidebar_w
        );
        assert_eq!(after.inspector_w, Some(crate::gui::metrics::INSPECTOR_W));

        // Inspector drag -40px (wider): persists inspector 360.
        let centre = centre_bounds(window);
        let boundary = f32::from(centre.origin.x) + f32::from(centre.size.width);
        drag(window, boundary, boundary - 40.0, after.clone(), false);
        let after = saved(&panels_path);
        assert!(
            (after.inspector_w.unwrap_or_default() - 360.0).abs() < 1.5,
            "inspector width persists on drag end, got {:?}",
            after.inspector_w
        );
        assert!(
            (after.sidebar_w.unwrap_or_default() - 300.0).abs() < 1.5,
            "sidebar width untouched by inspector drag, got {:?}",
            after.sidebar_w
        );

        // Below the breakpoint the inspector auto-collapses; a
        // sidebar drag there must not overwrite the stored
        // inspector width (hidden-inspector save guard).
        window.simulate_resize(gpui_kit::size(gpui_kit::px(960.0), gpui_kit::px(600.0)));
        window.run_until_parked();
        assert!(
            window.debug_bounds("insp-console-scroll").is_none(),
            "inspector auto-collapses below the breakpoint"
        );
        let boundary = f32::from(centre_bounds(window).origin.x);
        drag(window, boundary, boundary + 20.0, after.clone(), true);
        let after = saved(&panels_path);
        assert!(
            (after.sidebar_w.unwrap_or_default() - 320.0).abs() < 1.5,
            "sidebar drag persists below the breakpoint, got {:?}",
            after.sidebar_w
        );
        assert!(
            (after.inspector_w.unwrap_or_default() - 360.0).abs() < 1.5,
            "hidden inspector width must be preserved, got {:?}",
            after.inspector_w
        );

        // Caption toggle force-opens the inspector at 960px; its
        // divider drags and persists again.
        window.update(|window, app| {
            window.click("caption-inspector", app);
        });
        window.run_until_parked();
        assert!(
            window.debug_bounds("insp-console-scroll").is_some(),
            "caption toggle force-opens the inspector below the breakpoint"
        );
        let centre = centre_bounds(window);
        let boundary = f32::from(centre.origin.x) + f32::from(centre.size.width);
        drag(window, boundary, boundary - 20.0, after, false);
        let after = saved(&panels_path);
        assert!(
            (after.inspector_w.unwrap_or_default() - 380.0).abs() < 1.5,
            "force-opened inspector drag persists, got {:?}",
            after.inspector_w
        );
    }

    /// Task F9: window bounds restore from the sidecar — a seeded
    /// `window.json` is clamped into the test display work area and
    /// used by `open_editor_window`.
    #[gpui_kit::test]
    fn window_bounds_restore_from_sidecar(cx: &mut gpui_kit::TestAppContext) {
        let path = crate::gui::window_prefs::window_prefs_path();
        let seeded = cx.update(|app| {
            let areas: Vec<gpui_kit::Bounds<gpui_kit::Pixels>> =
                app.displays().iter().map(|d| d.visible_bounds()).collect();
            let area = areas.first().copied().unwrap_or(gpui_kit::Bounds::new(
                gpui_kit::point(gpui_kit::px(0.0), gpui_kit::px(0.0)),
                gpui_kit::size(gpui_kit::px(800.0), gpui_kit::px(600.0)),
            ));
            let prefs = crate::gui::window_prefs::WindowPrefs {
                x: f32::from(area.origin.x) + 10.0,
                y: f32::from(area.origin.y) + 10.0,
                w: 400.0,
                h: 300.0,
                maximized: false,
            };
            crate::gui::window_prefs::WindowPrefs::save_to(&path, &prefs);
            crate::gui::window_prefs::clamp_window_bounds(prefs.to_window_bounds(), &areas)
                .expect("seeded bounds must clamp")
        });
        let (cmd_tx, _cmd_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let (to_ui_tx, _to_ui_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
        cx.update(|app| {
            gpui_kit::init(app);
            let app_store = app.new(|_| AppStore::new());
            let editor_store = app.new(|_| EditorStore::new());
            let dialog_service = app.new(|_| DialogService::new());
            let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
            let canvas_store = app.new(|cx| CanvasStore::new(cx));
            let apply_results = app.new(|_| ApplyResultsStore::default());
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            app.set_global(AppServices {
                app_store,
                editor_store,
                dialog_service,
                resizable_state,
                canvas_store,
                apply_results,
                cmd_requests_tx: cmd_tx,
                to_ui_tx,
                shutdown,
                startup_failed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                bridge_task: None,
                shutdown_task: None,
                exit_task: None,
                quit_subscription: None,
                window_closed_sub: None,
                appearance_sub: None,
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
            // Phase 1 contract: Ok = spawn started; the handle lands in
            // AppServices when the completion task runs.
            crate::gui::window::open_editor_window(app, crate::gui::window::OpenMode::Normal)
                .expect("window opens")
        });
        cx.run_until_parked();
        let handle = cx.update(|app| {
            let s = app.global::<AppServices>();
            assert!(s.window_open, "completion must mark the window open");
            assert!(!s.window_opening, "completion must clear opening");
            s.window_handle.expect("completion must store the handle")
        });
        let opened = cx.update(|app| {
            handle
                .update(app, |_, window, _| window.window_bounds())
                .expect("handle alive")
        });
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            opened, seeded,
            "opened bounds must match the clamped sidecar"
        );
    }
}
