//! Shared atomic JSON sidecar persistence helper (used by UI prefs).
//!
//! Keeps direct `std::fs` I/O out of `gui/` and deduplicates the
//! `.json.bad` quarantine + `.json.tmp` atomic-rename pattern.

use serde::de::DeserializeOwned;
use serde::Serialize;
use std::path::Path;

/// Load a JSON sidecar file. Missing or unreadable files return `None`.
/// Corrupt JSON is renamed to `<file>.json.bad` (never silently wiped) and logged.
pub fn load_json_sidecar<T: DeserializeOwned>(path: &Path, label: &str) -> Option<T> {
    match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<T>(&text) {
            Ok(value) => Some(value),
            Err(e) => {
                tracing::warn!(error = %e, file = label, "sidecar corrupt; preserving as .bad and ignoring");
                let bad = path.with_extension("json.bad");
                let _ = std::fs::rename(path, &bad);
                None
            }
        },
        Err(_) => None,
    }
}

/// Persist a JSON sidecar atomically via `.json.tmp` + rename.
/// Failures are logged only (UI sidecars are cosmetic and must never break the app).
pub fn save_json_sidecar<T: Serialize>(path: &Path, value: &T, label: &str) {
    let tmp = path.with_extension("json.tmp");
    let text = match serde_json::to_string_pretty(value) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, file = label, "failed to serialize sidecar");
            return;
        }
    };
    if let Err(e) = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, path)) {
        tracing::warn!(error = %e, file = label, "failed to save sidecar");
    }
}
