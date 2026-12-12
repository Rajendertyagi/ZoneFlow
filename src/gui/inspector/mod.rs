//! Right-pane zone inspector: Process / Browser / Macro / Console tabs.
//!
//! Text fields are buffered `InputState`s that commit on Enter or focus loss;
//! selects and switches commit immediately (Svelte parity). App identity
//! (`exe`/`path`) is read-only here: only the guarded picker changes it.
//! Console shows the worker's log lines.

use gpui_kit::base::Selectable;
use gpui_kit::base::{Disableable, StyledExt};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Sizable, Size as UiSize};
use gpui_kit::InteractiveElement;
use gpui_kit::*;

use crate::api::commands::CommandPayload;
use crate::api::dto::ZoneDto;
use crate::config::{LaunchMode, TabBehavior};
use crate::gui::commands::{push_error, run_command, run_command_capture};
use crate::gui::state::{AppStore, EditorStore};
use crate::ui_core::workflow::merged_inspector_patch;

mod browser;
mod console;
mod macro_tab;
mod process;

use console::console_tab;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InspectorTab {
    Process,
    Browser,
    Macro,
    Console,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Field {
    Label,
    TitleMatch,
    Notes,
    Url,
    TriggerTitle,
    MacroText,
    KeyDelay,
    Gap,
    LauncherPath,
}

pub struct InspectorState {
    pub tab: InspectorTab,
    pub zone_id: Option<i32>,
    inputs: Vec<(Field, Entity<InputState>)>,
    /// Signature of the zone values the fields were last seeded from
    /// (Task 4.7): a snapshot change affecting the selected zone (undo,
    /// nudge, drag, external edit) reseeds instead of leaving stale text
    /// that the next commit would overwrite with. Only advances when no
    /// focused field was skipped (see `sync_from_selection`).
    signature: Option<String>,
    /// Field whose text must revert to the snapshot value on the next
    /// sync: set when a commit is rejected (validation or worker error),
    /// since a failed commit emits no broadcast to reseed from.
    pending_restore: Option<Field>,
    /// Retained scroll handle for the Console tab's log list (Task 4.7;
    /// Task 5.8 attaches the visible scrollbar to it).
    console_scroll: ScrollHandle,
    /// Invalid launcher text stays local, keyed by zone id, so switching
    /// zones and back does not lose it (never written to the zone).
    launcher_draft: Option<(i32, String)>,
    app_store: Entity<AppStore>,
    editor_store: Entity<EditorStore>,
}

/// Signature of the snapshot values the text fields seed from (Task
/// 4.7). Rect/geometry is deliberately excluded: no inspector text field
/// shows it (the header line renders from the snapshot directly), so a
/// nudge/drag alone must not reseed — and must not clobber typing.
fn zone_signature(zone: &ZoneDto) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        zone.id,
        zone.label,
        zone.title_match,
        zone.notes,
        zone.url,
        zone.trigger_title,
        zone.macro_text,
        zone.key_delay,
        zone.launcher_path,
        zone.gap
    )
}

/// The snapshot text for one field (launcher honors the local draft).
fn field_value(zone: &ZoneDto, field: Field, launcher_draft: &Option<(i32, String)>) -> String {
    match field {
        Field::Label => zone.label.clone(),
        Field::TitleMatch => zone.title_match.clone(),
        Field::Notes => zone.notes.clone(),
        Field::Url => zone.url.clone(),
        Field::TriggerTitle => zone.trigger_title.clone(),
        Field::MacroText => zone.macro_text.clone(),
        Field::KeyDelay => zone.key_delay.to_string(),
        Field::Gap => zone.gap.to_string(),
        Field::LauncherPath => match launcher_draft {
            Some((id, text)) if *id == zone.id => text.clone(),
            _ => zone.launcher_path.clone(),
        },
    }
}

impl InspectorState {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        app_store: Entity<AppStore>,
        editor_store: Entity<EditorStore>,
    ) -> Self {
        let mut inputs: Vec<(Field, Entity<InputState>)> = Vec::new();
        for (field, placeholder) in [
            (Field::Label, "Zone label"),
            (Field::TitleMatch, "Optional title substring"),
            (Field::Notes, "Non-executable notes"),
            (Field::Url, "https://…"),
            (Field::TriggerTitle, "Title that activates the macro"),
            (Field::MacroText, "^t"),
            (Field::KeyDelay, "Key delay (ms)"),
            (Field::Gap, "0"),
            (Field::LauncherPath, "C:\\Scripts\\launch.bat"),
        ] {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(placeholder.to_string()));
            cx.subscribe(&input, move |this, input, event, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    this.commit(field, input.read(cx).value().to_string(), cx);
                }
            })
            .detach();
            inputs.push((field, input));
        }
        Self {
            tab: InspectorTab::Process,
            zone_id: None,
            inputs,
            signature: None,
            pending_restore: None,
            console_scroll: ScrollHandle::new(),
            launcher_draft: None,
            app_store,
            editor_store,
        }
    }

    pub(crate) fn input(&self, field: Field) -> Option<&Entity<InputState>> {
        self.inputs
            .iter()
            .find(|(f, _)| *f == field)
            .map(|(_, input)| input)
    }

    /// Reseed the buffered fields when the selected zone's snapshot
    /// values change (Task 4.7). Called from the root render (needs a
    /// window for `set_value`).
    ///
    /// Semantics: a zone change reseeds everything. For the same zone,
    /// a signature change (undo/redo, keyboard nudge, drag commit,
    /// external/tray edit) reseeds every field except the focused one —
    /// in-progress typing is never clobbered. The stored signature only
    /// advances when nothing was skipped, so after blur the focused
    /// field reseeds on the next sync if it still diverges (a blur
    /// commit that succeeds makes the typed text authoritative anyway;
    /// a rejected one restores via `pending_restore`).
    pub fn sync_from_selection(
        &mut self,
        zone: Option<&ZoneDto>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(zone) = zone else {
            self.zone_id = None;
            self.signature = None;
            self.pending_restore = None;
            return;
        };
        // Rejected-commit restore: re-apply the last-good snapshot text
        // even when the signature is unchanged (a failed commit emits
        // no broadcast, so nothing else would reseed the field).
        if let Some(field) = self.pending_restore.take() {
            if self.zone_id == Some(zone.id) {
                if let Some(input) = self.input(field).cloned() {
                    let value = field_value(zone, field, &self.launcher_draft);
                    input.update(cx, |input, cx| input.set_value(value, window, cx));
                }
            }
        }
        let signature = zone_signature(zone);
        let zone_changed = self.zone_id != Some(zone.id);
        if !zone_changed && self.signature.as_deref() == Some(signature.as_str()) {
            return;
        }
        self.zone_id = Some(zone.id);
        let focused = window.focused(cx);
        let mut skipped_focused = false;
        let fields: Vec<Field> = self.inputs.iter().map(|(f, _)| *f).collect();
        for field in fields {
            let Some(input) = self.input(field).cloned() else {
                continue;
            };
            if !zone_changed && focused == Some(input.read(cx).focus_handle(cx)) {
                skipped_focused = true;
                continue;
            }
            let value = field_value(zone, field, &self.launcher_draft);
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        if !skipped_focused {
            self.signature = Some(signature);
        }
    }

    pub(crate) fn commit(&mut self, field: Field, value: String, cx: &mut Context<Self>) {
        let Some(zone_id) = self.zone_id else {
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
        let mut patch = zone.clone();
        match field {
            Field::Label => patch.label = value,
            Field::TitleMatch => patch.title_match = value,
            Field::Notes => patch.notes = value,
            Field::Url => patch.url = value,
            Field::TriggerTitle => patch.trigger_title = value,
            Field::MacroText => patch.macro_text = value,
            Field::KeyDelay => match value.trim().parse::<u32>() {
                Ok(v) => patch.key_delay = v,
                Err(_) => {
                    push_error(cx, "Key delay must be a whole number");
                    // Rejected text must not linger: restore last-good
                    // snapshot text on the next sync (Task 4.7).
                    self.pending_restore = Some(Field::KeyDelay);
                    return;
                }
            },
            Field::Gap => match value.trim().parse::<i32>() {
                Ok(v) if (0..=20).contains(&v) => patch.gap = v,
                _ => {
                    push_error(cx, "Gap must be a whole number between 0 and 20");
                    self.pending_restore = Some(Field::Gap);
                    return;
                }
            },
            Field::LauncherPath => {
                // Invalid launcher paths stay local: the last valid value
                // remains authoritative until the text validates.
                if !value.trim().is_empty()
                    && crate::engine_core::validate_script_path(&value).is_err()
                {
                    self.launcher_draft = Some((zone_id, value));
                    push_error(cx, "Invalid launcher path (.bat/.cmd required)");
                    return;
                }
                self.launcher_draft = None;
                patch.launcher_path = value;
            }
        }
        let merged = merged_inspector_patch(&zone, patch);
        if merged == zone {
            return;
        }
        // Capture the reply so a worker rejection restores the field to
        // its last-good snapshot text (Task 4.7) instead of leaving the
        // rejected text on screen; the error itself surfaces as before.
        let this = cx.entity();
        run_command_capture(
            cx,
            CommandPayload::ZoneUpdate {
                id: zone_id,
                zone: merged,
            },
            move |app, result| {
                if let Err(e) = result {
                    push_error(app, &format!("update zone failed: {e}"));
                    this.update(app, |i, _cx| i.pending_restore = Some(field));
                }
            },
        );
    }

    pub fn render(
        &self,
        zone: Option<&ZoneDto>,
        logs: &[crate::api::dto::LogLineDto],
        this: Entity<InspectorState>,
        cx: &App,
    ) -> AnyElement {
        // No selection (or pre-snapshot): no tab bar at all — Console
        // content directly (Task F7). The chosen tab stays preserved
        // in self.tab and returns on reselect.
        if zone.is_none() {
            return div()
                .v_flex()
                .gap_2()
                .p_2()
                .size_full()
                .child(console_tab(&self.console_scroll, logs))
                .into_any_element();
        }
        let has_zone = zone.is_some();
        let mut tabs: Vec<AnyElement> = Vec::new();
        for (id, label, tab) in [
            ("insp-tab-process", "Process", InspectorTab::Process),
            ("insp-tab-browser", "Browser", InspectorTab::Browser),
            ("insp-tab-macro", "Macro", InspectorTab::Macro),
            ("insp-tab-console", "Console", InspectorTab::Console),
        ] {
            let disabled = tab != InspectorTab::Console && !has_zone;
            let active = self.tab == tab && !disabled;
            let button = Button::new(id)
                .label(label)
                .disabled(disabled)
                .selected(active)
                .toggled(active);
            let this = this.clone();
            tabs.push(
                button
                    .on_click(move |_, _, cx| {
                        if disabled {
                            return;
                        }
                        this.update(cx, |i, cx| {
                            i.tab = tab;
                            cx.notify();
                        });
                    })
                    .into_any_element(),
            );
        }

        let content = match self.tab {
            InspectorTab::Process => self.process_tab(zone, cx),
            InspectorTab::Browser => self.browser_tab(zone),
            InspectorTab::Macro => self.macro_tab(zone),
            InspectorTab::Console => console_tab(&self.console_scroll, logs),
        };

        div()
            .v_flex()
            .gap_2()
            .p_2()
            .size_full()
            .child(div().h_flex().gap_1().children(tabs))
            .child(content)
            .into_any_element()
    }
}

pub(crate) fn label_row(text: &str) -> AnyElement {
    div()
        .id(ElementId::Name(format!("insp-field-{text}").into()))
        .child(Label::new(text.to_string()))
        .into_any_element()
}

pub(crate) fn readonly_row(label: &str, value: &str) -> AnyElement {
    div()
        .id(ElementId::Name(format!("insp-readonly-{label}").into()))
        .v_flex()
        .gap_1()
        .child(Label::new(label.to_string()))
        .child(Label::new(if value.is_empty() {
            "—".to_string()
        } else {
            value.to_string()
        }))
        .into_any_element()
}

pub(crate) fn switch_row(
    id: &'static str,
    label: &'static str,
    checked: bool,
    on_change: impl Fn(bool, &mut App) + 'static,
) -> AnyElement {
    let mut row = div()
        .h_flex()
        .gap_2()
        .items_center()
        .child(Label::new(label));
    row = row.child(
        Switch::new(id)
            .with_size(UiSize::XSmall)
            .accessibility_label(label)
            .checked(checked)
            .on_click(move |requested, _, cx| {
                on_change(*requested, cx);
            }),
    );
    row.into_any_element()
}

pub(crate) fn mode_row(
    id_prefix: &'static str,
    options: &[(&'static str, &'static str)],
    current: &'static str,
    on_pick: impl Fn(&'static str, &mut App) + 'static,
) -> AnyElement {
    let mut row: Vec<AnyElement> = Vec::new();
    let on_pick = std::rc::Rc::new(on_pick);
    for &(label, value) in options {
        let mut button = Button::new(format!("{id_prefix}-{value}")).label(label);
        if value == current {
            button = button.primary();
        }
        let on_pick = on_pick.clone();
        row.push(
            button
                .on_click(move |_, _, cx| on_pick(value, cx))
                .into_any_element(),
        );
    }
    div().h_flex().gap_1().children(row).into_any_element()
}

/// "Apply to all zones" (Process tab): read the Gap input and dispatch ONE
/// `ZoneGapSetAll` (one worker history entry). Unparseable/out-of-range
/// input is a no-op — no command is dispatched (mirrors the KeyDelay
/// reject); the worker clamp remains the backstop for crafted payloads.
pub(crate) fn apply_gap_to_all(gap_input: &Entity<InputState>, cx: &mut App) {
    let text = gap_input.read(cx).value().to_string();
    match text.trim().parse::<i32>() {
        Ok(v) if (0..=20).contains(&v) => {
            run_command(
                cx,
                CommandPayload::ZoneGapSetAll { gap: v },
                "apply gap to all zones",
            );
        }
        _ => push_error(cx, "Gap must be a whole number between 0 and 20"),
    }
}

/// Commit a full-zone patch from inside a non-entity callback by looking the
/// current zone up in the shared store.
fn commit_via_store(
    store: &Entity<AppStore>,
    zone_id: i32,
    cx: &mut App,
    mutate: impl FnOnce(&mut ZoneDto),
) {
    let Some(zone) = store
        .read(cx)
        .snapshot
        .as_ref()
        .and_then(|s| s.zones.iter().find(|z| z.id == zone_id))
        .cloned()
    else {
        push_error(cx, "Still loading — not connected yet.");
        return;
    };
    let mut patch = zone.clone();
    mutate(&mut patch);
    let merged = merged_inspector_patch(&zone, patch);
    if merged != zone {
        run_command(
            cx,
            CommandPayload::ZoneUpdate {
                id: zone_id,
                zone: merged,
            },
            "update zone",
        );
    }
}

#[cfg(all(test, feature = "gui-test"))]
mod tests {
    // Explicit imports only: `use super::*` would glob in `gpui_kit::*`,
    // whose `test` macro shadows the builtin (see gui/mod.rs gui_tests).
    use super::InspectorState;
    use crate::api::dto::ZoneDto;
    use crate::gui::state::{AppStore, EditorStore};
    use gpui_kit::AppContext;

    /// Missing buffered inputs (invariant break) must skip the field
    /// rows instead of panicking in the tab renderers.
    #[gpui_kit::test]
    fn tabs_skip_missing_inputs_without_panicking(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        window.update(|window, app| {
            gpui_kit::init(app);
            let app_store = app.new(|_| AppStore::new());
            let editor_store = app.new(|_| EditorStore::new());
            let inspector = app.new(|cx| InspectorState::new(window, cx, app_store, editor_store));
            inspector.update(app, |i, _cx| i.inputs.clear());
            let zone = ZoneDto::default();
            let state = inspector.read(app);
            let _ = state.browser_tab(Some(&zone));
            let _ = state.macro_tab(Some(&zone));
            let _ = state.process_tab(Some(&zone), app);
        });
    }

    /// Phase A: Gap field commits a per-zone gap (ZoneUpdate), rejects
    /// invalid/out-of-range text without dispatching, and "Apply to all
    /// zones" dispatches exactly one ZoneGapSetAll (the worker turns that
    /// into a single history entry — see the commands.rs single-undo test).
    #[gpui_kit::test]
    fn gap_edit_and_apply_to_all_dispatch(cx: &mut gpui_kit::TestAppContext) {
        let window = cx.add_empty_window();
        let recorded = window.update(|window, app| {
            gpui_kit::init(app);
            let (cmd_requests_tx, mut cmd_requests_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::gui::bridge::CommandRequest>();
            let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let pump_recorded = recorded.clone();
            app.spawn(async move |_cx| {
                while let Some(req) = cmd_requests_rx.recv().await {
                    pump_recorded
                        .lock()
                        .unwrap()
                        .push(format!("{:?}", req.payload));
                    let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                }
            })
            .detach();

            let zone = ZoneDto {
                id: 1,
                label: "Alpha".into(),
                gap: 4,
                ..Default::default()
            };
            let mut inner = crate::api::state::Inner::new(crate::config::default_config());
            inner.draft.active_mut().zones = vec![zone.clone().into()];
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
            let app_store = app.new(|_| AppStore::new());
            app_store.update(app, |s, _cx| s.snapshot = Some(snap));
            let editor_store = app.new(|_| EditorStore::new());
            let dialog_service = app.new(|_| crate::gui::state::DialogService::new());
            let canvas_store = app.new(|cx| crate::gui::state::CanvasStore::new(cx));
            let apply_results = app.new(|_| crate::gui::state::ApplyResultsStore::default());
            let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
            let (to_ui_tx, _to_ui_rx) =
                tokio::sync::mpsc::unbounded_channel::<crate::host::UiEvent>();
            let shutdown = crate::native_loop::ShutdownHandle::new(
                std::sync::Arc::new(crate::native_loop::NativeQueue::new()),
                crate::native_loop::SharedEvent::new_test(),
                std::sync::Arc::new(std::sync::OnceLock::<crate::native_loop::HwndSend>::new()),
                tokio::sync::watch::Sender::new(false),
            );
            app.set_global(crate::gui::services::AppServices {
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
            });
            let inspector = app.new(|cx| InspectorState::new(window, cx, app_store, editor_store));
            inspector.update(app, |i, cx| i.sync_from_selection(Some(&zone), window, cx));
            let gap_input = inspector
                .read(app)
                .input(super::Field::Gap)
                .expect("gap input")
                .clone();
            assert_eq!(gap_input.read(app).value().to_string(), "4");

            // Valid gap edit commits one ZoneUpdate carrying gap 12.
            gap_input.update(app, |i, cx| i.set_value("12", window, cx));
            inspector.update(app, |i, cx| {
                i.commit(super::Field::Gap, "12".to_string(), cx)
            });

            // Invalid gap text is rejected UI-side: no dispatch.
            inspector.update(app, |i, cx| {
                i.commit(super::Field::Gap, "abc".to_string(), cx)
            });
            inspector.update(app, |i, cx| {
                i.commit(super::Field::Gap, "99".to_string(), cx)
            });

            // Apply-to-all with a valid value dispatches ZoneGapSetAll;
            // with an out-of-range value it dispatches nothing.
            gap_input.update(app, |i, cx| i.set_value("7", window, cx));
            super::apply_gap_to_all(&gap_input, app);
            gap_input.update(app, |i, cx| i.set_value("99", window, cx));
            super::apply_gap_to_all(&gap_input, app);
            recorded
        });
        window.run_until_parked();
        let recorded = recorded.lock().unwrap();
        assert_eq!(
            recorded.len(),
            2,
            "only the valid ZoneUpdate and ZoneGapSetAll may dispatch: {recorded:?}"
        );
        assert!(
            recorded[0].contains("ZoneUpdate") && recorded[0].contains("gap: 12"),
            "gap edit must dispatch ZoneUpdate with gap 12: {}",
            recorded[0]
        );
        assert!(
            recorded[1].contains("ZoneGapSetAll") && recorded[1].contains("gap: 7"),
            "apply-to-all must dispatch ZoneGapSetAll gap 7: {}",
            recorded[1]
        );
    }
}
