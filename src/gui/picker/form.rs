use super::*;

impl PickerState {
    pub(crate) fn browse(cx: &mut App, target: BrowseTarget, picker: Entity<PickerState>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |cx| {
            let picked = match rx.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                _ => None,
            };
            let Some(path) = picked else {
                return;
            };
            let display_path = path.display().to_string();
            picker.update(cx, |this, cx| match target {
                BrowseTarget::App => {
                    let is_exe = path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
                        && path.is_file();
                    if !is_exe {
                        this.browse_error = Some("Pick an existing .exe file".to_string());
                        cx.notify();
                        return;
                    }
                    let exe = path
                        .file_name()
                        .map(|f| f.to_string_lossy().to_string())
                        .unwrap_or_default();
                    let label = crate::core::contracts::app_text::clean_label(&exe);
                    let entry = AppEntryDto {
                        id: crate::core::contracts::app_text::identity_key(&exe, &display_path),
                        label: label.clone(),
                        exe: exe.clone(),
                        path: display_path.clone(),
                    };
                    this.pending_override = Some((exe, display_path.clone()));
                    this.pending_label = Some(label);
                    this.apps = vec![entry.clone()];
                    this.apps_rev += 1;
                    this.selected = Some(entry);
                    this.browse_error = None;
                    cx.notify();
                }
                BrowseTarget::Launcher => {
                    if crate::core::engine_core::validate_script_path(&display_path).is_err() {
                        this.browse_error =
                            Some("Launcher must be an existing .bat/.cmd".to_string());
                    } else {
                        this.pending_launcher = Some(display_path);
                        this.browse_error = None;
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

#[derive(Clone, Copy)]
pub(crate) enum BrowseTarget {
    App,
    Launcher,
}
