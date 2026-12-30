use super::*;
use crate::core::config::default_hotkeys;

#[test]
fn all_default_bindings_have_actions_and_parse() {
    for (name, binding) in default_hotkeys() {
        assert!(action_for_name(&name).is_some(), "no action for '{}'", name);
        let normalized = normalize_binding(&binding);
        assert!(
            normalized.parse::<HotKey>().is_ok(),
            "binding '{}' (normalised '{}') for '{}' failed to parse",
            binding,
            normalized,
            name
        );
    }
}

#[test]
fn win_is_normalised_to_meta() {
    assert_eq!(normalize_binding("Win+Up"), "Meta+Up");
    assert_eq!(normalize_binding("Ctrl+Shift+1"), "Ctrl+Shift+1");
}

#[test]
fn canonical_binding_key_sorts_modifiers_and_folds_win_meta() {
    // N10: textual order must not hide a duplicate.
    assert_eq!(
        canonical_binding_key("Shift+Ctrl+1"),
        canonical_binding_key("Ctrl+Shift+1")
    );
    assert_eq!(canonical_binding_key("Shift+Ctrl+1"), "ctrl+shift+1");
    assert_eq!(
        canonical_binding_key("Win+Shift+Alt+Ctrl+F9"),
        "ctrl+alt+shift+meta+f9"
    );
    assert_eq!(
        canonical_binding_key("Meta+Up"),
        canonical_binding_key("Win+Up")
    );
    assert_eq!(canonical_binding_key("ctrl+shift+9"), "ctrl+shift+9");
    // Distinct combos stay distinct.
    assert_ne!(
        canonical_binding_key("Ctrl+Shift+1"),
        canonical_binding_key("Ctrl+Shift+2")
    );
    assert_ne!(
        canonical_binding_key("Ctrl+1"),
        canonical_binding_key("Ctrl+Shift+1")
    );
    assert_ne!(
        canonical_binding_key("Ctrl+Alt+Left"),
        canonical_binding_key("Ctrl+Alt+Right")
    );
}

#[test]
fn validate_binding_accepts_valid_and_rejects_typos() {
    assert!(validate_binding("Ctrl+Shift+1").is_ok());
    assert!(
        validate_binding("Win+Up").is_ok(),
        "Win must normalise to Meta"
    );
    let err = validate_binding("Ctr+Shift+0").expect_err("typo must be rejected");
    assert!(
        err.contains("Ctr+Shift+0"),
        "error must name the bad binding: {err}"
    );
}

#[test]
fn profile_label_marks_selected_only_when_different_from_applied() {
    assert_eq!(profile_label("Website", "Website", "Website"), "Website");
    assert_eq!(profile_label("Coding", "Website", "Coding"), "• Coding");
    assert_eq!(profile_label("Trading", "Website", "Coding"), "Trading");
}

#[test]
fn header_text_shows_only_the_applied_profile() {
    assert_eq!(header_text("Website"), "ZoneFlow — Website");
    assert_eq!(header_text("Coding"), "ZoneFlow — Coding");
    // No "Applied:"/"Selected:" labels and no selected value leak into the
    // short header.
    let text = header_text("Website");
    assert!(!text.contains("Selected"));
    assert!(!text.contains("Applied"));
}

/// Task 4.3-B (#44a): an unknown action name must land in the same
/// published-failures list as parse/conflict failures, in the same
/// `"{name} ({binding})"` format — not be silently skipped.
#[test]
fn unknown_hotkey_action_name_classifies_as_failure_entry() {
    match classify_binding("bogus_action", "Ctrl+Q") {
        BindingClass::Failure(entry) => assert_eq!(entry, "bogus_action (Ctrl+Q)"),
        BindingClass::Register(..) => panic!("unknown name must not register"),
    }
    // Known name + unparseable binding: same entry shape.
    match classify_binding("maximize", "Ctr+Q") {
        BindingClass::Failure(entry) => assert_eq!(entry, "maximize (Ctr+Q)"),
        BindingClass::Register(..) => panic!("bad binding must not register"),
    }
    // Known name + valid binding registers.
    assert!(matches!(
        classify_binding("maximize", "Ctrl+Q"),
        BindingClass::Register(Action::Maximize, _)
    ));
}

/// Task 5.9 (#54): registry defaults match the expected default map
/// (config compatibility), and every entry with a default binding
/// classifies Register with its action.
#[test]
fn registry_defaults_match_previous_map_and_classify() {
    let mut expected: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    for i in 1..=9 {
        expected.insert(format!("profile_{i}"), format!("Ctrl+Shift+{i}"));
    }
    expected.insert("clear_layout".into(), "Ctrl+Shift+0".into());
    expected.insert("move_left".into(), "Ctrl+Alt+Left".into());
    expected.insert("move_right".into(), "Ctrl+Alt+Right".into());
    expected.insert("move_up".into(), "Ctrl+Alt+Up".into());
    expected.insert("move_down".into(), "Ctrl+Alt+Down".into());
    expected.insert("maximize".into(), "Ctrl+Alt+Home".into());
    expected.insert("restore".into(), "Ctrl+Alt+End".into());
    expected.insert("reload".into(), "Ctrl+Alt+R".into());
    // F3: zone-cycle defaults join the map (additive).
    expected.insert("next_in_zone".into(), "Ctrl+Alt+PageDown".into());
    expected.insert("prev_in_zone".into(), "Ctrl+Alt+PageUp".into());
    assert_eq!(default_hotkeys(), expected);

    for def in hotkey_defs(9) {
        assert_eq!(
            action_for_name(&def.name).map(|a| format!("{a:?}")),
            Some(format!("{:?}", def.action)),
            "registry action mismatch for {}",
            def.name
        );
        if let Some(binding) = &def.default_binding {
            assert!(
                matches!(
                    classify_binding(&def.name, binding),
                    BindingClass::Register(..)
                ),
                "default binding for {} must classify Register",
                def.name
            );
        }
    }
}

/// Task 5.9 (#54): newly bindable actions classify Register, and
/// profile slots extend past 9 (worker bounds-checks at press).
#[test]
fn new_actions_and_extended_profile_slots_classify() {
    for (name, expected) in [
        ("exit", "Exit"),
        ("show_settings", "ShowSettings"),
        ("open_editor", "OpenEditor"),
        ("toggle_layout", "ToggleEnabled"),
    ] {
        match classify_binding(name, "Ctrl+Q") {
            BindingClass::Register(action, _) => {
                assert_eq!(format!("{action:?}"), expected, "{name}")
            }
            BindingClass::Failure(entry) => panic!("{name} must register, got {entry}"),
        }
    }
    assert!(matches!(
        classify_binding("profile_10", "Ctrl+Shift+0"),
        BindingClass::Register(Action::LaunchApp(9), _)
    ));
    assert!(matches!(
        classify_binding("profile_999", "Ctrl+Shift+0"),
        BindingClass::Register(Action::LaunchApp(998), _)
    ));
    assert!(matches!(
        classify_binding("profile_0", "Ctrl+Shift+0"),
        BindingClass::Failure(_)
    ));
    // Dynamic defs: profile_10+ exist with no default binding.
    let defs = hotkey_defs(12);
    let p10 = defs
        .iter()
        .find(|d| d.name == "profile_10")
        .expect("profile_10 def");
    assert!(p10.default_binding.is_none());
    assert!(defs.iter().any(|d| d.name == "exit"));
}

/// F2/F3: `StartupAutoApply` is never bindable (no registry entry, no
/// name mapping), while the zone-cycle actions classify and carry
/// their fixed defaults.
#[test]
fn startup_auto_apply_is_never_bindable_and_zone_cycle_classifies() {
    assert!(action_for_name("startup_auto_apply").is_none());
    assert!(hotkey_defs(9)
        .iter()
        .all(|d| !matches!(d.action, Action::StartupAutoApply)));
    assert!(matches!(
        classify_binding("next_in_zone", "Ctrl+Alt+PageDown"),
        BindingClass::Register(Action::CycleWindowInZone(1), _)
    ));
    assert!(matches!(
        classify_binding("prev_in_zone", "Ctrl+Alt+PageUp"),
        BindingClass::Register(Action::CycleWindowInZone(-1), _)
    ));
    let defs = hotkey_defs(9);
    let next = defs
        .iter()
        .find(|d| d.name == "next_in_zone")
        .expect("next def");
    assert_eq!(next.default_binding.as_deref(), Some("Ctrl+Alt+PageDown"));
    let prev = defs
        .iter()
        .find(|d| d.name == "prev_in_zone")
        .expect("prev def");
    assert_eq!(prev.default_binding.as_deref(), Some("Ctrl+Alt+PageUp"));
}

#[test]
fn combined_bindings_includes_profile_hotkeys_and_skips_empty() {
    let mut cfg = crate::core::config::default_config();
    // No profile hotkeys yet: combined map is exactly the global map.
    assert_eq!(combined_bindings(&cfg), cfg.hotkeys);
    cfg.profiles.get_mut("Coding").unwrap().hotkey = "Ctrl+Alt+F9".into();
    cfg.profiles.get_mut("Trading").unwrap().hotkey = "  ".into();
    let combined = combined_bindings(&cfg);
    assert_eq!(
        combined.get("profile_switch:Coding").map(String::as_str),
        Some("Ctrl+Alt+F9")
    );
    assert!(
        !combined.contains_key("profile_switch:Trading"),
        "whitespace-only hotkey must be skipped"
    );
    assert!(
        !combined.contains_key("profile_switch:Website"),
        "empty hotkey must be skipped"
    );
    // Global entries are untouched, and profile_N launch slots are
    // not profile-switch entries.
    assert_eq!(
        combined.get("profile_1").map(String::as_str),
        cfg.hotkeys.get("profile_1").map(String::as_str)
    );
    assert!(!combined.contains_key("profile_switch:1"));
}

#[test]
fn profile_switch_prefix_classifies_as_profile_apply() {
    assert!(matches!(
        action_for_name("profile_switch:Coding"),
        Some(Action::ProfileApply(ref n)) if n == "Coding"
    ));
    assert!(matches!(
        classify_binding("profile_switch:Coding", "Ctrl+Alt+F9"),
        BindingClass::Register(Action::ProfileApply(ref n), _) if n == "Coding"
    ));
    // Invalid grammar still fails soft with the published entry shape.
    assert!(matches!(
        classify_binding("profile_switch:Coding", "Ctr+F9"),
        BindingClass::Failure(ref e) if e == "profile_switch:Coding (Ctr+F9)"
    ));
    // Empty profile name is not a valid action.
    assert!(action_for_name("profile_switch:").is_none());
    assert!(matches!(
        classify_binding("profile_switch:", "Ctrl+F9"),
        BindingClass::Failure(_)
    ));
    // profile_N launch slots are unaffected by the new prefix.
    assert!(matches!(
        action_for_name("profile_2"),
        Some(Action::LaunchApp(1))
    ));
}

/// Defect 1: global-hotkey 0.11 emits Pressed AND Released per press;
/// only Pressed may map to an action (Released double-fired every
/// hotkey, e.g. cycle-in-zone netting to zero).
#[test]
fn hotkey_event_only_pressed_maps_to_action() {
    let mut map: HashMap<u32, Action> = HashMap::new();
    map.insert(7, Action::CycleWindowInZone(1));
    assert!(matches!(
        action_for_event(HotKeyState::Pressed, 7, &map),
        Some(Action::CycleWindowInZone(1))
    ));
    assert!(action_for_event(HotKeyState::Released, 7, &map).is_none());
    assert!(action_for_event(HotKeyState::Pressed, 99, &map).is_none());
    assert!(action_for_event(HotKeyState::Released, 99, &map).is_none());
    assert!(action_for_event(HotKeyState::Pressed, 7, &HashMap::new()).is_none());
}

#[test]
fn tools_submenu_preserves_all_action_ids_and_labels() {
    assert_eq!(
        TOOLS_ITEMS,
        &[
            ("retile", "Re-tile now"),
            ("reload", "Reload config"),
            ("settings", "Settings…"),
        ]
    );
    // Every Tools id must be one that `poll()` maps to an action.
    for (id, _) in TOOLS_ITEMS {
        assert!(
            matches!(*id, "retile" | "reload" | "settings"),
            "unexpected Tools menu id: {id}"
        );
    }
}

#[test]
fn dock_hotkey_actions_classify_and_filter_to_allowed_slot_ids() {
    assert!(matches!(
        classify_binding("dock_toggle_all", "Ctrl+Alt+D"),
        BindingClass::Register(Action::DockToggleAll, _)
    ));
    assert!(matches!(
        classify_binding("dock_toggle:slot-1", "Ctrl+Alt+1"),
        BindingClass::Register(Action::DockToggleSlot(ref id), _) if id == "slot-1"
    ));
    assert!(action_for_name("dock_toggle:").is_none());

    let mut cfg = crate::core::config::default_config();
    cfg.hotkeys
        .insert("dock_toggle_all".into(), "Ctrl+Alt+D".into());
    cfg.hotkeys
        .insert("dock_toggle:saved-slot".into(), "Ctrl+Alt+1".into());
    cfg.hotkeys
        .insert("dock_toggle:unsaved-draft-slot".into(), "Ctrl+Alt+2".into());

    let mut allowed = HashSet::new();
    allowed.insert("saved-slot".to_string());
    let bindings = combined_bindings_with_allowed_dock_slots(&cfg, &allowed);
    assert_eq!(
        bindings.get("dock_toggle_all").map(String::as_str),
        Some("Ctrl+Alt+D")
    );
    assert_eq!(
        bindings.get("dock_toggle:saved-slot").map(String::as_str),
        Some("Ctrl+Alt+1")
    );
    assert!(
        !bindings.contains_key("dock_toggle:unsaved-draft-slot"),
        "unsaved draft dock slot binding must not be registered"
    );
}

#[test]
fn dock_slot_tray_label_formats_name_fallback_and_status() {
    assert_eq!(
        dock_slot_tray_label("Chat", "slot-1", Some("Docked")),
        "Chat (Docked)"
    );
    assert_eq!(
        dock_slot_tray_label("  ", "slot-1", Some("Waiting")),
        "slot-1 (Waiting)"
    );
    assert_eq!(dock_slot_tray_label("Notes", "slot-2", None), "Notes");
}
