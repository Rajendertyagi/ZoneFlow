use crate::gui::widgets::EmptyState;

use super::*;

impl InspectorState {
    pub(crate) fn browser_tab(&self, zone: Option<&ZoneDto>) -> AnyElement {
        let Some(zone) = zone else {
            return EmptyState::new("No zone selected").into_any_element();
        };
        let zone_id = zone.id;
        let store = self.app_store.clone();
        div()
            .v_flex()
            .gap_1()
            .child(label_row("URL"))
            .child(Input::new(self.input(Field::Url).unwrap()))
            .child(label_row("Tab behavior"))
            .child(mode_row(
                "insp-tab-behavior",
                &[
                    ("Focus or new", "focus_or_new"),
                    ("Reuse blank", "reuse_blank"),
                    ("Ignore", "ignore"),
                ],
                match zone.tab_behavior {
                    TabBehavior::FocusOrNew => "focus_or_new",
                    TabBehavior::ReuseBlank => "reuse_blank",
                    TabBehavior::Ignore => "ignore",
                },
                move |value, cx| {
                    let behavior = match value {
                        "reuse_blank" => TabBehavior::ReuseBlank,
                        "ignore" => TabBehavior::Ignore,
                        _ => TabBehavior::FocusOrNew,
                    };
                    commit_via_store(&store, zone_id, cx, move |z| z.tab_behavior = behavior);
                },
            ))
            .into_any_element()
    }
}
