//! Two-pane Settings pages (Task F12): the gpui-kit `Settings`
//! component (sidebar + detail + search) for `View::Settings` only.
//! The Hotkeys view keeps its existing single-column rendering.
//!
//! Draft semantics are unchanged: text/number items render the form's
//! existing `InputState` entities through `SettingItem::render`
//! closures (so validation errors, disabled pre-sync state and debug
//! selectors are exactly as before), the autostart item uses
//! `SettingField::switch` against the draft flag, and segmented
//! controls use `SettingField::render` around the existing TabBars.
//! Appearance items apply immediately via `set_appearance` and never
//! touch the draft.

use super::*;
use gpui_kit::component::group_box::GroupBoxVariant;
use gpui_kit::component::setting::{
    SettingField, SettingGroup, SettingItem, SettingPage, Settings,
};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{Sizable, Size as UiSize};
use gpui_kit::prelude::FluentBuilder as _;

use crate::gui::state::EditorStore;
use crate::gui::theme::{AppearanceMode, AppearancePreference};

/// Apply an appearance change from a settings control: update the store,
/// persist, then apply to the live theme. (Moved from the shell with
/// the Appearance page, Task F12.)
fn set_appearance(
    editor_store: &Entity<EditorStore>,
    window: &mut Window,
    cx: &mut App,
    mutate: impl FnOnce(&mut AppearancePreference),
) {
    let pref = editor_store.update(cx, |e, cx| {
        mutate(&mut e.appearance);
        cx.notify();
        e.appearance.clone()
    });
    crate::gui::theme::save_preference(&pref);
    crate::gui::theme::apply_appearance(cx, Some(window), &pref);
}

/// One draft text/number item: renders the existing validated input
/// row (label, disabled pre-sync, inline danger error) via the form's
/// `number_row`/`text_row` helpers, read from the form entity at
/// render time so the closure stays `'static`.
fn input_item(
    form: Entity<SettingsForm>,
    page_keyword: &'static str,
    key: &'static str,
    label: &'static str,
    input: Entity<InputState>,
    number: bool,
) -> SettingItem {
    SettingItem::render(move |_options, _window, cx| {
        let rows = if number {
            form.read(cx).number_row(key, label, &input, cx)
        } else {
            form.read(cx).text_row(key, label, &input, cx)
        };
        div().v_flex().gap_1().children(rows)
    })
    // Page keyword included so searching a page name (e.g.
    // "overlay") finds its items, as in Chrome settings.
    .keywords([label, key, page_keyword])
}

impl SettingsForm {
    /// The two-pane Settings component for `View::Settings` (Task F12):
    /// sidebar pages Appearance / Editor / Snapping / Startup & close /
    /// Overlay / Advanced, with the component's own search and detail
    /// scroll.
    /// Page selection/search state lives in `self.settings_state`, so
    /// it survives re-renders and view switches.
    pub fn render_settings_pane(
        &self,
        appearance: &AppearancePreference,
        editor_store: Entity<EditorStore>,
        this: Entity<SettingsForm>,
    ) -> AnyElement {
        // --- Appearance (immediate apply, never draft) ---
        const MODES: [AppearanceMode; 3] = [
            AppearanceMode::System,
            AppearanceMode::Light,
            AppearanceMode::Dark,
        ];
        let mode_index = MODES
            .iter()
            .position(|m| *m == appearance.mode)
            .unwrap_or(0);
        let mode_store = editor_store.clone();
        let mode_item = SettingItem::new(
            "Theme mode",
            SettingField::render(move |_options, _window, _cx| {
                let store = mode_store.clone();
                TabBar::new("appearance-mode")
                    .segmented()
                    .selected_index(mode_index)
                    .on_click(move |ix, window, cx| {
                        let mode = MODES[*ix];
                        set_appearance(&store, window, cx, |p| p.mode = mode);
                    })
                    .children([
                        Tab::new()
                            .label("System")
                            .debug_selector(|| "appearance-mode-system".to_string()),
                        Tab::new()
                            .label("Light")
                            .debug_selector(|| "appearance-mode-light".to_string()),
                        Tab::new()
                            .label("Dark")
                            .debug_selector(|| "appearance-mode-dark".to_string()),
                    ])
            }),
        );
        const PRESETS: [&str; 2] = ["zoneflow-amber", "caffeine"];
        let preset_index = PRESETS
            .iter()
            .position(|p| *p == appearance.preset.as_str())
            .unwrap_or(0);
        let preset_store = editor_store.clone();
        let preset_item = SettingItem::new(
            "Preset",
            SettingField::render(move |_options, _window, _cx| {
                let store = preset_store.clone();
                TabBar::new("appearance-preset")
                    .segmented()
                    .selected_index(preset_index)
                    .on_click(move |ix, window, cx| {
                        let preset = PRESETS[*ix];
                        set_appearance(&store, window, cx, |p| p.preset = preset.to_string());
                    })
                    .children([
                        Tab::new()
                            .label("Amber")
                            .debug_selector(|| "appearance-preset-amber".to_string()),
                        Tab::new()
                            .label("Caffeine")
                            .debug_selector(|| "appearance-preset-caffeine".to_string()),
                    ])
            }),
        );
        let mode_item = mode_item.keywords(["appearance", "theme"]);
        let preset_item = preset_item.keywords(["appearance", "preset", "theme"]);
        let appearance_page = SettingPage::new("Appearance")
            .resettable(false)
            .group(SettingGroup::new().items([mode_item, preset_item]));

        // --- Snapping ---
        // Desktop snapping toggles (Phase E: split off the Editor page,
        // which now holds only the canvas inputs below).
        // F1 drag-snap trigger: segmented modifier + two XSmall switches.
        // Draft semantics unchanged (form fields -> collect_settings).
        const DRAG_MODIFIERS: [crate::core::config::DragSnapModifier; 3] = [
            crate::core::config::DragSnapModifier::Ctrl,
            crate::core::config::DragSnapModifier::Shift,
            crate::core::config::DragSnapModifier::Alt,
        ];
        let drag_form = this.clone();
        let drag_modifier_item = SettingItem::new(
            "Drag-snap trigger",
            SettingField::render(move |_options, _window, cx| {
                let form_inner = drag_form.clone();
                let selected = DRAG_MODIFIERS
                    .iter()
                    .position(|m| *m == drag_form.read(cx).drag_snap_modifier)
                    .unwrap_or(0);
                TabBar::new("drag-snap-modifier")
                    .segmented()
                    .selected_index(selected)
                    .on_click(move |ix, _window, cx| {
                        let modifier = DRAG_MODIFIERS[*ix];
                        form_inner.update(cx, |f, cx| {
                            f.drag_snap_modifier = modifier;
                            cx.notify();
                        });
                    })
                    .children([
                        Tab::new()
                            .label("Ctrl")
                            .debug_selector(|| "drag-snap-modifier-ctrl".to_string()),
                        Tab::new()
                            .label("Shift")
                            .debug_selector(|| "drag-snap-modifier-shift".to_string()),
                        Tab::new()
                            .label("Alt")
                            .debug_selector(|| "drag-snap-modifier-alt".to_string()),
                    ])
            }),
        )
        .description("Hold this key while dragging a window to show zones")
        .keywords(["snapping", "drag", "snap"])
        .disabled(!self.synced);

        let form_right = this.clone();
        let drag_right_item = SettingItem::new(
            "Right-click while dragging toggles snap",
            SettingField::render(move |options, _window, cx| {
                let form_inner = form_right.clone();
                Switch::new("form-drag-snap-right-click")
                    .with_size(UiSize::XSmall)
                    .accessibility_label("Right-click while dragging toggles snap")
                    .disabled(options.is_disabled())
                    .checked(form_right.read(cx).drag_snap_right_click)
                    .on_click(move |requested, _, cx| {
                        let requested = *requested;
                        form_inner.update(cx, |f, cx| {
                            f.drag_snap_right_click = requested;
                            cx.notify();
                        });
                    })
            }),
        )
        .description("Press the right mouse button during a drag to toggle snapping on or off")
        .keywords(["snapping", "drag", "snap", "right-click"])
        .disabled(!self.synced);

        let form_always = this.clone();
        let drag_always_item = SettingItem::new(
            "Always snap while dragging (hold modifier to disable)",
            SettingField::render(move |options, _window, cx| {
                let form_inner = form_always.clone();
                Switch::new("form-drag-snap-always")
                    .with_size(UiSize::XSmall)
                    .accessibility_label("Always snap while dragging (hold modifier to disable)")
                    .disabled(options.is_disabled())
                    .checked(form_always.read(cx).drag_snap_always)
                    .on_click(move |requested, _, cx| {
                        let requested = *requested;
                        form_inner.update(cx, |f, cx| {
                            f.drag_snap_always = requested;
                            cx.notify();
                        });
                    })
            }),
        )
        .description(
            "Zones appear on every drag; hold the drag-snap modifier to drag without snapping",
        )
        .keywords(["snapping", "drag", "snap", "always"])
        .disabled(!self.synced);

        // F4: restore the pre-snap window size when unsnapping (drop
        // outside a zone, or Ctrl+Alt+End on a snapped window).
        let form_restore = this.clone();
        let restore_unsnap_item = SettingItem::new(
            "Restore window size when unsnapping",
            SettingField::render(move |options, _window, cx| {
                let form_inner = form_restore.clone();
                Switch::new("form-restore-unsnap-size")
                    .with_size(UiSize::XSmall)
                    .accessibility_label("Restore window size when unsnapping")
                    .disabled(options.is_disabled())
                    .checked(form_restore.read(cx).restore_unsnap_size)
                    .on_click(move |requested, _, cx| {
                        let requested = *requested;
                        form_inner.update(cx, |f, cx| {
                            f.restore_unsnap_size = requested;
                            cx.notify();
                        });
                    })
            }),
        )
        .description(
            "Dropping a snapped window outside the zones (or pressing Ctrl+Alt+End) restores its size from before it was snapped",
        )
        .keywords(["snapping", "drag", "snap", "unsnap", "restore", "size"])
        .disabled(!self.synced);

        // F7: auto-snap newly opened windows into their assigned zone.
        let form_auto_snap = this.clone();
        let auto_snap_item = SettingItem::new(
            "Snap newly opened windows into their zone",
            SettingField::render(move |options, _window, cx| {
                let form_inner = form_auto_snap.clone();
                Switch::new("form-auto-snap-new-windows")
                    .with_size(UiSize::XSmall)
                    .accessibility_label("Snap newly opened windows into their zone")
                    .disabled(options.is_disabled())
                    .checked(form_auto_snap.read(cx).auto_snap_new_windows)
                    .on_click(move |requested, _, cx| {
                        let requested = *requested;
                        form_inner.update(cx, |f, cx| {
                            f.auto_snap_new_windows = requested;
                            cx.notify();
                        });
                    })
            }),
        )
        .description(
            "Windows whose app is assigned to a zone in the applied profile move into that zone when they open",
        )
        .keywords(["snapping", "snap", "auto", "new", "windows", "zone"])
        .disabled(!self.synced);

        // Last-known-zone memory: unassigned new windows reuse the zone
        // their app was last snapped into (requires auto-snap above;
        // gated on it below, stored value preserved while off).
        let form_last_zone = this.clone();
        let last_known_zone_item = SettingItem::new(
            "Move newly opened windows to their last zone",
            SettingField::render(move |options, _window, cx| {
                let form_inner = form_last_zone.clone();
                Switch::new("form-last-known-zone-snap")
                    .with_size(UiSize::XSmall)
                    .accessibility_label("Move newly opened windows to their last zone")
                    .disabled(options.is_disabled())
                    .checked(form_last_zone.read(cx).last_known_zone_snap)
                    .on_click(move |requested, _, cx| {
                        let requested = *requested;
                        form_inner.update(cx, |f, cx| {
                            f.last_known_zone_snap = requested;
                            cx.notify();
                        });
                    })
            }),
        )
        .description(
            "Requires auto-snap above: a new window whose app has no zone assignment opens in the last zone that app was snapped into",
        )
        .keywords(["snapping", "snap", "auto", "new", "windows", "last", "zone", "memory"])
        .disabled(!self.synced || !self.auto_snap_new_windows);

        // Snap assist: live thumbnails of other windows in the empty
        // zones after a drag-snap.
        let form_snap_assist = this.clone();
        let snap_assist_item = SettingItem::new(
            "Show snap assist after snapping",
            SettingField::render(move |options, _window, cx| {
                let form_inner = form_snap_assist.clone();
                Switch::new("form-snap-assist")
                    .with_size(UiSize::XSmall)
                    .accessibility_label("Show snap assist after snapping")
                    .disabled(options.is_disabled())
                    .checked(form_snap_assist.read(cx).snap_assist)
                    .on_click(move |requested, _, cx| {
                        let requested = *requested;
                        form_inner.update(cx, |f, cx| {
                            f.snap_assist = requested;
                            cx.notify();
                        });
                    })
            }),
        )
        .description(
            "After you drag-snap a window, other open windows appear as thumbnails in the remaining empty zones",
        )
        .keywords(["snapping", "drag", "snap", "assist", "thumbnails", "empty", "zones"])
        .disabled(!self.synced);

        // Feature B: make the dragged window translucent during a drag.
        let form_drag_transparent = this.clone();
        let drag_transparent_item = SettingItem::new(
            "Make dragged window transparent",
            SettingField::render(move |options, _window, cx| {
                let form_inner = form_drag_transparent.clone();
                Switch::new("form-drag-transparent-window")
                    .with_size(UiSize::XSmall)
                    .accessibility_label("Make dragged window transparent")
                    .disabled(options.is_disabled())
                    .checked(form_drag_transparent.read(cx).drag_transparent_window)
                    .on_click(move |requested, _, cx| {
                        let requested = *requested;
                        form_inner.update(cx, |f, cx| {
                            f.drag_transparent_window = requested;
                            cx.notify();
                        });
                    })
            }),
        )
        .description(
            "The window being dragged turns translucent while zones are shown, and returns to opaque when dropped",
        )
        .keywords(["snapping", "drag", "transparent", "window", "translucent"])
        .disabled(!self.synced);

        let snapping_page =
            SettingPage::new("Snapping")
                .resettable(false)
                .group(SettingGroup::new().items([
                    drag_modifier_item,
                    drag_right_item,
                    drag_always_item,
                    restore_unsnap_item,
                    auto_snap_item,
                    last_known_zone_item,
                    snap_assist_item,
                    drag_transparent_item,
                ]));

        let editor_page =
            SettingPage::new("Editor")
                .resettable(false)
                .group(SettingGroup::new().items([
                    input_item(
                        this.clone(),
                        "editor",
                        "grid_cols",
                        "Grid columns",
                        self.fields.grid_cols.clone(),
                        true,
                    ),
                    input_item(
                        this.clone(),
                        "editor",
                        "grid_rows",
                        "Grid rows",
                        self.fields.grid_rows.clone(),
                        true,
                    ),
                    input_item(
                        this.clone(),
                        "editor",
                        "snap_points",
                        "Snap points (comma separated)",
                        self.fields.snap_points.clone(),
                        false,
                    ),
                    input_item(
                        this.clone(),
                        "editor",
                        "min_zone_pct",
                        "Minimum zone %",
                        self.fields.min_zone_pct.clone(),
                        true,
                    ),
                    input_item(
                        this.clone(),
                        "editor",
                        "boundary_tolerance",
                        "Boundary tolerance %",
                        self.fields.boundary_tolerance.clone(),
                        true,
                    ),
                    input_item(
                        this.clone(),
                        "editor",
                        "undo_depth",
                        "Undo depth",
                        self.fields.undo_depth.clone(),
                        true,
                    ),
                ]));

        // --- Startup & close (draft) ---
        // XSmall switch (28x16 track, 12px thumb; Task F12 addenda)
        // rendered directly so the size is per-field, not the
        // Settings-wide size `SettingField::switch` would use.
        let form_auto = this.clone();
        let autostart_item = SettingItem::new(
            "Start with Windows",
            SettingField::render(move |options, _window, cx| {
                let form_inner = form_auto.clone();
                Switch::new("form-auto-start")
                    .with_size(UiSize::XSmall)
                    .accessibility_label("Start with Windows")
                    .disabled(options.is_disabled())
                    .checked(form_auto.read(cx).auto_start)
                    .on_click(move |requested, _, cx| {
                        let requested = *requested;
                        form_inner.update(cx, |f, cx| {
                            f.auto_start = requested;
                            cx.notify();
                        });
                    })
            }),
        )
        .description("Launch ZoneFlow when you sign in")
        .disabled(!self.synced);

        // F2: apply the active profile once at startup (distinct from
        // "Start with Windows" above — this launches assigned apps).
        let form_launch = this.clone();
        let auto_launch_item = SettingItem::new(
            "Apply active profile at startup",
            SettingField::render(move |options, _window, cx| {
                let form_inner = form_launch.clone();
                Switch::new("form-auto-launch-startup")
                    .with_size(UiSize::XSmall)
                    .accessibility_label("Apply active profile at startup")
                    .disabled(options.is_disabled())
                    .checked(form_launch.read(cx).auto_launch_on_startup)
                    .on_click(move |requested, _, cx| {
                        let requested = *requested;
                        form_inner.update(cx, |f, cx| {
                            f.auto_launch_on_startup = requested;
                            cx.notify();
                        });
                    })
            }),
        )
        .description("Launches assigned apps and arranges them once when ZoneFlow starts")
        .keywords(["startup & close", "startup", "apply", "launch"])
        .disabled(!self.synced);

        // Vertical choice with per-option descriptions (Task F12
        // addenda): same CloseAction draft values and Apply
        // semantics as the former segmented control; only the
        // presentation changed. Row debug selectors are preserved.
        const CLOSE_OPTIONS: [(CloseAction, &str, &str, &str); 3] = [
            (
                CloseAction::Ask,
                "Ask",
                "Show a dialog when closing the window",
                "form-close-ask-tab",
            ),
            (
                CloseAction::Minimize,
                "Minimize",
                "Keep running in the tray",
                "form-close-min-tab",
            ),
            (
                CloseAction::Exit,
                "Exit",
                "Quit ZoneFlow",
                "form-close-exit-tab",
            ),
        ];
        let this_close = this.clone();
        let close_item = SettingItem::new(
            "Close action",
            SettingField::render(move |options, _window, cx| {
                let disabled = options.is_disabled();
                let mut rows: Vec<AnyElement> = Vec::new();
                for (action, title, description, selector) in CLOSE_OPTIONS {
                    let selected = this_close.read(cx).close_action == action;
                    let this_row = this_close.clone();
                    let dot: AnyElement = if selected {
                        div()
                            .w(px(8.0))
                            .h(px(8.0))
                            .rounded_full()
                            .bg(cx.theme().primary)
                            .into_any_element()
                    } else {
                        div().into_any_element()
                    };
                    let mut title_label = Label::new(title);
                    if selected {
                        title_label = title_label.font_semibold();
                    }
                    rows.push(
                        div()
                            .id(ElementId::Name(selector.into()))
                            .debug_selector(move || selector.to_string())
                            .aria_label(title)
                            .h_flex()
                            .gap_2()
                            .items_center()
                            .p_2()
                            .rounded(cx.theme().radius)
                            .cursor_pointer()
                            .when(selected, |this| this.bg(cx.theme().muted))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                if disabled {
                                    return;
                                }
                                this_row.update(cx, |f, cx| {
                                    f.close_action = action;
                                    cx.notify();
                                });
                            })
                            .child(
                                div()
                                    .w(px(16.0))
                                    .h(px(16.0))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(if selected {
                                        cx.theme().primary
                                    } else {
                                        cx.theme().border
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(dot),
                            )
                            .child(
                                div().v_flex().child(title_label).child(
                                    Label::new(description)
                                        .text_sm()
                                        .text_color(cx.theme().muted_foreground),
                                ),
                            )
                            .into_any_element(),
                    );
                }
                div().v_flex().gap_1().w_full().children(rows)
            }),
        )
        .layout(Axis::Vertical)
        .disabled(!self.synced);
        let autostart_item = autostart_item.keywords(["startup & close", "startup", "close"]);
        let close_item = close_item.keywords(["startup & close", "startup"]);
        let startup_page = SettingPage::new("Startup & close")
            .resettable(false)
            .group(SettingGroup::new().items([autostart_item, auto_launch_item, close_item]));

        // --- Overlay ---
        let overlay_page =
            SettingPage::new("Overlay")
                .resettable(false)
                .group(SettingGroup::new().items([
                    input_item(
                        this.clone(),
                        "overlay",
                        "inactive_alpha",
                        "Inactive alpha",
                        self.fields.inactive_alpha.clone(),
                        true,
                    ),
                    input_item(
                        this.clone(),
                        "overlay",
                        "active_alpha",
                        "Active alpha",
                        self.fields.active_alpha.clone(),
                        true,
                    ),
                    input_item(
                        this.clone(),
                        "overlay",
                        "zone_tints",
                        "Zone tints (hex, comma separated)",
                        self.fields.zone_tints.clone(),
                        false,
                    ),
                ]));

        // --- Advanced ---
        let advanced_page =
            SettingPage::new("Advanced")
                .resettable(false)
                .group(SettingGroup::new().items([
                    input_item(
                        this.clone(),
                        "advanced",
                        "dwm_retries",
                        "DWM snap retries",
                        self.fields.dwm_retries.clone(),
                        true,
                    ),
                    input_item(
                        this.clone(),
                        "advanced",
                        "min_window_px",
                        "Minimum window px",
                        self.fields.min_window_px.clone(),
                        true,
                    ),
                    input_item(
                        this.clone(),
                        "advanced",
                        "app_list_cap",
                        "App list cap",
                        self.fields.app_list_cap.clone(),
                        true,
                    ),
                    input_item(
                        this.clone(),
                        "advanced",
                        "running_ttl",
                        "Running apps cache (s)",
                        self.fields.running_ttl.clone(),
                        true,
                    ),
                ]));

        Settings::new("zoneflow-settings")
            .state(self.settings_state())
            .with_group_variant(GroupBoxVariant::Fill)
            .pages([
                appearance_page,
                editor_page,
                snapping_page,
                startup_page,
                overlay_page,
                advanced_page,
            ])
            .into_any_element()
    }
}
