use super::*;

/// Editor-local UI state that must survive window minimize/recreate.
pub struct EditorStore {
    /// Last requested view (tray focus target; full navigation lands in
    /// Phase 2).
    pub view: View,
    /// "Remember this choice" in the close dialog.
    pub close_remember: bool,
    /// Zone the assign picker is open for (`None` = closed).
    pub picker_zone: Option<i32>,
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
}

impl EditorStore {
    pub fn new() -> Self {
        Self {
            view: View::Editor,
            close_remember: false,
            picker_zone: None,
            wizard_open: false,
            wizard_template: TemplateId::Duo,
            wizard_cols: 2,
            wizard_rows: 2,
            wizard_replace: true,
            wizard_busy: false,
            appearance: crate::gui::theme::load_preference(),
        }
    }
}

impl Default for EditorStore {
    fn default() -> Self {
        Self::new()
    }
}
