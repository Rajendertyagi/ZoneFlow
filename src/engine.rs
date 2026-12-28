use crate::config::{AppConfig, TabBehavior, Zone};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt;
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
    DWMWA_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    QueryFullProcessImageNameW, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{KEYEVENTF_KEYUP, KEYEVENTF_UNICODE};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetClassNameW, GetForegroundWindow, GetWindow, GetWindowLongPtrW,
    GetWindowPlacement, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible, IsZoomed, SetForegroundWindow, SetWindowPlacement, SetWindowPos,
    ShowWindow, SystemParametersInfoW, WindowFromPoint, GA_ROOT, GWL_EXSTYLE, GWL_STYLE, GW_OWNER,
    SET_WINDOW_POS_FLAGS, SPI_GETWORKAREA, SW_MAXIMIZE, SW_RESTORE, SW_SHOWMINIMIZED,
    WINDOWPLACEMENT, WPF_ASYNCWINDOWPLACEMENT, WS_EX_TOOLWINDOW, WS_SIZEBOX,
};

// Pure geometry lives in `engine_core`. Re-exporting keeps the exact `engine::*`
// API that the API layer and native loop call.
use crate::engine_core::{
    border_offsets, compensate_rect, decide_attribution, describe_windows,
    duplicate_app_assignments, filter_job_windows, keys_to_events, launch_spec, launch_target,
    mover_delta, text_to_events, validate_script_path, AttributionDecision, CandidateWindow,
    KeyEvent, LaunchSpec,
};
pub use crate::engine_core::{compute_zones, zone_by_id, Rect};

/// Default number of times a window position is applied to work around DWM's
/// async snap. Used by `execute_zone` for callers without a config; callers
/// that have a config use [`move_window_with_retries`] with
/// `settings.dwm_snap_retries` instead.
const DWM_SNAP_RETRIES: u32 = 2;

/// Default minimum window size (px) used when no config is available. Callers
/// that have a config pass `settings.min_window_px` to
/// [`find_window_by_paths_min`] / [`execute_zone_with_config`] instead.
const DEFAULT_MIN_WINDOW_PX: i32 = 150;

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

fn invisible_borders(hwnd: HWND) -> (i32, i32, i32, i32) {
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

/// Top-left for a move-only (`SWP_NOSIZE`) placement so the *visible*
/// frame lands at (`x`, `y`): shift by the invisible DWM borders, the
/// same compensation the resize path applies via `compensate_rect`
/// (N7 — without it the visible frame lands ~8px off). Pure so the
/// arithmetic is unit-testable.
fn move_only_target(x: i32, y: i32, borders: (i32, i32, i32, i32)) -> (i32, i32) {
    (x - borders.0, y - borders.1)
}

/// Move `hwnd` to (`x`, `y`) keeping its current size (`SWP_NOSIZE`), for
/// non-resizable windows auto-snapped into a zone (F7).
pub fn move_window_keep_size(hwnd: HWND, x: i32, y: i32) {
    use windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE;
    let (l, t, r, b) = invisible_borders(hwnd);
    let (tx, ty) = move_only_target(x, y, (l, t, r, b));
    // SAFETY: `hwnd` is valid for the duration of the call; SetWindowPos
    // receives no borrowed pointers and is synchronous.
    unsafe {
        if let Err(e) = SetWindowPos(hwnd, None, tx, ty, 0, 0, SET_WINDOW_POS_FLAGS(SWP_NOSIZE.0)) {
            tracing::warn!(error = %e, hwnd = hwnd.0 as isize, "SetWindowPos(SWP_NOSIZE) failed during auto-snap move-only");
        }
    }
}

/// Move `hwnd` into `zone`, verifying the landed visible frame after each
/// placement and correcting it until it matches `zone` exactly and stably
/// (or the iteration budget runs out). Pass `settings.dwm_snap_retries`
/// here when a config is available. The iteration count is
/// `max(retries, 1)` — so `retries = 0` still places the window once —
/// raised to at least 3 for windows that were iconic/zoomed, whose frame
/// may need extra placements to converge after restore/un-maximize.
///
/// A single exact read-back is not trusted: custom-frame windows (e.g.
/// Chromium) can report a transiently exact extended frame during the
/// restore/un-maximize + `SetWindowPos` transition that drifts a few px
/// as the insets settle. So an exact first read is re-checked after a
/// second settle, and only a second exact read breaks the loop; any
/// mismatch instead delta-corrects the outer target from the actual
/// landed frame. Worst case: iconic/zoomed ≈ pre-settle 100ms +
/// ≤3×(place + 2×100ms) ≈ 700ms/window; visible fast path ≈ 60ms
/// (2×30ms settles on the first placement).
///
/// # Safety contract
/// `hwnd` must be a valid window handle for the duration of the call. The
/// function performs only synchronous Win32 calls with self-contained, local
/// buffers (see the inline `SAFETY` notes).
pub fn move_window_with_retries(hwnd: HWND, zone: Rect, retries: u32) {
    move_window_with_settles(
        hwnd,
        zone,
        retries,
        std::time::Duration::from_millis(100),
        std::time::Duration::from_millis(30),
        std::time::Duration::from_millis(100),
    );
}

/// Mover implementation with explicit settle durations. Production callers
/// go through [`move_window_with_retries`] (pre-settle 100ms for a
/// just-restored iconic/zoomed window, then 30ms settles for a visible
/// window or 100ms for a restored one); real-window tests call this
/// directly with 1ms settles because standard-frame test windows settle
/// instantly. Behavior is otherwise identical.
fn move_window_with_settles(
    hwnd: HWND,
    zone: Rect,
    retries: u32,
    pre_settle: std::time::Duration,
    settle_normal: std::time::Duration,
    settle_restored: std::time::Duration,
) {
    // SAFETY: `hwnd` is valid for the duration of the calls. `pref` is a local
    // `i32` whose address and size match the DWORD expected by
    // `DWMWA_WINDOW_CORNER_PREFERENCE`. `SetWindowPos` receives no borrowed
    // pointers. All calls are synchronous and self-contained.
    unsafe {
        let was_iconic = IsIconic(hwnd).as_bool();
        let was_zoomed = IsZoomed(hwnd).as_bool();
        let was_visible = ShowWindow(hwnd, SW_RESTORE);
        if !was_visible.as_bool() {
            tracing::debug!("ShowWindow(SW_RESTORE) reported the window was previously hidden");
        }
        let mut pref: i32 = 1; // DWMWCP_DONOTROUND
        if let Err(e) = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &mut pref as *mut _ as *mut _,
            std::mem::size_of::<i32>() as u32,
        ) {
            tracing::warn!(error = %e, "DwmSetWindowAttribute(corner preference) failed");
        }
        if was_iconic || was_zoomed {
            // A just-restored minimized/maximized window needs a beat to
            // leave that state (and settle its frame) before SetWindowPos
            // can place it reliably.
            std::thread::sleep(pre_settle);
        }
        let settle = if was_iconic || was_zoomed {
            settle_restored
        } else {
            settle_normal
        };
        let mut attempts = retries.max(1);
        if was_iconic || was_zoomed {
            attempts = attempts.max(3);
        }
        // Direct DWM read-back (not `window_frame_rect`, whose
        // `GetWindowRect` fallback would mask a DWM failure).
        let read_visible = || -> windows::core::Result<Rect> {
            // SAFETY: covered by the enclosing `unsafe` block. `hwnd` is
            // valid for the duration of the call; `dwm` is a local aligned
            // `RECT` that lives for the whole call and matches the
            // attribute id/size. No pointer escapes.
            let mut dwm = RECT::default();
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut dwm as *mut _ as *mut _,
                std::mem::size_of::<RECT>() as u32,
            )?;
            Ok(Rect {
                x: dwm.left,
                y: dwm.top,
                w: dwm.right - dwm.left,
                h: dwm.bottom - dwm.top,
            })
        };
        // Iteration 1 measures the invisible borders once; subsequent
        // iterations delta-correct `target_outer` from the actual landed
        // frame (authoritative) instead of re-measuring borders, which
        // can themselves be transient right after a restore.
        // Worst-case timing: iconic/zoomed ≈ pre-settle 100ms +
        // ≤3×(place + 2×100ms) ≈ 700ms/window; visible fast path ≈ 60ms.
        let (l, t, r, b) = invisible_borders(hwnd);
        let mut target_outer = compensate_rect(zone, (l, t, r, b));
        for _ in 0..attempts {
            if let Err(e) = SetWindowPos(
                hwnd,
                None,
                target_outer.x,
                target_outer.y,
                target_outer.w,
                target_outer.h,
                SET_WINDOW_POS_FLAGS(0),
            ) {
                tracing::warn!(error = %e, "SetWindowPos failed while snapping window");
            }
            // Settle before read-back: some windows (e.g. Chromium during
            // restore/un-maximize) report a transient extended frame right
            // after placement, so an immediate read can look exact while
            // the frame is still moving and settles off-target afterwards.
            std::thread::sleep(settle);
            let visible1 = match read_visible() {
                Err(e) => {
                    tracing::warn!(error = %e, hwnd = hwnd.0 as isize, "DwmGetWindowAttribute(extended frame bounds) failed after placement; treating placement as unverifiable");
                    break;
                }
                Ok(visible) => visible,
            };
            if visible1 != zone {
                let (dx, dy, dw, dh) = mover_delta(zone, visible1);
                target_outer.x += dx;
                target_outer.y += dy;
                target_outer.w += dw;
                target_outer.h += dh;
                continue;
            }
            // Exact on the first read: verify stability with a second
            // settle + read before trusting it. Only a second exact read
            // breaks the loop; a drifted second read delta-corrects the
            // outer target from the actual landed frame.
            std::thread::sleep(settle);
            let visible2 = match read_visible() {
                Err(e) => {
                    tracing::warn!(error = %e, hwnd = hwnd.0 as isize, "DwmGetWindowAttribute(extended frame bounds) failed after placement; treating placement as unverifiable");
                    break;
                }
                Ok(visible) => visible,
            };
            if visible2 == zone {
                break;
            }
            let (dx, dy, dw, dh) = mover_delta(zone, visible2);
            target_outer.x += dx;
            target_outer.y += dy;
            target_outer.w += dw;
            target_outer.h += dh;
        }
    }
}

/// Maximum number of remembered pre-snap window rects (F4). Oldest entries
/// are evicted first; dead windows are pruned on every insert.
const UNSNAP_CACHE_CAP: usize = 64;

/// Serializes tests that create real windows and move/focus them (F4/F6):
/// foreground focus is process-global, so parallel window tests would race
/// each other's `restore_active` foreground reads.
#[cfg(test)]
pub(crate) static REAL_WINDOW_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The one shared test-only message pump: drains up to 20 queued messages
/// for this thread, translating and dispatching each. Single-thread Win32
/// tests need dispatch for window state (iconic/zoomed/foreground/rect) to
/// progress, so polling without pumping would never observe the change.
#[cfg(test)]
pub(crate) fn pump_messages() {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };
    for _ in 0..20 {
        // SAFETY: `msg` is a local aligned MSG valid for the call.
        unsafe {
            let mut msg = MSG::default();
            if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                break;
            }
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }
}

/// Poll `pred` until it returns true or `timeout` elapses, pumping messages
/// on every iteration (sleep-only polling is forbidden: single-thread Win32
/// tests need dispatch to progress window state). Returns the final
/// predicate result after a last pump + check at the deadline.
#[cfg(test)]
pub(crate) fn wait_until<F: FnMut() -> bool>(timeout: std::time::Duration, mut pred: F) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        pump_messages();
        if pred() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    pump_messages();
    pred()
}

/// First-seen pre-snap rects per window (F4 unsnap restore).
///
/// The first time ZoneFlow is about to move a window, its current outer rect
/// is remembered; later snaps of the same window never overwrite it, so
/// unsnapping restores the size the window had before ZoneFlow first touched
/// it. Held by the worker `Inner` and threaded through every engine snap
/// entry point, which records *before* each move.
#[derive(Clone, Debug, Default)]
pub struct UnsnapCache {
    pub map: BTreeMap<isize, RECT>,
    pub order: VecDeque<isize>,
    /// N4: set on every mutation (`record` insert, `remove`, `take`,
    /// prune/evict); cleared by the worker once it has synced the mirror
    /// to the native thread. The worker pushes `UnsnapMirror` only when
    /// this is set (plus the startup sync), instead of after every
    /// successful command including read-only ones.
    pub dirty: bool,
}

impl UnsnapCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Remember `hwnd`'s current rect if it is not already remembered.
    /// Maximized/minimized windows are never recorded: their current rect is
    /// not an "original" size worth restoring to. Dead entries are pruned
    /// first, then the cap evicts the oldest entries.
    pub fn record(&mut self, hwnd: isize) {
        self.prune_dead();
        if self.map.contains_key(&hwnd) {
            return;
        }
        let h = HWND(hwnd as *mut _);
        // SAFETY: `h` is a caller-supplied handle used only for these
        // synchronous calls; `r` is a local aligned RECT that lives for the
        // whole call. No pointer escapes.
        unsafe {
            if h.0.is_null() || IsZoomed(h).as_bool() || IsIconic(h).as_bool() {
                return;
            }
            let mut r = RECT::default();
            if GetWindowRect(h, &mut r).is_err() {
                return;
            }
            if r.right <= r.left || r.bottom <= r.top {
                return;
            }
            self.insert_first_seen(hwnd, r);
        }
    }

    /// Remove and return the remembered rect for `hwnd`, if any.
    #[cfg(test)]
    pub fn take(&mut self, hwnd: isize) -> Option<RECT> {
        let rect = self.map.remove(&hwnd)?;
        self.dirty = true;
        self.order.retain(|h| *h != hwnd);
        Some(rect)
    }

    /// Clear the dirty flag after the worker has synced the mirror (N4).
    pub fn mark_synced(&mut self) {
        self.dirty = false;
    }

    /// Borrow the remembered rect without removing it. Restore paths peek
    /// first and only `remove` after a successful restore, so a failed
    /// placement keeps the entry for a later retry (audit Pass 2 fix 1).
    pub fn peek(&self, hwnd: isize) -> Option<RECT> {
        self.map.get(&hwnd).copied()
    }

    /// Drop the remembered rect for `hwnd`, if any.
    pub fn remove(&mut self, hwnd: isize) {
        if self.map.remove(&hwnd).is_some() {
            self.dirty = true;
        }
        self.order.retain(|h| *h != hwnd);
    }

    pub fn contains(&self, hwnd: isize) -> bool {
        self.map.contains_key(&hwnd)
    }

    /// Insert only when absent (first-seen wins), then evict oldest entries
    /// beyond the cap. Pure (no Win32) so the policy is unit-testable.
    fn insert_first_seen(&mut self, hwnd: isize, rect: RECT) {
        if self.map.contains_key(&hwnd) {
            return;
        }
        self.dirty = true;
        self.map.insert(hwnd, rect);
        self.order.push_back(hwnd);
        while self.map.len() > UNSNAP_CACHE_CAP {
            match self.order.pop_front() {
                Some(oldest) => {
                    self.map.remove(&oldest);
                }
                None => break,
            }
        }
    }

    /// Drop entries whose windows no longer exist.
    fn prune_dead(&mut self) {
        self.prune_dead_with(|h| {
            // SAFETY: `h` is a remembered handle value; IsWindow takes it by
            // value and reads no caller memory.
            unsafe { IsWindow(Some(HWND(h as *mut _))).as_bool() }
        });
    }

    fn prune_dead_with(&mut self, alive: impl Fn(isize) -> bool) {
        let before = self.map.len();
        self.map.retain(|h, _| alive(*h));
        if self.map.len() != before {
            self.dirty = true;
        }
        self.order.retain(|h| self.map.contains_key(h));
    }
}

/// Outcome of [`restore_active`] (F4 Win+Down matrix): a maximized window
/// goes back to its zone (`SnappedToZone`), a snapped non-maximized window
/// with a cached rect unsnaps to its original size (`UnsnapRestored`), an
/// elevation-blocked unsnap attempt falls through to the historical
/// behaviour but reports `UnsnapBlockedElevated` so the worker can log it
/// user-visibly, and everything else keeps the historical behaviour
/// (`Restored`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestoreOutcome {
    SnappedToZone,
    UnsnapRestored,
    UnsnapBlockedElevated,
    Restored,
}

/// The `rcNormalPosition` that makes a window's outer rect the cached
/// size at `current_outer`'s top-left.
///
/// The cache stores outer (`GetWindowRect`) sizes and `rcNormalPosition`
/// is in outer-window coordinates, so the placement is simply the cached
/// outer size at the current outer top-left. (The previous margin
/// arithmetic subtracted the invisible DWM margins and added them back
/// — algebraically a no-op, N8 — so it is dropped; behaviour is
/// identical.) Pure so the arithmetic is unit-testable.
fn placement_rect_for_cached(current_outer: RECT, cached: RECT) -> RECT {
    let w = (cached.right - cached.left).max(1);
    let h = (cached.bottom - cached.top).max(1);
    RECT {
        left: current_outer.left,
        top: current_outer.top,
        right: current_outer.left + w,
        bottom: current_outer.top + h,
    }
}

/// Restore `hwnd` to the size in `cached` (a `GetWindowRect` outer rect),
/// keeping its current top-left corner (F4). Uses `GetWindowPlacement` /
/// `SetWindowPlacement` with `WPF_ASYNCWINDOWPLACEMENT`, applied twice
/// (FancyZones scaling fix), waiting at most 500 ms for a minimized window
/// to leave `SW_SHOWMINIMIZED`. Returns whether a placement was applied.
pub fn restore_window_size_keep_top_left(hwnd: HWND, cached: RECT) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let cached_w = cached.right - cached.left;
    let cached_h = cached.bottom - cached.top;
    if cached_w <= 0 || cached_h <= 0 {
        return false;
    }
    // SAFETY: `hwnd` is valid for the call; `placement`/`current` are local
    // aligned structs passed by address and read only after success. No
    // pointer escapes this block.
    unsafe {
        // Wait (bounded) for a minimized window to become restorable.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        loop {
            let mut placement = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            match GetWindowPlacement(hwnd, &mut placement) {
                Ok(()) => {
                    if placement.showCmd != SW_SHOWMINIMIZED.0 as u32 {
                        break;
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, hwnd = hwnd.0 as isize, "GetWindowPlacement failed during unsnap restore");
                    return false;
                }
            }
            if std::time::Instant::now() >= deadline {
                // Still minimized after the bounded wait: applying a
                // placement now could use a stale/minimized rect, so
                // bail without touching the window (audit Pass 2 fix 3).
                tracing::warn!(
                    hwnd = hwnd.0 as isize,
                    "window still minimized after wait; skipping unsnap restore"
                );
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let mut placement = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if let Err(e) = GetWindowPlacement(hwnd, &mut placement) {
            tracing::warn!(error = %e, hwnd = hwnd.0 as isize, "GetWindowPlacement failed during unsnap restore");
            return false;
        }
        let mut current = RECT::default();
        if GetWindowRect(hwnd, &mut current).is_err() {
            tracing::warn!(
                hwnd = hwnd.0 as isize,
                "GetWindowRect failed during unsnap restore"
            );
            return false;
        }
        placement.rcNormalPosition = placement_rect_for_cached(current, cached);
        placement.flags |= WPF_ASYNCWINDOWPLACEMENT;
        placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
        let mut applied = false;
        for _ in 0..2 {
            match SetWindowPlacement(hwnd, &placement) {
                Ok(()) => applied = true,
                Err(e) => {
                    tracing::warn!(error = %e, hwnd = hwnd.0 as isize, "SetWindowPlacement failed during unsnap restore");
                }
            }
        }
        applied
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

fn window_title(hwnd: HWND) -> String {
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

/// Default-threshold helper kept for callers without a config. The config-driven
/// path uses [`is_real_window_min`] directly with `settings.min_window_px`.
#[allow(dead_code)]
fn is_real_window(hwnd: HWND) -> bool {
    is_real_window_min(hwnd, DEFAULT_MIN_WINDOW_PX)
}

/// Pure size/cloaked decision for the iconic branch of
/// [`is_real_window_min_allow_iconic`]: a cloaked-minimized window (on
/// another virtual desktop) is never eligible, and the normal (restored)
/// rect must exceed `min_px` on both axes. Factored pure so the
/// cloaked-minimized branch is unit-testable without a second virtual
/// desktop.
fn iconic_rect_eligible(cloaked: bool, normal: RECT, min_px: i32) -> bool {
    !cloaked && (normal.right - normal.left) > min_px && (normal.bottom - normal.top) > min_px
}

fn is_real_window_min_inner(hwnd: HWND, min_px: i32, allow_iconic: bool) -> bool {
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

/// Normalize a Windows path for case-insensitive comparison: trim surrounding
/// whitespace, convert `/` separators to `\`, and lowercase. Used for the AHK
/// `matchType: path` parity (§2c / T3).
fn normalize_path(path: &str) -> String {
    path.trim().replace('/', "\\").to_lowercase()
}

/// Context for `EnumWindows`: strict full-path candidates only. There is no
/// exe-name or title comparison here — window identity is established solely
/// by the owning process's full image path (Decision 4).
struct FindCtx {
    /// Normalized candidate full paths (case/separator normalized once).
    candidates: Vec<String>,
    /// Minimum real-window size in pixels (from `settings.min_window_px`).
    min_px: i32,
    /// When true, minimized (iconic) windows are eligible via their normal
    /// rect (see [`is_real_window_min_allow_iconic`]); arrange sites only.
    allow_iconic: bool,
    /// First matching window handle.
    found: Option<HWND>,
}

// SAFETY: this callback is only ever handed to `EnumWindows` by
// `find_window_by_paths_min`, which invokes it on the calling thread with a valid
// `HWND` and with `lparam` set to the address of a live `FindCtx`. We dereference
// that pointer only while the callback runs, before the caller returns and drops
// the context. Returning `BOOL(1)` continues enumeration; `BOOL(0)` stops it.
// Any other caller must uphold the same `lparam` contract.
unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut FindCtx);
    if !is_real_window_min_inner(hwnd, ctx.min_px, ctx.allow_iconic) {
        return BOOL(1);
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    let Some(path) = process_path(pid) else {
        return BOOL(1);
    };
    if path_matches(&path, &ctx.candidates) {
        ctx.found = Some(hwnd);
        return BOOL(0);
    }
    BOOL(1)
}

/// Pure strict-path predicate: does `process_path` equal any normalized
/// candidate? No exe-name or title fallback exists by design (Decision 4).
fn path_matches(process_path: &str, normalized_candidates: &[String]) -> bool {
    let normalized = normalize_path(process_path);
    normalized_candidates.iter().any(|c| c == &normalized)
}

/// Find a window whose owning process image path exactly matches one of
/// `candidates` (case-insensitive, `/` and `\` normalized). `min_px` is the
/// minimum real-window size from `settings.min_window_px`.
pub fn find_window_by_paths_min(candidates: &[String], min_px: i32) -> Option<HWND> {
    find_window_by_paths_min_inner(candidates, min_px, false)
}

/// Like [`find_window_by_paths_min`], but minimized (iconic) windows are
/// also eligible via their normal rect (see
/// [`is_real_window_min_allow_iconic`]). Arrange sites only: a minimized
/// window found here is restored by the mover before placement.
pub fn find_window_by_paths_min_restoring(candidates: &[String], min_px: i32) -> Option<HWND> {
    find_window_by_paths_min_inner(candidates, min_px, true)
}

fn find_window_by_paths_min_inner(
    candidates: &[String],
    min_px: i32,
    allow_iconic: bool,
) -> Option<HWND> {
    if candidates.is_empty() {
        return None;
    }
    let normalized: Vec<String> = candidates.iter().map(|c| normalize_path(c)).collect();
    let mut ctx = FindCtx {
        candidates: normalized,
        min_px,
        allow_iconic,
        found: None,
    };
    // SAFETY: `ctx` is a live stack local for the whole call. Its address is
    // passed as `LPARAM` to `EnumWindows`, whose callback casts it back to
    // `&mut FindCtx`. `EnumWindows` is synchronous, so the pointer is valid for
    // every callback invocation and `ctx` is not moved or dropped until it returns.
    unsafe {
        if let Err(e) = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut _ as isize)) {
            tracing::warn!(error = %e, "EnumWindows failed during window lookup");
        }
    }
    ctx.found
}

/// Context for `EnumWindows` when collecting every eligible top-level window
/// for launcher attribution. No job filtering happens in the callback — the
/// pure [`filter_job_windows`] applies the authoritative PID set afterwards so
/// that rule is unit-testable with an injected PID→windows map.
struct JobWindowCtx {
    min_px: i32,
    /// When true, minimized (iconic) windows are eligible via their normal
    /// rect (see [`is_real_window_min_allow_iconic`]); launcher attribution
    /// only — rect/iconic consumers keep the strict enumeration.
    allow_iconic: bool,
    windows: Vec<CandidateWindow>,
}

// SAFETY: this callback is only handed to `EnumWindows` by
// `enumerate_real_windows_inner`, which passes the address of a live
// `JobWindowCtx` as `lparam`. The pointer is dereferenced only while the
// synchronous callback runs, before the caller drops the context. Returning
// `BOOL(1)` continues enumeration.
unsafe extern "system" fn enum_job_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut JobWindowCtx);
    if !is_real_window_min_inner(hwnd, ctx.min_px, ctx.allow_iconic) {
        return BOOL(1);
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));

    let mut class_buf = [0u16; 256];
    let n = GetClassNameW(hwnd, &mut class_buf);
    let class = String::from_utf16_lossy(&class_buf[..(n as usize).min(class_buf.len())]);
    let process_path = process_path(pid).unwrap_or_default();

    // F3: capture the outer rect so zone-stack membership can be decided
    // without a second enumeration. Failure leaves a zero rect (the
    // centre test then uses the top-left point; the window still passed
    // the real-window size filter above, so this is only a race guard).
    let mut wr = RECT::default();
    let rect = if GetWindowRect(hwnd, &mut wr).is_ok() {
        Rect {
            x: wr.left,
            y: wr.top,
            w: wr.right - wr.left,
            h: wr.bottom - wr.top,
        }
    } else {
        Rect::default()
    };

    ctx.windows.push(CandidateWindow {
        hwnd: hwnd.0 as isize,
        pid,
        class,
        process_path,
        title: window_title(hwnd),
        rect,
    });
    BOOL(1)
}

/// Enumerate every eligible top-level window with the facts needed for job
/// attribution (PID, class, process path, title). Filtering by the job's PID
/// set is deliberately left to the pure [`filter_job_windows`] helper.
///
/// Strict variant: minimized (iconic) windows are missed (their
/// `GetWindowRect` is the small minimized rect). This is the variant for
/// rect/iconic consumers (zone cycle, snap-assist facts), which apply their
/// own explicit iconic/cloaked filters.
pub fn enumerate_real_windows(min_px: i32) -> Vec<CandidateWindow> {
    enumerate_real_windows_inner(min_px, false)
}

/// Like [`enumerate_real_windows`], but minimized (iconic) windows are also
/// eligible via their normal rect (see [`is_real_window_min_allow_iconic`]);
/// cloaked-minimized windows remain ineligible. Launcher attribution only:
/// the attribution path (`filter_job_windows` / `decide_attribution` /
/// `describe_windows`) decides on PID/class/path/title only, never on the
/// rect, so an iconic candidate's minimized `GetWindowRect` is harmless
/// there, and the mover restores the window before placement. Rect/iconic
/// consumers must keep using the strict [`enumerate_real_windows`].
pub fn enumerate_real_windows_allow_iconic(min_px: i32) -> Vec<CandidateWindow> {
    enumerate_real_windows_inner(min_px, true)
}

fn enumerate_real_windows_inner(min_px: i32, allow_iconic: bool) -> Vec<CandidateWindow> {
    let mut ctx = JobWindowCtx {
        min_px,
        allow_iconic,
        windows: Vec::new(),
    };
    // SAFETY: `ctx` is a live stack local for the whole call. Its address is
    // passed as `LPARAM` to `EnumWindows`, whose callback casts it back to
    // `&mut JobWindowCtx`. `EnumWindows` is synchronous, so the pointer is valid
    // for every callback invocation and `ctx` is not dropped until it returns.
    unsafe {
        if let Err(e) = EnumWindows(
            Some(enum_job_window_proc),
            LPARAM(&mut ctx as *mut _ as isize),
        ) {
            tracing::warn!(error = %e, "EnumWindows failed during launcher attribution");
        }
    }
    ctx.windows
}

/// Where a resolved candidate path came from. Recorded for diagnostics and
/// tests; it never affects window matching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolutionSource {
    ExactConfig,
    RunningProcess,
    LaunchedProcess,
}

/// Resolution of a zone's assignment to candidate full paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ZoneResolution {
    /// Both `exe` and `path` are empty — nothing assigned.
    Unassigned,
    /// `exe` is set but no full path could be obtained in attach mode.
    Unresolved,
    /// A pathless legacy assignment matched MORE THAN ONE distinct full path.
    /// We refuse to pick an arbitrary installation (Finding 2). This is a
    /// resolution-time ambiguity, not a window-matching fallback: strict
    /// full-path matching is unchanged.
    Ambiguous { paths: Vec<String> },
    /// One or more candidate full paths, with the source they came from.
    Resolved {
        candidates: Vec<String>,
        source: ResolutionSource,
    },
}

/// Why a zone could not be arranged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoneFailure {
    Unassigned,
    Unresolved,
    /// A pathless legacy assignment resolved to multiple distinct installations.
    AmbiguousPath,
    /// A launcher script produced more than one eligible application window.
    AmbiguousWindow,
    NotRunning,
    NoEligibleWindow,
    LaunchFailed,
    /// Invalid launcher script path / command interpreter / job setup.
    LauncherFailed,
}

/// Outcome of executing one zone. `launched` is true only when this call
/// actually spawned a process — never a statement of intent. It is carried on
/// **both** variants so a launch that produced no eligible window is still
/// recorded as having launched (Decision 6/7: accurate per-zone outcomes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ZoneExecution {
    Snapped {
        message: String,
        launched: bool,
        /// The window that was snapped (raw HWND value), set at the sole
        /// construction site in `arrange_and_apply` so callers can record
        /// last-known-zone memory for the window's actual exe.
        hwnd: isize,
    },
    Failed {
        failure: ZoneFailure,
        message: String,
        launched: bool,
    },
}

impl ZoneExecution {
    pub fn message(&self) -> &str {
        match self {
            Self::Snapped { message, .. } | Self::Failed { message, .. } => message,
        }
    }

    pub fn is_success(&self) -> bool {
        matches!(self, Self::Snapped { .. })
    }

    /// Whether this zone's execution actually spawned a process, regardless of
    /// whether it ended in success or failure.
    pub fn launched(&self) -> bool {
        match self {
            Self::Snapped { launched, .. } | Self::Failed { launched, .. } => *launched,
        }
    }

    /// Test-only accessor so outcome assertions can name the failure variant
    /// without destructuring the whole enum in every test.
    #[cfg(test)]
    pub fn failure_for_test(&self) -> Option<ZoneFailure> {
        match self {
            Self::Failed { failure, .. } => Some(*failure),
            Self::Snapped { .. } => None,
        }
    }
}

/// Build the failure outcome for "no eligible window found". Pure so the
/// `launched` flag can be pinned down by a test without spawning a real process.
fn no_window_execution(failure: ZoneFailure, message: String, launched: bool) -> ZoneExecution {
    ZoneExecution::Failed {
        failure,
        message,
        launched,
    }
}

/// Resolve a zone's assignment to candidate full paths from config and the
/// supplied running-process paths. **This is resolution, not window matching:**
/// the exe basename is compared only to obtain candidate full paths from
/// process identity. Window identity is always established by strict full-path
/// comparison in [`find_window_by_paths_min`]. No `SearchPathW` is used — its
/// registry-dependent search order can disagree with `CreateProcess`.
pub fn resolve_zone_paths(zone: &Zone, running_paths: &[String]) -> ZoneResolution {
    if !zone.path.trim().is_empty() {
        return ZoneResolution::Resolved {
            candidates: vec![zone.path.trim().to_string()],
            source: ResolutionSource::ExactConfig,
        };
    }
    if zone.exe.trim().is_empty() {
        return ZoneResolution::Unassigned;
    }
    let target = zone.exe.trim();
    // Collect distinct full paths (case/separator normalized) whose exe
    // basename matches. The basename comparison is only used to obtain
    // candidate paths from process identity — window identity is still decided
    // by strict full-path comparison in `find_window_by_paths_min`.
    let mut seen: Vec<String> = Vec::new();
    let mut candidates: Vec<String> = Vec::new();
    for path in running_paths.iter().filter(|p| {
        p.rsplit(['\\', '/'])
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case(target))
    }) {
        let normalized = normalize_path(path);
        if !seen.contains(&normalized) {
            seen.push(normalized);
            candidates.push(path.clone());
        }
    }
    match candidates.len() {
        0 => ZoneResolution::Unresolved,
        // A pathless legacy assignment with several distinct installations is
        // ambiguous. Do NOT silently pick the first one — report the paths so
        // the user can re-assign with an exact path (Finding 2).
        _ if candidates.len() > 1 => ZoneResolution::Ambiguous { paths: candidates },
        _ => ZoneResolution::Resolved {
            candidates,
            source: ResolutionSource::RunningProcess,
        },
    }
}

/// Build a `LaunchedProcess` resolution from a spawned child's PID. The path
/// returned by `QueryFullProcessImageNameW` is the exact image `CreateProcess`
/// launched, by construction (Decision 3).
pub fn resolution_from_pid(pid: u32) -> Option<ZoneResolution> {
    process_path(pid).map(|path| ZoneResolution::Resolved {
        candidates: vec![path],
        source: ResolutionSource::LaunchedProcess,
    })
}

/// Decide the failure when no eligible window was found for resolved paths.
fn no_window_failure(process_still_running: bool) -> ZoneFailure {
    if process_still_running {
        ZoneFailure::NoEligibleWindow
    } else {
        ZoneFailure::NotRunning
    }
}

/// Pure launch gate for one zone, given the current running-path snapshot.
///
/// Launch mode spawns only when there is no running candidate. A zone explicitly
/// configured as Attach never launches (the UI promises exactly this), even
/// during Launch & Arrange. An ambiguous pathless assignment is never launched —
/// it is reported so the user can re-assign with an exact path.
///
/// Kept pure so the "two zones, one launch" behavior (Finding 1) is testable
/// without spawning a real process: callers simulate a spawn by feeding the
/// recorded path back into the snapshot via [`record_launched_path`].
fn zone_needs_launch(
    zone: &Zone,
    resolution: &ZoneResolution,
    launch: bool,
    running_paths: &[String],
) -> bool {
    if !launch || matches!(zone.launch_mode, crate::config::LaunchMode::Attach) {
        return false;
    }
    match resolution {
        ZoneResolution::Unassigned | ZoneResolution::Ambiguous { .. } => false,
        ZoneResolution::Unresolved => true,
        ZoneResolution::Resolved { candidates, .. } => {
            let normalized: Vec<String> = candidates.iter().map(|c| normalize_path(c)).collect();
            !running_paths
                .iter()
                .any(|p| normalized.contains(&normalize_path(p)))
        }
    }
}

/// Record a successfully launched process path in the running snapshot so
/// later zones in the same Launch & Arrange operation see it as running and do
/// not spawn a duplicate. Pure and idempotent (dedup by normalized path).
fn record_launched_path(snapshot: &mut Vec<String>, path: String) {
    let normalized = normalize_path(&path);
    if !snapshot.iter().any(|p| normalize_path(p) == normalized) {
        snapshot.push(path);
    }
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

/// Execute one zone with the engine defaults. Kept for callers without a config;
/// prefer [`execute_zone_with_config`] so `dwm_snap_retries`, `min_window_px` and
/// path-based matching are all driven by settings (§2.2 / T3 / T4).
///
/// Public compatibility wrapper; UI callers use [`execute_zone_with_config`].
#[allow(dead_code)]
pub fn execute_zone(zone: &Zone, rect: Rect, cache: &mut UnsnapCache) -> ZoneExecution {
    let mut running = crate::apps::running_process_image_paths();
    execute_zone_inner(
        zone,
        rect,
        DWM_SNAP_RETRIES,
        DEFAULT_MIN_WINDOW_PX,
        true,
        &mut running,
        cache,
    )
}

/// Execute one zone using the caller's config for DWM snap retries and the
/// minimum window size. `launch=true` is Launch & Arrange (may spawn when no
/// running candidate exists); `launch=false` is Apply (never spawns).
pub fn execute_zone_with_config(
    zone: &Zone,
    rect: Rect,
    cfg: &AppConfig,
    launch: bool,
    cache: &mut UnsnapCache,
) -> ZoneExecution {
    let running = crate::apps::running_process_image_paths();
    execute_zone_with_context(zone, rect, cfg, launch, &running, cache)
}

/// Variant that accepts a pre-enumerated running-process path snapshot. The
/// caller's snapshot is treated as immutable: any path launched by this zone is
/// recorded in a local copy that is discarded on return, so single-zone callers
/// (hotkeys, `execute_zone`, `execute_zone_with_config`) keep their behavior.
pub fn execute_zone_with_context(
    zone: &Zone,
    rect: Rect,
    cfg: &AppConfig,
    launch: bool,
    running_paths: &[String],
    cache: &mut UnsnapCache,
) -> ZoneExecution {
    let mut snapshot = running_paths.to_vec();
    execute_zone_with_mutable_context(zone, rect, cfg, launch, &mut snapshot, cache)
}

/// Variant used by `apply_profile`: the running-path snapshot is mutable and
/// evolves as zones launch. After a zone spawns a process, its resolved full
/// path is pushed into the snapshot so subsequent zones in the same operation
/// see it as running and do NOT spawn a duplicate (Finding 1).
pub fn execute_zone_with_mutable_context(
    zone: &Zone,
    rect: Rect,
    cfg: &AppConfig,
    launch: bool,
    running_paths: &mut Vec<String>,
    cache: &mut UnsnapCache,
) -> ZoneExecution {
    execute_zone_inner(
        zone,
        rect,
        cfg.settings.dwm_snap_retries,
        cfg.settings.min_window_px,
        launch,
        running_paths,
        cache,
    )
}

/// How long to poll for a launcher's application window (matches the existing
/// post-launch window poll).
const LAUNCH_WINDOW_POLL_SECS: u64 = 8;
const POLL_INTERVAL_MS: u64 = 100;
/// Once the first app window appears, keep collecting for this long so a script
/// that opens several apps is reported as ambiguous instead of snapping the
/// first one prematurely.
const AMBIGUITY_SETTLE_MS: u64 = 400;

/// Pure, Win32-free timing state for launcher window attribution.
///
/// The quiet period is measured from the most recent NEW unique window, not
/// from the first one. A script that opens a second app after the initial
/// settle window must keep the collection loop alive so the result is reported
/// as ambiguous instead of silently snapping the first window.
#[derive(Clone, Debug)]
struct AttributionTracker {
    last_new_window_at: Option<std::time::Instant>,
    settle: std::time::Duration,
}

impl AttributionTracker {
    fn new(settle_ms: u64) -> Self {
        Self {
            last_new_window_at: None,
            settle: std::time::Duration::from_millis(settle_ms),
        }
    }

    /// Record `new_count` newly discovered unique windows at `now`. A zero
    /// count (repeated enumeration of windows already seen) does not reset the
    /// quiet period.
    fn observe(&mut self, new_count: usize, now: std::time::Instant) {
        if new_count > 0 {
            self.last_new_window_at = Some(now);
        }
    }

    /// True once at least one window has been seen and the quiet period since
    /// the most recent new window has elapsed. A `now` earlier than the last
    /// observation (e.g. probing the old break point after a later window was
    /// discovered) is never settled.
    fn is_settled(&self, now: std::time::Instant) -> bool {
        match self.last_new_window_at {
            Some(t) => match now.checked_duration_since(t) {
                Some(elapsed) => elapsed >= self.settle,
                None => false,
            },
            None => false,
        }
    }
}

/// Pure loop-exit decision for the attribution poll. The overall `deadline`
/// always caps the wait; otherwise we stop once the quiet period has elapsed.
/// Kept Win32-free so the timeout behaviour is unit-testable without sleeping.
fn should_stop_attribution(
    now: std::time::Instant,
    deadline: std::time::Instant,
    tracker: &AttributionTracker,
) -> bool {
    now >= deadline || tracker.is_settled(now)
}

/// Pure outcome of a Job PID query. A failed query must be a truthful error,
/// never an empty PID set that would fall through to the EXE-override fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
enum JobQueryOutcome {
    /// Query succeeded (possibly with an empty PID set) — proceed to window
    /// filtering and the existing no-window/EXE-override logic.
    Proceed(Vec<u32>),
    /// Query failed — report the error; do not use the EXE override.
    Failed(String),
}

impl JobQueryOutcome {
    fn from_query_result(result: Result<Vec<u32>, String>) -> Self {
        match result {
            Ok(pids) => Self::Proceed(pids),
            Err(e) => Self::Failed(e),
        }
    }
}

/// Execute a zone that has a `.bat`/`.cmd` launcher configured.
///
/// The script is executed via `cmd.exe /c` inside a Job Object; the job's PID
/// list is the authoritative process tree used for window attribution. There is
/// no HWND snapshot, name/title matching or parent-PID heuristic. An explicit
/// `Zone.path` is only a strict window-matching fallback when the job produced
/// no eligible window — it is never launched instead of the script.
fn execute_launcher_zone(
    zone: &Zone,
    rect: Rect,
    retries: u32,
    min_px: i32,
    launch: bool,
    cache: &mut UnsnapCache,
) -> ZoneExecution {
    let launcher = zone.launcher_path.trim();
    let display_name = launcher.rsplit(['\\', '/']).next().unwrap_or(launcher);

    // Validate before any process is created. Rejecting CMD metacharacters here
    // (rather than trying to escape them) keeps the quoted argv element safe.
    if let Err(e) = validate_script_path(launcher) {
        return ZoneExecution::Failed {
            failure: ZoneFailure::LauncherFailed,
            message: format!("invalid launcher script '{launcher}': {}", e.message()),
            launched: false,
        };
    }

    // D1/D3: Apply and Attach mode never launch. With a launcher configured
    // that means we can only arrange via the explicit EXE override below.
    let may_launch = launch && !matches!(zone.launch_mode, crate::config::LaunchMode::Attach);

    let spawn = if may_launch {
        match crate::launcher::spawn_script(launcher, zone.launcher_show_console) {
            Ok(s) => Some(s),
            Err(e) => {
                return ZoneExecution::Failed {
                    failure: ZoneFailure::LauncherFailed,
                    message: format!("failed to launch script '{launcher}': {e}"),
                    launched: false,
                };
            }
        }
    } else {
        None
    };
    let launched = spawn.is_some();

    // Attribute windows from the job's authoritative PID set. We keep every
    // distinct HWND seen during the poll (plus a short quiet period measured
    // from the LAST new window) so a multi-app script is reported as ambiguous
    // rather than guessed. A failed PID query is a truthful error, never an
    // empty set that would trigger the EXE-override fallback.
    let mut seen: Vec<CandidateWindow> = Vec::new();
    if let Some(ref s) = spawn {
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_secs(LAUNCH_WINDOW_POLL_SECS);
        let mut tracker = AttributionTracker::new(AMBIGUITY_SETTLE_MS);
        while std::time::Instant::now() < deadline {
            let pids = match JobQueryOutcome::from_query_result(crate::launcher::query_job_pids(
                s.job_handle(),
            )) {
                JobQueryOutcome::Proceed(pids) => pids,
                JobQueryOutcome::Failed(e) => {
                    return ZoneExecution::Failed {
                        failure: ZoneFailure::LauncherFailed,
                        message: format!("could not query launcher process tree: {e}"),
                        launched,
                    };
                }
            };
            let matched = filter_job_windows(
                &enumerate_real_windows_allow_iconic(min_px),
                &pids,
                s.cmd_pid,
            );
            let before = seen.len();
            for w in matched {
                if !seen.iter().any(|u| u.hwnd == w.hwnd) {
                    seen.push(w);
                }
            }
            let now = std::time::Instant::now();
            tracker.observe(seen.len() - before, now);
            if !seen.is_empty() && should_stop_attribution(now, deadline, &tracker) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS));
        }
    }

    let hwnd = match decide_attribution(seen.clone()) {
        AttributionDecision::Single(w) => HWND(w.hwnd as *mut _),
        AttributionDecision::Ambiguous(windows) => {
            return ZoneExecution::Failed {
                failure: ZoneFailure::AmbiguousWindow,
                message: format!(
                    "launcher '{display_name}' produced {} eligible windows; set an EXE override to disambiguate: {}",
                    windows.len(),
                    describe_windows(&windows)
                ),
                launched,
            };
        }
        AttributionDecision::None => {
            // Optional EXE override: strict full-path window matching only.
            // It is NEVER launched in place of the script.
            if zone.path.trim().is_empty() {
                let message = if may_launch {
                    format!("launcher '{display_name}' produced no eligible window")
                } else {
                    format!(
                        "launcher '{display_name}' was not run (Apply/Attach) and no EXE override is configured to identify its window"
                    )
                };
                return ZoneExecution::Failed {
                    failure: ZoneFailure::NoEligibleWindow,
                    message,
                    launched,
                };
            }
            let candidates = vec![zone.path.trim().to_string()];
            match find_window_by_paths_min_restoring(&candidates, min_px) {
                Some(h) => h,
                None => {
                    return ZoneExecution::Failed {
                        failure: ZoneFailure::NoEligibleWindow,
                        message: format!(
                            "launcher '{display_name}' produced no eligible window and EXE override '{}' has no arrangeable window",
                            zone.path.trim()
                        ),
                        launched,
                    };
                }
            }
        }
    };

    arrange_and_apply(zone, hwnd, rect, retries, launched, display_name, cache)
}

fn execute_zone_inner(
    zone: &Zone,
    rect: Rect,
    retries: u32,
    min_px: i32,
    launch: bool,
    running_paths: &mut Vec<String>,
    cache: &mut UnsnapCache,
) -> ZoneExecution {
    // Launch precedence: a configured launcher script is ALWAYS the thing we
    // execute. `Zone.exe` / `Zone.path` are never substituted for it — `path`
    // is used only as a strict window-identification override. Zones without a
    // launcher keep the legacy EXE behavior below, unchanged.
    if matches!(launch_spec(zone), LaunchSpec::Script(_)) {
        return execute_launcher_zone(zone, rect, retries, min_px, launch, cache);
    }

    let mut resolution = resolve_zone_paths(zone, running_paths);
    let mut launched = false;

    // Decision 5 step 4: launch mode spawns only when there is no running
    // candidate. A zone explicitly configured as Attach never launches (the
    // UI promises exactly this), even during Launch & Arrange. `CreateProcess`
    // resolves the target (path or exe name); the spawned PID's image path is
    // the exact image it launched, by construction.
    let needs_launch = zone_needs_launch(zone, &resolution, launch, running_paths);

    if needs_launch {
        let target = launch_target(zone);
        let mut cmd = std::process::Command::new(target);
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(_) => {
                return ZoneExecution::Failed {
                    failure: ZoneFailure::LaunchFailed,
                    message: format!("failed to launch {}", target),
                    launched: false, // spawn failed — nothing was launched
                };
            }
        };
        // A process was spawned successfully. Record that immediately so every
        // later outcome (even a failed image-path lookup) reports it truthfully.
        launched = true;
        let pid = child.id();
        let Some(ZoneResolution::Resolved {
            candidates: launched_candidates,
            ..
        }) = resolution_from_pid(pid)
        else {
            return ZoneExecution::Failed {
                failure: ZoneFailure::LaunchFailed,
                message: format!("failed to resolve launched {}", target),
                launched,
            };
        };
        let path = launched_candidates
            .into_iter()
            .next()
            .expect("resolution_from_pid always yields exactly one candidate");
        // Finding 1: publish the launched path into the shared snapshot so the
        // next zone in this operation sees it as running and does not spawn a
        // duplicate. This happens immediately after a successful spawn + path
        // resolution, before any window lookup.
        record_launched_path(running_paths, path.clone());
        match &mut resolution {
            ZoneResolution::Resolved { candidates, source } => {
                if !candidates
                    .iter()
                    .any(|c| normalize_path(c) == normalize_path(&path))
                {
                    candidates.push(path);
                }
                *source = ResolutionSource::LaunchedProcess;
            }
            ZoneResolution::Unresolved => {
                resolution = ZoneResolution::Resolved {
                    candidates: vec![path],
                    source: ResolutionSource::LaunchedProcess,
                };
            }
            ZoneResolution::Unassigned | ZoneResolution::Ambiguous { .. } => {
                unreachable!("unassigned/ambiguous zones never launch")
            }
        }
    }

    let candidates = match resolution {
        ZoneResolution::Unassigned => {
            return ZoneExecution::Failed {
                failure: ZoneFailure::Unassigned,
                message: format!("zone {} has no application assigned", zone.id),
                launched,
            };
        }
        ZoneResolution::Unresolved => {
            return ZoneExecution::Failed {
                failure: ZoneFailure::Unresolved,
                message: format!("could not resolve {} to a full path", zone.exe),
                launched,
            };
        }
        ZoneResolution::Ambiguous { paths } => {
            return ZoneExecution::Failed {
                failure: ZoneFailure::AmbiguousPath,
                message: format!(
                    "{} matches multiple installations; re-assign with an exact path: {}",
                    zone.exe,
                    paths.join(", ")
                ),
                launched,
            };
        }
        ZoneResolution::Resolved { candidates, .. } => candidates,
    };

    let normalized: Vec<String> = candidates.iter().map(|c| normalize_path(c)).collect();
    let mut hwnd = find_window_by_paths_min_restoring(&normalized, min_px);
    if hwnd.is_none() && launched {
        // Preserve the 8-second post-launch poll, now by resolved path only.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while std::time::Instant::now() < deadline {
            if let Some(h) = find_window_by_paths_min_restoring(&normalized, min_px) {
                hwnd = Some(h);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    let Some(h) = hwnd else {
        // Distinguish "process not running" from "running but no arrangeable
        // window" with a fresh enumeration (the earlier snapshot may be stale
        // after a launch).
        let fresh = crate::apps::running_process_image_paths();
        let still_running = fresh
            .iter()
            .any(|p| normalized.contains(&normalize_path(p)));
        let failure = no_window_failure(still_running);
        let message = match failure {
            ZoneFailure::NotRunning if launch => {
                format!("{} is not running after launch", zone.exe)
            }
            ZoneFailure::NotRunning => format!("{} is not running (attach mode)", zone.exe),
            _ => format!("{} has no arrangeable window (hidden/0x0)", zone.exe),
        };
        return no_window_execution(failure, message, launched);
    };

    arrange_and_apply(zone, h, rect, retries, launched, &zone.exe, cache)
}

/// Move `hwnd` into `rect`, focus it, then apply the zone's URL/tab and macro
/// rules. Shared by the EXE and launcher paths so both report the same honest
/// `Snapped` outcome. `display_name` is only used in the message (the launcher
/// basename for script zones, `zone.exe` otherwise); it is never an identity
/// signal.
fn arrange_and_apply(
    zone: &Zone,
    hwnd: HWND,
    rect: Rect,
    retries: u32,
    launched: bool,
    display_name: &str,
    cache: &mut UnsnapCache,
) -> ZoneExecution {
    if launched {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    // F4: remember the pre-snap rect (first-seen only) before moving.
    cache.record(hwnd.0 as isize);
    move_window_with_retries(hwnd, rect, retries);
    focus_window(hwnd);

    let title = window_title(hwnd);
    // URL / tab rule (unchanged — `title_match` is never used for identity)
    if !zone.url.is_empty() && !matches!(zone.tab_behavior, TabBehavior::Ignore) {
        let need_tab = !zone.title_match.is_empty() && !title.contains(&zone.title_match);
        if need_tab || zone.title_match.is_empty() {
            let keys = match zone.tab_behavior {
                TabBehavior::ReuseBlank => "^l",
                _ => "^t",
            };
            send_keys(keys);
            std::thread::sleep(std::time::Duration::from_millis(150));
            send_text(&zone.url);
            send_keys("{ENTER}");
        }
    }
    // Macro (unchanged)
    if zone.macro_enabled && !zone.macro_text.is_empty() {
        let ok = zone.trigger_title.is_empty() || title.contains(&zone.trigger_title);
        if ok {
            std::thread::sleep(std::time::Duration::from_millis(zone.key_delay as u64));
            send_keys(&zone.macro_text);
        }
    }
    ZoneExecution::Snapped {
        message: format!(
            "snapped {} to {},{} {}x{}",
            display_name, rect.x, rect.y, rect.w, rect.h
        ),
        launched,
        hwnd: hwnd.0 as isize,
    }
}

fn send_keys(keys: &str) {
    // Pure token mapping lives in engine_core (unit-tested); this function only
    // turns the resulting KeyEvents into SendInput calls.
    for event in keys_to_events(keys) {
        inject_event(event);
    }
}

fn send_text(text: &str) {
    // Unicode injection: preserves case, punctuation and non-ASCII, and is
    // independent of the keyboard layout. Replaces the broken ASCII-as-VK path.
    for event in text_to_events(text) {
        inject_event(event);
    }
}

fn inject_event(event: KeyEvent) {
    match event {
        KeyEvent::Unicode(unit) => send_unicode(unit),
        KeyEvent::Vk(vk) => tap(vk),
        KeyEvent::Chord(mod_vk, key_vk) => chord(mod_vk, key_vk),
    }
}

/// Inject one UTF-16 code unit via KEYEVENTF_UNICODE (down + up).
fn send_unicode(unit: u16) {
    // SAFETY: `input` is a local, correctly initialized keyboard INPUT with
    // wVk = 0 and wScan = the code unit; KEYEVENTF_UNICODE makes Windows read
    // wScan. The one-element slice is contiguous and lives for the call.
    unsafe {
        let size = std::mem::size_of::<windows::Win32::UI::Input::KeyboardAndMouse::INPUT>() as i32;
        let mut input = windows::Win32::UI::Input::KeyboardAndMouse::INPUT {
            r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD,
            ..Default::default()
        };
        input.Anonymous.ki.wVk = windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(0);
        input.Anonymous.ki.wScan = unit;
        input.Anonymous.ki.dwFlags = KEYEVENTF_UNICODE;
        if windows::Win32::UI::Input::KeyboardAndMouse::SendInput(&[input], size) == 0 {
            tracing::warn!("SendInput failed to inject Unicode key-down");
        }
        input.Anonymous.ki.dwFlags = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;
        if windows::Win32::UI::Input::KeyboardAndMouse::SendInput(&[input], size) == 0 {
            tracing::warn!("SendInput failed to inject Unicode key-up");
        }
    }
}

fn tap(vk: u16) {
    // SAFETY: `input` is a local, correctly initialized `INPUT` with type
    // `INPUT_KEYBOARD` and a valid `wVk`. `&[input]` is a contiguous one-element
    // slice that lives for the call, and `size` is `size_of::<INPUT>()`, matching
    // what `SendInput` expects for `cbsize`.
    unsafe {
        let mut input = windows::Win32::UI::Input::KeyboardAndMouse::INPUT {
            r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD,
            ..Default::default()
        };
        input.Anonymous.ki.wVk = windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(vk);
        let size = std::mem::size_of::<windows::Win32::UI::Input::KeyboardAndMouse::INPUT>() as i32;
        let sent = windows::Win32::UI::Input::KeyboardAndMouse::SendInput(&[input], size);
        if sent == 0 {
            tracing::warn!("SendInput failed to inject key-down event");
        }
        input.Anonymous.ki.dwFlags = windows::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_KEYUP;
        let sent = windows::Win32::UI::Input::KeyboardAndMouse::SendInput(&[input], size);
        if sent == 0 {
            tracing::warn!("SendInput failed to inject key-up event");
        }
    }
}

fn chord(mod_vk: u16, key_vk: u16) {
    // SAFETY: all four `INPUT` structs are local, correctly initialized keyboard
    // events; the slice `&[down, keydown, keyup, modup]` is contiguous and lives
    // for the call, and `size` is `size_of::<INPUT>()`. `SendInput` is called once
    // with a consistent array/size pair.
    unsafe {
        let size = std::mem::size_of::<windows::Win32::UI::Input::KeyboardAndMouse::INPUT>() as i32;
        let mut down = windows::Win32::UI::Input::KeyboardAndMouse::INPUT {
            r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD,
            ..Default::default()
        };
        down.Anonymous.ki.wVk = windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(mod_vk);
        let mut keydown = windows::Win32::UI::Input::KeyboardAndMouse::INPUT {
            r#type: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD,
            ..Default::default()
        };
        keydown.Anonymous.ki.wVk = windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY(key_vk);
        let mut keyup = keydown;
        keyup.Anonymous.ki.dwFlags = windows::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_KEYUP;
        let mut modup = down;
        modup.Anonymous.ki.dwFlags = windows::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_KEYUP;
        let sent = windows::Win32::UI::Input::KeyboardAndMouse::SendInput(
            &[down, keydown, keyup, modup],
            size,
        );
        if sent == 0 {
            tracing::warn!("SendInput failed to inject chord events");
        }
    }
}

pub fn retile(cfg: &AppConfig, cache: &mut UnsnapCache) {
    let area = work_area();
    let zones = compute_zones(cfg.active(), area);
    let retries = cfg.settings.dwm_snap_retries;
    let min_px = cfg.settings.min_window_px;
    // Report ambiguous duplicate assignments rather than silently moving the
    // same HWND twice (last zone wins). No behavior change — warning only.
    for (app, ids) in duplicate_app_assignments(cfg.active()) {
        tracing::warn!(
            app = %app,
            zone_ids = ?ids,
            "app assigned to multiple zones in one profile; only one window can be placed, last zone wins"
        );
    }
    let running = crate::apps::running_process_image_paths();
    for z in cfg.active().zones.iter() {
        match resolve_zone_paths(z, &running) {
            ZoneResolution::Resolved { candidates, .. } => {
                if let Some(r) = zone_by_id(&zones, z.id) {
                    if let Some(h) = find_window_by_paths_min_restoring(&candidates, min_px) {
                        cache.record(h.0 as isize);
                        move_window_with_retries(h, r, retries);
                    }
                }
            }
            // Skipping is correct: picking one of several distinct
            // installations would be arbitrary. Warn so it is observable.
            ZoneResolution::Ambiguous { paths } => {
                tracing::warn!(
                    zone_id = z.id,
                    exe = %z.exe,
                    paths = ?paths,
                    "ambiguous zone skipped during retile; re-assign with an exact path"
                );
            }
            ZoneResolution::Unassigned | ZoneResolution::Unresolved => {}
        }
    }
}

pub fn maximize_active() {
    // SAFETY: `GetForegroundWindow` returns a valid `HWND` or null (checked below);
    // `ShowWindow` takes no caller pointers and the handle is used only here.
    unsafe {
        let h = GetForegroundWindow();
        if !h.0.is_null() && !ShowWindow(h, SW_MAXIMIZE).as_bool() {
            tracing::debug!("ShowWindow(SW_MAXIMIZE) reported the window was previously hidden");
        }
    }
}

pub fn restore_active(cfg: &AppConfig, cache: &mut UnsnapCache) -> RestoreOutcome {
    // SAFETY: the foreground `HWND` is null-checked before use; `work_area` and
    // `compute_zones` are safe Rust; `ShowWindow` takes no borrowed pointers.
    // All Win32 calls are synchronous and self-contained.
    unsafe {
        let h = GetForegroundWindow();
        if h.0.is_null() {
            return RestoreOutcome::Restored;
        }
        let area = work_area();
        let zones = compute_zones(cfg.active(), area);
        // F4 Win+Down matrix: a maximized window keeps the historical
        // behaviour below (back into its zone); a snapped, non-maximized
        // window with a cached pre-snap rect unsnaps to its original size
        // (keeping its current top-left) when it still matches a zone
        // (N9: size + centre via `window_matches_zone`, not centre alone
        // — a manually resized window whose centre happens to sit in a
        // zone must not be unsnapped over the user's resize; the entry
        // is retained and the historical behaviour below runs).
        // With the setting off the cache is never consulted. An elevated
        // target (when we are not elevated) skips the unsnap restore, logs,
        // and keeps its cache entry for a later attempt.
        let mut elevation_blocked = false;
        if cfg.settings.restore_unsnap_size && !IsZoomed(h).as_bool() {
            let hwnd_id = h.0 as isize;
            if cache.contains(hwnd_id) {
                if elevation_blocks(h) {
                    elevation_blocked = true;
                    tracing::warn!(
                        hwnd = hwnd_id,
                        "skipping unsnap restore for elevated window; cached size kept"
                    );
                } else {
                    // Zone rects are visible-frame rects, so the snapped
                    // check uses the DWM frame rect (N9), not the outer
                    // rect whose invisible borders would skew the size.
                    let current = window_frame_rect(h);
                    if crate::engine_core::window_matches_zone(current, &zones) {
                        // Peek first: only consume the entry after a
                        // successful restore, so a failed placement
                        // keeps it for a later retry (audit Pass 2 fix 1).
                        if let Some(cached) = cache.peek(hwnd_id) {
                            if restore_window_size_keep_top_left(h, cached) {
                                cache.remove(hwnd_id);
                                return RestoreOutcome::UnsnapRestored;
                            }
                            tracing::warn!(
                                hwnd = hwnd_id,
                                "unsnap restore placement failed; cached size kept, falling back to zone restore"
                            );
                        }
                    }
                }
            }
        }
        let running = crate::apps::running_process_image_paths();
        for z in cfg.active().zones.iter() {
            match resolve_zone_paths(z, &running) {
                ZoneResolution::Resolved { candidates, .. } => {
                    if find_window_by_paths_min(&candidates, cfg.settings.min_window_px) == Some(h)
                    {
                        if let Some(r) = zone_by_id(&zones, z.id) {
                            cache.record(h.0 as isize);
                            move_window_with_retries(h, r, cfg.settings.dwm_snap_retries);
                            return if elevation_blocked {
                                RestoreOutcome::UnsnapBlockedElevated
                            } else {
                                RestoreOutcome::SnappedToZone
                            };
                        }
                    }
                }
                // Skipping is correct: picking one of several distinct
                // installations would be arbitrary. Warn so it is observable.
                ZoneResolution::Ambiguous { paths } => {
                    tracing::warn!(
                        zone_id = z.id,
                        exe = %z.exe,
                        paths = ?paths,
                        "ambiguous zone skipped during restore; re-assign with an exact path"
                    );
                }
                ZoneResolution::Unassigned | ZoneResolution::Unresolved => {}
            }
        }
        if !ShowWindow(h, SW_RESTORE).as_bool() {
            tracing::debug!("ShowWindow(SW_RESTORE) reported the window was previously hidden");
        }
        if elevation_blocked {
            RestoreOutcome::UnsnapBlockedElevated
        } else {
            RestoreOutcome::Restored
        }
    }
}

/// Cycle the foreground window to the next/previous zone. Returns
/// `(hwnd, target_zone_id)` when a move was issued so the worker can
/// record last-known-zone memory; `None` when nothing moved.
pub fn cycle_zone(cfg: &AppConfig, forward: bool, cache: &mut UnsnapCache) -> Option<(isize, i32)> {
    // SAFETY: the foreground `HWND` is null-checked; `r` is a local, aligned `RECT`
    // passed by address to `GetWindowRect` and read only after a successful call.
    // `move_window`'s Win32 use is documented at its own site. No pointer escapes.
    unsafe {
        let h = GetForegroundWindow();
        if h.0.is_null() {
            return None;
        }
        let area = work_area();
        let zones = compute_zones(cfg.active(), area);
        if zones.is_empty() {
            return None;
        }
        let mut r = RECT::default();
        if GetWindowRect(h, &mut r).is_err() {
            return None;
        }
        let cx = (r.left + r.right) / 2;
        let cy = (r.top + r.bottom) / 2;
        let current = zones
            .iter()
            .position(|(_, z)| cx >= z.x && cx < z.x + z.w && cy >= z.y && cy < z.y + z.h);
        let next = match current {
            Some(i) if forward => (i + 1) % zones.len(),
            Some(0) => zones.len() - 1,
            Some(i) => i - 1,
            None => 0,
        };
        cache.record(h.0 as isize);
        move_window_with_retries(h, zones[next].1, cfg.settings.dwm_snap_retries);
        Some((h.0 as isize, zones[next].0))
    }
}

/// Move the active window one zone over along `(dx, dy)` in the zone grid
/// (§2c): `(-1, 0)` left, `(1, 0)` right, `(0, -1)` up, `(0, 1)` down.
///
/// Unlike [`cycle_zone`], which walks the zone list linearly, this uses the
/// zones' percentage rectangles to find the nearest zone in the requested
/// direction, so Up/Down change rows and Left/Right change columns. The
/// foreground window must currently sit inside one of the computed zones;
/// otherwise the request is ignored. Returns `(hwnd, target_zone_id)` when
/// a move was issued so the worker can record last-known-zone memory.
pub fn cycle_zone_axis(
    cfg: &AppConfig,
    dx: i32,
    dy: i32,
    cache: &mut UnsnapCache,
) -> Option<(isize, i32)> {
    // SAFETY: the foreground `HWND` is null-checked; `r` is a local, aligned
    // `RECT` passed by address to `GetWindowRect` and read only after a
    // successful call. `move_window`'s Win32 use is documented at its own site.
    // No pointer escapes this block.
    unsafe {
        let h = GetForegroundWindow();
        if h.0.is_null() {
            return None;
        }
        let area = work_area();
        let zones = compute_zones(cfg.active(), area);
        if zones.is_empty() {
            return None;
        }
        let mut r = RECT::default();
        if GetWindowRect(h, &mut r).is_err() {
            return None;
        }
        let cx = (r.left + r.right) / 2;
        let cy = (r.top + r.bottom) / 2;
        let current = zones
            .iter()
            .position(|(_, z)| cx >= z.x && cx < z.x + z.w && cy >= z.y && cy < z.y + z.h);
        let current_idx = current?;
        // `compute_zones` maps over `profile.zones` in order, so indices align.
        let profile_zones = &cfg.active().zones;
        if let Some(next_idx) =
            crate::engine_core::nearest_zone_in_direction(profile_zones, current_idx, dx, dy)
        {
            if let Some((zone_id, rect)) = zones.get(next_idx).copied() {
                cache.record(h.0 as isize);
                move_window_with_retries(h, rect, cfg.settings.dwm_snap_retries);
                return Some((h.0 as isize, zone_id));
            }
        }
        None
    }
}

/// Whether `hwnd` is DWM-cloaked (on another virtual desktop or in
/// minimized/UWP-suspended state, F3). Any non-zero `DWMWA_CLOAKED`
/// value counts as cloaked; a failed query is treated as not cloaked
/// (the window passed the visible/size filters, so a query failure is
/// most likely a dying handle that later filters will drop).
/// Whether a window is currently minimized (iconic).
pub fn is_iconic(hwnd: HWND) -> bool {
    // SAFETY: `IsIconic` takes a window handle by value and writes no caller memory.
    unsafe { IsIconic(hwnd).as_bool() }
}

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
fn pid_is_elevated(pid: u32) -> bool {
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
fn own_is_elevated() -> bool {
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

/// Cycle focus to the next (`delta > 0`) or previous (`delta < 0`)
/// window stacked in the foreground window's zone (F3), wrapping at
/// both ends. The foreground window's zone is found by centre test
/// (mirroring [`cycle_zone_axis`]); candidates come from
/// [`enumerate_real_windows`] filtered to visible, non-cloaked,
/// non-iconic, ownerless, non-own, non-elevated windows, ordered by
/// [`crate::engine_core::zone_stack_order`]. No-op when the foreground
/// window is in no zone or fewer than two windows share its zone.
pub fn cycle_window_in_zone(cfg: &AppConfig, delta: i32) {
    // SAFETY: the foreground `HWND` is null-checked; `r` is a local,
    // aligned `RECT` passed by address to `GetWindowRect` and read only
    // after a successful call. All other Win32 use is documented at its
    // own site. No pointer escapes this block.
    unsafe {
        let foreground = GetForegroundWindow();
        if foreground.0.is_null() {
            return;
        }
        let area = work_area();
        let zones = compute_zones(cfg.active(), area);
        if zones.is_empty() {
            return;
        }
        let mut r = RECT::default();
        if GetWindowRect(foreground, &mut r).is_err() {
            return;
        }
        let cx = (r.left + r.right) / 2;
        let cy = (r.top + r.bottom) / 2;
        let Some((_, zone_rect)) = zones
            .iter()
            .find(|(_, z)| cx >= z.x && cx < z.x + z.w && cy >= z.y && cy < z.y + z.h)
        else {
            return;
        };
        let zone_rect = *zone_rect;
        let foreground_id = foreground.0 as isize;
        let our_pid = std::process::id();
        let min_px = cfg.settings.min_window_px;

        let mut eligible: Vec<(isize, Rect)> = Vec::new();
        for w in enumerate_real_windows(min_px) {
            if w.pid == our_pid {
                continue;
            }
            let hwnd = HWND(w.hwnd as *mut _);
            if !is_real_window_min(hwnd, min_px) {
                continue;
            }
            if is_cloaked(hwnd) {
                continue;
            }
            if IsIconic(hwnd).as_bool() {
                continue;
            }
            // No visible owner: owned popups/dialogs are not stack members.
            match GetWindow(hwnd, GW_OWNER) {
                Ok(owner) if !owner.0.is_null() && IsWindowVisible(owner).as_bool() => {
                    continue;
                }
                _ => {}
            }
            if is_elevated(hwnd) && !own_is_elevated() {
                tracing::warn!(
                    hwnd = w.hwnd,
                    pid = w.pid,
                    "skipping elevated window during zone cycle"
                );
                continue;
            }
            eligible.push((w.hwnd, w.rect));
        }

        let order = crate::engine_core::zone_stack_order(&eligible, zone_rect);
        if order.len() < 2 {
            return;
        }
        let Some(pos) = order.iter().position(|h| *h == foreground_id) else {
            return;
        };
        let len = order.len() as i32;
        let next = (pos as i32 + delta).rem_euclid(len) as usize;
        focus_window_attached(HWND(order[next] as *mut _));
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn normalize_path_is_case_insensitive_and_slash_agnostic() {
        // AHK `matchType: path` parity (T3): `/` and `\` are equivalent and
        // comparison ignores case and surrounding whitespace.
        assert_eq!(
            normalize_path(r"C:/Program Files/App/app.EXE"),
            normalize_path(r"c:\program files\app\app.exe")
        );
        assert_eq!(normalize_path("  C:\\App\\A.exe  "), "c:\\app\\a.exe");
    }

    #[test]
    fn strict_matching_accepts_full_path_only() {
        let candidates = vec![normalize_path(r"C:\Program Files\Vendor\app.exe")];
        assert!(path_matches(
            r"C:/Program Files/Vendor/APP.EXE",
            &candidates
        ));
        assert!(path_matches(
            r"  c:\program files\vendor\app.exe  ",
            &candidates
        ));
    }

    #[test]
    fn strict_matching_rejects_exe_name_only_and_title_only() {
        let candidates = vec![normalize_path(r"C:\Program Files\Vendor\app.exe")];
        // An exe basename is not a full path — no fallback (Decision 4).
        assert!(!path_matches("app.exe", &candidates));
        assert!(!path_matches(r"C:\Other\app.exe", &candidates));
        // A window title is never an identity signal.
        assert!(!path_matches("MarketHubTS - Helium", &candidates));
        assert!(!path_matches("", &candidates));
    }

    #[test]
    fn find_window_by_paths_min_short_circuits_on_empty_candidates() {
        assert!(find_window_by_paths_min(&[], DEFAULT_MIN_WINDOW_PX).is_none());
        assert!(find_window_by_paths_min_restoring(&[], DEFAULT_MIN_WINDOW_PX).is_none());
    }

    #[test]
    fn iconic_rect_eligible_rejects_cloaked_and_small_normal_rects() {
        // Cloaked-minimized (another virtual desktop) stays ineligible even
        // with a large normal rect — the branch that cannot be covered with
        // a real window without a second virtual desktop.
        assert!(!iconic_rect_eligible(true, rect(0, 0, 800, 600), 150));
        assert!(iconic_rect_eligible(false, rect(0, 0, 800, 600), 150));
        // Both axes must exceed min_px (strictly greater, matching the
        // non-iconic GetWindowRect check).
        assert!(!iconic_rect_eligible(false, rect(0, 0, 150, 600), 150));
        assert!(!iconic_rect_eligible(false, rect(0, 0, 800, 150), 150));
        assert!(!iconic_rect_eligible(false, rect(0, 0, 100, 100), 150));
        assert!(iconic_rect_eligible(false, rect(0, 0, 151, 151), 150));
        // Position is irrelevant, only size (a minimized window's normal
        // rect keeps its pre-minimize position/size).
        assert!(iconic_rect_eligible(
            false,
            rect(-32000, -32000, -31200, -31400),
            150
        ));
    }

    #[test]
    fn resolution_prefers_exact_config_path() {
        let mut zone = Zone::new(1, "App", "app.exe", 0.0, 0.0, 50.0, 100.0);
        zone.path = r"C:\Program Files\Vendor\app.exe".into();
        let running = vec![r"D:\Elsewhere\app.exe".to_string()];
        assert_eq!(
            resolve_zone_paths(&zone, &running),
            ZoneResolution::Resolved {
                candidates: vec![r"C:\Program Files\Vendor\app.exe".to_string()],
                source: ResolutionSource::ExactConfig,
            }
        );
    }

    #[test]
    fn resolution_is_unassigned_when_exe_and_path_are_empty() {
        let zone = Zone::new(1, "", "", 0.0, 0.0, 50.0, 100.0);
        assert_eq!(
            resolve_zone_paths(&zone, &[r"C:\App\app.exe".to_string()]),
            ZoneResolution::Unassigned
        );
    }

    #[test]
    fn resolution_collects_running_process_paths_by_exe_basename() {
        let zone = Zone::new(1, "Chrome", "CHROME.EXE", 0.0, 0.0, 50.0, 100.0);
        // A single matching installation still resolves normally.
        let running = vec![
            r"C:\Program Files\Google\Chrome\chrome.exe".to_string(),
            r"C:\Windows\System32\notepad.exe".to_string(),
        ];
        assert_eq!(
            resolve_zone_paths(&zone, &running),
            ZoneResolution::Resolved {
                candidates: vec![r"C:\Program Files\Google\Chrome\chrome.exe".to_string()],
                source: ResolutionSource::RunningProcess,
            }
        );
    }

    #[test]
    fn resolution_is_unresolved_without_a_running_process() {
        let zone = Zone::new(1, "Helium", "Helium.exe", 0.0, 0.0, 50.0, 100.0);
        let running = vec![r"C:\Program Files\Google\Chrome\chrome.exe".to_string()];
        assert_eq!(
            resolve_zone_paths(&zone, &running),
            ZoneResolution::Unresolved
        );
    }

    #[test]
    fn resolution_from_pid_uses_launched_process_source() {
        let pid = std::process::id();
        let resolution = resolution_from_pid(pid).expect("own process path must resolve");
        match resolution {
            ZoneResolution::Resolved { candidates, source } => {
                assert_eq!(source, ResolutionSource::LaunchedProcess);
                assert_eq!(candidates.len(), 1);
                assert!(candidates[0].to_ascii_lowercase().contains("screenlayout"));
            }
            other => panic!("unexpected resolution: {other:?}"),
        }
    }

    #[test]
    fn no_window_failure_distinguishes_running_from_not_running() {
        assert_eq!(no_window_failure(true), ZoneFailure::NoEligibleWindow);
        assert_eq!(no_window_failure(false), ZoneFailure::NotRunning);
    }

    #[test]
    fn attach_zone_never_spawns_even_during_launch_arrange() {
        let mut zone = Zone::new(
            1,
            "Missing",
            "zoneflow-no-such-app-xyz.exe",
            0.0,
            0.0,
            50.0,
            100.0,
        );
        zone.launch_mode = crate::config::LaunchMode::Attach;
        let cfg = crate::config::AppConfig::default();
        let execution = execute_zone_with_context(
            &zone,
            Rect {
                x: 0,
                y: 0,
                w: 100,
                h: 100,
            },
            &cfg,
            true, // Launch & Arrange verb
            &[],  // no running processes
            &mut UnsnapCache::default(),
        );
        assert_eq!(
            execution,
            ZoneExecution::Failed {
                failure: ZoneFailure::Unresolved,
                message: "could not resolve zoneflow-no-such-app-xyz.exe to a full path".into(),
                launched: false,
            }
        );
    }

    #[test]
    fn zone_execution_exposes_message_success_and_launched() {
        let snapped = ZoneExecution::Snapped {
            message: "snapped app.exe to 0,0 100x100".into(),
            launched: true,
            hwnd: 42,
        };
        assert!(snapped.is_success());
        assert!(snapped.launched());
        assert_eq!(snapped.message(), "snapped app.exe to 0,0 100x100");
        let failed = ZoneExecution::Failed {
            failure: ZoneFailure::Unassigned,
            message: "zone 1 has no application assigned".into(),
            launched: false,
        };
        assert!(!failed.is_success());
        assert!(!failed.launched());
        assert_eq!(failed.message(), "zone 1 has no application assigned");
    }

    #[test]
    fn launched_then_no_window_failure_records_launched() {
        // A real spawn is impractical in a unit test; the pure constructor used
        // by execute_zone_inner pins the flag on the failure path.
        let execution = no_window_execution(
            ZoneFailure::NoEligibleWindow,
            "app.exe has no arrangeable window (hidden/0x0)".into(),
            true,
        );
        assert!(!execution.is_success());
        assert!(
            execution.launched(),
            "a spawned process must be recorded even when no window appeared"
        );
        assert_eq!(
            execution.message(),
            "app.exe has no arrangeable window (hidden/0x0)"
        );
    }

    /* ---------------- Finding 1: no duplicate launches in one operation --------------- */

    #[test]
    fn record_launched_path_is_idempotent_and_normalizes() {
        let mut snapshot = Vec::new();
        record_launched_path(&mut snapshot, r"C:\Program Files\Vendor\app.exe".into());
        // Same path with different separators/case must not be added twice.
        record_launched_path(&mut snapshot, r"c:/program files/vendor/APP.EXE".into());
        assert_eq!(snapshot.len(), 1);
    }

    #[test]
    fn two_zones_same_exe_launch_only_once_with_evolving_snapshot() {
        // Deterministic simulation of apply_profile's loop using the exact pure
        // helpers the real execution path uses — no real process is spawned.
        let zone1 = Zone::new(1, "App", "app.exe", 0.0, 0.0, 50.0, 100.0);
        let zone2 = Zone::new(2, "App", "app.exe", 50.0, 0.0, 50.0, 100.0);
        let mut snapshot: Vec<String> = Vec::new(); // app initially not running

        // Zone 1: no running candidate -> launch.
        let r1 = resolve_zone_paths(&zone1, &snapshot);
        assert_eq!(r1, ZoneResolution::Unresolved);
        assert!(zone_needs_launch(&zone1, &r1, true, &snapshot));
        // execute_zone_inner records the launched path into the shared snapshot.
        let launched = r"C:\Program Files\Vendor\app.exe".to_string();
        record_launched_path(&mut snapshot, launched.clone());

        // Zone 2: same exe now resolves to the launched path -> no second launch.
        let r2 = resolve_zone_paths(&zone2, &snapshot);
        assert_eq!(
            r2,
            ZoneResolution::Resolved {
                candidates: vec![launched],
                source: ResolutionSource::RunningProcess,
            }
        );
        assert!(
            !zone_needs_launch(&zone2, &r2, true, &snapshot),
            "the second zone must see the launched app as running"
        );
    }

    #[test]
    fn two_zones_same_exact_path_launch_only_once_with_evolving_snapshot() {
        let path = r"C:\Program Files\Vendor\app.exe".to_string();
        let mut zone1 = Zone::new(1, "App", "app.exe", 0.0, 0.0, 50.0, 100.0);
        zone1.path = path.clone();
        let mut zone2 = Zone::new(2, "App", "app.exe", 50.0, 0.0, 50.0, 100.0);
        zone2.path = path.clone();
        let mut snapshot: Vec<String> = Vec::new();

        // Exact configured path is a candidate even when not running -> launch.
        let r1 = resolve_zone_paths(&zone1, &snapshot);
        assert_eq!(
            r1,
            ZoneResolution::Resolved {
                candidates: vec![path.clone()],
                source: ResolutionSource::ExactConfig,
            }
        );
        assert!(zone_needs_launch(&zone1, &r1, true, &snapshot));
        record_launched_path(&mut snapshot, path.clone());

        // Second zone sees the exact path as running -> no second launch.
        let r2 = resolve_zone_paths(&zone2, &snapshot);
        assert!(
            !zone_needs_launch(&zone2, &r2, true, &snapshot),
            "the second zone must not spawn the same exact path again"
        );
    }

    /* ---------------- Finding 2: ambiguity instead of arbitrary selection --------------- */

    #[test]
    fn pathless_zone_with_two_distinct_paths_is_ambiguous_and_never_launches() {
        let zone = Zone::new(1, "Chrome", "chrome.exe", 0.0, 0.0, 50.0, 100.0);
        let running = vec![
            r"C:\Program Files\Google\Chrome\chrome.exe".to_string(),
            r"D:\Portable\chrome.exe".to_string(),
        ];
        let resolution = resolve_zone_paths(&zone, &running);
        assert_eq!(
            resolution,
            ZoneResolution::Ambiguous {
                paths: running.clone(),
            }
        );
        assert!(
            !zone_needs_launch(&zone, &resolution, true, &running),
            "an ambiguous assignment must never be launched"
        );
    }

    #[test]
    fn ambiguous_zone_reports_failure_with_both_paths_without_spawning() {
        let zone = Zone::new(1, "Chrome", "chrome.exe", 0.0, 0.0, 50.0, 100.0);
        let cfg = crate::config::AppConfig::default();
        let a = r"C:\Program Files\Google\Chrome\chrome.exe".to_string();
        let b = r"D:\Portable\chrome.exe".to_string();
        let execution = execute_zone_with_context(
            &zone,
            Rect {
                x: 0,
                y: 0,
                w: 100,
                h: 100,
            },
            &cfg,
            true, // Launch & Arrange — still must not pick an arbitrary install
            &[a.clone(), b.clone()],
            &mut UnsnapCache::default(),
        );
        assert_eq!(
            execution,
            ZoneExecution::Failed {
                failure: ZoneFailure::AmbiguousPath,
                message: format!(
                    "chrome.exe matches multiple installations; re-assign with an exact path: {a}, {b}"
                ),
                launched: false,
            }
        );
    }

    /* ---------------- BAT/CMD launcher execution outcomes ---------------- */

    fn launcher_zone(script: &str) -> Zone {
        let mut z = Zone::new(1, "Script app", "app.exe", 0.0, 0.0, 50.0, 100.0);
        z.path = r"C:\App\app.exe".into();
        z.launcher_path = script.into();
        z
    }

    fn candidate(hwnd: isize, pid: u32) -> CandidateWindow {
        CandidateWindow {
            hwnd,
            pid,
            class: format!("class-{hwnd}"),
            process_path: format!(r"C:\App\app{hwnd}.exe"),
            title: format!("App {hwnd}"),
            rect: Rect::default(),
        }
    }

    /* ---------------- WP7: ambiguity settle timer resets on each new window ---------------- */

    #[test]
    fn delayed_second_window_resets_quiet_period_and_yields_ambiguous() {
        let t0 = std::time::Instant::now();
        let mut tracker = AttributionTracker::new(AMBIGUITY_SETTLE_MS);

        // First unique window appears at t0.
        tracker.observe(1, t0);
        assert!(!tracker.is_settled(t0));

        // Second unique window appears at t0+300ms -> quiet period resets.
        let t_second = t0 + std::time::Duration::from_millis(300);
        tracker.observe(1, t_second);

        // The old first_seen logic would have broken at t0+400ms. After the
        // reset, that point is no longer a settle point: the tracker waits a
        // full quiet period from the SECOND window instead.
        assert!(
            !tracker.is_settled(t0 + std::time::Duration::from_millis(AMBIGUITY_SETTLE_MS)),
            "the old break point must not be a settle point once a later window was seen"
        );
        assert!(!tracker.is_settled(t_second));
        assert!(!tracker.is_settled(t_second + std::time::Duration::from_millis(399)));
        assert!(tracker.is_settled(t_second + std::time::Duration::from_millis(400)));

        // Final attribution sees both windows -> Ambiguous (never snaps first).
        let a = candidate(1, 100);
        let b = candidate(2, 101);
        assert_eq!(
            decide_attribution(vec![a.clone(), b.clone()]),
            AttributionDecision::Ambiguous(vec![a, b])
        );
    }

    #[test]
    fn repeated_enumeration_of_same_hwnd_does_not_reset_quiet_period() {
        let t0 = std::time::Instant::now();
        let mut tracker = AttributionTracker::new(AMBIGUITY_SETTLE_MS);
        tracker.observe(1, t0); // first discovery

        // Repeated polls see the same HWND -> new_count == 0 -> no reset.
        for ms in [100, 200, 300] {
            tracker.observe(0, t0 + std::time::Duration::from_millis(ms));
        }
        assert!(!tracker.is_settled(t0 + std::time::Duration::from_millis(399)));
        assert!(tracker.is_settled(t0 + std::time::Duration::from_millis(400)));

        // A single window (even enumerated repeatedly) decides as Single.
        let w = candidate(7, 200);
        assert_eq!(
            decide_attribution(vec![w.clone(), w.clone()]),
            AttributionDecision::Single(w)
        );
    }

    #[test]
    fn single_window_settles_after_quiet_period_to_single() {
        let t0 = std::time::Instant::now();
        let mut tracker = AttributionTracker::new(AMBIGUITY_SETTLE_MS);
        tracker.observe(1, t0);
        assert!(!tracker.is_settled(t0 + std::time::Duration::from_millis(399)));
        let settled_at = t0 + std::time::Duration::from_millis(400);
        assert!(tracker.is_settled(settled_at));
        // The settled branch of the loop-exit decision (deadline still ahead).
        assert!(should_stop_attribution(
            settled_at,
            settled_at + std::time::Duration::from_secs(1),
            &tracker
        ));

        let w = candidate(42, 300);
        assert_eq!(
            decide_attribution(vec![w.clone()]),
            AttributionDecision::Single(w)
        );
    }

    #[test]
    fn multiple_windows_decide_as_ambiguous() {
        let a = candidate(10, 400);
        let b = candidate(11, 401);
        let c = candidate(12, 402);
        assert_eq!(
            decide_attribution(vec![a.clone(), b.clone(), c.clone()]),
            AttributionDecision::Ambiguous(vec![a, b, c])
        );
    }

    #[test]
    fn deadline_forces_decision_on_what_was_seen_without_false_single() {
        let t0 = std::time::Instant::now();
        let deadline = t0 + std::time::Duration::from_secs(LAUNCH_WINDOW_POLL_SECS);
        let mut tracker = AttributionTracker::new(AMBIGUITY_SETTLE_MS);
        tracker.observe(2, t0); // two windows seen, quiet period not elapsed

        // Not settled yet, but the deadline still stops the loop (no hang).
        assert!(!tracker.is_settled(t0 + std::time::Duration::from_millis(100)));
        assert!(should_stop_attribution(deadline, deadline, &tracker));

        // Decision is made on what was seen: >1 window is Ambiguous, not Single.
        let a = candidate(20, 500);
        let b = candidate(21, 501);
        assert_eq!(
            decide_attribution(vec![a.clone(), b.clone()]),
            AttributionDecision::Ambiguous(vec![a, b])
        );
    }

    /* ---------------- WP7: failed Job PID query is a truthful error ---------------- */

    #[test]
    fn job_query_failure_is_failed_outcome_and_never_proceeds() {
        let outcome = JobQueryOutcome::from_query_result(Err("access denied".to_string()));
        assert_eq!(
            outcome,
            JobQueryOutcome::Failed("access denied".to_string())
        );
        // A failure must NOT be a Proceed(empty) that would use the EXE override.
        assert!(!matches!(outcome, JobQueryOutcome::Proceed(_)));
    }

    #[test]
    fn job_query_success_empty_proceeds_to_existing_fallback_path() {
        let outcome = JobQueryOutcome::from_query_result(Ok(vec![]));
        assert_eq!(outcome, JobQueryOutcome::Proceed(vec![]));
    }

    #[test]
    fn job_query_success_with_pids_proceeds() {
        let outcome = JobQueryOutcome::from_query_result(Ok(vec![100, 200, 300]));
        assert_eq!(outcome, JobQueryOutcome::Proceed(vec![100, 200, 300]));
    }

    #[test]
    fn launcher_zone_with_metacharacter_reports_launcher_failed_and_never_launches() {
        // A metacharacter in the script path is rejected BEFORE any process is
        // created. The configured EXE must not be launched as a substitute.
        let zone = launcher_zone(r"C:\Scripts\run&evil.bat");
        let cfg = crate::config::AppConfig::default();
        let execution = execute_zone_with_context(
            &zone,
            Rect {
                x: 0,
                y: 0,
                w: 100,
                h: 100,
            },
            &cfg,
            true, // Launch & Arrange — would launch if the EXE were substituted
            &[],
            &mut UnsnapCache::default(),
        );
        assert_eq!(
            execution,
            ZoneExecution::Failed {
                failure: ZoneFailure::LauncherFailed,
                message: format!(
                    "invalid launcher script '{}': path contains CMD metacharacter '&'",
                    r"C:\Scripts\run&evil.bat"
                ),
                launched: false,
            }
        );
    }

    #[test]
    fn launcher_zone_with_bad_extension_reports_launcher_failed() {
        let zone = launcher_zone(r"C:\Scripts\run.exe");
        let cfg = crate::config::AppConfig::default();
        let execution = execute_zone_with_context(
            &zone,
            Rect {
                x: 0,
                y: 0,
                w: 100,
                h: 100,
            },
            &cfg,
            true,
            &[],
            &mut UnsnapCache::default(),
        );
        assert_eq!(
            execution.failure_for_test(),
            Some(ZoneFailure::LauncherFailed)
        );
        assert!(!execution.launched());
        assert!(execution.message().contains(".bat or .cmd"));
    }

    #[test]
    fn launcher_zone_in_apply_mode_never_runs_the_script() {
        // D1: Apply arranges running windows only. With no EXE override the
        // launcher cannot be attributed, so we report that honestly instead of
        // running the script or launching the EXE.
        let mut zone = launcher_zone(r"C:\Scripts\run.bat");
        zone.path.clear();
        let cfg = crate::config::AppConfig::default();
        let execution = execute_zone_with_context(
            &zone,
            Rect {
                x: 0,
                y: 0,
                w: 100,
                h: 100,
            },
            &cfg,
            false, // Apply
            &[],
            &mut UnsnapCache::default(),
        );
        assert_eq!(
            execution.failure_for_test(),
            Some(ZoneFailure::NoEligibleWindow)
        );
        assert!(!execution.launched());
        assert!(execution.message().contains("was not run (Apply/Attach)"));
    }

    #[test]
    fn launcher_zone_in_attach_mode_never_runs_the_script() {
        let mut zone = launcher_zone(r"C:\Scripts\run.bat");
        zone.path.clear();
        zone.launch_mode = crate::config::LaunchMode::Attach;
        let cfg = crate::config::AppConfig::default();
        let execution = execute_zone_with_context(
            &zone,
            Rect {
                x: 0,
                y: 0,
                w: 100,
                h: 100,
            },
            &cfg,
            true, // Launch & Arrange, but Attach mode forbids launching
            &[],
            &mut UnsnapCache::default(),
        );
        assert_eq!(
            execution.failure_for_test(),
            Some(ZoneFailure::NoEligibleWindow)
        );
        assert!(!execution.launched());
    }

    #[test]
    fn exact_path_still_wins_unambiguously_over_running_duplicates() {
        let mut zone = Zone::new(1, "Chrome", "chrome.exe", 0.0, 0.0, 50.0, 100.0);
        zone.path = r"D:\Portable\chrome.exe".into();
        let running = vec![
            r"C:\Program Files\Google\Chrome\chrome.exe".to_string(),
            r"D:\Portable\chrome.exe".to_string(),
        ];
        assert_eq!(
            resolve_zone_paths(&zone, &running),
            ZoneResolution::Resolved {
                candidates: vec![r"D:\Portable\chrome.exe".to_string()],
                source: ResolutionSource::ExactConfig,
            }
        );
    }

    /* ---------------- F4: UnsnapCache policy ---------------- */

    fn rect(l: i32, t: i32, r: i32, b: i32) -> RECT {
        RECT {
            left: l,
            top: t,
            right: r,
            bottom: b,
        }
    }

    #[test]
    fn unsnap_cache_first_seen_wins_and_take_removes() {
        let mut cache = UnsnapCache::default();
        cache.insert_first_seen(10, rect(0, 0, 400, 300));
        // Second insert for the same hwnd must not overwrite the original.
        cache.insert_first_seen(10, rect(50, 50, 900, 700));
        assert!(cache.contains(10));
        assert_eq!(cache.map.len(), 1);
        assert_eq!(cache.take(10), Some(rect(0, 0, 400, 300)));
        assert!(!cache.contains(10));
        assert_eq!(cache.take(10), None);
        assert!(cache.order.is_empty());
    }

    #[test]
    fn unsnap_cache_prunes_dead_windows() {
        let mut cache = UnsnapCache::default();
        for h in [1, 2, 3] {
            cache.insert_first_seen(h, rect(0, 0, 100, 100));
        }
        cache.prune_dead_with(|h| h != 2);
        assert!(cache.contains(1) && cache.contains(3));
        assert!(!cache.contains(2));
        assert_eq!(cache.order.iter().copied().collect::<Vec<_>>(), vec![1, 3]);
    }

    #[test]
    fn unsnap_cache_caps_at_64_evicting_oldest() {
        let mut cache = UnsnapCache::default();
        for h in 0..(UNSNAP_CACHE_CAP as isize + 6) {
            cache.insert_first_seen(h, rect(0, 0, 100, 100));
        }
        assert_eq!(cache.map.len(), UNSNAP_CACHE_CAP);
        // The six oldest hwnds were evicted; the newest survive.
        for h in 0..6 {
            assert!(!cache.contains(h), "oldest {h} must be evicted");
        }
        assert!(cache.contains(6));
        assert!(cache.contains(UNSNAP_CACHE_CAP as isize + 5));
        assert_eq!(cache.order.len(), UNSNAP_CACHE_CAP);
        assert_eq!(cache.order.front(), Some(&6));
    }

    #[test]
    fn placement_rect_for_cached_uses_cached_size_at_current_top_left() {
        let current = rect(100, 100, 900, 700);
        let cached = rect(0, 0, 400, 300);
        // rcNormalPosition is outer-coordinate based: the cached outer
        // size at the current outer top-left (N8: the old margin
        // subtract/add-back was algebraically a no-op — identical
        // results for margins vs zero borders was the tell).
        assert_eq!(
            placement_rect_for_cached(current, cached),
            rect(100, 100, 500, 400)
        );
    }

    #[test]
    fn move_only_target_compensates_invisible_borders() {
        // N7: the visible frame must land at (x, y), so the outer
        // top-left shifts by the left/top invisible borders.
        assert_eq!(move_only_target(200, 150, (8, 8, 8, 8)), (192, 142));
        assert_eq!(move_only_target(200, 150, (4, 3, 4, 3)), (196, 147));
        // No borders: unchanged.
        assert_eq!(move_only_target(200, 150, (0, 0, 0, 0)), (200, 150));
    }

    #[test]
    fn unsnap_cache_dirty_flag_tracks_mutations_and_sync() {
        // N4: dirty set on insert/remove/take/prune, cleared on sync.
        let mut cache = UnsnapCache::default();
        assert!(!cache.dirty, "fresh cache is clean");
        cache.insert_first_seen(10, rect(0, 0, 400, 300));
        assert!(cache.dirty, "insert must dirty the cache");
        cache.mark_synced();
        assert!(!cache.dirty, "sync clears the flag");
        // Re-insert of an already-present hwnd is not a mutation.
        cache.insert_first_seen(10, rect(50, 50, 900, 700));
        assert!(!cache.dirty, "first-seen-wins no-op must stay clean");
        // Remove of a present entry dirties; of an absent one does not.
        cache.remove(99);
        assert!(!cache.dirty, "removing an absent entry is not a mutation");
        cache.remove(10);
        assert!(cache.dirty, "remove must dirty the cache");
        cache.mark_synced();
        cache.insert_first_seen(11, rect(0, 0, 100, 100));
        cache.mark_synced();
        assert_eq!(cache.take(11), Some(rect(0, 0, 100, 100)));
        assert!(cache.dirty, "take must dirty the cache");
        cache.mark_synced();
        cache.insert_first_seen(12, rect(0, 0, 100, 100));
        cache.mark_synced();
        cache.prune_dead_with(|_| false);
        assert!(cache.dirty, "pruning a dead entry must dirty the cache");
        assert!(cache.map.is_empty());
    }

    /* ---------------- F4: real-window restore ---------------- */

    unsafe extern "system" fn test_window_wndproc(
        hwnd: HWND,
        msg: u32,
        wp: windows::Win32::Foundation::WPARAM,
        lp: windows::Win32::Foundation::LPARAM,
    ) -> windows::Win32::Foundation::LRESULT {
        // SAFETY: all arguments are the ones Windows passed to this callback.
        unsafe { windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wp, lp) }
    }

    /// Create a small visible top-level window for restore tests. The class
    /// is registered once per process (tolerating re-registration).
    fn create_test_window(x: i32, y: i32, w: i32, h: i32) -> HWND {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, RegisterClassW, ShowWindow, SW_SHOW, WINDOW_EX_STYLE, WINDOW_STYLE,
            WNDCLASSW, WS_OVERLAPPEDWINDOW,
        };
        static CLASS_ONCE: std::sync::Once = std::sync::Once::new();
        CLASS_ONCE.call_once(|| unsafe {
            let hinstance = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)
                .expect("module handle");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(test_window_wndproc),
                hInstance: hinstance.into(),
                lpszClassName: windows::core::w!("ZoneFlow.TestWindow.7f3a9b7c"),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
        });
        // SAFETY: class registered above; all args by value; handle checked.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                windows::core::w!("ZoneFlow.TestWindow.7f3a9b7c"),
                windows::core::w!("ZoneFlow Test Window"),
                WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0),
                x,
                y,
                w,
                h,
                None,
                None,
                None,
                None,
            )
        }
        .expect("test window creation failed");
        // SAFETY: `hwnd` is the window just created on this thread.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
        }
        pump_test_messages();
        hwnd
    }

    fn pump_test_messages() {
        pump_messages();
    }

    fn test_window_rect(hwnd: HWND) -> RECT {
        let mut r = RECT::default();
        // SAFETY: `hwnd` is a live test window; `r` is a local out-param.
        unsafe {
            GetWindowRect(hwnd, &mut r).expect("GetWindowRect on test window");
        }
        r
    }

    /// Visible frame of a live test window via a direct
    /// `DWMWA_EXTENDED_FRAME_BOUNDS` read (no `GetWindowRect` fallback),
    /// so exact-frame assertions cannot be masked by the outer rect.
    fn test_extended_frame_rect(hwnd: HWND) -> Rect {
        let mut dwm = RECT::default();
        // SAFETY: `hwnd` is a live test window; `dwm` is a local out-param
        // whose size matches the `RECT` expected for this attribute.
        unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut dwm as *mut _ as *mut _,
                std::mem::size_of::<RECT>() as u32,
            )
            .expect("extended frame bounds on test window");
        }
        Rect {
            x: dwm.left,
            y: dwm.top,
            w: dwm.right - dwm.left,
            h: dwm.bottom - dwm.top,
        }
    }

    fn destroy_test_window(hwnd: HWND) {
        // SAFETY: `hwnd` was created by this test on this thread.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
        }
        pump_test_messages();
    }

    /// Config whose single zone covers the whole work area and whose exact
    /// path is this test binary, so `restore_active`'s zone matching finds
    /// the test window by process path.
    fn restore_test_cfg() -> crate::config::AppConfig {
        let mut cfg = crate::config::default_config();
        let exe = std::env::current_exe().expect("current exe");
        let mut zone = Zone::new(1, "Test", "test.exe", 0.0, 0.0, 100.0, 100.0);
        zone.path = exe.to_string_lossy().into_owned();
        cfg.active_mut().zones = vec![zone];
        cfg
    }

    #[test]
    fn restore_active_snapped_window_unsnaps_to_cached_size() {
        let _guard = REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let hwnd = create_test_window(200, 200, 420, 320);
        let original = test_window_rect(hwnd);
        let cfg = restore_test_cfg();
        let area = work_area();
        let zone_rect = compute_zones(cfg.active(), area)[0].1;
        // Snap into the zone, remembering the original rect first (F4).
        let mut cache = UnsnapCache::default();
        cache.record(hwnd.0 as isize);
        assert_eq!(cache.map.get(&(hwnd.0 as isize)), Some(&original));
        move_window_with_retries(hwnd, zone_rect, 2);
        pump_test_messages();
        assert!(
            wait_until(Duration::from_secs(5), || {
                let snapped = test_window_rect(hwnd);
                (snapped.right - snapped.left, snapped.bottom - snapped.top)
                    != (
                        original.right - original.left,
                        original.bottom - original.top,
                    )
            }),
            "snap must change the window size for this test to mean anything"
        );
        let snapped = test_window_rect(hwnd);
        focus_window_attached(hwnd);
        pump_test_messages();
        assert!(
            wait_until(Duration::from_secs(5), || {
                // SAFETY: GetForegroundWindow takes no arguments and reads no
                // caller memory.
                let fg = unsafe { GetForegroundWindow() };
                fg == hwnd
            }),
            "test window must be foreground for restore_active"
        );
        let outcome = restore_active(&cfg, &mut cache);
        assert_eq!(outcome, RestoreOutcome::UnsnapRestored);
        assert!(
            !cache.contains(hwnd.0 as isize),
            "entry consumed by restore"
        );
        let (ow, oh) = (
            original.right - original.left,
            original.bottom - original.top,
        );
        assert!(
            wait_until(Duration::from_secs(5), || {
                let restored = test_window_rect(hwnd);
                let (rw, rh) = (
                    restored.right - restored.left,
                    restored.bottom - restored.top,
                );
                (rw - ow).abs() <= 4 && (rh - oh).abs() <= 4
            }),
            "restored size must match original {ow}x{oh}"
        );
        // Top-left is kept from the snapped position.
        assert!(
            wait_until(Duration::from_secs(5), || {
                let restored = test_window_rect(hwnd);
                (restored.left - snapped.left).abs() <= 4 && (restored.top - snapped.top).abs() <= 4
            }),
            "top-left must be kept: snapped {snapped:?}"
        );
        destroy_test_window(hwnd);
    }

    #[test]
    fn restore_active_maximized_window_snaps_to_zone_not_unsnap() {
        let _guard = REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let hwnd = create_test_window(200, 200, 420, 320);
        let original = test_window_rect(hwnd);
        let cfg = restore_test_cfg();
        let area = work_area();
        let zone_rect = compute_zones(cfg.active(), area)[0].1;
        let mut cache = UnsnapCache::default();
        cache.insert_first_seen(hwnd.0 as isize, original);
        // SAFETY: `hwnd` is a live test window.
        unsafe {
            let _ = ShowWindow(hwnd, SW_MAXIMIZE);
        }
        pump_test_messages();
        assert!(
            wait_until(Duration::from_secs(5), || unsafe { IsZoomed(hwnd) }
                .as_bool()),
            "window must be maximized"
        );
        focus_window_attached(hwnd);
        pump_test_messages();
        assert!(
            wait_until(Duration::from_secs(5), || {
                // SAFETY: GetForegroundWindow takes no arguments and reads no
                // caller memory.
                let fg = unsafe { GetForegroundWindow() };
                fg == hwnd
            }),
            "test window must be foreground for restore_active"
        );
        let outcome = restore_active(&cfg, &mut cache);
        assert_eq!(
            outcome,
            RestoreOutcome::SnappedToZone,
            "maximized Win+Down must keep the historical zone behaviour"
        );
        assert!(
            cache.contains(hwnd.0 as isize),
            "maximized restore must not consume the cached size"
        );
        assert!(
            wait_until(Duration::from_secs(5), || {
                !unsafe { IsZoomed(hwnd) }.as_bool()
            }),
            "zone snap must un-maximize the window"
        );
        assert!(
            wait_until(Duration::from_secs(5), || {
                let after = test_window_rect(hwnd);
                (after.right - after.left - zone_rect.w).abs() <= 24
                    && (after.bottom - after.top - zone_rect.h).abs() <= 24
            }),
            "window must land on the zone rect: zone {zone_rect:?}"
        );
        destroy_test_window(hwnd);
    }

    #[test]
    fn restore_active_without_cache_keeps_existing_zone_behaviour() {
        let _guard = REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let hwnd = create_test_window(200, 200, 420, 320);
        let cfg = restore_test_cfg();
        let area = work_area();
        let zone_rect = compute_zones(cfg.active(), area)[0].1;
        move_window_with_retries(hwnd, zone_rect, 2);
        pump_test_messages();
        focus_window_attached(hwnd);
        pump_test_messages();
        assert!(
            wait_until(Duration::from_secs(5), || {
                // SAFETY: GetForegroundWindow takes no arguments and reads no
                // caller memory.
                let fg = unsafe { GetForegroundWindow() };
                fg == hwnd
            }),
            "test window must be foreground for restore_active"
        );
        let mut cache = UnsnapCache::default();
        let outcome = restore_active(&cfg, &mut cache);
        assert_eq!(outcome, RestoreOutcome::SnappedToZone);
        destroy_test_window(hwnd);
    }

    #[test]
    fn restore_active_setting_off_never_consults_cache() {
        let _guard = REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let hwnd = create_test_window(200, 200, 420, 320);
        let original = test_window_rect(hwnd);
        let mut cfg = restore_test_cfg();
        cfg.settings.restore_unsnap_size = false;
        let area = work_area();
        let zone_rect = compute_zones(cfg.active(), area)[0].1;
        let mut cache = UnsnapCache::default();
        cache.insert_first_seen(hwnd.0 as isize, original);
        move_window_with_retries(hwnd, zone_rect, 2);
        pump_test_messages();
        focus_window_attached(hwnd);
        pump_test_messages();
        assert!(
            wait_until(Duration::from_secs(5), || {
                // SAFETY: GetForegroundWindow takes no arguments and reads no
                // caller memory.
                let fg = unsafe { GetForegroundWindow() };
                fg == hwnd
            }),
            "test window must be foreground for restore_active"
        );
        let outcome = restore_active(&cfg, &mut cache);
        assert_eq!(outcome, RestoreOutcome::SnappedToZone);
        assert!(
            cache.contains(hwnd.0 as isize),
            "setting off must leave the cache entry untouched"
        );
        destroy_test_window(hwnd);
    }

    /* ---------------- Minimized-window arrange (restore-on-arrange) ---------------- */

    #[test]
    fn minimized_window_missed_by_strict_found_by_restoring_and_restored_by_mover() {
        let _guard = REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let hwnd = create_test_window(200, 200, 420, 320);
        let exe = std::env::current_exe().expect("current exe");
        let candidates = vec![exe.to_string_lossy().into_owned()];
        // SAFETY: `hwnd` is a live test window created above on this thread.
        unsafe {
            let _ = ShowWindow(hwnd, windows::Win32::UI::WindowsAndMessaging::SW_MINIMIZE);
        }
        pump_test_messages();
        assert!(
            wait_until(Duration::from_secs(5), || unsafe { IsIconic(hwnd) }
                .as_bool()),
            "window must be minimized"
        );
        assert!(
            !is_real_window_min(hwnd, DEFAULT_MIN_WINDOW_PX),
            "strict predicate must miss a minimized window"
        );
        assert!(
            is_real_window_min_allow_iconic(hwnd, DEFAULT_MIN_WINDOW_PX),
            "restoring predicate must accept a non-cloaked minimized window \
             with a large normal rect"
        );
        assert_ne!(
            find_window_by_paths_min(&candidates, DEFAULT_MIN_WINDOW_PX),
            Some(hwnd),
            "strict lookup must miss the minimized window"
        );
        assert_eq!(
            find_window_by_paths_min_restoring(&candidates, DEFAULT_MIN_WINDOW_PX),
            Some(hwnd),
            "restoring lookup must find the minimized window"
        );
        let target = Rect {
            x: 300,
            y: 250,
            w: 500,
            h: 400,
        };
        move_window_with_settles(
            hwnd,
            target,
            2,
            Duration::from_millis(1),
            Duration::from_millis(1),
            Duration::from_millis(1),
        );
        pump_test_messages();
        assert!(
            wait_until(Duration::from_secs(5), || {
                !unsafe { IsIconic(hwnd) }.as_bool()
            }),
            "mover must restore the minimized window"
        );
        assert!(
            wait_until(Duration::from_secs(5), || {
                test_extended_frame_rect(hwnd) == target
            }),
            "restored window's visible frame must land pixel-exact on the target zone {target:?}"
        );
        destroy_test_window(hwnd);
    }

    #[test]
    fn minimized_window_missed_by_strict_enumeration_found_by_allow_iconic() {
        let _guard = REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let hwnd = create_test_window(200, 200, 420, 320);
        let hwnd_id = hwnd.0 as isize;
        // SAFETY: `hwnd` is a live test window created above on this thread.
        unsafe {
            let _ = ShowWindow(hwnd, windows::Win32::UI::WindowsAndMessaging::SW_MINIMIZE);
        }
        pump_test_messages();
        assert!(
            wait_until(Duration::from_secs(5), || unsafe { IsIconic(hwnd) }
                .as_bool()),
            "window must be minimized"
        );
        assert!(
            wait_until(Duration::from_secs(5), || {
                enumerate_real_windows_allow_iconic(DEFAULT_MIN_WINDOW_PX)
                    .iter()
                    .any(|w| w.hwnd == hwnd_id)
            }),
            "allow-iconic enumeration must find the minimized window"
        );
        assert!(
            !enumerate_real_windows(DEFAULT_MIN_WINDOW_PX)
                .iter()
                .any(|w| w.hwnd == hwnd_id),
            "strict enumeration must miss the minimized window"
        );
        destroy_test_window(hwnd);
    }

    #[test]
    fn mover_lands_maximized_window_visible_frame_exactly_on_zone() {
        let _guard = REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let hwnd = create_test_window(200, 200, 420, 320);
        // SAFETY: `hwnd` is a live test window created above on this thread.
        unsafe {
            let _ = ShowWindow(hwnd, SW_MAXIMIZE);
        }
        pump_test_messages();
        assert!(
            wait_until(Duration::from_secs(5), || unsafe { IsZoomed(hwnd) }
                .as_bool()),
            "window must be maximized before the mover runs"
        );
        let target = Rect {
            x: 300,
            y: 250,
            w: 500,
            h: 400,
        };
        move_window_with_settles(
            hwnd,
            target,
            2,
            Duration::from_millis(1),
            Duration::from_millis(1),
            Duration::from_millis(1),
        );
        pump_test_messages();
        assert!(
            wait_until(Duration::from_secs(5), || {
                !unsafe { IsZoomed(hwnd) }.as_bool()
            }),
            "mover must un-maximize the window"
        );
        assert!(
            wait_until(Duration::from_secs(5), || {
                test_extended_frame_rect(hwnd) == target
            }),
            "maximized window's visible frame must land pixel-exact on the zone {target:?}"
        );
        destroy_test_window(hwnd);
    }

    #[test]
    fn mover_lands_visible_window_visible_frame_exactly_on_zone() {
        let _guard = REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let hwnd = create_test_window(200, 200, 420, 320);
        let target = Rect {
            x: 300,
            y: 250,
            w: 500,
            h: 400,
        };
        move_window_with_settles(
            hwnd,
            target,
            2,
            Duration::from_millis(1),
            Duration::from_millis(1),
            Duration::from_millis(1),
        );
        pump_test_messages();
        assert!(
            wait_until(Duration::from_secs(5), || {
                test_extended_frame_rect(hwnd) == target
            }),
            "visible window's visible frame must land pixel-exact on the zone {target:?}"
        );
        // retries=0 must still place once (iterations = max(retries, 1)).
        let target2 = Rect {
            x: 350,
            y: 300,
            w: 450,
            h: 350,
        };
        move_window_with_settles(
            hwnd,
            target2,
            0,
            Duration::from_millis(1),
            Duration::from_millis(1),
            Duration::from_millis(1),
        );
        pump_test_messages();
        assert!(
            wait_until(Duration::from_secs(5), || {
                test_extended_frame_rect(hwnd) == target2
            }),
            "retries=0 must still place the window exactly once on {target2:?}"
        );
        destroy_test_window(hwnd);
    }

    #[test]
    fn mover_with_invalid_hwnd_treats_readback_failure_as_unverifiable() {
        // Read-back failure path (harness proxy): an invalid handle makes
        // every Win32 call fail, including the direct extended-frame read,
        // so the mover must stop after that placement instead of looping
        // or panicking. A live window whose DWM read fails mid-flight is
        // not reproducible in this harness.
        let target = Rect {
            x: 300,
            y: 250,
            w: 500,
            h: 400,
        };
        move_window_with_retries(HWND(std::ptr::null_mut()), target, 2);
    }

    #[test]
    fn hidden_window_missed_by_restoring_lookup() {
        let _guard = REAL_WINDOW_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let hwnd = create_test_window(200, 200, 420, 320);
        let exe = std::env::current_exe().expect("current exe");
        let candidates = vec![exe.to_string_lossy().into_owned()];
        // SAFETY: `hwnd` is a live test window created above on this thread.
        unsafe {
            let _ = ShowWindow(hwnd, windows::Win32::UI::WindowsAndMessaging::SW_HIDE);
        }
        pump_test_messages();
        assert!(
            wait_until(Duration::from_secs(5), || {
                !is_real_window_min_allow_iconic(hwnd, DEFAULT_MIN_WINDOW_PX)
                    && find_window_by_paths_min_restoring(&candidates, DEFAULT_MIN_WINDOW_PX)
                        != Some(hwnd)
            }),
            "restoring predicate and lookup must still miss a hidden window"
        );
        assert!(
            !is_real_window_min_allow_iconic(hwnd, DEFAULT_MIN_WINDOW_PX),
            "restoring predicate must still miss a hidden window"
        );
        assert_ne!(
            find_window_by_paths_min_restoring(&candidates, DEFAULT_MIN_WINDOW_PX),
            Some(hwnd),
            "restoring lookup must still miss a hidden window"
        );
        destroy_test_window(hwnd);
    }
}
