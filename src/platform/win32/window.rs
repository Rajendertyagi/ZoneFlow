//! Win32 window queries, work-area metrics, elevation checks, and focus helpers.

#[path = "monitors.rs"]
pub mod monitors;
pub use monitors::*;

use crate::core::engine_core::{border_offsets, Rect};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    QueryFullProcessImageNameW, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetClassNameW, GetForegroundWindow, GetWindowLongPtrW, GetWindowPlacement,
    GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    SetForegroundWindow, ShowWindow, SystemParametersInfoW, WindowFromPoint, GA_ROOT, GWL_EXSTYLE,
    GWL_STYLE, SPI_GETWORKAREA, SW_RESTORE, WINDOWPLACEMENT, WS_EX_TOOLWINDOW, WS_SIZEBOX,
};

/// Default number of times a window position is applied to work around DWM's
/// async snap. Used by `execute_zone` for callers without a config; callers
/// that have a config use [`move_window_with_retries`] with
/// `settings.dwm_snap_retries` instead.
pub(super) const DWM_SNAP_RETRIES: u32 = 2;

/// Default minimum window size (px) used when no config is available. Callers
/// that have a config pass `settings.min_window_px` to
/// [`find_window_by_paths_min`] / [`execute_zone_with_config`] instead.
pub(super) const DEFAULT_MIN_WINDOW_PX: i32 = 150;

/// Work area of the primary monitor (excludes taskbar). Nothing hardcoded.
pub fn work_area() -> Rect {
    // SAFETY: `SystemParametersInfoW` is called with `SPI_GETWORKAREA` and a pointer
    // to a local, correctly aligned `RECT` that stays alive for the whole call. The
    // `pvParam` buffer is only written to (never read) and `fWinIni` is zero, so no
    // user profile is persisted. No pointer escapes this block.
    unsafe {
        let mut r = RECT::default();
        let ok = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut r as *mut _ as *mut _),
            Default::default(),
        );
        if ok.is_ok() && (r.right - r.left) > 0 {
            Rect {
                x: r.left,
                y: r.top,
                w: r.right - r.left,
                h: r.bottom - r.top,
            }
        } else {
            Rect {
                x: 0,
                y: 0,
                w: 1920,
                h: 1040,
            }
        }
    }
}

/// The window's visible-frame rect (DWM extended frame bounds), falling
/// back to the outer `GetWindowRect` when DWM refuses. Zone rects are
/// frame rects (see the border compensation in `move_window_with_retries`),
/// so snapped-ness comparisons must use this, not the outer rect, which
/// includes invisible resize borders. Returns a zero rect when both
/// queries fail (dead window).
pub(crate) fn window_frame_rect(hwnd: HWND) -> Rect {
    // SAFETY: `hwnd` is a caller-supplied handle used only for these
    // synchronous calls. Both output `RECT`s are locals that live for the
    // whole call; the DWM attribute id and byte size match `RECT`. No
    // pointer escapes.
    unsafe {
        let mut dwm = RECT::default();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut dwm as *mut _ as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
        {
            return Rect {
                x: dwm.left,
                y: dwm.top,
                w: dwm.right - dwm.left,
                h: dwm.bottom - dwm.top,
            };
        }
        let mut win = RECT::default();
        if GetWindowRect(hwnd, &mut win).is_ok() {
            return Rect {
                x: win.left,
                y: win.top,
                w: win.right - win.left,
                h: win.bottom - win.top,
            };
        }
        Rect::default()
    }
}

pub(super) fn invisible_borders(hwnd: HWND) -> (i32, i32, i32, i32) {
    // SAFETY: `hwnd` is a caller-supplied window handle used only for the duration
    // of these synchronous calls. Both output `RECT`s are local, aligned, and live
    // for the whole call; the DWM attribute id and byte size match `RECT`. No
    // pointers escape this block and the handle is not used after it returns.
    unsafe {
        let mut win = RECT::default();
        if GetWindowRect(hwnd, &mut win).is_err() {
            return (0, 0, 0, 0);
        }
        let mut dwm = RECT::default();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut dwm as *mut _ as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_err()
        {
            return (0, 0, 0, 0);
        }
        border_offsets(
            Rect {
                x: win.left,
                y: win.top,
                w: win.right - win.left,
                h: win.bottom - win.top,
            },
            Rect {
                x: dwm.left,
                y: dwm.top,
                w: dwm.right - dwm.left,
                h: dwm.bottom - dwm.top,
            },
        )
    }
}

/// Owning process id of `hwnd` (0 when the query fails). Used by the F7
/// auto-snap path to resolve the window's executable path.
pub fn window_pid(hwnd: HWND) -> u32 {
    // SAFETY: `hwnd` is a caller-supplied handle used only for this
    // synchronous call; `pid` is a local out-param.
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        pid
    }
}

/// Whether `hwnd` has the `WS_SIZEBOX` style (user-resizable). Non-resizable
/// windows are auto-snapped move-only (F7): their size is kept and only the
/// top-left moves to the zone origin.
pub fn window_has_sizebox(hwnd: HWND) -> bool {
    // SAFETY: `hwnd` is a caller-supplied handle used only for this
    // synchronous call; GetWindowLongPtrW takes no caller pointers.
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        (style as u32 & WS_SIZEBOX.0) != 0
    }
}

/// Full image path of a process, via `OpenProcess` +
/// `QueryFullProcessImageNameW`. `pub(crate)` so app enumeration can reuse the
/// single Win32 implementation instead of duplicating it (Decision 1).
pub(crate) fn process_path(pid: u32) -> Option<String> {
    // SAFETY: `OpenProcess` is checked with `.ok()?`, so `h` is a valid handle that
    // we close exactly once. `buf` is a 1024-element `u16` array; its pointer and
    // the capacity in `len` are passed to `QueryFullProcessImageNameW`, which on
    // success writes at most `len` UTF-16 units plus a NUL terminator and reports
    // the character count (excluding NUL) back in `len`. We clamp the read slice
    // to the buffer length, so `buf[..n]` is always in bounds.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let res = QueryFullProcessImageNameW(
            h,
            PROCESS_NAME_FORMAT(0),
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        if let Err(e) = windows::Win32::Foundation::CloseHandle(h) {
            tracing::warn!(error = %e, "CloseHandle failed after process path lookup");
        }
        if res.is_err() {
            return None;
        }
        let n = (len as usize).min(buf.len());
        Some(
            OsString::from_wide(&buf[..n])
                .to_string_lossy()
                .into_owned(),
        )
    }
}

pub fn window_title(hwnd: HWND) -> String {
    // SAFETY: `hwnd` is valid for the call. `buf` is a 512-element `u16` array;
    // `GetWindowTextW` copies at most 511 characters plus a NUL terminator and
    // returns the character count (excluding NUL). We clamp the slice to the
    // buffer length, so `buf[..n]` is always in bounds.
    unsafe {
        let mut buf = [0u16; 512];
        let n = GetWindowTextW(hwnd, &mut buf);
        let n = (n as usize).min(buf.len());
        String::from_utf16_lossy(&buf[..n])
    }
}

pub fn window_class_name(hwnd: HWND) -> String {
    // SAFETY: `hwnd` is valid for the call. `buf` is a 256-element `u16` array;
    // `GetClassNameW` copies at most 255 characters plus a NUL terminator and
    // returns the character count (excluding NUL). Clamping to `buf.len()` keeps
    // the slice strictly in bounds.
    unsafe {
        let mut buf = [0u16; 256];
        let n = GetClassNameW(hwnd, &mut buf);
        let n = (n as usize).min(buf.len());
        String::from_utf16_lossy(&buf[..n])
    }
}

/// Default-threshold helper kept for callers without a config. The config-driven
/// path uses [`is_real_window_min`] directly with `settings.min_window_px`.
#[allow(dead_code)]
pub(super) fn is_real_window(hwnd: HWND) -> bool {
    is_real_window_min(hwnd, DEFAULT_MIN_WINDOW_PX)
}

/// Pure size/cloaked decision for the iconic branch of
/// [`is_real_window_min_allow_iconic`]: a cloaked-minimized window (on
/// another virtual desktop) is never eligible, and the normal (restored)
/// rect must exceed `min_px` on both axes. Factored pure so the
/// cloaked-minimized branch is unit-testable without a second virtual
/// desktop.
pub(super) fn iconic_rect_eligible(cloaked: bool, normal: RECT, min_px: i32) -> bool {
    !cloaked && (normal.right - normal.left) > min_px && (normal.bottom - normal.top) > min_px
}

pub(super) fn is_real_window_min_inner(hwnd: HWND, min_px: i32, allow_iconic: bool) -> bool {
    // SAFETY: `hwnd` is valid for the duration of the calls. `r` and
    // `placement` are local, correctly aligned structs whose addresses are
    // valid for `GetWindowRect` / `GetWindowPlacement`.
    // `IsWindowVisible`, `IsIconic` and `GetWindowLongPtrW` take no caller
    // pointers. All calls are synchronous and no pointer escapes this block.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        if (ex & WS_EX_TOOLWINDOW.0 as isize) != 0 {
            return false;
        }
        if allow_iconic && IsIconic(hwnd).as_bool() {
            // Cloaked-minimized (another virtual desktop) must remain
            // ineligible: restoring it would yank a window off that desktop.
            let cloaked = is_cloaked(hwnd);
            if cloaked {
                return false;
            }
            let mut placement = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if GetWindowPlacement(hwnd, &mut placement).is_err() {
                return false;
            }
            return iconic_rect_eligible(cloaked, placement.rcNormalPosition, min_px);
        }
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() {
            return false;
        }
        (r.right - r.left) > min_px && (r.bottom - r.top) > min_px
    }
}

/// Whether `hwnd` is a visible, non-tool window larger than `min_px` on both
/// axes. `is_real_window` keeps the historical 150 px default so existing
/// callers are unchanged; pass `settings.min_window_px` here when a config is
/// available.
///
/// # Safety contract
/// `hwnd` must be a valid window handle for the duration of the call.
pub fn is_real_window_min(hwnd: HWND, min_px: i32) -> bool {
    is_real_window_min_inner(hwnd, min_px, false)
}

/// Like [`is_real_window_min`], but a minimized (iconic) window is also
/// eligible when it is not cloaked and its normal (restored) rect exceeds
/// `min_px` on both axes. Used only at arrange sites for windows the user
/// explicitly assigned to zones, so a minimized assigned app can be
/// restored and placed instead of failing with "no arrangeable window".
/// Hidden, cloaked, 0x0 and tool windows remain ineligible.
///
/// # Safety contract
/// `hwnd` must be a valid window handle for the duration of the call.
pub fn is_real_window_min_allow_iconic(hwnd: HWND, min_px: i32) -> bool {
    is_real_window_min_inner(hwnd, min_px, true)
}

pub fn focus_window(hwnd: HWND) {
    // SAFETY: `hwnd` is valid for the duration of both synchronous calls and
    // neither function takes a caller-owned pointer that outlives the block.
    unsafe {
        if !ShowWindow(hwnd, SW_RESTORE).as_bool() {
            tracing::debug!("ShowWindow(SW_RESTORE) reported the window was previously hidden");
        }
        if !SetForegroundWindow(hwnd).as_bool() {
            tracing::debug!("SetForegroundWindow was refused (Windows focus-stealing prevention)");
        }
    }
}

/// Whether a window is currently minimized (iconic).
pub fn is_iconic(hwnd: HWND) -> bool {
    // SAFETY: `IsIconic` takes a window handle by value and writes no caller memory.
    unsafe { IsIconic(hwnd).as_bool() }
}

/// Whether `hwnd` is DWM-cloaked (on another virtual desktop or in
/// minimized/UWP-suspended state, F3). Any non-zero `DWMWA_CLOAKED`
/// value counts as cloaked; a failed query is treated as not cloaked
/// (the window passed the visible/size filters, so a query failure is
/// most likely a dying handle that later filters will drop).
pub fn is_cloaked(hwnd: HWND) -> bool {
    // SAFETY: `hwnd` is valid for the call; `value` is a local i32 whose
    // address/size match the DWORD DWM writes for DWMWA_CLOAKED.
    unsafe {
        let mut value: i32 = 0;
        match DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut value as *mut _ as *mut _,
            std::mem::size_of::<i32>() as u32,
        ) {
            Ok(()) => value != 0,
            Err(e) => {
                tracing::debug!(error = %e, hwnd = hwnd.0 as isize, "DwmGetWindowAttribute(CLOAKED) failed; treating as not cloaked");
                false
            }
        }
    }
}

/// Whether the process `pid` runs elevated. Access denied at any step
/// is treated as elevated (conservative: an elevated target cannot be
/// reliably focused/moved by a non-elevated ZoneFlow, §7 B6).
pub(super) fn pid_is_elevated(pid: u32) -> bool {
    // SAFETY: every handle is checked and closed exactly once; `token`
    // and `elevation` are locals that live for the whole call and whose
    // addresses/sizes match the Win32 contracts. No pointer escapes.
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return true;
        };
        let mut token = windows::Win32::Foundation::HANDLE::default();
        let token_ok = OpenProcessToken(process, TOKEN_QUERY, &mut token).is_ok();
        if let Err(e) = windows::Win32::Foundation::CloseHandle(process) {
            tracing::debug!(error = %e, "CloseHandle failed after elevation probe");
        }
        if !token_ok {
            return true;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned: u32 = 0;
        let info_ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
        .is_ok();
        if let Err(e) = windows::Win32::Foundation::CloseHandle(token) {
            tracing::debug!(error = %e, "CloseHandle failed after elevation probe");
        }
        if !info_ok {
            return true;
        }
        elevation.TokenIsElevated != 0
    }
}

/// Our own elevation, probed once and cached (§7: per-candidate probes
/// only; own state never changes during a run).
pub(super) fn own_is_elevated() -> bool {
    static OWN_ELEVATED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OWN_ELEVATED.get_or_init(|| pid_is_elevated(std::process::id()))
}

/// Whether `hwnd`'s owning process is elevated (F3 eligibility).
pub fn is_elevated(hwnd: HWND) -> bool {
    // SAFETY: `hwnd` is valid for the call; `pid` is a local out-param.
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return true; // unknown owner: treat conservatively as elevated
        }
        pid_is_elevated(pid)
    }
}

/// Whether an unsnap restore must be skipped for `hwnd` because its process
/// is elevated while we are not (F4, §7 B6): a non-elevated ZoneFlow cannot
/// reliably resize an elevated window. Shared by `restore_active` and the
/// worker's `RestoreUnsnap` handler.
pub fn elevation_blocks(hwnd: HWND) -> bool {
    is_elevated(hwnd) && !own_is_elevated()
}

/// Focus `hwnd` with the `AttachThreadInput` wrap (F3): temporarily
/// attach to the foreground thread's input queue so
/// `SetForegroundWindow` is not refused by foreground-lock. Best
/// effort — failure is logged once, never retried in a loop.
pub(crate) fn focus_window_attached(hwnd: HWND) {
    // SAFETY: thread ids are plain u32s; `AttachThreadInput` is balanced
    // (attach/detach) on this thread; `SetForegroundWindow` takes no
    // caller pointers. Handles are used only synchronously here.
    unsafe {
        let current_tid = GetCurrentThreadId();
        let foreground = GetForegroundWindow();
        let foreground_tid = if foreground.0.is_null() {
            0
        } else {
            GetWindowThreadProcessId(foreground, None)
        };
        let attached = foreground_tid != 0
            && foreground_tid != current_tid
            && AttachThreadInput(current_tid, foreground_tid, true).as_bool();
        let ok = SetForegroundWindow(hwnd).as_bool();
        if attached {
            let _ = AttachThreadInput(current_tid, foreground_tid, false);
        }
        if !ok {
            tracing::warn!(
                hwnd = hwnd.0 as isize,
                "SetForegroundWindow refused during zone cycle (foreground lock)"
            );
        }
    }
}

pub fn window_at(x: i32, y: i32) -> Option<HWND> {
    // SAFETY: `WindowFromPoint` takes a `POINT` by value and returns an `HWND`;
    // `GetAncestor` walks that handle to its root with a valid flag. Neither
    // reads caller memory. Handles are null-checked before use. Walking to the
    // GA_ROOT fixes bug B3: WindowFromPoint can return a child control, and
    // moving that child instead of the top-level app window displaces a subcontrol.
    unsafe {
        let h = WindowFromPoint(POINT { x, y });
        if h.0.is_null() {
            return None;
        }
        let root = GetAncestor(h, GA_ROOT);
        Some(if root.0.is_null() { h } else { root })
    }
}
