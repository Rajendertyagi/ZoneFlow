use crate::api::dto::{
    DockSlotRuntimeDto, DockSlotStatusDto, DockStateDto, DockWindowCandidateDto, StateSnapshot,
    WindowIdentityDto,
};
use crate::core::config::{AppConfig, DockConfig, DockSlotConfig, DockTargetSpec};
use crate::core::dock::DockSide;
use crate::gui::dock::DockViewState;
use crate::gui::picker::{PickerState, PickerStores};
use crate::gui::state::{AppStore, EditorStore};
use gpui_kit::test::TestWindowExt;
use gpui_kit::{AppContext, Render, Window};

struct DockTestHost {
    dock: gpui_kit::Entity<DockViewState>,
    picker: gpui_kit::Entity<PickerState>,
    editor_store: gpui_kit::Entity<EditorStore>,
    snapshot: StateSnapshot,
}

impl Render for DockTestHost {
    fn render(
        &mut self,
        window: &mut Window,
        cx: &mut gpui_kit::Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        let snap = self.snapshot.clone();
        self.dock
            .update(cx, |d, cx| d.sync(Some(&snap), window, cx));
        self.dock.read(cx).render_view(
            self.dock.clone(),
            Some(&self.snapshot),
            self.picker.clone(),
            self.editor_store.clone(),
            cx,
        )
    }
}

#[gpui_kit::test]
fn dock_view_renders_slots_advanced_drawer_and_ambiguous_candidates(
    cx: &mut gpui_kit::TestAppContext,
) {
    let (_host, window) = cx.add_window_view(|window, cx| {
        gpui_kit::init(cx);
        let app_store = cx.new(|_| AppStore::new());
        let editor_store = cx.new(|_| EditorStore::new());
        let picker = cx.new(|cx| {
            PickerState::new(
                window,
                cx,
                PickerStores {
                    app_store: app_store.clone(),
                    editor_store: editor_store.clone(),
                },
            )
        });
        let dock = cx.new(|_| {
            let mut st = DockViewState::new();
            st.expanded_advanced.insert("s1".into());
            st
        });

        let mut cfg = AppConfig::default();
        cfg.dock = DockConfig {
            enabled: true,
            slots: vec![DockSlotConfig {
                id: "s1".into(),
                name: "Notes".into(),
                side: DockSide::Left,
                enabled: true,
                target: DockTargetSpec {
                    exe_path: "notepad.exe".into(),
                    ..DockTargetSpec::default()
                },
                ..DockSlotConfig::default()
            }],
            ..DockConfig::default()
        };
        let inner = crate::api::state::Inner::new(cfg);
        let mut snap = inner.state_snapshot(
            crate::core::contracts::dto::RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
            &std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            false,
        );
        snap.dock = DockStateDto {
            effective_runtime_enabled: true,
            slots: vec![DockSlotRuntimeDto {
                slot_id: "s1".into(),
                status: DockSlotStatusDto::Ambiguous,
                status_label: "Multiple matches".into(),
                effective_enabled: true,
                is_saved_slot: true,
                ambiguous_candidates: vec![DockWindowCandidateDto {
                    identity: WindowIdentityDto {
                        hwnd: 0x1234,
                        pid: 42,
                        process_creation_time: 100,
                        exe_path_normalized: "c:\\windows\\notepad.exe".into(),
                        class_name: "Notepad".into(),
                    },
                    exe_path: "C:\\Windows\\notepad.exe".into(),
                    title: "Todo.txt - Notepad".into(),
                    is_elevated: false,
                    is_minimized: false,
                    already_docked_slot_id: None,
                    already_managed_anchor_id: None,
                    matches_slot_target: true,
                    matches_anchor_target: false,
                }],
                ..DockSlotRuntimeDto::default()
            }],
            ..DockStateDto::default()
        };

        DockTestHost {
            dock,
            picker,
            editor_store,
            snapshot: snap,
        }
    });

    window.update(|window, cx| window.render_frame(cx));
}
