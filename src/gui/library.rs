//! Left-pane application library: installed/running app lists, search, and
//! drag sources for assigning onto canvas zones.
//!
//! Renders as a `Render` view; the row list is a native GPUI
//! `uniform_list` (fixed-height rows, retained scroll handle) so long
//! lists only lay out the visible subset per frame.

use gpui_kit::base::StyledExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::component::Sizable as _;
use gpui_kit::*;
use std::sync::Arc;
use tokio::sync::oneshot;

use crate::api::commands::CommandPayload;
use crate::api::dto::{AppEntryDto, AssignDto};
use crate::gui::bridge::CommandRequest;
use crate::gui::commands::push_error;
use crate::gui::services::AppServices;

/// Row height for app rows (logical px). Single source of truth: rows are
/// built at exactly this height, which is what `uniform_list` measures.
const APP_ROW_H: f32 = 34.0;

/// Assign mapping per entry kind (Task F9): custom `.bat`/`.cmd`
/// entries use launcher semantics mirroring the picker (script always
/// wins; exe/path empty — the engine attributes windows from the
/// script's job PID set, and Apply/Attach without launch reports
/// unresolved truthfully). Everything else (installed + custom
/// `.exe`/`.lnk`) is a direct exe assignment.
pub(crate) fn assign_spec_for_entry(entry: &AppEntryDto) -> AssignDto {
    let is_custom_script = entry.id.starts_with("custom:")
        && std::path::Path::new(&entry.path)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("bat") || e.eq_ignore_ascii_case("cmd"));
    if is_custom_script {
        AssignDto {
            label: entry.label.clone(),
            exe: String::new(),
            path: String::new(),
            launcher_path: entry.path.clone(),
            launcher_show_console: true,
        }
    } else {
        AssignDto {
            label: entry.label.clone(),
            exe: entry.exe.clone(),
            path: entry.path.clone(),
            launcher_path: String::new(),
            launcher_show_console: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppSource {
    Installed,
    Running,
}

impl AppSource {
    fn wire(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Running => "running",
        }
    }
}

/// Ghost rendered under the pointer while dragging an app.
pub struct DragGhostView {
    label: String,
}

impl Render for DragGhostView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .border_1()
            .border_color(cx.theme().border)
            .child(Label::new(self.label.clone()))
    }
}

pub struct LibraryState {
    pub source: AppSource,
    pub apps: Vec<AppEntryDto>,
    /// Bumped whenever `apps` is replaced/cleared; part of the filter
    /// cache key so a stale filtered list is never served.
    pub(crate) apps_rev: u64,
    /// Cached filtered view of `apps` for `(query, apps_rev)`; recomputed
    /// only when the key changes, never cloned per render.
    visible: Arc<Vec<AppEntryDto>>,
    visible_key: Option<(String, u64)>,
    pub loading: bool,
    /// Last load failure (send/reply/parse/missing services). Shown in-view
    /// with a Retry button; previously loaded apps stay visible alongside.
    pub load_error: Option<String>,
    /// Retained scroll state for the uniform list (never per-render).
    scroll_handle: UniformListScrollHandle,
    pub query: Entity<InputState>,
}

impl LibraryState {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = cx.new(|cx| InputState::new(window, cx).placeholder("Search applications…"));
        cx.subscribe(&query, |_this, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        })
        .detach();
        let mut this = Self {
            source: AppSource::Installed,
            apps: Vec::new(),
            apps_rev: 0,
            visible: Arc::new(Vec::new()),
            visible_key: None,
            loading: false,
            load_error: None,
            scroll_handle: UniformListScrollHandle::new(),
            query,
        };
        this.load(cx);
        this
    }

    pub fn set_source(&mut self, source: AppSource, cx: &mut Context<Self>) {
        if self.source == source {
            return;
        }
        self.source = source;
        self.apps.clear();
        self.apps_rev += 1;
        self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
        self.load(cx);
        cx.notify();
    }

    pub(crate) fn load(&mut self, cx: &mut Context<Self>) {
        let Some(tx) = cx
            .try_global::<AppServices>()
            .map(|s| s.cmd_requests_tx.clone())
        else {
            self.load_error = Some("application list service unavailable".to_string());
            cx.notify();
            return;
        };
        let source = self.source.wire().to_string();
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

    /// Filtered apps for the current query, cached by `(query, apps_rev)`:
    /// recomputed only when either changes; renders clone the `Arc`, never
    /// the whole list.
    fn filtered(&mut self, cx: &App) -> Arc<Vec<AppEntryDto>> {
        let q = self.query.read(cx).value().trim().to_lowercase();
        let key = (q.clone(), self.apps_rev);
        if self.visible_key.as_ref() == Some(&key) {
            return self.visible.clone();
        }
        let filtered: Vec<AppEntryDto> = self
            .apps
            .iter()
            .filter(|app| {
                q.is_empty()
                    || app.label.to_lowercase().contains(&q)
                    || app.exe.to_lowercase().contains(&q)
                    || app.path.to_lowercase().contains(&q)
            })
            .cloned()
            .collect();
        self.visible = Arc::new(filtered);
        self.visible_key = Some(key);
        self.visible.clone()
    }

    fn app_row(&self, app: &AppEntryDto, this: &Entity<LibraryState>, cx: &App) -> AnyElement {
        let drag_app = app.clone();
        let label = app.label.clone();
        let exe = app.exe.clone();
        let entry_click = app.clone();
        let is_custom = app.id.starts_with("custom:");
        let remove_path = app.path.clone();
        let this_remove = this.clone();

        let mut row = div()
            .id(ElementId::Name(format!("lib-app-{}", app.id).into()))
            .debug_selector(move || format!("library-row-{}", app.id))
            .w_full()
            .h(px(APP_ROW_H))
            .h_flex()
            .items_center()
            .gap_2()
            .px_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(Label::new(label).truncate()),
            )
            .child(
                div()
                    .debug_selector(move || format!("library-exe-{}", app.id))
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(
                        Label::new(exe)
                            .truncate()
                            .text_color(cx.theme().muted_foreground),
                    ),
            );
        if is_custom {
            // Remove affordance (Task F9): custom entries only; removal
            // is library-only (no confirm — reversible by re-adding).
            row = row.child(
                div().flex_none().child(
                    Button::new(format!("library-remove-custom-{remove_path}"))
                        .label("×")
                        .ghost()
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            let path = remove_path.clone();
                            let this = this_remove.clone();
                            crate::gui::commands::run_command_capture(
                                cx,
                                CommandPayload::CustomAppRemove { path },
                                move |app, result| match result {
                                    Ok(_) => {
                                        this.update(app, |l, cx| l.load(cx));
                                    }
                                    Err(e) => push_error(app, &e.to_string()),
                                },
                            );
                        }),
                ),
            );
        }
        row.on_drag(drag_app, |value, _offset, _window, cx| {
            cx.new(|_| DragGhostView {
                label: value.label.clone(),
            })
        })
        .on_click(move |_, _, cx| {
            let spec = assign_spec_for_entry(&entry_click);
            match cx
                .try_global::<AppServices>()
                .and_then(|s| s.canvas_store.read(cx).selected_zone)
            {
                Some(zone_id) => crate::gui::assign::assign_app_guarded(cx, zone_id, spec),
                None => push_error(cx, "Select a zone on the canvas first"),
            }
        })
        .into_any_element()
    }

    fn rows_for(
        &self,
        range: std::ops::Range<usize>,
        this: &Entity<LibraryState>,
        cx: &App,
    ) -> Vec<AnyElement> {
        self.visible
            .get(range)
            .unwrap_or(&[])
            .iter()
            .map(|app| self.app_row(app, this, cx))
            .collect()
    }
}

impl Render for LibraryState {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let visible = self.filtered(cx);
        let count = visible.len();
        let this = cx.entity();

        // Native uniform_list: bounded-height container with hidden
        // overflow (upstream contract), retained scroll handle, stable id.
        let list_this = this.clone();
        let scroll_handle = self.scroll_handle.clone();
        let body = div()
            .debug_selector(|| "library-body".to_string())
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_y_hidden()
            .pr_4()
            .child(
                uniform_list("library-apps", count, move |range, _window, cx| {
                    list_this.read(cx).rows_for(range, &list_this, cx)
                })
                .track_scroll(&scroll_handle)
                .h_full(),
            )
            .child(
                gpui_kit::component::scroll::Scrollbar::vertical(&scroll_handle)
                    .mode(gpui_kit::component::scroll::ScrollbarMode::Scrolling),
            )
            .into_any_element();

        // Unified header row: "Library" semibold left, small bordered
        // Add-exe button pinned right (matches Home's Profiles header).
        let add_button = Button::new("library-add-custom")
            .label("＋ Add exe")
            .small()
            .on_click(|_, _, cx| {
                if let Some(s) = cx.try_global::<AppServices>() {
                    let editor_store = s.editor_store.clone();
                    editor_store.update(cx, |e, cx| {
                        e.custom_app_open = true;
                        cx.notify();
                    });
                }
            })
            .into_any_element();
        let header_row = div()
            .h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .child(Label::new("Library").text_lg().font_semibold())
            .child(add_button)
            .into_any_element();

        // Source switcher: segmented Installed | Running tabs
        // (selected_index from the current source; clicks switch the
        // source exactly as the former loose buttons did).
        let source_index = match self.source {
            AppSource::Installed => 0,
            AppSource::Running => 1,
        };
        let switcher_this = this.clone();
        let source_switcher = TabBar::new("library-source")
            .segmented()
            .small()
            .w_full()
            .selected_index(source_index)
            .on_click(move |ix, _window, cx| {
                let source = [AppSource::Installed, AppSource::Running][*ix];
                switcher_this.update(cx, |l, cx| l.set_source(source, cx));
            })
            .children([
                Tab::new()
                    .label("Installed")
                    .flex_1()
                    .debug_selector(|| "library-source-installed".to_string()),
                Tab::new()
                    .label("Running")
                    .flex_1()
                    .debug_selector(|| "library-source-running".to_string()),
            ])
            .into_any_element();

        let mut children: Vec<AnyElement> = vec![
            header_row,
            source_switcher,
            Input::new(&self.query).into_any_element(),
        ];
        if self.loading {
            children.push(Label::new("Loading…").into_any_element());
        } else {
            if let Some(error) = &self.load_error {
                let this_retry = this.clone();
                children.push(
                    div()
                        .h_flex()
                        .gap_2()
                        .items_center()
                        .child(Label::new(format!("Couldn't load applications: {error}")))
                        .child(Button::new("library-retry").label("Retry").on_click(
                            move |_, _, cx| {
                                this_retry.update(cx, |l, cx| l.load(cx));
                            },
                        ))
                        .into_any_element(),
                );
            }
            if count == 0 {
                if self.load_error.is_none() {
                    children.push(
                        div()
                            .debug_selector(|| "library-empty".to_string())
                            .child(Label::new("No applications found."))
                            .into_any_element(),
                    );
                }
            } else {
                children.push(body);
            }
        }

        div()
            .debug_selector(|| "library-root".to_string())
            .v_flex()
            .gap_2()
            .p_2()
            .flex_1()
            .min_h_0()
            .children(children)
    }
}

#[cfg(all(test, feature = "gui-test"))]
mod tests {
    // Explicit imports only: `use super::*` would glob gpui-kit's `test`
    // macro over the builtin and recurse (see gui/mod.rs gui_tests).
    use super::{AppSource, LibraryState};
    use crate::api::dto::AppEntryDto;
    use crate::gui::services::AppServices;
    use crate::gui::state::{AppStore, ApplyResultsStore, CanvasStore, DialogService, EditorStore};
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::AppContext;

    fn entry(id: &str, label: &str) -> AppEntryDto {
        AppEntryDto {
            id: id.to_string(),
            label: label.to_string(),
            exe: format!("{label}.exe"),
            path: format!(r"C:\Apps\{label}.exe"),
        }
    }

    fn install_services(app: &mut gpui_kit::App, dead_channel: bool) {
        let (cmd_requests_tx, cmd_requests_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
        let _ = dead_channel;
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
            close_in_progress: false,
            exiting: false,
            last_window_bounds: None,
            settings_form: None,
            window_opening: false,
            open_generation: 0,
            open_task: None,
            open_waiters: Vec::new(),
        });
        // These tests only exercise the dead-channel failure path.
        drop(cmd_requests_rx);
    }

    /// Task 2.3-C: the filtered list is cached by (query, apps_rev) —
    /// unchanged inputs reuse the same Arc; a query or apps change
    /// recomputes.
    #[gpui_kit::test]
    fn filter_cache_reuses_until_query_or_apps_change(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        window.update(|window, app| {
            gpui_kit::init(app);
            let state = app.new(|cx| LibraryState::new(window, cx));
            state.update(app, |s, cx| {
                s.apps = vec![
                    entry("1", "Chrome"),
                    entry("2", "Code"),
                    entry("3", "Calculator"),
                ];
                s.apps_rev = 1;
                s.load_error = None;
                let first = s.filtered(cx);
                let second = s.filtered(cx);
                assert!(
                    std::sync::Arc::ptr_eq(&first, &second),
                    "unchanged query+apps must reuse the cached Arc"
                );
                assert_eq!(first.len(), 3);

                s.query.update(cx, |i, cx| i.set_value("c", window, cx));
                let third = s.filtered(cx);
                assert!(
                    !std::sync::Arc::ptr_eq(&first, &third),
                    "a query change must recompute"
                );
                assert_eq!(third.len(), 3, "all three labels contain 'c'");

                s.query.update(cx, |i, cx| i.set_value("chr", window, cx));
                let fourth = s.filtered(cx);
                assert_eq!(fourth.len(), 1);
                assert_eq!(fourth[0].label, "Chrome");

                s.apps_rev = 2;
                let fifth = s.filtered(cx);
                assert!(
                    !std::sync::Arc::ptr_eq(&fourth, &fifth),
                    "an apps revision change must recompute"
                );
            });
        });
    }

    /// Task 2.3-E: with no AppServices global, construction's load lands
    /// in the error state instead of silently showing an empty list.
    #[gpui_kit::test]
    fn load_without_services_sets_error_state(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        window.update(|window, app| {
            gpui_kit::init(app);
            let state = app.new(|cx| LibraryState::new(window, cx));
            assert!(
                state.read(app).load_error.is_some(),
                "missing services must surface an error state"
            );
            assert!(!state.read(app).loading);
        });
    }

    /// Task 2.3-E: a failed refresh keeps previously loaded apps visible
    /// (stale-while-error) and records the error.
    #[gpui_kit::test]
    fn load_failure_keeps_previous_apps(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let state = window.update(|window, app| {
            gpui_kit::init(app);
            install_services(app, true);
            let state = app.new(|cx| LibraryState::new(window, cx));
            state.update(app, |s, cx| {
                s.apps = vec![entry("1", "Chrome")];
                s.apps_rev = 1;
                s.load(cx);
            });
            state
        });
        window.run_until_parked();
        window.update(|_, app| {
            let s = state.read(app);
            assert!(s.load_error.is_some(), "dead channel must set load_error");
            assert_eq!(s.apps.len(), 1, "previous apps must be retained");
            assert!(!s.loading);
        });
    }

    /// Task 2.3-A/G: a long list renders through the native uniform_list
    /// without panicking (layout of the visible subset only).
    #[gpui_kit::test]
    fn render_smoke_many_apps(cx: &mut gpui_kit::TestAppContext) {
        let (_state, window) = cx.add_window_view(|window, cx| {
            gpui_kit::init(cx);
            let mut s = LibraryState::new(window, cx);
            s.apps = (0..60)
                .map(|i| entry(&i.to_string(), &format!("App{i}")))
                .collect();
            s.apps_rev = 1;
            s.load_error = None;
            s
        });
        window.update(|window, cx| window.render_frame(cx));

        // F7: a long exe name truncates inside the row bounds.
        window.update(|_, app| {
            _state.update(app, |s, cx| {
                s.apps.insert(
                    0,
                    AppEntryDto {
                        id: "long".to_string(),
                        label: "LongApp".to_string(),
                        exe: "very-long-executable-name-that-overflows.exe".to_string(),
                        path: "C:\\Long\\very-long-executable-name-that-overflows.exe".to_string(),
                    },
                );
                s.apps_rev += 1;
                cx.notify();
            });
        });
        window.update(|window, cx| window.render_frame(cx));
        let row = window
            .debug_bounds("library-row-long")
            .expect("long-exe row renders");
        let exe = window
            .debug_bounds("library-exe-long")
            .expect("long-exe label renders");
        assert!(
            exe.origin.x + exe.size.width <= row.origin.x + row.size.width + gpui_kit::px(1.0),
            "exe label must truncate inside row bounds: exe {exe:?} row {row:?}"
        );
    }

    /// Segmented source switcher: clicking the Running tab switches
    /// the source; clicking Installed switches back.
    #[gpui_kit::test]
    fn source_switcher_segmented_switches_source(cx: &mut gpui_kit::TestAppContext) {
        let (state, window) = cx.add_window_view(|window, cx| {
            gpui_kit::init(cx);
            let mut s = LibraryState::new(window, cx);
            s.apps = vec![entry("1", "Chrome")];
            s.apps_rev = 1;
            s.load_error = None;
            s
        });
        window.update(|window, cx| window.render_frame(cx));
        // The segmented switcher stretches to the full sidebar width:
        // both tabs share it equally and the Running tab's right edge
        // aligns with the ＋ Add exe button pinned at the header's
        // right edge (same content column as the search input below).
        let installed = window
            .debug_bounds("library-source-installed")
            .expect("Installed tab must render");
        let running = window
            .debug_bounds("library-source-running")
            .expect("Running tab must render");
        let add_exe = window.update(|window, _app| window.find("library-add-custom").bounds());
        assert!(
            (f32::from(installed.size.width) - f32::from(running.size.width)).abs() < 2.0,
            "segmented tabs must share the width equally: installed {installed:?} running {running:?}"
        );
        let running_right = f32::from(running.origin.x + running.size.width);
        let add_right = f32::from(add_exe.origin.x + add_exe.size.width);
        assert!(
            (running_right - add_right).abs() < 4.0,
            "switcher must stretch to the sidebar width: running right {running_right} vs add-exe right {add_right}"
        );
        let click_tab = |window: &mut gpui_kit::VisualTestContext, selector: &'static str| {
            let b = window
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("{selector} tab must render"));
            window.simulate_click(
                gpui_kit::point(
                    b.origin.x + b.size.width / 2.0,
                    b.origin.y + b.size.height / 2.0,
                ),
                gpui_kit::Modifiers::default(),
            );
            window.run_until_parked();
        };
        assert_eq!(
            window.update(|_, app| state.read(app).source),
            AppSource::Installed,
            "source must start at Installed"
        );
        click_tab(window, "library-source-running");
        assert_eq!(
            window.update(|_, app| state.read(app).source),
            AppSource::Running,
            "Running tab must switch the source"
        );
        click_tab(window, "library-source-installed");
        assert_eq!(
            window.update(|_, app| state.read(app).source),
            AppSource::Installed,
            "Installed tab must switch back"
        );
    }
}
