//! Workflow rules ported from `frontend/src/lib/state/workflow.ts` that the
//! backend does not own. GPUI-free so the default suite tests them.

use crate::core::contracts::dto::ZoneDto;

/// True when a zone carries any application-specific rule that `ZoneAssign`
/// resets (D3). Mirrors the TS predicate field for field.
pub fn has_non_default_rules(zone: &ZoneDto) -> bool {
    zone.launch_mode != crate::core::config::LaunchMode::Launch
        || !zone.url.trim().is_empty()
        || !zone.title_match.trim().is_empty()
        || zone.tab_behavior != crate::core::config::TabBehavior::FocusOrNew
        || zone.macro_enabled
        || !zone.trigger_title.trim().is_empty()
        || !zone.macro_text.trim().is_empty()
        || !zone.notes.trim().is_empty()
        || !zone.launcher_path.trim().is_empty()
        || !zone.launcher_show_console
        || zone.key_delay != 80
}

/// D3: any assignment that will reset non-default rules must be confirmed,
/// including re-picking the same app.
pub fn needs_replace_confirmation(zone: &ZoneDto) -> bool {
    has_non_default_rules(zone)
}

/// App identity is display-only for inspector edits: the guarded picker is the
/// only surface allowed to change `exe`/`path` (so D3 can never be bypassed).
pub fn strip_app_identity(zone: &mut ZoneDto) {
    zone.exe.clear();
    zone.path.clear();
}

/// Apply an inspector patch to a zone DTO with app identity stripped. The
/// exe/path from the patch are ignored, never written.
pub fn merged_inspector_patch(zone: &ZoneDto, mut patch: ZoneDto) -> ZoneDto {
    strip_app_identity(&mut patch);
    let mut merged = zone.clone();
    merged.label = patch.label;
    merged.launcher_path = patch.launcher_path;
    merged.launcher_show_console = patch.launcher_show_console;
    merged.launch_mode = patch.launch_mode;
    merged.title_match = patch.title_match;
    merged.url = patch.url;
    merged.tab_behavior = patch.tab_behavior;
    merged.macro_enabled = patch.macro_enabled;
    merged.trigger_title = patch.trigger_title;
    merged.macro_text = patch.macro_text;
    merged.notes = patch.notes;
    merged.key_delay = patch.key_delay;
    merged.gap = patch.gap;
    merged
}

/// Path-aware duplicate-assignment detection over UI zone DTOs (same rules
/// as `engine_core::duplicate_app_assignments`): zones grouped by lowercase
/// exe; a group is ambiguous unless every zone has a distinct non-empty path.
pub fn duplicate_assignments(zones: &[ZoneDto]) -> Vec<(String, Vec<i32>)> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut by_exe: BTreeMap<String, Vec<&ZoneDto>> = BTreeMap::new();
    for zone in zones {
        let exe = zone.exe.trim().to_lowercase();
        if exe.is_empty() {
            continue;
        }
        by_exe.entry(exe).or_default().push(zone);
    }
    let mut out = Vec::new();
    for (exe, group) in by_exe {
        if group.len() < 2 {
            continue;
        }
        let mut paths = BTreeSet::new();
        let mut has_exe_only = false;
        for zone in &group {
            let path = zone.path.trim();
            if path.is_empty() {
                has_exe_only = true;
            } else {
                paths.insert(path.replace('/', "\\").to_lowercase());
            }
        }
        // Distinct full paths with no path-less zone resolve to different
        // windows, so they are not duplicates.
        if !has_exe_only && paths.len() > 1 {
            continue;
        }
        out.push((exe, group.iter().map(|z| z.id).collect()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone() -> ZoneDto {
        ZoneDto::default()
    }

    #[test]
    fn fresh_zone_needs_no_replacement_confirmation() {
        assert!(!has_non_default_rules(&zone()));
        assert!(!needs_replace_confirmation(&zone()));
    }

    #[test]
    fn each_non_default_rule_triggers_confirmation() {
        type Mutation = Box<dyn Fn(&mut ZoneDto)>;
        let cases: Vec<Mutation> = vec![
            Box::new(|z| z.launch_mode = crate::core::config::LaunchMode::Attach),
            Box::new(|z| z.url = "https://x".into()),
            Box::new(|z| z.title_match = "Editor".into()),
            Box::new(|z| z.tab_behavior = crate::core::config::TabBehavior::ReuseBlank),
            Box::new(|z| z.macro_enabled = true),
            Box::new(|z| z.trigger_title = "T".into()),
            Box::new(|z| z.macro_text = "^t".into()),
            Box::new(|z| z.notes = "note".into()),
            Box::new(|z| z.launcher_path = "C:\\x.bat".into()),
            Box::new(|z| z.launcher_show_console = false),
            Box::new(|z| z.key_delay = 120),
        ];
        for mutate in cases {
            let mut z = zone();
            mutate(&mut z);
            assert!(has_non_default_rules(&z), "expected non-default: {z:?}");
        }
    }

    #[test]
    fn strip_identity_never_touches_geometry_or_rules() {
        let mut z = zone();
        z.exe = "app.exe".into();
        z.path = "C:\\app.exe".into();
        z.label = "App".into();
        z.x = 10.0;
        strip_app_identity(&mut z);
        assert!(z.exe.is_empty());
        assert!(z.path.is_empty());
        assert_eq!(z.label, "App");
        assert_eq!(z.x, 10.0);
    }

    #[test]
    fn duplicate_assignments_are_path_aware() {
        let zone = |id: i32, exe: &str, path: &str| ZoneDto {
            id,
            exe: exe.to_string(),
            path: path.to_string(),
            ..Default::default()
        };
        // Same exe, distinct full paths, none path-less: not duplicates.
        let distinct = vec![
            zone(1, "app.exe", "C:\\A\\app.exe"),
            zone(2, "app.exe", "C:\\B\\app.exe"),
        ];
        assert!(duplicate_assignments(&distinct).is_empty());

        // One path-less zone can fall back to the wrong window: duplicate.
        let ambiguous = vec![zone(1, "app.exe", "C:\\A\\app.exe"), zone(2, "app.exe", "")];
        let dups = duplicate_assignments(&ambiguous);
        assert_eq!(dups.len(), 1);
        assert_eq!(dups[0].0, "app.exe");
        assert_eq!(dups[0].1, vec![1, 2]);

        // Same path on two zones: duplicate, normalized (case, slashes).
        let same_path = vec![
            zone(1, "App.EXE", "C:/A/app.exe"),
            zone(2, "app.exe", "c:\\a\\APP.EXE"),
        ];
        assert_eq!(duplicate_assignments(&same_path).len(), 1);

        // Unassigned zones are ignored.
        assert!(duplicate_assignments(&[zone(1, "", ""), zone(2, "", "")]).is_empty());
    }

    #[test]
    fn merged_inspector_patch_copies_gap() {
        let mut base = zone();
        base.gap = 3;
        let mut patch = zone();
        patch.gap = 17;
        let merged = merged_inspector_patch(&base, patch);
        assert_eq!(merged.gap, 17, "inspector patch must carry the gap edit");
    }

    #[test]
    fn inspector_patch_ignores_identity_from_patch() {
        let zone = ZoneDto {
            exe: "keep.exe".into(),
            path: "C:\\keep.exe".into(),
            ..zone()
        };
        let patch = ZoneDto {
            exe: "evil.exe".into(),
            path: "C:\\evil.exe".into(),
            label: "New".into(),
            ..ZoneDto::default()
        };
        let merged = merged_inspector_patch(&zone, patch);
        assert_eq!(merged.exe, "keep.exe");
        assert_eq!(merged.path, "C:\\keep.exe");
        assert_eq!(merged.label, "New");
    }
}
