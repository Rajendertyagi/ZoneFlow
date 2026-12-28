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
use crate::api::dto::{AppEntryDto, AssignDto};
use crate::gui::bridge::CommandRequest;
use crate::gui::services::AppServices;
use crate::gui::state::{AppStore, EditorStore};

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
    Browse,
}

impl PickerSource {
    fn wire(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Running => "running",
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
    pub show_console: bool,
    /// Zone the picker is open for (synced from `EditorStore.picker_zone`).
    pub zone_id: Option<i32>,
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
            show_console: true,
            zone_id: None,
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

    /// Detect the picker opening (picker_zone None → Some) and reseed.
    pub fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let requested = self.editor_store.read(cx).picker_zone;
        if requested == self.zone_id {
            return;
        }
        self.zone_id = requested;
        if requested.is_none() {
            return;
        }
        let snapshot = self.app_store.read(cx).snapshot.clone();
        if snapshot.is_none() {
            // Opening before the first snapshot lands: say so once (this
            // runs only on the closed→open transition) instead of
            // silently reseeding blank fields.
            crate::gui::commands::push_error(cx, "Still loading — not connected yet.");
        }
        let zone = snapshot
            .as_ref()
            .and_then(|s| s.zones.iter().find(|z| Some(z.id) == requested))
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
        self.selected = None;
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
            cx.notify();
        });
        self.zone_id = None;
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
        self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
        self.load(cx);
        cx.notify();
    }

    pub fn render(&self, this: Entity<PickerState>, window: &Window, cx: &App) -> AnyElement {
        let Some(zone_id) = self.zone_id else {
            return div().into_any_element();
        };
        let zone_label = self
            .app_store
            .read(cx)
            .snapshot
            .as_ref()
            .and_then(|s| s.zones.iter().find(|z| z.id == zone_id))
            .map(|z| z.label.clone())
            .unwrap_or_default();

        let mut tabs: Vec<AnyElement> = Vec::new();
        for (label, source) in [
            ("Installed", PickerSource::Installed),
            ("Running", PickerSource::Running),
            ("Browse…", PickerSource::Browse),
        ] {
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
        let launcher_error = !launcher_value.trim().is_empty()
            && crate::engine_core::validate_script_path(&launcher_value).is_err();
        let can_assign = !self.loading
            && !launcher_error
            && (!launcher_value.trim().is_empty() || self.selected.is_some());
        let show_console = self.show_console;
        let this_assign = this.clone();
        let this_close = this.clone();
        let this_switch = this.clone();

        let mut panel: Vec<AnyElement> = vec![
            Label::new(format!(
                "Assign an application · zone {zone_id} {zone_label}"
            ))
            .into_any_element(),
            Label::new("Launcher script (runs instead of the app)").into_any_element(),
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
        ];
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
        panel.push(div().h_flex().gap_1().children(tabs).into_any_element());
        panel.push(Input::new(&self.query).into_any_element());
        if let Some(err) = &self.browse_error {
            panel.push(Label::new(err.clone()).into_any_element());
        }
        panel.extend(rows);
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
                        .label("Assign to zone")
                        .disabled(!can_assign)
                        .on_click(move |_, _, cx| {
                            // Read the live values: the button closure may be
                            // one frame behind the inputs.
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
                                zone_id,
                                spec,
                                move |app| {
                                    close_target.update(app, |p, cx| p.close(cx));
                                },
                            );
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
                tokio::sync::mpsc::unbounded_channel::<crate::contracts::ui::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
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
}
