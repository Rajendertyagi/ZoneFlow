//! Windows Start Menu `.lnk` shortcut and Registry Uninstall enumeration.

use super::{verified_exe, AppCandidate};
use crate::core::contracts::app_text::clean_label;
use std::collections::HashMap;

#[cfg(windows)]
pub(super) fn hidden_command(program: &str) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = std::process::Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Resolve a Start Menu `.lnk` to its target with `IShellLinkW::GetPath`.
/// COM is initialized and uninitialized in matched pairs on this thread; the
/// wide path buffer is NUL-terminated and lives for the whole call.
///
/// Only `GetPath` is used — `IShellLinkW::GetArguments` and
/// `GetWorkingDirectory` are deliberately ignored. `AppEntry` stores a single
/// verified exe path and `config::Zone` has no argument or working-directory
/// fields, so preserving them would require a config-schema and UI change.
/// Embedding them in the stored path string would be a fragile hack. The
/// resolved target exe is therefore launched with no arguments and the default
/// working directory (documented in README "Known limitations").
#[cfg(windows)]
pub(super) fn resolve_lnk_target(lnk: &std::path::Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::{Interface, PCWSTR};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_ALL,
        COINIT_APARTMENTTHREADED, STGM_READ,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

    let wide: Vec<u16> = lnk
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `CoInitializeEx` is paired with `CoUninitialize` on every path.
    // `wide` is a live NUL-terminated UTF-16 string; `buf` is a local, aligned
    // UTF-16 buffer whose length is passed to `GetPath`. No pointer escapes.
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if !init.is_ok() {
            return None;
        }
        let result = (|| {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_ALL).ok()?;
            // Load the .lnk file into the ShellLink object. `SetPath` would set
            // the *target*, not read the shortcut — a classic mix-up.
            let file: IPersistFile = link.cast().ok()?;
            file.Load(PCWSTR(wide.as_ptr()), STGM_READ).ok()?;
            let mut buf = [0u16; 2048];
            link.GetPath(&mut buf, std::ptr::null_mut(), 0).ok()?;
            let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let target = String::from_utf16_lossy(&buf[..n]);
            (!target.is_empty()).then_some(target)
        })();
        CoUninitialize();
        result
    }
}

#[cfg(windows)]
pub(super) fn scan_lnk_dir(dir: &std::path::Path, depth: u32, out: &mut Vec<AppCandidate>) {
    if depth > 2 {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan_lnk_dir(&path, depth + 1, out);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
        {
            // Resolve the real target; a shortcut stem is a label, not an exe.
            let Some(target) = resolve_lnk_target(&path) else {
                continue;
            };
            let Some((exe, full)) = verified_exe(&target, |p| std::path::Path::new(p).is_file())
            else {
                continue;
            };
            // The label is derived from the target executable's file name via
            // clean_label(&exe), NOT from the shortcut's file name. Priority 2:
            // Start Menu .lnk target-exe label.
            let label = clean_label(&exe);
            if label.is_empty() {
                continue;
            }
            out.push(AppCandidate {
                label,
                exe,
                path: full,
                priority: 2,
            });
        }
    }
}

/// NUL-terminated UTF-16 for Win32 string parameters.
#[cfg(windows)]
pub(super) fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Split an `HKLM\...` / `HKCU\...` path into (hive handle, subpath, long
/// hive name). The long name is what `reg query` printed as the map key
/// prefix, so produced keys keep the old shape.
#[cfg(windows)]
pub(super) fn split_registry_hive(
    key: &str,
) -> Option<(windows::Win32::System::Registry::HKEY, &str, &'static str)> {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    if let Some(rest) = key.strip_prefix("HKLM\\") {
        Some((HKEY_LOCAL_MACHINE, rest, "HKEY_LOCAL_MACHINE"))
    } else if let Some(rest) = key.strip_prefix("HKCU\\") {
        Some((HKEY_CURRENT_USER, rest, "HKEY_CURRENT_USER"))
    } else {
        None
    }
}

/// Read one string value (`REG_SZ` / `REG_EXPAND_SZ`, returned unexpanded
/// exactly as `reg query` printed it) from an open key. `None` for a
/// missing value, a non-string type, an empty string, or any API error —
/// the same "no entry" outcome the subprocess parser produced.
#[cfg(windows)]
pub(super) fn query_reg_string(
    hkey: windows::Win32::System::Registry::HKEY,
    value_name: &str,
) -> Option<String> {
    use windows::Win32::System::Registry::{RegQueryValueExW, REG_EXPAND_SZ, REG_SZ};
    let name_wide = wide_null(value_name);
    let mut value_type = windows::Win32::System::Registry::REG_VALUE_TYPE::default();
    let mut size: u32 = 0;
    // SAFETY: a null data buffer with a size out-param is the documented
    // size/type probe; `name_wide` outlives both calls.
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            windows::core::PCWSTR(name_wide.as_ptr()),
            None,
            Some(&mut value_type),
            None,
            Some(&mut size),
        )
    };
    if status.is_err() || (value_type != REG_SZ && value_type != REG_EXPAND_SZ) || size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    // SAFETY: `buf` is exactly `size` bytes and stays alive for the call;
    // `size` is updated to the bytes actually copied.
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            windows::core::PCWSTR(name_wide.as_ptr()),
            None,
            Some(&mut value_type),
            Some(buf.as_mut_ptr()),
            Some(&mut size),
        )
    };
    if status.is_err() {
        return None;
    }
    buf.truncate(size as usize);
    let units: Vec<u16> = buf
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let text = String::from_utf16_lossy(&units);
    let text = text.trim_end_matches('\0').trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Recursive walk behind [`reg_values`]: record `value_name` at `path`
/// when present, then recurse into every subkey (the old `reg query /s`
/// was recursive too). Depth is capped well above the shallow Uninstall
/// tree shape so a pathological key cannot recurse without bound.
#[cfg(windows)]
pub(super) fn collect_reg_values(
    hkey: windows::Win32::System::Registry::HKEY,
    path: &str,
    value_name: &str,
    depth: u32,
    out: &mut HashMap<String, String>,
) {
    use windows::Win32::Foundation::ERROR_NO_MORE_ITEMS;
    use windows::Win32::System::Registry::{RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, KEY_READ};
    if let Some(value) = query_reg_string(hkey, value_name) {
        out.insert(path.to_string(), value);
    }
    if depth >= 32 {
        return;
    }
    let mut index: u32 = 0;
    loop {
        let mut name_buf = [0u16; 256];
        let mut name_len = name_buf.len() as u32;
        // SAFETY: the buffer is valid for the call and `name_len` carries
        // its capacity in, then the copied character count out.
        let status = unsafe {
            RegEnumKeyExW(
                hkey,
                index,
                Some(windows::core::PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                None,
                None,
                None,
            )
        };
        if status == ERROR_NO_MORE_ITEMS || status.is_err() {
            break;
        }
        index += 1;
        let sub_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        let sub_wide = wide_null(&sub_name);
        let mut sub_hkey = windows::Win32::System::Registry::HKEY::default();
        // SAFETY: `sub_wide` outlives the open call; the returned handle is
        // closed exactly once below after the recursive walk.
        let opened = unsafe {
            RegOpenKeyExW(
                hkey,
                windows::core::PCWSTR(sub_wide.as_ptr()),
                None,
                KEY_READ,
                &mut sub_hkey,
            )
        };
        if opened.is_err() {
            continue;
        }
        collect_reg_values(
            sub_hkey,
            &format!("{path}\\{sub_name}"),
            value_name,
            depth + 1,
            out,
        );
        // SAFETY: `sub_hkey` came from the successful open above and is
        // closed exactly once here.
        unsafe {
            let _ = RegCloseKey(sub_hkey);
        }
    }
}

/// Read one registry value for every subkey of `key`, keyed by the full subkey
/// path. This lets us associate `DisplayIcon` / `InstallLocation` with the
/// right `DisplayName` instead of guessing from the label. In-process
/// registry reads replace the old `reg query /s /v <name>` subprocess
/// (same recursive semantics, same full-path keys, same empty-on-error
/// behaviour). This process is 64-bit, like `reg.exe`, so the default
/// registry view matches: `HKLM\SOFTWARE` is the 64-bit view and the
/// explicit `WOW6432Node` key covers 32-bit registrations.
#[cfg(windows)]
pub(super) fn reg_values(key: &str, value_name: &str) -> HashMap<String, String> {
    use windows::Win32::System::Registry::{RegCloseKey, RegOpenKeyExW, KEY_READ};
    let mut out = HashMap::new();
    let Some((hive, subpath, hive_name)) = split_registry_hive(key) else {
        return out;
    };
    let subpath_wide = wide_null(subpath);
    let mut hkey = windows::Win32::System::Registry::HKEY::default();
    // SAFETY: `subpath_wide` outlives the open call; the returned handle is
    // closed exactly once below.
    let opened = unsafe {
        RegOpenKeyExW(
            hive,
            windows::core::PCWSTR(subpath_wide.as_ptr()),
            None,
            KEY_READ,
            &mut hkey,
        )
    };
    if opened.is_err() {
        return out;
    }
    collect_reg_values(
        hkey,
        &format!("{hive_name}\\{subpath}"),
        value_name,
        0,
        &mut out,
    );
    // SAFETY: `hkey` came from the successful open above and is closed
    // exactly once here.
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    out
}

#[cfg(windows)]
pub(super) fn scan_uninstall_key(key: &str, out: &mut Vec<AppCandidate>) {
    let names = reg_values(key, "DisplayName");
    let icons = reg_values(key, "DisplayIcon");
    let locations = reg_values(key, "InstallLocation");
    for (subkey, name) in names {
        let label = clean_label(&name);
        if label.is_empty() {
            continue;
        }
        // Only an existing .exe is a fact. If neither value yields one, skip
        // the entry entirely — Running and Browse sources still cover it.
        let verified = icons
            .get(&subkey)
            .and_then(|icon| verified_exe(icon, |p| std::path::Path::new(p).is_file()))
            .or_else(|| {
                locations
                    .get(&subkey)
                    .and_then(|loc| verified_exe(loc, |p| std::path::Path::new(p).is_file()))
            });
        let Some((exe, path)) = verified else {
            continue;
        };
        // Priority 3: registry DisplayName is the highest-quality label source.
        out.push(AppCandidate {
            label,
            exe,
            path,
            priority: 3,
        });
    }
}
