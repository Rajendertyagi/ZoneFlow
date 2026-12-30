//! Isolated Win32 physical monitor enumeration and lookup helpers (Layer 2).
//!
//! Uses `MonitorFromWindow(MONITOR_DEFAULTTONULL)`, `GetMonitorInfoW` with
//! `MONITORINFOEXW`, and `EnumDisplayMonitors`. Never calls `GetDpiForMonitor`
//! and never persists `HMONITOR` handles.

use crate::core::dock::MonitorInfo;
use crate::core::engine_core::Rect;
use std::mem::size_of;
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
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
