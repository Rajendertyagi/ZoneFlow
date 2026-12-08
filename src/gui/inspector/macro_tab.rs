use crate::gui::widgets::EmptyState;

use super::*;

impl InspectorState {
    pub(crate) fn macro_tab(&self, zone: Option<&ZoneDto>) -> AnyElement {
        let Some(zone) = zone else {
            return EmptyState::new("No zone selected").into_any_element();
        };
        let zone_id = zone.id;
        let store = self.app_store.clone();
        div()
            .v_flex()
            .gap_1()
            .child(switch_row(
                "insp-macro-enabled",
                "Enable macro",
                zone.macro_enabled,
                move |next, cx| {
                    commit_via_store(&store, zone_id, cx, move |z| z.macro_enabled = next);
                },
            ))
            .child(label_row("Trigger window title"))
            .child(Input::new(self.input(Field::TriggerTitle).unwrap()))
            .child(label_row("Keys (AHK syntax)"))
            .child(Input::new(self.input(Field::MacroText).unwrap()))
            .child(label_row("Key delay (ms)"))
            .child(Input::new(self.input(Field::KeyDelay).unwrap()))
            .into_any_element()
    }
}
