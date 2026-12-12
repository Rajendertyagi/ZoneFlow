use crate::gui::widgets::EmptyState;

use super::*;

impl InspectorState {
    pub(crate) fn process_tab(&self, zone: Option<&ZoneDto>, cx: &App) -> AnyElement {
        let Some(zone) = zone else {
            return EmptyState::new("No zone selected").into_any_element();
        };
        let mut children: Vec<AnyElement> = Vec::new();
        children.push(Label::new(format!("Zone {} · {}", zone.id, zone.label)).into_any_element());
        children.push(label_row("Label"));
        if let Some(input) = self.input(Field::Label) {
            children.push(Input::new(input).into_any_element());
        }
        children.push(label_row("Gap (0–20 px)"));
        if let Some(input) = self.input(Field::Gap) {
            children.push(Input::new(input).into_any_element());
        }
        {
            let gap_input = self.input(Field::Gap).cloned();
            children.push(
                Button::new("insp-gap-apply-all")
                    .label("Apply to all zones")
                    .on_click(move |_, _, cx| {
                        let Some(gap_input) = gap_input.clone() else {
                            return;
                        };
                        apply_gap_to_all(&gap_input, cx);
                    })
                    .into_any_element(),
            );
        }
        children.push(readonly_row("Executable", &zone.exe));
        children.push(readonly_row("Full path", &zone.path));

        let zone_id = zone.id;
        let editor_store = self.editor_store.clone();
        children.push(
            Button::new("insp-assign")
                .label("Assign app…")
                .on_click(move |_, _, cx| {
                    editor_store.update(cx, |e, cx| {
                        e.picker_zone = Some(zone_id);
                        cx.notify();
                    });
                })
                .into_any_element(),
        );

        children.push(label_row("Launcher script (.bat/.cmd)"));
        if let Some(input) = self.input(Field::LauncherPath) {
            children.push(Input::new(input).into_any_element());
        }
        children.push(switch_row(
            "insp-launcher-console",
            "Show console when running script",
            zone.launcher_show_console,
            {
                let store = self.app_store.clone();
                move |next, cx| {
                    commit_via_store(&store, zone_id, cx, move |z| z.launcher_show_console = next);
                }
            },
        ));

        children.push(label_row("Launch mode"));
        children.push(mode_row(
            "insp-mode",
            &[("Launch", "launch"), ("Attach", "attach")],
            match zone.launch_mode {
                LaunchMode::Launch => "launch",
                LaunchMode::Attach => "attach",
            },
            {
                let store = self.app_store.clone();
                move |value, cx| {
                    let mode = if value == "attach" {
                        LaunchMode::Attach
                    } else {
                        LaunchMode::Launch
                    };
                    commit_via_store(&store, zone_id, cx, move |z| z.launch_mode = mode);
                }
            },
        ));

        children.push(label_row("Window title match"));
        if let Some(input) = self.input(Field::TitleMatch) {
            children.push(Input::new(input).into_any_element());
        }
        children.push(label_row("Notes"));
        if let Some(input) = self.input(Field::Notes) {
            children.push(Input::new(input).into_any_element());
        }
        children.push(
            Button::new("insp-unassign")
                .label("Remove assignment")
                .disabled(zone.exe.is_empty())
                .on_click(move |_, _, cx| {
                    crate::gui::commands::run_command(
                        cx,
                        CommandPayload::ZoneUnassign { id: zone_id },
                        "unassign app",
                    );
                })
                .into_any_element(),
        );
        let _ = cx;
        div().v_flex().gap_1().children(children).into_any_element()
    }
}
