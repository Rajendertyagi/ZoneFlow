//! Last-known-zone memory (FancyZones parity): per-profile record of the
//! zone set each app was last snapped into, persisted in a worker-owned
//! sidecar `last_zones.json` next to `ScreenLayout.json` (same atomic
//! tmp+rename + corrupt→`.bad` pattern as `gui::window_prefs`).
//!
//! Keys are `(profile_name, app_key)` where `app_key` is the normalized
//! executable path — except for `WindowsApps` package paths, whose
//! version segment is stripped so Store-app updates do not orphan the
//! history (PowerToys #51565). Memory is per-profile: a profile switch
//! does not clear it, and lookup happens only under the applied
//! profile's name (zone validity is re-checked at resolution time).

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

/// Maximum total `(profile, app_key)` entries retained; oldest evicted.
pub const LAST_ZONES_CAP: usize = 256;

/// Normalized comparison key for a Windows path: trimmed, forward
/// slashes folded to backslashes, lowercased.
pub fn normalize_path_key(path: &str) -> String {
    path.trim().replace('/', "\\").to_lowercase()
}

/// App identity key for last-zone memory: the normalized full exe path,
/// except `WindowsApps` package paths, which collapse to
/// `{package_token0}_{package_token2}\{exe_filename}` (all lowercased)
/// so a package update (new version folder) keeps the same key. Package
/// folders with fewer than 3 `_`-separated tokens fall back to the full
/// normalized path.
pub fn app_key_for_path(path: &str) -> String {
    let normalized = normalize_path_key(path);
    // Case-insensitive `\windowsapps\` segment detection (the normalized
    // path is already lowercased).
    let rest = if let Some(idx) = normalized.find("\\windowsapps\\") {
        &normalized[idx + "\\windowsapps\\".len()..]
    } else if let Some(stripped) = normalized.strip_prefix("windowsapps\\") {
        stripped
    } else {
        return normalized;
    };
    let Some(package_folder) = rest.split('\\').next() else {
        return normalized;
    };
    let tokens: Vec<&str> = package_folder.split('_').collect();
    if tokens.len() < 3 {
        return normalized;
    }
    let exe_filename = normalized.rsplit('\\').next().unwrap_or("");
    if exe_filename.is_empty() {
        return normalized;
    }
    format!("{}_{}\\{}", tokens[0], tokens[2], exe_filename)
}

/// Per-profile last-zone memory. `order` mirrors insertion recency
/// (oldest first) because `BTreeMap` has no insertion order; it is
/// rebuilt from the map on load and not persisted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastZoneMemory {
    pub map: BTreeMap<String, BTreeMap<String, Vec<i32>>>,
    #[serde(skip)]
    pub order: VecDeque<(String, String)>,
}

impl LastZoneMemory {
    /// Sidecar path next to the production config file.
    pub fn default_path() -> PathBuf {
        let mut p = crate::config::config_path();
        p.pop();
        p.push("last_zones.json");
        p
    }

    /// Load the sidecar; missing → empty, corrupt → preserved as `.bad`
    /// and empty (mirroring `window_prefs`).
    pub fn load() -> Self {
        Self::load_from(&Self::default_path())
    }

    pub fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<LastZoneMemory>(&text) {
                Ok(mut memory) => {
                    memory.rebuild_order();
                    memory.enforce_cap();
                    memory
                }
                Err(e) => {
                    tracing::warn!(error = %e, "last_zones.json corrupt; preserving as .bad and ignoring");
                    let bad = path.with_extension("json.bad");
                    let _ = std::fs::rename(path, &bad);
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    /// Persist atomically (tmp + rename); failures are logged only.
    pub fn save_to(&self, path: &Path) {
        let tmp = path.with_extension("json.tmp");
        let text = match serde_json::to_string_pretty(self) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(error = %e, "failed to serialize last zones");
                return;
            }
        };
        if let Err(e) = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, path)) {
            tracing::warn!(error = %e, "failed to save last zones");
        }
    }

    /// Total `(profile, app_key)` entries across all profiles.
    pub fn total_entries(&self) -> usize {
        self.map.values().map(BTreeMap::len).sum()
    }

    /// Remember `zone_ids` for `(profile, app_key)`. Returns `true` when
    /// the stored value changed (new key or different zone set) so the
    /// caller persists the sidecar. Re-recording an existing key moves
    /// it to the newest end of the eviction order either way.
    pub fn record(&mut self, profile: &str, app_key: &str, zone_ids: &[i32]) -> bool {
        if zone_ids.is_empty() || profile.is_empty() || app_key.is_empty() {
            return false;
        }
        let key = (profile.to_string(), app_key.to_string());
        let changed = self
            .map
            .get(profile)
            .and_then(|apps| apps.get(app_key))
            .is_none_or(|existing| existing.as_slice() != zone_ids);
        self.map
            .entry(profile.to_string())
            .or_default()
            .insert(app_key.to_string(), zone_ids.to_vec());
        self.order.retain(|k| k != &key);
        self.order.push_back(key);
        self.enforce_cap();
        changed
    }

    /// The remembered zone set for `(profile, app_key)`, if any.
    pub fn lookup(&self, profile: &str, app_key: &str) -> Option<Vec<i32>> {
        self.map.get(profile)?.get(app_key).cloned()
    }

    /// Rebuild the eviction order from the map (sorted key order — the
    /// persisted file carries no recency information).
    fn rebuild_order(&mut self) {
        self.order.clear();
        for (profile, apps) in &self.map {
            for app_key in apps.keys() {
                self.order.push_back((profile.clone(), app_key.clone()));
            }
        }
    }

    /// Evict oldest entries until the total is within the cap, dropping
    /// profile maps that become empty.
    fn enforce_cap(&mut self) {
        while self.total_entries() > LAST_ZONES_CAP {
            let Some((profile, app_key)) = self.order.pop_front() else {
                break;
            };
            if let Some(apps) = self.map.get_mut(&profile) {
                apps.remove(&app_key);
                if apps.is_empty() {
                    self.map.remove(&profile);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(stem: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "zoneflow_lastzones_{}_{}_{}.json",
            stem,
            std::process::id(),
            n
        ))
    }

    #[test]
    fn app_key_normalizes_plain_paths() {
        assert_eq!(
            app_key_for_path(r"C:\Program Files\Vendor\App.EXE"),
            r"c:\program files\vendor\app.exe"
        );
        assert_eq!(app_key_for_path("  C:/Apps/App.exe  "), r"c:\apps\app.exe");
        assert_eq!(normalize_path_key("C:/A/B.EXE"), r"c:\a\b.exe");
    }

    #[test]
    fn app_key_strips_windowsapps_version() {
        // The plan's sample: version + arch + publisher hash collapse to
        // token0_token2 + exe filename.
        assert_eq!(
            app_key_for_path(
                r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal_1.22.0.0_x64__8wekyb3d8bbwe\WindowsTerminal.exe"
            ),
            r"microsoft.windowsterminal_x64\windowsterminal.exe"
        );
        // A newer version of the same package maps to the same key.
        assert_eq!(
            app_key_for_path(
                r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal_1.23.0.0_x64__8wekyb3d8bbwe\WindowsTerminal.exe"
            ),
            r"microsoft.windowsterminal_x64\windowsterminal.exe"
        );
        // Case-insensitive segment detection + forward slashes.
        assert_eq!(
            app_key_for_path("c:/program files/WINDOWSAPPS/Foo.Bar_2.0.0_x64__hash/Foo.exe"),
            r"foo.bar_x64\foo.exe"
        );
        // Exactly 3 tokens: token2 is the arch.
        assert_eq!(
            app_key_for_path(r"D:\WindowsApps\Pkg_1.0_arm64\app.exe"),
            r"pkg_arm64\app.exe"
        );
    }

    #[test]
    fn app_key_windowsapps_fallback_below_three_tokens() {
        // Fewer than 3 `_` tokens -> full normalized path.
        assert_eq!(
            app_key_for_path(r"C:\WindowsApps\SomePackage\app.exe"),
            r"c:\windowsapps\somepackage\app.exe"
        );
        assert_eq!(
            app_key_for_path(r"C:\WindowsApps\Pkg_1.0\app.exe"),
            r"c:\windowsapps\pkg_1.0\app.exe"
        );
        // A `windowsapps` substring that is not a path segment is untouched.
        assert_eq!(
            app_key_for_path(r"C:\Apps\mywindowsapps\app.exe"),
            r"c:\apps\mywindowsapps\app.exe"
        );
    }

    #[test]
    fn record_lookup_and_change_detection() {
        let mut memory = LastZoneMemory::default();
        assert!(memory.record("Coding", r"c:\apps\a.exe", &[1]));
        assert_eq!(memory.lookup("Coding", r"c:\apps\a.exe"), Some(vec![1]));
        // Same value again: not a change (no re-save needed).
        assert!(!memory.record("Coding", r"c:\apps\a.exe", &[1]));
        // Different zone set: a change.
        assert!(memory.record("Coding", r"c:\apps\a.exe", &[1, 2]));
        assert_eq!(memory.lookup("Coding", r"c:\apps\a.exe"), Some(vec![1, 2]));
        // Per-profile keying: another profile does not see it.
        assert_eq!(memory.lookup("Website", r"c:\apps\a.exe"), None);
        assert!(memory.record("Website", r"c:\apps\a.exe", &[3]));
        assert_eq!(memory.lookup("Website", r"c:\apps\a.exe"), Some(vec![3]));
        // Empty zone sets / keys never record.
        assert!(!memory.record("Coding", r"c:\apps\b.exe", &[]));
        assert_eq!(memory.lookup("Coding", r"c:\apps\b.exe"), None);
    }

    #[test]
    fn eviction_drops_oldest_beyond_cap() {
        let mut memory = LastZoneMemory::default();
        for i in 0..(LAST_ZONES_CAP + 4) {
            memory.record("P", &format!(r"c:\apps\app{i}.exe"), &[1]);
        }
        assert_eq!(memory.total_entries(), LAST_ZONES_CAP);
        assert_eq!(memory.lookup("P", r"c:\apps\app0.exe"), None);
        assert_eq!(memory.lookup("P", r"c:\apps\app3.exe"), None);
        assert_eq!(memory.lookup("P", r"c:\apps\app4.exe"), Some(vec![1]));
        // Re-recording refreshes recency: app4 survives the next eviction.
        memory.record("P", r"c:\apps\app4.exe", &[2]);
        memory.record("P", r"c:\apps\new.exe", &[1]);
        assert_eq!(memory.lookup("P", r"c:\apps\app4.exe"), Some(vec![2]));
        assert_eq!(memory.lookup("P", r"c:\apps\app5.exe"), None);
        assert_eq!(memory.total_entries(), LAST_ZONES_CAP);
    }

    #[test]
    fn persist_round_trip() {
        let path = temp_path("roundtrip");
        let mut memory = LastZoneMemory::default();
        memory.record("Coding", r"c:\apps\a.exe", &[1, 2]);
        memory.record(
            "Website",
            r"microsoft.windowsterminal_x64\windowsterminal.exe",
            &[5],
        );
        memory.save_to(&path);
        let loaded = LastZoneMemory::load_from(&path);
        assert_eq!(loaded.map, memory.map);
        assert_eq!(loaded.lookup("Coding", r"c:\apps\a.exe"), Some(vec![1, 2]));
        assert_eq!(loaded.total_entries(), 2);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn corrupt_sidecar_is_quarantined_and_loads_empty() {
        let path = temp_path("corrupt");
        std::fs::write(&path, "{ not json").unwrap();
        let loaded = LastZoneMemory::load_from(&path);
        assert_eq!(loaded, LastZoneMemory::default());
        assert!(!path.exists(), "corrupt file must be moved away");
        let bad = path.with_extension("json.bad");
        assert!(bad.exists(), "corrupt file must be preserved as .bad");
        assert_eq!(std::fs::read_to_string(&bad).unwrap(), "{ not json");
        let _ = std::fs::remove_file(&bad);
    }

    #[test]
    fn missing_sidecar_loads_empty() {
        let path = temp_path("missing");
        let _ = std::fs::remove_file(&path);
        assert_eq!(LastZoneMemory::load_from(&path), LastZoneMemory::default());
    }
}
