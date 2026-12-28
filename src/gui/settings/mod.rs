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
use crate::config::CloseAction;
use crate::gui::commands::{push_error, push_info};
use crate::gui::services::AppServices;
use crate::gui::state::AppStore;

mod app_shortcuts;
mod form;
mod hotkeys;
mod pages;

use hotkeys::profile_error_key;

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
    drag_snap_modifier: crate::config::DragSnapModifier,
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
            zone_tints: f(&crate::config::Settings::default().zone_tints.join(", ")),
        };
        let settings_state = cx.new(|cx| SettingsState::new(window, cx));
        Self {
            fields,
            synced: false,
            field_errors: BTreeMap::new(),
            hotkey_rows: Vec::new(),
            profile_hotkey_rows: Vec::new(),
            signature_profile_hotkeys: String::new(),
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
            drag_snap_modifier: crate::config::DragSnapModifier::Ctrl,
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

    /// Reseed from a snapshot when its signature changed. Called from the
    /// root render (needs a window for `set_value`).
    pub fn sync(
        &mut self,
        snapshot: Option<&StateSnapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(snap) = snapshot else {
            return;
        };
        self.synced = true;
        // Resolve a pending hotkey save first: the post-registration
        // snapshot may differ from the previous one only in its failure list
        // and sequence, which the signature checks below would miss. The
        // bindings must still match what was submitted, so an ack for an
        // unrelated registration cannot resolve this save early.
        let resolved_failures = match &self.pending_hotkey_save {
            Some(pending)
                if snap.hotkey_registration_seq != pending.baseline_seq
                    && snap.hotkeys.len() == pending.submitted.len()
                    && snap.hotkeys.iter().all(|h| {
                        pending
                            .submitted
                            .get(&h.name)
                            .is_some_and(|binding| binding == &h.binding)
                    }) =>
            {
                Some(snap.hotkey_failures.clone())
            }
            _ => None,
        };
        if let Some(failures) = resolved_failures {
            self.pending_hotkey_save = None;
            if failures.is_empty() {
                push_info(cx, "Hotkeys saved.");
            } else {
                push_error(
                    cx,
                    &format!(
                        "Hotkeys saved, but failed to register: {}",
                        failures.join(", ")
                    ),
                );
            }
        }
        // Two independent signatures: a settings change must not clobber
        // in-progress hotkey edits, and a binding-only change must still
        // reseed the hotkey rows. The autostart segment is the *registered*
        // truth, not the draft target: an external registry change (or a
        // draft/registry divergence surfaced at load) reseeds the switch,
        // while plain draft edits leave a user's pending toggle alone
        // until they Apply.
        let settings_signature = format!(
            "{:?}|{}|{}",
            snap.settings, snap.auto_start_registered, snap.draft.close_action as u8
        );
        // Profile count is part of the signature (Task 5.9 fix): adding
        // or removing profiles changes the desired row set even when
        // bindings are unchanged.
        let bindings_signature = snap
            .hotkeys
            .iter()
            .map(|h| format!("{}={}", h.name, h.binding))
            .collect::<Vec<_>>()
            .join("|");
        let hotkeys_signature = format!("{}|profiles={}", bindings_signature, snap.profiles.len());
        let bindings_changed = bindings_signature != self.signature_hotkey_bindings;
        // F5: profile switch hotkeys signature (draft profiles carry the
        // bindings; ProfileSummary intentionally does not).
        let profile_hotkeys_signature = snap
            .draft
            .profiles
            .iter()
            .map(|(name, p)| format!("{name}={}", p.hotkey))
            .collect::<Vec<_>>()
            .join("|");

        let settings_changed = settings_signature != self.signature_settings;
        let hotkeys_changed = hotkeys_signature != self.signature_hotkeys;
        let profile_hotkeys_changed = profile_hotkeys_signature != self.signature_profile_hotkeys;
        if !settings_changed && !hotkeys_changed && !profile_hotkeys_changed {
            return;
        }

        if settings_changed {
            self.signature_settings = settings_signature;
            // Reseeded values supersede any inline errors (Task 5.5).
            self.field_errors.clear();
            // Seed from registry truth so the switch shows what Windows
            // actually has; `draft.auto_start` is only the saved target.
            self.auto_start = snap.auto_start_registered;
            self.close_action = snap.draft.close_action;
            // F1/F2 draft values seed from the snapshot settings (the
            // signature above already includes them via `snap.settings`).
            self.drag_snap_modifier =
                crate::config::DragSnapModifier::from_wire_name(&snap.settings.drag_snap_modifier);
            self.drag_snap_right_click = snap.settings.drag_snap_right_click;
            self.drag_snap_always = snap.settings.drag_snap_always;
            self.auto_launch_on_startup = snap.settings.auto_launch_on_startup;
            self.restore_unsnap_size = snap.settings.restore_unsnap_size;
            self.auto_snap_new_windows = snap.settings.auto_snap_new_windows;
            self.last_known_zone_snap = snap.settings.last_known_zone_snap;
            self.snap_assist = snap.settings.snap_assist;
            self.drag_transparent_window = snap.settings.drag_transparent_window;

            let s = &snap.settings;
            let values = [
                (&self.fields.grid_cols, s.grid_cols.to_string()),
                (&self.fields.grid_rows, s.grid_rows.to_string()),
                (
                    &self.fields.snap_points,
                    s.snap_points
                        .iter()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
                (&self.fields.min_zone_pct, s.min_zone_pct.to_string()),
                (
                    &self.fields.boundary_tolerance,
                    s.boundary_tolerance_pct.to_string(),
                ),
                (&self.fields.undo_depth, s.undo_depth.to_string()),
                (
                    &self.fields.inactive_alpha,
                    s.overlay_inactive_alpha.to_string(),
                ),
                (
                    &self.fields.active_alpha,
                    s.overlay_active_alpha.to_string(),
                ),
                (&self.fields.dwm_retries, s.dwm_snap_retries.to_string()),
                (&self.fields.min_window_px, s.min_window_px.to_string()),
                (&self.fields.app_list_cap, s.app_list_cap.to_string()),
                (
                    &self.fields.running_ttl,
                    s.running_apps_ttl_secs.to_string(),
                ),
                (&self.fields.zone_tints, s.zone_tints.join(", ")),
            ];
            for (input, value) in values {
                let input = input.clone();
                input.update(cx, |input, cx| input.set_value(value, window, cx));
            }
        }

        if hotkeys_changed {
            self.signature_hotkeys = hotkeys_signature;
            self.signature_hotkey_bindings = bindings_signature;
            // Rows come from the action registry (Task 5.9): fixed
            // actions + profile slots up to the snapshot's profile
            // count, plus any unknown snapshot keys as extra rows
            // (raw name shown) so hand-edited configs stay fixable.
            let defs = crate::contracts::hotkeys::hotkey_defs(snap.profiles.len());
            let mut desired: Vec<String> = defs.iter().map(|d| d.name.clone()).collect();
            for dto in &snap.hotkeys {
                if !desired.contains(&dto.name) {
                    desired.push(dto.name.clone());
                }
            }
            let current: Vec<String> = self.hotkey_rows.iter().map(|(n, _)| n.clone()).collect();
            let binding_for = |name: &str| {
                snap.hotkeys
                    .iter()
                    .find(|d| d.name == name)
                    .map(|d| d.binding.clone())
                    .unwrap_or_default()
            };
            if current == desired {
                // Reseed only on an actual bindings change: a count-only
                // change (e.g. 3→4 profiles, same max(9,count) row set)
                // must not clobber in-progress edits or disturb capture.
                if bindings_changed {
                    for (name, input) in &self.hotkey_rows {
                        let input = input.clone();
                        let binding = binding_for(name);
                        input.update(cx, |input, cx| input.set_value(binding, window, cx));
                    }
                }
            } else {
                // Row-set diff (Task 5.9 fix): add missing rows seeded
                // from the snapshot, drop rows no longer desired, and
                // leave surviving rows' entities/texts untouched so
                // in-progress edits survive a profile-count change.
                // Capture is transient: restore its text if the row
                // survives, then clear capture + stale errors.
                if let Some(target) = self.capturing.clone() {
                    let survives = match &target {
                        CaptureTarget::Global(name) => desired.contains(name),
                        CaptureTarget::Profile(name) => snap.draft.profiles.contains_key(name),
                        CaptureTarget::App(name) => {
                            crate::gui::APP_SHORTCUT_DEFS
                                .iter()
                                .any(|d| d.name == name.as_str())
                                || snap.draft.app_shortcuts.contains_key(name)
                        }
                    };
                    if survives {
                        if let (Some(prev), Some(input)) = (
                            self.capture_prev.clone(),
                            self.capture_input(&target).cloned(),
                        ) {
                            input.update(cx, |i, cx| i.set_value(prev, window, cx));
                        }
                    }
                }
                let was_capturing = self.capturing.is_some();
                self.capturing = None;
                self.capture_prev = None;
                if was_capturing {
                    self.set_hotkeys_suspended(cx, false);
                }
                self.hotkey_errors.clear();
                let mut new_rows: Vec<(String, Entity<InputState>)> = Vec::new();
                for name in &desired {
                    if let Some((_, input)) = self.hotkey_rows.iter().find(|(n, _)| n == name) {
                        // Surviving row: keep its entity (and text on a
                        // count-only change); reseed only when the
                        // bindings themselves changed.
                        if bindings_changed {
                            let binding = binding_for(name);
                            input.update(cx, |i, cx| i.set_value(binding, window, cx));
                        }
                        new_rows.push((name.clone(), input.clone()));
                    } else {
                        let input = make_input(window, cx, "Not bound");
                        let binding = binding_for(name);
                        input.update(cx, |input, cx| input.set_value(binding, window, cx));
                        new_rows.push((name.clone(), input));
                    }
                }
                self.hotkey_rows = new_rows;
            }
        }

        // Per-profile hotkey rows (F5): reseed when the snapshot's
        // profile hotkeys change; rebuild the row set when profile
        // names differ (rename/delete/create), preserving surviving
        // row entities. A capture on a vanished profile is cancelled
        // (with resume); a surviving capture keeps its pre-capture text.
        if profile_hotkeys_changed {
            self.signature_profile_hotkeys = profile_hotkeys_signature;
            let desired: Vec<String> = snap.draft.profiles.keys().cloned().collect();
            let current: Vec<String> = self
                .profile_hotkey_rows
                .iter()
                .map(|(n, _)| n.clone())
                .collect();
            if current != desired {
                if let Some(CaptureTarget::Profile(name)) = self.capturing.clone() {
                    if desired.contains(&name) {
                        if let (Some(prev), Some(input)) = (
                            self.capture_prev.clone(),
                            self.capture_input(&CaptureTarget::Profile(name.clone()))
                                .cloned(),
                        ) {
                            input.update(cx, |i, cx| i.set_value(prev, window, cx));
                        }
                    }
                    self.capturing = None;
                    self.capture_prev = None;
                    self.set_hotkeys_suspended(cx, false);
                }
                for name in &current {
                    if !desired.contains(name) {
                        self.hotkey_errors.remove(&profile_error_key(name));
                    }
                }
            }
            let mut new_rows: Vec<(String, Entity<InputState>)> = Vec::new();
            for name in &desired {
                let binding = snap
                    .draft
                    .profiles
                    .get(name)
                    .map(|p| p.hotkey.clone())
                    .unwrap_or_default();
                if let Some((_, input)) = self.profile_hotkey_rows.iter().find(|(n, _)| n == name) {
                    let input = input.clone();
                    input.update(cx, |i, cx| i.set_value(binding, window, cx));
                    new_rows.push((name.clone(), input));
                } else {
                    let input = make_input(window, cx, "Not bound");
                    input.update(cx, |i, cx| i.set_value(binding, window, cx));
                    new_rows.push((name.clone(), input));
                }
            }
            self.profile_hotkey_rows = new_rows;
        }

        // In-app shortcut rows (Task 5.10): reseed when the snapshot
        // map changes; rebuild the row set when names differ (registry
        // defs + unknown snapshot keys), preserving surviving texts.
        let app_signature = snap
            .draft
            .app_shortcuts
            .iter()
            .map(|(name, keys)| format!("{name}={}", keys.join(",")))
            .collect::<Vec<_>>()
            .join("|");
        if app_signature != self.signature_app_shortcuts {
            self.signature_app_shortcuts = app_signature;
            let mut desired: Vec<String> = crate::gui::APP_SHORTCUT_DEFS
                .iter()
                .map(|d| d.name.to_string())
                .collect();
            for name in snap.draft.app_shortcuts.keys() {
                if !desired.contains(name) {
                    desired.push(name.clone());
                }
            }
            let current: Vec<String> = self.app_rows.iter().map(|(n, _)| n.clone()).collect();
            let text_for = |name: &str| {
                snap.draft
                    .app_shortcuts
                    .get(name)
                    .map(|keys| keys.join(", "))
                    .unwrap_or_default()
            };
            if current == desired {
                for (name, input) in &self.app_rows {
                    let input = input.clone();
                    let text = text_for(name);
                    input.update(cx, |i, cx| i.set_value(text, window, cx));
                }
            } else {
                if matches!(self.capturing, Some(CaptureTarget::App(_))) {
                    self.capturing = None;
                    self.capture_prev = None;
                    self.set_hotkeys_suspended(cx, false);
                }
                let mut new_rows: Vec<(String, Entity<InputState>)> = Vec::new();
                for name in &desired {
                    if let Some((_, input)) = self.app_rows.iter().find(|(n, _)| n == name) {
                        new_rows.push((name.clone(), input.clone()));
                    } else {
                        let input = make_input(window, cx, "Not bound");
                        let text = text_for(name);
                        input.update(cx, |i, cx| i.set_value(text, window, cx));
                        new_rows.push((name.clone(), input));
                    }
                }
                self.app_rows = new_rows;
            }
        }
    }

    /// Reload discards local edits: with a dirty form, confirm first
    /// (Task 5.5 — destructive, the edits are unrecoverable); a clean
    /// form reloads immediately. The reload itself clears the
    /// signatures so the next snapshot (triggered by `refresh_state`)
    /// reseeds every field.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let dirty = self
            .app_store
            .read(cx)
            .snapshot
            .as_ref()
            .is_some_and(|s| self.is_settings_dirty(cx, s) || self.are_hotkeys_dirty(cx, s));
        if !dirty {
            self.reload_inner(cx);
            return;
        }
        let this = cx.entity();
        crate::gui::profiles::confirm_then(
            cx,
            "Discard unsaved changes?",
            "Reloading will discard your unsaved edits. Continue?",
            "Discard & reload",
            true,
            move |app| {
                this.update(app, |f, cx| f.reload_inner(cx));
            },
        );
    }

    fn reload_inner(&mut self, cx: &mut Context<Self>) {
        self.signature_settings.clear();
        self.signature_hotkeys.clear();
        self.signature_hotkey_bindings.clear();
        self.signature_profile_hotkeys.clear();
        self.field_errors.clear();
        crate::gui::commands::refresh_state(cx);
    }

    fn apply_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(snapshot) = self.app_store.read(cx).snapshot.clone() else {
            push_error(cx, "Still loading — not connected yet.");
            return;
        };
        if cx
            .try_global::<AppServices>()
            .map(|s| s.cmd_requests_tx.clone())
            .is_none()
        {
            push_error(cx, "Still loading — not connected yet.");
            return;
        }
        match self.collect_settings(cx, &snapshot) {
            Ok((settings, options)) => {
                self.field_errors.clear();
                crate::gui::commands::run_command(
                    cx,
                    CommandPayload::SettingsApply { settings, options },
                    "apply settings",
                );
            }
            Err(errors) => {
                // Inline per-field errors + focus the first invalid
                // field + one summary toast (Task 5.5).
                let count = errors.len();
                let first_key = FIELD_ORDER
                    .iter()
                    .find(|k| errors.contains_key(**k))
                    .copied();
                self.field_errors = errors;
                push_error(cx, &format!("{count} field(s) need attention"));
                if let Some(key) = first_key {
                    if let Some(input) = self.input_for_key(key).cloned() {
                        let handle = input.read(cx).focus_handle(cx);
                        window.focus(&handle, cx);
                    }
                }
                cx.notify();
            }
        }
    }

    pub(crate) fn input_for_key(&self, key: &str) -> Option<&Entity<InputState>> {
        Some(match key {
            "grid_cols" => &self.fields.grid_cols,
            "grid_rows" => &self.fields.grid_rows,
            "snap_points" => &self.fields.snap_points,
            "min_zone_pct" => &self.fields.min_zone_pct,
            "boundary_tolerance" => &self.fields.boundary_tolerance,
            "undo_depth" => &self.fields.undo_depth,
            "inactive_alpha" => &self.fields.inactive_alpha,
            "active_alpha" => &self.fields.active_alpha,
            "dwm_retries" => &self.fields.dwm_retries,
            "min_window_px" => &self.fields.min_window_px,
            "app_list_cap" => &self.fields.app_list_cap,
            "running_ttl" => &self.fields.running_ttl,
            "zone_tints" => &self.fields.zone_tints,
            _ => return None,
        })
    }

    /// Parse and validate every settings field into DTOs, collecting a
    /// per-field error for EVERY invalid field (Task 5.5) instead of
    /// stopping at the first. This is the single validation path shared
    /// by the Apply button, the dirty computation, and the close flow's
    /// apply-pending-edits step. Integer fields parse as integers
    /// ("1.5" is rejected); float fields (min zone %, boundary
    /// tolerance, snap points) keep f32 parsing. Existing clamp
    /// semantics are preserved.
    fn collect_settings(
        &self,
        cx: &App,
        snapshot: &StateSnapshot,
    ) -> Result<(SettingsDto, AppOptionsDto), FieldErrors> {
        fn read_int(
            input: &Entity<InputState>,
            cx: &App,
            key: &'static str,
            errors: &mut FieldErrors,
        ) -> Option<i64> {
            match input.read(cx).value().trim().parse::<i64>() {
                Ok(v) => Some(v),
                Err(_) => {
                    errors.insert(key.to_string(), "Must be a whole number".to_string());
                    None
                }
            }
        }
        fn read_f32(
            input: &Entity<InputState>,
            cx: &App,
            key: &'static str,
            errors: &mut FieldErrors,
        ) -> Option<f32> {
            match input.read(cx).value().trim().parse::<f32>() {
                Ok(v) if v.is_finite() => Some(v),
                _ => {
                    errors.insert(key.to_string(), "Must be a number".to_string());
                    None
                }
            }
        }

        let mut settings: SettingsDto = snapshot.settings.clone();
        // F1/F2 draft controls (segmented/switches, no text parsing).
        settings.drag_snap_modifier = self.drag_snap_modifier.wire_name().to_string();
        settings.drag_snap_right_click = self.drag_snap_right_click;
        settings.drag_snap_always = self.drag_snap_always;
        settings.auto_launch_on_startup = self.auto_launch_on_startup;
        settings.restore_unsnap_size = self.restore_unsnap_size;
        settings.auto_snap_new_windows = self.auto_snap_new_windows;
        settings.last_known_zone_snap = self.last_known_zone_snap;
        settings.snap_assist = self.snap_assist;
        settings.drag_transparent_window = self.drag_transparent_window;
        let mut errors: FieldErrors = BTreeMap::new();

        if let Some(v) = read_int(&self.fields.grid_cols, cx, "grid_cols", &mut errors) {
            settings.grid_cols = v.max(1) as u32;
        }
        if let Some(v) = read_int(&self.fields.grid_rows, cx, "grid_rows", &mut errors) {
            settings.grid_rows = v.max(1) as u32;
        }
        {
            let text = self.fields.snap_points.read(cx).value().to_string();
            let mut points: Vec<f32> = Vec::new();
            let mut valid = true;
            for token in text.split(',') {
                let token = token.trim();
                if token.is_empty() {
                    continue;
                }
                match token.parse::<f32>() {
                    Ok(v) if v.is_finite() && (0.0..=100.0).contains(&v) => points.push(v),
                    _ => {
                        valid = false;
                        break;
                    }
                }
            }
            if !valid || points.is_empty() {
                errors.insert(
                    "snap_points".to_string(),
                    "Snap points must be a comma-separated list (0–100)".to_string(),
                );
            } else {
                settings.snap_points = points;
            }
        }
        if let Some(v) = read_f32(&self.fields.min_zone_pct, cx, "min_zone_pct", &mut errors) {
            settings.min_zone_pct = v;
        }
        if let Some(v) = read_f32(
            &self.fields.boundary_tolerance,
            cx,
            "boundary_tolerance",
            &mut errors,
        ) {
            settings.boundary_tolerance_pct = v;
        }
        if let Some(v) = read_int(&self.fields.undo_depth, cx, "undo_depth", &mut errors) {
            settings.undo_depth = v.max(0) as usize;
        }
        if let Some(v) = read_int(
            &self.fields.inactive_alpha,
            cx,
            "inactive_alpha",
            &mut errors,
        ) {
            settings.overlay_inactive_alpha = v.clamp(0, 255) as u8;
        }
        if let Some(v) = read_int(&self.fields.active_alpha, cx, "active_alpha", &mut errors) {
            settings.overlay_active_alpha = v.clamp(0, 255) as u8;
        }
        if let Some(v) = read_int(&self.fields.dwm_retries, cx, "dwm_retries", &mut errors) {
            settings.dwm_snap_retries = v.max(0) as u32;
        }
        if let Some(v) = read_int(&self.fields.min_window_px, cx, "min_window_px", &mut errors) {
            settings.min_window_px = v.max(0) as i32;
        }
        if let Some(v) = read_int(&self.fields.app_list_cap, cx, "app_list_cap", &mut errors) {
            settings.app_list_cap = v.max(1) as usize;
        }
        if let Some(v) = read_int(&self.fields.running_ttl, cx, "running_ttl", &mut errors) {
            settings.running_apps_ttl_secs = v.max(0) as u64;
        }
        {
            let mut tints: Vec<String> = Vec::new();
            let mut valid = true;
            for token in split_tint_list(&self.fields.zone_tints.read(cx).value()) {
                let token = token.trim();
                if token.is_empty() {
                    continue;
                }
                if !is_hex_color(token) {
                    valid = false;
                    break;
                }
                tints.push(token.to_string());
            }
            if !valid || tints.is_empty() {
                errors.insert(
                    "zone_tints".to_string(),
                    "Zone tints must be hex colors (#rrggbb) or rgba(r, g, b, a)".to_string(),
                );
            } else {
                settings.zone_tints = tints;
            }
        }

        // In-app shortcuts (Task 5.10): shared with the Hotkeys-tab
        // Save path via `collect_app_shortcuts`.
        let app_shortcuts = match self.collect_app_shortcuts(cx) {
            Ok(map) => map,
            Err(app_errors) => {
                errors.extend(app_errors);
                BTreeMap::new()
            }
        };

        if !errors.is_empty() {
            return Err(errors);
        }

        let options = AppOptionsDto {
            auto_start: self.auto_start,
            close_action: self.close_action,
            app_shortcuts,
        };
        Ok((settings, options))
    }

    /// Whether the settings fields differ from the snapshot baseline: the
    /// snapshot's settings plus draft close-action and the *registered*
    /// autostart truth the switch was seeded from. Unparsable field text
    /// counts as dirty (it is certainly not the baseline).
    pub(crate) fn is_settings_dirty(&self, cx: &App, snapshot: &StateSnapshot) -> bool {
        match self.collect_settings(cx, snapshot) {
            Ok((settings, options)) => {
                settings != snapshot.settings
                    || options
                        != AppOptionsDto {
                            auto_start: snapshot.auto_start_registered,
                            close_action: snapshot.draft.close_action,
                            app_shortcuts: snapshot.draft.app_shortcuts.clone(),
                        }
            }
            Err(_) => true,
        }
    }

    /// Whether any hotkey row text differs from the snapshot bindings.
    pub(crate) fn are_hotkeys_dirty(&self, cx: &App, snapshot: &StateSnapshot) -> bool {
        let baseline: BTreeMap<String, String> = snapshot
            .hotkeys
            .iter()
            .map(|h| (h.name.clone(), h.binding.clone()))
            .collect();
        self.hotkey_map(cx) != baseline || !self.changed_profile_hotkeys(cx, snapshot).is_empty()
    }

    /// Per-profile hotkey rows whose text differs from the snapshot draft
    /// (F5): (profile name, binding) pairs, empty binding = clear.
    pub(crate) fn changed_profile_hotkeys(
        &self,
        cx: &App,
        snapshot: &StateSnapshot,
    ) -> Vec<(String, String)> {
        self.profile_hotkey_rows
            .iter()
            .filter_map(|(name, input)| {
                let text = input.read(cx).value().trim().to_string();
                let baseline = snapshot
                    .draft
                    .profiles
                    .get(name)
                    .map(|p| p.hotkey.trim().to_string())
                    .unwrap_or_default();
                (text != baseline).then(|| (name.clone(), text))
            })
            .collect()
    }

    /// Live form values that differ from the last synced snapshot, for the
    /// close flow to apply before persisting (Task 1.5-B). `Ok(None)` = the
    /// form is clean (or no snapshot has landed yet) and the close flow
    /// behaves exactly as before; `Err(message)` = a dirty form field fails
    /// the same validation Apply uses.
    pub(crate) fn pending_close_values(
        &self,
        cx: &App,
    ) -> Result<Option<PendingCloseValues>, String> {
        let Some(snapshot) = self.app_store.read(cx).snapshot.clone() else {
            return Ok(None);
        };
        let settings = if self.is_settings_dirty(cx, &snapshot) {
            Some(
                self.collect_settings(cx, &snapshot)
                    .map_err(|errors| summarize_field_errors(&errors))?,
            )
        } else {
            None
        };
        let global_dirty = {
            let baseline: BTreeMap<String, String> = snapshot
                .hotkeys
                .iter()
                .map(|h| (h.name.clone(), h.binding.clone()))
                .collect();
            self.hotkey_map(cx) != baseline
        };
        let hotkeys = if global_dirty {
            let map = self.hotkey_map(cx);
            if map.is_empty() {
                None
            } else {
                Some(map)
            }
        } else {
            None
        };
        let profile_hotkeys = self.changed_profile_hotkeys(cx, &snapshot);
        if settings.is_none() && hotkeys.is_none() && profile_hotkeys.is_empty() {
            Ok(None)
        } else {
            Ok(Some(PendingCloseValues {
                settings,
                hotkeys,
                profile_hotkeys,
            }))
        }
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
                let defs = crate::contracts::hotkeys::hotkey_defs(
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

/// Split the zone-tints field on top-level commas only, so an
/// `rgba(r, g, b, a)` entry (which contains commas) stays one token
/// (Task 5.5).
fn split_tint_list(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut current = String::new();
    for ch in text.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth <= 0 => {
                out.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(ch);
    }
    out.push(current);
    out
}

/// One-line summary of per-field errors for non-inline surfaces
/// (close-flow abort message): messages joined in field order.
fn summarize_field_errors(errors: &FieldErrors) -> String {
    FIELD_ORDER
        .iter()
        .filter_map(|k| errors.get(*k))
        .cloned()
        .collect::<Vec<_>>()
        .join("; ")
}

/// `#rgb`, `#rrggbb`, `#rrggbbaa` or `rgba(r, g, b, a)` (Task 5.5):
/// mirrors `theme::parse_color`'s grammar, plus strict component
/// ranges (r/g/b 0–255, a 0–1) that the consumer would otherwise
/// silently clamp.
fn is_hex_color(value: &str) -> bool {
    let value = value.trim();
    if let Some(inner) = value
        .strip_prefix("rgba(")
        .and_then(|v| v.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').collect();
        if parts.len() != 4 {
            return false;
        }
        let channel = |i: usize| parts[i].trim().parse::<f32>().ok();
        return matches!((channel(0), channel(1), channel(2), channel(3)), (Some(r), Some(g), Some(b), Some(a))
            if r.is_finite() && g.is_finite() && b.is_finite() && a.is_finite()
                && (0.0..=255.0).contains(&r)
                && (0.0..=255.0).contains(&g)
                && (0.0..=255.0).contains(&b)
                && (0.0..=1.0).contains(&a));
    }
    let Some(hex) = value.strip_prefix('#') else {
        return false;
    };
    matches!(hex.len(), 3 | 6 | 8) && hex.chars().all(|c| c.is_ascii_hexdigit())
}

#[cfg(all(test, feature = "gui-test"))]
mod tests {
    use super::SettingsForm;
    use crate::api::dto::{RectDto, StateSnapshot};
    use crate::api::state::Inner;
    use crate::config::default_config;
    use crate::gui::state::AppStore;
    use crate::system::HotkeyFailures;
    use gpui_kit::AppContext;

    /// A snapshot whose draft target and registry truth disagree on request.
    pub(crate) fn snapshot(draft_auto_start: bool, registered: bool) -> StateSnapshot {
        let mut inner = Inner::new(default_config());
        inner.draft.auto_start = draft_auto_start;
        inner.state_snapshot(
            RectDto {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            &HotkeyFailures::default(),
            registered,
        )
    }

    /// Task 1.2-A: `sync` seeds the "Start with Windows" switch from the
    /// registry truth (`auto_start_registered`), not the draft target, and
    /// a later snapshot with the same signature does not clobber a pending
    /// user toggle.
    #[gpui_kit::test]
    fn sync_seeds_autostart_switch_from_registered_truth(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        // Draft says ON, registry says OFF: the switch must show OFF.
        let diverged = snapshot(true, false);
        // Registry flipped externally: registered ON, draft ON.
        let registered_on = snapshot(true, true);
        window.update(|window, app| {
            gpui_kit::init(app);
            let store = app.new(|_| AppStore::new());
            let form = app.new(|cx| SettingsForm::new(window, cx, store));
            let auto_start = |form: &gpui_kit::Entity<SettingsForm>, app: &mut gpui_kit::App| {
                form.read(app).auto_start
            };

            form.update(app, |f, cx| f.sync(Some(&diverged), window, cx));
            assert!(
                !auto_start(&form, app),
                "switch must seed from registry truth (false), not draft (true)"
            );

            // User toggles ON (what the switch on_click writes); a repeat
            // sync of the unchanged snapshot must not fight the edit.
            form.update(app, |f, _cx| f.auto_start = true);
            form.update(app, |f, cx| f.sync(Some(&diverged), window, cx));
            assert!(
                auto_start(&form, app),
                "an unchanged snapshot must not clobber a pending user toggle"
            );

            // External registry change: signature differs via the registered
            // flag, so the switch reseeds to the new truth.
            form.update(app, |f, cx| f.sync(Some(&registered_on), window, cx));
            assert!(
                auto_start(&form, app),
                "switch must follow the registered truth after it flips"
            );
        });
    }

    /// Task 1.5-A/B: dirty computation tracks live field edits against the
    /// synced snapshot (and only those), and `pending_close_values`
    /// captures exactly the dirty parts for the close flow.
    #[gpui_kit::test]
    fn dirty_tracking_and_pending_close_values(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let snap = snapshot(false, false);
        window.update(|window, app| {
            gpui_kit::init(app);
            let store = app.new(|_| AppStore::new());
            store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
            let form = app.new(|cx| SettingsForm::new(window, cx, store));
            form.update(app, |f, cx| f.sync(Some(&snap), window, cx));
            let gap_input = form.read(app).fields.grid_cols.clone();

            // Freshly seeded: clean everywhere, nothing pending for close.
            assert!(
                !form.read(app).is_settings_dirty(app, &snap),
                "seeded form must be clean"
            );
            assert!(
                !form.read(app).are_hotkeys_dirty(app, &snap),
                "seeded hotkeys must be clean"
            );
            assert!(
                matches!(form.read(app).pending_close_values(app), Ok(None)),
                "clean form must yield no pending close values"
            );

            // Edit the grid-cols field: settings dirty, close captures it.
            gap_input.update(app, |i, cx| i.set_value("15", window, cx));
            assert!(
                form.read(app).is_settings_dirty(app, &snap),
                "edited grid_cols must be dirty"
            );
            let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
            assert_eq!(pending.settings.as_ref().unwrap().0.grid_cols, 15);
            assert!(pending.hotkeys.is_none());

            // Revert the text to the baseline: clean again (an unchanged
            // snapshot alone does not fake dirty).
            gap_input.update(app, |i, cx| i.set_value("12", window, cx));
            assert!(
                !form.read(app).is_settings_dirty(app, &snap),
                "reverted grid_cols text must be clean again"
            );

            // Autostart switch toggle is a settings edit too.
            form.update(app, |f, _cx| f.auto_start = true);
            assert!(form.read(app).is_settings_dirty(app, &snap));
            let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
            assert!(pending.settings.as_ref().unwrap().1.auto_start);
            form.update(app, |f, _cx| f.auto_start = false);
            assert!(!form.read(app).is_settings_dirty(app, &snap));

            // Hotkey row edit: hotkeys dirty, settings stay clean.
            let first_row = form.read(app).hotkey_rows[0].1.clone();
            first_row.update(app, |i, cx| i.set_value("Ctrl+Alt+F9", window, cx));
            assert!(form.read(app).are_hotkeys_dirty(app, &snap));
            assert!(!form.read(app).is_settings_dirty(app, &snap));
            let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
            assert!(pending.settings.is_none());
            let hotkeys = pending.hotkeys.as_ref().unwrap();
            assert!(
                hotkeys.values().any(|b| b == "Ctrl+Alt+F9"),
                "pending hotkeys must carry the edited binding: {hotkeys:?}"
            );

            // A snapshot that now matches an edited value clears that part
            // via the normal reseed (grid_cols 12 -> 15 in the snapshot).
            gap_input.update(app, |i, cx| i.set_value("15", window, cx));
            let mut applied = snapshot(false, false);
            applied.settings.grid_cols = 15;
            form.update(app, |f, cx| f.sync(Some(&applied), window, cx));
            assert!(
                !form.read(app).is_settings_dirty(app, &applied),
                "after reseed to the applied snapshot the form is clean"
            );
            assert!(
                form.read(app).are_hotkeys_dirty(app, &applied),
                "hotkey edits survive a settings-only reseed"
            );

            // Invalid field text: counts as dirty, and the close-path
            // collection surfaces the same validation error Apply would.
            gap_input.update(app, |i, cx| i.set_value("abc", window, cx));
            assert!(form.read(app).is_settings_dirty(app, &applied));
            match form.read(app).pending_close_values(app) {
                Err(message) => assert!(
                    message.contains("whole number"),
                    "unexpected validation message: {message}"
                ),
                other => panic!("expected validation Err, got {other:?}"),
            }
        });
    }

    /// Task 5.5 (#40): collect_settings reports per-field errors —
    /// non-integer text in an int field and strict rgba ranges — while a
    /// valid rgba tint passes. (Phase A: the Settings gap field is gone;
    /// per-zone gap lives in the Inspector.)
    #[gpui_kit::test]
    fn collect_settings_reports_per_field_errors(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let snap = snapshot(false, false);
        window.update(|window, app| {
            gpui_kit::init(app);
            let store = app.new(|_| AppStore::new());
            store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
            let form = app.new(|cx| SettingsForm::new(window, cx, store));
            form.update(app, |f, cx| f.sync(Some(&snap), window, cx));

            let set = |input: &gpui_kit::Entity<gpui_kit::component::input::InputState>,
                       text: &str,
                       window: &mut gpui_kit::Window,
                       app: &mut gpui_kit::App| {
                input.update(app, |i, cx| i.set_value(text.to_string(), window, cx));
            };
            let collect = |form: &gpui_kit::Entity<SettingsForm>,
                           app: &gpui_kit::App|
             -> Result<
                (crate::api::dto::SettingsDto, crate::api::dto::AppOptionsDto),
                super::FieldErrors,
            > { form.read(app).collect_settings(app, &snap) };

            // "1.5" in an integer field: per-field error naming grid_cols.
            let grid_cols = form.read(app).fields.grid_cols.clone();
            set(&grid_cols, "1.5", window, app);
            let errors = collect(&form, app).expect_err("1.5 grid cols must fail");
            assert!(
                errors.contains_key("grid_cols"),
                "expected grid_cols error, got {errors:?}"
            );
            set(&grid_cols, "12", window, app);

            // Phase A: no Settings gap field exists any more.
            assert!(
                form.read(app).input_for_key("gap").is_none(),
                "Settings must not expose a gap field"
            );

            // Strict rgba ranges: 999/2 rejected, 255/0.5 accepted.
            let tints = form.read(app).fields.zone_tints.clone();
            set(&tints, "rgba(999,0,0,2)", window, app);
            let errors = collect(&form, app).expect_err("rgba out of range must fail");
            assert!(
                errors.contains_key("zone_tints"),
                "expected zone_tints error, got {errors:?}"
            );
            set(&tints, "rgba(255,0,0,0.5)", window, app);
            let (settings, _options) = collect(&form, app).expect("valid rgba must pass");
            assert_eq!(settings.zone_tints, vec!["rgba(255,0,0,0.5)".to_string()]);
        });
    }

    /// F1: Editor drag-snap controls (segmented modifier + switches) seed
    /// from the snapshot, dirty the form, and collect into SettingsDto.
    #[gpui_kit::test]
    fn drag_snap_controls_dirty_and_collect(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let snap = snapshot(false, false);
        window.update(|window, app| {
            gpui_kit::init(app);
            let store = app.new(|_| AppStore::new());
            store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
            let form = app.new(|cx| SettingsForm::new(window, cx, store));
            form.update(app, |f, cx| f.sync(Some(&snap), window, cx));

            // Seeded defaults: Ctrl / off / off, clean.
            assert_eq!(
                form.read(app).drag_snap_modifier,
                crate::config::DragSnapModifier::Ctrl
            );
            assert!(!form.read(app).drag_snap_right_click);
            assert!(!form.read(app).drag_snap_always);
            assert!(!form.read(app).is_settings_dirty(app, &snap));

            // Segmented + switches (what the Editor page controls write).
            form.update(app, |f, cx| {
                f.drag_snap_modifier = crate::config::DragSnapModifier::Shift;
                f.drag_snap_right_click = true;
                f.drag_snap_always = true;
                cx.notify();
            });
            assert!(
                form.read(app).is_settings_dirty(app, &snap),
                "drag-snap edits must dirty the form"
            );
            let (settings, _options) = form
                .read(app)
                .collect_settings(app, &snap)
                .expect("drag-snap values must collect");
            assert_eq!(settings.drag_snap_modifier, "shift");
            assert!(settings.drag_snap_right_click);
            assert!(settings.drag_snap_always);
            let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
            let pending_settings = pending.settings.as_ref().unwrap().0.clone();
            assert_eq!(pending_settings.drag_snap_modifier, "shift");
            assert!(pending_settings.drag_snap_right_click);
            assert!(pending_settings.drag_snap_always);

            // Reverting to the baseline cleans the form again.
            form.update(app, |f, cx| {
                f.drag_snap_modifier = crate::config::DragSnapModifier::Ctrl;
                f.drag_snap_right_click = false;
                f.drag_snap_always = false;
                cx.notify();
            });
            assert!(!form.read(app).is_settings_dirty(app, &snap));

            // A snapshot carrying non-defaults reseeds the controls.
            let mut applied = snapshot(false, false);
            applied.settings.drag_snap_modifier = "alt".into();
            applied.settings.drag_snap_right_click = true;
            applied.settings.drag_snap_always = true;
            form.update(app, |f, cx| f.sync(Some(&applied), window, cx));
            assert_eq!(
                form.read(app).drag_snap_modifier,
                crate::config::DragSnapModifier::Alt
            );
            assert!(form.read(app).drag_snap_right_click);
            assert!(form.read(app).drag_snap_always);
            assert!(!form.read(app).is_settings_dirty(app, &applied));
        });
    }

    /// F2: Startup & close "Apply active profile at startup" switch seeds
    /// from the snapshot, dirties the form, and collects into SettingsDto.
    #[gpui_kit::test]
    fn startup_auto_launch_switch_dirty_and_collect(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let snap = snapshot(false, false);
        window.update(|window, app| {
            gpui_kit::init(app);
            let store = app.new(|_| AppStore::new());
            store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
            let form = app.new(|cx| SettingsForm::new(window, cx, store));
            form.update(app, |f, cx| f.sync(Some(&snap), window, cx));
            assert!(!form.read(app).auto_launch_on_startup);
            assert!(!form.read(app).is_settings_dirty(app, &snap));

            form.update(app, |f, cx| {
                f.auto_launch_on_startup = true;
                cx.notify();
            });
            assert!(
                form.read(app).is_settings_dirty(app, &snap),
                "startup auto-apply toggle must dirty the form"
            );
            let (settings, _options) = form
                .read(app)
                .collect_settings(app, &snap)
                .expect("startup toggle must collect");
            assert!(settings.auto_launch_on_startup);
            let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
            assert!(pending.settings.as_ref().unwrap().0.auto_launch_on_startup);

            form.update(app, |f, cx| {
                f.auto_launch_on_startup = false;
                cx.notify();
            });
            assert!(!form.read(app).is_settings_dirty(app, &snap));

            // Snapshot with the opt-in on reseeds the switch.
            let mut applied = snapshot(false, false);
            applied.settings.auto_launch_on_startup = true;
            form.update(app, |f, cx| f.sync(Some(&applied), window, cx));
            assert!(form.read(app).auto_launch_on_startup);
            assert!(!form.read(app).is_settings_dirty(app, &applied));
        });
    }

    /// F4: Editor "Restore window size when unsnapping" switch seeds from
    /// the snapshot (default on), dirties the form, and collects into
    /// SettingsDto.
    #[gpui_kit::test]
    fn restore_unsnap_switch_dirty_and_collect(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let snap = snapshot(false, false);
        window.update(|window, app| {
            gpui_kit::init(app);
            let store = app.new(|_| AppStore::new());
            store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
            let form = app.new(|cx| SettingsForm::new(window, cx, store));
            form.update(app, |f, cx| f.sync(Some(&snap), window, cx));
            // Default on, clean.
            assert!(form.read(app).restore_unsnap_size);
            assert!(!form.read(app).is_settings_dirty(app, &snap));

            form.update(app, |f, cx| {
                f.restore_unsnap_size = false;
                cx.notify();
            });
            assert!(
                form.read(app).is_settings_dirty(app, &snap),
                "restore-unsnap toggle must dirty the form"
            );
            let (settings, _options) = form
                .read(app)
                .collect_settings(app, &snap)
                .expect("restore-unsnap value must collect");
            assert!(!settings.restore_unsnap_size);
            let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
            assert!(!pending.settings.as_ref().unwrap().0.restore_unsnap_size);

            form.update(app, |f, cx| {
                f.restore_unsnap_size = true;
                cx.notify();
            });
            assert!(!form.read(app).is_settings_dirty(app, &snap));

            // Snapshot with the opt-out on reseeds the switch.
            let mut applied = snapshot(false, false);
            applied.settings.restore_unsnap_size = false;
            form.update(app, |f, cx| f.sync(Some(&applied), window, cx));
            assert!(!form.read(app).restore_unsnap_size);
            assert!(!form.read(app).is_settings_dirty(app, &applied));
        });
    }

    /// F7: Editor "Snap newly opened windows into their zone" switch seeds
    /// from the snapshot (default off), dirties the form, and collects
    /// into SettingsDto.
    #[gpui_kit::test]
    fn auto_snap_switch_dirty_and_collect(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let snap = snapshot(false, false);
        window.update(|window, app| {
            gpui_kit::init(app);
            let store = app.new(|_| AppStore::new());
            store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
            let form = app.new(|cx| SettingsForm::new(window, cx, store));
            form.update(app, |f, cx| f.sync(Some(&snap), window, cx));
            // Default off, clean.
            assert!(!form.read(app).auto_snap_new_windows);
            assert!(!form.read(app).is_settings_dirty(app, &snap));

            form.update(app, |f, cx| {
                f.auto_snap_new_windows = true;
                cx.notify();
            });
            assert!(
                form.read(app).is_settings_dirty(app, &snap),
                "auto-snap toggle must dirty the form"
            );
            let (settings, _options) = form
                .read(app)
                .collect_settings(app, &snap)
                .expect("auto-snap value must collect");
            assert!(settings.auto_snap_new_windows);
            let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
            assert!(pending.settings.as_ref().unwrap().0.auto_snap_new_windows);

            form.update(app, |f, cx| {
                f.auto_snap_new_windows = false;
                cx.notify();
            });
            assert!(!form.read(app).is_settings_dirty(app, &snap));

            // Snapshot with the opt-in on reseeds the switch.
            let mut applied = snapshot(false, false);
            applied.settings.auto_snap_new_windows = true;
            form.update(app, |f, cx| f.sync(Some(&applied), window, cx));
            assert!(form.read(app).auto_snap_new_windows);
            assert!(!form.read(app).is_settings_dirty(app, &applied));
        });
    }

    /// Feature B: Editor "Make dragged window transparent" switch seeds
    /// from the snapshot (default off), dirties the form, and collects
    /// into SettingsDto.
    #[gpui_kit::test]
    fn drag_transparent_switch_dirty_and_collect(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let snap = snapshot(false, false);
        window.update(|window, app| {
            gpui_kit::init(app);
            let store = app.new(|_| AppStore::new());
            store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
            let form = app.new(|cx| SettingsForm::new(window, cx, store));
            form.update(app, |f, cx| f.sync(Some(&snap), window, cx));
            // Default off, clean.
            assert!(!form.read(app).drag_transparent_window);
            assert!(!form.read(app).is_settings_dirty(app, &snap));

            form.update(app, |f, cx| {
                f.drag_transparent_window = true;
                cx.notify();
            });
            assert!(
                form.read(app).is_settings_dirty(app, &snap),
                "drag-transparency toggle must dirty the form"
            );
            let (settings, _options) = form
                .read(app)
                .collect_settings(app, &snap)
                .expect("drag-transparency value must collect");
            assert!(settings.drag_transparent_window);
            let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
            assert!(pending.settings.as_ref().unwrap().0.drag_transparent_window);

            form.update(app, |f, cx| {
                f.drag_transparent_window = false;
                cx.notify();
            });
            assert!(!form.read(app).is_settings_dirty(app, &snap));

            // Snapshot with the opt-in on reseeds the switch.
            let mut applied = snapshot(false, false);
            applied.settings.drag_transparent_window = true;
            form.update(app, |f, cx| f.sync(Some(&applied), window, cx));
            assert!(form.read(app).drag_transparent_window);
            assert!(!form.read(app).is_settings_dirty(app, &applied));
        });
    }

    /// Last-known-zone: Editor "Move newly opened windows to their last
    /// zone" switch seeds from the snapshot (default off), dirties the
    /// form, and collects into SettingsDto.
    #[gpui_kit::test]
    fn last_known_zone_switch_dirty_and_collect(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let snap = snapshot(false, false);
        window.update(|window, app| {
            gpui_kit::init(app);
            let store = app.new(|_| AppStore::new());
            store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
            let form = app.new(|cx| SettingsForm::new(window, cx, store));
            form.update(app, |f, cx| f.sync(Some(&snap), window, cx));
            // Default off, clean.
            assert!(!form.read(app).last_known_zone_snap);
            assert!(!form.read(app).is_settings_dirty(app, &snap));

            form.update(app, |f, cx| {
                f.last_known_zone_snap = true;
                cx.notify();
            });
            assert!(
                form.read(app).is_settings_dirty(app, &snap),
                "last-known-zone toggle must dirty the form"
            );
            let (settings, _options) = form
                .read(app)
                .collect_settings(app, &snap)
                .expect("last-known-zone value must collect");
            assert!(settings.last_known_zone_snap);
            let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
            assert!(pending.settings.as_ref().unwrap().0.last_known_zone_snap);

            form.update(app, |f, cx| {
                f.last_known_zone_snap = false;
                cx.notify();
            });
            assert!(!form.read(app).is_settings_dirty(app, &snap));

            // Snapshot with the opt-in on reseeds the switch.
            let mut applied = snapshot(false, false);
            applied.settings.last_known_zone_snap = true;
            form.update(app, |f, cx| f.sync(Some(&applied), window, cx));
            assert!(form.read(app).last_known_zone_snap);
            assert!(!form.read(app).is_settings_dirty(app, &applied));
        });
    }

    /// Snap assist: Editor "Show snap assist after snapping" switch
    /// seeds from the snapshot (default on), dirties the form, and
    /// collects into SettingsDto.
    #[gpui_kit::test]
    fn snap_assist_switch_dirty_and_collect(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let snap = snapshot(false, false);
        window.update(|window, app| {
            gpui_kit::init(app);
            let store = app.new(|_| AppStore::new());
            store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
            let form = app.new(|cx| SettingsForm::new(window, cx, store));
            form.update(app, |f, cx| f.sync(Some(&snap), window, cx));
            // Default on, clean.
            assert!(form.read(app).snap_assist);
            assert!(!form.read(app).is_settings_dirty(app, &snap));

            form.update(app, |f, cx| {
                f.snap_assist = false;
                cx.notify();
            });
            assert!(
                form.read(app).is_settings_dirty(app, &snap),
                "snap-assist toggle must dirty the form"
            );
            let (settings, _options) = form
                .read(app)
                .collect_settings(app, &snap)
                .expect("snap-assist value must collect");
            assert!(!settings.snap_assist);
            let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
            assert!(!pending.settings.as_ref().unwrap().0.snap_assist);

            form.update(app, |f, cx| {
                f.snap_assist = true;
                cx.notify();
            });
            assert!(!form.read(app).is_settings_dirty(app, &snap));

            // Snapshot with the opt-out on reseeds the switch.
            let mut applied = snapshot(false, false);
            applied.settings.snap_assist = false;
            form.update(app, |f, cx| f.sync(Some(&applied), window, cx));
            assert!(!form.read(app).snap_assist);
            assert!(!form.read(app).is_settings_dirty(app, &applied));
        });
    }

    /// Phase E: the last-known-zone draft value is preserved (not
    /// cleared) while its master switch (auto-snap) is off, and still
    /// collects into SettingsDto. The switch itself is gated disabled
    /// in pages.rs; this pins the stored-value half of the contract.
    #[gpui_kit::test]
    fn last_known_zone_value_preserved_when_auto_snap_off(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let snap = snapshot(false, false);
        window.update(|window, app| {
            gpui_kit::init(app);
            let store = app.new(|_| AppStore::new());
            store.update(app, |s, _cx| s.snapshot = Some(snap.clone()));
            let form = app.new(|cx| SettingsForm::new(window, cx, store));
            form.update(app, |f, cx| f.sync(Some(&snap), window, cx));

            // Master on + last-zone on, then master off.
            form.update(app, |f, cx| {
                f.auto_snap_new_windows = true;
                f.last_known_zone_snap = true;
                cx.notify();
            });
            form.update(app, |f, cx| {
                f.auto_snap_new_windows = false;
                cx.notify();
            });
            assert!(
                form.read(app).last_known_zone_snap,
                "stored last-zone value must survive the master switch going off"
            );
            let (settings, _options) = form
                .read(app)
                .collect_settings(app, &snap)
                .expect("last-zone value must collect with master off");
            assert!(settings.last_known_zone_snap);
            assert!(!settings.auto_snap_new_windows);
            let pending = form.read(app).pending_close_values(app).unwrap().unwrap();
            assert!(pending.settings.as_ref().unwrap().0.last_known_zone_snap);
        });
    }
}
