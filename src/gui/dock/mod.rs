//! Docks view (`View::Dock`, WP-6): manages global `DockConfig`, per-slot
//! cards with Draft / Saved / Applied / live runtime badges, collapsible
//! Advanced settings covering all 19 `DockSlotConfig` and 6 `DockTargetSpec`
//! options, inline Ambiguous/CompetingSlots candidate resolution, and picker
//! integration for target selection and manual window attachment.

use std::collections::{BTreeMap, BTreeSet};

use gpui_kit::base::{Disableable, Selectable, StyledExt};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::component::Sizable as _;
use gpui_kit::*;

use crate::api::commands::CommandPayload;
use crate::api::dto::{
    DockSlotPatchDto, DockSlotRuntimeDto, DockSlotStatusDto, DockTargetPatchDto, StateSnapshot,
    WindowIdentityDto,
};
use crate::core::config::{DockSizeUnit, DockSlotConfig, LaunchMode};
use crate::core::dock::DockSide;
use crate::gui::commands::{push_error, push_info, run_command, run_command_capture};
use crate::gui::picker::PickerState;
use crate::gui::state::{EditorStore, PickerTarget};
use crate::gui::widgets::section;

mod advanced;
mod slot_cards;

#[cfg(all(test, feature = "gui-test"))]
mod tests;

/// Buffered text inputs for one dock slot's editable string fields so typing
/// never dispatches on every keystroke and never loses cursor state on refresh.
pub(crate) struct SlotInputs {
    pub(crate) name: Entity<InputState>,
    pub(crate) exe_path: Entity<InputState>,
    pub(crate) launch_args: Entity<InputState>,
    pub(crate) working_dir: Entity<InputState>,
    pub(crate) title_contains: Entity<InputState>,
    pub(crate) class_name: Entity<InputState>,
    pub(crate) signature: String,
}

/// View-local UI state for `View::Dock`: scroll handle, expanded Advanced
/// drawers, and per-slot text input entities. All authoritative state lives
/// in `AppStore::snapshot`.
pub struct DockViewState {
    pub(crate) scroll: ScrollHandle,
    pub(crate) expanded_advanced: BTreeSet<String>,
    pub(crate) slot_inputs: BTreeMap<String, SlotInputs>,
}

impl Default for DockViewState {
    fn default() -> Self {
        Self::new()
    }
}

impl DockViewState {
    pub fn new() -> Self {
        Self {
            scroll: ScrollHandle::new(),
            expanded_advanced: BTreeSet::new(),
            slot_inputs: BTreeMap::new(),
        }
    }

    pub(crate) fn toggle_advanced(&mut self, slot_id: &str, cx: &mut Context<Self>) {
        if !self.expanded_advanced.remove(slot_id) {
            self.expanded_advanced.insert(slot_id.to_string());
        }
        cx.notify();
    }

    /// Keep per-slot `InputState` entities synchronized with `snapshot.draft.dock.slots`.
    /// Reseeds a slot only when its snapshot text signature changes, preserving
    /// in-progress edits across unrelated runtime updates.
    pub fn sync(
        &mut self,
        snapshot: Option<&StateSnapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(snap) = snapshot else {
            return;
        };
        let active_ids: BTreeSet<String> =
            snap.draft.dock.slots.iter().map(|s| s.id.clone()).collect();
        self.slot_inputs.retain(|id, _| active_ids.contains(id));
        self.expanded_advanced.retain(|id| active_ids.contains(id));

        for slot in &snap.draft.dock.slots {
            let sig = slot_text_signature(slot);
            if let Some(existing) = self.slot_inputs.get_mut(&slot.id) {
                if existing.signature != sig {
                    existing.signature = sig;
                    let name = slot.name.clone();
                    let exe = slot.target.exe_path.clone();
                    let args = slot.target.launch_args.join(" ");
                    let wd = slot.target.working_dir.clone().unwrap_or_default();
                    let title = slot.target.title_contains.clone().unwrap_or_default();
                    let cls = slot.target.class_name.clone().unwrap_or_default();
                    existing
                        .name
                        .update(cx, |i, cx| i.set_value(name, window, cx));
                    existing
                        .exe_path
                        .update(cx, |i, cx| i.set_value(exe, window, cx));
                    existing
                        .launch_args
                        .update(cx, |i, cx| i.set_value(args, window, cx));
                    existing
                        .working_dir
                        .update(cx, |i, cx| i.set_value(wd, window, cx));
                    existing
                        .title_contains
                        .update(cx, |i, cx| i.set_value(title, window, cx));
                    existing
                        .class_name
                        .update(cx, |i, cx| i.set_value(cls, window, cx));
                }
            } else {
                let name = make_slot_input(window, cx, "Slot name", &slot.name);
                let exe_path =
                    make_slot_input(window, cx, "C:\\Path\\To\\App.exe", &slot.target.exe_path);
                let launch_args = make_slot_input(
                    window,
                    cx,
                    "Optional arguments (space-separated)",
                    &slot.target.launch_args.join(" "),
                );
                let working_dir = make_slot_input(
                    window,
                    cx,
                    "Optional working directory",
                    slot.target.working_dir.as_deref().unwrap_or(""),
                );
                let title_contains = make_slot_input(
                    window,
                    cx,
                    "Optional title substring",
                    slot.target.title_contains.as_deref().unwrap_or(""),
                );
                let class_name = make_slot_input(
                    window,
                    cx,
                    "Optional Win32 class name",
                    slot.target.class_name.as_deref().unwrap_or(""),
                );
                self.slot_inputs.insert(
                    slot.id.clone(),
                    SlotInputs {
                        name,
                        exe_path,
                        launch_args,
                        working_dir,
                        title_contains,
                        class_name,
                        signature: sig,
                    },
                );
            }
        }
    }

    pub fn render_view(
        &self,
        this: Entity<Self>,
        snapshot: Option<&StateSnapshot>,
        picker: Entity<PickerState>,
        editor_store: Entity<EditorStore>,
        cx: &App,
    ) -> AnyElement {
        let Some(snap) = snapshot else {
            return div()
                .size_full()
                .p_4()
                .child(Label::new("Loading dock state…").text_color(cx.theme().muted_foreground))
                .into_any_element();
        };

        let dock_cfg = &snap.draft.dock;
        let dock_rt = &snap.dock;
        let draft_rev = snap.draft_rev;

        let mut content: Vec<AnyElement> = Vec::new();
        content.push(self.render_global_section(snap, cx));

        // Slot cards header + Add button
        let can_add = dock_cfg.slots.len() < crate::core::config::MAX_DOCK_SLOTS;
        let add_btn = Button::new("dock-add-slot")
            .label("+ Add Dock Slot")
            .primary()
            .disabled(!can_add)
            .on_click(move |_, _, cx| {
                let slot = DockSlotConfig::default();
                run_command(
                    cx,
                    CommandPayload::DockSlotCreate {
                        slot: Box::new(slot),
                    },
                    "create dock slot",
                );
            });

        let header_row = div()
            .h_flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                Label::new(format!(
                    "Dock Slots ({} / {})",
                    dock_cfg.slots.len(),
                    crate::core::config::MAX_DOCK_SLOTS
                ))
                .font_semibold(),
            )
            .child(add_btn)
            .into_any_element();
        content.push(header_row);

        if dock_cfg.slots.is_empty() {
            content.push(
                div()
                    .p_4()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .child(
                        Label::new(
                            "No dock slots configured yet. Add a slot to pin an app to a screen edge.",
                        )
                        .text_color(cx.theme().muted_foreground),
                    )
                    .into_any_element(),
            );
        } else {
            let rt_map: BTreeMap<&str, &DockSlotRuntimeDto> = dock_rt
                .slots
                .iter()
                .map(|r| (r.slot_id.as_str(), r))
                .collect();
            let all_ids: Vec<String> = dock_cfg.slots.iter().map(|s| s.id.clone()).collect();
            for (idx, slot) in dock_cfg.slots.iter().enumerate() {
                let rt = rt_map.get(slot.id.as_str()).copied();
                let bound_hotkey = snap
                    .draft
                    .hotkeys
                    .get(&format!("dock_toggle:{}", slot.id))
                    .map(String::as_str)
                    .unwrap_or("");
                content.push(slot_cards::render_slot_card(
                    self,
                    this.clone(),
                    slot,
                    rt,
                    bound_hotkey,
                    idx,
                    &all_ids,
                    draft_rev,
                    picker.clone(),
                    editor_store.clone(),
                    cx,
                ));
            }
        }

        content.push(div().h_4().into_any_element());

        let scroll_body = div()
            .id("dock-view-scroll")
            .v_flex()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .p_4()
            .pr_6()
            .gap_4()
            .children(content);

        div()
            .relative()
            .v_flex()
            .size_full()
            .child(scroll_body)
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .bottom_0()
                    .w(px(12.0))
                    .child(Scrollbar::vertical(&self.scroll).mode(ScrollbarMode::Always)),
            )
            .into_any_element()
    }

    fn render_global_section(&self, snap: &StateSnapshot, cx: &App) -> AnyElement {
        let cfg = &snap.draft.dock;
        let rt = &snap.dock;
        let raw = &rt.raw_work_area;
        let eff = &rt.effective_work_area;

        let mut badges: Vec<AnyElement> = Vec::new();
        if rt.effective_runtime_enabled {
            badges.push(pill(
                "Live: On",
                Tag::success(),
                cx.theme().success_foreground,
            ));
        } else {
            badges.push(pill(
                "Live: Off",
                Tag::secondary(),
                cx.theme().secondary_foreground,
            ));
        }
        if rt.runtime_enabled_override.is_some() {
            badges.push(pill(
                "Runtime Override",
                Tag::warning(),
                cx.theme().warning_foreground,
            ));
        }
        if rt.applied_global.enabled != cfg.enabled
            || rt.applied_global.auto_retile_on_dock_change != cfg.auto_retile_on_dock_change
            || rt.applied_global.restore_on_exit != cfg.restore_on_exit
            || rt.applied_global.drag_undock_threshold_px != cfg.drag_undock_threshold_px
        {
            badges.push(pill(
                "Unapplied Draft",
                Tag::warning(),
                cx.theme().warning_foreground,
            ));
        }
        if rt.pending_apply_epoch.is_some() {
            badges.push(pill(
                "Applying…",
                Tag::secondary(),
                cx.theme().secondary_foreground,
            ));
        }
        if rt.tiling_deferred_for_relayout {
            badges.push(pill(
                "Tiling Deferred",
                Tag::warning(),
                cx.theme().warning_foreground,
            ));
        }
        if rt.work_area_constrained_by_quarantine {
            badges.push(pill(
                "Quarantined Exclusion",
                Tag::danger(),
                cx.theme().danger_foreground,
            ));
        }

        let actions = div()
            .h_flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(
                Button::new("dock-toggle-all")
                    .label(if rt.effective_runtime_enabled {
                        "Disable Live Docks"
                    } else {
                        "Enable Live Docks"
                    })
                    .on_click(|_, _, cx| {
                        run_command(cx, CommandPayload::DockToggleAll, "toggle all docks");
                    }),
            )
            .child(
                Button::new("dock-apply")
                    .label("Apply Docks")
                    .primary()
                    .on_click(|_, _, cx| {
                        run_command_capture(cx, CommandPayload::DockApply, |app, res| match res {
                            Ok(_) => push_info(app, "Docks applied."),
                            Err(e) => push_error(app, &format!("Apply docks failed: {e}")),
                        });
                    }),
            )
            .child(
                Button::new("dock-save")
                    .label("Save")
                    .disabled(!snap.dirty)
                    .on_click(|_, _, cx| {
                        run_command_capture(cx, CommandPayload::Save, |app, res| match res {
                            Ok(_) => push_info(app, "Configuration saved."),
                            Err(e) => push_error(app, &format!("Save failed: {e}")),
                        });
                    }),
            )
            .into_any_element();

        let enabled_val = cfg.enabled;
        let retile_val = cfg.auto_retile_on_dock_change;
        let restore_val = cfg.restore_on_exit;
        let thresh_val = cfg.drag_undock_threshold_px;

        let toggles_row = div()
            .h_flex()
            .flex_wrap()
            .items_center()
            .gap_4()
            .child(
                Switch::new("dock-cfg-enabled")
                    .label("Enable Docks (Draft)")
                    .checked(enabled_val)
                    .on_click(move |checked, _, cx| {
                        run_command(
                            cx,
                            CommandPayload::DockSettingsSet {
                                enabled: *checked,
                                auto_retile_on_dock_change: retile_val,
                                restore_on_exit: restore_val,
                                drag_undock_threshold_px: thresh_val,
                            },
                            "update dock settings",
                        );
                    }),
            )
            .child(
                Switch::new("dock-cfg-retile")
                    .label("Auto-retile zones on dock change")
                    .checked(retile_val)
                    .on_click(move |checked, _, cx| {
                        run_command(
                            cx,
                            CommandPayload::DockSettingsSet {
                                enabled: enabled_val,
                                auto_retile_on_dock_change: *checked,
                                restore_on_exit: restore_val,
                                drag_undock_threshold_px: thresh_val,
                            },
                            "update dock settings",
                        );
                    }),
            )
            .child(
                Switch::new("dock-cfg-restore-exit")
                    .label("Restore docked windows on exit")
                    .checked(restore_val)
                    .on_click(move |checked, _, cx| {
                        run_command(
                            cx,
                            CommandPayload::DockSettingsSet {
                                enabled: enabled_val,
                                auto_retile_on_dock_change: retile_val,
                                restore_on_exit: *checked,
                                drag_undock_threshold_px: thresh_val,
                            },
                            "update dock settings",
                        );
                    }),
            )
            .into_any_element();

        let threshold_row = div()
            .h_flex()
            .items_center()
            .gap_2()
            .child(Label::new("Drag-undock threshold:"))
            .child(
                Button::new("dock-thresh-dec")
                    .label("−")
                    .small()
                    .disabled(thresh_val <= 8)
                    .on_click(move |_, _, cx| {
                        run_command(
                            cx,
                            CommandPayload::DockSettingsSet {
                                enabled: enabled_val,
                                auto_retile_on_dock_change: retile_val,
                                restore_on_exit: restore_val,
                                drag_undock_threshold_px: (thresh_val - 4).clamp(8, 200),
                            },
                            "update dock settings",
                        );
                    }),
            )
            .child(Label::new(format!("{thresh_val} px")).font_semibold())
            .child(
                Button::new("dock-thresh-inc")
                    .label("+")
                    .small()
                    .disabled(thresh_val >= 200)
                    .on_click(move |_, _, cx| {
                        run_command(
                            cx,
                            CommandPayload::DockSettingsSet {
                                enabled: enabled_val,
                                auto_retile_on_dock_change: retile_val,
                                restore_on_exit: restore_val,
                                drag_undock_threshold_px: (thresh_val + 4).clamp(8, 200),
                            },
                            "update dock settings",
                        );
                    }),
            )
            .child(
                Label::new(format!(
                    "Work area: {}×{} → effective {}×{} at ({}, {})",
                    raw.w, raw.h, eff.w, eff.h, eff.x, eff.y
                ))
                .text_color(cx.theme().muted_foreground),
            )
            .into_any_element();

        section(
            "Persistent App Docks",
            vec![
                div()
                    .h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .children(badges)
                    .into_any_element(),
                actions,
                toggles_row,
                threshold_row,
            ],
        )
    }
}

pub(crate) fn pill(text: &str, tag: Tag, fg: Hsla) -> AnyElement {
    tag.small()
        .child(
            Label::new(text.to_string())
                .text_color(fg)
                .text_size(rems(0.625)),
        )
        .into_any_element()
}

pub(crate) fn status_tag(status: DockSlotStatusDto, label: &str, cx: &App) -> AnyElement {
    match status {
        DockSlotStatusDto::Attached => pill(label, Tag::success(), cx.theme().success_foreground),
        DockSlotStatusDto::Ambiguous
        | DockSlotStatusDto::CompetingSlots
        | DockSlotStatusDto::Degraded
        | DockSlotStatusDto::LaunchTimedOut => {
            pill(label, Tag::warning(), cx.theme().warning_foreground)
        }
        DockSlotStatusDto::Quarantined => pill(label, Tag::danger(), cx.theme().danger_foreground),
        DockSlotStatusDto::Disabled
        | DockSlotStatusDto::Watching
        | DockSlotStatusDto::RelayoutInFlight
        | DockSlotStatusDto::Minimized => {
            pill(label, Tag::secondary(), cx.theme().secondary_foreground)
        }
    }
}

pub(crate) fn dispatch_slot_patch(
    slot_id: String,
    expected_draft_rev: Option<u64>,
    patch: DockSlotPatchDto,
    cx: &mut App,
) {
    run_command_capture(
        cx,
        CommandPayload::DockSlotPatch {
            id: slot_id,
            expected_draft_rev,
            patch: Box::new(patch),
        },
        |app, res| {
            if let Err(e) = res {
                push_error(app, &format!("Dock update failed: {e}"));
            }
        },
    );
}

fn slot_text_signature(slot: &DockSlotConfig) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}",
        slot.name,
        slot.target.exe_path,
        slot.target.launch_args.join(" "),
        slot.target.working_dir.as_deref().unwrap_or(""),
        slot.target.title_contains.as_deref().unwrap_or(""),
        slot.target.class_name.as_deref().unwrap_or(""),
    )
}

fn make_slot_input(
    window: &mut Window,
    cx: &mut Context<DockViewState>,
    placeholder: &str,
    initial: &str,
) -> Entity<InputState> {
    let placeholder = placeholder.to_string();
    let initial = initial.to_string();
    cx.new(|cx| {
        let mut s = InputState::new(window, cx).placeholder(placeholder);
        s.set_value(initial, window, cx);
        s
    })
}

pub(crate) fn side_label(side: DockSide) -> &'static str {
    match side {
        DockSide::Left => "Left",
        DockSide::Right => "Right",
        DockSide::Top => "Top",
        DockSide::Bottom => "Bottom",
    }
}

pub(crate) fn launch_mode_label(mode: LaunchMode) -> &'static str {
    match mode {
        LaunchMode::Launch => "Launch or attach",
        LaunchMode::Attach => "Attach only",
    }
}

pub(crate) fn open_dock_picker(
    picker: &Entity<PickerState>,
    editor_store: &Entity<EditorStore>,
    target: PickerTarget,
    cx: &mut App,
) {
    editor_store.update(cx, |e, cx| {
        e.picker_target = Some(target.clone());
        e.picker_zone = None;
        cx.notify();
    });
    picker.update(cx, |_p, cx| {
        cx.notify();
    });
}

pub(crate) fn attach_candidate(slot_id: String, identity: WindowIdentityDto, cx: &mut App) {
    run_command_capture(
        cx,
        CommandPayload::DockAttachWindow { slot_id, identity },
        |app, res| match res {
            Ok(_) => push_info(app, "Window attached to dock slot."),
            Err(e) => push_error(app, &format!("Attach window failed: {e}")),
        },
    );
}
