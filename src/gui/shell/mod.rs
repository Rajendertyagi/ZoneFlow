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
use crate::core::contracts::ui::{DirtyIntent, View};
use crate::core::ui_core::geometry::{
    nudged_rect, resized_rect, ResizeEdge, SplitAxis, ZoneRect, KEYBOARD_STEP_PCT,
};
use crate::core::ui_core::templates::{template_rects, TemplateId};
use crate::core::ui_core::workflow::{duplicate_assignments, merged_inspector_patch};
use crate::gui::dock::DockViewState;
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
    dock_view: Entity<DockViewState>,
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
        cx.observe(&app_store, |this, app_store, cx| {
            if this.editor_store.read(cx).view == View::Dock {
                if let Some(topo_gen) = app_store
                    .read(cx)
                    .snapshot
                    .as_ref()
                    .map(|s| s.dock.topology_gen)
                {
                    this.dock_view
                        .update(cx, |d, cx| d.maybe_fetch_monitors(topo_gen, cx));
                }
            }
            cx.notify();
        })
        .detach();
        cx.observe(&editor_store, |this, editor_store, cx| {
            if editor_store.read(cx).view == View::Dock {
                if let Some(topo_gen) = this
                    .app_store
                    .read(cx)
                    .snapshot
                    .as_ref()
                    .map(|s| s.dock.topology_gen)
                {
                    this.dock_view
                        .update(cx, |d, cx| d.maybe_fetch_monitors(topo_gen, cx));
                }
            }
            cx.notify();
        })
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

        let dock_view = cx.new(|_| DockViewState::new());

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
            dock_view,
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
        if !crate::gui::commands::can_save(self.app_store.read(cx).snapshot.as_ref()) {
            crate::gui::commands::push_error(
                cx,
                crate::gui::commands::FUTURE_SCHEMA_READONLY_SAVE_MSG,
            );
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
        transform: impl Fn(
            crate::core::ui_core::geometry::RectPct,
            f32,
        ) -> crate::core::ui_core::geometry::RectPct,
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
            if menu_picker_esc.read(cx).is_open() {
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
        let picker_open = self.picker.read(cx).is_open();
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
            View::Dock => {
                self.dock_view
                    .update(cx, |d, cx| d.sync(snapshot, window, cx));
                self.dock_view.read(cx).render_view(
                    self.dock_view.clone(),
                    snapshot,
                    self.picker.clone(),
                    self.editor_store.clone(),
                    cx,
                )
            }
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
mod tests;
