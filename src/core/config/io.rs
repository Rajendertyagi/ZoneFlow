use super::migrate::migrate;
use super::schema::{default_config, refresh_loaded_settings, AppConfig};
use std::fs;
use std::path::{Path, PathBuf};

/* ============================ Paths / IO ============================ */

pub fn config_path() -> PathBuf {
    let mut p = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("screenlayout.exe"));
    p.pop();
    p.push("ScreenLayout.json");
    p
}

pub fn load_config() -> AppConfig {
    let cfg = load_config_inner();
    // Publish the loaded settings for free helpers (app enumeration) that have
    // no UI instance to read from.
    refresh_loaded_settings(&cfg.settings);
    cfg
}

fn load_config_inner() -> AppConfig {
    load_config_from(&config_path())
}

/// Load a config from an explicit path. This is the body of `load_config_inner`
/// factored out so the unreadable-config recovery paths can be unit-tested with
/// a temp path instead of the real config location. Production behaviour is
/// unchanged: `load_config_inner` passes exactly `config_path()`.
pub(super) fn load_config_from(path: &Path) -> AppConfig {
    if !path.exists() {
        let cfg = default_config();
        // Write defaults to the GIVEN path, not the global config_path(): this
        // helper is path-isolated so it can be exercised with a temp path.
        if let Err(e) = save_config_to(path, &cfg) {
            tracing::warn!(error = %e, "Failed to write default config");
        }
        return cfg;
    }
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            // Preserve the unreadable original for recovery instead of silently
            // falling back to defaults. Use a distinct suffix from the
            // JSON-parse branch (`.json.bad`) so the two recovery paths cannot
            // collide. If preservation fails, leave the original untouched —
            // never delete user data on a best-effort recovery path.
            let preserved = path.with_extension("json.bad.read");
            match fs::rename(path, &preserved) {
                Ok(()) => tracing::warn!(
                    error = %e,
                    preserved = %preserved.display(),
                    "Config file was unreadable; preserved for recovery and using defaults"
                ),
                Err(preserve_err) => tracing::warn!(
                    error = %e,
                    preserve_error = %preserve_err,
                    "Config file was unreadable and could not be preserved; using defaults"
                ),
            }
            return default_config();
        }
    };
    let cfg: AppConfig = match serde_json::from_str(&text) {
        Ok(c) => c,
        Err(_) => {
            // Preserve the unreadable file for recovery instead of silently wiping it.
            let bad = path.with_extension("json.bad");
            if let Err(e) = fs::rename(path, &bad) {
                tracing::warn!(error = %e, "Failed to preserve unreadable config for recovery");
            }
            return default_config();
        }
    };
    migrate(cfg)
}

/// Write `cfg` to an explicit `path` via temp file + atomic rename. On Windows
/// `std::fs::rename` uses MoveFileExW(MOVEFILE_REPLACE_EXISTING), which replaces
/// an existing destination atomically — no remove-first crash window (bug B11).
///
/// This is the single atomic-write implementation: `save_config` delegates here
/// with `config_path()`, and `load_config_from` uses it with its own path so the
/// loader stays fully path-isolated. It intentionally has no global side effects
/// (the settings snapshot is refreshed by the callers that own that state).
/// `pub(crate)` so `Inner::save_to` (`api/state.rs`) can reuse the same atomic
/// write with an explicit path in tests.
/// Path of the one-time pre-v3 backup created before the first v3 write over
/// an on-disk `schema_version < 3` config file.
pub(crate) fn v2_backup_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".v2.backup");
    PathBuf::from(os)
}

/// Before the first v3 write over an existing on-disk `schema_version < 3`
/// file, atomically create `<path>.v2.backup` (`.tmp` -> rename) without
/// overwriting an existing backup file. Aborts with `Err` if backup creation
/// fails so the v3 write never proceeds without a safety net.
fn ensure_v2_backup_before_v3_write(path: &Path, cfg: &AppConfig) -> std::io::Result<()> {
    if cfg.schema_version < 3 || !path.exists() {
        return Ok(());
    }
    let existing_bytes = fs::read(path)?;
    let existing_version = serde_json::from_slice::<serde_json::Value>(&existing_bytes)
        .ok()
        .and_then(|v| v.get("schema_version").and_then(|n| n.as_u64()))
        .unwrap_or(0);
    if existing_version >= 3 {
        return Ok(());
    }
    let backup = v2_backup_path(path);
    if backup.is_file() {
        return Ok(());
    }
    if backup.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("v2 backup path is not a regular file: {}", backup.display()),
        ));
    }
    let mut tmp_os = backup.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let backup_tmp = PathBuf::from(tmp_os);
    fs::write(&backup_tmp, &existing_bytes)?;
    if let Err(e) = fs::rename(&backup_tmp, &backup) {
        let _ = fs::remove_file(&backup_tmp);
        return Err(e);
    }
    Ok(())
}

pub(crate) fn save_config_to(path: &Path, cfg: &AppConfig) -> std::io::Result<()> {
    ensure_v2_backup_before_v3_write(path, cfg)?;
    let text = serde_json::to_string_pretty(cfg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, text)?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

pub fn save_config(cfg: &AppConfig) -> std::io::Result<()> {
    save_config_to(&config_path(), cfg)?;
    // Keep the settings snapshot in sync with what was just saved (bug B7).
    refresh_loaded_settings(&cfg.settings);
    Ok(())
}
