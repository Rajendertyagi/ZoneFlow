//! Isolated Win32 physical monitor enumeration and lookup helpers (Layer 2).
//!
//! Uses `MonitorFromWindow(MONITOR_DEFAULTTONULL)`, `GetMonitorInfoW` with
//! `MONITORINFOEXW`, and `EnumDisplayMonitors`. Never calls `GetDpiForMonitor`
//! and never persists `HMONITOR` handles.

use crate::core::dock::MonitorInfo;
use crate::core::engine_core::Rect;
use std::collections::BTreeMap;
use std::mem::size_of;
use windows::core::BOOL;
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
    QDC_VIRTUAL_MODE_AWARE,
};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_GEN_FAILURE, ERROR_INSUFFICIENT_BUFFER, ERROR_NOT_SUPPORTED,
    ERROR_SUCCESS, HWND, LPARAM, RECT, WIN32_ERROR,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromWindow, HDC, HMONITOR, MONITORINFO,
    MONITORINFOEXW, MONITOR_DEFAULTTONULL,
};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

#[inline]
fn rect_from_win32(r: RECT) -> Rect {
    Rect {
        x: r.left,
        y: r.top,
        w: r.right.saturating_sub(r.left),
        h: r.bottom.saturating_sub(r.top),
    }
}

fn monitor_info_from_hmonitor(hmon: HMONITOR) -> Option<MonitorInfo> {
    if hmon.is_invalid() {
        return None;
    }
    let mut ex = MONITORINFOEXW {
        monitorInfo: MONITORINFO {
            cbSize: size_of::<MONITORINFOEXW>() as u32,
            ..Default::default()
        },
        szDevice: [0u16; 32],
    };
    // SAFETY: `ex` is a local `MONITORINFOEXW` with `monitorInfo.cbSize` initialized to
    // `size_of::<MONITORINFOEXW>() as u32`. Win32 `GetMonitorInfoW` inspects `cbSize`
    // and writes the extended `MONITORINFOEXW` fields into `ex`. No pointer escapes.
    let ok =
        unsafe { GetMonitorInfoW(hmon, (&mut ex as *mut MONITORINFOEXW).cast::<MONITORINFO>()) }
            .as_bool();
    if !ok {
        return None;
    }
    let monitor_rect = rect_from_win32(ex.monitorInfo.rcMonitor);
    let work_area = rect_from_win32(ex.monitorInfo.rcWork);
    // Filter out invalid / zero-area pseudo-monitors.
    if monitor_rect.w <= 0 || monitor_rect.h <= 0 || work_area.w <= 0 || work_area.h <= 0 {
        return None;
    }
    let nul_pos = ex
        .szDevice
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(ex.szDevice.len());
    let display_name = String::from_utf16_lossy(&ex.szDevice[..nul_pos]);
    let is_primary = (ex.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
    Some(MonitorInfo {
        display_name,
        monitor_rect,
        work_area,
        is_primary,
    })
}

unsafe extern "system" fn enum_monitors_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _rc: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    if lparam.0 == 0 {
        return BOOL(0);
    }
    // SAFETY: `lparam` points to the caller-owned `Vec<MonitorInfo>` alive for the
    // synchronous duration of `EnumDisplayMonitors`.
    let out = &mut *(lparam.0 as *mut Vec<MonitorInfo>);
    if let Some(info) = monitor_info_from_hmonitor(hmon) {
        out.push(info);
    }
    BOOL(1)
}

/// Enumerate all active physical monitors (excluding zero-area pseudo-monitors).
///
/// Call ONLY on initial topology snapshot, debounced display/DPI/work-area change,
/// power resume / session unlock, or explicit user picker refresh. Never poll on a timer.
pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    let mut out = Vec::new();
    // SAFETY: `out` is a local `Vec<MonitorInfo>` passed synchronously to
    // `EnumDisplayMonitors` and never escapes the call.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitors_proc),
            LPARAM(&mut out as *mut Vec<MonitorInfo> as isize),
        );
    }
    out
}

/// Query the physical monitor currently containing `hwnd` using `MONITOR_DEFAULTTONULL`.
///
/// Returns `None` if `hwnd` is invalid or does not intersect any active monitor —
/// never silently substitutes the primary monitor.
pub fn monitor_info_for_hwnd(hwnd: isize) -> Option<MonitorInfo> {
    if hwnd == 0 {
        return None;
    }
    // SAFETY: `MonitorFromWindow` is a read-only query; `MONITOR_DEFAULTTONULL`
    // returns a null `HMONITOR` if `hwnd` does not intersect any monitor.
    let hmon = unsafe { MonitorFromWindow(HWND(hwnd as *mut _), MONITOR_DEFAULTTONULL) };
    monitor_info_from_hmonitor(hmon)
}

/// Convenience helper returning just the session-scoped display device name
/// (`MONITORINFOEXW::szDevice`, e.g. `\\.\DISPLAY1`) for `hwnd`, if any.
pub fn monitor_display_name_for_hwnd(hwnd: isize) -> Option<String> {
    monitor_info_for_hwnd(hwnd).map(|m| m.display_name)
}

fn utf16_cstr_trimmed(buf: &[u16]) -> Option<String> {
    let nul_pos = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let s = String::from_utf16_lossy(&buf[..nul_pos]);
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Merge a non-empty friendly name into `map` keyed by normalized (ASCII-lowercase)
/// `szDevice`, deduplicating and joining distinct cloned display names with `" / "`.
pub(crate) fn merge_monitor_friendly_name(
    map: &mut BTreeMap<String, String>,
    sz_device: &str,
    friendly: &str,
) {
    let key = sz_device.trim().to_ascii_lowercase();
    let name = friendly.trim();
    if key.is_empty() || name.is_empty() {
        return;
    }
    match map.get_mut(&key) {
        None => {
            map.insert(key, name.to_string());
        }
        Some(existing) => {
            let already_present = existing
                .split(" / ")
                .any(|part| part.eq_ignore_ascii_case(name));
            if !already_present {
                existing.push_str(" / ");
                existing.push_str(name);
            }
        }
    }
}

/// Cold-path read-only query of display-only monitor friendly names via official Win32 CCD APIs
/// (`GetDisplayConfigBufferSizes`, `QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS | QDC_VIRTUAL_MODE_AWARE)`,
/// and `DisplayConfigGetDeviceInfo`).
///
/// Keyed by ASCII-lowercased `szDevice` (`viewGdiDeviceName`, e.g. `\\.\display1`).
/// Never called on the hot solver/WinEvent path; invoked only by `MonitorsList` and cached
/// by `topology_gen`. Gracefully returns an empty map on `ERROR_ACCESS_DENIED` (RDP / locked),
/// `ERROR_NOT_SUPPORTED` (non-WDDM), or `ERROR_GEN_FAILURE`.
pub fn query_monitor_friendly_names() -> BTreeMap<String, String> {
    const MAX_ATTEMPTS: usize = 3;
    let flags = QDC_ONLY_ACTIVE_PATHS | QDC_VIRTUAL_MODE_AWARE;
    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = Vec::new();
    let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = Vec::new();
    let mut queried_ok = false;

    for _ in 0..MAX_ATTEMPTS {
        let mut num_paths: u32 = 0;
        let mut num_modes: u32 = 0;
        // SAFETY: `num_paths` and `num_modes` are valid local `u32` out-pointers.
        let size_err =
            unsafe { GetDisplayConfigBufferSizes(flags, &mut num_paths, &mut num_modes) };
        if size_err != ERROR_SUCCESS {
            if matches!(
                size_err,
                ERROR_ACCESS_DENIED | ERROR_NOT_SUPPORTED | ERROR_GEN_FAILURE
            ) {
                return BTreeMap::new();
            }
            return BTreeMap::new();
        }
        if num_paths == 0 {
            return BTreeMap::new();
        }
        paths.resize(num_paths as usize, DISPLAYCONFIG_PATH_INFO::default());
        modes.resize(num_modes as usize, DISPLAYCONFIG_MODE_INFO::default());

        // SAFETY: `paths` and `modes` are sized to `num_paths`/`num_modes`; `currentTopologyId`
        // MUST be `None` because `QDC_DATABASE_CURRENT` is not set.
        let query_err = unsafe {
            QueryDisplayConfig(
                flags,
                &mut num_paths,
                paths.as_mut_ptr(),
                &mut num_modes,
                modes.as_mut_ptr(),
                None,
            )
        };
        if query_err == ERROR_SUCCESS {
            paths.truncate(num_paths as usize);
            queried_ok = true;
            break;
        }
        if query_err == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        return BTreeMap::new();
    }

    if !queried_ok {
        return BTreeMap::new();
    }

    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for path in &paths {
        let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            viewGdiDeviceName: [0u16; 32],
        };
        // SAFETY: `src` is a zero-initialized local `DISPLAYCONFIG_SOURCE_DEVICE_NAME` with
        // `header.{r#type, size, adapterId, id}` explicitly populated.
        let src_rc = unsafe { DisplayConfigGetDeviceInfo(&mut src.header) };
        if WIN32_ERROR(src_rc as u32) != ERROR_SUCCESS {
            continue;
        }
        let Some(sz_device) = utf16_cstr_trimmed(&src.viewGdiDeviceName) else {
            continue;
        };

        let mut tgt = DISPLAYCONFIG_TARGET_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        // SAFETY: `tgt` is a zero-initialized local `DISPLAYCONFIG_TARGET_DEVICE_NAME` with
        // `header.{r#type, size, adapterId, id}` explicitly populated.
        let tgt_rc = unsafe { DisplayConfigGetDeviceInfo(&mut tgt.header) };
        if WIN32_ERROR(tgt_rc as u32) != ERROR_SUCCESS {
            continue;
        }
        if let Some(friendly) = utf16_cstr_trimmed(&tgt.monitorFriendlyDeviceName) {
            merge_monitor_friendly_name(&mut out, &sz_device, &friendly);
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_friendly_name_deduplicates_and_joins_clones() {
        let mut map = BTreeMap::new();
        merge_monitor_friendly_name(&mut map, r"\\.\DISPLAY1", "DELL U2723QE");
        merge_monitor_friendly_name(&mut map, r"\\.\display1", "dell u2723qe");
        merge_monitor_friendly_name(&mut map, r"\\.\DISPLAY1", "LG UltraGear");
        merge_monitor_friendly_name(&mut map, r"\\.\DISPLAY2", "   ");
        assert_eq!(
            map.get(r"\\.\display1").map(String::as_str),
            Some("DELL U2723QE / LG UltraGear")
        );
        assert!(!map.contains_key(r"\\.\display2"));
    }
}
