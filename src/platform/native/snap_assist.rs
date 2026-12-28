//! Snap Assist floating picker window and DWM live thumbnails (Layer 2).
//!
//! ## Thread ownership
//! - `ASSIST_STATE` and `ASSIST_PENDING_CLICK` (`thread_local!`): owned exclusively by
//!   `zoneflow-native`, shared lock-free between `assist_wndproc` and `NativeLoop`.
//! - `ASSIST_CLASS_ONCE` (`std::sync::Once`): registers `ASSIST_CLASS` once on
//!   `zoneflow-native` before `CreateWindowExW`.

use super::{cursor_pos, escape_down, truncate_label, NativeLoop, VK_LBUTTON};
use crate::core::contracts::commands::{Command, CommandPayload};
use crate::core::engine_core::Rect;
use std::cell::RefCell;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmQueryThumbnailSourceSize, DwmRegisterThumbnail, DwmSetWindowAttribute,
    DwmUnregisterThumbnail, DwmUpdateThumbnailProperties, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_VISIBLE,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, FrameRect, GetStockObject,
    InvalidateRect, SelectObject, SetBkMode, SetTextColor, TextOutW, DEFAULT_GUI_FONT, HGDIOBJ,
    PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetWindowRect, KillTimer, RegisterClassW, SetTimer,
    SetWindowPos, ShowWindow, HWND_TOPMOST, MA_NOACTIVATE, SWP_NOACTIVATE, SW_HIDE,
    SW_SHOWNOACTIVATE, WM_DESTROY, WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WM_PAINT, WM_TIMER, WNDCLASSW,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

const ASSIST_CLASS: PCWSTR = w!("ZoneFlow.Assist.7f3a9b7c");
const TIMER_SNAP_ASSIST: usize = 3;
/// Snap-assist auto-hide delay (Windows parity: 4 s).
const ASSIST_HIDE_MS: u32 = 4000;
/// Snap-assist card geometry (client pixels): thumbnail area on top,
/// title strip below it, padding around the grid.
pub(super) const ASSIST_CARD_W: i32 = 176;
pub(super) const ASSIST_CARD_H: i32 = 132;
pub(super) const ASSIST_PAD: i32 = 10;
pub(super) const ASSIST_GAP: i32 = 8;
pub(super) const ASSIST_THUMB_INSET: i32 = 6;
pub(super) const ASSIST_TITLE_H: i32 = 22;

/// One snap-assist candidate window (worker → native): the window to
/// offer for the empty target zone, with display strings for its card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssistCandidate {
    pub hwnd: isize,
    pub exe_name: String,
    pub title: String,
}

/* ========================= snap-assist layout (pure) ====================== */

/// Grid shape for `count` assist cards: up to 6 in a row, wrapping to
/// 2 rows when the single row would exceed the work-area width. Pure
/// so the wrap math is unit-testable. Returns `(cols, rows, win_w,
/// win_h)` in client pixels.
pub(super) fn assist_layout(count: usize, work: Rect) -> (usize, usize, i32, i32) {
    if count == 0 {
        return (0, 0, 0, 0);
    }
    let mut cols = count.min(6);
    let width_for = |cols: usize| -> i32 {
        ASSIST_PAD * 2 + cols as i32 * ASSIST_CARD_W + (cols as i32 - 1).max(0) * ASSIST_GAP
    };
    if count > 1 && width_for(cols) > work.w {
        cols = count.div_ceil(2);
    }
    let rows = count.div_ceil(cols);
    let win_w = width_for(cols);
    let win_h =
        ASSIST_PAD * 2 + rows as i32 * ASSIST_CARD_H + (rows as i32 - 1).max(0) * ASSIST_GAP;
    (cols, rows, win_w, win_h)
}

/// Card rectangles (client coordinates) for `count` candidates under
/// the [`assist_layout`] grid. Pure.
pub(super) fn assist_card_rects(count: usize, work: Rect) -> Vec<Rect> {
    let (cols, _rows, _w, _h) = assist_layout(count, work);
    if cols == 0 {
        return Vec::new();
    }
    (0..count)
        .map(|i| {
            let col = (i % cols) as i32;
            let row = (i / cols) as i32;
            Rect {
                x: ASSIST_PAD + col * (ASSIST_CARD_W + ASSIST_GAP),
                y: ASSIST_PAD + row * (ASSIST_CARD_H + ASSIST_GAP),
                w: ASSIST_CARD_W,
                h: ASSIST_CARD_H,
            }
        })
        .collect()
}

/// Thumbnail destination rect inside a card (client coordinates): the
/// card border and title strip stay OUTSIDE this rect so GDI painting
/// never fights the DWM thumbnail surface. Pure.
pub(super) fn assist_thumb_rect(card: Rect) -> Rect {
    Rect {
        x: card.x + ASSIST_THUMB_INSET,
        y: card.y + ASSIST_THUMB_INSET,
        w: (card.w - 2 * ASSIST_THUMB_INSET).max(1),
        h: (card.h - 2 * ASSIST_THUMB_INSET - ASSIST_TITLE_H).max(1),
    }
}

/// Assist window rect (screen coordinates): centered in the target
/// zone, then shifted to stay inside the work area (pinned to the
/// work-area origin on any axis where the window is larger). Pure.
pub(super) fn assist_window_rect(target: Rect, win_w: i32, win_h: i32, work: Rect) -> Rect {
    let centered_x = target.x + (target.w - win_w) / 2;
    let centered_y = target.y + (target.h - win_h) / 2;
    let x = if win_w <= work.w {
        centered_x.clamp(work.x, work.x + work.w - win_w)
    } else {
        work.x
    };
    let y = if win_h <= work.h {
        centered_y.clamp(work.y, work.y + work.h - win_h)
    } else {
        work.y
    };
    Rect {
        x,
        y,
        w: win_w,
        h: win_h,
    }
}

/// Hit-test a client-coordinate point against the card rects. Pure.
pub(super) fn assist_hit_test(cards: &[Rect], x: i32, y: i32) -> Option<usize> {
    cards
        .iter()
        .position(|c| x >= c.x && x < c.x + c.w && y >= c.y && y < c.y + c.h)
}

/// Click-outside arming: the assist starts disarmed and arms only once
/// an LMB-up state has been observed post-show (so the release click
/// that ended the drag cannot dismiss it). Pure.
pub(super) fn assist_arm_update(armed: bool, lmb_down: bool) -> bool {
    armed || !lmb_down
}

/// Armed + fresh LMB down-edge with the cursor outside the assist rect
/// dismisses. Pure.
pub(super) fn assist_should_hide_on_click(
    armed: bool,
    prev_lmb_down: bool,
    lmb_down: bool,
    cursor_inside: bool,
) -> bool {
    armed && lmb_down && !prev_lmb_down && !cursor_inside
}

/// Esc down-edge while visible dismisses. Pure.
pub(super) fn assist_should_hide_on_esc(
    visible: bool,
    prev_esc_down: bool,
    esc_down: bool,
) -> bool {
    visible && esc_down && !prev_esc_down
}

/* ============================ payload queue ============================== */

/* ========================= snap assist window =========================== */

/// Snap-assist window state (native thread only, thread-local like
/// `PENDING`): the wndproc and the `NativeLoop` methods share it
/// without locks. `thumbs[i]` is `None` for text-only cards (zero/small
/// source size or registration failure).
struct AssistState {
    hwnd: isize,
    candidates: Vec<AssistCandidate>,
    target_zone: i32,
    cards: Vec<Rect>,
    /// Live DWM thumbnail handles (raw `HTHUMBNAIL` values — windows
    /// 0.62 exposes them as `isize`); `None` = text-only card.
    thumbs: Vec<Option<isize>>,
    visible: bool,
    armed: bool,
    prev_lmb_down: bool,
    prev_esc_down: bool,
    deadline: Option<Instant>,
}

impl Default for AssistState {
    fn default() -> Self {
        Self {
            hwnd: 0,
            candidates: Vec::new(),
            target_zone: -1,
            cards: Vec::new(),
            thumbs: Vec::new(),
            visible: false,
            armed: false,
            prev_lmb_down: false,
            prev_esc_down: false,
            deadline: None,
        }
    }
}

thread_local! {
    static ASSIST_STATE: RefCell<AssistState> = RefCell::new(AssistState::default());
    /// `(hwnd, target_zone)` chosen by a thumbnail click in the wndproc;
    /// drained by the run-loop tick, which sends the `MoveWindow`.
    static ASSIST_PENDING_CLICK: RefCell<Option<(isize, i32)>> = const { RefCell::new(None) };
}

/// Unregister every live thumbnail handle (hide/replace/shutdown).
/// Caller holds the state borrow.
fn assist_unregister_thumbs(state: &mut AssistState) {
    for thumb in state.thumbs.iter_mut().flatten() {
        // SAFETY: `thumb` was registered by `assist_update_thumbnails`
        // against this thread's assist window and is unregistered
        // exactly once here (the slot is cleared right after).
        unsafe {
            let _ = DwmUnregisterThumbnail(*thumb);
        }
    }
    state.thumbs.clear();
}

/// Hide the assist window: kill the auto-hide timer, unregister every
/// thumbnail, hide. Idempotent; safe from the wndproc (try-borrow).
pub(super) fn assist_hide() {
    ASSIST_STATE.with(|cell| {
        let Ok(mut state) = cell.try_borrow_mut() else {
            return;
        };
        assist_hide_locked(&mut state);
    });
}

fn assist_hide_locked(state: &mut AssistState) {
    if state.hwnd != 0 {
        let hwnd = HWND(state.hwnd as *mut _);
        // SAFETY: `state.hwnd` is our assist window on this thread;
        // KillTimer/ShowWindow take no caller pointers and tolerate an
        // already-hidden window.
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_SNAP_ASSIST);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
    assist_unregister_thumbs(state);
    state.visible = false;
    state.armed = false;
    state.deadline = None;
}

/// Register (once) and update every candidate thumbnail: dest rect =
/// the card's thumbnail rect (client coords), source = the full source
/// window (client-area-only off). Zero/small source sizes and
/// registration failures leave a text-only card. Caller holds the
/// state borrow.
fn assist_update_thumbnails(state: &mut AssistState) {
    if state.hwnd == 0 {
        return;
    }
    let dest_hwnd = HWND(state.hwnd as *mut _);
    if state.thumbs.len() != state.candidates.len() {
        state.thumbs = vec![None; state.candidates.len()];
    }
    for i in 0..state.candidates.len() {
        let src = HWND(state.candidates[i].hwnd as *mut _);
        if state.thumbs[i].is_none() {
            // SAFETY: both HWNDs are live window handles (dest is our
            // assist window; src came from the worker's enumeration
            // moments ago).
            match unsafe { DwmRegisterThumbnail(dest_hwnd, src) } {
                Ok(handle) => state.thumbs[i] = Some(handle),
                Err(e) => {
                    tracing::debug!(error = %e, hwnd = state.candidates[i].hwnd, "snap assist thumbnail registration failed; text-only card");
                    continue;
                }
            }
        }
        let Some(thumb) = state.thumbs[i] else {
            continue;
        };
        // SAFETY: `thumb` is a live handle registered above; the
        // returned SIZE is a plain by-value struct.
        let queried = unsafe { DwmQueryThumbnailSourceSize(thumb) };
        let size = queried.unwrap_or_default();
        if size.cx < 8 || size.cy < 8 {
            // Zero/small source: text-only fallback for this card.
            tracing::debug!(
                hwnd = state.candidates[i].hwnd,
                "snap assist thumbnail source too small; text-only card"
            );
            // SAFETY: `thumb` is a live handle registered above.
            unsafe {
                let _ = DwmUnregisterThumbnail(thumb);
            }
            state.thumbs[i] = None;
            continue;
        }
        let Some(card) = state.cards.get(i).copied() else {
            continue;
        };
        let dest = assist_thumb_rect(card);
        let props = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_OPACITY,
            rcDestination: windows::Win32::Foundation::RECT {
                left: dest.x,
                top: dest.y,
                right: dest.x + dest.w,
                bottom: dest.y + dest.h,
            },
            rcSource: windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: size.cx,
                bottom: size.cy,
            },
            opacity: 255,
            fVisible: true.into(),
            fSourceClientAreaOnly: false.into(),
        };
        // SAFETY: `thumb` is live; `props` is a local matching the
        // DWM_THUMBNAIL_PROPERTIES contract for the call's duration.
        if let Err(e) = unsafe { DwmUpdateThumbnailProperties(thumb, &props) } {
            tracing::debug!(error = %e, hwnd = state.candidates[i].hwnd, "snap assist thumbnail update failed");
        }
    }
}

/// Paint the assist cards (GDI): background, card fills/borders, and
/// titles. Borders and titles are drawn OUTSIDE the thumbnail dest
/// rects; text-only cards also get their title inside the thumb rect.
/// Thumbnail surfaces are (re)applied afterwards.
fn assist_paint(hwnd: HWND) {
    // Snapshot what painting needs, then drop the borrow before the
    // thumbnail update (which mutates the same state).
    struct PaintSnapshot {
        candidates: Vec<AssistCandidate>,
        cards: Vec<Rect>,
        thumb_ok: Vec<bool>,
        win_w: i32,
        win_h: i32,
    }
    let snapshot: Option<PaintSnapshot> = ASSIST_STATE.with(|cell| {
        let Ok(state) = cell.try_borrow() else {
            return None;
        };
        if state.hwnd == 0 || state.candidates.is_empty() {
            return None;
        }
        // Client size from the window rect (the window has no frame).
        let mut wr = windows::Win32::Foundation::RECT::default();
        // SAFETY: `hwnd` is the assist window; `wr` is a local out-param.
        let (w, h) = match unsafe { GetWindowRect(hwnd, &mut wr) } {
            Ok(()) => (wr.right - wr.left, wr.bottom - wr.top),
            Err(_) => (0, 0),
        };
        let thumb_ok: Vec<bool> = state.thumbs.iter().map(|t| t.is_some()).collect();
        Some(PaintSnapshot {
            candidates: state.candidates.clone(),
            cards: state.cards.clone(),
            thumb_ok,
            win_w: w,
            win_h: h,
        })
    });
    let Some(PaintSnapshot {
        candidates,
        cards,
        thumb_ok,
        win_w,
        win_h,
    }) = snapshot
    else {
        return;
    };
    if win_w <= 0 || win_h <= 0 {
        return;
    }
    // SAFETY: `hwnd` is our assist window; `ps` is a local PAINTSTRUCT
    // filled by BeginPaint and consumed by EndPaint below. All GDI
    // handles created here are deleted before returning.
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        if hdc.is_invalid() {
            return;
        }
        let bg = CreateSolidBrush(COLORREF(0x0026_1C18));
        let card_fill = CreateSolidBrush(COLORREF(0x0038_2A24));
        let border = CreateSolidBrush(COLORREF(0x00FE_A86E));
        let full = windows::Win32::Foundation::RECT {
            left: 0,
            top: 0,
            right: win_w,
            bottom: win_h,
        };
        let _ = FillRect(hdc, &full, bg);
        let font = GetStockObject(DEFAULT_GUI_FONT);
        let old_font = if font.is_invalid() {
            HGDIOBJ::default()
        } else {
            SelectObject(hdc, font)
        };
        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, COLORREF(0x00FF_FFFF));
        for (i, card) in cards.iter().enumerate() {
            let card_rect = windows::Win32::Foundation::RECT {
                left: card.x,
                top: card.y,
                right: card.x + card.w,
                bottom: card.y + card.h,
            };
            let _ = FillRect(hdc, &card_rect, card_fill);
            let _ = FrameRect(hdc, &card_rect, border);
            let label = candidates
                .get(i)
                .map(|c| {
                    if c.title.is_empty() {
                        c.exe_name.clone()
                    } else {
                        c.title.clone()
                    }
                })
                .unwrap_or_default();
            let text: Vec<u16> = truncate_label(&label, 24).encode_utf16().collect();
            let thumb = assist_thumb_rect(*card);
            let has_thumb = thumb_ok.get(i).copied().unwrap_or(false);
            if !has_thumb {
                // Text-only card: title inside the thumb area too.
                let _ = TextOutW(hdc, thumb.x + 4, thumb.y + 4, &text);
            }
            let _ = TextOutW(
                hdc,
                card.x + ASSIST_THUMB_INSET,
                card.y + card.h - ASSIST_TITLE_H + 2,
                &text,
            );
        }
        if !old_font.is_invalid() {
            let _ = SelectObject(hdc, old_font);
        }
        let _ = DeleteObject(bg.into());
        let _ = DeleteObject(card_fill.into());
        let _ = DeleteObject(border.into());
        let _ = EndPaint(hwnd, &ps);
    }
    // (Re)apply thumbnail surfaces under the freshly painted cards.
    ASSIST_STATE.with(|cell| {
        if let Ok(mut state) = cell.try_borrow_mut() {
            assist_update_thumbnails(&mut state);
        }
    });
}

/// Snap-assist window callback: no-activate guard, card painting,
/// thumbnail click → pending `MoveWindow`, auto-hide timer.
unsafe extern "system" fn assist_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_PAINT => {
            assist_paint(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_SNAP_ASSIST => {
            assist_hide();
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lp.0 & 0xffff) as i16 as i32;
            let y = ((lp.0 >> 16) & 0xffff) as i16 as i32;
            let chosen = ASSIST_STATE.with(|cell| {
                let Ok(state) = cell.try_borrow() else {
                    return None;
                };
                assist_hit_test(&state.cards, x, y)
                    .and_then(|i| state.candidates.get(i))
                    .map(|c| (c.hwnd, state.target_zone))
            });
            if let Some(click) = chosen {
                ASSIST_PENDING_CLICK.with(|cell| {
                    if let Ok(mut pending) = cell.try_borrow_mut() {
                        *pending = Some(click);
                    }
                });
                assist_hide();
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            assist_hide();
            LRESULT(0)
        }
        _ => {
            // SAFETY: all arguments are the ones Windows passed to this callback.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
    }
}

impl NativeLoop {
    /// Create the snap-assist window on first use: a regular (NOT
    /// layered) topmost popup so DWM thumbnails can render into it,
    /// with rounded corners on Win11. The class is registered lazily
    /// here on the native thread.
    fn ensure_assist_window(&mut self) -> bool {
        if !self.assist.is_invalid() {
            return true;
        }
        // SAFETY: GetModuleHandleW(None) returns the current module's
        // HINSTANCE or an error; no caller pointers are involved.
        let hinstance = match unsafe { GetModuleHandleW(None) } {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(error = %e, "snap assist: GetModuleHandleW failed");
                return false;
            }
        };
        static ASSIST_CLASS_ONCE: std::sync::Once = std::sync::Once::new();
        ASSIST_CLASS_ONCE.call_once(|| {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(assist_wndproc),
                hInstance: hinstance.into(),
                lpszClassName: ASSIST_CLASS,
                ..Default::default()
            };
            // SAFETY: `wc` is a local, correctly initialized WNDCLASSW
            // whose lpszClassName points to a 'static wide literal.
            let atom = unsafe { RegisterClassW(&wc) };
            if atom == 0 {
                // SAFETY: GetLastError reads thread-local error state.
                let err = unsafe { windows::Win32::Foundation::GetLastError() };
                if err.0 != 1410 {
                    tracing::warn!(error = ?err, "snap assist class registration failed");
                }
            }
        });
        // SAFETY: ASSIST_CLASS was registered above; all coordinates are
        // by value. The window starts hidden and is positioned/shown
        // with SWP_NOACTIVATE + SW_SHOWNOACTIVATE on first show.
        match unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                ASSIST_CLASS,
                w!(""),
                WS_POPUP,
                0,
                0,
                10,
                10,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
        } {
            Ok(h) => {
                // Win11 rounded corners + shadow (no-op pre-Win11).
                let mut pref: i32 = 2; // DWMWCP_ROUND
                                       // SAFETY: `h` is the window just created; `pref` is a
                                       // local i32 matching the DWORD the attribute expects.
                unsafe {
                    let _ = DwmSetWindowAttribute(
                        h,
                        DWMWA_WINDOW_CORNER_PREFERENCE,
                        &mut pref as *mut _ as *mut _,
                        std::mem::size_of::<i32>() as u32,
                    );
                }
                self.assist = h;
                ASSIST_STATE.with(|cell| {
                    if let Ok(mut state) = cell.try_borrow_mut() {
                        state.hwnd = h.0 as isize;
                    }
                });
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "snap assist window creation failed");
                false
            }
        }
    }

    /// Show the snap assist centered in `target_rect` (the empty zone):
    /// replace any previous candidate set (unregistering its
    /// thumbnails first), position without activation, show
    /// no-activate, (re)start the 4 s auto-hide timer, and register
    /// the live thumbnails.
    pub(super) fn show_snap_assist(
        &mut self,
        _anchor: Rect,
        target_zone: i32,
        target_rect: Rect,
        candidates: Vec<AssistCandidate>,
    ) {
        if candidates.is_empty() || !self.ensure_assist_window() {
            tracing::warn!(
                candidates = candidates.len(),
                "snap assist show aborted (empty candidates or window creation failed)"
            );
            return;
        }
        let cards = assist_card_rects(candidates.len(), self.work);
        let (_cols, _rows, win_w, win_h) = assist_layout(candidates.len(), self.work);
        let win = assist_window_rect(target_rect, win_w, win_h, self.work);
        let lmb_down = unsafe { (GetAsyncKeyState(VK_LBUTTON) as u16 & 0x8000) != 0 };
        ASSIST_STATE.with(|cell| {
            if let Ok(mut state) = cell.try_borrow_mut() {
                assist_unregister_thumbs(&mut state);
                state.candidates = candidates;
                state.target_zone = target_zone;
                state.cards = cards;
                state.thumbs = Vec::new();
                state.visible = true;
                state.armed = false;
                state.prev_lmb_down = lmb_down;
                state.prev_esc_down = false;
                state.deadline =
                    Some(Instant::now() + Duration::from_millis(ASSIST_HIDE_MS as u64));
            }
        });
        // SAFETY: `self.assist` is a valid window created on this
        // thread; all coordinates are by value.
        unsafe {
            let _ = SetWindowPos(
                self.assist,
                Some(HWND_TOPMOST),
                win.x,
                win.y,
                win.w,
                win.h,
                SWP_NOACTIVATE,
            );
            let _ = ShowWindow(self.assist, SW_SHOWNOACTIVATE);
            let _ = KillTimer(Some(self.assist), TIMER_SNAP_ASSIST);
            let timer_id = SetTimer(Some(self.assist), TIMER_SNAP_ASSIST, ASSIST_HIDE_MS, None);
            if timer_id == 0 {
                // The tick deadline still hides it; log so a stuck
                // assist is diagnosable.
                tracing::warn!("snap assist SetTimer failed; tick deadline remains as backstop");
            }
        }
        ASSIST_STATE.with(|cell| {
            if let Ok(mut state) = cell.try_borrow_mut() {
                assist_update_thumbnails(&mut state);
            }
        });
        // SAFETY: `self.assist` is valid; None rect = whole client area.
        unsafe {
            let _ = InvalidateRect(Some(self.assist), None, true);
        }
    }

    /// Hide the snap assist (timer killed, thumbnails unregistered).
    pub(super) fn hide_snap_assist(&mut self) {
        assist_hide();
    }

    /// Per-tick snap-assist housekeeping: forward a thumbnail click as
    /// `MoveWindow`, arm on the first observed LMB-up, dismiss on an
    /// armed outside click edge / Esc edge / deadline expiry.
    pub(super) fn tick_snap_assist(&mut self, cmd_tx: &mpsc::Sender<Command>) {
        let click = ASSIST_PENDING_CLICK.with(|cell| {
            cell.try_borrow_mut()
                .ok()
                .and_then(|mut pending| pending.take())
        });
        if let Some((hwnd, zone_id)) = click {
            let (reply, _) = oneshot::channel();
            if let Err(e) = cmd_tx.send(Command {
                payload: CommandPayload::MoveWindow {
                    hwnd,
                    zone_id,
                    from_assist: true,
                },
                reply,
            }) {
                tracing::warn!(error = %e, "failed to forward snap-assist click to worker");
            }
        }
        let lmb_down = unsafe { (GetAsyncKeyState(VK_LBUTTON) as u16 & 0x8000) != 0 };
        let esc_down = escape_down();
        let (cursor_x, cursor_y) = cursor_pos();
        let should_hide = ASSIST_STATE.with(|cell| {
            let Ok(mut state) = cell.try_borrow_mut() else {
                return false;
            };
            if !state.visible {
                return false;
            }
            let prev_lmb_down = state.prev_lmb_down;
            state.armed = assist_arm_update(state.armed, lmb_down);
            let expired = state.deadline.is_some_and(|d| Instant::now() >= d);
            let esc_hide = assist_should_hide_on_esc(state.visible, state.prev_esc_down, esc_down);
            state.prev_lmb_down = lmb_down;
            state.prev_esc_down = esc_down;
            if expired || esc_hide {
                return true;
            }
            if state.armed && lmb_down && !prev_lmb_down {
                // Fresh LMB edge while armed: dismiss only when the
                // cursor is outside the assist window rect (screen
                // coords). Clicks inside land on cards (wndproc) or
                // padding (ignored).
                let mut wr = windows::Win32::Foundation::RECT::default();
                let inside = state.hwnd != 0
                    && unsafe { GetWindowRect(HWND(state.hwnd as *mut _), &mut wr).is_ok() }
                    && cursor_x >= wr.left
                    && cursor_x < wr.right
                    && cursor_y >= wr.top
                    && cursor_y < wr.bottom;
                return assist_should_hide_on_click(state.armed, prev_lmb_down, lmb_down, inside);
            }
            false
        });
        if should_hide {
            assist_hide();
        }
    }
}
