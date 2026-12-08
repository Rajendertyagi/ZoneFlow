use super::*;

impl SettingsForm {
    pub(crate) fn text_row(
        &self,
        key: &'static str,
        label: &'static str,
        input: &Entity<InputState>,
        cx: &App,
    ) -> Vec<AnyElement> {
        // No width cap (Task 5.4): the field flexes to the card edge
        // (720 column − 180 label − gaps − card padding ≈ 500px) so
        // long values (zone tints) fit at rest.
        let field_div = div()
            .debug_selector(move || format!("field-input-{label}"))
            .flex_1()
            .child(Input::new(input).disabled(!self.synced))
            .into_any_element();
        crate::gui::widgets::field_row(key, label, cx, field_div, self.field_errors.get(key))
    }

    pub(crate) fn number_row(
        &self,
        key: &'static str,
        label: &'static str,
        input: &Entity<InputState>,
        cx: &App,
    ) -> Vec<AnyElement> {
        let field_div = div()
            .w(px(crate::gui::metrics::FORM_NUMBER_W))
            .child(Input::new(input).disabled(!self.synced))
            .into_any_element();
        crate::gui::widgets::field_row(key, label, cx, field_div, self.field_errors.get(key))
    }
}
