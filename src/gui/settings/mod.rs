//! Settings and hotkeys editor (Phase 5).
//!
//! Buffered form: edits stay local until "Apply settings" (one
//! `SettingsApply` request = one undo point) or "Save hotkeys"
//! (`HotkeysSet`). Fields reseed only when the backing snapshot signature
//! changes, so an in-progress edit is never clobbered by a refresh.

use std::collections::BTreeMap;

use gpui_kit::base::{Disableable, StyledExt};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::setting::SettingsState;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::*;

use crate::api::commands::CommandPayload;
use crate::api::dto::{AppOptionsDto, SettingsDto, StateSnapshot};
use crate::core::config::CloseAction;
use crate::gui::commands::push_error;
use crate::gui::services::AppServices;
use crate::gui::state::AppStore;

mod app_shortcuts;
mod form;
mod hotkeys;
mod pages;
mod sync;

use hotkeys::{dock_slot_error_key, profile_error_key};

pub(crate) use crate::gui::widgets::section;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormTab {
    Settings,
    Hotkeys,
}

struct Fields {
    grid_cols: Entity<InputState>,
    grid_rows: Entity<InputState>,
    snap_points: Entity<InputState>,
    min_zone_pct: Entity<InputState>,
    boundary_tolerance: Entity<InputState>,
    undo_depth: Entity<InputState>,
    inactive_alpha: Entity<InputState>,
    active_alpha: Entity<InputState>,
    dwm_retries: Entity<InputState>,
    min_window_px: Entity<InputState>,
    app_list_cap: Entity<InputState>,
    running_ttl: Entity<InputState>,
    zone_tints: Entity<InputState>,
}

/// A submitted hotkey save whose native re-registration ack has not landed
/// yet. The "Hotkeys saved." feedback is deferred until a snapshot arrives
/// whose `hotkey_registration_seq` differs from `baseline_seq` and whose
/// bindings match `submitted` — that snapshot is the post-registration one
/// carrying the final failure list.
struct PendingHotkeySave {
    submitted: BTreeMap<String, String>,
    baseline_seq: u64,
}

/// Live form edits that differ from the synced snapshot, captured by the
/// close flow so closing never silently reverts them (Task 1.5-B).
#[derive(Clone, Debug)]
pub(crate) struct PendingCloseValues {
    pub settings: Option<(SettingsDto, AppOptionsDto)>,
    pub hotkeys: Option<BTreeMap<String, String>>,
    /// Changed per-profile switch hotkeys (F5): (profile name, binding),
    /// empty binding = clear.
    pub profile_hotkeys: Vec<(String, String)>,
    /// Changed per-dock-slot toggle hotkeys (WP-6): (slot_id, binding),
    /// empty binding = clear.
    pub dock_slot_hotkeys: Vec<(String, String)>,
}

/// Per-field validation errors from the last Apply attempt, keyed by
/// stable field id (Task 5.5). Rendered inline next to the field.
pub(crate) type FieldErrors = BTreeMap<String, String>;

/// Field ids in tab/focus order, for focusing the first invalid field.
const FIELD_ORDER: [&str; 13] = [
    "grid_cols",
    "grid_rows",
    "snap_points",
    "min_zone_pct",
    "boundary_tolerance",
    "undo_depth",
    "inactive_alpha",
    "active_alpha",
    "dwm_retries",
    "min_window_px",
    "app_list_cap",
    "running_ttl",
    "zone_tints",
];

/// Which row kind a key capture targets (Task 5.10): global hotkey
/// rows store AHK-grammar text; in-app rows store GPUI keystrokes.
#[derive(Clone, PartialEq)]
pub(crate) enum CaptureTarget {
    Global(String),
    App(String),
    /// Per-profile switch hotkey row (F5), keyed by profile name.
    Profile(String),
    /// Per-dock-slot toggle hotkey row (WP-6), keyed by immutable slot ID.
    DockSlot(String),
}

pub struct SettingsForm {
    fields: Fields,
    /// True after the first snapshot sync; before that the form renders
    /// disabled with a loading note (Task 5.5).
    synced: bool,
    /// Inline validation errors from the last Apply (Task 5.5).
    field_errors: FieldErrors,
    /// Hotkey rows (name, input), rebuilt when the snapshot's set changes.
    hotkey_rows: Vec<(String, Entity<InputState>)>,
    /// Per-profile switch hotkey rows (profile name, input) (F5), synced
    /// from the snapshot draft's profile hotkeys like the global rows.
    profile_hotkey_rows: Vec<(String, Entity<InputState>)>,
    /// Snapshot signature the profile rows were seeded from.
    signature_profile_hotkeys: String,
    /// Per-dock-slot toggle hotkey rows (WP-6): (slot_id, display_name, is_saved_or_applied, input).
    dock_hotkey_rows: Vec<(String, String, bool, Entity<InputState>)>,
    /// Snapshot signature the dock slot hotkey rows were seeded from.
    signature_dock_hotkeys: String,
    /// Row currently capturing a key combo (Task 5.6/5.10), if any.
    capturing: Option<CaptureTarget>,
    /// Input text before capture started, restored on Esc/cancel.
    capture_prev: Option<String>,
    /// Focus handle tracked by every hotkey row container (Task F11/D1):
    /// `start_capture` focuses it so real keydowns dispatch through the
    /// row and bubble to the root capture handler — the disabled
    /// capture input itself can never take focus. The default handle
    /// has `tab_stop=false`, so rows never enter the tab order.
    capture_focus: FocusHandle,
    /// In-app shortcut rows (action name, input), rebuilt from the
    /// registry + snapshot map (Task 5.10).
    app_rows: Vec<(String, Entity<InputState>)>,
    /// Snapshot signature the in-app rows were seeded from.
    signature_app_shortcuts: String,
    /// Per-row validation errors from the last Save attempt (Task 5.6),
    /// keyed by hotkey name.
    hotkey_errors: BTreeMap<String, String>,
    /// Awaiting the post-registration snapshot for this save, if any.
    pending_hotkey_save: Option<PendingHotkeySave>,
    /// Snapshot signatures the form was seeded from (settings and hotkeys
    /// independently, so a change in one never clobbers edits in the other).
    signature_settings: String,
    signature_hotkeys: String,
    /// Bindings-only hotkey signature (no profile count): distinguishes
    /// a bindings change (reseed surviving rows) from a count-only
    /// change (preserve surviving row texts) in the row-set diff.
    signature_hotkey_bindings: String,
    auto_start: bool,
    close_action: CloseAction,
    /// F1 drag-snap trigger draft values (Editor page).
    drag_snap_modifier: crate::core::config::DragSnapModifier,
    drag_snap_right_click: bool,
    drag_snap_always: bool,
    /// F2 startup auto-apply draft value (Startup & close page); mirrors
    /// `Settings.auto_launch_on_startup`.
    auto_launch_on_startup: bool,
    /// F4 unsnap-restore draft value (Editor page); mirrors
    /// `Settings.restore_unsnap_size`.
    restore_unsnap_size: bool,
    /// F7 auto-snap draft value (Editor page); mirrors
    /// `Settings.auto_snap_new_windows`.
    auto_snap_new_windows: bool,
    /// Last-known-zone draft value (Editor page); mirrors
    /// `Settings.last_known_zone_snap`.
    last_known_zone_snap: bool,
    /// Snap-assist draft value (Editor page); mirrors
    /// `Settings.snap_assist`.
    snap_assist: bool,
    /// Drag-transparency draft value (Editor page); mirrors
    /// `Settings.drag_transparent_window`.
    drag_transparent_window: bool,
    app_store: Entity<AppStore>,
    /// Two-pane Settings state (Task F12): selected page + search
    /// query for the gpui-kit `Settings` component. Owned here so the
    /// selection survives re-renders and view switches, and so tests
    /// can drive page switching through it.
    settings_state: Entity<SettingsState>,
}

pub(crate) fn make_input(
    window: &mut Window,
    cx: &mut App,
    placeholder: &str,
) -> Entity<InputState> {
    let placeholder = placeholder.to_string();
    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
}

impl SettingsForm {
    pub fn new(window: &mut Window, cx: &mut Context<Self>, app_store: Entity<AppStore>) -> Self {
        let mut f = |placeholder: &str| make_input(window, cx, placeholder);
        let fields = Fields {
            grid_cols: f("12"),
            grid_rows: f("8"),
            snap_points: f("25, 50, 75"),
            min_zone_pct: f("15"),
            boundary_tolerance: f("1.5"),
            undo_depth: f("60"),
            inactive_alpha: f("200"),
            active_alpha: f("255"),
            dwm_retries: f("2"),
            min_window_px: f("150"),
            app_list_cap: f("200"),
            running_ttl: f("2"),
            zone_tints: f(&crate::core::config::Settings::default()
                .zone_tints
                .join(", ")),
        };
        let settings_state = cx.new(|cx| SettingsState::new(window, cx));
        Self {
            fields,
            synced: false,
            field_errors: BTreeMap::new(),
            hotkey_rows: Vec::new(),
            profile_hotkey_rows: Vec::new(),
            signature_profile_hotkeys: String::new(),
            dock_hotkey_rows: Vec::new(),
            signature_dock_hotkeys: String::new(),
            capturing: None,
            capture_prev: None,
            capture_focus: cx.focus_handle(),
            app_rows: Vec::new(),
            signature_app_shortcuts: String::new(),
            hotkey_errors: BTreeMap::new(),
            pending_hotkey_save: None,
            signature_settings: String::new(),
            signature_hotkeys: String::new(),
            signature_hotkey_bindings: String::new(),
            auto_start: false,
            close_action: CloseAction::Ask,
            drag_snap_modifier: crate::core::config::DragSnapModifier::Ctrl,
            drag_snap_right_click: false,
            drag_snap_always: false,
            auto_launch_on_startup: false,
            restore_unsnap_size: true,
            auto_snap_new_windows: false,
            last_known_zone_snap: false,
            snap_assist: true,
            drag_transparent_window: false,
            app_store,
            settings_state,
        }
    }

    /// Two-pane Settings state (selected page + search), for the
    /// shell/tests to drive page switching (Task F12).
    pub(crate) fn settings_state(&self) -> &Entity<SettingsState> {
        &self.settings_state
    }

    /// Whether the first snapshot sync has landed (fields render
    /// disabled and the shell shows the loading note until then).
    pub(crate) fn is_synced(&self) -> bool {
        self.synced
    }

    pub fn render(
        &self,
        tab: FormTab,
        snapshot: Option<&StateSnapshot>,
        this: Entity<SettingsForm>,
        cx: &App,
    ) -> AnyElement {
        let mut children: Vec<AnyElement> = Vec::new();
        if !self.synced {
            children.push(
                div()
                    .debug_selector(|| "settings-loading".to_string())
                    .child(Label::new("Loading settings…"))
                    .into_any_element(),
            );
        }

        match tab {
            FormTab::Settings => {
                // Two-pane Settings (Task F12) is rendered by
                // render_settings_pane (pages.rs); the shell no
                // longer calls this arm. The loading note above is
                // shared with the Hotkeys tab.
            }
            FormTab::Hotkeys => {
                // Same card treatment as Settings sections (Task 5.2).
                // Registration failures from the snapshot are mapped
                // back to their rows (Task 5.6): entries are
                // "{name} ({binding})" (system.rs publish format).
                let failures: BTreeMap<String, String> = snapshot
                    .map(|s| {
                        s.hotkey_failures
                            .iter()
                            .filter_map(|entry| {
                                let name = entry.split(" (").next()?.trim().to_string();
                                (!name.is_empty()).then(|| (name, entry.clone()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let mut rows: Vec<AnyElement> = Vec::new();
                if self.synced && self.hotkey_rows.is_empty() {
                    rows.push(Label::new("No hotkeys configured.").into_any_element());
                }
                let defs = crate::core::contracts::hotkeys::hotkey_defs(
                    snapshot.map(|s| s.profiles.len()).unwrap_or(9),
                );
                for (name, input) in &self.hotkey_rows {
                    let capturing_this =
                        self.capturing == Some(CaptureTarget::Global(name.clone()));
                    // Snapshot registration failures show a short text
                    // (Task F7): the full "{name} ({binding})" entry
                    // repeats the row name/binding already visible.
                    let error =
                        self.hotkey_errors.get(name).cloned().or_else(|| {
                            failures.get(name).map(|_| "Failed to register".to_string())
                        });
                    // Registry human label; unknown keys show raw name.
                    let display = defs
                        .iter()
                        .find(|d| &d.name == name)
                        .map(|d| d.label.clone())
                        .unwrap_or_else(|| name.clone());
                    // Single line always (Task F7): truncate instead of wrapping.
                    let mut name_label = Label::new(display).truncate();
                    if error.is_some() {
                        name_label = name_label.text_color(cx.theme().danger);
                    }
                    let this_capture = this.clone();
                    let capture_name = name.clone();
                    let this_clear = this.clone();
                    let clear_name = name.clone();
                    let mut col: Vec<AnyElement> = vec![div()
                        .id(ElementId::Name(format!("hk-row-{name}").into()))
                        .track_focus(&self.capture_focus)
                        .h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .w(px(crate::gui::metrics::HOTKEY_NAME_W))
                                .child(name_label),
                        )
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(input).disabled(!self.synced || capturing_this)),
                        )
                        .child(
                            Button::new(format!("hk-capture-{name}"))
                                .label(if capturing_this { "Cancel" } else { "Capture" })
                                .disabled(!self.synced)
                                .on_click(move |_, window, cx| {
                                    this_capture.update(cx, |f, cx| {
                                        f.start_capture(
                                            CaptureTarget::Global(capture_name.clone()),
                                            window,
                                            cx,
                                        )
                                    });
                                }),
                        )
                        .child(
                            Button::new(format!("hk-clear-{name}"))
                                .label("Clear")
                                .disabled(!self.synced)
                                .on_click(move |_, window, cx| {
                                    this_clear.update(cx, |f, cx| {
                                        if f.capturing
                                            == Some(CaptureTarget::Global(clear_name.clone()))
                                        {
                                            f.cancel_capture(window, cx);
                                        }
                                        f.hotkey_errors.remove(&clear_name);
                                        if let Some(input) = f.hotkey_input(&clear_name).cloned() {
                                            input.update(cx, |i, cx| {
                                                i.set_value(String::new(), window, cx)
                                            });
                                        }
                                        cx.notify();
                                    });
                                }),
                        )
                        .into_any_element()];
                    if let Some(message) = error {
                        col.push(
                            div()
                                .debug_selector(move || format!("hk-error-{name}"))
                                .child(Label::new(message).text_color(cx.theme().danger))
                                .into_any_element(),
                        );
                    }
                    rows.push(div().v_flex().gap_1().children(col).into_any_element());
                }
                // Bottom slack (Task F7): last row's error line must
                // clear the scroll viewport bottom at max scroll.
                rows.push(div().h_4().into_any_element());
                children.push(section("Global hotkeys", rows));

                // Per-profile switch hotkeys (F5): same row shape as the
                // global rows; Capture reuses the F11 suspend/resume flow
                // (resume re-registers the combined map worker-side).
                let mut profile_rows_el: Vec<AnyElement> = Vec::new();
                if self.synced && self.profile_hotkey_rows.is_empty() {
                    profile_rows_el.push(Label::new("No profiles configured.").into_any_element());
                }
                for (name, input) in &self.profile_hotkey_rows {
                    let capturing_this =
                        self.capturing == Some(CaptureTarget::Profile(name.clone()));
                    let error = self
                        .hotkey_errors
                        .get(&profile_error_key(name))
                        .cloned()
                        .or_else(|| {
                            failures
                                .get(&format!("profile_switch:{name}"))
                                .map(|_| "Failed to register".to_string())
                        });
                    let mut name_label = Label::new(name.clone()).truncate();
                    if error.is_some() {
                        name_label = name_label.text_color(cx.theme().danger);
                    }
                    let this_capture = this.clone();
                    let capture_name = name.clone();
                    let this_clear = this.clone();
                    let clear_name = name.clone();
                    let mut col: Vec<AnyElement> = vec![div()
                        .id(ElementId::Name(format!("profile-hk-row-{name}").into()))
                        .track_focus(&self.capture_focus)
                        .h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .w(px(crate::gui::metrics::HOTKEY_NAME_W))
                                .child(name_label),
                        )
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(input).disabled(!self.synced || capturing_this)),
                        )
                        .child(
                            Button::new(format!("profile-hk-capture-{name}"))
                                .label(if capturing_this { "Cancel" } else { "Capture" })
                                .disabled(!self.synced)
                                .on_click(move |_, window, cx| {
                                    this_capture.update(cx, |f, cx| {
                                        f.start_capture(
                                            CaptureTarget::Profile(capture_name.clone()),
                                            window,
                                            cx,
                                        )
                                    });
                                }),
                        )
                        .child(
                            Button::new(format!("profile-hk-clear-{name}"))
                                .label("Clear")
                                .disabled(!self.synced)
                                .on_click(move |_, window, cx| {
                                    this_clear.update(cx, |f, cx| {
                                        if f.capturing
                                            == Some(CaptureTarget::Profile(clear_name.clone()))
                                        {
                                            f.cancel_capture(window, cx);
                                        }
                                        f.hotkey_errors.remove(&profile_error_key(&clear_name));
                                        if let Some(input) =
                                            f.profile_hotkey_input(&clear_name).cloned()
                                        {
                                            input.update(cx, |i, cx| {
                                                i.set_value(String::new(), window, cx)
                                            });
                                        }
                                        cx.notify();
                                    });
                                }),
                        )
                        .into_any_element()];
                    if let Some(message) = error {
                        col.push(
                            div()
                                .debug_selector(move || format!("profile-hk-error-{name}"))
                                .child(Label::new(message).text_color(cx.theme().danger))
                                .into_any_element(),
                        );
                    }
                    profile_rows_el.push(div().v_flex().gap_1().children(col).into_any_element());
                }
                profile_rows_el.push(div().h_4().into_any_element());
                children.push(section("Profile hotkeys", profile_rows_el));

                // Per-dock-slot toggle hotkeys (WP-6): anchored to Saved/Applied
                // slot IDs; unsaved Draft-only slots show a disabled hint until saved.
                let mut dock_rows_el: Vec<AnyElement> = Vec::new();
                if self.synced && self.dock_hotkey_rows.is_empty() {
                    dock_rows_el.push(Label::new("No dock slots configured.").into_any_element());
                }
                for (slot_id, display_name, is_saved, input) in &self.dock_hotkey_rows {
                    let capturing_this =
                        self.capturing == Some(CaptureTarget::DockSlot(slot_id.clone()));
                    let error = self
                        .hotkey_errors
                        .get(&dock_slot_error_key(slot_id))
                        .cloned()
                        .or_else(|| {
                            failures
                                .get(&format!("dock_toggle:{slot_id}"))
                                .map(|_| "Failed to register".to_string())
                        });
                    let mut name_label = Label::new(display_name.clone()).truncate();
                    if error.is_some() {
                        name_label = name_label.text_color(cx.theme().danger);
                    }
                    let this_capture = this.clone();
                    let capture_id = slot_id.clone();
                    let this_clear = this.clone();
                    let clear_id = slot_id.clone();
                    let enabled = self.synced && *is_saved;
                    let mut col: Vec<AnyElement> = vec![div()
                        .id(ElementId::Name(format!("dock-hk-row-{slot_id}").into()))
                        .track_focus(&self.capture_focus)
                        .h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .w(px(crate::gui::metrics::HOTKEY_NAME_W))
                                .child(name_label),
                        )
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(input).disabled(!enabled || capturing_this)),
                        )
                        .child(
                            Button::new(format!("dock-hk-capture-{slot_id}"))
                                .label(if capturing_this { "Cancel" } else { "Capture" })
                                .disabled(!enabled)
                                .on_click(move |_, window, cx| {
                                    this_capture.update(cx, |f, cx| {
                                        f.start_capture(
                                            CaptureTarget::DockSlot(capture_id.clone()),
                                            window,
                                            cx,
                                        )
                                    });
                                }),
                        )
                        .child(
                            Button::new(format!("dock-hk-clear-{slot_id}"))
                                .label("Clear")
                                .disabled(!enabled)
                                .on_click(move |_, window, cx| {
                                    this_clear.update(cx, |f, cx| {
                                        if f.capturing
                                            == Some(CaptureTarget::DockSlot(clear_id.clone()))
                                        {
                                            f.cancel_capture(window, cx);
                                        }
                                        f.hotkey_errors.remove(&dock_slot_error_key(&clear_id));
                                        if let Some(input) = f.dock_hotkey_input(&clear_id).cloned()
                                        {
                                            input.update(cx, |i, cx| {
                                                i.set_value(String::new(), window, cx)
                                            });
                                        }
                                        cx.notify();
                                    });
                                }),
                        )
                        .into_any_element()];
                    if !*is_saved {
                        col.push(
                            Label::new("Save slot first to bind a live hotkey")
                                .text_color(cx.theme().muted_foreground)
                                .into_any_element(),
                        );
                    } else if let Some(message) = error {
                        let err_id = slot_id.clone();
                        col.push(
                            div()
                                .debug_selector(move || format!("dock-hk-error-{err_id}"))
                                .child(Label::new(message).text_color(cx.theme().danger))
                                .into_any_element(),
                        );
                    }
                    dock_rows_el.push(div().v_flex().gap_1().children(col).into_any_element());
                }
                dock_rows_el.push(div().h_4().into_any_element());
                children.push(section("Dock hotkeys", dock_rows_el));

                // In-app shortcuts (Task 5.10): same row shape, GPUI
                // keystroke grammar, comma-separated list per action.
                let mut app_rows_el: Vec<AnyElement> = Vec::new();
                for (name, input) in &self.app_rows {
                    let capturing_this = self.capturing == Some(CaptureTarget::App(name.clone()));
                    let error = self.field_errors.get(name).cloned();
                    let display = crate::gui::APP_SHORTCUT_DEFS
                        .iter()
                        .find(|d| d.name == name.as_str())
                        .map(|d| d.label.to_string())
                        .unwrap_or_else(|| name.clone());
                    // Single line always (Task F7): truncate instead of wrapping.
                    let mut name_label = Label::new(display).truncate();
                    if error.is_some() {
                        name_label = name_label.text_color(cx.theme().danger);
                    }
                    let this_capture = this.clone();
                    let capture_name = name.clone();
                    let this_clear = this.clone();
                    let clear_name = name.clone();
                    let mut col: Vec<AnyElement> = vec![div()
                        .id(ElementId::Name(format!("app-row-{name}").into()))
                        .track_focus(&self.capture_focus)
                        .h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .w(px(crate::gui::metrics::HOTKEY_NAME_W))
                                .child(name_label),
                        )
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(input).disabled(!self.synced || capturing_this)),
                        )
                        .child(
                            Button::new(format!("app-capture-{name}"))
                                .label(if capturing_this { "Cancel" } else { "Capture" })
                                .disabled(!self.synced)
                                .on_click(move |_, window, cx| {
                                    this_capture.update(cx, |f, cx| {
                                        f.start_capture(
                                            CaptureTarget::App(capture_name.clone()),
                                            window,
                                            cx,
                                        )
                                    });
                                }),
                        )
                        .child(
                            Button::new(format!("app-clear-{name}"))
                                .label("Clear")
                                .disabled(!self.synced)
                                .on_click(move |_, window, cx| {
                                    this_clear.update(cx, |f, cx| {
                                        if f.capturing
                                            == Some(CaptureTarget::App(clear_name.clone()))
                                        {
                                            f.cancel_capture(window, cx);
                                        }
                                        f.field_errors.remove(&clear_name);
                                        if let Some(input) = f
                                            .capture_input(&CaptureTarget::App(clear_name.clone()))
                                            .cloned()
                                        {
                                            input.update(cx, |i, cx| {
                                                i.set_value(String::new(), window, cx)
                                            });
                                        }
                                        cx.notify();
                                    });
                                }),
                        )
                        .into_any_element()];
                    if let Some(message) = error {
                        col.push(
                            div()
                                .debug_selector(move || format!("app-error-{name}"))
                                .child(Label::new(message).text_color(cx.theme().danger))
                                .into_any_element(),
                        );
                    }
                    app_rows_el.push(div().v_flex().gap_1().children(col).into_any_element());
                }
                children.push(section("In-app shortcuts", app_rows_el));
                // End-of-content slack (Task F7): container bottom
                // padding is outside the scrollable child bounds, so
                // the last row could sit flush/clipped at max scroll.
                children.push(div().h_4().into_any_element());
                // Save/Reload/Reset + dirty indicator: fixed footer
                // (`render_actions`, Task 5.1/5.6). Save persists both
                // maps (global via HotkeysSet, in-app via SettingsApply
                // options — see apply_settings).
            }
        }

        div()
            .v_flex()
            .gap_1()
            .max_w(px(crate::gui::metrics::FORM_MAX_W))
            .children(children)
            .into_any_element()
    }

    /// Fixed footer action row (Task 5.1): dirty indicator + Reload +
    /// Apply/Save, rendered OUTSIDE the scroll container by the shell
    /// so the actions stay visible at minimum window height. The
    /// primary-when-dirty emphasis (Task 1.5) is preserved; clean stays
    /// clickable (re-applying the baseline is harmless).
    pub fn render_actions(
        &self,
        tab: FormTab,
        snapshot: Option<&StateSnapshot>,
        this: Entity<SettingsForm>,
        cx: &App,
    ) -> AnyElement {
        let mut row: Vec<AnyElement> = Vec::new();
        match tab {
            FormTab::Settings => {
                let dirty = snapshot.is_some_and(|s| self.is_settings_dirty(cx, s));
                if dirty {
                    row.push(Label::new("• Unsaved changes").into_any_element());
                }
                let this_apply = this.clone();
                let this_reload = this.clone();
                let mut apply_button = Button::new("form-apply").label("Apply settings");
                apply_button = if dirty {
                    apply_button.primary()
                } else {
                    apply_button.secondary()
                };
                row.push(
                    Button::new("form-reload")
                        .label("Reload")
                        .disabled(!self.synced)
                        .on_click(move |_, _, cx| {
                            this_reload.update(cx, |f, cx| f.reload(cx));
                        })
                        .into_any_element(),
                );
                row.push(
                    apply_button
                        .disabled(!self.synced)
                        .on_click(move |_, window, cx| {
                            this_apply.update(cx, |f, cx| f.apply_settings(window, cx));
                        })
                        .into_any_element(),
                );
            }
            FormTab::Hotkeys => {
                let dirty = snapshot.is_some_and(|s| self.are_hotkeys_dirty(cx, s));
                if dirty {
                    row.push(Label::new("• Unsaved changes").into_any_element());
                }
                let this_save = this.clone();
                let this_hot_reload = this.clone();
                let this_reset = this.clone();
                let mut save_button = Button::new("hotkeys-save").label("Save hotkeys");
                save_button = if dirty {
                    save_button.primary()
                } else {
                    save_button.secondary()
                };
                row.push(
                    Button::new("hotkeys-reload")
                        .label("Reload")
                        .disabled(!self.synced)
                        .on_click(move |_, _, cx| {
                            this_hot_reload.update(cx, |f, cx| f.reload(cx));
                        })
                        .into_any_element(),
                );
                row.push(
                    Button::new("hotkeys-reset")
                        .label("Reset to defaults")
                        .disabled(!self.synced)
                        .on_click(move |_, window, cx| {
                            this_reset.update(cx, |f, cx| f.reset_hotkey_defaults(window, cx));
                        })
                        .into_any_element(),
                );
                row.push(
                    save_button
                        .disabled(!self.synced || self.hotkey_rows.is_empty())
                        .on_click(move |_, window, cx| {
                            this_save.update(cx, |f, cx| f.apply_hotkeys(window, cx));
                        })
                        .into_any_element(),
                );
            }
        }
        div()
            .h_flex()
            .gap_2()
            .items_center()
            .children(row)
            .into_any_element()
    }
}

#[cfg(all(test, feature = "gui-test"))]
mod tests;
