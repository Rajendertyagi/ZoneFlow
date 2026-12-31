use super::*;

/// Target for the shared application/window picker dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerTarget {
    Zone(i32),
    DockTarget(String),
    DockLiveWindow(String),
    DockAnchorTarget(String),
    DockAnchorLiveWindow(String),
    DockCaptureWindow(String),
}

/// Editor-local UI state that must survive window minimize/recreate.
pub struct EditorStore {
    /// Last requested view (tray focus target; full navigation lands in
    /// Phase 2).
    pub view: View,
    /// "Remember this choice" in the close dialog.
    pub close_remember: bool,
    /// Zone the assign picker is open for (`None` = closed; legacy shorthand for `PickerTarget::Zone`).
    pub picker_zone: Option<i32>,
    /// Generalized picker target (zone, dock slot target, or live dock window).
    pub picker_target: Option<PickerTarget>,
    /// Layout wizard open state and its local selections.
    pub wizard_open: bool,
    pub wizard_template: TemplateId,
    pub wizard_cols: u32,
    pub wizard_rows: u32,
    pub wizard_replace: bool,
    /// A template apply sequence is running (guards double-apply).
    pub wizard_busy: bool,
    /// Appearance preference (persisted in `appearance.json`, independent
    /// of the workspace draft).
    pub appearance: crate::gui::theme::AppearancePreference,
    /// Inspector user preference (Task F8): the caption-bar toggle.
    /// Session-only (not persisted), like other view state.
    pub inspector_open: bool,
    /// Force-open override (Task F8): set when the user explicitly
    /// opens the inspector below the auto-collapse breakpoint; cleared
    /// when the window crosses back above it.
    pub inspector_override: bool,
    /// Add-custom-app dialog open (Task F9).
    pub custom_app_open: bool,
}

impl EditorStore {
    pub fn new() -> Self {
        Self {
            view: View::Editor,
            close_remember: false,
            picker_zone: None,
            picker_target: None,
            wizard_open: false,
            wizard_template: TemplateId::Duo,
            wizard_cols: 2,
            wizard_rows: 2,
            wizard_replace: true,
            wizard_busy: false,
            appearance: crate::gui::theme::load_preference(),
            inspector_open: true,
            inspector_override: false,
            custom_app_open: false,
        }
    }

    pub fn effective_picker_target(&self) -> Option<PickerTarget> {
        self.picker_target
            .clone()
            .or_else(|| self.picker_zone.map(PickerTarget::Zone))
    }
}

impl Default for EditorStore {
    fn default() -> Self {
        Self::new()
    }
}
