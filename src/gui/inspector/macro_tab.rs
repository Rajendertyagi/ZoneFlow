use crate::gui::widgets::EmptyState;

use super::*;

impl InspectorState {
    pub(crate) fn macro_tab(&self, zone: Option<&ZoneDto>) -> AnyElement {
        let Some(zone) = zone else {
            return EmptyState::new("No zone selected").into_any_element();
        };
        let zone_id = zone.id;
        let store = self.app_store.clone();
        let mut children: Vec<AnyElement> = Vec::new();
        children.push(switch_row(
            "insp-macro-enabled",
            "Enable macro",
            zone.macro_enabled,
            move |next, cx| {
                commit_via_store(&store, zone_id, cx, move |z| z.macro_enabled = next);
            },
        ));
        children.push(label_row("Trigger window title"));
        if let Some(input) = self.input(Field::TriggerTitle) {
            children.push(Input::new(input).into_any_element());
        }
        children.push(label_row("Keys (AHK syntax)"));
        if let Some(input) = self.input(Field::MacroText) {
            children.push(Input::new(input).into_any_element());
        }
        children.push(label_row("Key delay (ms)"));
        if let Some(input) = self.input(Field::KeyDelay) {
            children.push(Input::new(input).into_any_element());
        }
        div().v_flex().gap_1().children(children).into_any_element()
    }
}
