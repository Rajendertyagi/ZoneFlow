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
    DockSlotPatchDto, DockSlotRuntimeDto, DockSlotStatusDto, DockTargetPatchDto, RectDto,
    StateSnapshot, WindowIdentityDto,
};
use crate::core::config::{
    AppAnchorConfig, DockPlacement, DockSizeUnit, DockSlotConfig, EdgeSpan, LaunchMode,
    RelativeGeometry,
};
use crate::core::dock::DockSide;
use crate::gui::commands::{can_save, push_error, push_info, run_command, run_command_capture};
use crate::gui::picker::PickerState;
use crate::gui::state::{EditorStore, PickerTarget};
use crate::gui::widgets::section;

mod advanced;
mod anchors;
mod placement;
mod preview;
mod slot_cards;

#[cfg(all(test, feature = "gui-test"))]
mod tests;

/// One monitor returned by `CommandPayload::MonitorsList` (display-only friendly name).
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct CachedMonitorDto {
    pub(crate) display_name: String,
    #[serde(default)]
    pub(crate) friendly_name: Option<String>,
    #[serde(default)]
    pub(crate) is_primary: bool,
    pub(crate) work_area: RectDto,
    pub(crate) monitor_rect: RectDto,
}

#[derive(Clone, Debug, serde::Deserialize)]
pub(crate) struct MonitorsListResponseDto {
    pub(crate) topology_gen: u64,
    #[serde(default)]
    pub(crate) monitors: Vec<CachedMonitorDto>,
}

/// Lazily allocated numeric inputs for `DockPlacement::Relative` slots.
/// Dropped (`None`) whenever a slot uses `DockPlacement::ScreenEdge`.
pub(crate) struct RelativeSlotInputs {
    pub(crate) thickness_or_width: Entity<InputState>,
    pub(crate) height_or_span: Entity<InputState>,
    pub(crate) offset_x_or_along: Entity<InputState>,
    pub(crate) offset_y_or_gap: Entity<InputState>,
    pub(crate) min_width_px: Entity<InputState>,
    pub(crate) min_height_px: Entity<InputState>,
    pub(crate) signature: String,
}

/// Buffered text inputs for one dock slot's editable string fields so typing
/// never dispatches on every keystroke and never loses cursor state on refresh.
pub(crate) struct SlotInputs {
    pub(crate) name: Entity<InputState>,
    pub(crate) exe_path: Entity<InputState>,
    pub(crate) launch_args: Entity<InputState>,
    pub(crate) working_dir: Entity<InputState>,
    pub(crate) title_contains: Entity<InputState>,
    pub(crate) class_name: Entity<InputState>,
    pub(crate) relative_inputs: Option<RelativeSlotInputs>,
    pub(crate) signature: String,
}

/// Buffered text inputs for one `AppAnchorConfig` card (signature-gated).
pub(crate) struct AnchorInputs {
    pub(crate) name: Entity<InputState>,
    pub(crate) exe_path: Entity<InputState>,
    pub(crate) title_contains: Entity<InputState>,
    pub(crate) class_name: Entity<InputState>,
    pub(crate) min_target_width_px: Entity<InputState>,
    pub(crate) min_target_height_px: Entity<InputState>,
    pub(crate) signature: String,
}

/// View-local UI state for `View::Dock`: scroll handle, expanded Advanced
/// drawers, per-slot/anchor text input entities, and cached monitor list.
/// All authoritative state lives in `AppStore::snapshot`.
pub struct DockViewState {
    pub(crate) scroll: ScrollHandle,
    pub(crate) expanded_advanced: BTreeSet<String>,
    pub(crate) slot_inputs: BTreeMap<String, SlotInputs>,
    pub(crate) anchor_inputs: BTreeMap<String, AnchorInputs>,
    pub(crate) monitors: Vec<CachedMonitorDto>,
    pub(crate) monitors_fetched_gen: Option<u64>,
    pub(crate) monitors_failed_gen: Option<u64>,
    pub(crate) monitors_requested_gen: Option<u64>,
    pub(crate) monitors_loading: bool,
    pub(crate) monitors_force_pending: bool,
    pub(crate) pending_anchor_delete: Option<(String, Option<String>)>,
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
            anchor_inputs: BTreeMap::new(),
            monitors: Vec::new(),
            monitors_fetched_gen: None,
            monitors_failed_gen: None,
            monitors_requested_gen: None,
            monitors_loading: false,
            monitors_force_pending: false,
            pending_anchor_delete: None,
        }
    }

    /// Cold-path, anti-loop `MonitorsList` fetch triggered outside `render()` on
    /// `View::Dock` navigation or `topology_gen` change.
    pub(crate) fn should_fetch_monitors(&self, topology_gen: u64) -> bool {
        !self.monitors_loading
            && self
                .monitors_fetched_gen
                .is_none_or(|cur| cur < topology_gen)
            && self.monitors_failed_gen != Some(topology_gen)
    }

    /// Returns the newest requested `topology_gen` that requires a follow-up fetch
    /// after an in-flight `MonitorsList` request started for `in_flight_gen` finishes.
    pub(crate) fn pending_monitors_refetch_gen(&self, in_flight_gen: u64) -> Option<u64> {
        let req = self.monitors_requested_gen?;
        if req <= in_flight_gen {
            return None;
        }
        if self.monitors_fetched_gen.is_some_and(|cur| cur >= req)
            || self.monitors_failed_gen == Some(req)
        {
            return None;
        }
        Some(req)
    }

    /// Apply a `MonitorsList` response, rejecting stale responses whose
    /// `topology_gen` is older than what is already cached.
    pub(crate) fn apply_monitors_response(&mut self, parsed: MonitorsListResponseDto) -> bool {
        if self
            .monitors_fetched_gen
            .is_some_and(|cur| parsed.topology_gen < cur)
        {
            return false;
        }
        self.monitors = parsed.monitors;
        self.monitors_fetched_gen = Some(parsed.topology_gen);
        self.monitors_failed_gen = None;
        true
    }

    pub fn maybe_fetch_monitors(&mut self, topology_gen: u64, cx: &mut Context<Self>) {
        // Always record the latest requested topology_gen even while a fetch is
        // in flight so completion schedules a follow-up fetch if topology advanced.
        self.monitors_requested_gen = Some(
            self.monitors_requested_gen
                .map_or(topology_gen, |cur| cur.max(topology_gen)),
        );
        let target_gen = self.monitors_requested_gen.unwrap_or(topology_gen);
        if !self.should_fetch_monitors(target_gen) {
            return;
        }
        self.spawn_monitors_fetch(target_gen, false, cx);
    }

    /// Explicit user-triggered monitor refresh that bypasses both the UI
    /// same-generation guard and the backend `topology_gen` cache.
    pub fn force_refresh_monitors(&mut self, cx: &mut Context<Self>) {
        self.monitors_failed_gen = None;
        if self.monitors_loading {
            self.monitors_force_pending = true;
            return;
        }
        let target_gen = self
            .monitors_requested_gen
            .or(self.monitors_fetched_gen)
            .unwrap_or(0);
        self.spawn_monitors_fetch(target_gen, true, cx);
    }

    fn spawn_monitors_fetch(&mut self, target_gen: u64, force: bool, cx: &mut Context<Self>) {
        let Some(tx) = cx
            .try_global::<crate::gui::services::AppServices>()
            .map(|s| s.cmd_requests_tx.clone())
        else {
            return;
        };
        self.monitors_loading = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            let sent = tx
                .send(crate::gui::bridge::CommandRequest {
                    payload: CommandPayload::MonitorsList { force },
                    reply: reply_tx,
                })
                .is_ok();
            let res = if sent { reply_rx.await.ok() } else { None };
            let _ = this.update(cx, |this, cx| {
                this.monitors_loading = false;
                match res {
                    Some(Ok(val)) => match serde_json::from_value::<MonitorsListResponseDto>(val) {
                        Ok(parsed) => {
                            this.apply_monitors_response(parsed);
                        }
                        Err(_) => {
                            this.monitors_failed_gen = Some(target_gen);
                        }
                    },
                    _ => {
                        this.monitors_failed_gen = Some(target_gen);
                    }
                }
                if this.monitors_force_pending {
                    this.monitors_force_pending = false;
                    this.force_refresh_monitors(cx);
                } else if let Some(next_gen) = this.pending_monitors_refetch_gen(target_gen) {
                    this.maybe_fetch_monitors(next_gen, cx);
                }
                cx.notify();
            });
        })
        .detach();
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
                sync_relative_slot_inputs(
                    &mut existing.relative_inputs,
                    &slot.placement,
                    window,
                    cx,
                );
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
                let mut relative_inputs = None;
                sync_relative_slot_inputs(&mut relative_inputs, &slot.placement, window, cx);
                self.slot_inputs.insert(
                    slot.id.clone(),
                    SlotInputs {
                        name,
                        exe_path,
                        launch_args,
                        working_dir,
                        title_contains,
                        class_name,
                        relative_inputs,
                        signature: sig,
                    },
                );
            }
        }

        // Synchronize signature-gated anchor inputs
        let active_anchor_ids: BTreeSet<String> = snap
            .draft
            .dock
            .app_anchors
            .iter()
            .map(|a| a.id.clone())
            .collect();
        self.anchor_inputs
            .retain(|id, _| active_anchor_ids.contains(id));
        if let Some((pending_id, _)) = &self.pending_anchor_delete {
            if !active_anchor_ids.contains(pending_id) {
                self.pending_anchor_delete = None;
            }
        }
        for anchor in &snap.draft.dock.app_anchors {
            let sig = anchor_text_signature(anchor);
            if let Some(existing) = self.anchor_inputs.get_mut(&anchor.id) {
                if existing.signature != sig {
                    existing.signature = sig;
                    let name = anchor.name.clone();
                    let exe = anchor.matcher.exe_path.clone();
                    let title = anchor.matcher.title_contains.clone().unwrap_or_default();
                    let cls = anchor.matcher.class_name.clone().unwrap_or_default();
                    let min_w = anchor.min_target_width_px.to_string();
                    let min_h = anchor.min_target_height_px.to_string();
                    existing
                        .name
                        .update(cx, |i, cx| i.set_value(name, window, cx));
                    existing
                        .exe_path
                        .update(cx, |i, cx| i.set_value(exe, window, cx));
                    existing
                        .title_contains
                        .update(cx, |i, cx| i.set_value(title, window, cx));
                    existing
                        .class_name
                        .update(cx, |i, cx| i.set_value(cls, window, cx));
                    existing
                        .min_target_width_px
                        .update(cx, |i, cx| i.set_value(min_w, window, cx));
                    existing
                        .min_target_height_px
                        .update(cx, |i, cx| i.set_value(min_h, window, cx));
                }
            } else {
                let name = make_slot_input(window, cx, "Anchor name", &anchor.name);
                let exe_path = make_slot_input(
                    window,
                    cx,
                    "C:\\Path\\To\\AnchorApp.exe",
                    &anchor.matcher.exe_path,
                );
                let title_contains = make_slot_input(
                    window,
                    cx,
                    "Title contains",
                    anchor.matcher.title_contains.as_deref().unwrap_or(""),
                );
                let class_name = make_slot_input(
                    window,
                    cx,
                    "Class name",
                    anchor.matcher.class_name.as_deref().unwrap_or(""),
                );
                let min_target_width_px = make_slot_input(
                    window,
                    cx,
                    "Min W px",
                    &anchor.min_target_width_px.to_string(),
                );
                let min_target_height_px = make_slot_input(
                    window,
                    cx,
                    "Min H px",
                    &anchor.min_target_height_px.to_string(),
                );
                self.anchor_inputs.insert(
                    anchor.id.clone(),
                    AnchorInputs {
                        name,
                        exe_path,
                        title_contains,
                        class_name,
                        min_target_width_px,
                        min_target_height_px,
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
        // 4 Diagnostic banners (Stage 2 M3-B)
        if snap.draft.future_schema_readonly || dock_rt.future_schema_readonly {
            content.push(diagnostic_banner(
                "dock-banner-future-schema",
                "Configuration uses a newer schema version — Save is disabled. Discard changes or upgrade ZoneFlow.",
                cx.theme().danger,
                cx,
            ));
        }
        if !dock_rt.dpi_awareness_verified {
            content.push(diagnostic_banner(
                "dock-banner-dpi",
                "DPI awareness could not be verified — relative dock coordinates may be inaccurate on mixed-DPI displays.",
                cx.theme().warning,
                cx,
            ));
        }
        if dock_rt.wts_registration_degraded {
            content.push(diagnostic_banner(
                "dock-banner-wts",
                "Session lock/unlock notifications are degraded — dock recovery after lock or sleep may be delayed.",
                cx.theme().warning,
                cx,
            ));
        }
        if dock_rt.topology_settling || dock_rt.system_suspended || dock_rt.session_locked {
            let mut reasons: Vec<&str> = Vec::new();
            if dock_rt.system_suspended {
                reasons.push("system suspended");
            }
            if dock_rt.session_locked {
                reasons.push("session locked");
            }
            if dock_rt.topology_settling {
                reasons.push("display topology settling");
            }
            let msg = format!(
                "Dock updates paused ({}) — docks will resume automatically.",
                reasons.join(", ")
            );
            content.push(diagnostic_banner(
                "dock-banner-topo",
                &msg,
                cx.theme().border,
                cx,
            ));
        }

        content.push(self.render_global_section(snap, cx));
        content.push(preview::render_preview_card(self, this.clone(), snap, cx));
        content.push(anchors::render_anchors_section(
            self,
            this.clone(),
            snap,
            picker.clone(),
            editor_store.clone(),
            cx,
        ));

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
                    &dock_cfg.app_anchors,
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
                    .disabled(!snap.dirty || !can_save(Some(snap)))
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

fn anchor_text_signature(anchor: &AppAnchorConfig) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}",
        anchor.name,
        anchor.matcher.exe_path,
        anchor.matcher.title_contains.as_deref().unwrap_or(""),
        anchor.matcher.class_name.as_deref().unwrap_or(""),
        anchor.min_target_width_px,
        anchor.min_target_height_px,
    )
}

fn relative_values_and_sig(
    placement: &DockPlacement,
) -> Option<(String, String, String, String, String, String, String)> {
    let DockPlacement::Relative {
        geometry,
        min_width_px,
        min_height_px,
        ..
    } = placement
    else {
        return None;
    };
    let (v1, v2, v3, v4) = match geometry {
        RelativeGeometry::Edge {
            thickness,
            span,
            along_offset,
            gap,
            ..
        } => {
            let span_str = match span {
                EdgeSpan::Stretch => String::new(),
                EdgeSpan::Length(l) => placement::format_dock_length(*l),
            };
            (
                placement::format_dock_length(*thickness),
                span_str,
                placement::format_dock_offset(*along_offset),
                placement::format_dock_length(*gap),
            )
        }
        RelativeGeometry::Free {
            offset_x,
            offset_y,
            width,
            height,
            ..
        } => (
            placement::format_dock_length(*width),
            placement::format_dock_length(*height),
            placement::format_dock_offset(*offset_x),
            placement::format_dock_offset(*offset_y),
        ),
    };
    let mw = min_width_px.to_string();
    let mh = min_height_px.to_string();
    let sig = format!("{v1}|{v2}|{v3}|{v4}|{mw}|{mh}");
    Some((v1, v2, v3, v4, mw, mh, sig))
}

fn sync_relative_slot_inputs(
    slot_rel: &mut Option<RelativeSlotInputs>,
    placement: &DockPlacement,
    window: &mut Window,
    cx: &mut Context<DockViewState>,
) {
    let Some((v1, v2, v3, v4, mw, mh, sig)) = relative_values_and_sig(placement) else {
        // Lazily drop Relative inputs whenever switched back to ScreenEdge.
        *slot_rel = None;
        return;
    };
    if let Some(existing) = slot_rel.as_mut() {
        if existing.signature != sig {
            existing.signature = sig;
            existing
                .thickness_or_width
                .update(cx, |i, cx| i.set_value(v1, window, cx));
            existing
                .height_or_span
                .update(cx, |i, cx| i.set_value(v2, window, cx));
            existing
                .offset_x_or_along
                .update(cx, |i, cx| i.set_value(v3, window, cx));
            existing
                .offset_y_or_gap
                .update(cx, |i, cx| i.set_value(v4, window, cx));
            existing
                .min_width_px
                .update(cx, |i, cx| i.set_value(mw, window, cx));
            existing
                .min_height_px
                .update(cx, |i, cx| i.set_value(mh, window, cx));
        }
    } else {
        *slot_rel = Some(RelativeSlotInputs {
            thickness_or_width: make_slot_input(window, cx, "320", &v1),
            height_or_span: make_slot_input(window, cx, "400", &v2),
            offset_x_or_along: make_slot_input(window, cx, "0", &v3),
            offset_y_or_gap: make_slot_input(window, cx, "0", &v4),
            min_width_px: make_slot_input(window, cx, "200", &mw),
            min_height_px: make_slot_input(window, cx, "150", &mh),
            signature: sig,
        });
    }
}

fn diagnostic_banner(id: &'static str, text: &str, border_color: Hsla, cx: &App) -> AnyElement {
    div()
        .id(id)
        .p_2()
        .px_3()
        .rounded_md()
        .border_1()
        .border_color(border_color)
        .bg(cx.theme().muted)
        .child(Label::new(text.to_string()).font_semibold())
        .into_any_element()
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
