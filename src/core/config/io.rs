use super::migrate::migrate;
use super::schema::{default_config, refresh_loaded_settings, AppConfig, SCHEMA_VERSION};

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
    let text_clean = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    let schema_kind = classify_schema_version_str(text_clean);
    let is_future_schema = matches!(schema_kind, SchemaVersionKind::Future(_));

    let mut cfg: AppConfig = match serde_json::from_str(text_clean) {
        Ok(c) => c,
        Err(e) => {
            if let SchemaVersionKind::Future(raw_ver) = schema_kind {
                let ver = raw_ver.unwrap_or(u64::from(SCHEMA_VERSION) + 1);
                tracing::warn!(
                    error = %e,
                    on_disk_schema_version = ver,
                    supported_schema_version = SCHEMA_VERSION,
                    "Config uses a newer schema version that cannot be fully deserialized; keeping file untouched in read-only mode"
                );
                let mut fallback = default_config();
                fallback.schema_version = ver.min(u64::from(u32::MAX)) as u32;
                fallback.future_schema_readonly = true;
                return fallback;
            }
            // Preserve the unreadable file for recovery instead of silently wiping it.
            let bad = path.with_extension("json.bad");
            if let Err(rename_err) = fs::rename(path, &bad) {
                tracing::warn!(error = %rename_err, "Failed to preserve unreadable config for recovery");
            }
            return default_config();
        }
    };
    if let SchemaVersionKind::Future(raw_ver) = schema_kind {
        let ver = raw_ver.unwrap_or(u64::from(SCHEMA_VERSION) + 1);
        tracing::warn!(
            on_disk_schema_version = ver,
            supported_schema_version = SCHEMA_VERSION,
            "Loaded config from a newer schema version in read-only mode; writes will be refused to preserve unknown fields"
        );
        cfg.future_schema_readonly = true;
        cfg.validate();
        return cfg;
    }
    let _ = is_future_schema;
    migrate(cfg)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SchemaVersionKind {
    Known(u32),
    Future(Option<u64>),
    Unknown,
}

fn classify_schema_version_value(value: Option<&serde_json::Value>) -> SchemaVersionKind {
    match value {
        None => SchemaVersionKind::Unknown,
        Some(serde_json::Value::Number(n)) => {
            if let Some(u) = n.as_u64() {
                if u > u64::from(SCHEMA_VERSION) {
                    SchemaVersionKind::Future(Some(u))
                } else {
                    SchemaVersionKind::Known(u as u32)
                }
            } else if let Some(f) = n.as_f64() {
                if f > f64::from(SCHEMA_VERSION) {
                    SchemaVersionKind::Future(None)
                } else if f >= 0.0 {
                    SchemaVersionKind::Known(f as u32)
                } else {
                    SchemaVersionKind::Unknown
                }
            } else {
                SchemaVersionKind::Future(None)
            }
        }
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            if let Ok(u) = trimmed.parse::<u128>() {
                if u > u128::from(SCHEMA_VERSION) {
                    SchemaVersionKind::Future(u64::try_from(u).ok())
                } else {
                    SchemaVersionKind::Known(u as u32)
                }
            } else if let Ok(f) = trimmed.parse::<f64>() {
                if f > f64::from(SCHEMA_VERSION) {
                    SchemaVersionKind::Future(None)
                } else {
                    SchemaVersionKind::Unknown
                }
            } else {
                SchemaVersionKind::Unknown
            }
        }
        Some(_) => SchemaVersionKind::Unknown,
    }
}

fn classify_schema_version_str(text: &str) -> SchemaVersionKind {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(v) => classify_schema_version_value(v.get("schema_version")),
        Err(_) => SchemaVersionKind::Unknown,
    }
}

fn classify_schema_version_bytes(bytes: &[u8]) -> SchemaVersionKind {
    match serde_json::from_slice::<serde_json::Value>(bytes) {
        Ok(v) => classify_schema_version_value(v.get("schema_version")),
        Err(_) => SchemaVersionKind::Unknown,
    }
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

/// Path of the one-time pre-v4 backup created before the first v4 write over
/// an on-disk `schema_version == 3` config file.
pub(crate) fn v3_backup_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".v3.backup");
    PathBuf::from(os)
}

fn write_atomic_backup_once(backup: &Path, existing_bytes: &[u8]) -> std::io::Result<()> {
    if backup.is_file() {
        return Ok(());
    }
    if backup.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("backup path is not a regular file: {}", backup.display()),
        ));
    }
    let mut tmp_os = backup.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let backup_tmp = PathBuf::from(tmp_os);
    fs::write(&backup_tmp, existing_bytes)?;
    if let Err(e) = fs::rename(&backup_tmp, backup) {
        let _ = fs::remove_file(&backup_tmp);
        return Err(e);
    }
    Ok(())
}

/// Enforce future-schema write protection and exact backup provenance before
/// writing `cfg` over an existing file:
/// - On-disk `schema_version > SCHEMA_VERSION`: refuse destructive overwrite.
/// - On-disk `schema_version < 3`: create `<path>.v2.backup` only (never `.v3.backup`).
/// - On-disk `schema_version == 3`: create `<path>.v3.backup` only.
///
/// Aborts with `Err` if backup creation fails so the write never proceeds without a safety net.
fn guard_and_backup_before_write(path: &Path, cfg: &AppConfig) -> std::io::Result<()> {
    if cfg.future_schema_readonly || cfg.schema_version > SCHEMA_VERSION {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "refusing to overwrite future-schema config (schema_version={}, supported={})",
                cfg.schema_version, SCHEMA_VERSION
            ),
        ));
    }
    if !path.exists() {
        return Ok(());
    }
    let existing_bytes = fs::read(path)?;
    let existing_clean = existing_bytes
        .strip_prefix(&[0xEF, 0xBB, 0xBF])
        .unwrap_or(&existing_bytes);
    let existing_version = match classify_schema_version_bytes(existing_clean) {
        SchemaVersionKind::Future(raw_ver) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "refusing to overwrite on-disk future-schema config (on_disk_schema_version={:?}, supported={})",
                    raw_ver, SCHEMA_VERSION
                ),
            ));
        }
        SchemaVersionKind::Known(v) => u64::from(v),
        SchemaVersionKind::Unknown => 0,
    };
    if cfg.schema_version >= 3 && existing_version < 3 {
        write_atomic_backup_once(&v2_backup_path(path), &existing_bytes)?;
    } else if cfg.schema_version >= 4 && existing_version == 3 {
        write_atomic_backup_once(&v3_backup_path(path), &existing_bytes)?;
    }
    Ok(())
}

pub(crate) fn save_config_to(path: &Path, cfg: &AppConfig) -> std::io::Result<()> {
    guard_and_backup_before_write(path, cfg)?;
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
