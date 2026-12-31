//! Assign-application picker dialog (installed / running / browse), with the
//! launcher-script fields and the optional EXE override.
//!
//! Opened from the inspector or the canvas context menu via
//! `EditorStore.picker_zone`. Assignment goes through the guarded path (D3),
//! so replacing a zone that has custom rules always asks first.

use gpui_kit::base::Selectable;
use gpui_kit::base::{Disableable, StyledExt};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::component::{Sizable, Size as UiSize};
use gpui_kit::*;
use tokio::sync::oneshot;

use crate::api::commands::CommandPayload;
use crate::api::dto::{
    AppEntryDto, AssignDto, DockSlotPatchDto, DockTargetPatchDto, DockWindowCandidateDto,
};
use crate::gui::bridge::CommandRequest;
use crate::gui::services::AppServices;
use crate::gui::state::{AppStore, EditorStore, PickerTarget};
mod form;
mod list;

use form::BrowseTarget;

/// Fixed picker row height (logical px). Rows are single-line label+exe
/// at exactly this height, which is what makes them uniform enough for
/// GPUI's `uniform_list`.
const PICKER_ROW_H: f32 = 34.0;

/// Maximum height of the picker's scrolling list viewport (logical px);
/// shorter lists shrink to fit their rows.
const PICKER_LIST_MAX_H: f32 = 320.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerSource {
    Installed,
    Running,
    Windows,
    Browse,
}

impl PickerSource {
    fn wire(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Running => "running",
            Self::Windows => "windows",
            Self::Browse => "browse",
        }
    }
}
/// `(query, apps_rev, filtered)` cache cell (interior mutability because
/// `render` takes `&self`).
type FilterCache = std::cell::RefCell<Option<(String, u64, std::sync::Arc<Vec<AppEntryDto>>)>>;

pub struct PickerState {
    pub source: PickerSource,
    pub apps: Vec<AppEntryDto>,
    /// Bumped whenever `apps` is replaced/cleared; part of the filter
    /// cache key.
    apps_rev: u64,
    /// Cached filtered view keyed by `(query, apps_rev)`. Interior
    /// mutability because `render` takes `&self`.
    filtered_cache: FilterCache,
    /// Last load failure, shown in-view with a Retry button; previously
    /// loaded apps stay visible alongside it.
    pub load_error: Option<String>,
    /// Retained scroll state for the uniform list (never per-render).
    scroll_handle: UniformListScrollHandle,
    pub loading: bool,
    pub selected: Option<AppEntryDto>,
    pub windows: Vec<DockWindowCandidateDto>,
    pub selected_window: Option<DockWindowCandidateDto>,
    pub show_console: bool,
    /// Zone the picker is open for (synced from `EditorStore.picker_zone`).
    pub zone_id: Option<i32>,
    /// Generalized picker target (synced from `EditorStore.effective_picker_target()`).
    pub target: Option<PickerTarget>,
    pub query: Entity<InputState>,
    pub launcher: Entity<InputState>,
    pub label: Entity<InputState>,
    pub override_exe: Entity<InputState>,
    pub override_path: Entity<InputState>,
    /// Values picked without a `Window` at hand (browse tasks, row clicks);
    /// flushed into the inputs at the next render.
    pending_launcher: Option<String>,
    pending_override: Option<(String, String)>,
    pending_label: Option<String>,
    /// Last browse/validation problem shown inline in the dialog.
    pub browse_error: Option<String>,
    app_store: Entity<AppStore>,
    editor_store: Entity<EditorStore>,
}

/// Store entities [`PickerState::new`] needs (options struct).
pub struct PickerStores {
    pub app_store: Entity<AppStore>,
    pub editor_store: Entity<EditorStore>,
}

impl PickerState {
    pub fn new(window: &mut Window, cx: &mut Context<Self>, stores: PickerStores) -> Self {
        let PickerStores {
            app_store,
            editor_store,
        } = stores;
        let query = cx
            .new(|cx| InputState::new(window, cx).placeholder("Search applications…".to_string()));
        let launcher = cx.new(|cx| {
            InputState::new(window, cx).placeholder("C:\\Scripts\\launch.bat".to_string())
        });
        let label =
            cx.new(|cx| InputState::new(window, cx).placeholder("Display name".to_string()));
        let override_exe =
            cx.new(|cx| InputState::new(window, cx).placeholder("app.exe (optional)".to_string()));
        let override_path = cx
            .new(|cx| InputState::new(window, cx).placeholder("Full path (optional)".to_string()));
        cx.subscribe(&query, |_this, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        })
        .detach();
        // All fields feed the Assign button's enabled state and its values,
        // so every change must re-render (not just the search box).
        for input in [&launcher, &label, &override_exe, &override_path] {
            cx.subscribe(input, |_this, _, event, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            })
            .detach();
        }
        // No load here: the installed enumeration is expensive and the
        // picker is usually never opened. `sync()` loads on first open
        // (picker_zone None -> Some), so RootView construction triggers at
        // most the Library's single (worker-cached) scan.
        Self {
            source: PickerSource::Installed,
            apps: Vec::new(),
            apps_rev: 0,
            filtered_cache: std::cell::RefCell::new(None),
            load_error: None,
            scroll_handle: UniformListScrollHandle::new(),
            loading: false,
            selected: None,
            windows: Vec::new(),
            selected_window: None,
            show_console: true,
            zone_id: None,
            target: None,
            query,
            launcher,
            label,
            override_exe,
            override_path,
            pending_launcher: None,
            pending_override: None,
            pending_label: None,
            browse_error: None,
            app_store,
            editor_store,
        }
    }

    pub fn is_open(&self) -> bool {
        self.target.is_some() || self.zone_id.is_some()
    }

    /// Detect the picker opening (`None → Some`) and reseed.
    pub fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let requested = self.editor_store.read(cx).effective_picker_target();
        if requested == self.target {
            return;
        }
        self.target = requested.clone();
        self.zone_id = match &requested {
            Some(PickerTarget::Zone(z)) => Some(*z),
            _ => None,
        };
        let Some(target) = requested else {
            return;
        };
        let snapshot = self.app_store.read(cx).snapshot.clone();
        if snapshot.is_none() {
            crate::gui::commands::push_error(cx, "Still loading — not connected yet.");
        }
        self.selected = None;
        self.selected_window = None;
        self.windows.clear();
        self.browse_error = None;
        match &target {
            PickerTarget::Zone(zone_id) => {
                if self.source == PickerSource::Windows {
                    self.source = PickerSource::Installed;
                }
                let zone = snapshot
                    .as_ref()
                    .and_then(|s| s.zones.iter().find(|z| z.id == *zone_id))
                    .cloned();
                let (launcher, label, exe, path, console) = zone
                    .map(|z| {
                        (
                            z.launcher_path,
                            z.label,
                            z.exe,
                            z.path,
                            z.launcher_show_console,
                        )
                    })
                    .unwrap_or_default();
                self.show_console = console;
                for (input, value) in [
                    (&self.launcher, launcher),
                    (&self.label, label),
                    (&self.override_exe, exe),
                    (&self.override_path, path),
                    (&self.query, String::new()),
                ] {
                    let input = input.clone();
                    input.update(cx, |input, cx| input.set_value(value, window, cx));
                }
            }
            PickerTarget::DockTarget(slot_id) => {
                let slot = snapshot
                    .as_ref()
                    .and_then(|s| s.draft.dock.slots.iter().find(|sl| sl.id == *slot_id))
                    .cloned();
                let (label, exe_path) = slot
                    .map(|sl| (sl.name, sl.target.exe_path))
                    .unwrap_or_default();
                let exe_base = exe_path
                    .rsplit(['\\', '/'])
                    .next()
                    .unwrap_or("")
                    .to_string();
                self.show_console = false;
                for (input, value) in [
                    (&self.launcher, String::new()),
                    (&self.label, label),
                    (&self.override_exe, exe_base),
                    (&self.override_path, exe_path),
                    (&self.query, String::new()),
                ] {
                    let input = input.clone();
                    input.update(cx, |input, cx| input.set_value(value, window, cx));
                }
            }
            PickerTarget::DockAnchorTarget(anchor_id) => {
                let anchor = snapshot
                    .as_ref()
                    .and_then(|s| s.draft.dock.app_anchors.iter().find(|a| a.id == *anchor_id))
                    .cloned();
                let (label, exe_path) = anchor
                    .map(|a| (a.name, a.matcher.exe_path))
                    .unwrap_or_default();
                let exe_base = exe_path
                    .rsplit(['\\', '/'])
                    .next()
                    .unwrap_or("")
                    .to_string();
                self.show_console = false;
                for (input, value) in [
                    (&self.launcher, String::new()),
                    (&self.label, label),
                    (&self.override_exe, exe_base),
                    (&self.override_path, exe_path),
                    (&self.query, String::new()),
                ] {
                    let input = input.clone();
                    input.update(cx, |input, cx| input.set_value(value, window, cx));
                }
            }
            PickerTarget::DockLiveWindow(_)
            | PickerTarget::DockAnchorLiveWindow(_)
            | PickerTarget::DockCaptureWindow(_) => {
                self.source = PickerSource::Windows;
                self.query
                    .update(cx, |input, cx| input.set_value(String::new(), window, cx));
            }
        }
        self.pending_launcher = None;
        self.pending_override = None;
        self.pending_label = None;
        self.load(cx);
    }

    /// Apply values that were picked without a `Window` available.
    pub fn flush_pending(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(value) = self.pending_launcher.take() {
            self.launcher
                .update(cx, |i, cx| i.set_value(value, window, cx));
        }
        if let Some((exe, path)) = self.pending_override.take() {
            self.override_exe
                .update(cx, |i, cx| i.set_value(exe, window, cx));
            self.override_path
                .update(cx, |i, cx| i.set_value(path, window, cx));
        }
        if let Some(label) = self.pending_label.take() {
            self.label
                .update(cx, |i, cx| i.set_value(label, window, cx));
        }
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.editor_store.update(cx, |e, cx| {
            e.picker_zone = None;
            e.picker_target = None;
            cx.notify();
        });
        self.zone_id = None;
        self.target = None;
        self.selected_window = None;
        cx.notify();
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let Some(tx) = cx
            .try_global::<AppServices>()
            .map(|s| s.cmd_requests_tx.clone())
        else {
            self.load_error = Some("application list service unavailable".to_string());
            cx.notify();
            return;
        };
        let source = self.source.wire().to_string();
        if self.source == PickerSource::Browse {
            self.apps.clear();
            self.apps_rev += 1;
            self.load_error = None;
            return;
        }
        if self.source == PickerSource::Windows {
            let (slot_id, anchor_id) = match &self.target {
                Some(PickerTarget::DockTarget(id))
                | Some(PickerTarget::DockLiveWindow(id))
                | Some(PickerTarget::DockCaptureWindow(id)) => (Some(id.clone()), None),
                Some(PickerTarget::DockAnchorTarget(id))
                | Some(PickerTarget::DockAnchorLiveWindow(id)) => (None, Some(id.clone())),
                _ => (None, None),
            };
            self.loading = true;
            self.load_error = None;
            cx.spawn(async move |this, cx| {
                let (reply_tx, reply_rx) = oneshot::channel();
                if tx
                    .send(CommandRequest {
                        payload: CommandPayload::DockListWindows { slot_id, anchor_id },
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    let _ = this.update(cx, |this, cx| {
                        this.loading = false;
                        this.load_error = Some("window list service unavailable".to_string());
                        cx.notify();
                    });
                    return;
                }
                let result = reply_rx.await;
                let _ = this.update(cx, |this, cx| {
                    this.loading = false;
                    match result {
                        Ok(Ok(value)) => {
                            match serde_json::from_value::<Vec<DockWindowCandidateDto>>(value) {
                                Ok(windows) => {
                                    this.windows = windows;
                                    this.load_error = None;
                                }
                                Err(e) => {
                                    this.load_error =
                                        Some(format!("could not read the window list ({e})"));
                                }
                            }
                        }
                        Ok(Err(e)) => {
                            this.load_error = Some(format!("could not load windows ({e})"));
                        }
                        Err(_) => {
                            this.load_error = Some("window list service unavailable".to_string());
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        self.loading = true;
        self.load_error = None;
        cx.spawn(async move |this, cx| {
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx
                .send(CommandRequest {
                    payload: CommandPayload::AppsList { source },
                    reply: reply_tx,
                })
                .is_err()
            {
                let _ = this.update(cx, |this, cx| {
                    this.loading = false;
                    this.load_error = Some("application list service unavailable".to_string());
                    cx.notify();
                });
                return;
            }
            let result = reply_rx.await;
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Ok(Ok(value)) => match serde_json::from_value::<Vec<AppEntryDto>>(value) {
                        Ok(apps) => {
                            this.apps = apps;
                            this.apps_rev += 1;
                            this.load_error = None;
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "app list parse failed");
                            this.load_error =
                                Some(format!("could not read the application list ({e})"));
                        }
                    },
                    Ok(Err(e)) => {
                        this.load_error = Some(format!("could not load applications ({e})"));
                    }
                    Err(_) => {
                        this.load_error = Some("application list service unavailable".to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn set_source(&mut self, source: PickerSource, cx: &mut Context<Self>) {
        if self.source == source {
            return;
        }
        self.source = source;
        self.apps.clear();
        self.apps_rev += 1;
        self.selected = None;
        self.selected_window = None;
        self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
        self.load(cx);
        cx.notify();
    }

    pub fn render(&self, this: Entity<PickerState>, window: &Window, cx: &App) -> AnyElement {
        let Some(target) = self.target.clone() else {
            return div().into_any_element();
        };
        let is_zone = matches!(target, PickerTarget::Zone(_));
        let is_windows_only = matches!(
            target,
            PickerTarget::DockLiveWindow(_)
                | PickerTarget::DockAnchorLiveWindow(_)
                | PickerTarget::DockCaptureWindow(_)
        );
        let header_title = match &target {
            PickerTarget::Zone(zone_id) => {
                let zone_label = self
                    .app_store
                    .read(cx)
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.zones.iter().find(|z| z.id == *zone_id))
                    .map(|z| z.label.clone())
                    .unwrap_or_default();
                format!("Assign an application · zone {zone_id} {zone_label}")
            }
            PickerTarget::DockTarget(slot_id) => {
                let slot_name = self
                    .app_store
                    .read(cx)
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.draft.dock.slots.iter().find(|sl| sl.id == *slot_id))
                    .map(|sl| sl.name.clone())
                    .unwrap_or_else(|| slot_id.clone());
                format!("Choose dock target · {slot_name}")
            }
            PickerTarget::DockLiveWindow(slot_id) => {
                let slot_name = self
                    .app_store
                    .read(cx)
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.draft.dock.slots.iter().find(|sl| sl.id == *slot_id))
                    .map(|sl| sl.name.clone())
                    .unwrap_or_else(|| slot_id.clone());
                format!("Attach running window · {slot_name}")
            }
            PickerTarget::DockAnchorTarget(anchor_id) => {
                let anchor_name = self
                    .app_store
                    .read(cx)
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.draft.dock.app_anchors.iter().find(|a| a.id == *anchor_id))
                    .map(|a| a.name.clone())
                    .unwrap_or_else(|| anchor_id.clone());
                format!("Choose anchor target · {anchor_name}")
            }
            PickerTarget::DockAnchorLiveWindow(anchor_id) => {
                let anchor_name = self
                    .app_store
                    .read(cx)
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.draft.dock.app_anchors.iter().find(|a| a.id == *anchor_id))
                    .map(|a| a.name.clone())
                    .unwrap_or_else(|| anchor_id.clone());
                format!("Pick live anchor window · {anchor_name}")
            }
            PickerTarget::DockCaptureWindow(slot_id) => {
                let slot_name = self
                    .app_store
                    .read(cx)
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.draft.dock.slots.iter().find(|sl| sl.id == *slot_id))
                    .map(|sl| sl.name.clone())
                    .unwrap_or_else(|| slot_id.clone());
                format!("Capture current window position · {slot_name}")
            }
        };

        let mut tabs: Vec<AnyElement> = Vec::new();
        let tab_specs: &[(&str, PickerSource)] = if is_windows_only {
            &[("Windows", PickerSource::Windows)]
        } else if is_zone {
            &[
                ("Installed", PickerSource::Installed),
                ("Running", PickerSource::Running),
                ("Browse…", PickerSource::Browse),
            ]
        } else {
            &[
                ("Installed", PickerSource::Installed),
                ("Running", PickerSource::Running),
                ("Windows", PickerSource::Windows),
                ("Browse…", PickerSource::Browse),
            ]
        };
        for &(label, source) in tab_specs {
            let button = Button::new(format!("picker-src-{label}"))
                .label(label)
                .selected(self.source == source)
                .toggled(self.source == source);
            let this = this.clone();
            tabs.push(
                button
                    .on_click(move |_, _, cx| {
                        this.update(cx, |p, cx| p.set_source(source, cx));
                    })
                    .into_any_element(),
            );
        }

        let rows = self.render_list_rows(this.clone(), cx);

        let launcher_value = self.launcher.read(cx).value().to_string();
        let launcher_error = is_zone
            && !launcher_value.trim().is_empty()
            && crate::core::engine_core::validate_script_path(&launcher_value).is_err();
        let can_assign = match &target {
            PickerTarget::Zone(_) => {
                !self.loading
                    && !launcher_error
                    && (!launcher_value.trim().is_empty() || self.selected.is_some())
            }
            PickerTarget::DockTarget(_) | PickerTarget::DockAnchorTarget(_) => {
                !self.loading
                    && (self.selected.is_some()
                        || self.selected_window.is_some()
                        || !self.override_path.read(cx).value().trim().is_empty()
                        || !self.override_exe.read(cx).value().trim().is_empty())
            }
            PickerTarget::DockLiveWindow(_) | PickerTarget::DockAnchorLiveWindow(_) => {
                !self.loading && self.selected_window.is_some()
            }
            PickerTarget::DockCaptureWindow(_) => {
                !self.loading
                    && self
                        .selected_window
                        .as_ref()
                        .is_some_and(|w| !w.is_minimized)
            }
        };
        let show_console = self.show_console;
        let this_assign = this.clone();
        let this_close = this.clone();
        let this_switch = this.clone();

        let mut panel: Vec<AnyElement> = vec![Label::new(header_title).into_any_element()];
        if is_zone {
            panel.push(Label::new("Launcher script (runs instead of the app)").into_any_element());
            panel.push(
                div()
                    .h_flex()
                    .gap_1()
                    .child(div().flex_1().child(Input::new(&self.launcher)))
                    .child(
                        Button::new("picker-pick-launcher")
                            .label("Select .bat/.cmd…")
                            .on_click({
                                let this = this.clone();
                                move |_, _, cx| {
                                    Self::browse(cx, BrowseTarget::Launcher, this.clone());
                                }
                            })
                            .into_any_element(),
                    )
                    .into_any_element(),
            );
            if launcher_error {
                panel.push(Label::new("Invalid launcher: must be .bat/.cmd").into_any_element());
            }
            panel.push(
                div()
                    .h_flex()
                    .gap_2()
                    .items_center()
                    .child(Label::new("Show console when running script"))
                    .child(
                        Switch::new("picker-console")
                            .with_size(UiSize::XSmall)
                            .accessibility_label("Show console when running script")
                            .checked(show_console)
                            .on_click(move |requested, _, cx| {
                                let requested = *requested;
                                this_switch.update(cx, |p, cx| {
                                    p.show_console = requested;
                                    cx.notify();
                                });
                            }),
                    )
                    .into_any_element(),
            );
            panel.push(
                Label::new("Optional EXE override (identify the window only)").into_any_element(),
            );
            panel.push(Input::new(&self.override_path).into_any_element());
            panel.push(Input::new(&self.override_exe).into_any_element());
            panel.push(Label::new("Label").into_any_element());
            panel.push(Input::new(&self.label).into_any_element());
        } else if !is_windows_only {
            panel.push(Label::new("Executable path").into_any_element());
            panel.push(Input::new(&self.override_path).into_any_element());
        }
        panel.push(div().h_flex().gap_1().children(tabs).into_any_element());
        panel.push(Input::new(&self.query).into_any_element());
        if let Some(err) = &self.browse_error {
            panel.push(Label::new(err.clone()).into_any_element());
        }
        panel.extend(rows);
        let selected_mismatches_target = matches!(&target, PickerTarget::DockLiveWindow(_))
            && self
                .selected_window
                .as_ref()
                .is_some_and(|w| !w.matches_slot_target);
        if selected_mismatches_target {
            panel.push(
                Label::new(
                    "Selected window does not match this slot's target. \"Update Target & Apply\" will update the target, apply, and attach it.",
                )
                .into_any_element(),
            );
        }
        let selected_minimized_capture = matches!(&target, PickerTarget::DockCaptureWindow(_))
            && self
                .selected_window
                .as_ref()
                .is_some_and(|w| w.is_minimized);
        if selected_minimized_capture {
            panel.push(
                Label::new("Minimized windows cannot be captured — restore the window first.")
                    .into_any_element(),
            );
        }
        let confirm_label = match &target {
            PickerTarget::Zone(_) => "Assign to zone",
            PickerTarget::DockTarget(_) => "Set dock target",
            PickerTarget::DockLiveWindow(_) => {
                if selected_mismatches_target {
                    "Update Target & Apply"
                } else {
                    "Attach window"
                }
            }
            PickerTarget::DockAnchorTarget(_) => "Set anchor target",
            PickerTarget::DockAnchorLiveWindow(_) => "Use window for anchor",
            PickerTarget::DockCaptureWindow(_) => "Capture position",
        };
        let target_confirm = target.clone();
        panel.push(
            div()
                .h_flex()
                .gap_2()
                .justify_end()
                .child(
                    Button::new("picker-cancel")
                        .label("Cancel")
                        .on_click(move |_, _, cx| {
                            this_close.update(cx, |p, cx| p.close(cx));
                        })
                        .into_any_element(),
                )
                .child(
                    Button::new("picker-assign")
                        .primary()
                        .label(confirm_label)
                        .disabled(!can_assign)
                        .on_click(move |_, _, cx| match &target_confirm {
                            PickerTarget::Zone(zone_id) => {
                                let (launcher, label, exe, path, console) = {
                                    let p = this_assign.read(cx);
                                    (
                                        p.launcher.read(cx).value().to_string(),
                                        p.label.read(cx).value().to_string(),
                                        p.override_exe.read(cx).value().to_string(),
                                        p.override_path.read(cx).value().to_string(),
                                        p.show_console,
                                    )
                                };
                                let spec = AssignDto {
                                    label: if label.trim().is_empty() {
                                        exe.clone()
                                    } else {
                                        label
                                    },
                                    exe,
                                    path,
                                    launcher_path: launcher.trim().to_string(),
                                    launcher_show_console: console,
                                };
                                let close_target = this_assign.clone();
                                crate::gui::assign::assign_app_guarded_with(
                                    cx,
                                    *zone_id,
                                    spec,
                                    move |app| {
                                        close_target.update(app, |p, cx| p.close(cx));
                                    },
                                );
                            }
                            PickerTarget::DockTarget(slot_id) => {
                                let (selected_win, path, exe, expected_draft_rev) = {
                                    let p = this_assign.read(cx);
                                    let rev = p
                                        .app_store
                                        .read(cx)
                                        .snapshot
                                        .as_ref()
                                        .map(|s| s.draft_rev);
                                    (
                                        p.selected_window.clone(),
                                        p.override_path.read(cx).value().trim().to_string(),
                                        p.override_exe.read(cx).value().trim().to_string(),
                                        rev,
                                    )
                                };
                                let target_patch = if let Some(w) = selected_win {
                                    DockTargetPatchDto {
                                        exe_path: Some(w.exe_path),
                                        class_name: if w.identity.class_name.trim().is_empty() {
                                            None
                                        } else {
                                            Some(Some(w.identity.class_name))
                                        },
                                        ..Default::default()
                                    }
                                } else {
                                    let resolved = if !path.is_empty() { path } else { exe };
                                    DockTargetPatchDto {
                                        exe_path: Some(resolved),
                                        ..Default::default()
                                    }
                                };
                                let close_target = this_assign.clone();
                                crate::gui::commands::run_command_capture(
                                    cx,
                                    CommandPayload::DockSlotPatch {
                                        id: slot_id.clone(),
                                        expected_draft_rev,
                                        patch: Box::new(DockSlotPatchDto {
                                            target: Some(target_patch),
                                            ..Default::default()
                                        }),
                                    },
                                    move |app, res| {
                                        if let Err(e) = res {
                                            crate::gui::commands::push_error(
                                                app,
                                                &format!("dock target update failed: {e}"),
                                            );
                                        } else {
                                            close_target.update(app, |p, cx| p.close(cx));
                                        }
                                    },
                                );
                            }
                            PickerTarget::DockLiveWindow(slot_id) => {
                                let Some(win) = this_assign.read(cx).selected_window.clone() else {
                                    return;
                                };
                                dispatch_dock_live_window_action(
                                    this_assign.clone(),
                                    slot_id.clone(),
                                    win,
                                    cx,
                                );
                            }
                            PickerTarget::DockAnchorTarget(anchor_id) => {
                                let (selected_win, path, exe, current_anchor, draft_rev) = {
                                    let p = this_assign.read(cx);
                                    let snap = p.app_store.read(cx).snapshot.clone();
                                    let rev = snap.as_ref().map(|s| s.draft_rev);
                                    let anchor = snap.as_ref().and_then(|s| {
                                        s.draft
                                            .dock
                                            .app_anchors
                                            .iter()
                                            .find(|a| a.id == *anchor_id)
                                            .cloned()
                                    });
                                    (
                                        p.selected_window.clone(),
                                        p.override_path.read(cx).value().trim().to_string(),
                                        p.override_exe.read(cx).value().trim().to_string(),
                                        anchor,
                                        rev,
                                    )
                                };
                                let Some(mut anchor) = current_anchor else {
                                    crate::gui::commands::push_error(
                                        cx,
                                        "Anchor no longer exists in draft.",
                                    );
                                    return;
                                };
                                if let Some(w) = selected_win {
                                    anchor.matcher.exe_path = w.exe_path;
                                    if !w.identity.class_name.trim().is_empty() {
                                        anchor.matcher.class_name = Some(w.identity.class_name);
                                    }
                                } else {
                                    anchor.matcher.exe_path =
                                        if !path.is_empty() { path } else { exe };
                                }
                                let close_target = this_assign.clone();
                                crate::gui::commands::run_command_capture(
                                    cx,
                                    CommandPayload::DockAnchorUpdate {
                                        anchor: Box::new(anchor),
                                        expected_draft_rev: draft_rev,
                                    },
                                    move |app, res| {
                                        if let Err(e) = res {
                                            crate::gui::commands::push_error(
                                                app,
                                                &format!("anchor target update failed: {e}"),
                                            );
                                        } else {
                                            close_target.update(app, |p, cx| p.close(cx));
                                        }
                                    },
                                );
                            }
                            PickerTarget::DockAnchorLiveWindow(anchor_id) => {
                                let (win, current_anchor, draft_rev) = {
                                    let p = this_assign.read(cx);
                                    let snap = p.app_store.read(cx).snapshot.clone();
                                    let rev = snap.as_ref().map(|s| s.draft_rev);
                                    let anchor = snap.as_ref().and_then(|s| {
                                        s.draft
                                            .dock
                                            .app_anchors
                                            .iter()
                                            .find(|a| a.id == *anchor_id)
                                            .cloned()
                                    });
                                    (p.selected_window.clone(), anchor, rev)
                                };
                                let (Some(win), Some(mut anchor)) = (win, current_anchor) else {
                                    return;
                                };
                                anchor.matcher.exe_path = win.exe_path;
                                anchor.matcher.class_name =
                                    (!win.identity.class_name.trim().is_empty())
                                        .then_some(win.identity.class_name);
                                anchor.matcher.title_contains = None;
                                let close_target = this_assign.clone();
                                crate::gui::commands::run_command_capture(
                                    cx,
                                    CommandPayload::DockAnchorUpdate {
                                        anchor: Box::new(anchor),
                                        expected_draft_rev: draft_rev,
                                    },
                                    move |app, res| {
                                        if let Err(e) = res {
                                            crate::gui::commands::push_error(
                                                app,
                                                &format!("anchor live window update failed: {e}"),
                                            );
                                        } else {
                                            close_target.update(app, |p, cx| p.close(cx));
                                        }
                                    },
                                );
                            }
                            PickerTarget::DockCaptureWindow(slot_id) => {
                                let (win, draft_rev) = {
                                    let p = this_assign.read(cx);
                                    let rev = p
                                        .app_store
                                        .read(cx)
                                        .snapshot
                                        .as_ref()
                                        .map(|s| s.draft_rev);
                                    (p.selected_window.clone(), rev)
                                };
                                let Some(win) = win else {
                                    return;
                                };
                                if win.is_minimized {
                                    crate::gui::commands::push_error(
                                        cx,
                                        "Minimized windows cannot be captured — restore the window first.",
                                    );
                                    return;
                                }
                                let close_target = this_assign.clone();
                                crate::gui::commands::run_command_capture(
                                    cx,
                                    CommandPayload::DockCaptureCurrentPosition {
                                        slot_id: slot_id.clone(),
                                        expected_draft_rev: draft_rev,
                                        identity: win.identity,
                                    },
                                    move |app, res| {
                                        if let Err(e) = res {
                                            crate::gui::commands::push_error(
                                                app,
                                                &format!("capture position failed: {e}"),
                                            );
                                        } else {
                                            crate::gui::commands::push_info(
                                                app,
                                                "Captured window position.",
                                            );
                                            close_target.update(app, |p, cx| p.close(cx));
                                        }
                                    },
                                );
                            }
                        })
                        .into_any_element(),
                )
                .into_any_element(),
        );

        // Footer pinning (Task F9): root capped at 90% viewport minus
        // card padding; the list flexes/shrinks inside so Assign stays
        // on-card at minimum window heights.
        let cap_h = (f32::from(window.viewport_size().height) * 0.9 - 24.0).max(200.0);
        div()
            .v_flex()
            .gap_1()
            .p_3()
            .border_1()
            .border_color(cx.theme().border)
            .max_h(px(cap_h))
            .min_h_0()
            .children(panel)
            .into_any_element()
    }
}

/// Executes the Dock live-window picker confirmation:
/// - If the selected window matches the slot's configured target, attaches it directly.
/// - Otherwise ("Update Target & Apply"), patches the slot target to the selected window's
///   executable/class (clearing any stale title filter), applies the dock configuration, and
///   attaches the selected window.
pub(crate) fn dispatch_dock_live_window_action(
    picker: Entity<PickerState>,
    slot_id: String,
    win: DockWindowCandidateDto,
    cx: &mut App,
) {
    if win.matches_slot_target {
        crate::gui::commands::run_command_capture(
            cx,
            CommandPayload::DockAttachWindow {
                slot_id,
                identity: win.identity,
            },
            move |app, res| {
                if let Err(e) = res {
                    crate::gui::commands::push_error(app, &format!("attach window failed: {e}"));
                } else {
                    picker.update(app, |p, cx| p.close(cx));
                }
            },
        );
        return;
    }

    let target_patch = DockTargetPatchDto {
        exe_path: Some(win.exe_path.clone()),
        class_name: if win.identity.class_name.trim().is_empty() {
            Some(None)
        } else {
            Some(Some(win.identity.class_name.clone()))
        },
        title_contains: Some(None),
        ..Default::default()
    };
    let identity = win.identity;
    let slot_for_attach = slot_id.clone();
    crate::gui::commands::run_command_capture(
        cx,
        CommandPayload::DockSlotPatch {
            id: slot_id,
            expected_draft_rev: None,
            patch: Box::new(DockSlotPatchDto {
                target: Some(target_patch),
                ..Default::default()
            }),
        },
        move |app, res| {
            if let Err(e) = res {
                crate::gui::commands::push_error(app, &format!("dock target update failed: {e}"));
                return;
            }
            let picker_apply = picker.clone();
            let slot_attach = slot_for_attach.clone();
            let ident_attach = identity.clone();
            crate::gui::commands::run_command_capture(
                app,
                CommandPayload::DockApply,
                move |app, res| {
                    if let Err(e) = res {
                        crate::gui::commands::push_error(app, &format!("dock apply failed: {e}"));
                        return;
                    }
                    let picker_done = picker_apply.clone();
                    crate::gui::commands::run_command_capture(
                        app,
                        CommandPayload::DockAttachWindow {
                            slot_id: slot_attach.clone(),
                            identity: ident_attach.clone(),
                        },
                        move |app, res| {
                            if let Err(e) = res {
                                crate::gui::commands::push_error(
                                    app,
                                    &format!("attach window failed: {e}"),
                                );
                            } else {
                                picker_done.update(app, |p, cx| p.close(cx));
                            }
                        },
                    );
                },
            );
        },
    );
}

#[cfg(all(test, feature = "gui-test"))]
mod tests {
    use super::{PickerState, PickerStores};
    use crate::api::commands::CommandPayload;
    use crate::gui::services::AppServices;
    use crate::gui::state::{AppStore, ApplyResultsStore, CanvasStore, DialogService, EditorStore};
    use gpui_kit::AppContext;

    /// Task 2.2-B: constructing the picker must not dispatch an AppsList
    /// request; the first open (picker_zone None -> Some via `sync`) does.
    #[gpui_kit::test]
    fn picker_loads_installed_only_on_first_open(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let (picker, editor_store, mut cmd_requests_rx) = window.update(|window, app| {
            gpui_kit::init(app);
            let (cmd_requests_tx, cmd_requests_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
            let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
            let app_store = app.new(|_| AppStore::new());
            let editor_store = app.new(|_| EditorStore::new());
            let dialog_service = app.new(|_| DialogService::new());
            let canvas_store = app.new(|cx| CanvasStore::new(cx));
            let apply_results = app.new(|_| ApplyResultsStore::default());
            let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
            app.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let picker = app.new(|cx| {
                PickerState::new(
                    window,
                    cx,
                    PickerStores {
                        app_store,
                        editor_store: editor_store.clone(),
                    },
                )
            });
            (picker, editor_store, cmd_requests_rx)
        });
        window.run_until_parked();
        assert!(
            cmd_requests_rx.try_recv().is_err(),
            "construction must not dispatch AppsList"
        );

        window.update(|window, app| {
            editor_store.update(app, |e, cx| {
                e.picker_zone = Some(1);
                cx.notify();
            });
            picker.update(app, |p, cx| p.sync(window, cx));
        });
        window.run_until_parked();
        let req = cmd_requests_rx
            .try_recv()
            .expect("first open must dispatch the installed load");
        assert!(
            matches!(
                req.payload,
                CommandPayload::AppsList { ref source } if source == "installed"
            ),
            "expected AppsList(installed), got {:?}",
            req.payload
        );
    }

    pub(crate) fn entry(id: &str, label: &str) -> crate::api::dto::AppEntryDto {
        crate::api::dto::AppEntryDto {
            id: id.to_string(),
            label: label.to_string(),
            exe: format!("{label}.exe"),
            path: format!(r"C:\Apps\{label}.exe"),
        }
    }

    /// Task 2.3-E: load with no AppServices global lands in the error
    /// state (not a silent empty list) and keeps previously loaded apps.
    #[gpui_kit::test]
    fn picker_load_without_services_sets_error_and_keeps_apps(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        window.update(|window, app| {
            gpui_kit::init(app);
            let app_store = app.new(|_| AppStore::new());
            let editor_store = app.new(|_| EditorStore::new());
            let picker = app.new(|cx| {
                PickerState::new(
                    window,
                    cx,
                    PickerStores {
                        app_store,
                        editor_store,
                    },
                )
            });
            picker.update(app, |p, cx| {
                p.apps = vec![entry("1", "Chrome")];
                p.apps_rev = 1;
                p.load(cx);
                assert!(
                    p.load_error.is_some(),
                    "missing services must surface an error state"
                );
                assert_eq!(p.apps.len(), 1, "previous apps must be retained");
                assert!(!p.loading);
            });
        });
    }

    /// Audit Finding 4 regression: selecting a non-matching live window in the
    /// `DockLiveWindow` picker must chain `DockSlotPatch` -> `DockApply` -> `DockAttachWindow`
    /// ("Update Target & Apply") and close the picker on success.
    #[gpui_kit::test]
    fn picker_update_target_and_apply_chains_patch_apply_attach(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let (picker, editor_store, mut cmd_requests_rx) = window.update(|window, app| {
            gpui_kit::init(app);
            let (cmd_requests_tx, cmd_requests_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
            let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
            let app_store = app.new(|_| AppStore::new());
            let editor_store = app.new(|_| EditorStore::new());
            let dialog_service = app.new(|_| DialogService::new());
            let canvas_store = app.new(|cx| CanvasStore::new(cx));
            let apply_results = app.new(|_| ApplyResultsStore::default());
            let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
            app.set_global(AppServices {
                app_store: app_store.clone(),
                editor_store: editor_store.clone(),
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
                close_in_progress: false,
                exiting: false,
                last_window_bounds: None,
                settings_form: None,
                window_opening: false,
                open_generation: 0,
                open_task: None,
                open_waiters: Vec::new(),
            });
            let picker = app.new(|cx| {
                PickerState::new(
                    window,
                    cx,
                    PickerStores {
                        app_store: app_store.clone(),
                        editor_store: editor_store.clone(),
                    },
                )
            });
            editor_store.update(app, |ed, _| {
                ed.picker_target = Some(crate::gui::state::PickerTarget::DockLiveWindow(
                    "slot-1".to_string(),
                ));
            });
            let candidate = crate::api::dto::DockWindowCandidateDto {
                identity: crate::api::dto::WindowIdentityDto {
                    hwnd: 0x4242,
                    pid: 9001,
                    process_creation_time: 123456,
                    exe_path_normalized: r"c:\apps\newapp.exe".to_string(),
                    class_name: "NewAppClass".to_string(),
                },
                exe_path: r"C:\Apps\NewApp.exe".to_string(),
                title: "New App".to_string(),
                is_elevated: false,
                is_minimized: false,
                already_docked_slot_id: None,
                already_managed_anchor_id: None,
                matches_slot_target: false,
                matches_anchor_target: false,
            };
            super::dispatch_dock_live_window_action(
                picker.clone(),
                "slot-1".to_string(),
                candidate,
                app,
            );
            (picker, editor_store, cmd_requests_rx)
        });

        // Step 1: DockSlotPatch
        window.run_until_parked();
        let req1 = cmd_requests_rx
            .try_recv()
            .expect("expected DockSlotPatch command");
        match &req1.payload {
            CommandPayload::DockSlotPatch { id, patch, .. } => {
                assert_eq!(id, "slot-1");
                let target = patch.target.as_ref().expect("target patch must be set");
                assert_eq!(target.exe_path.as_deref(), Some(r"C:\Apps\NewApp.exe"));
                assert_eq!(
                    target.class_name.as_ref().and_then(|v| v.as_deref()),
                    Some("NewAppClass")
                );
                assert_eq!(target.title_contains, Some(None));
            }
            other => panic!("expected DockSlotPatch, got {other:?}"),
        }
        let _ = req1.reply.send(Ok(serde_json::json!({ "ok": true })));
        window.run_until_parked();

        // Step 2: DockApply
        let req2 = cmd_requests_rx
            .try_recv()
            .expect("expected DockApply command");
        assert!(
            matches!(req2.payload, CommandPayload::DockApply),
            "expected DockApply, got {:?}",
            req2.payload
        );
        let _ = req2.reply.send(Ok(serde_json::json!({ "ok": true })));
        window.run_until_parked();

        // Step 3: DockAttachWindow
        let req3 = cmd_requests_rx
            .try_recv()
            .expect("expected DockAttachWindow command");
        match &req3.payload {
            CommandPayload::DockAttachWindow { slot_id, identity } => {
                assert_eq!(slot_id, "slot-1");
                assert_eq!(identity.hwnd, 0x4242);
                assert_eq!(identity.pid, 9001);
            }
            other => panic!("expected DockAttachWindow, got {other:?}"),
        }
        let _ = req3.reply.send(Ok(serde_json::json!({ "ok": true })));
        window.run_until_parked();

        // Picker must close once all three steps succeed.
        let still_open = window.update(|_, app| {
            let _ = &picker;
            editor_store.read(app).picker_target.is_some()
        });
        assert!(
            !still_open,
            "picker must close after Update Target & Apply succeeds"
        );
    }
}
