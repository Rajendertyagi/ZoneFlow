use windows::core::{HRESULT, PCWSTR};
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyW, RegDeleteValueW, RegOpenKeyW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, REG_SZ,
};

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const APP_NAME: &str = "ZoneFlowStudio";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Returns `true` when a registry delete failed only because the value was
/// already absent (`ERROR_FILE_NOT_FOUND`). In that case the desired state —
/// no auto-start value — is already in place, so the operation is a success
/// rather than an error (R-01). Kept pure so it can be unit-tested without
/// touching the real registry.
fn is_absent_value_error(code: HRESULT) -> bool {
    code == HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0)
}

/// Enable or disable launching the app at Windows login by writing/removing the
/// Run registry value. The registry key is unchanged from the original code.
///
/// Returns a descriptive error on every failure path so callers can surface a
/// real failure instead of reporting a false "settings saved" success. The key
/// handle is always closed exactly once after `RegCreateKeyW` succeeds, even
/// when the value write/delete fails.
pub fn set_auto_start(enable: bool) -> Result<(), String> {
    // Resolve the executable path before touching the registry so a failure can
    // be reported and handled without leaving an open key behind. When disabling,
    // no path is needed (the registry value is simply deleted).
    let exe = if enable {
        match std::env::current_exe() {
            Ok(p) => Some(p),
            Err(e) => {
                return Err(format!(
                    "failed to resolve current exe path for auto-start: {e}"
                ));
            }
        }
    } else {
        None
    };

    // SAFETY: `key_path`, `name` and `v` are UTF-16 vectors kept alive for the
    // whole block, so their `PCWSTR`/byte pointers stay valid for every registry
    // call. `hkey` starts as a null handle and is only used after
    // `RegCreateKeyW` succeeds; `RegCloseKey` is called on it exactly once on
    // every path after that. `bytes` is a byte view over the live `v` buffer
    // with the correct length (`v.len() * 2` bytes for UTF-16 code units). No
    // pointer escapes this block and all calls are synchronous.
    unsafe {
        let key_path = wide(RUN_KEY);
        let mut hkey: HKEY = HKEY::default();
        if let Err(e) = RegCreateKeyW(HKEY_CURRENT_USER, PCWSTR(key_path.as_ptr()), &mut hkey).ok()
        {
            return Err(format!("failed to open Run registry key: {e}"));
        }
        let name = wide(APP_NAME);
        // Capture the first operation error but still close the key below. A
        // close failure is reported only when no earlier, more specific error
        // exists (otherwise it is logged so it is not silently lost).
        let mut result: Result<(), String> = Ok(());
        if let Some(exe) = exe {
            let value = format!("\"{}\"", exe.to_string_lossy());
            let v = wide(&value);
            let bytes: &[u8] = std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2);
            if let Err(e) =
                RegSetValueExW(hkey, PCWSTR(name.as_ptr()), None, REG_SZ, Some(bytes)).ok()
            {
                result = Err(format!("failed to set auto-start registry value: {e}"));
            }
        } else if let Err(e) = RegDeleteValueW(hkey, PCWSTR(name.as_ptr())).ok() {
            // Deleting an already-absent value is not a failure: the desired
            // state (no auto-start entry) is already achieved (R-01). Every
            // other error still propagates with the original message.
            if !is_absent_value_error(e.code()) {
                result = Err(format!("failed to delete auto-start registry value: {e}"));
            }
        }
        if let Err(e) = RegCloseKey(hkey).ok() {
            if result.is_ok() {
                result = Err(format!("failed to close Run registry key: {e}"));
            } else {
                tracing::warn!(error = %e, "RegCloseKey failed in set_auto_start");
            }
        }
        result
    }
}

/// Returns `true` when the Run registry value for this app is present, i.e. the
/// app is configured to start at Windows login. Used to initialise the Settings
/// toggle from the actual system state (the config value is the authoritative
/// source that `set_auto_start` applies at startup).
pub fn is_auto_start() -> bool {
    // SAFETY: `key_path` and `name` are UTF-16 vectors kept alive for the whole
    // block, so their `PCWSTR` pointers stay valid for every registry call.
    // `hkey` starts as a null handle and is only used after `RegOpenKeyW`
    // succeeds; `RegCloseKey` is called on it exactly once afterwards. `len` is
    // a local `i32` whose address and size match the DWORD `RegQueryValueW`
    // expects. No pointer escapes this block and all calls are synchronous.
    unsafe {
        let key_path = wide(RUN_KEY);
        let mut hkey: HKEY = HKEY::default();
        if RegOpenKeyW(HKEY_CURRENT_USER, PCWSTR(key_path.as_ptr()), &mut hkey).is_err() {
            return false;
        }
        let name = wide(APP_NAME);
        // Query only the value's size. `RegQueryValueExW` with a null data
        // buffer is the documented presence probe: it returns success (and the
        // required size) when the value exists, ERROR_FILE_NOT_FOUND otherwise.
        let mut len: u32 = 0;
        let status = RegQueryValueExW(
            hkey,
            PCWSTR(name.as_ptr()),
            None,
            None,
            None,
            Some(&mut len),
        );
        if let Err(e) = RegCloseKey(hkey).ok() {
            tracing::warn!(error = %e, "RegCloseKey failed in is_auto_start");
        }
        status.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::{is_absent_value_error, set_auto_start};
    use windows::core::HRESULT;
    use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND};

    /// Compile-time proof that registry failures are returned to the caller
    /// instead of being swallowed. The test never invokes the function (which
    /// would touch the real registry); it only pins the signature.
    #[test]
    fn set_auto_start_returns_a_descriptive_result() {
        let _signature: fn(bool) -> Result<(), String> = set_auto_start;
    }

    /// Real registry round-trip, opt-in only (`cargo test -- --ignored`).
    /// Refuses to run when a value already exists, so a real autostart
    /// configuration is never clobbered.
    #[test]
    #[ignore = "writes HKCU Run; run explicitly"]
    fn auto_start_registry_round_trip() {
        use super::is_auto_start;
        if is_auto_start() {
            eprintln!("existing autostart value; skipping to avoid clobbering it");
            return;
        }
        set_auto_start(true).expect("enable autostart");
        assert!(is_auto_start(), "Run value must exist after enabling");
        set_auto_start(false).expect("disable autostart");
        assert!(!is_auto_start(), "Run value must be gone after disabling");
    }

    /// ERROR_FILE_NOT_FOUND means the value is already gone, so disabling is a
    /// success (R-01). A different HRESULT must still be reported as a genuine
    /// failure. Pure test — no registry access.
    #[test]
    fn absent_value_error_is_recognized_but_other_errors_are_not() {
        assert!(is_absent_value_error(HRESULT::from_win32(
            ERROR_FILE_NOT_FOUND.0
        )));
        assert!(!is_absent_value_error(HRESULT::from_win32(
            ERROR_ACCESS_DENIED.0
        )));
    }
}
