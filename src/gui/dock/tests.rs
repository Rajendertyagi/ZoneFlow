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

#[test]
fn m3b_seed_placement_and_normalize_validate_strict() {
    use crate::core::config::{
        AppAnchorConfig, AppAnchorMode, DockAnchorRef, DockConfig, DockLength, DockPlacement,
        DockSlotConfig, EdgeRelation, RelativeDestination, RelativeGeometry,
    };
    use crate::gui::dock::placement::{
        apply_9point_preset, format_monitor_label, normalize_placement_for_anchor_mode,
        parse_dock_length, parse_dock_offset, placement_compatible_with_anchor_mode,
        seed_placement_for_mode, PlacementMode,
    };
    use crate::gui::dock::CachedMonitorDto;

    let observe_anchor = AppAnchorConfig {
        id: "a-obs".into(),
        name: "Browser".into(),
        mode: AppAnchorMode::Observe,
        ..AppAnchorConfig::default()
    };
    let makeroom_anchor = AppAnchorConfig {
        id: "a-mr".into(),
        name: "Editor".into(),
        mode: AppAnchorMode::MakeRoom,
        ..AppAnchorConfig::default()
    };

    // Every seeded mode must pass DockConfig::validate_strict().
    for (mode, anchors) in [
        (PlacementMode::ScreenEdge, vec![]),
        (PlacementMode::Monitor, vec![]),
        (PlacementMode::App, vec![observe_anchor.clone()]),
        (PlacementMode::App, vec![makeroom_anchor.clone()]),
    ] {
        let p = seed_placement_for_mode(mode, &anchors);
        let cfg = DockConfig {
            enabled: true,
            app_anchors: anchors,
            slots: vec![DockSlotConfig {
                id: "s1".into(),
                name: "Slot 1".into(),
                placement: p,
                ..DockSlotConfig::default()
            }],
            ..DockConfig::default()
        };
        assert!(
            cfg.validate_strict().is_ok(),
            "seeded mode {mode:?} failed validate_strict: {:?}",
            cfg.validate_strict()
        );
    }

    // Observe -> MakeRoom normalization forces Inside + Stretch + AnchorMonitor while preserving side/thickness.
    let obs_p = seed_placement_for_mode(PlacementMode::App, std::slice::from_ref(&observe_anchor));
    assert!(!placement_compatible_with_anchor_mode(
        &obs_p,
        AppAnchorMode::MakeRoom
    ));
    let norm_mr =
        normalize_placement_for_anchor_mode(&obs_p, &makeroom_anchor.id, AppAnchorMode::MakeRoom);
    assert!(placement_compatible_with_anchor_mode(
        &norm_mr,
        AppAnchorMode::MakeRoom
    ));
    match &norm_mr {
        DockPlacement::Relative {
            anchor: DockAnchorRef::App { anchor_id },
            geometry:
                RelativeGeometry::Edge {
                    relation: EdgeRelation::Inside,
                    ..
                },
            destination: RelativeDestination::AnchorMonitor,
            ..
        } => assert_eq!(anchor_id, "a-mr"),
        other => panic!("unexpected MakeRoom normalization: {other:?}"),
    }

    // MakeRoom -> Observe normalization switches Inside -> Outside.
    let norm_obs =
        normalize_placement_for_anchor_mode(&norm_mr, &observe_anchor.id, AppAnchorMode::Observe);
    assert!(placement_compatible_with_anchor_mode(
        &norm_obs,
        AppAnchorMode::Observe
    ));

    // 9-point preset + tolerant numeric parsing
    let free = RelativeGeometry::Free {
        anchor_point: crate::core::config::PointFraction { x: 0.0, y: 0.0 },
        self_point: crate::core::config::PointFraction { x: 0.0, y: 0.0 },
        offset_x: crate::core::config::DockOffset::Px(0),
        offset_y: crate::core::config::DockOffset::Px(0),
        width: DockLength::Px(320),
        height: DockLength::Px(400),
        allow_overlap: true,
    };
    let center = apply_9point_preset(4, &free).expect("center preset");
    match center {
        RelativeGeometry::Free {
            anchor_point,
            self_point,
            ..
        } => {
            assert!((anchor_point.x - 0.5).abs() < 0.001);
            assert!((self_point.y - 0.5).abs() < 0.001);
        }
        _ => panic!("expected Free"),
    }
    assert_eq!(parse_dock_length("320px", false), Some(DockLength::Px(320)));
    assert_eq!(
        parse_dock_length("25%", false),
        Some(DockLength::Percent(25.0))
    );
    assert_eq!(parse_dock_length("abc", false), None);
    assert_eq!(
        parse_dock_offset("-12px", false),
        Some(crate::core::config::DockOffset::Px(-12))
    );

    // Monitor label uses CCD friendly_name when present, else resolution + szDevice fallback.
    let with_friendly = CachedMonitorDto {
        display_name: "\\\\.\\DISPLAY1".into(),
        friendly_name: Some("Dell U2723QE".into()),
        is_primary: true,
        work_area: crate::api::dto::RectDto {
            x: 0,
            y: 0,
            w: 2560,
            h: 1400,
        },
        monitor_rect: crate::api::dto::RectDto {
            x: 0,
            y: 0,
            w: 2560,
            h: 1440,
        },
    };
    assert_eq!(
        format_monitor_label(&with_friendly),
        "Dell U2723QE (2560×1400) · Primary"
    );
    let fallback = CachedMonitorDto {
        friendly_name: None,
        is_primary: false,
        ..with_friendly
    };
    assert_eq!(
        format_monitor_label(&fallback),
        "2560×1400 (\\\\.\\DISPLAY1)"
    );
}

#[test]
fn m3b_preview_scene_negative_coords_makeroom_and_errors() {
    use crate::core::config::{AppAnchorConfig, AppAnchorMode, DockPlacement};
    use crate::gui::dock::placement::{seed_placement_for_mode, PlacementMode};
    use crate::gui::dock::preview::{build_preview_scene, PreviewRectKind};
    use crate::gui::dock::CachedMonitorDto;

    let mr_anchor = AppAnchorConfig {
        id: "mr-1".into(),
        name: "IDE".into(),
        mode: AppAnchorMode::MakeRoom,
        ..AppAnchorConfig::default()
    };
    let mut cfg = AppConfig::default();
    cfg.dock = DockConfig {
        enabled: true,
        app_anchors: vec![mr_anchor.clone()],
        slots: vec![
            DockSlotConfig {
                id: "mr-slot-1".into(),
                name: "Terminal".into(),
                enabled: true,
                placement: seed_placement_for_mode(PlacementMode::App, &[mr_anchor]),
                ..DockSlotConfig::default()
            },
            DockSlotConfig {
                id: "dangling-slot".into(),
                name: "Broken".into(),
                enabled: true,
                placement: DockPlacement::Relative {
                    anchor: crate::core::config::DockAnchorRef::App {
                        anchor_id: "missing-anchor".into(),
                    },
                    geometry: crate::core::config::RelativeGeometry::Edge {
                        side: DockSide::Right,
                        relation: crate::core::config::EdgeRelation::Outside,
                        thickness: crate::core::config::DockLength::Px(300),
                        span: crate::core::config::EdgeSpan::Stretch,
                        alignment: crate::core::config::EdgeAlignment::Center,
                        along_offset: crate::core::config::DockOffset::Px(0),
                        gap: crate::core::config::DockLength::Px(0),
                    },
                    destination: crate::core::config::RelativeDestination::AnchorMonitor,
                    min_width_px: 120,
                    min_height_px: 120,
                    hide_with_target: false,
                    on_anchor_maximize:
                        crate::core::config::AnchorMaximizePolicy::YieldWhileMaximized,
                },
                ..DockSlotConfig::default()
            },
        ],
        ..DockConfig::default()
    };
    let inner = crate::api::state::Inner::new(cfg);
    let snap = inner.state_snapshot(
        crate::api::dto::RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        },
        &std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        false,
    );

    let monitors = vec![
        CachedMonitorDto {
            display_name: "\\\\.\\DISPLAY2".into(),
            friendly_name: Some("Left Monitor".into()),
            is_primary: false,
            work_area: crate::api::dto::RectDto {
                x: -1920,
                y: 0,
                w: 1920,
                h: 1080,
            },
            monitor_rect: crate::api::dto::RectDto {
                x: -1920,
                y: 0,
                w: 1920,
                h: 1080,
            },
        },
        CachedMonitorDto {
            display_name: "\\\\.\\DISPLAY1".into(),
            friendly_name: Some("Primary".into()),
            is_primary: true,
            work_area: crate::api::dto::RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
            monitor_rect: crate::api::dto::RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
        },
    ];

    let scene = build_preview_scene(&snap, &monitors);
    assert_eq!(scene.union_bounds.x, -1920);
    assert_eq!(scene.union_bounds.w, 3840);
    assert!(scene
        .items
        .iter()
        .any(|i| i.kind == PreviewRectKind::MakeRoomInterior));
    assert!(scene
        .items
        .iter()
        .any(|i| i.kind == PreviewRectKind::MakeRoomCompanion));
    assert!(
        !scene.errors.is_empty(),
        "dangling anchor should surface error"
    );

    // Empty cached_monitors falls back to synthetic primary monitor.
    let synth = build_preview_scene(&snap, &[]);
    assert_eq!(synth.monitors.len(), 1);
}

#[gpui_kit::test]
fn m3b_dock_view_lazy_relative_inputs_diagnostic_banners_and_readonly_save(
    cx: &mut gpui_kit::TestAppContext,
) {
    use crate::core::config::{AppAnchorConfig, AppAnchorMode, DockPlacement};
    use crate::gui::commands::can_save;
    use crate::gui::dock::placement::{seed_placement_for_mode, PlacementMode};

    let (host, window) = cx.add_window_view(|window, cx| {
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
        let dock = cx.new(|_| DockViewState::new());

        let anchor = AppAnchorConfig {
            id: "a1".into(),
            name: "Browser".into(),
            mode: AppAnchorMode::Observe,
            ..AppAnchorConfig::default()
        };
        let mut cfg = AppConfig::default();
        cfg.dock = DockConfig {
            enabled: true,
            app_anchors: vec![anchor.clone()],
            slots: vec![
                DockSlotConfig {
                    id: "s-se".into(),
                    name: "Edge Slot".into(),
                    placement: DockPlacement::ScreenEdge,
                    ..DockSlotConfig::default()
                },
                DockSlotConfig {
                    id: "s-rel".into(),
                    name: "Rel Slot".into(),
                    placement: seed_placement_for_mode(PlacementMode::App, &[anchor]),
                    ..DockSlotConfig::default()
                },
            ],
            ..DockConfig::default()
        };
        let inner = crate::api::state::Inner::new(cfg);
        let mut snap = inner.state_snapshot(
            crate::api::dto::RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
            &std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            false,
        );
        snap.draft.future_schema_readonly = true;
        snap.dock.future_schema_readonly = true;
        snap.dock.dpi_awareness_verified = false;
        snap.dock.wts_registration_degraded = true;
        snap.dock.topology_settling = true;

        assert!(!can_save(Some(&snap)));

        DockTestHost {
            dock,
            picker,
            editor_store,
            snapshot: snap,
        }
    });

    window.update(|window, cx| window.render_frame(cx));

    // Lazy RelativeSlotInputs: None for ScreenEdge, Some for Relative.
    window.update(|_window, cx| {
        let h = host.read(cx);
        let d = h.dock.read(cx);
        assert!(d.slot_inputs["s-se"].relative_inputs.is_none());
        assert!(d.slot_inputs["s-rel"].relative_inputs.is_some());
        assert!(d.anchor_inputs.contains_key("a1"));
    });

    // Switching s-rel back to ScreenEdge lazily drops its RelativeSlotInputs.
    window.update(|window, cx| {
        host.update(cx, |h, _| {
            h.snapshot.draft.dock.slots[1].placement = DockPlacement::ScreenEdge;
            h.snapshot.draft.future_schema_readonly = false;
            h.snapshot.dock.future_schema_readonly = false;
            assert!(can_save(Some(&h.snapshot)));
        });
        window.render_frame(cx);
        let h = host.read(cx);
        let d = h.dock.read(cx);
        assert!(d.slot_inputs["s-rel"].relative_inputs.is_none());
    });
}

#[gpui_kit::test]
fn m3b_picker_anchor_and_minimized_capture_window_rendering(cx: &mut gpui_kit::TestAppContext) {
    use crate::gui::state::PickerTarget;

    let (_host, window) = cx.add_window_view(|window, cx| {
        gpui_kit::init(cx);
        let app_store = cx.new(|_| AppStore::new());
        let editor_store = cx.new(|_| {
            let mut e = EditorStore::new();
            e.picker_target = Some(PickerTarget::DockCaptureWindow("s1".into()));
            e
        });
        let picker = cx.new(|cx| {
            let mut p = PickerState::new(
                window,
                cx,
                PickerStores {
                    app_store: app_store.clone(),
                    editor_store: editor_store.clone(),
                },
            );
            p.target = Some(PickerTarget::DockCaptureWindow("s1".into()));
            p.selected_window = Some(DockWindowCandidateDto {
                identity: WindowIdentityDto {
                    hwnd: 0x5555,
                    pid: 77,
                    process_creation_time: 100,
                    exe_path_normalized: "c:\\app.exe".into(),
                    class_name: "AppWnd".into(),
                },
                exe_path: "C:\\app.exe".into(),
                title: "Minimized App".into(),
                is_elevated: false,
                is_minimized: true,
                already_docked_slot_id: None,
                already_managed_anchor_id: None,
                matches_slot_target: true,
                matches_anchor_target: false,
            });
            p
        });
        let dock = cx.new(|_| DockViewState::new());
        let inner = crate::api::state::Inner::new(AppConfig::default());
        let snap = inner.state_snapshot(
            crate::api::dto::RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
            &std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            false,
        );
        DockTestHost {
            dock,
            picker,
            editor_store,
            snapshot: snap,
        }
    });

    window.update(|window, cx| window.render_frame(cx));
}

#[test]
fn m3b_monitors_fetch_anti_loop_and_wire_contract() {
    use crate::gui::dock::MonitorsListResponseDto;

    let mut d = DockViewState::new();
    assert!(d.should_fetch_monitors(7));

    // In-flight suppresses duplicate fetch for the same or any gen.
    d.monitors_loading = true;
    assert!(!d.should_fetch_monitors(7));
    d.monitors_loading = false;

    // Failed generation suppresses retry loop until topology_gen advances or user clicks Refresh.
    d.monitors_failed_gen = Some(7);
    assert!(!d.should_fetch_monitors(7));
    assert!(d.should_fetch_monitors(8));

    // Fetched generation suppresses repeat fetch until topology_gen advances.
    d.monitors_failed_gen = None;
    d.monitors_fetched_gen = Some(8);
    assert!(!d.should_fetch_monitors(8));
    assert!(d.should_fetch_monitors(9));

    // Verify wire contract from backend `CommandPayload::MonitorsList` deserializes cleanly.
    let wire = serde_json::json!({
        "ok": true,
        "topology_gen": 9,
        "monitors": [{
            "display_name": "\\\\.\\DISPLAY1",
            "friendly_name": "DELL U2723QE",
            "monitor_rect": { "x": 0, "y": 0, "w": 2560, "h": 1440 },
            "work_area": { "x": 0, "y": 0, "w": 2560, "h": 1400 },
            "is_primary": true
        }]
    });
    let parsed: MonitorsListResponseDto =
        serde_json::from_value(wire).expect("MonitorsList wire payload must deserialize");
    assert_eq!(parsed.topology_gen, 9);
    assert_eq!(parsed.monitors.len(), 1);
    assert_eq!(
        parsed.monitors[0].friendly_name.as_deref(),
        Some("DELL U2723QE")
    );
    assert_eq!(parsed.monitors[0].monitor_rect.w, 2560);

    // apply_monitors_response stores parsed.topology_gen directly and rejects stale responses.
    assert!(d.apply_monitors_response(parsed.clone()));
    assert_eq!(d.monitors_fetched_gen, Some(9));
    assert_eq!(d.monitors.len(), 1);

    let stale = MonitorsListResponseDto {
        topology_gen: 8,
        monitors: vec![],
    };
    assert!(!d.apply_monitors_response(stale));
    assert_eq!(d.monitors_fetched_gen, Some(9));
    assert_eq!(d.monitors.len(), 1);
}

#[test]
fn m3b_readonly_save_guard_covers_draft_and_dock_flags() {
    use crate::gui::commands::can_save;

    let inner = crate::api::state::Inner::new(AppConfig::default());
    let mut snap = inner.state_snapshot(
        crate::api::dto::RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        },
        &std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        false,
    );
    assert!(can_save(None));
    assert!(can_save(Some(&snap)));

    snap.draft.future_schema_readonly = true;
    assert!(!can_save(Some(&snap)));

    snap.draft.future_schema_readonly = false;
    snap.dock.future_schema_readonly = true;
    assert!(!can_save(Some(&snap)));

    snap.dock.future_schema_readonly = false;
    assert!(can_save(Some(&snap)));
}

#[test]
fn m3b_audit_preview_union_bounds_includes_observe_outside_monitor() {
    use crate::api::dto::RectDto;
    use crate::core::config::{
        AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, DockAnchorRef, DockConfig,
        DockLength, DockOffset, DockPlacement, DockSlotConfig, EdgeAlignment, EdgeRelation,
        EdgeSpan, RelativeDestination, RelativeGeometry,
    };
    use crate::core::contracts::dto::{DockAnchorRuntimeDto, DockAnchorStatusDto};
    use crate::core::dock::DockSide;
    use crate::gui::dock::preview::build_preview_scene;

    let anchor = AppAnchorConfig {
        id: "obs-1".into(),
        name: "Browser".into(),
        mode: AppAnchorMode::Observe,
        ..AppAnchorConfig::default()
    };
    // Place an Observe companion Outside Right of an anchor near the right monitor edge so the
    // solved companion extends past x = 1920.
    let slot = DockSlotConfig {
        id: "s-obs".into(),
        name: "Outside Companion".into(),
        enabled: true,
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "obs-1".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Outside,
                thickness: DockLength::Px(320),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Start,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(8),
            },
            destination: RelativeDestination::AnyWorkArea,
            min_width_px: 120,
            min_height_px: 120,
            hide_with_target: true,
            on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
        },
        ..DockSlotConfig::default()
    };

    let mut cfg = AppConfig::default();
    cfg.dock = DockConfig {
        app_anchors: vec![anchor],
        slots: vec![slot],
        ..DockConfig::default()
    };
    let inner = crate::api::state::Inner::new(cfg);
    let mut snap = inner.state_snapshot(
        RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        },
        &std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        false,
    );
    snap.dock.anchors = vec![DockAnchorRuntimeDto {
        anchor_id: "obs-1".into(),
        status: DockAnchorStatusDto::Bound,
        status_label: "Bound".into(),
        observed_rect: Some(RectDto {
            x: 1700,
            y: 100,
            w: 500,
            h: 600,
        }),
        ..DockAnchorRuntimeDto::default()
    }];

    let scene = build_preview_scene(&snap, &[]);
    // Observe anchor right edge is 2200, companion extends further; union_bounds must cover all items.
    for item in &scene.items {
        assert!(
            item.rect.x >= scene.union_bounds.x,
            "item left {} clipped by union_bounds.x {}",
            item.rect.x,
            scene.union_bounds.x
        );
        assert!(
            item.rect.x + item.rect.w <= scene.union_bounds.x + scene.union_bounds.w,
            "item right {} clipped by union_bounds right {}",
            item.rect.x + item.rect.w,
            scene.union_bounds.x + scene.union_bounds.w
        );
    }
    assert!(scene.union_bounds.w > 1920);
}

#[gpui_kit::test]
fn m3b_audit_anchor_ambiguity_incompat_min_size_and_pause_banners(
    cx: &mut gpui_kit::TestAppContext,
) {
    use crate::api::dto::RectDto;
    use crate::core::config::{AppAnchorConfig, AppAnchorMode, DockConfig, DockSlotConfig};
    use crate::core::contracts::dto::{DockAnchorRuntimeDto, DockAnchorStatusDto};
    use crate::gui::dock::placement::{seed_placement_for_mode, PlacementMode};

    let (host, window) = cx.add_window_view(|window, cx| {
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
        let dock = cx.new(|_| DockViewState::new());

        let obs_anchor = AppAnchorConfig {
            id: "a1".into(),
            name: "Main App".into(),
            mode: AppAnchorMode::Observe,
            min_target_width_px: 520,
            min_target_height_px: 380,
            ..AppAnchorConfig::default()
        };
        // Seed placement for Observe, then flip anchor to MakeRoom to trigger incompatibility banner.
        let slot_placement =
            seed_placement_for_mode(PlacementMode::App, std::slice::from_ref(&obs_anchor));
        let mut mr_anchor = obs_anchor;
        mr_anchor.mode = AppAnchorMode::MakeRoom;

        let mut cfg = AppConfig::default();
        cfg.dock = DockConfig {
            app_anchors: vec![mr_anchor],
            slots: vec![DockSlotConfig {
                id: "s-incompat".into(),
                name: "Incompat Slot".into(),
                placement: slot_placement,
                ..DockSlotConfig::default()
            }],
            ..DockConfig::default()
        };
        let inner = crate::api::state::Inner::new(cfg);
        let mut snap = inner.state_snapshot(
            RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
            &std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            false,
        );
        snap.dock.system_suspended = true;
        snap.dock.session_locked = true;
        snap.dock.anchors = vec![DockAnchorRuntimeDto {
            anchor_id: "a1".into(),
            status: DockAnchorStatusDto::Ambiguous,
            status_label: "Multiple matches".into(),
            ambiguous_candidates: vec![DockWindowCandidateDto {
                identity: WindowIdentityDto {
                    hwnd: 0xABCD,
                    pid: 88,
                    process_creation_time: 200,
                    exe_path_normalized: "c:\\app.exe".into(),
                    class_name: "MainWnd".into(),
                },
                exe_path: "C:\\app.exe".into(),
                title: "Main Window 1".into(),
                is_elevated: false,
                is_minimized: false,
                already_docked_slot_id: None,
                already_managed_anchor_id: None,
                matches_slot_target: false,
                matches_anchor_target: true,
            }],
            ..DockAnchorRuntimeDto::default()
        }];

        DockTestHost {
            dock,
            picker,
            editor_store,
            snapshot: snap,
        }
    });

    window.update(|window, cx| window.render_frame(cx));

    window.update(|_window, cx| {
        let h = host.read(cx);
        let d = h.dock.read(cx);
        let inputs = &d.anchor_inputs["a1"];
        assert_eq!(inputs.min_target_width_px.read(cx).value(), "520");
        assert_eq!(inputs.min_target_height_px.read(cx).value(), "380");
    });
}

#[test]
fn monitors_refetch_tracks_topology_advancement_during_inflight_fetch() {
    use crate::gui::dock::MonitorsListResponseDto;

    let mut st = DockViewState::new();
    // Simulate in-flight fetch started for topology_gen = 1, while topology advances to 2.
    st.monitors_loading = true;
    st.monitors_requested_gen = Some(2);
    assert!(!st.should_fetch_monitors(2));

    // Old gen 1 response arrives and completes.
    st.monitors_loading = false;
    assert!(st.apply_monitors_response(MonitorsListResponseDto {
        topology_gen: 1,
        monitors: Vec::new(),
    }));
    // Completion must detect pending follow-up fetch for gen 2.
    assert_eq!(st.pending_monitors_refetch_gen(1), Some(2));
    assert!(st.should_fetch_monitors(2));

    // Once gen 2 arrives, no further refetch is scheduled.
    assert!(st.apply_monitors_response(MonitorsListResponseDto {
        topology_gen: 2,
        monitors: Vec::new(),
    }));
    assert_eq!(st.pending_monitors_refetch_gen(2), None);
    assert!(!st.should_fetch_monitors(2));

    // Loop guard: if in-flight fetch was already for gen 3 and backend returned gen 2,
    // do not spin in an infinite refetch loop.
    st.monitors_requested_gen = Some(3);
    assert_eq!(st.pending_monitors_refetch_gen(3), None);
}

#[test]
fn preview_scene_resolves_on_attach_monitor_using_runtime_resolved_monitor() {
    use crate::api::dto::RectDto;
    use crate::core::config::{
        AnchorMaximizePolicy, DockAnchorRef, DockLength, DockOffset, DockPlacement, EdgeAlignment,
        EdgeRelation, EdgeSpan, MonitorSelector, RelativeDestination, RelativeGeometry,
    };
    use crate::gui::dock::preview::{build_preview_scene, PreviewRectKind};
    use crate::gui::dock::CachedMonitorDto;

    let monitors = vec![
        CachedMonitorDto {
            display_name: r"\\.\DISPLAY1".into(),
            friendly_name: Some("Primary".into()),
            monitor_rect: RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
            work_area: RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1040,
            },
            is_primary: true,
        },
        CachedMonitorDto {
            display_name: r"\\.\DISPLAY2".into(),
            friendly_name: Some("Secondary".into()),
            monitor_rect: RectDto {
                x: 1920,
                y: 0,
                w: 1920,
                h: 1080,
            },
            work_area: RectDto {
                x: 1920,
                y: 0,
                w: 1920,
                h: 1040,
            },
            is_primary: false,
        },
    ];

    let mut cfg = AppConfig::default();
    cfg.dock = DockConfig {
        slots: vec![DockSlotConfig {
            id: "s-on-attach".into(),
            name: "OnAttach Slot".into(),
            placement: DockPlacement::Relative {
                anchor: DockAnchorRef::Monitor {
                    selector: MonitorSelector::OnAttach,
                },
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Right,
                    relation: EdgeRelation::Inside,
                    thickness: DockLength::Px(400),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Center,
                    along_offset: DockOffset::Px(0),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 200,
                min_height_px: 200,
                hide_with_target: false,
                on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
            },
            ..DockSlotConfig::default()
        }],
        ..DockConfig::default()
    };

    let inner = crate::api::state::Inner::new(cfg);
    let mut snap = inner.state_snapshot(
        RectDto {
            x: 0,
            y: 0,
            w: 1920,
            h: 1080,
        },
        &std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        false,
    );

    // Without resolved_monitor, OnAttach is unbound and reports an error.
    let unbound = build_preview_scene(&snap, &monitors);
    assert!(
        !unbound.errors.is_empty(),
        "unbound OnAttach slot should report preview error"
    );

    // With runtime resolved_monitor = DISPLAY2, OnAttach resolves cleanly on DISPLAY2.
    snap.dock.slots = vec![DockSlotRuntimeDto {
        slot_id: "s-on-attach".into(),
        resolved_monitor: Some(r"\\.\DISPLAY2".into()),
        ..DockSlotRuntimeDto::default()
    }];
    let bound = build_preview_scene(&snap, &monitors);
    assert!(
        bound.errors.is_empty(),
        "bound OnAttach slot should resolve without error, got: {:?}",
        bound.errors
    );
    let item = bound
        .items
        .iter()
        .find(|i| i.kind == PreviewRectKind::MonitorRelative && i.label == "OnAttach Slot")
        .expect("resolved OnAttach preview item");
    assert!(
        item.rect.x >= 1920,
        "resolved OnAttach rect should be placed on DISPLAY2 (x >= 1920), got {:?}",
        item.rect
    );
}

#[gpui_kit::test]
fn dock_view_renders_reselect_action_for_disconnected_fixed_monitor(
    cx: &mut gpui_kit::TestAppContext,
) {
    use crate::api::dto::RectDto;
    use crate::core::config::{
        AnchorMaximizePolicy, DockAnchorRef, DockLength, DockOffset, DockPlacement, EdgeAlignment,
        EdgeRelation, EdgeSpan, MonitorSelector, RelativeDestination, RelativeGeometry,
    };
    use crate::gui::dock::CachedMonitorDto;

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
            st.monitors = vec![CachedMonitorDto {
                display_name: r"\\.\DISPLAY1".into(),
                friendly_name: Some("Primary".into()),
                monitor_rect: RectDto {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1080,
                },
                work_area: RectDto {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1040,
                },
                is_primary: true,
            }];
            st
        });

        let mut cfg = AppConfig::default();
        cfg.dock = DockConfig {
            slots: vec![DockSlotConfig {
                id: "s-disconnected".into(),
                name: "Disconnected Slot".into(),
                placement: DockPlacement::Relative {
                    anchor: DockAnchorRef::Monitor {
                        selector: MonitorSelector::Fixed {
                            display_name: r"\\.\DISPLAY9".into(),
                        },
                    },
                    geometry: RelativeGeometry::Edge {
                        side: DockSide::Right,
                        relation: EdgeRelation::Inside,
                        thickness: DockLength::Px(320),
                        span: EdgeSpan::Stretch,
                        alignment: EdgeAlignment::Center,
                        along_offset: DockOffset::Px(0),
                        gap: DockLength::Px(0),
                    },
                    destination: RelativeDestination::AnchorMonitor,
                    min_width_px: 200,
                    min_height_px: 200,
                    hide_with_target: false,
                    on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
                },
                ..DockSlotConfig::default()
            }],
            ..DockConfig::default()
        };
        let inner = crate::api::state::Inner::new(cfg);
        let snap = inner.state_snapshot(
            RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
            &std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            false,
        );
        DockTestHost {
            dock,
            picker,
            editor_store,
            snapshot: snap,
        }
    });

    window.update(|window, cx| window.render_frame(cx));
}

#[gpui_kit::test]
fn m3b_round3_force_refresh_monitors_bypasses_same_gen_guard(cx: &mut gpui_kit::TestAppContext) {
    use crate::core::contracts::commands::CommandPayload;
    use crate::gui::bridge::CommandRequest;
    use crate::gui::dock::{DockViewState, MonitorsListResponseDto};
    use crate::gui::services::AppServices;

    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<CommandRequest>();
    let (to_ui_tx, _to_ui_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
    cx.update(|app| {
        let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
        let dialog_service = app.new(|_| crate::gui::state::DialogService::new());
        let app_store = app.new(|_| crate::gui::state::AppStore::new());
        let editor_store = app.new(|_| crate::gui::state::EditorStore::new());
        let canvas_store = app.new(|cx| crate::gui::state::CanvasStore::new(cx));
        let apply_results = app.new(|_| crate::gui::state::ApplyResultsStore::default());
        let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
        app.set_global(AppServices {
            app_store,
            editor_store,
            dialog_service,
            canvas_store,
            apply_results,
            resizable_state,
            cmd_requests_tx: cmd_tx,
            to_ui_tx,
            shutdown,
            startup_failed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            bridge_task: None,
            shutdown_task: None,
            exit_task: None,
            quit_subscription: None,
            window_closed_sub: None,
            appearance_sub: None,
            window_open: true,
            window_handle: None,
            close_in_progress: false,
            exiting: false,
            last_window_bounds: None,
            settings_form: None,
            window_opening: false,
            open_generation: 0,
            open_task: None,
            open_waiters: Vec::new(),
        });
    });

    let dock = cx.new(|_| DockViewState::new());

    // Pre-populate cache at topology_gen = 3 so maybe_fetch_monitors(3) is suppressed.
    dock.update(cx, |st, cx| {
        st.apply_monitors_response(MonitorsListResponseDto {
            topology_gen: 3,
            monitors: Vec::new(),
        });
        st.maybe_fetch_monitors(3, cx);
    });
    assert!(
        cmd_rx.try_recv().is_err(),
        "same-generation maybe_fetch_monitors must be suppressed"
    );

    // Explicit force_refresh_monitors must bypass the same-generation guard
    // and dispatch CommandPayload::MonitorsList { force: true }.
    dock.update(cx, |st, cx| {
        st.force_refresh_monitors(cx);
    });
    cx.run_until_parked();

    let req = cmd_rx
        .try_recv()
        .expect("force_refresh_monitors must dispatch MonitorsList");
    assert!(matches!(
        req.payload,
        CommandPayload::MonitorsList { force: true }
    ));

    // Calling force_refresh_monitors while a fetch is already in flight queues one follow-up.
    dock.update(cx, |st, cx| {
        assert!(st.monitors_loading);
        st.force_refresh_monitors(cx);
        assert!(st.monitors_force_pending);
    });

    // Complete first request; completion should immediately dispatch the queued forced refresh.
    let _ = req.reply.send(Ok(serde_json::json!({
        "ok": true,
        "topology_gen": 3,
        "monitors": []
    })));
    cx.run_until_parked();

    let req2 = cmd_rx
        .try_recv()
        .expect("queued force_refresh_monitors must dispatch after in-flight finishes");
    assert!(matches!(
        req2.payload,
        CommandPayload::MonitorsList { force: true }
    ));
    let _ = req2.reply.send(Ok(serde_json::json!({
        "ok": true,
        "topology_gen": 3,
        "monitors": []
    })));
    cx.run_until_parked();

    dock.read_with(cx, |st, _| {
        assert!(!st.monitors_loading);
        assert!(!st.monitors_force_pending);
        assert_eq!(st.monitors_fetched_gen, Some(3));
    });
}

#[gpui_kit::test]
fn preview_refresh_monitors_button_dispatches_forced_refresh(cx: &mut gpui_kit::TestAppContext) {
    use crate::api::dto::RectDto;
    use crate::core::contracts::commands::CommandPayload;
    use crate::gui::bridge::CommandRequest;
    use crate::gui::dock::{DockViewState, MonitorsListResponseDto};
    use crate::gui::services::AppServices;

    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<CommandRequest>();
    let (to_ui_tx, _to_ui_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::core::contracts::ui::UiEvent>();
    cx.update(|app| {
        let shutdown = crate::core::contracts::shutdown::AtomicShutdownSignal::arc();
        let dialog_service = app.new(|_| crate::gui::state::DialogService::new());
        let app_store = app.new(|_| crate::gui::state::AppStore::new());
        let editor_store = app.new(|_| crate::gui::state::EditorStore::new());
        let canvas_store = app.new(|cx| crate::gui::state::CanvasStore::new(cx));
        let apply_results = app.new(|_| crate::gui::state::ApplyResultsStore::default());
        let resizable_state = app.new(|_| gpui_kit::component::ResizableState::default());
        app.set_global(AppServices {
            app_store,
            editor_store,
            dialog_service,
            canvas_store,
            apply_results,
            resizable_state,
            cmd_requests_tx: cmd_tx,
            to_ui_tx,
            shutdown,
            startup_failed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            bridge_task: None,
            shutdown_task: None,
            exit_task: None,
            quit_subscription: None,
            window_closed_sub: None,
            appearance_sub: None,
            window_open: true,
            window_handle: None,
            close_in_progress: false,
            exiting: false,
            last_window_bounds: None,
            settings_form: None,
            window_opening: false,
            open_generation: 0,
            open_task: None,
            open_waiters: Vec::new(),
        });
    });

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
            // Pre-populate cache at topology_gen = 3 so a non-forced fetch would be cached/suppressed.
            st.apply_monitors_response(MonitorsListResponseDto {
                topology_gen: 3,
                monitors: Vec::new(),
            });
            st
        });
        let mut inner = crate::api::state::Inner::new(AppConfig::default());
        inner.dock_runtime.topology_gen = 3;
        let snap = inner.state_snapshot(
            RectDto {
                x: 0,
                y: 0,
                w: 1920,
                h: 1080,
            },
            &std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            false,
        );
        DockTestHost {
            dock,
            picker,
            editor_store,
            snapshot: snap,
        }
    });

    window.update(|window, cx| window.render_frame(cx));
    let btn_bounds = window
        .debug_bounds("dock-refresh-monitors")
        .expect("preview Refresh Monitors button must render");
    window.simulate_click(
        gpui_kit::point(
            btn_bounds.origin.x + btn_bounds.size.width / 2.0,
            btn_bounds.origin.y + btn_bounds.size.height / 2.0,
        ),
        gpui_kit::Modifiers::default(),
    );
    window.run_until_parked();

    let req = cmd_rx
        .try_recv()
        .expect("clicking preview Refresh Monitors button must dispatch MonitorsList");
    assert!(
        matches!(req.payload, CommandPayload::MonitorsList { force: true }),
        "preview Refresh Monitors button must request force: true, got {:?}",
        req.payload
    );
}
