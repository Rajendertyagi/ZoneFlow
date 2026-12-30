//! Window movement, DWM border compensation, and pre-snap unsnap restore cache.

use super::window::invisible_borders;
use crate::core::engine_core::{compensate_rect, mover_delta, Rect};
use std::collections::{BTreeMap, VecDeque};
use windows::Win32::Foundation::{ERROR_TIMEOUT, HWND, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS,
    DWMWA_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{
    GetGUIThreadInfo, GetWindowLongPtrW, GetWindowPlacement, GetWindowRect,
    GetWindowThreadProcessId, IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
    SetWindowPlacement, SetWindowPos, ShowWindow, ShowWindowAsync, GUITHREADINFO, GUI_INMOVESIZE,
    GWL_EXSTYLE, HWND_NOTOPMOST, HWND_TOPMOST, SET_WINDOW_POS_FLAGS, SHOW_WINDOW_CMD,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_MAXIMIZE,
    SW_MINIMIZE, SW_RESTORE, SW_SHOWMAXIMIZED, SW_SHOWMINIMIZED, WINDOWPLACEMENT,
    WPF_ASYNCWINDOWPLACEMENT, WS_EX_TOPMOST,
};

/// Top-left for a move-only (`SWP_NOSIZE`) placement so the *visible*
/// frame lands at (`x`, `y`): shift by the invisible DWM borders, the
/// same compensation the resize path applies via `compensate_rect`
/// (N7 — without it the visible frame lands ~8px off). Pure so the
/// arithmetic is unit-testable.
pub(super) fn move_only_target(x: i32, y: i32, borders: (i32, i32, i32, i32)) -> (i32, i32) {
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
pub(super) fn move_window_with_settles(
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
pub(super) const UNSNAP_CACHE_CAP: usize = 64;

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
    pub(crate) fn insert_first_seen(&mut self, hwnd: isize, rect: RECT) {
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

    pub(super) fn prune_dead_with(&mut self, alive: impl Fn(isize) -> bool) {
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
pub(super) fn placement_rect_for_cached(current_outer: RECT, cached: RECT) -> RECT {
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

/* =================== non-blocking dock mover primitives ================== */

/// Captured pre-dock window state used to restore both docked windows and
/// Make-Room targets cleanly on detach, rollback, or shutdown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OriginalWindowState {
    pub placement: WINDOWPLACEMENT,
    /// Captured screen-pixel visible frame (DWM extended frame bounds) used
    /// for non-blocking post-restore verification. `placement.rcNormalPosition`
    /// remains raw workspace coordinates for lossless `SetWindowPlacement`.
    pub visible_rect: Rect,
    pub was_zoomed: bool,
    pub was_iconic: bool,
    pub was_topmost: bool,
}

impl OriginalWindowState {
    /// Construct a deterministic [`OriginalWindowState`] for headless tests
    /// without needing a live Win32 `HWND`.
    pub fn from_visible_rect(
        visible_rect: Rect,
        was_zoomed: bool,
        was_iconic: bool,
        was_topmost: bool,
    ) -> Self {
        let show_cmd = if was_iconic {
            SW_SHOWMINIMIZED.0 as u32
        } else if was_zoomed {
            SW_SHOWMAXIMIZED.0 as u32
        } else {
            SW_RESTORE.0 as u32
        };
        let placement = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            showCmd: show_cmd,
            rcNormalPosition: RECT {
                left: visible_rect.x,
                top: visible_rect.y,
                right: visible_rect.x.saturating_add(visible_rect.w),
                bottom: visible_rect.y.saturating_add(visible_rect.h),
            },
            ..Default::default()
        };
        Self {
            placement,
            visible_rect,
            was_zoomed,
            was_iconic,
            was_topmost,
        }
    }
}

/// Whether Windows considers `hwnd`'s owning thread unresponsive.
/// Checked before async dock mutations to avoid queuing work to a hung app.
pub fn is_hung_window(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return true;
    }
    // SAFETY: `IsHungAppWindow` takes `hwnd` by value and reads no caller memory.
    unsafe { IsHungAppWindow(hwnd).as_bool() }
}

/// Asynchronous `ShowWindow` (`ShowWindowAsync`) that posts the show-state
/// request without blocking on the target window's message queue.
pub fn show_window_async(hwnd: HWND, cmd: SHOW_WINDOW_CMD) -> bool {
    if hwnd.0.is_null() || is_hung_window(hwnd) {
        return false;
    }
    // SAFETY: `ShowWindowAsync` takes `hwnd` and `cmd` by value and posts asynchronously.
    unsafe { ShowWindowAsync(hwnd, cmd).as_bool() }
}

/// Single non-blocking read of `hwnd`'s visible frame via `DWMWA_EXTENDED_FRAME_BOUNDS`.
pub fn read_visible_frame(hwnd: HWND) -> windows::core::Result<Rect> {
    // SAFETY: `dwm` is a local aligned `RECT` matching `DWMWA_EXTENDED_FRAME_BOUNDS`.
    unsafe {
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
    }
}

/// Compute the outer window rect required for `hwnd`'s visible frame to land at
/// `desired_visible`, reusing DWM invisible-border compensation.
pub fn compute_outer_for_visible(hwnd: HWND, desired_visible: Rect) -> Rect {
    let borders = invisible_borders(hwnd);
    compensate_rect(desired_visible, borders)
}

/// Issue a single `SetWindowPos` (`SWP_ASYNCWINDOWPOS`) placement for `hwnd`
/// without sleeping.
///
/// Per Microsoft Learn, `SWP_ASYNCWINDOWPOS` posts asynchronously when the
/// calling thread does not own the window (subject to input-queue attachment
/// conditions); it is not universally non-blocking in all Win32 states, so
/// callers still check `is_hung_window` first.
pub fn place_window_once(
    hwnd: HWND,
    target_outer: Rect,
    topmost: Option<bool>,
    no_activate: bool,
) -> windows::core::Result<()> {
    if hwnd.0.is_null() || is_hung_window(hwnd) {
        return Err(windows::core::Error::from(ERROR_TIMEOUT));
    }
    let mut flags = SWP_ASYNCWINDOWPOS;
    if no_activate {
        flags |= SWP_NOACTIVATE;
    }
    let insert_after = match topmost {
        Some(true) => Some(HWND_TOPMOST),
        Some(false) => Some(HWND_NOTOPMOST),
        None => {
            flags |= SWP_NOZORDER;
            None
        }
    };
    // SAFETY: `hwnd` is checked non-null and responsive; `SetWindowPos` with
    // `SWP_ASYNCWINDOWPOS` posts asynchronously and borrows no caller memory.
    unsafe {
        SetWindowPos(
            hwnd,
            insert_after,
            target_outer.x,
            target_outer.y,
            target_outer.w.max(1),
            target_outer.h.max(1),
            flags,
        )
    }
}

/// Capture `hwnd`'s current placement, maximized state, and topmost flag before
/// docking or Make-Room modifies it.
pub fn capture_window_state(hwnd: HWND) -> Option<OriginalWindowState> {
    if hwnd.0.is_null() {
        return None;
    }
    // SAFETY: `placement` is a local aligned `WINDOWPLACEMENT` with `length` set;
    // `IsWindow`, `IsZoomed`, `IsIconic`, and `GetWindowLongPtrW` take `hwnd` by value.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        let mut placement = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        GetWindowPlacement(hwnd, &mut placement).ok()?;
        let visible_rect = read_visible_frame(hwnd).ok().or_else(|| {
            let mut wr = RECT::default();
            GetWindowRect(hwnd, &mut wr).ok().map(|()| Rect {
                x: wr.left,
                y: wr.top,
                w: wr.right - wr.left,
                h: wr.bottom - wr.top,
            })
        })?;
        let was_zoomed = IsZoomed(hwnd).as_bool();
        let was_iconic = IsIconic(hwnd).as_bool();
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let was_topmost = (ex as u32 & WS_EX_TOPMOST.0) != 0;
        Some(OriginalWindowState {
            placement,
            visible_rect,
            was_zoomed,
            was_iconic,
            was_topmost,
        })
    }
}

/// Restore `hwnd` to a captured [`OriginalWindowState`] using
/// `SetWindowPlacement(WPF_ASYNCWINDOWPLACEMENT)`, `ShowWindowAsync`, and
/// `SetWindowPos(SWP_ASYNCWINDOWPOS)` without sleeping.
///
/// Returns `true` only if every required Win32 restoration call succeeds.
pub fn restore_window_state_async(hwnd: HWND, state: &OriginalWindowState) -> bool {
    if hwnd.0.is_null() || is_hung_window(hwnd) {
        return false;
    }
    // SAFETY: `hwnd` is non-null and responsive; `placement` is a local copy with
    // `WPF_ASYNCWINDOWPLACEMENT` set; `SetWindowPos` uses `SWP_ASYNCWINDOWPOS`.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return false;
        }
        let mut placement = state.placement;
        placement.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
        placement.flags |= WPF_ASYNCWINDOWPLACEMENT;
        if let Err(e) = SetWindowPlacement(hwnd, &placement) {
            tracing::warn!(error = %e, hwnd = hwnd.0 as isize, "async SetWindowPlacement restore failed");
            return false;
        }
        if state.was_iconic
            && placement.showCmd != SW_SHOWMINIMIZED.0 as u32
            && !ShowWindowAsync(hwnd, SW_MINIMIZE).as_bool()
        {
            tracing::warn!(
                hwnd = hwnd.0 as isize,
                "ShowWindowAsync(SW_MINIMIZE) restore failed"
            );
            return false;
        } else if state.was_zoomed
            && !state.was_iconic
            && placement.showCmd != SW_SHOWMAXIMIZED.0 as u32
            && !ShowWindowAsync(hwnd, SW_MAXIMIZE).as_bool()
        {
            tracing::warn!(
                hwnd = hwnd.0 as isize,
                "ShowWindowAsync(SW_MAXIMIZE) restore failed"
            );
            return false;
        }
        // Unconditionally post the original z-order band via SWP_ASYNCWINDOWPOS.
        // Checking GetWindowLongPtrW(GWL_EXSTYLE) first races with an earlier
        // queued SWP_ASYNCWINDOWPOS(HWND_TOPMOST) on a delayed cross-thread
        // window: if the target thread has not processed the attach yet, the
        // ex-style still reads non-topmost and skipping HWND_NOTOPMOST would
        // leave the window stuck topmost once the thread resumes.
        let insert_after = if state.was_topmost {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        if let Err(e) = SetWindowPos(
            hwnd,
            Some(insert_after),
            0,
            0,
            0,
            0,
            SWP_ASYNCWINDOWPOS | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        ) {
            tracing::warn!(error = %e, hwnd = hwnd.0 as isize, "async topmost SetWindowPos restore failed");
            return false;
        }
        true
    }
}

/// Asynchronously clear `WS_EX_TOPMOST` (`HWND_NOTOPMOST`) without moving,
/// resizing, or activating `hwnd` (used when an `always_on_top` docked window
/// is undocked via drag-away or external maximize).
pub fn clear_window_topmost_async(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    // SAFETY: `hwnd` is null-checked and validated with `IsWindow`; `SetWindowPos`
    // uses `SWP_ASYNCWINDOWPOS | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE`.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return false;
        }
        if let Err(e) = SetWindowPos(
            hwnd,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_ASYNCWINDOWPOS | SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        ) {
            tracing::warn!(
                error = %e,
                hwnd = hwnd.0 as isize,
                "async HWND_NOTOPMOST clear failed on undock"
            );
            return false;
        }
        true
    }
}

/// Non-blocking snapshot of a live window's DWM visible frame, show-state
/// (`IsZoomed`, `IsIconic`, `IsWindowVisible`), and z-order topmost flag
/// (`WS_EX_TOPMOST`).
///
/// Returns `None` if `hwnd` is null, no longer a valid window, or its visible
/// frame cannot be read cleanly.
pub fn observe_window_state(hwnd: HWND) -> Option<crate::core::dock::ObservedWindowState> {
    if hwnd.0.is_null() {
        return None;
    }
    // SAFETY: `hwnd` is null-checked and validated with `IsWindow` before read-only queries.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        let visible = read_visible_frame(hwnd).ok()?;
        let is_zoomed = IsZoomed(hwnd).as_bool();
        let is_iconic = IsIconic(hwnd).as_bool();
        let is_visible = IsWindowVisible(hwnd).as_bool();
        let is_topmost = (GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0) != 0;
        Some(
            crate::core::dock::ObservedWindowState::new(visible, is_zoomed, is_iconic, is_topmost)
                .with_visibility(is_visible),
        )
    }
}

/// Result of probing whether a window is currently inside an interactive Win32
/// move/size modal loop via `GetGUIThreadInfo`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveSizeProbe {
    /// Target thread reports `GUI_INMOVESIZE` with `hwndMoveSize == hwnd`.
    Active,
    /// Target thread is reachable and reports no active move/size loop on `hwnd`.
    Inactive,
    /// `GetWindowThreadProcessId` or `GetGUIThreadInfo` failed (e.g., UIPI or
    /// destroyed window); callers must use the mouse-button + static-frame fallback.
    Unavailable,
}

/// Non-blocking native probe for whether `hwnd` is currently in a user
/// move/size loop (`GetWindowThreadProcessId` + `GetGUIThreadInfo`).
pub fn probe_window_movesize(hwnd: HWND) -> MoveSizeProbe {
    if hwnd.0.is_null() {
        return MoveSizeProbe::Unavailable;
    }
    // SAFETY: `hwnd` is null-checked; `GetWindowThreadProcessId` and
    // `GetGUIThreadInfo` operate on local aligned structs and take no escaping pointers.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return MoveSizeProbe::Unavailable;
        }
        let tid = GetWindowThreadProcessId(hwnd, None);
        if tid == 0 {
            return MoveSizeProbe::Unavailable;
        }
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut info).is_err() {
            return MoveSizeProbe::Unavailable;
        }
        let in_movesize = (info.flags & GUI_INMOVESIZE).0 != 0 && info.hwndMoveSize == hwnd;
        if in_movesize {
            MoveSizeProbe::Active
        } else {
            MoveSizeProbe::Inactive
        }
    }
}

/// Non-blocking check whether the primary left mouse button is currently held
/// down (`GetAsyncKeyState(VK_LBUTTON)`). Used as part of the UIPI fallback
/// when `GetGUIThreadInfo` is unavailable.
pub fn is_left_mouse_button_down() -> bool {
    // SAFETY: `GetAsyncKeyState` takes a plain integer virtual-key code.
    unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0 }
}

/// Non-blocking snapshot of `(is_window, is_visible, is_iconic)` for delayed
/// minimize/restore verification.
pub fn probe_window_visibility(hwnd: HWND) -> (bool, bool, bool) {
    if hwnd.0.is_null() {
        return (false, false, false);
    }
    // SAFETY: `IsWindow`, `IsWindowVisible`, and `IsIconic` take `hwnd` by value.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return (false, false, false);
        }
        (
            true,
            IsWindowVisible(hwnd).as_bool(),
            IsIconic(hwnd).as_bool(),
        )
    }
}
