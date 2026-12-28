//! Native main-thread lifecycle (architecture §3.4 / §3.6 / §3.7).
//!
//! The main thread owns **all** Win32 windows: the hidden message-only wake-up
//! window, the layered drag overlay, the tray icon and the global hotkey
//! manager. It runs a single `MsgWaitForMultipleObjectsEx` loop with a variable
//! timeout (150 ms idle gesture detection → 16 ms active drag tracking) and a
//! manual-reset shutdown event as handle 0.

use crate::config::AppConfig;
use crate::contracts::commands::{ApiError, Command, CommandPayload, TrayMenuState};
use crate::contracts::dto::RectDto;
use crate::engine_core::Rect;
use crate::host::{DirtyIntent, UiEvent, View};
use crate::system::{Action, HotkeyFailures, System};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc as tokio_mpsc, oneshot, watch};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, COLORREF, HANDLE, HWND, LPARAM, LRESULT, POINT, SIZE, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmQueryThumbnailSourceSize, DwmRegisterThumbnail, DwmSetWindowAttribute,
    DwmUnregisterThumbnail, DwmUpdateThumbnailProperties, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_VISIBLE,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateCompatibleDC, CreateDIBSection, CreateSolidBrush, DeleteDC, DeleteObject,
    EndPaint, FillRect, FrameRect, GetStockObject, InvalidateRect, SelectObject, SetBkMode,
    SetTextColor, TextOutW, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    BLENDFUNCTION, DEFAULT_GUI_FONT, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, PAINTSTRUCT,
    TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::SetEvent;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClassNameW, GetCursorInfo,
    GetCursorPos, GetLayeredWindowAttributes, GetSystemMetrics, GetWindow, GetWindowLongPtrW,
    GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, KillTimer,
    LoadCursorW, MsgWaitForMultipleObjectsEx, PeekMessageW, PostMessageW, PostQuitMessage,
    RegisterClassW, SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, TranslateMessage, UpdateLayeredWindow, CURSORINFO, EVENT_OBJECT_SHOW,
    EVENT_SYSTEM_MOVESIZESTART, GWL_EXSTYLE, GWL_STYLE, GW_OWNER, HCURSOR, HWND_MESSAGE,
    HWND_TOPMOST, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE,
    LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, MA_NOACTIVATE, MSG, MWMO_INPUTAVAILABLE,
    OBJID_WINDOW, PM_REMOVE, QS_ALLINPUT, SM_CXDRAG, SM_CYDRAG, SWP_NOACTIVATE, SW_HIDE, SW_SHOW,
    SW_SHOWNOACTIVATE, ULW_ALPHA, UPDATE_LAYERED_WINDOW_FLAGS, WINDOW_EX_STYLE, WINDOW_STYLE,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_DESTROY, WM_LBUTTONDOWN,
    WM_MOUSEACTIVATE, WM_PAINT, WM_QUIT, WM_TIMER, WNDCLASSW, WS_CHILD, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const CLASS: PCWSTR = w!("ZoneFlow.MsgHost.7f3a9b7c");
const OVERLAY_CLASS: PCWSTR = w!("ZoneFlow.Overlay.7f3a9b7c");
const HUD_CLASS: PCWSTR = w!("ZoneFlow.Hud.7f3a9b7c");
const ASSIST_CLASS: PCWSTR = w!("ZoneFlow.Assist.7f3a9b7c");
const WM_WAKE: u32 = WM_APP + 1;
const WM_STOP: u32 = WM_APP + 2;
const TIMER_SAFETY_DRAIN: usize = 1;
const TIMER_PROFILE_HUD: usize = 2;
const TIMER_SNAP_ASSIST: usize = 3;
/// Snap-assist auto-hide delay (Windows parity: 4 s).
const ASSIST_HIDE_MS: u32 = 4000;
/// Snap-assist card geometry (client pixels): thumbnail area on top,
/// title strip below it, padding around the grid.
const ASSIST_CARD_W: i32 = 176;
const ASSIST_CARD_H: i32 = 132;
const ASSIST_PAD: i32 = 10;
const ASSIST_GAP: i32 = 8;
const ASSIST_THUMB_INSET: i32 = 6;
const ASSIST_TITLE_H: i32 = 22;
/// Profile HUD size (F5): small layered preview at the bottom-centre of
/// the work area, auto-hidden after 1500 ms.
const HUD_W: i32 = 220;
const HUD_H: i32 = 110;
const HUD_HIDE_MS: u32 = 1500;
/// How long zones stay flashed on a profile switch (Feature A).
const FLASH_MS: u64 = 500;
/// Alpha applied to the dragged window while transparency is on.
const DRAG_TRANSPARENT_ALPHA: u8 = 160;
const IDLE_MS: u32 = 150;
const ACTIVE_MS: u32 = 16;
const QUEUE_CAP: usize = 256;
const VK_CONTROL: i32 = 0x11;
const VK_SHIFT: i32 = 0x10;
const VK_MENU: i32 = 0x12;
const VK_LBUTTON: i32 = 0x01;
const VK_RBUTTON: i32 = 0x02;
const VK_MBUTTON: i32 = 0x04;
const VK_ESCAPE: i32 = 0x1B;

/// Drag-snap trigger options (F1), mirrored from `Settings` by the worker
/// via `NativeMessage::SetDragSnapOptions`. The default reproduces the
/// historical Ctrl+drag behaviour exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DragSnapOptions {
    pub modifier_vk: i32,
    pub right_click: bool,
    pub always: bool,
    /// F4 (Pass 3): restore the cached pre-snap size at drag start
    /// (`EVENT_SYSTEM_MOVESIZESTART`). Mirrors
    /// `Settings.restore_unsnap_size` (default true).
    pub restore_unsnap_size: bool,
    /// Make the dragged window translucent during the drag. Mirrors
    /// `Settings.drag_transparent_window` (default false).
    pub drag_transparent: bool,
}

impl Default for DragSnapOptions {
    fn default() -> Self {
        Self {
            modifier_vk: VK_CONTROL,
            right_click: false,
            always: false,
            restore_unsnap_size: true,
            drag_transparent: false,
        }
    }
}

impl DragSnapOptions {
    /// Derive from authoritative Settings (Ctrl=VK_CONTROL, Shift=VK_SHIFT,
    /// Alt=VK_MENU).
    pub fn from_settings(settings: &crate::config::Settings) -> Self {
        let modifier_vk = match settings.drag_snap_modifier {
            crate::config::DragSnapModifier::Ctrl => VK_CONTROL,
            crate::config::DragSnapModifier::Shift => VK_SHIFT,
            crate::config::DragSnapModifier::Alt => VK_MENU,
        };
        Self {
            modifier_vk,
            right_click: settings.drag_snap_right_click,
            always: settings.drag_snap_always,
            restore_unsnap_size: settings.restore_unsnap_size,
            drag_transparent: settings.drag_transparent_window,
        }
    }
}

/// Saved state of a window made transparent for a drag (Feature B).
/// Restored on End/Cancel/EscapeCancel and on shutdown/finish. For a
/// window that was already layered, the full previous layered attributes
/// (colorkey + alpha + flags) are saved and restored, so a window layered
/// via color key or mixed flags comes back exactly as it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DragTransparency {
    hwnd: isize,
    was_layered: bool,
    prev_colorkey: u32,
    prev_alpha: u8,
    prev_flags: u32,
}

/// Pure: flash deadline for a flash starting at `now` (Feature A).
fn flash_deadline(now: Instant) -> Instant {
    now + Duration::from_millis(FLASH_MS)
}

/// Pure: should a flash hide on this tick? Only once its deadline has
/// passed AND no gesture is active (a drag owns the overlay).
fn flash_should_hide(flash_until: Option<Instant>, now: Instant, gesture_active: bool) -> bool {
    !gesture_active && matches!(flash_until, Some(until) if now >= until)
}

/// Pure: wait timeout for the run loop. Active drags poll fast; a pending
/// flash wakes at its deadline (clamped to the idle cadence) so the
/// 500 ms flash is not stretched by the 150 ms idle tick.
fn loop_timeout_ms(gesture_active: bool, flash_until: Option<Instant>, now: Instant) -> u32 {
    if gesture_active {
        return ACTIVE_MS;
    }
    match flash_until {
        Some(until) => {
            let remaining = until.saturating_duration_since(now).as_millis();
            (remaining as u32).clamp(1, IDLE_MS)
        }
        None => IDLE_MS,
    }
}

/// Pure: whether the dragged window may be made transparent.
fn should_make_transparent(enabled: bool, is_own: bool, elevation_blocked: bool) -> bool {
    enabled && !is_own && !elevation_blocked
}

/// Pure: exstyle with `WS_EX_LAYERED` set (apply step).
fn transparency_apply_exstyle(prev_exstyle: isize) -> isize {
    prev_exstyle | (WS_EX_LAYERED.0 as isize)
}

/// Pure: exstyle with `WS_EX_LAYERED` cleared (restore step for a window
/// that was not layered before the drag).
fn transparency_clear_exstyle(current_exstyle: isize) -> isize {
    current_exstyle & !(WS_EX_LAYERED.0 as isize)
}

/// Pure restore decision for a saved [`DragTransparency`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransparencyRestore {
    /// Window was already layered: put its previous layered attributes
    /// (colorkey + alpha + flags) back exactly.
    RestoreLayered {
        colorkey: u32,
        alpha: u8,
        flags: u32,
    },
    /// Window was not layered: clear the `WS_EX_LAYERED` bit we added.
    ClearLayered,
}

fn transparency_restore(state: &DragTransparency) -> TransparencyRestore {
    if state.was_layered {
        TransparencyRestore::RestoreLayered {
            colorkey: state.prev_colorkey,
            alpha: state.prev_alpha,
            flags: state.prev_flags,
        }
    } else {
        TransparencyRestore::ClearLayered
    }
}

/// One poll of the physical inputs the gesture machine consumes (F1).
/// `modifier_down` is whichever key `DragSnapOptions::modifier_vk` names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GestureInputs {
    pub modifier_down: bool,
    pub right_down: bool,
    pub left_down: bool,
    /// Secondary modifier for span mode (F6): Shift when the trigger is
    /// Ctrl, Ctrl when the trigger is Shift or Alt.
    pub secondary_down: bool,
    /// Middle mouse button (F6 span latch toggle edge).
    pub middle_down: bool,
    /// The current cursor is a system resize cursor (F6 guard): a resize
    /// drag must never snap.
    pub resize_cursor: bool,
}

/// Secondary (span) modifier VK for a trigger modifier VK (F6): Ctrl ->
/// Shift, Shift -> Ctrl, Alt -> Ctrl. Pure so the mapping is unit-testable.
fn secondary_vk(modifier_vk: i32) -> i32 {
    match modifier_vk {
        VK_CONTROL => VK_SHIFT,
        _ => VK_CONTROL,
    }
}

/// Native-only overlay zone payload: geometry plus a short display label.
///
/// This is an **internal native message payload**, not an HTTP endpoint,
/// workspace DTO, theme API or persisted field. The cached rectangle is used
/// for visualization and hit-testing only: on release the native side sends
/// the selected `id` to the worker, which independently resolves it against
/// authoritative state before any `MoveWindow` command is issued.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverlayZone {
    pub id: i32,
    pub rect: Rect,
    /// Short display label (may be empty). Truncated by the renderer.
    pub label: String,
}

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
fn assist_layout(count: usize, work: Rect) -> (usize, usize, i32, i32) {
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
fn assist_card_rects(count: usize, work: Rect) -> Vec<Rect> {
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
fn assist_thumb_rect(card: Rect) -> Rect {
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
fn assist_window_rect(target: Rect, win_w: i32, win_h: i32, work: Rect) -> Rect {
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
fn assist_hit_test(cards: &[Rect], x: i32, y: i32) -> Option<usize> {
    cards
        .iter()
        .position(|c| x >= c.x && x < c.x + c.w && y >= c.y && y < c.y + c.h)
}

/// Click-outside arming: the assist starts disarmed and arms only once
/// an LMB-up state has been observed post-show (so the release click
/// that ended the drag cannot dismiss it). Pure.
fn assist_arm_update(armed: bool, lmb_down: bool) -> bool {
    armed || !lmb_down
}

/// Armed + fresh LMB down-edge with the cursor outside the assist rect
/// dismisses. Pure.
fn assist_should_hide_on_click(
    armed: bool,
    prev_lmb_down: bool,
    lmb_down: bool,
    cursor_inside: bool,
) -> bool {
    armed && lmb_down && !prev_lmb_down && !cursor_inside
}

/// Esc down-edge while visible dismisses. Pure.
fn assist_should_hide_on_esc(visible: bool, prev_esc_down: bool, esc_down: bool) -> bool {
    visible && esc_down && !prev_esc_down
}

/* ============================ payload queue ============================== */

/// Messages sent from the worker (or main) to the native thread. Variants are
/// either *replaceable state notifications* (idempotent full-state refreshes)
/// or *must-not-drop events* (`Shutdown`). On overflow, older replaceable
/// notifications of the same kind are coalesced; must-not-drop events are
/// never discarded (architecture §3.4).
#[derive(Clone, Debug)]
pub enum NativeMessage {
    RebuildMenu {
        applied: String,
        selected: String,
        profiles: Vec<String>,
        enabled: bool,
    },
    SetToggleLabel {
        enabled: bool,
    },
    ReregisterHotkeys {
        hotkeys: BTreeMap<String, String>,
    },
    /// Full-state refresh of the cached zone rectangles used by the overlay
    /// and drag-release hit testing (idempotent, coalesces on overflow).
    SetZones {
        zones: Vec<OverlayZone>,
    },
    /// Full-state refresh of overlay colours/alpha from Settings (idempotent).
    SetOverlayStyle {
        tints: Vec<(u8, u8, u8)>,
        inactive_alpha: u8,
        active_alpha: u8,
    },
    /// Full-state refresh of the drag-snap trigger options (F1; idempotent,
    /// kind-coalesced — latest wins). `restore_unsnap_size` rides along
    /// (F4 Pass 3) so the drag-start restore gate tracks Settings.
    SetDragSnapOptions {
        modifier_vk: i32,
        right_click: bool,
        always: bool,
        restore_unsnap_size: bool,
        drag_transparent: bool,
    },
    /// Show the profile HUD (F5): profile name + mini zone preview
    /// (percent rects). Full-state, kind-coalesced — latest wins.
    ShowProfileHud {
        name: String,
        zones: Vec<crate::ui_core::geometry::RectPct>,
    },
    /// Flash the zones of the (newly applied) profile for 500 ms
    /// (Feature A). Full-state, kind-coalesced — latest wins; a re-flash
    /// resets the deadline on the native thread.
    FlashZones,
    /// Full-state auto-snap toggle (F7, Pass 3): installs/unhooks the two
    /// WinEvent hooks on the native thread. Kind-coalesced — latest wins.
    SetAutoSnap {
        enabled: bool,
    },
    /// Per-hwnd auto-snap outcome (F7): `snapped=true` moves the hwnd from
    /// the native `attempted` set to `snapped`; `false` drops it from
    /// `attempted` (eligible again on the next SHOW). Keyed coalescing:
    /// repeats for the same hwnd collapse, different hwnds never drop
    /// each other (§12).
    AutoSnapResult {
        hwnd: isize,
        snapped: bool,
    },
    /// Full-state unsnap-cache mirror (F4 Pass 3, approved simplification):
    /// the worker sends its ENTIRE cache when it changes (N4 dirty-gated,
    /// kind-coalesced, latest wins); the native loop replaces its mirror
    /// wholesale. Used only for the drag-start size restore decision.
    /// `applied_zones` (N1) carries the APPLIED profile's zone rects —
    /// the geometry windows were snapped into — so drag-start validation
    /// still passes after a Home select changed the selected profile.
    UnsnapMirror {
        entries: Vec<(isize, RectDto)>,
        applied_zones: Vec<RectDto>,
    },
    ShowOverlay,
    HideOverlay,
    /// Show the snap assist (live DWM thumbnails) centered in the empty
    /// `target_rect` zone after a drag-snap. Full-state, kind-coalesced
    /// — latest wins. `anchor` is the handler's snap target rect (zone
    /// rect / validated union rect); placement centers on `target_rect`.
    ShowSnapAssist {
        anchor: Rect,
        target_zone: i32,
        target_rect: Rect,
        candidates: Vec<AssistCandidate>,
    },
    /// Hide the snap assist (layout disabled). Full-state,
    /// kind-coalesced — latest wins.
    HideSnapAssist,
    /// Must-not-drop: latches shutdown on the native thread.
    #[allow(dead_code)] // constructed by tests and Phase 5 native triggers
    Shutdown,
}

impl NativeMessage {
    fn kind(&self) -> u8 {
        match self {
            Self::RebuildMenu { .. } => 0,
            Self::SetToggleLabel { .. } => 1,
            Self::ReregisterHotkeys { .. } => 2,
            Self::SetZones { .. } => 3,
            Self::SetOverlayStyle { .. } => 4,
            Self::ShowOverlay => 5,
            Self::HideOverlay => 6,
            Self::SetDragSnapOptions { .. } => 7,
            Self::ShowProfileHud { .. } => 8,
            Self::FlashZones => 12,
            Self::SetAutoSnap { .. } => 9,
            Self::AutoSnapResult { .. } => 10,
            Self::UnsnapMirror { .. } => 11,
            Self::ShowSnapAssist { .. } => 13,
            Self::HideSnapAssist => 14,
            Self::Shutdown => 255,
        }
    }

    /// Coalesce key (§12 B4-coalesce): full-state messages key on
    /// `(kind, None)` — kind-only coalescing, latest wins. Per-hwnd
    /// messages (`AutoSnapResult`) key on `(kind, Some(hwnd))` so repeats
    /// for the same hwnd collapse but different hwnds never drop each
    /// other. `Shutdown` is must-not-drop and never coalesces.
    fn coalesce_key(&self) -> (u8, Option<isize>) {
        match self {
            Self::AutoSnapResult { hwnd, .. } => (self.kind(), Some(*hwnd)),
            _ => (self.kind(), None),
        }
    }

    fn is_replaceable(&self) -> bool {
        !matches!(self, Self::Shutdown)
    }
}

struct QueueInner {
    items: VecDeque<NativeMessage>,
    accepting: bool,
}

/// Bounded, coalescing payload queue shared between the worker and main.
pub struct NativeQueue {
    inner: Mutex<QueueInner>,
}

impl NativeQueue {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(QueueInner {
                items: VecDeque::new(),
                accepting: true,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, QueueInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()) // tolerate poisoning; state stays consistent
    }

    /// Push a message. Returns `false` when the queue is no longer accepting
    /// (shutdown step 1), so no producer can post after the window is destroyed.
    pub fn push(&self, msg: NativeMessage) -> bool {
        let mut g = self.lock();
        if !g.accepting {
            return false;
        }
        if msg.is_replaceable() {
            let key = msg.coalesce_key();
            g.items.retain(|m| m.coalesce_key() != key);
        }
        if g.items.len() >= QUEUE_CAP && msg.is_replaceable() {
            if let Some(pos) = g.items.iter().position(|m| m.is_replaceable()) {
                g.items.remove(pos);
            }
        }
        if g.items.len() >= QUEUE_CAP {
            tracing::warn!("native payload queue at capacity; must-not-drop message kept");
        }
        g.items.push_back(msg);
        true
    }

    /// Drain all queued messages in FIFO order.
    pub fn drain(&self) -> Vec<NativeMessage> {
        self.lock().items.drain(..).collect()
    }

    pub fn set_accepting(&self, value: bool) {
        self.lock().accepting = value;
    }

    #[allow(dead_code)] // asserted by queue tests
    pub fn accepting(&self) -> bool {
        self.lock().accepting
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.lock().items.len()
    }
}

impl Default for NativeQueue {
    fn default() -> Self {
        Self::new()
    }
}

/* ============================ send wrappers ============================== */

/// `HWND` is `!Send`/`!Sync` in windows-rs. This newtype is shared only after
/// the hidden window exists and is published through a `OnceLock` gate; the
/// `accepting` flag plus join-before-destroy ordering guarantee no producer
/// posts after `DestroyWindow`. `PostMessageW` marshals by HWND on the OS side.
#[derive(Clone, Copy)]
pub struct HwndSend(pub *mut c_void);

// SAFETY: the raw pointer is a valid HWND created on the main thread. It is
// published only after creation (OnceLock gate) and every producer is joined
// before the window is destroyed (§3.6 steps 7 and 10). Producers only call
// PostMessageW, which the OS marshals safely across threads.
unsafe impl Send for HwndSend {}
// SAFETY: see the Send impl — the handle is immutable and read-only to all
// producers, and its lifetime is bounded by the join-before-destroy ordering.
unsafe impl Sync for HwndSend {}

/// `HANDLE` is `!Send`/`!Sync` in windows-rs 0.62. The event is process-wide,
/// created by main, shared read-only, and closed by main only after every
/// producer has been joined (§3.6 step 12). Producers call only `SetEvent`.
#[derive(Clone, Copy)]
pub struct SharedEvent(pub HANDLE);

// SAFETY: the event handle is created by main before any clone is shared, is
// never reset or closed by a producer, and is closed exactly once by main after
// all joins. SetEvent is thread-safe and idempotent for a valid handle.
unsafe impl Send for SharedEvent {}
// SAFETY: see the Send impl — the handle is immutable and all access is a
// read-only SetEvent call.
unsafe impl Sync for SharedEvent {}

impl SharedEvent {
    /// The raw event handle. Reading it as a whole value (rather than
    /// capturing `.0` disjointly) keeps closures that move a `SharedEvent`
    /// capturing the Send wrapper instead of the `!Send` field.
    pub fn handle(&self) -> HANDLE {
        self.0
    }

    /// Test-only handle. Tests never call SetEvent on it; `trigger()` skips a
    /// null/invalid handle so no Win32 call is made with it.
    #[cfg(test)]
    pub fn new_test() -> Self {
        Self(HANDLE::default())
    }
}

/* ============================== notifier ================================= */

/// Worker → native side-effect channel. Pushes a payload then posts `WM_WAKE`
/// as a wake-up signal only (no pointer in LPARAM).
#[derive(Clone)]
pub struct NativeNotifier {
    queue: Arc<NativeQueue>,
    hwnd: Arc<OnceLock<HwndSend>>,
}

impl NativeNotifier {
    pub fn new(queue: Arc<NativeQueue>, hwnd: Arc<OnceLock<HwndSend>>) -> Self {
        Self { queue, hwnd }
    }

    fn post_wake(&self) {
        if let Some(h) = self.hwnd.get() {
            // SAFETY: `h` is a valid HWND published after creation; PostMessageW
            // takes no caller pointers and the OS marshals by HWND. Failure is
            // logged and the always-on safety timer covers the lost wake-up.
            if let Err(e) = unsafe { PostMessageW(Some(HWND(h.0)), WM_WAKE, WPARAM(0), LPARAM(0)) }
            {
                tracing::warn!(error = %e, "WM_WAKE post failed; relying on safety timer");
            }
        }
    }

    fn send(&self, msg: NativeMessage) {
        if self.queue.push(msg) {
            self.post_wake();
        }
    }

    /// Full-state tray refresh (applied checkmark, selected bullet, profile
    /// list, Disable/Enable label). Idempotent — coalesces on overflow.
    pub fn rebuild_menu(&self, state: TrayMenuState) {
        self.send(NativeMessage::RebuildMenu {
            applied: state.applied,
            selected: state.selected,
            profiles: state.profiles,
            enabled: state.enabled,
        });
    }

    pub fn set_toggle_label(&self, enabled: bool) {
        self.send(NativeMessage::SetToggleLabel { enabled });
    }

    pub fn reregister_hotkeys(&self, hotkeys: &BTreeMap<String, String>) {
        self.send(NativeMessage::ReregisterHotkeys {
            hotkeys: hotkeys.clone(),
        });
    }

    /// Push a full-state zone refresh (geometry + labels) to the native cache.
    pub fn set_zones(&self, zones: Vec<OverlayZone>) {
        self.send(NativeMessage::SetZones { zones });
    }

    /// Push a full-state overlay style refresh (Settings changes, §3.3 step 4).
    pub fn set_overlay_style(
        &self,
        tints: Vec<(u8, u8, u8)>,
        inactive_alpha: u8,
        active_alpha: u8,
    ) {
        self.send(NativeMessage::SetOverlayStyle {
            tints,
            inactive_alpha,
            active_alpha,
        });
    }

    /// Derive and push the drag-snap trigger options from the authoritative
    /// Settings (F1). Full-state and kind-coalesced like the overlay style.
    pub fn sync_drag_snap_options(&self, settings: &crate::config::Settings) {
        let opts = DragSnapOptions::from_settings(settings);
        self.send(NativeMessage::SetDragSnapOptions {
            modifier_vk: opts.modifier_vk,
            right_click: opts.right_click,
            always: opts.always,
            restore_unsnap_size: opts.restore_unsnap_size,
            drag_transparent: opts.drag_transparent,
        });
    }

    /// Push the auto-snap toggle (F7) derived from Settings. Full-state
    /// and kind-coalesced; the native thread installs/unhooks its
    /// WinEvent hooks to match.
    pub fn sync_auto_snap(&self, settings: &crate::config::Settings) {
        self.send(NativeMessage::SetAutoSnap {
            enabled: settings.auto_snap_new_windows,
        });
    }

    /// Report one auto-snap attempt's outcome (F7) so the native thread
    /// can move the hwnd attempted→snapped or drop it from `attempted`.
    pub fn auto_snap_result(&self, hwnd: isize, snapped: bool) {
        self.send(NativeMessage::AutoSnapResult { hwnd, snapped });
    }

    /// Push the worker's ENTIRE unsnap cache as the native mirror (F4
    /// Pass 3): full-state, kind-coalesced, latest wins. The native loop
    /// replaces its mirror wholesale on receipt. `applied_zones` (N1)
    /// rides along so drag-start validation can match windows snapped
    /// into the applied profile after a Home select.
    pub fn sync_unsnap_mirror(
        &self,
        cache: &crate::engine::UnsnapCache,
        applied_zones: Vec<RectDto>,
    ) {
        let entries: Vec<(isize, RectDto)> = cache
            .map
            .iter()
            .map(|(hwnd, r)| {
                (
                    *hwnd,
                    RectDto {
                        x: r.left,
                        y: r.top,
                        w: r.right - r.left,
                        h: r.bottom - r.top,
                    },
                )
            })
            .collect();
        self.send(NativeMessage::UnsnapMirror {
            entries,
            applied_zones,
        });
    }

    /// Show the profile HUD (F5) with the profile name and its zone
    /// preview (percent rects). Full-state and kind-coalesced.
    pub fn show_profile_hud(&self, name: &str, zones: Vec<crate::ui_core::geometry::RectPct>) {
        self.send(NativeMessage::ShowProfileHud {
            name: name.to_string(),
            zones,
        });
    }

    /// Flash the applied profile's zones for 500 ms (Feature A).
    /// Full-state and kind-coalesced; always on, like the HUD.
    pub fn flash_zones(&self) {
        self.send(NativeMessage::FlashZones);
    }

    /// Derive and push the overlay style from the authoritative Settings.
    pub fn sync_overlay_style(&self, settings: &crate::config::Settings) {
        let tints = settings.zone_tints.iter().map(|s| parse_tint(s)).collect();
        self.set_overlay_style(
            tints,
            settings.overlay_inactive_alpha,
            settings.overlay_active_alpha,
        );
    }

    // Reserved for producers that need to force overlay visibility; normal
    // drag tracking drives the overlay directly from gesture state on main.
    #[allow(dead_code)]
    pub fn show_overlay(&self) {
        self.send(NativeMessage::ShowOverlay);
    }

    #[allow(dead_code)]
    pub fn hide_overlay(&self) {
        self.send(NativeMessage::HideOverlay);
    }

    /// Show the snap assist after a successful drag-snap (worker
    /// success point). Full-state and kind-coalesced; a re-show
    /// replaces the previous candidate set wholesale.
    pub fn show_snap_assist(
        &self,
        anchor: Rect,
        target_zone: i32,
        target_rect: Rect,
        candidates: Vec<AssistCandidate>,
    ) {
        self.send(NativeMessage::ShowSnapAssist {
            anchor,
            target_zone,
            target_rect,
            candidates,
        });
    }

    /// Hide the snap assist (sent on layout disable).
    pub fn hide_snap_assist(&self) {
        self.send(NativeMessage::HideSnapAssist);
    }
}

/* =========================== shutdown handle ============================= */

/// Idempotent shutdown coordinator. Cloned into main, the worker and the HTTP
/// state so tray Exit and `POST /api/shutdown` converge on the same ordered
/// sequence (architecture §3.6 steps 1–4).
#[derive(Clone)]
pub struct ShutdownHandle {
    guard: Arc<AtomicBool>,
    queue: Arc<NativeQueue>,
    event: SharedEvent,
    hwnd: Arc<OnceLock<HwndSend>>,
    sse_stop: watch::Sender<bool>,
}

impl crate::contracts::shutdown::ShutdownSignal for ShutdownHandle {
    fn trigger(&self) {
        ShutdownHandle::trigger(self);
    }

    fn is_shutting_down(&self) -> bool {
        ShutdownHandle::is_shutting_down(self)
    }
}

impl ShutdownHandle {
    pub fn new(
        queue: Arc<NativeQueue>,
        event: SharedEvent,
        hwnd: Arc<OnceLock<HwndSend>>,
        sse_stop: watch::Sender<bool>,
    ) -> Self {
        Self {
            guard: Arc::new(AtomicBool::new(false)),
            queue,
            event,
            hwnd,
            sse_stop,
        }
    }

    pub fn is_shutting_down(&self) -> bool {
        self.guard.load(Ordering::SeqCst)
    }

    /// Steps 1–4 of §3.6. Safe to call from any thread; only the first caller
    /// performs the work.
    pub fn trigger(&self) {
        if self.guard.swap(true, Ordering::SeqCst) {
            return;
        }
        tracing::info!("shutdown requested");

        // 1) Stop accepting new native payloads (under the queue lock).
        self.queue.set_accepting(false);

        // 2) Close the UI event stream before anything waits on it.
        self.sse_stop.send_replace(true);

        // 3) Guaranteed wake-up: manual-reset event, not subject to the
        // 10,000-message queue limit. Skipped for the null test handle.
        if !self.event.0.is_invalid() {
            // SAFETY: the event handle is valid until main closes it after all
            // joins; SetEvent is cross-thread, idempotent and takes no pointers.
            if let Err(e) = unsafe { SetEvent(self.event.0) } {
                tracing::warn!(error = %e, "SetEvent failed during shutdown");
            }
        }

        // 4b) Best-effort wake-up for the modal MessageBoxW case. Failure is
        // expected when the queue is full; the event path already covers it.
        if let Some(h) = self.hwnd.get() {
            // SAFETY: valid published HWND; PostMessageW marshals by HWND and
            // takes no caller pointers. WM_STOP only posts WM_QUIT on main.
            if let Err(e) = unsafe { PostMessageW(Some(HWND(h.0)), WM_STOP, WPARAM(0), LPARAM(0)) }
            {
                tracing::debug!(error = %e, "WM_STOP post failed (event path still active)");
            }
        }
    }
}

/* ============================ D2 confirmation ============================ */

/// Handle the oneshot reply of a tray profile switch. Only `DirtyState`
/// asks for confirmation, through the presenter (which may block on a modal
/// in the legacy build or forward asynchronously in the GUI build); the
/// returned receiver is polled by the loop without blocking it. Discard
/// re-sends with `discard_dirty=true`, Cancel leaves authoritative state
/// untouched — never a silent discard (D2).
fn handle_tray_apply_reply(
    result: Result<Value, ApiError>,
    name: &str,
    to_ui: &tokio_mpsc::UnboundedSender<UiEvent>,
) -> Option<(String, oneshot::Receiver<crate::host::DirtyOutcome>)> {
    match result {
        Ok(_) => None,
        Err(ApiError::DirtyState) => {
            let (reply_tx, reply_rx) = oneshot::channel();
            if to_ui
                .send(UiEvent::DirtyConfirm {
                    profile: name.to_string(),
                    intent: DirtyIntent::SwitchProfile,
                    worker_dirty: true,
                    reply: reply_tx,
                })
                .is_err()
            {
                tracing::warn!("UI bridge gone; dirty-confirm treated as cancel");
                return None;
            }
            Some((name.to_string(), reply_rx))
        }
        Err(e) => {
            tracing::warn!(error = ?e, profile = %name, "tray profile apply failed");
            None
        }
    }
}

/// Poll a pending dirty-draft confirmation. Discard re-sends the guarded
/// apply with `discard_dirty=true`; Save dispatches a worker Save and parks
/// its reply in `pending_save_for_switch` (NOT `pending_applies` — the main
/// loop reads any `pending_applies` Ok as an apply result/HUD, so a Save
/// reply there would be misread and skip the real apply); Cancel or a
/// dropped sender leaves authoritative state untouched. No-op when nothing
/// is pending; `Empty` keeps waiting without blocking the loop.
fn poll_pending_confirm(
    pending: &mut Option<(String, oneshot::Receiver<crate::host::DirtyOutcome>)>,
    cmd_tx: &mpsc::Sender<Command>,
    pending_applies: &mut Vec<(String, oneshot::Receiver<Result<Value, ApiError>>)>,
    pending_save_for_switch: &mut Option<(String, oneshot::Receiver<Result<Value, ApiError>>)>,
) {
    let state = match pending.as_mut() {
        None => return,
        Some((_, rx)) => rx.try_recv(),
    };
    match state {
        Ok(crate::host::DirtyOutcome::Save) => {
            if let Some((name, _)) = pending.take() {
                let (reply, rx) = oneshot::channel();
                if let Err(e) = cmd_tx.send(Command {
                    payload: CommandPayload::Save,
                    reply,
                }) {
                    tracing::warn!(error = %e, profile = %name, "failed to send save-for-switch command");
                } else {
                    *pending_save_for_switch = Some((name, rx));
                }
            }
        }
        Ok(crate::host::DirtyOutcome::Discard) => {
            if let Some((name, _)) = pending.take() {
                // Keep the reply receiver (instead of dropping it) so the
                // F5 HUD can show on this discard-and-apply success too.
                let (reply, rx) = oneshot::channel();
                if let Err(e) = cmd_tx.send(Command {
                    payload: CommandPayload::ProfileApply {
                        name: name.clone(),
                        discard_dirty: true,
                    },
                    reply,
                }) {
                    tracing::warn!(error = %e, "failed to send discard-and-apply command");
                } else {
                    pending_applies.push((name, rx));
                }
            }
        }
        Ok(crate::host::DirtyOutcome::Cancel) => {
            if let Some((name, _)) = pending.take() {
                tracing::info!(profile = %name, "tray profile switch cancelled (dirty draft)");
            }
        }
        Err(oneshot::error::TryRecvError::Empty) => {}
        Err(oneshot::error::TryRecvError::Closed) => {
            pending.take();
            tracing::info!("tray profile switch cancelled (confirm channel closed)");
        }
    }
}

/// Poll the Save dispatched for a tray switch (see `poll_pending_confirm`).
/// Only a successful Save reply releases the clean retry
/// (`ProfileApply{discard_dirty:false}`, whose reply receiver joins
/// `pending_applies` for the HUD path); a failed or dropped Save aborts the
/// switch with no apply. No-op when nothing is pending; `Empty` keeps
/// waiting without blocking the loop.
fn poll_pending_save_for_switch(
    pending_save_for_switch: &mut Option<(String, oneshot::Receiver<Result<Value, ApiError>>)>,
    cmd_tx: &mpsc::Sender<Command>,
    pending_applies: &mut Vec<(String, oneshot::Receiver<Result<Value, ApiError>>)>,
) {
    let state = match pending_save_for_switch.as_mut() {
        None => return,
        Some((_, rx)) => rx.try_recv(),
    };
    match state {
        Ok(Ok(_)) => {
            if let Some((name, _)) = pending_save_for_switch.take() {
                let (reply, rx) = oneshot::channel();
                if let Err(e) = cmd_tx.send(Command {
                    payload: CommandPayload::ProfileApply {
                        name: name.clone(),
                        discard_dirty: false,
                    },
                    reply,
                }) {
                    tracing::warn!(error = %e, profile = %name, "failed to send save-and-apply command");
                } else {
                    pending_applies.push((name, rx));
                }
            }
        }
        Ok(Err(e)) => {
            if let Some((name, _)) = pending_save_for_switch.take() {
                tracing::warn!(error = %e, profile = %name, "tray profile switch save failed; apply aborted");
            }
        }
        Err(oneshot::error::TryRecvError::Empty) => {}
        Err(oneshot::error::TryRecvError::Closed) => {
            if let Some((name, _)) = pending_save_for_switch.take() {
                tracing::warn!(profile = %name, "tray profile switch save reply channel closed; apply aborted");
            }
        }
    }
}

/* ============================ exit confirmation ========================== */

/// Send the exit command that triggers worker shutdown. Falls back to
/// triggering shutdown directly when the worker channel is gone — tray Exit
/// must still stop the process instead of being silently dropped (the same
/// fallback the pre-confirmation Exit arm used).
fn send_exit_command(cmd_tx: &mpsc::Sender<Command>, shutdown: &ShutdownHandle) {
    let (reply, _) = oneshot::channel();
    if let Err(e) = cmd_tx.send(Command {
        payload: CommandPayload::Action(Action::Exit),
        reply,
    }) {
        tracing::warn!(
            error = %e,
            "failed to forward exit; triggering shutdown directly"
        );
        shutdown.trigger();
    }
}

/// What a finished exit probe decided. `Confirm` carries the receiver of
/// the GUI dirty-confirm answer (Save/Discard = proceed; Cancel/dropped
/// = abort).
enum ExitProbe {
    Confirm(oneshot::Receiver<crate::host::DirtyOutcome>),
    Abort,
}

/// Decide from a `StateGet` reply. The probe ALWAYS forwards to the GUI
/// decider (when the bridge is alive), carrying the worker's dirty flag:
/// the worker draft being clean does not prove the live GUI form is clean
/// (unapplied form edits are invisible to the worker — Task 1.6), so only
/// the GUI can answer "nothing to confirm" without showing a dialog. An
/// errored probe aborts (stays alive, logged) rather than killing the app
/// on an unknown state; a *closed* probe channel (worker gone) is handled
/// by the caller via direct shutdown trigger.
fn exit_probe_outcome(
    result: Result<Value, ApiError>,
    to_ui: &tokio_mpsc::UnboundedSender<UiEvent>,
) -> ExitProbe {
    match result {
        Ok(value) => {
            let worker_dirty = value["dirty"].as_bool() == Some(true);
            let (reply_tx, reply_rx) = oneshot::channel();
            if to_ui
                .send(UiEvent::DirtyConfirm {
                    profile: String::new(),
                    intent: DirtyIntent::Exit,
                    worker_dirty,
                    reply: reply_tx,
                })
                .is_err()
            {
                tracing::warn!("UI bridge gone; exit dirty-confirm treated as cancel");
                return ExitProbe::Abort;
            }
            ExitProbe::Confirm(reply_rx)
        }
        Err(e) => {
            tracing::warn!(error = ?e, "exit probe StateGet failed; exit aborted");
            ExitProbe::Abort
        }
    }
}

/// Poll the exit probe and (once shown) the exit dirty-confirm, without
/// blocking the loop. At most one of the two is in flight at a time: the
/// probe resolves into the confirm receiver (the GUI answers immediately
/// when both worker and form are clean). Cancel (false/dropped) leaves
/// the app running untouched; proceed (`true` — the GUI saved the draft
/// or the user discarded it) exits.
fn poll_pending_exit(
    probe: &mut Option<oneshot::Receiver<Result<Value, ApiError>>>,
    pending: &mut Option<oneshot::Receiver<crate::host::DirtyOutcome>>,
    cmd_tx: &mpsc::Sender<Command>,
    shutdown: &ShutdownHandle,
    to_ui: &tokio_mpsc::UnboundedSender<UiEvent>,
) {
    if let Some(rx) = probe.as_mut() {
        match rx.try_recv() {
            Ok(result) => {
                probe.take();
                match exit_probe_outcome(result, to_ui) {
                    ExitProbe::Confirm(reply_rx) => *pending = Some(reply_rx),
                    ExitProbe::Abort => {}
                }
            }
            Err(oneshot::error::TryRecvError::Empty) => return,
            Err(oneshot::error::TryRecvError::Closed) => {
                // Worker gone: mirror the old send-failure fallback.
                probe.take();
                shutdown.trigger();
                return;
            }
        }
    }
    if probe.is_some() {
        return;
    }
    match pending.as_mut() {
        None => {}
        Some(rx) => match rx.try_recv() {
            Ok(crate::host::DirtyOutcome::Save | crate::host::DirtyOutcome::Discard) => {
                pending.take();
                send_exit_command(cmd_tx, shutdown);
            }
            Ok(crate::host::DirtyOutcome::Cancel) => {
                pending.take();
                tracing::info!("exit cancelled (dirty draft)");
            }
            Err(oneshot::error::TryRecvError::Empty) => {}
            Err(oneshot::error::TryRecvError::Closed) => {
                pending.take();
                tracing::info!("exit cancelled (confirm channel closed)");
            }
        },
    }
}

/* ============================== WndProc ================================== */

thread_local! {
    /// Messages drained by WndProc, applied by the main loop where the
    /// non-Send `System` lives. `try_borrow_mut` keeps the callback panic-free.
    static PENDING: RefCell<Vec<NativeMessage>> = const { RefCell::new(Vec::new()) };
}

/// The single process-wide queue used by WndProc. Set once at startup before
/// the hidden window is created, so no message can arrive before it is ready.
static WND_QUEUE: OnceLock<Arc<NativeQueue>> = OnceLock::new();

fn drain_into_pending() {
    if let Some(queue) = WND_QUEUE.get() {
        let messages = queue.drain();
        if messages.is_empty() {
            return;
        }
        PENDING.with(|cell| match cell.try_borrow_mut() {
            Ok(mut pending) => pending.extend(messages),
            Err(_) => tracing::warn!("native pending buffer busy; messages dropped"),
        });
    }
}

/// Hidden message-only window callback. Only non-blocking work: drain the
/// queue into the thread-local buffer, or post WM_QUIT on WM_STOP.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_WAKE => {
            drain_into_pending();
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_SAFETY_DRAIN => {
            drain_into_pending();
            LRESULT(0)
        }
        WM_STOP => {
            // Owner thread only. NO DestroyWindow here (§3.6 step 4).
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: `hwnd` is the window being destroyed; KillTimer takes no
            // caller pointers and tolerates an already-killed timer.
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_SAFETY_DRAIN) };
            LRESULT(0)
        }
        _ => {
            // SAFETY: all arguments are the ones Windows passed to this callback.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
    }
}

/// Overlay window callback: no state, just default handling. The overlay is
/// click-through (WS_EX_TRANSPARENT) and never receives input.
unsafe extern "system" fn overlay_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: all arguments are the ones Windows passed to this callback.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

/// Profile HUD callback (F5): the auto-hide timer lives on the HUD window
/// itself, so `WM_TIMER` with `TIMER_PROFILE_HUD` hides it (and kills the
/// timer) without any shared state. Everything else is default handling;
/// the HUD is click-through/no-activate and never receives input.
unsafe extern "system" fn hud_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_TIMER && wp.0 == TIMER_PROFILE_HUD {
        // SAFETY: `hwnd` is the HUD window being timed; both calls take no
        // caller pointers and tolerate an already-hidden window.
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_PROFILE_HUD);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        return LRESULT(0);
    }
    // SAFETY: all arguments are the ones Windows passed to this callback.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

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
fn assist_hide() {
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

/* ===================== WinEvent hooks (F7/F4, Pass 3) ==================== */

/// Settle debounce for SHOW candidates (F7): Electron/UWP windows often
/// show before they are sized; ~400 ms lets the real size land before the
/// eligibility re-check at processing time.
const SHOW_SETTLE: Duration = Duration::from_millis(400);
/// `attempted` entries older than this expire (dropped `AutoSnapResult`
/// recovery, F7).
const ATTEMPTED_TTL: Duration = Duration::from_secs(30);
/// Hard bound for the callback pending store between tick drains; the
/// oldest half is dropped when full (event-storm hardening).
const WIN_EVENT_PENDING_CAP: usize = 1024;

thread_local! {
    /// Events stored by the WinEvent callback, drained on the native
    /// 100 ms tick (same thread — thread-local sound, no locks).
    static WIN_EVENT_PENDING: RefCell<Vec<(isize, u32, Instant)>> =
        const { RefCell::new(Vec::new()) };
    /// Reentrancy guard: a nested callback invocation returns immediately.
    static WIN_EVENT_GUARD: Cell<bool> = const { Cell::new(false) };
}

/// WinEvent callback (F7/F4): store-only by construction — no Win32 calls,
/// no locks, no message pumping, no allocation beyond the Vec push. All
/// real work happens on the native tick in `process_win_events`.
unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _ms: u32,
) {
    if id_object != OBJID_WINDOW.0 || hwnd.0.is_null() {
        return;
    }
    WIN_EVENT_GUARD.with(|guard| {
        if guard.get() {
            return;
        }
        guard.set(true);
        WIN_EVENT_PENDING.with(|pending| {
            if let Ok(mut v) = pending.try_borrow_mut() {
                // Bound the store: a SHOW/MOVESIZESTART storm between
                // 100 ms ticks drops the oldest half instead of growing
                // without limit (audit Pass 3 fix 2).
                if v.len() >= WIN_EVENT_PENDING_CAP {
                    let drop_n = v.len() / 2;
                    v.drain(..drop_n);
                }
                v.push((hwnd.0 as isize, event, Instant::now()));
            }
        });
        guard.set(false);
    });
}

/// Facts about one SHOW candidate window, gathered on the native tick
/// (F7). The pure predicate below decides eligibility so the whole
/// filter matrix is unit-testable without Win32.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AutoSnapFacts {
    pub visible: bool,
    pub minimized: bool,
    /// Owner exists AND is visible (owned popups/dialogs are excluded).
    pub owned_visible: bool,
    pub class: String,
    pub tool_window: bool,
    pub child: bool,
    pub cloaked: bool,
    pub width: i32,
    pub height: i32,
    pub pid: u32,
    pub own_pid: u32,
    /// Target elevated while we are not (`engine::elevation_blocks`).
    pub elevation_blocked: bool,
    pub in_attempted: bool,
    pub in_snapped: bool,
    pub min_window_px: i32,
}

/// Window classes never auto-snapped (F7): dialogs, menus, tooltips, the
/// shell tray/desktop. Compared case-insensitively.
const AUTO_SNAP_EXCLUDED_CLASSES: [&str; 6] = [
    "#32770",
    "#32768",
    "tooltips_class32",
    "Shell_TrayWnd",
    "Progman",
    "WorkerW",
];

/// Pure F7 eligibility predicate over gathered facts.
pub(crate) fn auto_snap_eligible(f: &AutoSnapFacts) -> bool {
    if !f.visible || f.minimized || f.owned_visible || f.tool_window || f.child || f.cloaked {
        return false;
    }
    if AUTO_SNAP_EXCLUDED_CLASSES
        .iter()
        .any(|c| f.class.eq_ignore_ascii_case(c))
    {
        return false;
    }
    if f.width <= 0 || f.height <= 0 || f.width < f.min_window_px || f.height < f.min_window_px {
        return false;
    }
    if f.pid == f.own_pid || f.elevation_blocked || f.in_attempted || f.in_snapped {
        return false;
    }
    true
}

/// SHOW settle-debounce state (F7): first-seen `Instant` per hwnd; a hwnd
/// becomes ready once `settle` has elapsed since first sighting. Pure
/// (injected clock) so the state machine is unit-testable.
#[derive(Default)]
struct ShowDebounce {
    first_seen: HashMap<isize, Instant>,
}

impl ShowDebounce {
    fn observe(&mut self, hwnd: isize, at: Instant) {
        self.first_seen.entry(hwnd).or_insert(at);
    }

    /// Drain every hwnd whose settle window has elapsed at `now`.
    fn ready(&mut self, now: Instant, settle: Duration) -> Vec<isize> {
        let ready: Vec<isize> = self
            .first_seen
            .iter()
            .filter(|(_, t)| now.duration_since(**t) >= settle)
            .map(|(h, _)| *h)
            .collect();
        for h in &ready {
            self.first_seen.remove(h);
        }
        ready
    }

    fn clear(&mut self) {
        self.first_seen.clear();
    }

    fn is_empty(&self) -> bool {
        self.first_seen.is_empty()
    }
}

/// Apply one `AutoSnapResult` to the native attempted/snapped sets (F7):
/// `snapped=true` moves the hwnd attempted→snapped; `false` drops it from
/// `attempted` (eligible again on the next SHOW). Pure so the transition
/// matrix is unit-testable.
fn apply_auto_snap_result(
    attempted: &mut HashMap<isize, Instant>,
    snapped: &mut HashSet<isize>,
    hwnd: isize,
    snapped_flag: bool,
) {
    attempted.remove(&hwnd);
    if snapped_flag {
        snapped.insert(hwnd);
    }
}

/// Drag-start decision (F4): what to do with the mirrored unsnap entry
/// for `hwnd` at MOVESIZESTART.
#[derive(Clone, Copy, Debug, PartialEq)]
enum DragStartAction {
    /// Setting off, resize cursor, or no mirror entry: keep the entry
    /// (if any) and do nothing.
    None,
    /// The window is still snapped to a zone: synchronously restore the
    /// mirrored rect. The worker entry is deliberately retained for the
    /// drop-outside `RestoreUnsnap` path.
    Restore(windows::Win32::Foundation::RECT),
    /// The window no longer matches any zone (already dragged away or
    /// resized by hand): the mirrored entry is stale. Drop it locally
    /// and tell the worker to drop its entry too, so the next mirror
    /// re-push cannot resurrect it.
    Stale,
}

/// Pure drag-start decision replacing the old take-and-restore gate: a
/// mirror hit with the setting on and a non-resize cursor restores only
/// when the window is still snapped (`window_matches_zone` against the
/// native zone cache); otherwise the entry is stale. The mirror entry
/// is removed exactly when the decision is `Restore` or `Stale`, so a
/// second MOVESIZESTART for the same drag cannot act twice. Pure (no
/// Win32) so the gate matrix is testable.
///
/// N1: `applied_zones` are the APPLIED profile's rects (windows were
/// snapped into those); validation passes when the window matches
/// either the selected zones or the applied zones, so a Home select
/// without Apply cannot misclassify a still-snapped window as stale.
fn drag_start_action(
    mirror: &mut HashMap<isize, windows::Win32::Foundation::RECT>,
    hwnd: isize,
    setting_enabled: bool,
    resize_cursor: bool,
    current: Rect,
    zones: &[(i32, Rect)],
    applied_zones: &[(i32, Rect)],
) -> DragStartAction {
    if !setting_enabled || resize_cursor {
        return DragStartAction::None;
    }
    let Some(rect) = mirror.remove(&hwnd) else {
        return DragStartAction::None;
    };
    if crate::engine_core::window_matches_zone(current, zones)
        || crate::engine_core::window_matches_zone(current, applied_zones)
    {
        DragStartAction::Restore(rect)
    } else {
        DragStartAction::Stale
    }
}

/// Build a fresh unsnap mirror from one full-state `UnsnapMirror`
/// payload (F4 Pass 3). Pure: wholesale replacement is inherent — the
/// returned map contains exactly `entries`, nothing carried over.
fn mirror_from_entries(
    entries: Vec<(isize, RectDto)>,
) -> HashMap<isize, windows::Win32::Foundation::RECT> {
    entries
        .into_iter()
        .map(|(hwnd, r)| {
            (
                hwnd,
                windows::Win32::Foundation::RECT {
                    left: r.x,
                    top: r.y,
                    right: r.x + r.w,
                    bottom: r.y + r.h,
                },
            )
        })
        .collect()
}

/// Gather the F7 facts for one candidate hwnd on the native thread.
/// Every call is synchronous and tolerates a dying handle (false/0
/// results simply make the window ineligible).
fn gather_auto_snap_facts(
    hwnd: isize,
    min_window_px: i32,
    attempted: &HashMap<isize, Instant>,
    snapped: &HashSet<isize>,
) -> AutoSnapFacts {
    let h = HWND(hwnd as *mut _);
    // SAFETY: `h` is a handle value from a SHOW event moments ago, used
    // only for these synchronous calls. Out-params are locals that live
    // for the whole call; no pointer escapes.
    unsafe {
        let visible = IsWindowVisible(h).as_bool();
        let minimized = IsIconic(h).as_bool();
        let owned_visible = match GetWindow(h, GW_OWNER) {
            Ok(owner) => !owner.0.is_null() && IsWindowVisible(owner).as_bool(),
            Err(_) => false,
        };
        let mut class_buf = [0u16; 256];
        let n = GetClassNameW(h, &mut class_buf);
        let class = String::from_utf16_lossy(&class_buf[..(n as usize).min(class_buf.len())]);
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
        let tool_window = (ex as u32 & WS_EX_TOOLWINDOW.0) != 0;
        let style = GetWindowLongPtrW(h, GWL_STYLE);
        let child = (style as u32 & WS_CHILD.0) != 0;
        let cloaked = crate::engine::is_cloaked(h);
        let mut r = windows::Win32::Foundation::RECT::default();
        let (width, height) = if GetWindowRect(h, &mut r).is_ok() {
            (r.right - r.left, r.bottom - r.top)
        } else {
            (0, 0)
        };
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        AutoSnapFacts {
            visible,
            minimized,
            owned_visible,
            class,
            tool_window,
            child,
            cloaked,
            width,
            height,
            pid,
            own_pid: std::process::id(),
            elevation_blocked: crate::engine::elevation_blocks(h),
            in_attempted: attempted.contains_key(&hwnd),
            in_snapped: snapped.contains(&hwnd),
            min_window_px,
        }
    }
}

/* ============================== native loop ============================== */

/// Owns every Win32 object created on the main thread. Dropped on main so
/// `System`'s `Drop` destroys its tray/hotkey windows on the creating thread.
pub struct NativeLoop {
    hidden: HWND,
    overlay: HWND,
    /// Profile HUD window (F5), created lazily on first show; invalid
    /// until then.
    hud: HWND,
    /// Snap-assist window, created lazily on first show; invalid until
    /// then. Its mutable state lives in the thread-local `ASSIST_STATE`
    /// shared with the wndproc.
    assist: HWND,
    event: HANDLE,
    /// Second-instance "show window" signal (Task 4.4): waited on
    /// alongside `event` (index 1); invalid when creation failed at
    /// startup, in which case second instances fall back to the dialog.
    show_event: HANDLE,
    system: System,
    work: Rect,
    /// Native cached overlay zones (visualization + hit-testing only). Labels
    /// arrive via `SetZones`; the worker never uses this cache for the move.
    zones: Vec<OverlayZone>,
    hover_zone: i32,
    tints: Vec<(u8, u8, u8)>,
    inactive_alpha: u8,
    active_alpha: u8,
    /// D4: runtime layout-enabled state mirrored from `RebuildMenu`. When
    /// false, Ctrl+drag must never show the overlay (the worker would reject
    /// the drop as inactive), so the gesture is ignored entirely.
    enabled: bool,
    /// F1 drag-snap trigger options, seeded from Settings at startup and
    /// refreshed by `SetDragSnapOptions` thereafter.
    drag_snap: DragSnapOptions,
    /// F6 span anchor: the first hovered zone id when span mode engaged
    /// during the current drag; `None` outside a span drag.
    span_anchor: Option<i32>,
    /// F6 span union rect (bounding box of anchor + hovered zones) for the
    /// current drag frame; `None` for a single-zone drag.
    span_union: Option<Rect>,
    /// F7 auto-snap toggle mirror (`SetAutoSnap`); true only while both
    /// WinEvent hooks are actually installed.
    auto_snap_enabled: bool,
    /// F7 `EVENT_OBJECT_SHOW` hook; null when not installed.
    show_hook: HWINEVENTHOOK,
    /// F4 `EVENT_SYSTEM_MOVESIZESTART` hook; null when not installed.
    movesize_hook: HWINEVENTHOOK,
    /// F7 SHOW settle-debounce (first-seen per hwnd).
    show_debounce: ShowDebounce,
    /// F7 hwnds sent to the worker, awaiting `AutoSnapResult` (send time
    /// kept for the 30 s TTL expiry).
    attempted: HashMap<isize, Instant>,
    /// F7 hwnds successfully auto-snapped (never re-attempted while alive).
    snapped: HashSet<isize>,
    /// F4 Pass 3 unsnap mirror: wholesale replacement from `UnsnapMirror`
    /// messages; consulted only for the drag-start restore decision.
    unsnap_mirror: HashMap<isize, windows::Win32::Foundation::RECT>,
    /// N1: applied-profile zone rects from the latest `UnsnapMirror`
    /// payload (ids are positional — `window_matches_zone` ignores them).
    /// Drag-start validation accepts a match against these as well as
    /// the selected-profile zones in `self.zones`.
    applied_zones: Vec<(i32, Rect)>,
    /// Feature A: deadline until which the zones stay flashed after a
    /// profile switch; `None` when no flash is showing.
    flash_until: Option<Instant>,
    /// Feature B: saved state of the window made transparent for the
    /// current drag; `None` when transparency is not applied.
    drag_transparency: Option<DragTransparency>,
    /// Perf H1: cached overlay DIB (memory DC + bitmap + bits), created
    /// lazily on first paint and reused across frames while shown; released
    /// on hide (idle RAM) and recreated lazily on the next paint, or when
    /// the work-area size changes. Handles are invalid until first creation
    /// and after `release_overlay_dib`. The bitmap stays selected into
    /// `overlay_dc` for the cache's whole lifetime, so `overlay_bits` is
    /// dereferenced only while selected (the old per-paint discipline).
    overlay_dc: HDC,
    overlay_bitmap: HBITMAP,
    overlay_bits: *mut c_void,
    /// Object displaced by selecting `overlay_bitmap` at creation; restored
    /// on release before the bitmap/DC are deleted.
    overlay_old: HGDIOBJ,
    /// Work-area size the cached DIB was created for.
    overlay_size: (i32, i32),
    /// Perf H1b (Phase 2): when true, the next `paint_overlay` must
    /// full-clear and repaint every zone (zone-set/style/work-area/show
    /// transitions, DIB recreation, upload failure). Starts true so the
    /// first paint is always full.
    overlay_full_dirty: bool,
    /// Perf H1b: dynamic overlay state painted by the last successful
    /// `paint_overlay`. A paint whose current hover/span state matches
    /// these (and `overlay_full_dirty` is false) is skipped entirely —
    /// the DIB and the layered-window surface already show exactly that
    /// frame. Otherwise the dirty clips are the previous + current hover
    /// and span rects.
    overlay_prev_hover: i32,
    overlay_prev_span: Option<Rect>,
    overlay_prev_span_anchor: Option<i32>,
}

impl NativeLoop {
    /// Create the hidden window, overlay, tray/hotkeys and shutdown event.
    /// Must be called on the main thread after the HTTP port is known.
    pub fn new(
        cfg: &AppConfig,
        queue: Arc<NativeQueue>,
        event: HANDLE,
        show_event: HANDLE,
        hotkey_failures: HotkeyFailures,
    ) -> Result<Self, String> {
        // SAFETY: GetModuleHandleW(None) returns the current module's HINSTANCE
        // or an error; no caller pointers are involved.
        let hinstance = unsafe { GetModuleHandleW(None) }.map_err(|e| e.to_string())?;

        // Register the hidden-window class once; tolerate a duplicate class
        // (ERROR_CLASS_ALREADY_EXISTS = 1410) from a prior instance in-process.
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance.into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        // SAFETY: `wc` is a local, correctly initialized WNDCLASSW whose
        // lpszClassName points to a 'static wide literal. The pointer is valid
        // for the duration of the call and RegisterClassW copies the class data.
        let atom = unsafe { RegisterClassW(&wc) };
        if atom == 0 {
            // SAFETY: GetLastError takes no arguments and reads thread-local
            // error state only.
            let err = unsafe { windows::Win32::Foundation::GetLastError() };
            if err.0 != 1410 {
                return Err(format!("RegisterClassW failed: {err:?}"));
            }
        }

        let oc = WNDCLASSW {
            lpfnWndProc: Some(overlay_wndproc),
            hInstance: hinstance.into(),
            lpszClassName: OVERLAY_CLASS,
            ..Default::default()
        };
        // SAFETY: same contract as the hidden class registration above.
        let oatom = unsafe { RegisterClassW(&oc) };
        if oatom == 0 {
            // SAFETY: GetLastError takes no arguments.
            let err = unsafe { windows::Win32::Foundation::GetLastError() };
            if err.0 != 1410 {
                return Err(format!("overlay RegisterClassW failed: {err:?}"));
            }
        }

        let hc = WNDCLASSW {
            lpfnWndProc: Some(hud_wndproc),
            hInstance: hinstance.into(),
            lpszClassName: HUD_CLASS,
            ..Default::default()
        };
        // SAFETY: same contract as the hidden class registration above.
        let hatom = unsafe { RegisterClassW(&hc) };
        if hatom == 0 {
            // SAFETY: GetLastError takes no arguments.
            let err = unsafe { windows::Win32::Foundation::GetLastError() };
            if err.0 != 1410 {
                return Err(format!("hud RegisterClassW failed: {err:?}"));
            }
        }

        // Publish the queue before creating the window so WndProc can never
        // observe an uninitialized queue.
        let _ = WND_QUEUE.set(queue.clone());

        // SAFETY: CLASS is a registered 'static wide string; HWND_MESSAGE is a
        // valid parent constant; all other arguments are by value. The returned
        // HWND is checked by CreateWindowExW's Result.
        let hidden = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                CLASS,
                w!(""),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(hinstance.into()),
                None,
            )
        }
        .map_err(|e| format!("hidden window creation failed: {e}"))?;

        let work = crate::engine::work_area();
        // SAFETY: OVERLAY_CLASS is registered; the layered/ex-transparent/
        // topmost/no-activate/toolwindow styles are valid flags; all coordinates
        // are by value. WS_EX_TRANSPARENT makes it click-through, WS_EX_TOPMOST
        // keeps it above every app, WS_EX_TOOLWINDOW keeps it off the taskbar.
        let overlay = match unsafe {
            CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE,
                OVERLAY_CLASS,
                w!(""),
                WS_POPUP,
                work.x,
                work.y,
                work.w,
                work.h,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
        } {
            Ok(h) => h,
            Err(e) => {
                // SAFETY: `hidden` is a valid window created above on this thread.
                unsafe {
                    let _ = DestroyWindow(hidden);
                }
                return Err(format!("overlay window creation failed: {e}"));
            }
        };

        // Always-on 100 ms safety drain (§3.4). WM_TIMER is low-priority and
        // survives modal loops, so no payload can be stranded.
        // SAFETY: `hidden` is a valid window created above; no callback pointer
        // is supplied (TIMERPROC(None)), so messages go to its WndProc.
        let timer = unsafe { SetTimer(Some(hidden), TIMER_SAFETY_DRAIN, 100, None) };
        if timer == 0 {
            tracing::warn!("SetTimer failed; native queue safety drain unavailable");
        }

        let system = match System::with_config(cfg, hotkey_failures) {
            Ok(s) => s,
            Err(e) => {
                // Partial init: destroy the windows already created so a failed
                // startup never leaks a hidden window or overlay (the headless
                // path must not rely on process exit for cleanup).
                // SAFETY: both handles are valid windows created above on this
                // thread; kill the safety timer first.
                unsafe {
                    let _ = KillTimer(Some(hidden), TIMER_SAFETY_DRAIN);
                    let _ = DestroyWindow(overlay);
                    let _ = DestroyWindow(hidden);
                }
                return Err(format!("tray/hotkey init failed: {e}"));
            }
        };

        // Send an initial full-state refresh so the tray reflects applied and
        // selected profiles from the very first frame.
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
        notifier.rebuild_menu(TrayMenuState {
            applied: cfg.active_profile.clone(),
            selected: cfg.active_profile.clone(),
            profiles: cfg.profiles.keys().cloned().collect(),
            enabled: true,
        });
        notifier.set_toggle_label(true);
        // Startup overlay zones include labels from the selected profile so the
        // very first drag already shows index badges and short zone names.
        let initial_zones: Vec<OverlayZone> = {
            let area = crate::engine::work_area();
            let profile = cfg.active();
            crate::engine_core::compute_zones(profile, area)
                .into_iter()
                .zip(profile.zones.iter())
                .map(|((id, rect), zone)| OverlayZone {
                    id,
                    rect,
                    label: zone.label.clone(),
                })
                .collect()
        };
        notifier.set_zones(initial_zones.clone());
        // F1/F4/F7 startup syncs: drag-snap options (incl. restore gate)
        // and the auto-snap toggle seed the native thread from Settings.
        notifier.sync_drag_snap_options(&cfg.settings);
        notifier.sync_auto_snap(&cfg.settings);
        // Drain the initial payloads now (before the loop starts) so they are
        // applied on the first iteration.
        drain_into_pending();

        let tints = cfg
            .settings
            .zone_tints
            .iter()
            .map(|s| parse_tint(s))
            .collect();

        // The caller publishes the HWND slot after construction (startup step 4).

        let mut this = Self {
            hidden,
            overlay,
            hud: HWND::default(),
            assist: HWND::default(),
            event,
            show_event,
            system,
            work,
            zones: initial_zones,
            hover_zone: -1,
            tints,
            inactive_alpha: cfg.settings.overlay_inactive_alpha,
            active_alpha: cfg.settings.overlay_active_alpha,
            enabled: true,
            drag_snap: DragSnapOptions::from_settings(&cfg.settings),
            span_anchor: None,
            span_union: None,
            auto_snap_enabled: false,
            show_hook: HWINEVENTHOOK(std::ptr::null_mut()),
            movesize_hook: HWINEVENTHOOK(std::ptr::null_mut()),
            show_debounce: ShowDebounce::default(),
            attempted: HashMap::new(),
            snapped: HashSet::new(),
            unsnap_mirror: HashMap::new(),
            applied_zones: Vec::new(),
            flash_until: None,
            drag_transparency: None,
            overlay_dc: HDC::default(),
            overlay_bitmap: HBITMAP::default(),
            overlay_bits: std::ptr::null_mut(),
            overlay_old: HGDIOBJ::default(),
            overlay_size: (0, 0),
            overlay_full_dirty: true,
            overlay_prev_hover: -1,
            overlay_prev_span: None,
            overlay_prev_span_anchor: None,
        };
        // F7: install the WinEvent hooks now when the setting is on (the
        // queued SetAutoSnap message re-asserts the same state idempotently).
        this.set_auto_snap(cfg.settings.auto_snap_new_windows);
        Ok(this)
    }

    /// Publish the hidden HWND to producers (startup step 4 gate).
    pub fn publish_hwnd(&self, slot: &Arc<OnceLock<HwndSend>>) {
        let _ = slot.set(HwndSend(self.hidden.0));
    }

    /// Refresh the locally cached zone rectangles used by the overlay and
    /// drag-release hit testing. Driven by `NativeMessage::SetZones` from the
    /// worker after every state change.
    pub fn set_zones(&mut self, zones: Vec<OverlayZone>) {
        // Snap assist: a GEOMETRY change invalidates the offer (the
        // target zone may have moved/vanished). The worker re-pushes
        // identical geometry after every mutating command (incl. the
        // MoveWindow that just showed the assist), so only an actual
        // id/rect change hides it.
        let geometry_changed = zones.len() != self.zones.len()
            || zones
                .iter()
                .zip(self.zones.iter())
                .any(|(a, b)| a.id != b.id || a.rect != b.rect);
        self.zones = zones;
        // Perf H1b: a new zone set invalidates the painted buffer.
        self.overlay_full_dirty = true;
        if geometry_changed {
            self.hide_snap_assist();
        }
    }

    /// Refresh the drag-snap trigger options from a Settings change (F1) so
    /// the next drag uses the new modifier/toggles without a restart. Also
    /// gates the MOVESIZESTART hook (F4 drag-start restore) on
    /// `restore_unsnap_size`, independently of the auto-snap toggle
    /// (audit Pass 3 fix 1: the two hooks have separate lifecycles).
    pub fn set_drag_snap_options(&mut self, opts: DragSnapOptions) {
        self.drag_snap = opts;
        self.set_movesize_hook(opts.restore_unsnap_size);
    }

    /// Install/unhook ONLY the MOVESIZESTART hook (F4 drag-start restore),
    /// gated by `restore_unsnap_size`. Idempotent via handle null checks.
    fn set_movesize_hook(&mut self, enabled: bool) {
        if enabled && self.movesize_hook.0.is_null() {
            // SAFETY: `win_event_proc` is a plain extern "system" fn with
            // the WINEVENTPROC signature; hmod None (out-of-context).
            let hook = unsafe {
                SetWinEventHook(
                    EVENT_SYSTEM_MOVESIZESTART,
                    EVENT_SYSTEM_MOVESIZESTART,
                    None,
                    Some(win_event_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            };
            if hook.0.is_null() {
                tracing::warn!(
                    "MOVESIZESTART hook installation failed; drag-start restore stays off"
                );
                return;
            }
            self.movesize_hook = hook;
            tracing::info!("MOVESIZESTART hook installed (drag-start restore)");
        } else if !enabled && !self.movesize_hook.0.is_null() {
            // SAFETY: `self.movesize_hook` is a live handle installed on
            // this thread and not yet unhooked (nulled immediately below).
            unsafe {
                let _ = UnhookWinEvent(self.movesize_hook);
            }
            self.movesize_hook = HWINEVENTHOOK(std::ptr::null_mut());
            tracing::info!("MOVESIZESTART hook removed (restore-unsnap off)");
        }
    }

    /// Install/unhook ONLY the SHOW hook (F7 auto-snap) to match the
    /// auto-snap toggle. The MOVESIZESTART hook (F4 drag-start restore) is
    /// gated separately by `restore_unsnap_size` via
    /// [`Self::set_movesize_hook`] (audit Pass 3 fix 1: separate lifecycles).
    /// Idempotent: enabling while enabled (or disabling while disabled) is
    /// a no-op. A null handle from `SetWinEventHook` logs a warning and
    /// leaves the feature off.
    fn set_auto_snap(&mut self, enabled: bool) {
        if enabled == self.auto_snap_enabled {
            return;
        }
        if enabled {
            let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
            // SAFETY: `win_event_proc` is a plain extern "system" fn with
            // the WINEVENTPROC signature; hmod None (out-of-context, no
            // DLL injection); idProcess/idThread 0 = all processes/threads.
            let show_hook = unsafe {
                SetWinEventHook(
                    EVENT_OBJECT_SHOW,
                    EVENT_OBJECT_SHOW,
                    None,
                    Some(win_event_proc),
                    0,
                    0,
                    flags,
                )
            };
            if show_hook.0.is_null() {
                tracing::warn!("SHOW hook installation failed; auto-snap stays off");
                return;
            }
            self.show_hook = show_hook;
            self.auto_snap_enabled = true;
            tracing::info!("SHOW hook installed (auto-snap)");
        } else {
            if !self.show_hook.0.is_null() {
                // SAFETY: `self.show_hook` is a live handle installed on
                // this thread and not yet unhooked (nulled immediately below).
                unsafe {
                    let _ = UnhookWinEvent(self.show_hook);
                }
                self.show_hook = HWINEVENTHOOK(std::ptr::null_mut());
            }
            self.auto_snap_enabled = false;
            self.show_debounce.clear();
            self.attempted.clear();
            self.snapped.clear();
            tracing::info!("SHOW hook removed (auto-snap off)");
        }
    }

    /// Unhook both WinEvent hooks exactly once (handles nulled after the
    /// call, so repeat calls are no-ops).
    fn unhook_win_events(&mut self) {
        for hook in [&mut self.show_hook, &mut self.movesize_hook] {
            if !hook.0.is_null() {
                // SAFETY: `hook` is a live handle installed on this thread
                // and not yet unhooked (nulled immediately below).
                unsafe {
                    let _ = UnhookWinEvent(*hook);
                }
                *hook = HWINEVENTHOOK(std::ptr::null_mut());
            }
        }
    }

    /// Replace the unsnap mirror wholesale (F4 Pass 3): the worker's
    /// latest full cache state wins. The applied zones (N1) ride along
    /// in the same payload and replace wholesale too.
    fn set_unsnap_mirror(&mut self, entries: Vec<(isize, RectDto)>, applied_zones: Vec<RectDto>) {
        self.unsnap_mirror = mirror_from_entries(entries);
        self.applied_zones = applied_zones
            .into_iter()
            .enumerate()
            .map(|(i, r)| {
                (
                    i as i32,
                    Rect {
                        x: r.x,
                        y: r.y,
                        w: r.w,
                        h: r.h,
                    },
                )
            })
            .collect();
    }

    /// Drain WinEvent callback stores and do all hook-driven work on the
    /// native tick (F7/F4): SHOW debounce → eligibility re-check →
    /// `AutoSnapWindow`; MOVESIZESTART → drag-start restore. Runs every
    /// loop iteration; cheap when no events are pending.
    fn process_win_events(&mut self, cmd_tx: &mpsc::Sender<Command>) {
        let events = WIN_EVENT_PENDING.with(|p| std::mem::take(&mut *p.borrow_mut()));
        let now = Instant::now();
        for (hwnd, event, at) in events {
            match event {
                EVENT_OBJECT_SHOW => self.show_debounce.observe(hwnd, at),
                EVENT_SYSTEM_MOVESIZESTART => self.on_move_size_start(hwnd, cmd_tx),
                _ => {}
            }
        }
        self.prune_auto_snap_sets(now);
        if !self.auto_snap_enabled || !self.enabled {
            // Feature off or layout disabled: never send, never accumulate.
            self.show_debounce.clear();
            return;
        }
        let ready = self.show_debounce.ready(now, SHOW_SETTLE);
        if ready.is_empty() {
            return;
        }
        let min_window_px = crate::config::loaded_settings().min_window_px;
        for hwnd in ready {
            if self.attempted.contains_key(&hwnd) || self.snapped.contains(&hwnd) {
                continue;
            }
            let facts = gather_auto_snap_facts(hwnd, min_window_px, &self.attempted, &self.snapped);
            if !auto_snap_eligible(&facts) {
                continue;
            }
            self.attempted.insert(hwnd, now);
            let (reply, _) = oneshot::channel();
            if let Err(e) = cmd_tx.send(Command {
                payload: CommandPayload::AutoSnapWindow { hwnd },
                reply,
            }) {
                tracing::warn!(error = %e, hwnd, "failed to forward auto-snap to worker");
                self.attempted.remove(&hwnd);
            }
        }
    }

    /// Prune attempted/snapped/debounce by `IsWindow` (only when
    /// non-empty) and expire attempted entries older than
    /// `ATTEMPTED_TTL` (dropped-result recovery).
    fn prune_auto_snap_sets(&mut self, now: Instant) {
        if !self.attempted.is_empty() {
            self.attempted
                .retain(|h, at| now.duration_since(*at) < ATTEMPTED_TTL && window_alive(*h));
        }
        if !self.snapped.is_empty() {
            self.snapped.retain(|h| window_alive(*h));
        }
        if !self.show_debounce.is_empty() {
            self.show_debounce
                .first_seen
                .retain(|h, _| window_alive(*h));
        }
    }

    /// F4 drag-start restore: on MOVESIZESTART, when the setting is on,
    /// the cursor is not a resize cursor, and the mirror holds the hwnd,
    /// validate that the window is still snapped (its current rect
    /// matches a cached zone) before acting:
    ///
    /// - Still snapped → synchronously restore the cached size keeping
    ///   the current top-left and drop the mirror entry. The worker
    ///   cache entry is deliberately NOT consumed here: the Windows move
    ///   loop may override this synchronous restore during the drag (the
    ///   window keeps its zone size while moving), so consuming the
    ///   worker entry at drag start left the drop-outside
    ///   `RestoreUnsnap` with nothing to restore. The worker entry is
    ///   consumed only by drop-outside `RestoreUnsnap` or Win+Down unsnap.
    /// - No longer snapped (plain drag-away already restored the size,
    ///   or the user resized by hand) → the entry is stale: drop the
    ///   mirror entry and send `UnsnapConsumed` so the worker drops its
    ///   entry too. Without this, the worker's next full-mirror re-push
    ///   would resurrect the stale entry and a later drag-start would
    ///   restore the old pre-snap size over a manual resize.
    fn on_move_size_start(&mut self, hwnd: isize, cmd_tx: &mpsc::Sender<Command>) {
        // N5: MOVESIZESTART fires system-wide for every window move;
        // bail before any frame-rect read, zone-vec allocation or
        // cursor check when the mirror holds nothing for this hwnd.
        if !self.unsnap_mirror.contains_key(&hwnd) {
            return;
        }
        // Current window frame rect for the snapped check. Zone rects are
        // visible-frame rects, so this must use DWM extended frame bounds
        // (via the engine helper), not `GetWindowRect`, whose invisible
        // resize borders would inflate the size past the 2px tolerance
        // and misclassify every snapped window as stale. A failed read
        // yields a zero rect, which matches no zone (→ Stale for a dead
        // window).
        let current = crate::engine::window_frame_rect(HWND(hwnd as *mut _));
        let zones: Vec<(i32, Rect)> = self.zones.iter().map(|z| (z.id, z.rect)).collect();
        match drag_start_action(
            &mut self.unsnap_mirror,
            hwnd,
            self.drag_snap.restore_unsnap_size,
            is_resize_cursor(),
            current,
            &zones,
            &self.applied_zones,
        ) {
            DragStartAction::None => {}
            DragStartAction::Restore(rect) => {
                let restored =
                    crate::engine::restore_window_size_keep_top_left(HWND(hwnd as *mut _), rect);
                tracing::info!(hwnd, restored, "drag-start unsnap restore");
            }
            DragStartAction::Stale => {
                tracing::info!(
                    hwnd,
                    "drag-start unsnap entry stale (window no longer snapped); dropping worker entry"
                );
                let (reply, _) = oneshot::channel();
                if let Err(e) = cmd_tx.send(Command {
                    payload: CommandPayload::UnsnapConsumed { hwnd },
                    reply,
                }) {
                    tracing::warn!(error = %e, hwnd, "failed to forward UnsnapConsumed to worker");
                }
            }
        }
    }

    /// Refresh cached overlay colours/alpha from a Settings change so the next
    /// drag paints with the new values without a restart (§3.3 step 4).
    pub fn set_overlay_style(
        &mut self,
        tints: Vec<(u8, u8, u8)>,
        inactive_alpha: u8,
        active_alpha: u8,
    ) {
        if !tints.is_empty() {
            self.tints = tints;
        }
        self.inactive_alpha = inactive_alpha;
        self.active_alpha = active_alpha;
        // Perf H1b: restyling invalidates the painted buffer.
        self.overlay_full_dirty = true;
    }

    /// Run the message loop. Returns when the shutdown event is signalled or
    /// WM_QUIT is retrieved. Window destruction happens in `finish`, after all
    /// producers have been joined (§3.6 steps 10–12).
    pub fn run(
        &mut self,
        cmd_tx: mpsc::Sender<Command>,
        shutdown: &ShutdownHandle,
        to_ui: &tokio_mpsc::UnboundedSender<UiEvent>,
    ) {
        let mut gesture = GestureState::default();
        // Tray profile switches are sent as guarded commands; their oneshot
        // replies are polled here so a 409 dirty_state can open the D2
        // confirmation (legacy modal or GUI dialog, via the presenter)
        // without blocking the message loop on a busy worker.
        let mut pending_applies: Vec<(String, oneshot::Receiver<Result<Value, ApiError>>)> =
            Vec::new();
        // At most one dirty-confirm at a time; later tray applies wait in
        // `pending_applies` until it resolves.
        let mut pending_confirm: Option<(String, oneshot::Receiver<crate::host::DirtyOutcome>)> =
            None;
        // Save dispatched for a pending tray switch (Save answer): the
        // clean ProfileApply retry is released only when this reply lands
        // Ok (see `poll_pending_save_for_switch`).
        let mut pending_save_for_switch: Option<(
            String,
            oneshot::Receiver<Result<Value, ApiError>>,
        )> = None;
        // Exit confirmation (Task 1.4): a `StateGet` probe in flight, then
        // the GUI dirty-confirm answer. A second Exit while either is
        // pending is ignored (single-shot), so intents cannot stack.
        let mut pending_exit_probe: Option<oneshot::Receiver<Result<Value, ApiError>>> = None;
        let mut pending_exit: Option<oneshot::Receiver<crate::host::DirtyOutcome>> = None;
        loop {
            let timeout = loop_timeout_ms(gesture.active, self.flash_until, Instant::now());
            // SAFETY: `self.event` is a valid manual-reset event created before
            // the loop and closed only after it exits; `self.show_event` is
            // likewise valid when present (invalid = excluded from the
            // slice). The handle slice lives for the duration of the call;
            // QS_ALLINPUT + MWMO_INPUTAVAILABLE ensure queued messages are
            // never missed.
            let handles = [self.event, self.show_event];
            let wait_handles: &[HANDLE] = if self.show_event.is_invalid() {
                &handles[..1]
            } else {
                &handles[..]
            };
            let wait = unsafe {
                MsgWaitForMultipleObjectsEx(
                    Some(wait_handles),
                    timeout,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            if wait == WAIT_OBJECT_0 {
                break; // shutdown event (index 0)
            }
            if wait.0 == WAIT_OBJECT_0.0 + 1 {
                // Second instance asked us to show the editor (Task 4.4):
                // forward through the same FocusEditor path tray clicks
                // use; the GUI focuses or opens (restoring minimized).
                let _ = to_ui.send(UiEvent::FocusEditor { view: View::Editor });
            }

            // Drain all queued messages. Never filter by HWND: WM_QUIT has a
            // NULL hwnd and must not be hidden.
            loop {
                let mut msg = MSG::default();
                // SAFETY: `msg` is a local, aligned MSG that lives for the call;
                // PM_REMOVE consumes the message; no HWND filter is applied.
                let got = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) };
                if !got.as_bool() {
                    break;
                }
                if msg.message == WM_QUIT {
                    // Defensive: WM_QUIT normally arrives only after trigger()
                    // posted WM_STOP, but any other source (e.g. an external
                    // quit request) must still run the full §3.6 sequence so
                    // SSE and Axum are closed before main joins them. trigger()
                    // is idempotent, so this is a no-op on the normal path.
                    shutdown.trigger();
                    return;
                }
                // SAFETY: `msg` was just filled by PeekMessageW and is valid.
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            // Apply payloads drained by WndProc (and the safety timer).
            self.apply_pending(&cmd_tx, shutdown);

            // WinEvent hook events (F7/F4): the callback only stored them;
            // all processing happens here on the tick.
            self.process_win_events(&cmd_tx);

            // Native → worker: hotkeys and tray clicks. Tray editor actions
            // are forwarded to the GPUI side directly; everything else goes to
            // the worker as before.
            for action in self.system.poll() {
                match action {
                    Action::ProfileApply(name) => {
                        // While a dirty-confirm (or its Save) is in flight,
                        // a new tray apply would race the pending switch:
                        // skip it (logged) instead of queueing behind it.
                        if pending_confirm.is_some() || pending_save_for_switch.is_some() {
                            tracing::debug!(profile = %name, "tray profile apply ignored while dirty-confirm pending");
                        } else {
                            // D6/D2: route tray profile clicks through the guarded
                            // ProfileApply command so a dirty draft yields 409
                            // instead of being silently overwritten.
                            let (reply, rx) = oneshot::channel();
                            if let Err(e) = cmd_tx.send(Command {
                                payload: CommandPayload::ProfileApply {
                                    name: name.clone(),
                                    discard_dirty: false,
                                },
                                reply,
                            }) {
                                tracing::warn!(error = %e, "failed to forward tray profile apply");
                            } else {
                                pending_applies.push((name, rx));
                            }
                        }
                    }
                    Action::OpenEditor => {
                        let _ = to_ui.send(UiEvent::FocusEditor { view: View::Editor });
                    }
                    Action::ShowSettings => {
                        let _ = to_ui.send(UiEvent::FocusEditor {
                            view: View::Settings,
                        });
                    }
                    Action::Exit => {
                        // Tray Exit and the Exit hotkey both funnel through
                        // this one arm. Probe worker dirty state first
                        // (read-only StateGet), then always route through
                        // the GUI decider with Exit intent: only the GUI
                        // can see unapplied form edits, and it answers
                        // immediately (no dialog) when both are clean.
                        if pending_exit_probe.is_some() || pending_exit.is_some() {
                            tracing::debug!("exit already pending confirmation; ignoring");
                        } else {
                            let (reply, rx) = oneshot::channel();
                            if let Err(e) = cmd_tx.send(Command {
                                payload: CommandPayload::StateGet,
                                reply,
                            }) {
                                // Worker unreachable (dead): Exit must still
                                // stop the process instead of being dropped.
                                tracing::warn!(
                                    error = %e,
                                    "failed to forward exit probe; triggering shutdown directly"
                                );
                                shutdown.trigger();
                            } else {
                                pending_exit_probe = Some(rx);
                            }
                        }
                    }
                    other => {
                        let (reply, _) = oneshot::channel();
                        if let Err(e) = cmd_tx.send(Command {
                            payload: CommandPayload::Action(other),
                            reply,
                        }) {
                            tracing::warn!(error = %e, "failed to forward native action to worker");
                        }
                    }
                }
            }

            // Resolve a pending dirty-confirm without blocking the loop. The
            // legacy presenter already replied synchronously (its modal ran
            // inside `confirm_dirty`); the GUI presenter replies when its
            // dialog closes.
            poll_pending_confirm(
                &mut pending_confirm,
                &cmd_tx,
                &mut pending_applies,
                &mut pending_save_for_switch,
            );
            // Release the clean retry as soon as the switch Save lands,
            // before draining apply replies below.
            poll_pending_save_for_switch(
                &mut pending_save_for_switch,
                &cmd_tx,
                &mut pending_applies,
            );
            poll_pending_exit(
                &mut pending_exit_probe,
                &mut pending_exit,
                &cmd_tx,
                shutdown,
                to_ui,
            );

            // Poll tray-apply replies without blocking. A DirtyState reply
            // opens the D2 confirmation via the presenter; Discard re-sends
            // with the discard flag, Cancel leaves state untouched. While a
            // confirmation is pending, later applies wait their turn.
            let mut i = 0;
            while i < pending_applies.len() {
                if pending_confirm.is_some() || pending_save_for_switch.is_some() {
                    break;
                }
                match pending_applies[i].1.try_recv() {
                    Ok(result) => {
                        let (name, _) = pending_applies.remove(i);
                        // F5 HUD (tray/hotkey path): show on a successful
                        // apply reply. The worker sends its SetZones
                        // refresh right after the reply and both wake
                        // paths (WM_WAKE / safety timer) apply pending
                        // messages before this poll, so the cached zones
                        // already describe the applied profile.
                        if result.is_ok() {
                            let pct_zones = self.cached_zones_pct();
                            self.show_profile_hud(&name, &pct_zones);
                            // Feature A: flash the applied zones alongside
                            // the HUD on this tray/hotkey path (never on
                            // GUI Apply, which never reaches this handler).
                            self.flash_zones();
                        }
                        if let Some(pair) = handle_tray_apply_reply(result, &name, to_ui) {
                            pending_confirm = Some(pair);
                        }
                    }
                    Err(oneshot::error::TryRecvError::Empty) => i += 1,
                    Err(oneshot::error::TryRecvError::Closed) => {
                        tracing::warn!("tray profile apply reply channel closed");
                        pending_applies.remove(i);
                    }
                }
            }

            // Gesture detection (§3.7): global key state, focus-independent.
            // Escape is polled BEFORE normal gesture-end handling so a cancel
            // takes priority over a drop on the same iteration (WP5 / AC10).
            // While the layout is disabled (D4) the overlay is never shown, so
            // a Ctrl+drag cannot highlight zones whose drop would be ignored.
            let inputs = gesture_inputs(&self.drag_snap);
            let escape = escape_down();
            let (next, step) = gesture_step(
                self.enabled,
                inputs,
                escape,
                self.drag_snap,
                gesture,
                cursor_pos(),
                drag_threshold(),
            );
            gesture = next;
            match step {
                GestureStep::Begin => {
                    // A drag owns the overlay: any flash in progress ends.
                    self.flash_until = None;
                    // A new gesture dismisses any showing snap assist.
                    self.hide_snap_assist();
                    self.clear_span();
                    self.show_overlay();
                    self.update_overlay(gesture.span_active);
                    self.begin_drag_transparency();
                }
                GestureStep::Track => self.update_overlay(gesture.span_active),
                GestureStep::End => {
                    self.restore_drag_transparency();
                    self.hide_overlay();
                    self.on_drag_release(&cmd_tx);
                    self.clear_span();
                }
                GestureStep::Cancel => {
                    self.restore_drag_transparency();
                    self.hide_overlay();
                    self.clear_span();
                }
                GestureStep::EscapeCancel => {
                    // Latched cancel: hide, clear hover, and NEVER send a drop.
                    self.restore_drag_transparency();
                    self.hide_overlay();
                    self.hover_zone = -1;
                    self.clear_span();
                }
                GestureStep::Idle => {}
            }

            // Feature A: expire an undisturbed flash on this tick.
            self.tick_flash(gesture.active);

            // Snap assist: forward thumbnail clicks, arm/dismiss edges.
            self.tick_snap_assist(&cmd_tx);

            if shutdown.is_shutting_down() {
                break;
            }
        }
    }

    fn apply_pending(&mut self, cmd_tx: &mpsc::Sender<Command>, shutdown: &ShutdownHandle) {
        let messages = PENDING.with(|cell| cell.replace(Vec::new()));
        for msg in messages {
            match msg {
                NativeMessage::RebuildMenu {
                    applied,
                    selected,
                    profiles,
                    enabled,
                } => {
                    // Mirror the authoritative enabled flag so gesture
                    // detection can suppress the overlay while disabled (D4).
                    self.enabled = enabled;
                    self.system
                        .rebuild_profiles(&applied, &selected, &profiles, enabled);
                }
                NativeMessage::SetToggleLabel { enabled } => self.system.set_toggle_label(enabled),
                NativeMessage::ReregisterHotkeys { hotkeys } => {
                    self.system.reregister_hotkeys(&hotkeys);
                    // Acknowledge completion so the worker emits a
                    // post-registration `state-changed` (U-03). Without this the
                    // UI can refresh before registration finishes and read a
                    // stale failure list. The reply is intentionally dropped:
                    // this is a fire-and-forget notification, and the ack
                    // command mutates no state, so it cannot feed back into
                    // another native message.
                    let (reply, _) = oneshot::channel();
                    if let Err(e) = cmd_tx.send(Command {
                        payload: CommandPayload::HotkeyRegistrationFinished,
                        reply,
                    }) {
                        tracing::warn!(error = %e, "failed to send hotkey registration ack");
                    }
                }
                NativeMessage::SetZones { zones } => self.set_zones(zones),
                NativeMessage::SetOverlayStyle {
                    tints,
                    inactive_alpha,
                    active_alpha,
                } => self.set_overlay_style(tints, inactive_alpha, active_alpha),
                NativeMessage::SetDragSnapOptions {
                    modifier_vk,
                    right_click,
                    always,
                    restore_unsnap_size,
                    drag_transparent,
                } => self.set_drag_snap_options(DragSnapOptions {
                    modifier_vk,
                    right_click,
                    always,
                    restore_unsnap_size,
                    drag_transparent,
                }),
                NativeMessage::ShowProfileHud { name, zones } => {
                    self.show_profile_hud(&name, &zones)
                }
                NativeMessage::FlashZones => self.flash_zones(),
                NativeMessage::SetAutoSnap { enabled } => self.set_auto_snap(enabled),
                NativeMessage::AutoSnapResult { hwnd, snapped } => {
                    apply_auto_snap_result(&mut self.attempted, &mut self.snapped, hwnd, snapped)
                }
                NativeMessage::UnsnapMirror {
                    entries,
                    applied_zones,
                } => self.set_unsnap_mirror(entries, applied_zones),
                NativeMessage::ShowOverlay => self.show_overlay(),
                NativeMessage::HideOverlay => self.hide_overlay(),
                NativeMessage::ShowSnapAssist {
                    anchor,
                    target_zone,
                    target_rect,
                    candidates,
                } => self.show_snap_assist(anchor, target_zone, target_rect, candidates),
                NativeMessage::HideSnapAssist => self.hide_snap_assist(),
                NativeMessage::Shutdown => shutdown.trigger(),
            }
        }
    }

    fn show_overlay(&mut self) {
        // Perf H1b: the layered surface may not survive a hide/show cycle
        // (and zones may have changed while hidden), so the next paint
        // after a show is always a full repaint.
        self.overlay_full_dirty = true;
        // SAFETY: `self.overlay` is a valid window created on this thread.
        unsafe {
            let _ = ShowWindow(self.overlay, SW_SHOW);
        }
    }

    fn hide_overlay(&mut self) {
        // SAFETY: `self.overlay` is a valid window created on this thread.
        unsafe {
            let _ = ShowWindow(self.overlay, SW_HIDE);
        }
        // Idle RAM: every hide path (gesture End/Cancel/EscapeCancel, flash
        // expiry, explicit HideOverlay) funnels through here, so release
        // the cached full-screen DIB (~31 MiB at 3840x2112) now instead of
        // retaining it until exit. `ensure_overlay_dib` recreates it lazily
        // on the next paint (which then full-repaints: release and recreate
        // both set `overlay_full_dirty`). Idempotent when never created.
        self.release_overlay_dib();
    }

    /// Feature A: flash the zones for 500 ms — show the overlay with no
    /// hovered zone (every zone at its inactive alpha) and (re)set the
    /// hide deadline. A re-flash simply resets the deadline.
    fn flash_zones(&mut self) {
        self.hover_zone = -1;
        self.flash_until = Some(flash_deadline(Instant::now()));
        self.show_overlay();
        self.paint_overlay();
    }

    /// Feature A tick: hide the flashed overlay once its deadline has
    /// passed and no gesture owns it. A gesture Begin clears
    /// `flash_until` outright (see the run loop), so this only fires
    /// for an undisturbed flash.
    fn tick_flash(&mut self, gesture_active: bool) {
        if flash_should_hide(self.flash_until, Instant::now(), gesture_active) {
            self.flash_until = None;
            self.hide_overlay();
        }
    }

    /// Feature B: make the window under the cursor translucent for the
    /// drag that just Began. Skips our own windows and elevation-blocked
    /// windows; any Win32 failure is logged and leaves the drag normal.
    fn begin_drag_transparency(&mut self) {
        if self.drag_transparency.is_some() {
            return;
        }
        let (x, y) = cursor_pos();
        let Some(hwnd) = crate::engine::window_at(x, y) else {
            return;
        };
        let window_pid = crate::engine::window_pid(hwnd);
        let own = is_own_pid(window_pid, std::process::id());
        let blocked = crate::engine::elevation_blocks(hwnd);
        if !should_make_transparent(self.drag_snap.drag_transparent, own, blocked) {
            if self.drag_snap.drag_transparent {
                tracing::debug!(
                    hwnd = hwnd.0 as isize,
                    own,
                    blocked,
                    "drag transparency skipped for window"
                );
            }
            return;
        }
        // SAFETY: `hwnd` came from `window_at` (WindowFromPoint +
        // GetAncestor) on this thread and is null-checked there; every
        // call below takes it by value and reads no caller memory beyond
        // the out-params declared here. `IsWindow` guards reuse.
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return;
            }
            let exstyle = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let was_layered = (exstyle as u32 & WS_EX_LAYERED.0) != 0;
            let mut prev_alpha = 255u8;
            let mut prev_colorkey = 0u32;
            let mut prev_flags = LWA_ALPHA.0;
            if was_layered {
                let mut alpha = 255u8;
                let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
                let mut key = COLORREF(0);
                match GetLayeredWindowAttributes(
                    hwnd,
                    Some(&mut key),
                    Some(&mut alpha),
                    Some(&mut flags),
                ) {
                    Ok(()) => {
                        prev_alpha = alpha;
                        prev_colorkey = key.0;
                        prev_flags = flags.0;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, hwnd = hwnd.0 as isize, "GetLayeredWindowAttributes failed; assuming opaque alpha");
                    }
                }
            }
            let new_exstyle = transparency_apply_exstyle(exstyle);
            windows::Win32::Foundation::SetLastError(windows::Win32::Foundation::WIN32_ERROR(0));
            let prev = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_exstyle);
            if prev == 0 && windows::Win32::Foundation::GetLastError().0 != 0 {
                tracing::warn!(
                    hwnd = hwnd.0 as isize,
                    "SetWindowLongPtr(WS_EX_LAYERED) failed; drag proceeds opaque"
                );
                return;
            }
            if let Err(e) =
                SetLayeredWindowAttributes(hwnd, COLORREF(0), DRAG_TRANSPARENT_ALPHA, LWA_ALPHA)
            {
                tracing::warn!(error = %e, hwnd = hwnd.0 as isize, "SetLayeredWindowAttributes failed; rolling back exstyle");
                if !was_layered {
                    let cleared = transparency_clear_exstyle(new_exstyle);
                    let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, cleared);
                }
                return;
            }
            self.drag_transparency = Some(DragTransparency {
                hwnd: hwnd.0 as isize,
                was_layered,
                prev_colorkey,
                prev_alpha,
                prev_flags,
            });
            tracing::debug!(
                hwnd = hwnd.0 as isize,
                was_layered,
                prev_alpha,
                "drag window made transparent"
            );
        }
    }

    /// Feature B: restore the dragged window's layered state. Guarded by
    /// `IsWindow`; failures are logged, never panicked on.
    fn restore_drag_transparency(&mut self) {
        let Some(state) = self.drag_transparency.take() else {
            return;
        };
        let hwnd = HWND(state.hwnd as *mut _);
        // SAFETY: `state.hwnd` was a live window when saved; `IsWindow`
        // re-validates it before any other call touches it.
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                tracing::debug!(
                    hwnd = state.hwnd,
                    "drag transparency restore skipped: window gone"
                );
                return;
            }
            match transparency_restore(&state) {
                TransparencyRestore::RestoreLayered {
                    colorkey,
                    alpha,
                    flags,
                } => {
                    if let Err(e) = SetLayeredWindowAttributes(
                        hwnd,
                        COLORREF(colorkey),
                        alpha,
                        LAYERED_WINDOW_ATTRIBUTES_FLAGS(flags),
                    ) {
                        tracing::warn!(error = %e, hwnd = state.hwnd, "restoring layered attributes failed");
                    }
                }
                TransparencyRestore::ClearLayered => {
                    let current = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                    let cleared = transparency_clear_exstyle(current);
                    windows::Win32::Foundation::SetLastError(
                        windows::Win32::Foundation::WIN32_ERROR(0),
                    );
                    let prev = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, cleared);
                    if prev == 0 && windows::Win32::Foundation::GetLastError().0 != 0 {
                        tracing::warn!(
                            hwnd = state.hwnd,
                            "clearing WS_EX_LAYERED on restore failed"
                        );
                    }
                }
            }
        }
    }

    /// Create the HUD window on first use (F5). Native-thread owned,
    /// layered/click-through/no-activate/topmost/tool, hidden until shown.
    fn ensure_hud_window(&mut self) -> bool {
        if !self.hud.is_invalid() {
            return true;
        }
        // SAFETY: GetModuleHandleW(None) returns the current module's
        // HINSTANCE or an error; no caller pointers are involved.
        let hinstance = match unsafe { GetModuleHandleW(None) } {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(error = %e, "HUD: GetModuleHandleW failed");
                return false;
            }
        };
        let (hx, hy) = hud_window_pos(self.work, HUD_W, HUD_H);
        // SAFETY: HUD_CLASS is registered in `new`; all coordinates are by
        // value. The window starts hidden (no SW_SHOW) and is painted via
        // UpdateLayeredWindow before it is shown.
        match unsafe {
            CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE,
                HUD_CLASS,
                w!(""),
                WS_POPUP,
                hx,
                hy,
                HUD_W,
                HUD_H,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
        } {
            Ok(h) => {
                self.hud = h;
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "HUD window creation failed");
                false
            }
        }
    }

    /// Show the profile HUD (F5): paint once, show, and (re)start the
    /// 1500 ms auto-hide timer. Re-show kills the previous timer first so
    /// rapid profile switches reset the hide deadline.
    fn show_profile_hud(&mut self, name: &str, zones: &[crate::ui_core::geometry::RectPct]) {
        tracing::info!(profile = %name, zones = zones.len(), "showing profile HUD");
        if !self.ensure_hud_window() {
            return;
        }
        self.paint_hud(name, zones);
        // SAFETY: `self.hud` is a valid window created on this thread.
        unsafe {
            let _ = KillTimer(Some(self.hud), TIMER_PROFILE_HUD);
            let _ = ShowWindow(self.hud, SW_SHOW);
            let timer_id = SetTimer(Some(self.hud), TIMER_PROFILE_HUD, HUD_HIDE_MS, None);
            if timer_id == 0 {
                // N6: without the auto-hide timer the HUD would stick
                // forever — hide it immediately instead.
                tracing::warn!("HUD SetTimer failed; hiding HUD immediately");
                let _ = ShowWindow(self.hud, SW_HIDE);
            }
        }
    }

    fn hide_hud(&self) {
        if self.hud.is_invalid() {
            return;
        }
        // SAFETY: `self.hud` is a valid window created on this thread.
        unsafe {
            let _ = KillTimer(Some(self.hud), TIMER_PROFILE_HUD);
            let _ = ShowWindow(self.hud, SW_HIDE);
        }
    }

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
    fn show_snap_assist(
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
    fn hide_snap_assist(&mut self) {
        assist_hide();
    }

    /// Per-tick snap-assist housekeeping: forward a thumbnail click as
    /// `MoveWindow`, arm on the first observed LMB-up, dismiss on an
    /// armed outside click edge / Esc edge / deadline expiry.
    fn tick_snap_assist(&mut self, cmd_tx: &mpsc::Sender<Command>) {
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

    /// Paint the HUD once per show (F5): dark card, profile name, and a
    /// mini zone preview scaled into the card. Same DIB/GDI pattern as the
    /// overlay; handles are local and released before returning.
    fn paint_hud(&self, name: &str, zones: &[crate::ui_core::geometry::RectPct]) {
        if self.hud.is_invalid() {
            return;
        }
        // SAFETY: all GDI handles below are local, checked, and released
        // exactly once before returning. The DIB bits pointer is used only
        // while the bitmap is selected into the DC.
        unsafe {
            let screen_dc = windows::Win32::Graphics::Gdi::GetDC(None);
            if screen_dc.is_invalid() {
                return;
            }
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.is_invalid() {
                let _ = windows::Win32::Graphics::Gdi::ReleaseDC(None, screen_dc);
                return;
            }
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: HUD_W,
                biHeight: -HUD_H, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bitmap =
                match CreateDIBSection(Some(mem_dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::warn!(error = %e, "HUD CreateDIBSection failed");
                        let _ = DeleteDC(mem_dc);
                        let _ = windows::Win32::Graphics::Gdi::ReleaseDC(None, screen_dc);
                        return;
                    }
                };
            if bits.is_null() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(mem_dc);
                let _ = windows::Win32::Graphics::Gdi::ReleaseDC(None, screen_dc);
                return;
            }
            let old = SelectObject(mem_dc, bitmap.into());
            let pixels = std::slice::from_raw_parts_mut(
                bits as *mut u8,
                (HUD_W as usize) * (HUD_H as usize) * 4,
            );
            pixels.fill(0);
            let stride = HUD_W as usize;
            // Card background.
            blit_rect(
                pixels,
                stride,
                (0, 0, HUD_W as usize, HUD_H as usize),
                (24, 28, 38, 235),
            );
            // Mini zone preview.
            let preview = (10i32, 34i32, 200i32, 66i32);
            let rects = hud_preview_rects(zones, preview);
            for (idx, (x0, y0, x1, y1)) in rects.iter().enumerate() {
                let (r, g, b) = if self.tints.is_empty() {
                    (110, 168, 254)
                } else {
                    self.tints[idx % self.tints.len()]
                };
                blit_rect(
                    pixels,
                    stride,
                    (*x0 as usize, *y0 as usize, *x1 as usize, *y1 as usize),
                    (r, g, b, 210),
                );
                let edge = (r, g, b, 255u8);
                blit_rect(
                    pixels,
                    stride,
                    (*x0 as usize, *y0 as usize, *x1 as usize, (*y0 + 1) as usize),
                    edge,
                );
                blit_rect(
                    pixels,
                    stride,
                    (*x0 as usize, (*y1 - 1) as usize, *x1 as usize, *y1 as usize),
                    edge,
                );
                blit_rect(
                    pixels,
                    stride,
                    (*x0 as usize, *y0 as usize, (*x0 + 1) as usize, *y1 as usize),
                    edge,
                );
                blit_rect(
                    pixels,
                    stride,
                    ((*x1 - 1) as usize, *y0 as usize, *x1 as usize, *y1 as usize),
                    edge,
                );
            }
            // Profile name (best-effort GDI text, like the overlay labels).
            let font = GetStockObject(DEFAULT_GUI_FONT);
            if !font.is_invalid() {
                let old_font = SelectObject(mem_dc, font);
                let _ = SetBkMode(mem_dc, TRANSPARENT);
                let _ = SetTextColor(mem_dc, COLORREF(0x00FFFFFF));
                let text: Vec<u16> = truncate_label(name, 28).encode_utf16().collect();
                let _ = TextOutW(mem_dc, 10, 8, &text);
                if !old_font.is_invalid() {
                    let _ = SelectObject(mem_dc, old_font);
                }
                // GDI may leave glyph alpha at 0; make drawn pixels opaque.
                for px in pixels.as_chunks_mut::<4>().0 {
                    if px[3] == 0 && (px[0] != 0 || px[1] != 0 || px[2] != 0) {
                        px[3] = 255;
                    }
                }
            }
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let (hx, hy) = hud_window_pos(self.work, HUD_W, HUD_H);
            let pt_src = POINT::default();
            let size = SIZE {
                cx: HUD_W,
                cy: HUD_H,
            };
            let pt_dst = POINT { x: hx, y: hy };
            if let Err(e) = UpdateLayeredWindow(
                self.hud,
                None,
                Some(&pt_dst),
                Some(&size),
                Some(mem_dc),
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                UPDATE_LAYERED_WINDOW_FLAGS(ULW_ALPHA.0),
            ) {
                tracing::warn!(error = %e, "HUD UpdateLayeredWindow failed");
            }
            if !old.is_invalid() {
                let _ = SelectObject(mem_dc, old);
            }
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(mem_dc);
            let _ = windows::Win32::Graphics::Gdi::ReleaseDC(None, screen_dc);
        }
    }

    fn update_overlay(&mut self, span_active: bool) {
        let (x, y) = cursor_pos();
        let hover = overlay_zone_at(&self.zones, x, y);
        self.hover_zone = hover.unwrap_or(-1);
        // F6 span tracking: the anchor is the first hovered zone while span
        // mode is engaged; with no hover yet there is no anchor and the
        // drag stays on the single-zone path.
        self.span_anchor = next_span_anchor(self.span_anchor, hover, span_active);
        self.span_union = span_union_for(
            self.span_anchor.and_then(|id| self.zone_rect(id)),
            hover.and_then(|id| self.zone_rect(id)),
        );
        self.paint_overlay();
    }

    fn zone_rect(&self, id: i32) -> Option<Rect> {
        self.zones.iter().find(|z| z.id == id).map(|z| z.rect)
    }

    fn clear_span(&mut self) {
        self.span_anchor = None;
        self.span_union = None;
    }

    /// Cached overlay zones converted to percent rects of the work area
    /// (F5 tray HUD preview source).
    fn cached_zones_pct(&self) -> Vec<crate::ui_core::geometry::RectPct> {
        self.zones
            .iter()
            .map(|z| crate::ui_core::geometry::RectPct {
                x: if self.work.w > 0 {
                    (z.rect.x - self.work.x) as f32 / self.work.w as f32 * 100.0
                } else {
                    0.0
                },
                y: if self.work.h > 0 {
                    (z.rect.y - self.work.y) as f32 / self.work.h as f32 * 100.0
                } else {
                    0.0
                },
                w: if self.work.w > 0 {
                    z.rect.w as f32 / self.work.w as f32 * 100.0
                } else {
                    0.0
                },
                h: if self.work.h > 0 {
                    z.rect.h as f32 / self.work.h as f32 * 100.0
                } else {
                    0.0
                },
            })
            .collect()
    }

    fn on_drag_release(&self, cmd_tx: &mpsc::Sender<Command>) {
        let (x, y) = cursor_pos();
        let hover = overlay_zone_at(&self.zones, x, y);
        // `window_at` wraps its own Win32 calls with documented SAFETY notes;
        // the overlay is click-through so the underlying app is returned.
        let hwnd = crate::engine::window_at(x, y).map(|h| h.0 as isize);
        let Some(hwnd) = hwnd else {
            return;
        };
        // B1: never snap/restore ZoneFlow's own window — a drag ending
        // over our own editor/tray-host window is not a drop target.
        // Covers MoveWindow, MoveWindowUnion and RestoreUnsnap alike.
        let window_pid =
            crate::engine::window_pid(windows::Win32::Foundation::HWND(hwnd as *mut _));
        if is_own_pid(window_pid, std::process::id()) {
            tracing::debug!(hwnd, "drag release over own window ignored");
            return;
        }
        // F6 span end: a union spanning two different zones goes to the
        // worker as MoveWindowUnion (validated there against the
        // authoritative zones).
        if let (Some(union), Some(anchor)) = (self.span_union, self.span_anchor) {
            if hover.is_some() && hover != Some(anchor) {
                let (reply, _) = oneshot::channel();
                if let Err(e) = cmd_tx.send(Command {
                    payload: CommandPayload::MoveWindowUnion {
                        hwnd,
                        rect: RectDto {
                            x: union.x,
                            y: union.y,
                            w: union.w,
                            h: union.h,
                        },
                    },
                    reply,
                }) {
                    tracing::warn!(error = %e, "failed to forward span release to worker");
                }
                return;
            }
        }
        match hover {
            Some(zone_id) => {
                let (reply, _) = oneshot::channel();
                if let Err(e) = cmd_tx.send(Command {
                    payload: CommandPayload::MoveWindow {
                        hwnd,
                        zone_id,
                        from_assist: false,
                    },
                    reply,
                }) {
                    tracing::warn!(error = %e, "failed to forward drag release to worker");
                }
            }
            None => {
                // F4 drop-outside: no zone hovered, so the worker restores
                // the cached pre-snap size (no-op when the setting is off
                // or no entry exists). EscapeCancel/Cancel never reach
                // here — they send nothing.
                let (reply, _) = oneshot::channel();
                if let Err(e) = cmd_tx.send(Command {
                    payload: CommandPayload::RestoreUnsnap { hwnd },
                    reply,
                }) {
                    tracing::warn!(error = %e, "failed to forward unsnap restore to worker");
                }
            }
        }
    }

    /// Release the cached overlay DIB exactly once. Idempotent: handles are
    /// invalidated here, so the `Drop` backstop after `finish()` is a no-op.
    fn release_overlay_dib(&mut self) {
        // Perf H1b: whatever follows a release recreates the DIB, and a
        // fresh DIB must be fully repainted before it is uploaded.
        self.overlay_full_dirty = true;
        if self.overlay_bitmap.is_invalid() {
            return;
        }
        // SAFETY: `overlay_bitmap` is selected into `overlay_dc` (since
        // creation) and both are valid handles owned by this loop on this
        // thread. Restore the displaced object first, then delete the
        // bitmap and DC exactly once.
        unsafe {
            if !self.overlay_old.is_invalid() {
                let _ = SelectObject(self.overlay_dc, self.overlay_old);
            }
            let _ = DeleteObject(self.overlay_bitmap.into());
            let _ = DeleteDC(self.overlay_dc);
        }
        self.overlay_dc = HDC::default();
        self.overlay_bitmap = HBITMAP::default();
        self.overlay_bits = std::ptr::null_mut();
        self.overlay_old = HGDIOBJ::default();
        self.overlay_size = (0, 0);
    }

    /// Ensure the cached overlay DIB exists at the current work-area size,
    /// creating it lazily on first paint (and again after a hide released
    /// it) and recreating only on a size change (perf H1: the old code
    /// allocated a full-screen DIB per frame).
    /// Returns `false` — after logging, mirroring the old per-paint failure
    /// behavior — when creation failed; the caller then skips this paint.
    /// On failure the cache is left invalid and nothing is leaked.
    fn ensure_overlay_dib(&mut self) -> bool {
        if !self.overlay_bitmap.is_invalid() && self.overlay_size == (self.work.w, self.work.h) {
            return true;
        }
        self.release_overlay_dib();
        // SAFETY: creation discipline mirrors the old per-paint code. The
        // screen DC is released as soon as the compatible DC exists (the
        // memory DC is independent afterwards); every failure path deletes
        // what was created. On success the bitmap stays selected into the
        // DC for the cache's lifetime and `overlay_bits` is non-null.
        unsafe {
            let screen_dc = windows::Win32::Graphics::Gdi::GetDC(None);
            if screen_dc.is_invalid() {
                return false;
            }
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            let _ = windows::Win32::Graphics::Gdi::ReleaseDC(None, screen_dc);
            if mem_dc.is_invalid() {
                return false;
            }
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: self.work.w,
                biHeight: -self.work.h, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bitmap =
                match CreateDIBSection(Some(mem_dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::warn!(error = %e, "CreateDIBSection failed");
                        let _ = DeleteDC(mem_dc);
                        return false;
                    }
                };
            if bits.is_null() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(mem_dc);
                return false;
            }
            let old = SelectObject(mem_dc, bitmap.into());
            self.overlay_dc = mem_dc;
            self.overlay_bitmap = bitmap;
            self.overlay_bits = bits;
            self.overlay_old = old;
            self.overlay_size = (self.work.w, self.work.h);
            // Perf H1b: a freshly created DIB holds no valid frame.
            self.overlay_full_dirty = true;
            true
        }
    }

    /// Paint the layered overlay with per-zone alpha via `UpdateLayeredWindow`.
    /// Each zone is filled with its tint at the configured alpha and outlined;
    /// the hovered zone gets a thicker, fully opaque highlight border. The DIB
    /// is cached across frames while shown (perf H1) and released on hide
    /// (`hide_overlay`), in `finish()`, and by the `Drop` backstop.
    ///
    /// Perf H1b (Phase 2, measured): only the dynamic state (hover zone +
    /// span union) changes between drag frames, so a paint whose dynamic
    /// state matches the previous frame is skipped entirely, and otherwise
    /// only the previous + current dynamic rects are cleared and repainted
    /// (zones intersecting those clips, blits clipped to them, labels only
    /// for repainted zones). Zone-set/style/work-area/show transitions and
    /// upload failures force a full repaint. The upload itself remains the
    /// classic full-window `UpdateLayeredWindow`: measured upload share was
    /// ~29% of paint time (CPU buffer work dominated), below the >50%
    /// threshold for adopting `UpdateLayeredWindowIndirect`.
    fn paint_overlay(&mut self) {
        if self.zones.is_empty() || self.tints.is_empty() {
            return;
        }
        if !self.ensure_overlay_dib() {
            return;
        }
        // Unchanged dynamic state: the DIB and the layered-window surface
        // already show exactly this frame (perf H1b skip).
        if !self.overlay_full_dirty
            && self.overlay_prev_hover == self.hover_zone
            && self.overlay_prev_span == self.span_union
            && self.overlay_prev_span_anchor == self.span_anchor
        {
            return;
        }
        let full_rect = (
            0usize,
            0usize,
            self.work.w.max(0) as usize,
            self.work.h.max(0) as usize,
        );
        let mut full = self.overlay_full_dirty;
        let mut clips: Vec<(usize, usize, usize, usize)> = vec![full_rect];
        if !full {
            let prev_hover_rect = if self.overlay_prev_hover >= 0 {
                self.zone_rect(self.overlay_prev_hover)
            } else {
                None
            };
            let curr_hover_rect = if self.hover_zone >= 0 {
                self.zone_rect(self.hover_zone)
            } else {
                None
            };
            clips = overlay_dirty_clips(
                prev_hover_rect,
                curr_hover_rect,
                self.overlay_prev_span,
                self.span_union,
                self.work,
            );
            if clips.is_empty() {
                // Dynamic state changed but every rect fell outside the
                // work area (or vanished): fall back to a safe full repaint.
                full = true;
                clips = vec![full_rect];
            }
        }
        // SAFETY: `ensure_overlay_dib` left a valid bitmap selected into
        // `overlay_dc` with a non-null bits pointer; the bits are used only
        // here, while the bitmap remains selected. The DIB is intentionally
        // NOT deselected/deleted per frame — it is cached and released
        // exactly once by `release_overlay_dib`.
        unsafe {
            let mem_dc = self.overlay_dc;
            let pixels = std::slice::from_raw_parts_mut(
                self.overlay_bits as *mut u8,
                (self.work.w as usize) * (self.work.h as usize) * 4,
            );
            let stride = self.work.w as usize;
            if full {
                pixels.fill(0);
            } else {
                // Clear only the dirty clips; everything outside them keeps
                // the previous frame's (still correct) pixels.
                for clip in &clips {
                    clear_buffer_rect(pixels, stride, *clip);
                }
            }
            for (idx, zone) in self.zones.iter().enumerate() {
                let Some(zrect) = buffer_rect(zone.rect, self.work) else {
                    continue;
                };
                if !clips.iter().any(|c| buf_rects_intersect(zrect, *c)) {
                    continue;
                }
                let (r, g, b) = self.tints[idx % self.tints.len()];
                let hovered = zone.id == self.hover_zone;
                let alpha = if hovered {
                    self.active_alpha
                } else {
                    self.inactive_alpha
                };
                let (x0, y0, x1, y1) = zrect;
                // Zone body at the configured alpha.
                blit_rect_clipped(pixels, stride, zrect, (r, g, b, alpha), &clips);
                // Outline: thicker and fully opaque on the hovered zone, a
                // subtle brighter edge elsewhere so every drop target is clear.
                let border = if hovered { 3usize } else { 1usize };
                let edge_alpha = if hovered {
                    255
                } else {
                    alpha.saturating_add(40).min(200)
                };
                let edge = (r, g, b, edge_alpha);
                blit_rect_clipped(
                    pixels,
                    stride,
                    (x0, y0, x1, (y0 + border).min(y1)),
                    edge,
                    &clips,
                );
                blit_rect_clipped(
                    pixels,
                    stride,
                    (x0, y1.saturating_sub(border).max(y0), x1, y1),
                    edge,
                    &clips,
                );
                blit_rect_clipped(
                    pixels,
                    stride,
                    (x0, y0, (x0 + border).min(x1), y1),
                    edge,
                    &clips,
                );
                blit_rect_clipped(
                    pixels,
                    stride,
                    (x1.saturating_sub(border).max(x0), y0, x1, y1),
                    edge,
                    &clips,
                );
            }

            // F6 span: fill the bounding-box union at the active alpha
            // with a bright outline, over the per-zone inactive paint.
            if let Some(union) = self.span_union {
                if let Some(urect) = buffer_rect(union, self.work) {
                    if clips.iter().any(|c| buf_rects_intersect(urect, *c)) {
                        let (r, g, b) = self
                            .span_anchor
                            .and_then(|id| {
                                self.zones
                                    .iter()
                                    .position(|z| z.id == id)
                                    .map(|idx| self.tints[idx % self.tints.len()])
                            })
                            .unwrap_or(self.tints[0]);
                        let (ux0, uy0, ux1, uy1) = urect;
                        blit_rect_clipped(
                            pixels,
                            stride,
                            urect,
                            (r, g, b, self.active_alpha),
                            &clips,
                        );
                        let border = 3usize;
                        let edge = (r, g, b, 255u8);
                        blit_rect_clipped(
                            pixels,
                            stride,
                            (ux0, uy0, ux1, (uy0 + border).min(uy1)),
                            edge,
                            &clips,
                        );
                        blit_rect_clipped(
                            pixels,
                            stride,
                            (ux0, uy1.saturating_sub(border).max(uy0), ux1, uy1),
                            edge,
                            &clips,
                        );
                        blit_rect_clipped(
                            pixels,
                            stride,
                            (ux0, uy0, (ux0 + border).min(ux1), uy1),
                            edge,
                            &clips,
                        );
                        blit_rect_clipped(
                            pixels,
                            stride,
                            (ux1.saturating_sub(border).max(ux0), uy0, ux1, uy1),
                            edge,
                            &clips,
                        );
                    }
                }
            }

            // Draw index badges and short labels last so they sit above the
            // zone fills. Best-effort: text failure never blocks the overlay.
            draw_zone_labels(mem_dc, pixels, stride, &self.zones, self.work, &clips);

            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let pt_src = POINT::default();
            let size = SIZE {
                cx: self.work.w,
                cy: self.work.h,
            };
            let pt_dst = POINT {
                x: self.work.x,
                y: self.work.y,
            };
            match UpdateLayeredWindow(
                self.overlay,
                None,
                Some(&pt_dst),
                Some(&size),
                Some(mem_dc),
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                UPDATE_LAYERED_WINDOW_FLAGS(ULW_ALPHA.0),
            ) {
                Ok(()) => {
                    self.overlay_prev_hover = self.hover_zone;
                    self.overlay_prev_span = self.span_union;
                    self.overlay_prev_span_anchor = self.span_anchor;
                    self.overlay_full_dirty = false;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "UpdateLayeredWindow failed");
                    // Retry as a full repaint on the next tick instead of
                    // trusting the (possibly stale) window surface.
                    self.overlay_full_dirty = true;
                }
            }
            // DIB stays cached for the next frame while shown (perf H1);
            // released on hide and by `release_overlay_dib` in finish()/Drop.
        }
    }

    /// §3.6 steps 9–12: kill the timer, destroy windows, drop `System`, close
    /// the event. Called on main after Tokio and the worker have been joined.
    pub fn finish(mut self, queue: &NativeQueue) {
        // 8) Final drain — no producer can add more (all joined, accepting=false).
        for msg in queue.drain() {
            match msg {
                NativeMessage::RebuildMenu {
                    applied,
                    selected,
                    profiles,
                    enabled,
                } => {
                    // Mirror the authoritative enabled flag so gesture
                    // detection can suppress the overlay while disabled (D4).
                    self.enabled = enabled;
                    self.system
                        .rebuild_profiles(&applied, &selected, &profiles, enabled);
                }
                NativeMessage::SetToggleLabel { enabled } => self.system.set_toggle_label(enabled),
                NativeMessage::ReregisterHotkeys { hotkeys } => {
                    self.system.reregister_hotkeys(&hotkeys)
                }
                NativeMessage::SetZones { zones } => self.set_zones(zones),
                NativeMessage::SetOverlayStyle {
                    tints,
                    inactive_alpha,
                    active_alpha,
                } => self.set_overlay_style(tints, inactive_alpha, active_alpha),
                NativeMessage::SetDragSnapOptions {
                    modifier_vk,
                    right_click,
                    always,
                    restore_unsnap_size,
                    drag_transparent,
                } => self.set_drag_snap_options(DragSnapOptions {
                    modifier_vk,
                    right_click,
                    always,
                    restore_unsnap_size,
                    drag_transparent,
                }),
                NativeMessage::SetAutoSnap { enabled } => self.set_auto_snap(enabled),
                NativeMessage::AutoSnapResult { hwnd, snapped } => {
                    apply_auto_snap_result(&mut self.attempted, &mut self.snapped, hwnd, snapped)
                }
                NativeMessage::UnsnapMirror {
                    entries,
                    applied_zones,
                } => self.set_unsnap_mirror(entries, applied_zones),
                // Shutdown drain: never show the HUD while finishing.
                NativeMessage::ShowProfileHud { .. } => {}
                // Shutdown drain: never flash while finishing.
                NativeMessage::FlashZones => {}
                NativeMessage::ShowOverlay => self.show_overlay(),
                NativeMessage::HideOverlay => self.hide_overlay(),
                // Shutdown drain: never show the assist while finishing.
                NativeMessage::ShowSnapAssist { .. } => {}
                NativeMessage::HideSnapAssist => self.hide_snap_assist(),
                NativeMessage::Shutdown => {}
            }
        }

        // Feature B: never leave a dragged window translucent on shutdown.
        self.restore_drag_transparency();
        self.flash_until = None;

        // Unhook the WinEvent hooks before any window is destroyed (F7/F4);
        // idempotent — Drop re-checks and finds null handles.
        self.unhook_win_events();
        self.auto_snap_enabled = false;

        // 9) Kill the safety timer explicitly (DestroyWindow also kills it).
        // SAFETY: `self.hidden` is still valid; KillTimer takes no pointers.
        unsafe {
            if let Err(e) = KillTimer(Some(self.hidden), TIMER_SAFETY_DRAIN) {
                tracing::debug!(error = %e, "KillTimer failed (timer may already be gone)");
            }
        }

        // Perf H1: release the cached overlay DIB before its window is
        // destroyed (idempotent — the Drop backstop becomes a no-op).
        self.release_overlay_dib();

        // 10) Destroy overlay then hidden window. All producers are joined.
        // SAFETY: both handles are valid windows created on this thread and no
        // producer can post to them any more.
        unsafe {
            self.hide_hud();
            if !self.hud.is_invalid() {
                if let Err(e) = DestroyWindow(self.hud) {
                    tracing::warn!(error = %e, "DestroyWindow(hud) failed");
                }
            }
            // Snap assist: kill its timer + unregister thumbnails via
            // hide, then destroy the window (WM_DESTROY re-hides).
            self.hide_snap_assist();
            if !self.assist.is_invalid() {
                if let Err(e) = DestroyWindow(self.assist) {
                    tracing::warn!(error = %e, "DestroyWindow(assist) failed");
                }
            }
            if let Err(e) = DestroyWindow(self.overlay) {
                tracing::warn!(error = %e, "DestroyWindow(overlay) failed");
            }
            if let Err(e) = DestroyWindow(self.hidden) {
                tracing::warn!(error = %e, "DestroyWindow(hidden) failed");
            }
        }

        // 11) `self.system` drops here on main (tray/hotkey Drop destroys their
        // own HWNDs on the creating thread).

        // 12) Close the events last, after the wait loop exited and all producers
        // joined. SAFETY: `self.event` is valid and no other handle user remains.
        unsafe {
            if let Err(e) = CloseHandle(self.event) {
                tracing::warn!(error = %e, "CloseHandle(shutdown event) failed");
            }
            if !self.show_event.is_invalid() {
                if let Err(e) = CloseHandle(self.show_event) {
                    tracing::warn!(error = %e, "CloseHandle(show event) failed");
                }
            }
        }

        // Unregistering classes at process exit is optional; skip it to avoid
        // racing any other in-process instance.
    }
}

impl Drop for NativeLoop {
    fn drop(&mut self) {
        // Backstop for finish(): unregister assist thumbnails + kill
        // its timer (no-op once hidden).
        assist_hide();
        // Backstop for the finish() unhook: handles are nulled after the
        // first unhook, so this runs exactly once in effect.
        self.unhook_win_events();
        // Backstop for finish(): restore is a no-op once taken.
        self.restore_drag_transparency();
        // Backstop for finish(): release is a no-op once handles are invalid.
        self.release_overlay_dib();
    }
}

/// Pure gesture state owned by the native main thread (WP5 / AC10).
///
/// `cancelled_until_release` is a general "cancelled until release" latch: once
/// Escape cancels an active gesture OR the layout is disabled while the snap
/// condition and LeftButton are held, no new gesture may start until the
/// LeftButton is released. This prevents the next loop iteration (or a
/// mid-hold re-enable) from restarting the same held gesture. The snap
/// condition turning off mid-drag does NOT set this latch (see priority 3
/// in [`gesture_step`]): re-enabling snap in the same drag Begins again,
/// while a pre-existing Escape/disabled latch is preserved untouched.
///
/// F1 additions: `right_toggle` is the right-click toggle latch (XORed into
/// the snap condition while `right_click` is enabled; reset when the
/// LeftButton is released) and `prev_right_down` tracks the previous poll's
/// right-button state so only a fresh RMB *edge* while LMB is held flips it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct GestureState {
    active: bool,
    cancelled_until_release: bool,
    right_toggle: bool,
    prev_right_down: bool,
    /// B1: cursor position recorded on the LMB-down edge. A gesture may
    /// only Begin once the cursor has moved beyond the drag threshold
    /// from this point, so a plain click (always-snap mode included)
    /// never becomes a drag. Cleared on LMB release.
    down_pos: Option<(i32, i32)>,
    /// F6 span latch: toggled by a middle-click edge while LMB is held;
    /// reset when LMB is released.
    span_latch: bool,
    prev_middle_down: bool,
    /// F6 span mode for the current poll: secondary modifier held OR the
    /// span latch is on.
    span_active: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum GestureStep {
    /// Begin a drag: show and paint the overlay.
    Begin,
    /// Continue a drag: repaint the hover highlight.
    Track,
    /// End a drag: hide the overlay and send the drop to the worker.
    End,
    /// A drag was in flight when the layout was disabled: hide the overlay
    /// without sending a drop (the worker would reject it as inactive).
    Cancel,
    /// Escape during an active drag: latch cancel, hide, clear hover, NO drop.
    EscapeCancel,
    /// Nothing to do.
    Idle,
}

/// Decide the next gesture state and overlay action without any Win32 calls.
///
/// The snap condition (F1) is `always ? !modifier_held : modifier_held`,
/// XORed with the right-click toggle latch when that option is enabled
/// (an RMB edge while LMB is held flips the latch). A gesture is "down"
/// when the snap condition holds and LMB is held.
///
/// Priority order (WP5 / AC10, preserving D3/D4):
/// 1. Escape while active -> latch cancel, hide, clear, NO drop.
/// 2. LeftButton released -> clear latch + toggle; end a normal drag with a
///    drop, but a drag ended while disabled is still cancelled (D4).
/// 3. Snap condition off while LMB held (modifier released, always-mode
///    modifier pressed, or RMB toggled off) -> suppressed idle: hide the
///    in-flight overlay WITHOUT a drop (`Cancel` step, which only hides)
///    but do NOT set the cancel latch, so re-enabling snap in the same
///    drag Begins again. A latch already set by Escape/disabled/resize is
///    preserved (`held` carries it through), so those paths still cannot
///    restart mid-hold. Never-active drags just stay Idle. LMB release
///    while suppressed -> Idle, no drop (priority 2, `active` is false).
/// 4. Disabled layout while snap held -> never show; cancel in-flight
///    without a drop. ALWAYS set the latch so a mid-hold re-enable cannot
///    restart the gesture; it still needs an LMB release edge to clear.
/// 5. Latched + still held -> suppressed (no overlay show/update, no drop).
/// 6. Normal begin/track edges — gated by the B1 movement threshold:
///    `down_pos` is recorded on the LMB-down edge (the first poll that
///    sees LMB held with no recorded position, carried through every
///    held branch so snap-off/disabled polls still anchor it), and a
///    new gesture Begins only once the cursor has moved more than
///    `threshold` px from `down_pos` on either axis. A plain click
///    therefore never Begins (and never drops) in any mode, always-snap
///    included. Once active, the gesture stays active until release or
///    snap-off (existing semantics) regardless of further movement.
fn gesture_step(
    enabled: bool,
    inputs: GestureInputs,
    escape: bool,
    opts: DragSnapOptions,
    state: GestureState,
    cursor_pos: (i32, i32),
    threshold: i32,
) -> (GestureState, GestureStep) {
    // F1: RMB edge (fresh press while LMB held, option enabled) flips the
    // toggle latch for this and subsequent polls of the same drag.
    let rmb_edge =
        opts.right_click && inputs.right_down && !state.prev_right_down && inputs.left_down;
    let right_toggle = if rmb_edge {
        !state.right_toggle
    } else {
        state.right_toggle
    };
    let base_snap = if opts.always {
        !inputs.modifier_down
    } else {
        inputs.modifier_down
    };
    let snap = base_snap ^ (opts.right_click && right_toggle);

    // F6: a middle-click edge while LMB is held toggles the span latch.
    // Span mode is the secondary modifier held OR the latch on.
    let middle_edge = inputs.middle_down && !state.prev_middle_down && inputs.left_down;
    let span_latch = if middle_edge {
        !state.span_latch
    } else {
        state.span_latch
    };
    let span_active = inputs.secondary_down || span_latch;

    // B1: anchor `down_pos` on the LMB-down edge — the first held poll
    // with no recorded position. Carried through every held branch
    // below (snap-off, disabled, latched, resize) so the threshold is
    // always measured from where the button went down, not from where
    // snap happened to engage.
    // (An existing anchor is preserved even on an escape+release tick;
    // the release branch below resets it to `None` on the next poll.)
    let down_pos = state
        .down_pos
        .or_else(|| inputs.left_down.then_some(cursor_pos));

    // State carried through the non-release branches: toggle/edge tracking
    // always advance so a held RMB/MMB cannot produce a stale edge later.
    let held = GestureState {
        active: state.active,
        cancelled_until_release: state.cancelled_until_release,
        right_toggle,
        prev_right_down: inputs.right_down,
        down_pos,
        span_latch,
        prev_middle_down: inputs.middle_down,
        span_active,
    };

    // 1) Escape takes priority over normal gesture-end handling.
    if escape && state.active {
        return (
            GestureState {
                active: false,
                cancelled_until_release: true,
                ..held
            },
            GestureStep::EscapeCancel,
        );
    }

    // 2) LeftButton released: the only edge that clears the cancel latch
    //    and the right-click toggle. Only a normal active drag while
    //    enabled may drop.
    if !inputs.left_down {
        let step = if state.active {
            if enabled {
                GestureStep::End
            } else {
                GestureStep::Cancel
            }
        } else {
            GestureStep::Idle
        };
        return (
            GestureState {
                prev_right_down: inputs.right_down,
                prev_middle_down: inputs.middle_down,
                ..GestureState::default()
            },
            step,
        );
    }

    // 2b) Resize-cursor guard (F6): while LMB is down over a resize cursor
    //     the user is resizing, not moving — suppress snapping entirely
    //     (no overlay) and latch until LMB release, exactly like the
    //     disabled-layout branch, so the same held drag cannot start
    //     snapping when the cursor later changes shape.
    if inputs.resize_cursor {
        return (
            GestureState {
                active: false,
                cancelled_until_release: true,
                ..held
            },
            if state.active {
                GestureStep::Cancel
            } else {
                GestureStep::Idle
            },
        );
    }

    // 3) Snap condition off while LMB is still held: suppressed idle.
    //    Hide the in-flight overlay without a drop (`Cancel` only hides +
    //    clears span in the caller; `Idle` would leave the overlay shown),
    //    but do NOT set `cancelled_until_release`: toggling snap back on
    //    mid-hold (re-pressing the modifier, releasing the always-mode
    //    modifier, pressing RMB again) Begins again in the same drag.
    //    `held` preserves any latch already set by Escape/disabled/resize,
    //    so those paths still cannot restart mid-hold.
    if !snap {
        if state.active {
            return (
                GestureState {
                    active: false,
                    ..held
                },
                GestureStep::Cancel,
            );
        }
        return (
            GestureState {
                active: false,
                ..held
            },
            GestureStep::Idle,
        );
    }

    // 4) Disabled layout while held: never show; cancel in-flight without a
    //    drop (D3/D4). ALWAYS latch cancellation so re-enabling mid-hold cannot
    //    restart the gesture, whether it began disabled or was disabled mid-drag.
    if !enabled {
        return (
            GestureState {
                active: false,
                cancelled_until_release: true,
                ..held
            },
            if state.active {
                GestureStep::Cancel
            } else {
                GestureStep::Idle
            },
        );
    }

    // 5) Keys still held after a cancel: stay suppressed until LMB release.
    if state.cancelled_until_release {
        return (held, GestureStep::Idle);
    }

    // 6) Normal edges. An already-active gesture tracks regardless of
    //    movement; a new one must first cross the B1 threshold from
    //    `down_pos` (either axis, strictly greater). On the poll that
    //    records `down_pos`, cursor == down_pos, so it cannot Begin —
    //    a click without movement stays Idle and releases as Idle.
    if state.active {
        (held, GestureStep::Track)
    } else {
        let moved = match held.down_pos {
            Some((dx, dy)) => {
                (cursor_pos.0 - dx).abs() > threshold || (cursor_pos.1 - dy).abs() > threshold
            }
            None => false,
        };
        if moved {
            (
                GestureState {
                    active: true,
                    ..held
                },
                GestureStep::Begin,
            )
        } else {
            (held, GestureStep::Idle)
        }
    }
}

/// B1 drag threshold in pixels: `SM_CXDRAG`/`SM_CYDRAG` (the system
/// drag-distance metrics), cached once, falling back to 4px when the
/// metrics are unavailable/non-positive.
fn drag_threshold() -> i32 {
    static THRESHOLD: OnceLock<i32> = OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        // SAFETY: GetSystemMetrics takes a metric constant by value and
        // reads no caller memory.
        unsafe {
            let t = GetSystemMetrics(SM_CXDRAG).max(GetSystemMetrics(SM_CYDRAG));
            if t <= 0 {
                4
            } else {
                t
            }
        }
    })
}

/// B1 own-window guard (pure): a drag release over ZoneFlow's own
/// window must never snap/restore it. `window_pid == 0` (query failed)
/// never equals a real own pid, so it does not skip.
fn is_own_pid(window_pid: u32, own_pid: u32) -> bool {
    window_pid != 0 && window_pid == own_pid
}

/// Global modifier/right/left-button state (§3.7, F1). `GetAsyncKeyState`
/// reads physical key state at call time, is focus-independent, and tests
/// the 0x8000 high bit. The modifier VK comes from the live options, so a
/// Settings change takes effect on the next poll.
fn gesture_inputs(opts: &DragSnapOptions) -> GestureInputs {
    // SAFETY: GetAsyncKeyState takes an i32 virtual-key code by value, reads no
    // caller memory, and has no preconditions beyond a valid VK constant.
    unsafe {
        let left_down = (GetAsyncKeyState(VK_LBUTTON) as u16 & 0x8000) != 0;
        GestureInputs {
            modifier_down: (GetAsyncKeyState(opts.modifier_vk) as u16 & 0x8000) != 0,
            right_down: (GetAsyncKeyState(VK_RBUTTON) as u16 & 0x8000) != 0,
            left_down,
            secondary_down: (GetAsyncKeyState(secondary_vk(opts.modifier_vk)) as u16 & 0x8000) != 0,
            middle_down: (GetAsyncKeyState(VK_MBUTTON) as u16 & 0x8000) != 0,
            // F6 resize guard is only consulted while LMB is down.
            resize_cursor: left_down && is_resize_cursor(),
        }
    }
}

/// Whether the current cursor is one of the system resize cursors
/// (IDC_SIZENS/WE/NESW/NWSE), loaded once and cached (F6). Custom cursors
/// never match and simply proceed (documented limitation, plan §8).
fn is_resize_cursor() -> bool {
    static RESIZE_CURSORS: OnceLock<Vec<usize>> = OnceLock::new();
    let cursors = RESIZE_CURSORS.get_or_init(|| {
        // SAFETY: LoadCursorW with a system cursor name (None instance)
        // returns a shared system cursor handle or an error; handles are
        // compared by value only and never destroyed.
        unsafe {
            [IDC_SIZENS, IDC_SIZEWE, IDC_SIZENESW, IDC_SIZENWSE]
                .iter()
                .filter_map(|name| LoadCursorW(None, *name).ok())
                .map(|h: HCURSOR| h.0 as usize)
                .collect()
        }
    });
    // SAFETY: `info` is a local aligned CURSORINFO; cbSize must be set
    // before the call. GetCursorInfo writes only to it.
    unsafe {
        let mut info = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut info).is_err() {
            return false;
        }
        cursors.contains(&(info.hCursor.0 as usize))
    }
}

/// Next span anchor (F6): while span mode is engaged the anchor is the
/// first hovered zone; disengaging clears it. Pure so the anchor fallback
/// (span engaged with no hover -> no anchor -> single-zone path) is
/// unit-testable.
fn next_span_anchor(current: Option<i32>, hover: Option<i32>, span_active: bool) -> Option<i32> {
    if !span_active {
        return None;
    }
    current.or(hover)
}

/// Span union rect for the current frame (F6): bounding box of anchor and
/// hovered zones; `None` (single-zone path) when either is missing.
fn span_union_for(anchor: Option<Rect>, hover: Option<Rect>) -> Option<Rect> {
    match (anchor, hover) {
        (Some(a), Some(h)) => Some(crate::engine_core::zones_span_union(a, h)),
        _ => None,
    }
}

/// HUD window position (F5): bottom-centre of the work area with a small
/// bottom margin. Pure so the placement is unit-testable.
fn hud_window_pos(work: Rect, hud_w: i32, hud_h: i32) -> (i32, i32) {
    let x = work.x + ((work.w - hud_w) / 2).max(0);
    let y = work.y + (work.h - hud_h - 16).max(0);
    (x, y)
}

/// Scale percent zone rects into HUD preview pixel rects (F5). Pure so the
/// preview math is unit-testable. `preview` is (x, y, w, h) in HUD pixels.
fn hud_preview_rects(
    zones: &[crate::ui_core::geometry::RectPct],
    preview: (i32, i32, i32, i32),
) -> Vec<(i32, i32, i32, i32)> {
    let (px, py, pw, ph) = preview;
    zones
        .iter()
        .map(|z| {
            let x0 = px + (z.x / 100.0 * pw as f32).round() as i32;
            let y0 = py + (z.y / 100.0 * ph as f32).round() as i32;
            let x1 = px + ((z.x + z.w) / 100.0 * pw as f32).round() as i32;
            let y1 = py + ((z.y + z.h) / 100.0 * ph as f32).round() as i32;
            (
                x0,
                y0,
                x1.max(x0 + 1).min(px + pw),
                y1.max(y0 + 1).min(py + ph),
            )
        })
        .collect()
}

/// Escape key state (WP5). Focus-independent, like `gesture_inputs`.
fn escape_down() -> bool {
    // SAFETY: GetAsyncKeyState takes an i32 virtual-key code by value, reads no
    // caller memory, and has no preconditions beyond a valid VK constant.
    unsafe { (GetAsyncKeyState(VK_ESCAPE) as u16 & 0x8000) != 0 }
}

/// Hit-test the native cached overlay zones. The cache is visualization /
/// hit-testing only; the returned id is sent to the worker, which resolves it
/// independently against authoritative state before any `MoveWindow`.
fn overlay_zone_at(zones: &[OverlayZone], x: i32, y: i32) -> Option<i32> {
    let pairs: Vec<(i32, Rect)> = zones.iter().map(|z| (z.id, z.rect)).collect();
    crate::engine_core::zone_at(&pairs, x, y)
}

/// Truncate a zone label to `max` characters, appending an ellipsis when cut.
/// Pure so the renderer's readability rule is unit-testable without GDI.
fn truncate_label(label: &str, max: usize) -> String {
    let trimmed = label.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= max {
        return trimmed.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out: String = chars[..max - 1].iter().collect();
    out.push('…');
    out
}

/// Draw a 1-based index badge and a short zone name with lightweight GDI text.
///
/// GDI writes RGB into the DIB but may leave the alpha byte at 0; a final pass
/// restores alpha for drawn glyph pixels so `AC_SRC_ALPHA` blending shows them.
/// Text stays small and near each zone's top-left corner so it never obscures
/// the drop target. Rendering is best-effort: failure is ignored, never fatal
/// to the overlay or the Escape/cancel safety path.
///
/// Perf H1b: only zones intersecting `clips` are drawn, badge chips are
/// blitted clipped to `clips`, and the alpha-restore pass scans only the
/// label strip of each drawn zone instead of the whole DIB (measured at
/// ~7 ms/frame over the full 3840×2112 buffer). TextOut itself is not
/// clipped by GDI, but redrawing identical glyphs over identical glyphs is
/// idempotent, and the strip is sized generously (see
/// [`label_alpha_strip`]) to cover badge + label + spill.
///
/// # Safety
///
/// The caller must guarantee all of the following:
/// - `mem_dc` is a valid device context with the target 32bpp **top-down** DIB
///   section currently selected into it (so GDI text lands in that bitmap).
/// - `pixels` is the backing-byte slice of that exact DIB, and `stride` equals
///   `work.w` (the DIB width in pixels); each pixel is 4 BGRA bytes. The slice
///   must remain valid for the whole call and must not alias another writer.
/// - `work` is the same work-area rectangle used to create the DIB, so the
///   zone-to-overlay coordinate conversion stays in bounds.
/// - `clips` are buffer-coordinate rectangles already clipped to the DIB
///   bounds (see [`buffer_rect`]).
/// - The call happens on the owning (native main) thread, which created the
///   DC/DIB and is the only thread that touches them.
unsafe fn draw_zone_labels(
    mem_dc: windows::Win32::Graphics::Gdi::HDC,
    pixels: &mut [u8],
    stride: usize,
    zones: &[OverlayZone],
    work: Rect,
    clips: &[(usize, usize, usize, usize)],
) {
    let font = GetStockObject(DEFAULT_GUI_FONT);
    if font.is_invalid() {
        return;
    }
    let old_font = SelectObject(mem_dc, font);
    let _ = SetBkMode(mem_dc, TRANSPARENT);
    // COLORREF is 0x00BBGGRR; 0x00FFFFFF is white.
    let _ = SetTextColor(mem_dc, COLORREF(0x00FFFFFF));

    const BADGE_W: usize = 20;
    const BADGE_H: usize = 18;
    let mut strips: Vec<(usize, usize, usize, usize)> = Vec::new();
    for (idx, zone) in zones.iter().enumerate() {
        let Some((x0, y0, x1, y1)) = buffer_rect(zone.rect, work) else {
            continue;
        };
        if !clips
            .iter()
            .any(|c| buf_rects_intersect((x0, y0, x1, y1), *c))
        {
            continue;
        }

        // Small dark chip with the 1-based index.
        let bx = x0 + 4;
        let by = y0 + 4;
        if bx + BADGE_W <= x1 && by + BADGE_H <= y1 {
            blit_rect_clipped(
                pixels,
                stride,
                (bx, by, bx + BADGE_W, by + BADGE_H),
                (16, 20, 28, 230),
                clips,
            );
            let index_text: Vec<u16> = (idx + 1).to_string().encode_utf16().collect();
            let _ = TextOutW(mem_dc, (bx + 5) as i32, (by + 2) as i32, &index_text);
        }

        // Short label to the right of the badge, ellipsized for readability.
        let label = truncate_label(&zone.label, 18);
        if !label.is_empty() {
            let text: Vec<u16> = label.encode_utf16().collect();
            let tx = (x0 + 4 + BADGE_W + 6) as i32;
            let ty = (y0 + 5) as i32;
            if (tx as usize) < x1 && (ty as usize) < y1 {
                let _ = TextOutW(mem_dc, tx, ty, &text);
            }
        }
        strips.push(label_alpha_strip(x0, y0, x1, work));
    }

    if !old_font.is_invalid() {
        let _ = SelectObject(mem_dc, old_font);
    }

    // GDI may leave the alpha byte at 0 for glyph pixels; make any drawn
    // (non-black) pixel opaque so UpdateLayeredWindow's AC_SRC_ALPHA shows
    // it. Perf H1b: restricted to the label strips of the zones drawn above
    // (the only pixels TextOut can have touched) instead of the whole DIB.
    for (sx0, sy0, sx1, sy1) in strips {
        for y in sy0..sy1 {
            for x in sx0..sx1 {
                let off = (y * stride + x) * 4;
                if off + 3 < pixels.len()
                    && pixels[off + 3] == 0
                    && (pixels[off] != 0 || pixels[off + 1] != 0 || pixels[off + 2] != 0)
                {
                    pixels[off + 3] = 255;
                }
            }
        }
    }
}

/// Whether `hwnd` still names a live window (F7 set pruning).
fn window_alive(hwnd: isize) -> bool {
    // SAFETY: IsWindow takes the handle by value and reads no caller memory.
    unsafe { IsWindow(Some(HWND(hwnd as *mut _))).as_bool() }
}

fn cursor_pos() -> (i32, i32) {
    // SAFETY: `p` is a local, aligned POINT valid for the call; GetCursorPos
    // writes only to it and no pointer escapes.
    unsafe {
        let mut p = POINT::default();
        if let Err(e) = GetCursorPos(&mut p) {
            tracing::warn!(error = %e, "GetCursorPos failed; using default position");
        }
        (p.x, p.y)
    }
}

/// Convert a screen-space rect to clipped DIB buffer coordinates
/// `(x0, y0, x1, y1)` relative to `work`. Returns `None` when the rect does
/// not intersect the work area. Perf H1b: clamping is done in `i32` first,
/// so a rect entirely left/above the work area yields `None` instead of
/// wrapping through `usize` casts (the old inline conversion clamped such
/// rects to the full width).
fn buffer_rect(rect: Rect, work: Rect) -> Option<(usize, usize, usize, usize)> {
    if work.w <= 0 || work.h <= 0 {
        return None;
    }
    let x0 = (rect.x - work.x).clamp(0, work.w);
    let y0 = (rect.y - work.y).clamp(0, work.h);
    let x1 = (rect.x - work.x + rect.w).clamp(0, work.w);
    let y1 = (rect.y - work.y + rect.h).clamp(0, work.h);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some((x0 as usize, y0 as usize, x1 as usize, y1 as usize))
}

/// Whether two buffer-coordinate rects `(x0, y0, x1, y1)` overlap with
/// positive area.
fn buf_rects_intersect(a: (usize, usize, usize, usize), b: (usize, usize, usize, usize)) -> bool {
    a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3
}

/// Perf H1b dirty clips for one overlay frame: the previous + current hover
/// rects and span-union rects, converted to buffer coordinates, empties
/// dropped, exact duplicates removed (order preserved). Pure so the dirty
/// set is unit-testable.
fn overlay_dirty_clips(
    prev_hover: Option<Rect>,
    curr_hover: Option<Rect>,
    prev_span: Option<Rect>,
    curr_span: Option<Rect>,
    work: Rect,
) -> Vec<(usize, usize, usize, usize)> {
    let mut clips: Vec<(usize, usize, usize, usize)> = Vec::new();
    for rect in [prev_hover, curr_hover, prev_span, curr_span]
        .into_iter()
        .flatten()
    {
        if let Some(buf) = buffer_rect(rect, work) {
            if !clips.contains(&buf) {
                clips.push(buf);
            }
        }
    }
    clips
}

/// Fill a rectangle in a top-down 32bpp BGRA DIB, clipped to each of
/// `clips` (buffer coordinates). Overlapping clips repaint the overlap with
/// the same color, which is idempotent. Coordinates are clipped by the
/// caller to the DIB bounds; out-of-range pixels are ignored rather than
/// wrapping rows (see [`blit_rect`]).
fn blit_rect_clipped(
    pixels: &mut [u8],
    stride: usize,
    rect: (usize, usize, usize, usize),
    color: (u8, u8, u8, u8),
    clips: &[(usize, usize, usize, usize)],
) {
    for clip in clips {
        let x0 = rect.0.max(clip.0);
        let y0 = rect.1.max(clip.1);
        let x1 = rect.2.min(clip.2);
        let y1 = rect.3.min(clip.3);
        if x1 > x0 && y1 > y0 {
            blit_rect(pixels, stride, (x0, y0, x1, y1), color);
        }
    }
}

/// Perf H1b: the strip around a zone's badge/label where GDI `TextOut` may
/// have written glyph pixels with a zero alpha byte. The label is drawn at
/// the zone's top-left (badge at +4/+4, text starting at +30/+5, at most 18
/// ellipsized chars), so the strip extends generously right (384 px past
/// the zone's right edge covers label spill past narrow zones even at high
/// DPI) and down (64 px covers the stock font at high DPI and spill below
/// short zones), clamped to the work area.
fn label_alpha_strip(x0: usize, y0: usize, x1: usize, work: Rect) -> (usize, usize, usize, usize) {
    let max_x = work.w.max(0) as usize;
    let max_y = work.h.max(0) as usize;
    (
        x0.min(max_x),
        y0.min(max_y),
        x1.saturating_add(384).min(max_x),
        y0.saturating_add(64).min(max_y),
    )
}

/// Zero a buffer-coordinate rect in a top-down 32bpp BGRA DIB, one memset
/// per row (far faster than a per-pixel loop for large clips). Coordinates
/// are clipped by the caller to the DIB bounds.
fn clear_buffer_rect(
    pixels: &mut [u8],
    stride: usize,
    (x0, y0, x1, y1): (usize, usize, usize, usize),
) {
    let row_bytes = (x1 - x0) * 4;
    for y in y0..y1 {
        let start = (y * stride + x0) * 4;
        let end = start + row_bytes;
        if end <= pixels.len() {
            pixels[start..end].fill(0);
        }
    }
}

/// Fill a rectangle in a top-down 32bpp BGRA DIB. Coordinates are clipped by
/// the caller; out-of-range pixels are ignored rather than wrapping rows.
fn blit_rect(
    pixels: &mut [u8],
    stride: usize,
    (x0, y0, x1, y1): (usize, usize, usize, usize),
    (r, g, b, a): (u8, u8, u8, u8),
) {
    for y in y0..y1 {
        for x in x0..x1 {
            let off = (y * stride + x) * 4;
            if off + 3 < pixels.len() {
                pixels[off] = b; // DIB byte order is BGRA.
                pixels[off + 1] = g;
                pixels[off + 2] = r;
                pixels[off + 3] = a;
            }
        }
    }
}

/// Parse `#RRGGBB` into RGB; malformed values fall back to neutral grey.
fn parse_tint(s: &str) -> (u8, u8, u8) {
    let hex = s.trim().trim_start_matches('#');
    if hex.len() == 6 && hex.is_ascii() {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&hex[0..2], 16),
            u8::from_str_radix(&hex[2..4], 16),
            u8::from_str_radix(&hex[4..6], 16),
        ) {
            return (r, g, b);
        }
    }
    (128, 128, 128)
}

/* --------------------------------- tests --------------------------------- */

#[cfg(test)]
mod tests {
    use super::*;

    /// Legacy-signature adapter for the pre-F1 gesture tests below: `down`
    /// maps to modifier+LMB held with default (Ctrl) options — exactly the
    /// old `gesture_down()` semantics. Since B1, a held poll must also
    /// cross the movement threshold to Begin, so this adapter simulates
    /// a real drag: the LMB-down edge is anchored at (0, 0) and the
    /// cursor is then reported at (100, 100) — beyond the 4px test
    /// threshold — within the same adapter call. Tests that need the
    /// click-without-move behaviour call `super::gesture_step` directly
    /// with explicit cursor positions (see the B1 threshold tests).
    fn gesture_step(
        enabled: bool,
        down: bool,
        escape: bool,
        state: GestureState,
    ) -> (GestureState, GestureStep) {
        step_moved(
            enabled,
            GestureInputs {
                modifier_down: down,
                right_down: false,
                left_down: down,
                ..GestureInputs::default()
            },
            escape,
            DragSnapOptions::default(),
            state,
        )
    }

    /// Drive `super::gesture_step` as a moved drag (B1): when LMB is
    /// held and no `down_pos` is anchored yet, first poll at (0, 0) to
    /// record the anchor, then poll at (100, 100) so the threshold
    /// (4px in tests) is crossed. Already-anchored/active states poll
    /// once at (100, 100) (offset from any anchor). This preserves the
    /// pre-B1 test expectations (Begin on the first held poll) while
    /// still exercising the real threshold gate.
    fn step_moved(
        enabled: bool,
        inputs: GestureInputs,
        escape: bool,
        opts: DragSnapOptions,
        state: GestureState,
    ) -> (GestureState, GestureStep) {
        if inputs.left_down && state.down_pos.is_none() && !state.active {
            let (anchored, _) =
                super::gesture_step(enabled, inputs, escape, opts, state, (0, 0), 4);
            super::gesture_step(enabled, inputs, escape, opts, anchored, (100, 100), 4)
        } else {
            let pos = state
                .down_pos
                .map(|(x, y)| (x + 100, y + 100))
                .unwrap_or((100, 100));
            super::gesture_step(enabled, inputs, escape, opts, state, pos, 4)
        }
    }

    #[test]
    fn queue_coalesces_same_kind_keeping_newest() {
        let q = NativeQueue::new();
        q.push(NativeMessage::RebuildMenu {
            applied: "A".into(),
            selected: "A".into(),
            profiles: vec!["A".into()],
            enabled: true,
        });
        q.push(NativeMessage::SetToggleLabel { enabled: false });
        q.push(NativeMessage::RebuildMenu {
            applied: "B".into(),
            selected: "B".into(),
            profiles: vec!["B".into(), "C".into()],
            enabled: false,
        });
        let drained = q.drain();
        assert_eq!(drained.len(), 2);
        match &drained[0] {
            NativeMessage::SetToggleLabel { enabled } => assert!(!enabled),
            other => panic!("unexpected message: {other:?}"),
        }
        match &drained[1] {
            NativeMessage::RebuildMenu {
                applied, profiles, ..
            } => {
                assert_eq!(applied, "B");
                assert_eq!(profiles.len(), 2);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn queue_never_drops_must_not_drop_on_overflow() {
        let q = NativeQueue::new();
        for i in 0..QUEUE_CAP + 10 {
            q.push(NativeMessage::RebuildMenu {
                applied: format!("A{i}"),
                selected: String::new(),
                profiles: Vec::new(),
                enabled: true,
            });
        }
        q.push(NativeMessage::Shutdown);
        let drained = q.drain();
        assert!(drained.iter().any(|m| matches!(m, NativeMessage::Shutdown)));
        // Replaceable notifications are coalesced to a bounded set.
        assert!(drained.len() <= QUEUE_CAP + 1);
    }

    #[test]
    fn queue_stops_accepting_after_shutdown_flag() {
        let q = NativeQueue::new();
        q.set_accepting(false);
        assert!(!q.push(NativeMessage::HideOverlay));
        assert_eq!(q.len(), 0);
        assert!(!q.accepting());
    }

    /* --------------------- F7/F4 Pass 3: queue keys --------------------- */

    #[test]
    fn queue_keyed_coalesce_per_hwnd_results() {
        let q = NativeQueue::new();
        // Two AutoSnapResults for DIFFERENT hwnds both survive (§12).
        q.push(NativeMessage::AutoSnapResult {
            hwnd: 111,
            snapped: true,
        });
        q.push(NativeMessage::AutoSnapResult {
            hwnd: 222,
            snapped: false,
        });
        let drained = q.drain();
        assert_eq!(drained.len(), 2);
        match (&drained[0], &drained[1]) {
            (
                NativeMessage::AutoSnapResult {
                    hwnd: a,
                    snapped: sa,
                },
                NativeMessage::AutoSnapResult {
                    hwnd: b,
                    snapped: sb,
                },
            ) => {
                assert_eq!((*a, *sa), (111, true));
                assert_eq!((*b, *sb), (222, false));
            }
            other => panic!("unexpected messages: {other:?}"),
        }

        // Same-hwnd repeats collapse to the latest only.
        q.push(NativeMessage::AutoSnapResult {
            hwnd: 111,
            snapped: false,
        });
        q.push(NativeMessage::AutoSnapResult {
            hwnd: 111,
            snapped: true,
        });
        let drained = q.drain();
        assert_eq!(drained.len(), 1);
        match &drained[0] {
            NativeMessage::AutoSnapResult { hwnd, snapped } => {
                assert_eq!(*hwnd, 111);
                assert!(*snapped, "latest same-hwnd result wins");
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn queue_full_state_messages_still_collapse_by_kind() {
        let q = NativeQueue::new();
        q.push(NativeMessage::SetAutoSnap { enabled: true });
        q.push(NativeMessage::SetAutoSnap { enabled: false });
        q.push(NativeMessage::UnsnapMirror {
            entries: vec![],
            applied_zones: vec![],
        });
        q.push(NativeMessage::UnsnapMirror {
            entries: vec![(
                7,
                RectDto {
                    x: 1,
                    y: 2,
                    w: 3,
                    h: 4,
                },
            )],
            applied_zones: vec![],
        });
        let drained = q.drain();
        assert_eq!(drained.len(), 2, "full-state kinds collapse to latest");
        match (&drained[0], &drained[1]) {
            (
                NativeMessage::SetAutoSnap { enabled },
                NativeMessage::UnsnapMirror { entries, .. },
            ) => {
                assert!(!enabled);
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].0, 7);
            }
            other => panic!("unexpected messages: {other:?}"),
        }
    }

    /* --------------------- F7: pure filter matrix --------------------- */

    fn eligible_facts() -> AutoSnapFacts {
        AutoSnapFacts {
            visible: true,
            minimized: false,
            owned_visible: false,
            class: "Notepad".into(),
            tool_window: false,
            child: false,
            cloaked: false,
            width: 800,
            height: 600,
            pid: 4242,
            own_pid: 9999,
            elevation_blocked: false,
            in_attempted: false,
            in_snapped: false,
            min_window_px: 150,
        }
    }

    #[test]
    #[allow(clippy::type_complexity)]
    fn f7_filter_matrix() {
        use super::{auto_snap_eligible, AutoSnapFacts};
        let base = eligible_facts();
        assert!(auto_snap_eligible(&base), "normal window is eligible");

        let cases: Vec<(&str, fn(&mut AutoSnapFacts))> = vec![
            ("invisible", |f| f.visible = false),
            ("minimized", |f| f.minimized = true),
            ("owned-visible", |f| f.owned_visible = true),
            ("dialog-class", |f| f.class = "#32770".into()),
            ("menu-class", |f| f.class = "#32768".into()),
            ("tooltip-class", |f| f.class = "tooltips_class32".into()),
            ("tray-class", |f| f.class = "Shell_TrayWnd".into()),
            ("progman-class", |f| f.class = "Progman".into()),
            ("workerw-class", |f| f.class = "WorkerW".into()),
            ("toolwindow", |f| f.tool_window = true),
            ("child", |f| f.child = true),
            ("cloaked", |f| f.cloaked = true),
            ("tiny-width", |f| f.width = 149),
            ("tiny-height", |f| f.height = 149),
            ("zero-width", |f| f.width = 0),
            ("zero-height", |f| f.height = 0),
            ("own-pid", |f| f.pid = f.own_pid),
            ("elevated", |f| f.elevation_blocked = true),
            ("in-attempted", |f| f.in_attempted = true),
            ("in-snapped", |f| f.in_snapped = true),
        ];
        for (name, mutate) in cases {
            let mut f = base.clone();
            mutate(&mut f);
            assert!(!auto_snap_eligible(&f), "{name} must be ineligible");
        }
        // Boundary: exactly min_window_px on both axes is eligible.
        let mut f = base.clone();
        f.width = 150;
        f.height = 150;
        assert!(auto_snap_eligible(&f), "size == min_window_px is eligible");
        // Class exclusion is case-insensitive.
        let mut f = base.clone();
        f.class = "workerw".into();
        assert!(!auto_snap_eligible(&f));
    }

    /* --------------------- F7: debounce state machine --------------------- */

    #[test]
    fn f7_debounce_first_seen_settle_and_dedupe() {
        use super::{ShowDebounce, SHOW_SETTLE};
        let t0 = Instant::now();
        let mut d = ShowDebounce::default();
        d.observe(10, t0);
        // Not ready before the settle window elapses.
        assert!(d.ready(t0 + SHOW_SETTLE / 2, SHOW_SETTLE).is_empty());
        // Re-observing does NOT reset the first-seen time.
        d.observe(10, t0 + SHOW_SETTLE / 2);
        assert!(d
            .ready(t0 + SHOW_SETTLE - Duration::from_millis(1), SHOW_SETTLE)
            .is_empty());
        // Ready exactly at settle; drained (dedupe: second call empty).
        assert_eq!(d.ready(t0 + SHOW_SETTLE, SHOW_SETTLE), vec![10]);
        assert!(d.ready(t0 + SHOW_SETTLE * 2, SHOW_SETTLE).is_empty());
        // Independent hwnds settle independently.
        d.observe(20, t0);
        d.observe(30, t0 + SHOW_SETTLE);
        assert_eq!(d.ready(t0 + SHOW_SETTLE, SHOW_SETTLE), vec![20]);
        assert_eq!(d.ready(t0 + SHOW_SETTLE * 2, SHOW_SETTLE), vec![30]);
        assert!(d.is_empty());
    }

    #[test]
    fn f7_auto_snap_result_transitions() {
        use super::apply_auto_snap_result;
        let mut attempted: HashMap<isize, Instant> = HashMap::new();
        let mut snapped: HashSet<isize> = HashSet::new();
        let now = Instant::now();
        attempted.insert(1, now);
        attempted.insert(2, now);
        // snapped=true: attempted -> snapped.
        apply_auto_snap_result(&mut attempted, &mut snapped, 1, true);
        assert!(!attempted.contains_key(&1));
        assert!(snapped.contains(&1));
        // snapped=false: dropped from attempted, not in snapped.
        apply_auto_snap_result(&mut attempted, &mut snapped, 2, false);
        assert!(!attempted.contains_key(&2));
        assert!(!snapped.contains(&2));
        // Unknown hwnd: no panic, no spurious snapped entry on false.
        apply_auto_snap_result(&mut attempted, &mut snapped, 99, false);
        assert!(!snapped.contains(&99));
    }

    /* --------------------- F4: mirror + drag-start gate --------------------- */

    #[test]
    fn f4_mirror_replace_is_wholesale() {
        use super::mirror_from_entries;
        let first = mirror_from_entries(vec![(
            1,
            RectDto {
                x: 10,
                y: 20,
                w: 300,
                h: 200,
            },
        )]);
        assert_eq!(first.len(), 1);
        let r = first[&1];
        assert_eq!((r.left, r.top, r.right, r.bottom), (10, 20, 310, 220));
        // A later full-state payload replaces wholesale: hwnd 1 is gone.
        let second = mirror_from_entries(vec![(
            2,
            RectDto {
                x: 0,
                y: 0,
                w: 100,
                h: 100,
            },
        )]);
        assert!(!second.contains_key(&1), "stale entries must not survive");
        assert!(second.contains_key(&2));
        assert!(mirror_from_entries(vec![]).is_empty());
    }

    #[test]
    fn f4_drag_start_restore_gate_matrix() {
        use super::{drag_start_action, DragStartAction};
        use windows::Win32::Foundation::RECT;
        let rect = RECT {
            left: 5,
            top: 6,
            right: 505,
            bottom: 406,
        };
        // Zone the window is snapped to, and a current rect matching it.
        let zones: Vec<(i32, Rect)> = vec![(
            1,
            Rect {
                x: 0,
                y: 0,
                w: 960,
                h: 1040,
            },
        )];
        let no_applied: Vec<(i32, Rect)> = Vec::new();
        let snapped = Rect {
            x: 8,
            y: 8,
            w: 960,
            h: 1040,
        };
        // A manually resized window: size matches no zone.
        let unsnapped = Rect {
            x: 100,
            y: 100,
            w: 500,
            h: 400,
        };
        let mut mirror: HashMap<isize, RECT> = HashMap::new();
        mirror.insert(42, rect);
        // Setting off: no action, entry kept.
        assert_eq!(
            drag_start_action(&mut mirror, 42, false, false, snapped, &zones, &no_applied),
            DragStartAction::None
        );
        assert!(mirror.contains_key(&42));
        // Resize cursor: no action, entry kept.
        assert_eq!(
            drag_start_action(&mut mirror, 42, true, true, snapped, &zones, &no_applied),
            DragStartAction::None
        );
        assert!(mirror.contains_key(&42));
        // Unknown hwnd: no action.
        assert_eq!(
            drag_start_action(&mut mirror, 7, true, false, snapped, &zones, &no_applied),
            DragStartAction::None
        );
        // Still snapped: Restore with the mirrored rect, entry consumed
        // (no double-restore on a second MOVESIZESTART).
        assert_eq!(
            drag_start_action(&mut mirror, 42, true, false, snapped, &zones, &no_applied),
            DragStartAction::Restore(rect)
        );
        assert!(!mirror.contains_key(&42));
        assert_eq!(
            drag_start_action(&mut mirror, 42, true, false, snapped, &zones, &no_applied),
            DragStartAction::None
        );
        // No longer snapped: Stale, entry consumed locally (the caller
        // forwards UnsnapConsumed so the worker drops its entry too).
        mirror.insert(42, rect);
        assert_eq!(
            drag_start_action(&mut mirror, 42, true, false, unsnapped, &zones, &no_applied),
            DragStartAction::Stale
        );
        assert!(!mirror.contains_key(&42));
        assert_eq!(
            drag_start_action(&mut mirror, 42, true, false, unsnapped, &zones, &no_applied),
            DragStartAction::None
        );
        // N1: window snapped into the APPLIED profile's zone but not the
        // selected profile's (Home-select without Apply): still Restore,
        // never Stale. Selected zones here are the 960-wide left half;
        // the applied zone is a different 500x400 rect at (100,100) --
        // exactly the manually-resized-looking `unsnapped` rect above.
        let applied_zones: Vec<(i32, Rect)> = vec![(9, unsnapped)];
        mirror.insert(42, rect);
        assert_eq!(
            drag_start_action(
                &mut mirror,
                42,
                true,
                false,
                unsnapped,
                &zones,
                &applied_zones
            ),
            DragStartAction::Restore(rect),
            "applied-profile match must restore, not drop as stale (N1)"
        );
        assert!(!mirror.contains_key(&42));
        // And a window matching NEITHER selected nor applied is still Stale.
        mirror.insert(42, rect);
        assert_eq!(
            drag_start_action(
                &mut mirror,
                42,
                true,
                false,
                snapped,
                &no_applied,
                &applied_zones
            ),
            DragStartAction::Stale
        );
    }

    #[test]
    fn f7_notifier_syncs() {
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
        // sync_auto_snap derives from Settings.
        let mut settings = crate::config::default_config().settings;
        settings.auto_snap_new_windows = true;
        notifier.sync_auto_snap(&settings);
        let drained = queue.drain();
        assert_eq!(drained.len(), 1);
        match &drained[0] {
            NativeMessage::SetAutoSnap { enabled } => assert!(*enabled),
            other => panic!("unexpected message: {other:?}"),
        }
        // auto_snap_result pushes the per-hwnd outcome.
        notifier.auto_snap_result(55, true);
        let drained = queue.drain();
        match &drained[0] {
            NativeMessage::AutoSnapResult { hwnd, snapped } => {
                assert_eq!(*hwnd, 55);
                assert!(*snapped);
            }
            other => panic!("unexpected message: {other:?}"),
        }
        // sync_unsnap_mirror converts the whole cache.
        let mut cache = crate::engine::UnsnapCache::default();
        cache.map.insert(
            77,
            windows::Win32::Foundation::RECT {
                left: 1,
                top: 2,
                right: 301,
                bottom: 202,
            },
        );
        notifier.sync_unsnap_mirror(
            &cache,
            vec![RectDto {
                x: 10,
                y: 20,
                w: 960,
                h: 1040,
            }],
        );
        let drained = queue.drain();
        match &drained[0] {
            NativeMessage::UnsnapMirror {
                entries,
                applied_zones,
            } => {
                // N1: applied zones ride along in the same payload.
                assert_eq!(applied_zones.len(), 1);
                assert_eq!(
                    (
                        applied_zones[0].x,
                        applied_zones[0].y,
                        applied_zones[0].w,
                        applied_zones[0].h
                    ),
                    (10, 20, 960, 1040)
                );
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].0, 77);
                assert_eq!(
                    (
                        entries[0].1.x,
                        entries[0].1.y,
                        entries[0].1.w,
                        entries[0].1.h
                    ),
                    (1, 2, 300, 200)
                );
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn parse_tint_handles_valid_and_invalid_hex() {
        assert_eq!(parse_tint("#010203"), (1, 2, 3));
        assert_eq!(parse_tint("F5B544"), (0xF5, 0xB5, 0x44));
        assert_eq!(parse_tint("nonsense"), (128, 128, 128));
    }

    /* --------------------------- D3/D4 gesture -------------------------- */

    fn active_state() -> GestureState {
        GestureState {
            active: true,
            // B1: the test adapters anchor the LMB-down edge at (0, 0).
            down_pos: Some((0, 0)),
            ..GestureState::default()
        }
    }

    fn cancelled_state() -> GestureState {
        GestureState {
            cancelled_until_release: true,
            down_pos: Some((0, 0)),
            ..GestureState::default()
        }
    }

    #[test]
    fn gesture_step_disabled_never_shows_overlay_on_ctrl_drag() {
        // The core D-3 finding: Ctrl+drag while disabled must not highlight
        // zones, because the worker would silently ignore the drop.
        assert_eq!(
            gesture_step(false, true, false, GestureState::default()),
            (cancelled_state(), GestureStep::Idle)
        );
        assert_eq!(
            gesture_step(false, false, false, GestureState::default()),
            (GestureState::default(), GestureStep::Idle)
        );
    }

    #[test]
    fn gesture_step_disabled_cancels_in_flight_drag_without_drop() {
        // If the layout is disabled mid-drag, hide the overlay but do NOT send
        // a drop (Cancel never calls on_drag_release).
        assert_eq!(
            gesture_step(false, true, false, active_state()),
            (cancelled_state(), GestureStep::Cancel)
        );
        assert_eq!(
            gesture_step(false, false, false, active_state()),
            (GestureState::default(), GestureStep::Cancel)
        );
    }

    #[test]
    fn gesture_step_enabled_drives_normal_begin_track_end() {
        assert_eq!(
            gesture_step(true, true, false, GestureState::default()),
            (active_state(), GestureStep::Begin)
        );
        assert_eq!(
            gesture_step(true, true, false, active_state()),
            (active_state(), GestureStep::Track)
        );
        assert_eq!(
            gesture_step(true, false, false, active_state()),
            (GestureState::default(), GestureStep::End)
        );
        assert_eq!(
            gesture_step(true, false, false, GestureState::default()),
            (GestureState::default(), GestureStep::Idle)
        );
    }

    /* ---------------------- WP5: Escape cancel latch -------------------- */

    #[test]
    fn escape_during_active_gesture_latches_cancel_without_drop() {
        // AC10: Escape takes priority; latch set; no End (drop) step.
        let (next, step) = gesture_step(true, true, true, active_state());
        assert_eq!(step, GestureStep::EscapeCancel);
        assert_eq!(next, cancelled_state());
        assert_ne!(step, GestureStep::End, "cancel must never send MoveWindow");
    }

    #[test]
    fn continued_ctrl_lbutton_after_escape_stays_suppressed() {
        // Keys still held after Escape: no overlay show/update, no drop.
        let (next, step) = gesture_step(true, true, false, cancelled_state());
        assert_eq!(step, GestureStep::Idle);
        assert_eq!(next, cancelled_state(), "latch must persist while held");
        assert_ne!(step, GestureStep::End);
    }

    #[test]
    fn release_of_ctrl_or_lbutton_clears_latch() {
        // `down` is ctrl && lbtn, so releasing EITHER key makes it false.
        let (next, step) = gesture_step(true, false, false, cancelled_state());
        assert_eq!(step, GestureStep::Idle);
        assert_eq!(next, GestureState::default());
        assert!(!next.cancelled_until_release);
    }

    #[test]
    fn fresh_gesture_requires_new_down_edge_after_release() {
        // After release, a new Ctrl+LButton down edge starts a fresh gesture.
        let released = gesture_step(true, false, false, cancelled_state()).0;
        let (next, step) = gesture_step(true, true, false, released);
        assert_eq!(step, GestureStep::Begin);
        assert_eq!(next, active_state());
    }

    #[test]
    fn no_move_window_command_during_cancelled_gesture_sequence() {
        // Drive the full sequence and assert no End step ever occurs.
        let mut state = GestureState::default();
        let inputs = [
            (true, false),  // begin
            (true, false),  // track
            (true, true),   // Escape while held
            (true, false),  // still held after Escape
            (true, false),  // still held
            (false, false), // release
            (true, false),  // fresh gesture
        ];
        let mut steps = Vec::new();
        for (down, escape) in inputs {
            let (next, step) = gesture_step(true, down, escape, state);
            state = next;
            steps.push(step);
        }
        assert_eq!(
            steps,
            vec![
                GestureStep::Begin,
                GestureStep::Track,
                GestureStep::EscapeCancel,
                GestureStep::Idle,
                GestureStep::Idle,
                GestureStep::Idle,
                GestureStep::Begin,
            ]
        );
        assert!(
            !steps.contains(&GestureStep::End),
            "a cancelled gesture must never produce a drop"
        );
    }

    #[test]
    fn escape_while_idle_does_not_latch() {
        let (next, step) = gesture_step(true, false, true, GestureState::default());
        assert_eq!(step, GestureStep::Idle);
        assert_eq!(next, GestureState::default());
    }

    #[test]
    fn escape_and_release_on_same_tick_cancels_without_drop() {
        // F-3: Escape has priority over the release-clear branch on the same
        // poll. The first tick latches cancel (no End/drop); the next !down
        // tick clears the latch with no drop either.
        let (latched, step) = gesture_step(true, false, true, active_state());
        assert_eq!(step, GestureStep::EscapeCancel);
        assert_eq!(latched, cancelled_state());
        assert_ne!(step, GestureStep::End, "same-tick cancel must not drop");

        let (released, step2) = gesture_step(true, false, false, latched);
        assert_eq!(step2, GestureStep::Idle);
        assert_eq!(released, GestureState::default());
        assert_ne!(
            step2,
            GestureStep::End,
            "release after cancel must not drop"
        );
    }

    #[test]
    fn disabled_while_latched_then_reenabled_mid_hold_cannot_restart() {
        // F-1: Escape latch -> layout disabled while still held -> re-enabled
        // while still held must stay suppressed (NO Begin), then release clears
        // the latch and a fresh down edge begins normally. No End anywhere.
        // 1) Active gesture, Escape -> latch cancel.
        let (mut state, step) = gesture_step(true, true, true, active_state());
        assert_eq!(step, GestureStep::EscapeCancel);
        assert_eq!(state, cancelled_state());
        let mut steps = vec![step];

        // 2) Layout disabled while keys still held -> Idle, latch preserved.
        let (next, step) = gesture_step(false, true, false, state);
        assert_eq!(step, GestureStep::Idle);
        assert_eq!(next, cancelled_state(), "disable must not clear the latch");
        state = next;
        steps.push(step);

        // 3) Re-enabled while STILL held -> suppressed Idle, never Begin.
        let (next, step) = gesture_step(true, true, false, state);
        assert_eq!(step, GestureStep::Idle);
        assert_eq!(
            next,
            cancelled_state(),
            "re-enable mid-hold must not restart"
        );
        assert_ne!(step, GestureStep::Begin, "no fresh down edge occurred");
        state = next;
        steps.push(step);

        // 4) Release -> latch cleared, no drop.
        let (next, step) = gesture_step(true, false, false, state);
        assert_eq!(step, GestureStep::Idle);
        assert_eq!(next, GestureState::default());
        assert!(!next.cancelled_until_release);
        state = next;
        steps.push(step);

        // 5) Fresh down edge -> Begin.
        let (next, step) = gesture_step(true, true, false, state);
        assert_eq!(step, GestureStep::Begin);
        assert_eq!(next, active_state());
        steps.push(step);

        assert!(
            !steps.contains(&GestureStep::End),
            "no step in this sequence may produce a drop"
        );
    }

    /* --------- WP5: disabled-layout cancellation latch (regression) ----- */

    #[test]
    fn disabled_during_active_gesture_sets_cancel_latch() {
        // Disabling the layout while a gesture is held must latch cancellation
        // (active=false, cancelled_until_release=true) and Cancel without a drop.
        let (next, step) = gesture_step(false, true, false, active_state());
        assert!(!next.active);
        assert!(next.cancelled_until_release, "disable must set the latch");
        assert_eq!(next, cancelled_state());
        assert_eq!(step, GestureStep::Cancel);
        assert_ne!(step, GestureStep::End, "cancel must never send MoveWindow");
    }

    #[test]
    fn reenable_while_held_after_disable_stays_latched_idle() {
        // From a disable-induced latch, re-enabling while Ctrl+LButton remain
        // held must stay suppressed: Idle, latch intact, never Begin or End.
        let latched = gesture_step(false, true, false, active_state()).0;
        let (next, step) = gesture_step(true, true, false, latched);
        assert_eq!(step, GestureStep::Idle);
        assert!(
            next.cancelled_until_release,
            "latch must persist while held"
        );
        assert_eq!(next, cancelled_state());
        assert_ne!(step, GestureStep::Begin, "no overlay restart mid-hold");
        assert_ne!(step, GestureStep::End, "no drop mid-hold");
    }

    #[test]
    fn disable_then_reenable_held_produces_no_begin_or_end() {
        // Across the whole disable -> re-enable-while-held sequence there must
        // be no overlay restart (Begin) and no drop (End).
        let mut state = active_state();
        let mut steps = Vec::new();
        for enabled in [false, true, true] {
            let (next, step) = gesture_step(enabled, true, false, state);
            state = next;
            steps.push(step);
        }
        assert_eq!(
            steps,
            vec![GestureStep::Cancel, GestureStep::Idle, GestureStep::Idle,]
        );
        assert!(
            !steps.contains(&GestureStep::Begin),
            "no overlay restart across disable -> re-enable-held"
        );
        assert!(
            !steps.contains(&GestureStep::End),
            "no drop across disable -> re-enable-held"
        );
    }

    #[test]
    fn release_after_disable_latch_clears_without_drop() {
        // `down` is ctrl && lbtn, so releasing EITHER key makes it false and
        // clears the disable-induced latch with no drop.
        let latched = gesture_step(false, true, false, active_state()).0;
        let (next, step) = gesture_step(true, false, false, latched);
        assert_eq!(step, GestureStep::Idle);
        assert_eq!(next, GestureState::default());
        assert!(!next.cancelled_until_release);
        assert_ne!(step, GestureStep::End, "release after cancel must not drop");
    }

    #[test]
    fn fresh_gesture_begins_after_disable_latch_release() {
        // After the disable-induced latch is cleared by release, a new
        // Ctrl+LButton down edge starts a fresh gesture normally.
        let latched = gesture_step(false, true, false, active_state()).0;
        let released = gesture_step(true, false, false, latched).0;
        let (next, step) = gesture_step(true, true, false, released);
        assert_eq!(step, GestureStep::Begin);
        assert_eq!(next, active_state());
    }

    #[test]
    fn gesture_begins_while_disabled_then_reenabled_before_release() {
        // A gesture that BEGINS while disabled must latch cancellation too, so
        // re-enabling before release cannot restart it. No End anywhere.
        let (latched, step) = gesture_step(false, true, false, GestureState::default());
        assert_eq!(step, GestureStep::Idle);
        assert_eq!(latched, cancelled_state());

        let (still_latched, step) = gesture_step(true, true, false, latched);
        assert_eq!(step, GestureStep::Idle);
        assert_eq!(still_latched, cancelled_state());
        assert_ne!(
            step,
            GestureStep::Begin,
            "re-enable mid-hold must not restart"
        );
        assert_ne!(step, GestureStep::End);

        let (released, step) = gesture_step(true, false, false, still_latched);
        assert_eq!(step, GestureStep::Idle);
        assert_eq!(released, GestureState::default());

        let (next, step) = gesture_step(true, true, false, released);
        assert_eq!(step, GestureStep::Begin);
        assert_eq!(next, active_state());
        assert_ne!(step, GestureStep::End);
    }

    #[test]
    fn disabled_layout_mid_hold_reenable_regression_no_restart_no_drop() {
        // Key regression: active gesture -> disable while held -> re-enable
        // while still held -> NO Begin/End -> release -> fresh gesture begins.
        let mut state = active_state();
        let mut steps = Vec::new();

        // 1) Disable while the gesture is active and keys are held.
        let (next, step) = gesture_step(false, true, false, state);
        assert_eq!(step, GestureStep::Cancel);
        assert_eq!(next, cancelled_state());
        state = next;
        steps.push(step);

        // 2) Re-enable while STILL held: must stay suppressed, never Begin.
        let (next, step) = gesture_step(true, true, false, state);
        assert_eq!(step, GestureStep::Idle);
        assert_eq!(next, cancelled_state());
        assert_ne!(
            step,
            GestureStep::Begin,
            "overlay must not restart mid-hold"
        );
        state = next;
        steps.push(step);

        // 3) No overlay restart and no drop across the disable -> re-enable-held sequence.
        assert!(
            !steps.contains(&GestureStep::Begin),
            "no overlay restart across disable -> re-enable-held"
        );
        assert!(
            !steps.contains(&GestureStep::End),
            "no drop across disable -> re-enable-held"
        );

        // 4) Release either key: latch cleared, no drop.
        let (next, step) = gesture_step(true, false, false, state);
        assert_eq!(step, GestureStep::Idle);
        assert_eq!(next, GestureState::default());
        assert_ne!(step, GestureStep::End, "release after cancel must not drop");
        state = next;
        steps.push(step);

        // 5) Fresh gesture begins after release.
        let (next, step) = gesture_step(true, true, false, state);
        assert_eq!(step, GestureStep::Begin);
        assert_eq!(next, active_state());
        steps.push(step);

        assert!(
            !steps.contains(&GestureStep::End),
            "no step in this sequence may produce a drop"
        );
    }

    /* --------------------------- F1: drag-snap options ------------------ */

    fn inputs(modifier: bool, right: bool, left: bool) -> GestureInputs {
        GestureInputs {
            modifier_down: modifier,
            right_down: right,
            left_down: left,
            ..GestureInputs::default()
        }
    }

    fn opts(right_click: bool, always: bool) -> DragSnapOptions {
        DragSnapOptions {
            right_click,
            always,
            ..DragSnapOptions::default()
        }
    }

    #[test]
    fn f1_modifier_matrix_normal_and_always() {
        // Normal mode: modifier held + LMB begins; no modifier stays idle.
        let (s, step) = step_moved(
            true,
            inputs(true, false, true),
            false,
            opts(false, false),
            GestureState::default(),
        );
        assert_eq!(step, GestureStep::Begin);
        assert!(s.active);
        let (s, step) = step_moved(
            true,
            inputs(false, false, true),
            false,
            opts(false, false),
            GestureState::default(),
        );
        assert_eq!(step, GestureStep::Idle);
        assert!(!s.active && !s.cancelled_until_release);

        // Always mode: no modifier begins; holding the modifier disables.
        let (_, step) = step_moved(
            true,
            inputs(false, false, true),
            false,
            opts(false, true),
            GestureState::default(),
        );
        assert_eq!(step, GestureStep::Begin);
        let (s, step) = step_moved(
            true,
            inputs(true, false, true),
            false,
            opts(false, true),
            GestureState::default(),
        );
        assert_eq!(step, GestureStep::Idle);
        assert!(!s.active);
    }

    #[test]
    fn f1_snap_off_mid_drag_suppresses_without_latch_and_rebegins() {
        // Always mode: drag begins without modifier; pressing the modifier
        // mid-drag turns snap off -> Cancel step (hide overlay, never
        // End/drop) but NO latch, so releasing the modifier in the same
        // drag Begins again.
        let (s, step) = step_moved(
            true,
            inputs(false, false, true),
            false,
            opts(false, true),
            GestureState::default(),
        );
        assert_eq!(step, GestureStep::Begin);
        let (s, step) = step_moved(true, inputs(true, false, true), false, opts(false, true), s);
        assert_eq!(step, GestureStep::Cancel);
        assert_ne!(step, GestureStep::End, "snap-off must not drop");
        assert!(
            !s.cancelled_until_release && !s.active,
            "snap-off must not latch"
        );
        // Still held with snap off: suppressed Idle, no latch set.
        let (s, step) = step_moved(true, inputs(true, false, true), false, opts(false, true), s);
        assert_eq!(step, GestureStep::Idle);
        assert!(!s.active && !s.cancelled_until_release);
        // Releasing the modifier while LMB still held re-Begins same drag.
        let (s, step) = step_moved(
            true,
            inputs(false, false, true),
            false,
            opts(false, true),
            s,
        );
        assert_eq!(step, GestureStep::Begin, "snap back on must re-Begin");
        assert!(s.active);
        // LMB release now ends the re-begun drag with a drop.
        let (s, step) = step_moved(
            true,
            inputs(false, false, false),
            false,
            opts(false, true),
            s,
        );
        assert_eq!(step, GestureStep::End);
        assert_eq!(s, GestureState::default());

        // Normal mode: releasing the modifier mid-drag (LMB held) also
        // suppresses without a drop or latch; re-pressing re-Begins.
        let (s, _) = step_moved(
            true,
            inputs(true, false, true),
            false,
            opts(false, false),
            GestureState::default(),
        );
        let (s, step) = step_moved(
            true,
            inputs(false, false, true),
            false,
            opts(false, false),
            s,
        );
        assert_eq!(step, GestureStep::Cancel);
        assert_ne!(step, GestureStep::End);
        assert!(!s.cancelled_until_release && !s.active);
        let (s, step) = step_moved(
            true,
            inputs(true, false, true),
            false,
            opts(false, false),
            s,
        );
        assert_eq!(step, GestureStep::Begin, "modifier re-press must re-Begin");
        assert!(s.active);
    }

    #[test]
    fn f1_lmb_release_while_snap_suppressed_is_idle_no_drop() {
        // Snap-off suppressed (active=false, no latch): LMB release must
        // be Idle (never End/drop) and reset to default.
        let (s, _) = step_moved(
            true,
            inputs(true, false, true),
            false,
            opts(false, false),
            GestureState::default(),
        );
        let (s, step) = step_moved(
            true,
            inputs(false, false, true),
            false,
            opts(false, false),
            s,
        );
        assert_eq!(step, GestureStep::Cancel);
        assert!(!s.active && !s.cancelled_until_release);
        let (s, step) = step_moved(
            true,
            inputs(false, false, false),
            false,
            opts(false, false),
            s,
        );
        assert_eq!(step, GestureStep::Idle, "release while suppressed: no drop");
        assert_eq!(s, GestureState::default());
    }

    #[test]
    fn f1_escape_latch_survives_snap_off_on_cycle() {
        // Escape latch is preserved through a snap-off/on cycle in the
        // same drag: snap-off must not clear a pre-existing latch, so
        // re-enabling snap mid-hold still cannot restart after Escape.
        let o = opts(false, false);
        let (s, step) = step_moved(
            true,
            inputs(true, false, true),
            false,
            o,
            GestureState::default(),
        );
        assert_eq!(step, GestureStep::Begin);
        let (s, step) = step_moved(true, inputs(true, false, true), true, o, s);
        assert_eq!(step, GestureStep::EscapeCancel);
        assert!(s.cancelled_until_release && !s.active);
        // Snap off (modifier released, LMB held): Idle, latch preserved.
        let (s, step) = step_moved(true, inputs(false, false, true), false, o, s);
        assert_eq!(step, GestureStep::Idle);
        assert!(s.cancelled_until_release && !s.active);
        // Snap back on: still latched, never Begin.
        let (s, step) = step_moved(true, inputs(true, false, true), false, o, s);
        assert_eq!(step, GestureStep::Idle);
        assert_ne!(step, GestureStep::Begin);
        assert!(s.cancelled_until_release && !s.active);
        // LMB release clears with no drop.
        let (s, step) = step_moved(true, inputs(true, false, false), false, o, s);
        assert_eq!(step, GestureStep::Idle);
        assert_eq!(s, GestureState::default());
    }

    #[test]
    fn f1_right_click_toggle_edges_rebegin_and_release() {
        let o = opts(true, false);
        // LMB held, no modifier: idle. RMB edge flips toggle -> Begin.
        let (s, step) = step_moved(
            true,
            inputs(false, false, true),
            false,
            o,
            GestureState::default(),
        );
        assert_eq!(step, GestureStep::Idle);
        let (s, step) = step_moved(true, inputs(false, true, true), false, o, s);
        assert_eq!(step, GestureStep::Begin);
        assert!(s.right_toggle && s.active);
        // RMB held (no new edge): still tracking, toggle unchanged.
        let (s, step) = step_moved(true, inputs(false, true, true), false, o, s);
        assert_eq!(step, GestureStep::Track);
        assert!(s.right_toggle);
        // RMB released: no edge, still tracking.
        let (s, step) = step_moved(true, inputs(false, false, true), false, o, s);
        assert_eq!(step, GestureStep::Track);
        // Second RMB edge toggles snap off: Cancel (hide), never End/drop,
        // and NO latch — a third RMB edge in the same drag re-Begins.
        let (s, step) = step_moved(true, inputs(false, true, true), false, o, s);
        assert_eq!(step, GestureStep::Cancel);
        assert_ne!(step, GestureStep::End, "toggle-off must not drop");
        assert!(!s.right_toggle && !s.cancelled_until_release && !s.active);
        // RMB released (still suppressed), then a fresh edge toggles on.
        let (s, step) = step_moved(true, inputs(false, false, true), false, o, s);
        assert_eq!(step, GestureStep::Idle);
        let (s, step) = step_moved(true, inputs(false, true, true), false, o, s);
        assert_eq!(step, GestureStep::Begin, "toggle back on must re-Begin");
        assert!(s.right_toggle && s.active);
        // LMB release ends the re-begun drag (End/drop) and clears toggle;
        // fresh plain drag stays idle.
        let (s, step) = step_moved(true, inputs(false, false, false), false, o, s);
        assert_eq!(step, GestureStep::End);
        assert_eq!(s, GestureState::default());
        let (_, step) = step_moved(true, inputs(false, false, true), false, o, s);
        assert_eq!(
            step,
            GestureStep::Idle,
            "toggle must not persist across drags"
        );
    }

    #[test]
    fn f1_right_click_disabled_and_edge_requires_lmb() {
        // Option off: RMB edges never flip anything.
        let o = opts(false, false);
        let (s, step) = step_moved(
            true,
            inputs(false, true, true),
            false,
            o,
            GestureState::default(),
        );
        assert_eq!(step, GestureStep::Idle);
        assert!(!s.right_toggle);

        // Option on but RMB pressed BEFORE LMB: no edge while LMB held
        // (prev_right_down already true), so no toggle.
        let o = opts(true, false);
        let (s, step) = step_moved(
            true,
            inputs(false, true, false),
            false,
            o,
            GestureState::default(),
        );
        assert_eq!(step, GestureStep::Idle);
        let (s, step) = step_moved(true, inputs(false, true, true), false, o, s);
        assert_eq!(step, GestureStep::Idle);
        assert!(!s.right_toggle);
        // Release + fresh RMB edge while LMB held toggles on.
        let (s, _) = step_moved(true, inputs(false, false, true), false, o, s);
        let (s, step) = step_moved(true, inputs(false, true, true), false, o, s);
        assert_eq!(step, GestureStep::Begin);
        assert!(s.right_toggle);
    }

    #[test]
    fn f1_escape_wins_over_toggle_and_disabled_mid_gesture() {
        let o = opts(true, false);
        // Active via toggle; Escape + simultaneous RMB edge -> EscapeCancel.
        let (s, _) = step_moved(
            true,
            inputs(false, true, true),
            false,
            o,
            GestureState::default(),
        );
        let (s, step) = step_moved(true, inputs(false, false, true), false, o, s);
        assert_eq!(step, GestureStep::Track);
        let (s, step) = step_moved(true, inputs(false, true, true), true, o, s);
        assert_eq!(step, GestureStep::EscapeCancel);
        assert_ne!(step, GestureStep::End);
        assert!(s.cancelled_until_release && !s.active);

        // Disabled mid-gesture (always mode): Cancel + latch; re-enable
        // while held stays suppressed; LMB release clears without drop.
        let oa = opts(false, true);
        let (s, _) = step_moved(
            true,
            inputs(false, false, true),
            false,
            oa,
            GestureState::default(),
        );
        let (s, step) = step_moved(false, inputs(false, false, true), false, oa, s);
        assert_eq!(step, GestureStep::Cancel);
        assert!(s.cancelled_until_release);
        let (s, step) = step_moved(true, inputs(false, false, true), false, oa, s);
        assert_eq!(step, GestureStep::Idle);
        assert_ne!(step, GestureStep::Begin);
        let (s, step) = step_moved(true, inputs(false, false, false), false, oa, s);
        assert_eq!(step, GestureStep::Idle);
        assert_eq!(s, GestureState::default());
    }

    #[test]
    fn f1_notifier_sync_drag_snap_options_maps_modifier_vk() {
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
        let mut settings = crate::config::default_config().settings;
        settings.drag_snap_modifier = crate::config::DragSnapModifier::Alt;
        settings.drag_snap_right_click = true;
        settings.drag_snap_always = true;
        settings.drag_transparent_window = true;
        notifier.sync_drag_snap_options(&settings);
        let drained = queue.drain();
        assert_eq!(drained.len(), 1);
        match &drained[0] {
            NativeMessage::SetDragSnapOptions {
                modifier_vk,
                right_click,
                always,
                restore_unsnap_size,
                drag_transparent,
            } => {
                assert_eq!(*modifier_vk, VK_MENU);
                assert!(*right_click);
                assert!(*always);
                assert!(*restore_unsnap_size);
                assert!(*drag_transparent);
            }
            other => panic!("unexpected message: {other:?}"),
        }
        // Defaults map to Ctrl/false/false.
        let queue2 = Arc::new(NativeQueue::new());
        let notifier2 = NativeNotifier::new(queue2.clone(), Arc::new(OnceLock::new()));
        notifier2.sync_drag_snap_options(&crate::config::Settings::default());
        let drained = queue2.drain();
        match &drained[0] {
            NativeMessage::SetDragSnapOptions {
                modifier_vk,
                right_click,
                always,
                restore_unsnap_size,
                drag_transparent,
            } => {
                assert_eq!(*modifier_vk, VK_CONTROL);
                assert!(!*right_click);
                assert!(!*always);
                assert!(*restore_unsnap_size);
                assert!(!*drag_transparent);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    /* --------------------------- F6: span ------------------------------- */

    fn span_inputs(modifier: bool, secondary: bool, middle: bool, left: bool) -> GestureInputs {
        GestureInputs {
            modifier_down: modifier,
            secondary_down: secondary,
            middle_down: middle,
            left_down: left,
            ..GestureInputs::default()
        }
    }

    #[test]
    fn f6_secondary_modifier_mapping_per_trigger() {
        // Ctrl trigger -> Shift secondary; Shift/Alt triggers -> Ctrl.
        assert_eq!(secondary_vk(VK_CONTROL), VK_SHIFT);
        assert_eq!(secondary_vk(VK_SHIFT), VK_CONTROL);
        assert_eq!(secondary_vk(VK_MENU), VK_CONTROL);
    }

    #[test]
    fn f6_secondary_modifier_engages_span_and_release_disengages() {
        let o = opts(false, false);
        // Begin with trigger held, no secondary: single-zone.
        let (s, step) = step_moved(
            true,
            span_inputs(true, false, false, true),
            false,
            o,
            GestureState::default(),
        );
        assert_eq!(step, GestureStep::Begin);
        assert!(!s.span_active && !s.span_latch);
        // Pressing the secondary modifier mid-drag engages span.
        let (s, step) = step_moved(true, span_inputs(true, true, false, true), false, o, s);
        assert_eq!(step, GestureStep::Track);
        assert!(s.span_active, "secondary held must engage span");
        // Releasing it disengages (drag continues single-zone).
        let (s, step) = step_moved(true, span_inputs(true, false, false, true), false, o, s);
        assert_eq!(step, GestureStep::Track);
        assert!(!s.span_active);
        // LMB release ends the drag and resets span state.
        let (s, step) = step_moved(true, span_inputs(true, false, false, false), false, o, s);
        assert_eq!(step, GestureStep::End);
        assert_eq!(s, GestureState::default());
    }

    #[test]
    fn f6_middle_click_edge_toggles_span_latch() {
        let o = opts(false, false);
        let (s, step) = step_moved(
            true,
            span_inputs(true, false, false, true),
            false,
            o,
            GestureState::default(),
        );
        assert_eq!(step, GestureStep::Begin);
        // Middle-click edge while LMB held: latch on, span active even
        // without the secondary modifier.
        let (s, step) = step_moved(true, span_inputs(true, false, true, true), false, o, s);
        assert_eq!(step, GestureStep::Track);
        assert!(s.span_latch && s.span_active);
        // Holding middle: no new edge, latch stays on.
        let (s, _) = step_moved(true, span_inputs(true, false, true, true), false, o, s);
        assert!(s.span_latch);
        // Release middle, press again: second edge toggles latch off.
        let (s, _) = step_moved(true, span_inputs(true, false, false, true), false, o, s);
        assert!(s.span_latch, "latch persists while LMB held");
        let (s, _) = step_moved(true, span_inputs(true, false, true, true), false, o, s);
        assert!(!s.span_latch && !s.span_active, "second edge toggles off");
        // LMB release (middle released too) resets the latch for the
        // next drag.
        let (s, step) = step_moved(true, span_inputs(true, false, false, false), false, o, s);
        assert_eq!(step, GestureStep::End);
        assert_eq!(s, GestureState::default());
    }

    #[test]
    fn f6_middle_edge_without_lmb_does_not_toggle() {
        let o = opts(false, false);
        // Middle pressed before LMB: prev_middle_down already true when
        // LMB goes down, so no edge fires during the drag.
        let (s, step) = step_moved(
            true,
            span_inputs(true, false, true, false),
            false,
            o,
            GestureState::default(),
        );
        assert_eq!(step, GestureStep::Idle);
        assert!(!s.span_latch);
        let (s, step) = step_moved(true, span_inputs(true, false, true, true), false, o, s);
        assert_eq!(step, GestureStep::Begin);
        assert!(!s.span_latch, "stale middle press must not toggle");
    }

    #[test]
    fn f6_anchor_fallback_and_union_helpers() {
        // Span engaged with no hover: no anchor, no union (single-zone).
        assert_eq!(next_span_anchor(None, None, true), None);
        assert_eq!(
            span_union_for(
                None,
                Some(Rect {
                    x: 0,
                    y: 0,
                    w: 10,
                    h: 10
                })
            ),
            None
        );
        assert_eq!(
            span_union_for(
                Some(Rect {
                    x: 0,
                    y: 0,
                    w: 10,
                    h: 10
                }),
                None
            ),
            None
        );
        // First hover becomes the anchor and sticks while span is active.
        assert_eq!(next_span_anchor(None, Some(3), true), Some(3));
        assert_eq!(next_span_anchor(Some(3), Some(5), true), Some(3));
        // Disengaging clears the anchor.
        assert_eq!(next_span_anchor(Some(3), Some(5), false), None);
        // Union is the bounding box of anchor + hover.
        let a = Rect {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        };
        let b = Rect {
            x: 100,
            y: 0,
            w: 100,
            h: 100,
        };
        assert_eq!(
            span_union_for(Some(a), Some(b)),
            Some(Rect {
                x: 0,
                y: 0,
                w: 200,
                h: 100
            })
        );
    }

    #[test]
    fn f6_resize_cursor_suppresses_snap_entirely() {
        let o = opts(false, false);
        let resize = GestureInputs {
            resize_cursor: true,
            ..span_inputs(true, false, false, true)
        };
        // Resize drag from the start: never Begin, latched until release.
        let (s, step) = step_moved(true, resize, false, o, GestureState::default());
        assert_eq!(step, GestureStep::Idle);
        assert!(!s.active && s.cancelled_until_release);
        // Cursor changes shape mid-hold: still suppressed (latched).
        let (s, step) = step_moved(true, span_inputs(true, false, false, true), false, o, s);
        assert_eq!(step, GestureStep::Idle);
        assert!(!s.active);
        // Release clears; a fresh non-resize drag begins normally.
        let (s, step) = step_moved(true, span_inputs(true, false, false, false), false, o, s);
        assert_eq!(step, GestureStep::Idle);
        assert_eq!(s, GestureState::default());
        let (_, step) = step_moved(true, span_inputs(true, false, false, true), false, o, s);
        assert_eq!(step, GestureStep::Begin);

        // Resize cursor appearing mid-drag cancels without a drop.
        let (s, _) = step_moved(
            true,
            span_inputs(true, false, false, true),
            false,
            o,
            GestureState::default(),
        );
        assert!(s.active);
        let (s, step) = step_moved(true, resize, false, o, s);
        assert_eq!(step, GestureStep::Cancel);
        assert_ne!(step, GestureStep::End, "resize cancel must not drop");
        assert!(s.cancelled_until_release && !s.active);
    }

    #[test]
    fn f6_escape_still_cancels_span_drag_without_drop() {
        let o = opts(false, false);
        let (s, _) = step_moved(
            true,
            span_inputs(true, true, false, true),
            false,
            o,
            GestureState::default(),
        );
        assert!(s.active && s.span_active);
        let (s, step) = step_moved(true, span_inputs(true, true, false, true), true, o, s);
        assert_eq!(step, GestureStep::EscapeCancel);
        assert_ne!(step, GestureStep::End);
        assert!(s.cancelled_until_release && !s.active);
    }

    /* --------------------- B1: movement threshold --------------------- */

    #[test]
    fn b1_click_without_move_never_begins_or_drops_in_any_mode() {
        // Direct super::gesture_step calls with explicit cursor/threshold:
        // a plain click (LMB down, no movement, release) must stay Idle
        // in normal, always and right-click modes — never Begin, never End.
        for (name, o) in [
            ("normal", opts(false, false)),
            ("always", opts(false, true)),
            ("right-click", opts(true, false)),
        ] {
            // Normal/always: LMB held at the anchor, then released.
            // Right-click mode needs the RMB toggle edge to engage snap;
            // that is covered separately below — here the plain click
            // (no RMB) is idle in every mode.
            let held = if name == "always" {
                inputs(false, false, true)
            } else {
                inputs(true, false, true)
            };
            let (s, step) =
                super::gesture_step(true, held, false, o, GestureState::default(), (500, 500), 4);
            assert_eq!(step, GestureStep::Idle, "{name}: click must not Begin");
            assert!(!s.active, "{name}: click must not activate");
            assert_eq!(s.down_pos, Some((500, 500)), "{name}: anchor recorded");
            // Still held, still no movement: still Idle.
            let (s, step) = super::gesture_step(true, held, false, o, s, (500, 500), 4);
            assert_eq!(step, GestureStep::Idle, "{name}: held click stays Idle");
            // Release: Idle, never End (no drop), state reset.
            let released = GestureInputs {
                left_down: false,
                ..held
            };
            let (s, step) = super::gesture_step(true, released, false, o, s, (500, 500), 4);
            assert_eq!(
                step,
                GestureStep::Idle,
                "{name}: click release must not drop"
            );
            assert_ne!(step, GestureStep::End);
            assert_eq!(s, GestureState::default());
        }
    }

    #[test]
    fn b1_movement_beyond_threshold_begins_on_either_axis() {
        let o = opts(false, true); // always mode: the B1 regression mode
        let held = inputs(false, false, true);
        // Anchor at (500,500).
        let (s, step) =
            super::gesture_step(true, held, false, o, GestureState::default(), (500, 500), 4);
        assert_eq!(step, GestureStep::Idle);
        // Exactly at threshold (4px) on x: not > threshold, no Begin.
        let (s, step) = super::gesture_step(true, held, false, o, s, (504, 500), 4);
        assert_eq!(step, GestureStep::Idle, "4px == threshold must not Begin");
        assert!(!s.active);
        // Beyond threshold on x: Begin.
        let (s, step) = super::gesture_step(true, held, false, o, s, (505, 500), 4);
        assert_eq!(step, GestureStep::Begin, "5px on x must Begin");
        assert!(s.active);
        // Once active, moving back to the anchor still Tracks (stays
        // active until release/snap-off), and release Ends with a drop.
        let (s, step) = super::gesture_step(true, held, false, o, s, (500, 500), 4);
        assert_eq!(step, GestureStep::Track, "active gesture must stay active");
        let released = GestureInputs {
            left_down: false,
            ..held
        };
        let (s, step) = super::gesture_step(true, released, false, o, s, (500, 500), 4);
        assert_eq!(step, GestureStep::End);
        assert_eq!(s, GestureState::default());

        // Y axis alone beyond threshold also Begins (normal mode).
        let o = opts(false, false);
        let held = inputs(true, false, true);
        let (s, _) =
            super::gesture_step(true, held, false, o, GestureState::default(), (500, 500), 4);
        let (s, step) = super::gesture_step(true, held, false, o, s, (500, 506), 4);
        assert_eq!(step, GestureStep::Begin, "6px on y must Begin");
        assert!(s.active);
        // Negative direction beyond threshold also Begins.
        let (s, _) =
            super::gesture_step(true, held, false, o, GestureState::default(), (500, 500), 4);
        let (_, step) = super::gesture_step(true, held, false, o, s, (494, 500), 4);
        assert_eq!(step, GestureStep::Begin, "-6px on x must Begin");
    }

    #[test]
    fn b1_threshold_applies_after_snap_engages_mid_drag() {
        // LMB goes down (snap off in normal mode), cursor moves a lot,
        // then the modifier engages snap: down_pos was anchored at the
        // LMB-down edge, so the already-moved cursor Begins immediately.
        let o = opts(false, false);
        let (s, step) = super::gesture_step(
            true,
            inputs(false, false, true),
            false,
            o,
            GestureState::default(),
            (100, 100),
            4,
        );
        assert_eq!(step, GestureStep::Idle);
        assert_eq!(s.down_pos, Some((100, 100)));
        let (s, step) =
            super::gesture_step(true, inputs(false, false, true), false, o, s, (300, 100), 4);
        assert_eq!(step, GestureStep::Idle, "snap still off: no Begin");
        let (s, step) =
            super::gesture_step(true, inputs(true, false, true), false, o, s, (300, 100), 4);
        assert_eq!(step, GestureStep::Begin, "already moved past threshold");
        assert!(s.active);
    }

    #[test]
    fn b1_own_pid_guard_skips_only_own_windows() {
        assert!(is_own_pid(4242, 4242), "own window must be skipped");
        assert!(!is_own_pid(4243, 4242), "other windows must not be skipped");
        assert!(!is_own_pid(0, 4242), "failed pid query must not skip");
        assert!(
            !is_own_pid(4242, 0),
            "zero own pid never matches a real window"
        );
    }

    /* ------------------------- snap assist ------------------------------ */

    #[test]
    fn assist_layout_single_row_up_to_six() {
        let work = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        let (cols, rows, win_w, win_h) = assist_layout(6, work);
        assert_eq!((cols, rows), (6, 1));
        assert_eq!(win_w, 20 + 6 * 176 + 5 * 8);
        assert_eq!(win_h, 20 + 132);
        let (cols, rows, _, _) = assist_layout(1, work);
        assert_eq!((cols, rows), (1, 1));
        assert_eq!(assist_layout(0, work), (0, 0, 0, 0));
        assert!(assist_card_rects(0, work).is_empty());
    }

    #[test]
    fn assist_layout_wraps_two_rows_when_too_wide() {
        let work = Rect {
            x: 0,
            y: 0,
            w: 800,
            h: 1040,
        };
        let (cols, rows, win_w, win_h) = assist_layout(6, work);
        assert_eq!((cols, rows), (3, 2));
        assert_eq!(win_w, 20 + 3 * 176 + 2 * 8);
        assert_eq!(win_h, 20 + 2 * 132 + 8);
        let cards = assist_card_rects(6, work);
        assert_eq!(cards.len(), 6);
        // Second row starts below the first.
        assert_eq!(cards[3].x, cards[0].x);
        assert!(cards[3].y > cards[0].y);
    }

    #[test]
    fn assist_thumb_rect_inside_card_with_title_below() {
        let work = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        let cards = assist_card_rects(3, work);
        let card = cards[0];
        assert_eq!(
            card,
            Rect {
                x: 10,
                y: 10,
                w: 176,
                h: 132
            }
        );
        let thumb = assist_thumb_rect(card);
        assert_eq!(
            thumb,
            Rect {
                x: 16,
                y: 16,
                w: 164,
                h: 98
            }
        );
        // Thumb dest stays strictly inside the card; the title strip
        // (bottom ASSIST_TITLE_H) lies below the thumb rect.
        assert!(thumb.x > card.x && thumb.y > card.y);
        assert!(thumb.x + thumb.w < card.x + card.w);
        assert!(thumb.y + thumb.h <= card.y + card.h - ASSIST_TITLE_H);
    }

    #[test]
    fn assist_window_rect_centers_in_zone_and_clamps_to_work() {
        let work = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        let target = Rect {
            x: 100,
            y: 100,
            w: 400,
            h: 300,
        };
        assert_eq!(
            assist_window_rect(target, 200, 100, work),
            Rect {
                x: 200,
                y: 200,
                w: 200,
                h: 100
            }
        );
        // Near the right edge: centered would overflow, so it clamps.
        let edge = Rect {
            x: 1800,
            y: 0,
            w: 120,
            h: 100,
        };
        let placed = assist_window_rect(edge, 200, 100, work);
        assert_eq!(placed.x, 1920 - 200);
        assert_eq!(placed.y, 0);
        // Window larger than the work area pins to the origin.
        let huge = assist_window_rect(target, 3000, 100, work);
        assert_eq!(huge.x, work.x);
    }

    #[test]
    fn assist_hit_test_cards_and_gaps() {
        let work = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        let cards = assist_card_rects(3, work);
        assert_eq!(assist_hit_test(&cards, 20, 20), Some(0));
        assert_eq!(assist_hit_test(&cards, cards[1].x + 5, 20), Some(1));
        // The 8px gap between cards hits nothing.
        assert_eq!(
            assist_hit_test(&cards, cards[0].x + cards[0].w + 2, 20),
            None
        );
        assert_eq!(assist_hit_test(&cards, 0, 0), None);
        assert_eq!(assist_hit_test(&[], 20, 20), None);
    }

    #[test]
    fn assist_arming_and_dismiss_edges() {
        // Arming: only an observed LMB-up arms (the drag-release click
        // that showed the assist must not dismiss it).
        assert!(!assist_arm_update(false, true));
        assert!(assist_arm_update(false, false));
        assert!(assist_arm_update(true, true));
        // Click-outside: armed + fresh edge + outside only.
        assert!(assist_should_hide_on_click(true, false, true, false));
        assert!(!assist_should_hide_on_click(true, false, true, true));
        assert!(!assist_should_hide_on_click(false, false, true, false));
        assert!(!assist_should_hide_on_click(true, true, true, false));
        assert!(!assist_should_hide_on_click(true, false, false, false));
        // Esc edge while visible only.
        assert!(assist_should_hide_on_esc(true, false, true));
        assert!(!assist_should_hide_on_esc(true, true, true));
        assert!(!assist_should_hide_on_esc(false, false, true));
    }

    /* --------------------------- F5: HUD -------------------------------- */

    #[test]
    fn hud_window_pos_is_bottom_centre() {
        let work = Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040,
        };
        assert_eq!(hud_window_pos(work, 220, 110), (850, 914));
        // Offset work area (secondary monitor origin) shifts accordingly.
        let work2 = Rect {
            x: -1920,
            y: 0,
            w: 1920,
            h: 1040,
        };
        assert_eq!(hud_window_pos(work2, 220, 110), (-1070, 914));
    }

    #[test]
    fn hud_preview_rects_scale_percent_zones() {
        use crate::ui_core::geometry::RectPct;
        let zones = vec![
            RectPct {
                x: 0.0,
                y: 0.0,
                w: 50.0,
                h: 100.0,
            },
            RectPct {
                x: 50.0,
                y: 0.0,
                w: 50.0,
                h: 100.0,
            },
            RectPct {
                x: 25.0,
                y: 25.0,
                w: 50.0,
                h: 50.0,
            },
        ];
        let rects = hud_preview_rects(&zones, (10, 34, 200, 66));
        assert_eq!(rects[0], (10, 34, 110, 100));
        assert_eq!(rects[1], (110, 34, 210, 100));
        assert_eq!(rects[2], (60, 51, 160, 84));
        assert!(hud_preview_rects(&[], (10, 34, 200, 66)).is_empty());
    }

    #[test]
    fn f5_notifier_show_profile_hud_pushes_message() {
        use crate::ui_core::geometry::RectPct;
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
        notifier.show_profile_hud(
            "Coding",
            vec![RectPct {
                x: 0.0,
                y: 0.0,
                w: 50.0,
                h: 100.0,
            }],
        );
        let drained = queue.drain();
        assert_eq!(drained.len(), 1);
        match &drained[0] {
            NativeMessage::ShowProfileHud { name, zones } => {
                assert_eq!(name, "Coding");
                assert_eq!(zones.len(), 1);
                assert_eq!(zones[0].w, 50.0);
            }
            other => panic!("unexpected message: {other:?}"),
        }
        // Kind-coalesced: a second show replaces the first.
        notifier.show_profile_hud("Trading", vec![]);
        let drained = queue.drain();
        assert_eq!(drained.len(), 1);
        match &drained[0] {
            NativeMessage::ShowProfileHud { name, .. } => assert_eq!(name, "Trading"),
            other => panic!("unexpected message: {other:?}"),
        }
    }

    /* --------------------- Feature A: flash zones ----------------------- */

    #[test]
    fn flash_deadline_and_hide_decision() {
        let now = Instant::now();
        let until = flash_deadline(now);
        assert_eq!(until.duration_since(now), Duration::from_millis(500));
        // Before the deadline: keep showing.
        assert!(!flash_should_hide(Some(until), now, false));
        // At/after the deadline with no gesture: hide.
        assert!(flash_should_hide(Some(until), until, false));
        assert!(flash_should_hide(
            Some(until),
            until + Duration::from_millis(1),
            false
        ));
        // A gesture owns the overlay: never hide mid-drag.
        assert!(!flash_should_hide(Some(until), until, true));
        // No flash pending: never hide.
        assert!(!flash_should_hide(None, until, false));
        // Re-flash resets the deadline (a later deadline hides later).
        let later = flash_deadline(now + Duration::from_millis(400));
        assert!(later > until);
        assert!(!flash_should_hide(Some(later), until, false));
    }

    #[test]
    fn loop_timeout_wakes_at_flash_deadline() {
        let now = Instant::now();
        assert_eq!(loop_timeout_ms(true, None, now), ACTIVE_MS);
        assert_eq!(loop_timeout_ms(false, None, now), IDLE_MS);
        // 500 ms out clamps to the idle cadence; 50 ms out wakes in 50 ms.
        assert_eq!(
            loop_timeout_ms(false, Some(flash_deadline(now)), now),
            IDLE_MS
        );
        assert_eq!(
            loop_timeout_ms(false, Some(now + Duration::from_millis(50)), now),
            50
        );
        // Past deadline clamps to 1 ms (hide on the next tick).
        assert_eq!(
            loop_timeout_ms(false, Some(now), now + Duration::from_millis(10)),
            1
        );
        // Active drag always wins over the flash deadline.
        assert_eq!(
            loop_timeout_ms(true, Some(now + Duration::from_millis(50)), now),
            ACTIVE_MS
        );
    }

    #[test]
    fn notifier_flash_zones_pushes_coalesced_message() {
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
        notifier.flash_zones();
        notifier.flash_zones();
        let drained = queue.drain();
        assert_eq!(drained.len(), 1, "re-flash must coalesce: {drained:?}");
        assert!(matches!(drained[0], NativeMessage::FlashZones));
        assert_eq!(NativeMessage::FlashZones.kind(), 12);
    }

    /* ---------------- Feature B: drag transparency ---------------------- */

    #[test]
    fn transparency_decision_and_exstyle_helpers() {
        // Only when enabled, not own, not elevation-blocked.
        assert!(should_make_transparent(true, false, false));
        assert!(!should_make_transparent(false, false, false));
        assert!(!should_make_transparent(true, true, false));
        assert!(!should_make_transparent(true, false, true));

        let layered_bit = WS_EX_LAYERED.0 as isize;
        // Apply sets the bit, preserving other bits; idempotent.
        assert_eq!(transparency_apply_exstyle(0), layered_bit);
        assert_eq!(
            transparency_apply_exstyle(0x10 | layered_bit),
            0x10 | layered_bit
        );
        // Clear removes only the layered bit.
        assert_eq!(transparency_clear_exstyle(0x10 | layered_bit), 0x10);
        assert_eq!(transparency_clear_exstyle(0x10), 0x10);

        // Restore: previously layered -> full attributes back; otherwise clear bit.
        let was = DragTransparency {
            hwnd: 42,
            was_layered: true,
            prev_colorkey: 0x112233,
            prev_alpha: 200,
            prev_flags: 0x3,
        };
        assert_eq!(
            transparency_restore(&was),
            TransparencyRestore::RestoreLayered {
                colorkey: 0x112233,
                alpha: 200,
                flags: 0x3,
            }
        );
        let was_not = DragTransparency {
            hwnd: 42,
            was_layered: false,
            prev_colorkey: 0,
            prev_alpha: 255,
            prev_flags: 0,
        };
        assert_eq!(
            transparency_restore(&was_not),
            TransparencyRestore::ClearLayered
        );
        assert_eq!(DRAG_TRANSPARENT_ALPHA, 160);
    }

    /* ------------------------ WP5: overlay labels ----------------------- */

    #[test]
    fn set_zones_message_carries_labels() {
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
        let zones = vec![OverlayZone {
            id: 7,
            rect: Rect {
                x: 1,
                y: 2,
                w: 3,
                h: 4,
            },
            label: "Editor".into(),
        }];
        notifier.set_zones(zones.clone());
        let drained = queue.drain();
        assert_eq!(drained.len(), 1);
        match &drained[0] {
            NativeMessage::SetZones { zones: got } => assert_eq!(got, &zones),
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn truncate_label_ellipsizes_long_names() {
        assert_eq!(truncate_label("Editor", 18), "Editor");
        assert_eq!(truncate_label("  Browser  ", 18), "Browser");
        let short = truncate_label("A very long zone name that should be shortened", 10);
        assert_eq!(short.chars().count(), 10);
        assert!(short.ends_with('…'));
        assert_eq!(truncate_label("Anything", 0), "");
    }

    #[test]
    fn buffer_rect_converts_and_clamps_to_work() {
        let work = Rect {
            x: 100,
            y: 50,
            w: 800,
            h: 600,
        };
        // Fully inside: plain offset.
        assert_eq!(
            buffer_rect(
                Rect {
                    x: 200,
                    y: 150,
                    w: 300,
                    h: 200
                },
                work
            ),
            Some((100, 100, 400, 300))
        );
        // Partially off the left/top and right/bottom edges: clamped.
        assert_eq!(
            buffer_rect(
                Rect {
                    x: 0,
                    y: 0,
                    w: 300,
                    h: 200
                },
                work
            ),
            Some((0, 0, 200, 150))
        );
        assert_eq!(
            buffer_rect(
                Rect {
                    x: 800,
                    y: 550,
                    w: 300,
                    h: 200
                },
                work
            ),
            Some((700, 500, 800, 600))
        );
    }

    #[test]
    fn buffer_rect_outside_work_is_none() {
        let work = Rect {
            x: 100,
            y: 50,
            w: 800,
            h: 600,
        };
        // Entirely left of the work area (must not wrap to full width).
        assert_eq!(
            buffer_rect(
                Rect {
                    x: 0,
                    y: 100,
                    w: 50,
                    h: 100
                },
                work
            ),
            None
        );
        // Entirely below the work area.
        assert_eq!(
            buffer_rect(
                Rect {
                    x: 200,
                    y: 700,
                    w: 100,
                    h: 100
                },
                work
            ),
            None
        );
        // Degenerate work area.
        assert_eq!(
            buffer_rect(
                Rect {
                    x: 0,
                    y: 0,
                    w: 10,
                    h: 10
                },
                Rect {
                    x: 0,
                    y: 0,
                    w: 0,
                    h: 0
                }
            ),
            None
        );
    }

    #[test]
    fn overlay_dirty_clips_cover_prev_and_curr_hover_and_span() {
        let work = Rect {
            x: 0,
            y: 0,
            w: 1000,
            h: 800,
        };
        let a = Rect {
            x: 0,
            y: 0,
            w: 500,
            h: 800,
        };
        let b = Rect {
            x: 500,
            y: 0,
            w: 500,
            h: 800,
        };
        let span = Rect {
            x: 100,
            y: 100,
            w: 800,
            h: 600,
        };
        // Hover moved A -> B: both rects are dirty, in order.
        assert_eq!(
            overlay_dirty_clips(Some(a), Some(b), None, None, work),
            vec![(0, 0, 500, 800), (500, 0, 1000, 800)]
        );
        // Hover unchanged + span appeared: hover rect once (deduped), span.
        assert_eq!(
            overlay_dirty_clips(Some(a), Some(a), None, Some(span), work),
            vec![(0, 0, 500, 800), (100, 100, 900, 700)]
        );
        // Nothing dynamic on either frame: no clips.
        assert!(overlay_dirty_clips(None, None, None, None, work).is_empty());
        // Span shrank: previous (larger) span rect stays dirty.
        let small_span = Rect {
            x: 200,
            y: 200,
            w: 200,
            h: 200,
        };
        assert_eq!(
            overlay_dirty_clips(None, None, Some(span), Some(small_span), work),
            vec![(100, 100, 900, 700), (200, 200, 400, 400)]
        );
    }

    #[test]
    fn blit_rect_clipped_paints_only_the_intersection() {
        // 8x4 BGRA buffer, stride 8.
        let mut pixels = vec![0u8; 8 * 4 * 4];
        blit_rect_clipped(
            &mut pixels,
            8,
            (2, 1, 6, 3),
            (10, 20, 30, 40),
            &[(0, 0, 4, 4)],
        );
        let px = |x: usize, y: usize| {
            let off = (y * 8 + x) * 4;
            (
                pixels[off],
                pixels[off + 1],
                pixels[off + 2],
                pixels[off + 3],
            )
        };
        // Inside both rect and clip: painted (BGRA byte order).
        assert_eq!(px(3, 2), (30, 20, 10, 40));
        assert_eq!(px(2, 1), (30, 20, 10, 40));
        // Inside rect but outside clip: untouched.
        assert_eq!(px(5, 2), (0, 0, 0, 0));
        // Inside clip but outside rect: untouched.
        assert_eq!(px(2, 0), (0, 0, 0, 0));
    }

    #[test]
    fn clear_buffer_rect_zeroes_only_the_rect() {
        let mut pixels = vec![7u8; 8 * 4 * 4];
        clear_buffer_rect(&mut pixels, 8, (2, 1, 5, 3));
        let px = |x: usize, y: usize| {
            let off = (y * 8 + x) * 4;
            (
                pixels[off],
                pixels[off + 1],
                pixels[off + 2],
                pixels[off + 3],
            )
        };
        assert_eq!(px(2, 1), (0, 0, 0, 0));
        assert_eq!(px(4, 2), (0, 0, 0, 0));
        assert_eq!(px(5, 2), (7, 7, 7, 7));
        assert_eq!(px(2, 0), (7, 7, 7, 7));
        assert_eq!(px(2, 3), (7, 7, 7, 7));
    }

    #[test]
    fn label_alpha_strip_extends_right_and_down_clamped_to_work() {
        let work = Rect {
            x: 0,
            y: 0,
            w: 1000,
            h: 800,
        };
        assert_eq!(label_alpha_strip(10, 20, 200, work), (10, 20, 584, 84));
        // Near the right/bottom edges the strip clamps to the work area.
        assert_eq!(
            label_alpha_strip(900, 780, 990, work),
            (900, 780, 1000, 800)
        );
    }

    #[test]
    fn message_kinds_are_distinct() {
        let kinds = [
            NativeMessage::RebuildMenu {
                applied: String::new(),
                selected: String::new(),
                profiles: Vec::new(),
                enabled: true,
            }
            .kind(),
            NativeMessage::SetToggleLabel { enabled: true }.kind(),
            NativeMessage::ReregisterHotkeys {
                hotkeys: BTreeMap::new(),
            }
            .kind(),
            NativeMessage::SetZones { zones: Vec::new() }.kind(),
            NativeMessage::SetOverlayStyle {
                tints: Vec::new(),
                inactive_alpha: 0,
                active_alpha: 0,
            }
            .kind(),
            NativeMessage::ShowOverlay.kind(),
            NativeMessage::HideOverlay.kind(),
            NativeMessage::SetDragSnapOptions {
                modifier_vk: VK_CONTROL,
                right_click: false,
                always: false,
                restore_unsnap_size: true,
                drag_transparent: false,
            }
            .kind(),
            NativeMessage::ShowProfileHud {
                name: "Coding".into(),
                zones: Vec::new(),
            }
            .kind(),
            NativeMessage::FlashZones.kind(),
            NativeMessage::SetAutoSnap { enabled: true }.kind(),
            NativeMessage::AutoSnapResult {
                hwnd: 1,
                snapped: true,
            }
            .kind(),
            NativeMessage::UnsnapMirror {
                entries: Vec::new(),
                applied_zones: Vec::new(),
            }
            .kind(),
            NativeMessage::Shutdown.kind(),
        ];
        let mut unique = kinds.to_vec();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), kinds.len());
        assert_eq!(unique.len(), 14);
    }

    /* ------------------------- reverse updates ------------------------- */

    #[test]
    fn notifier_rebuild_menu_pushes_full_state() {
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
        let cfg = crate::config::default_config();
        notifier.rebuild_menu(TrayMenuState {
            applied: "Coding".into(),
            selected: "Trading".into(),
            profiles: cfg.profiles.keys().cloned().collect(),
            enabled: false,
        });
        let drained = queue.drain();
        assert_eq!(drained.len(), 1);
        match &drained[0] {
            NativeMessage::RebuildMenu {
                applied,
                selected,
                profiles,
                enabled,
            } => {
                assert_eq!(applied, "Coding");
                assert_eq!(selected, "Trading");
                assert_eq!(profiles.len(), 3);
                assert!(!enabled);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn notifier_reregister_hotkeys_pushes_bindings() {
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
        let mut hotkeys = BTreeMap::new();
        hotkeys.insert("clear_layout".to_string(), "Ctrl+Shift+1".to_string());
        notifier.reregister_hotkeys(&hotkeys);
        let drained = queue.drain();
        assert_eq!(drained.len(), 1);
        match &drained[0] {
            NativeMessage::ReregisterHotkeys { hotkeys } => {
                assert_eq!(hotkeys.get("clear_layout").unwrap(), "Ctrl+Shift+1");
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn notifier_sync_overlay_style_pushes_tints_and_alpha() {
        let queue = Arc::new(NativeQueue::new());
        let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
        let mut settings = crate::config::default_config().settings;
        settings.zone_tints = vec!["#010203".into()];
        settings.overlay_inactive_alpha = 111;
        settings.overlay_active_alpha = 222;
        notifier.sync_overlay_style(&settings);
        let drained = queue.drain();
        assert_eq!(drained.len(), 1);
        match &drained[0] {
            NativeMessage::SetOverlayStyle {
                tints,
                inactive_alpha,
                active_alpha,
            } => {
                assert_eq!(tints, &vec![(1, 2, 3)]);
                assert_eq!(*inactive_alpha, 111);
                assert_eq!(*active_alpha, 222);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    /* ----------------------------- D2 dialog --------------------------- */

    /// Answer the pending dirty-confirm the way the GPUI dialog would.
    fn answer_confirm(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
        outcome: crate::host::DirtyOutcome,
    ) -> bool {
        match rx.try_recv() {
            Ok(UiEvent::DirtyConfirm { reply, .. }) => {
                let _ = reply.send(outcome);
                true
            }
            _ => false,
        }
    }

    #[test]
    fn d2_discard_resends_profile_apply_with_discard_flag() {
        let (tx, rx) = mpsc::channel::<Command>();
        let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
        let mut pending = handle_tray_apply_reply(Err(ApiError::DirtyState), "Coding", &to_ui);
        assert!(pending.is_some(), "DirtyState must start a confirmation");
        assert!(
            answer_confirm(&mut ui_rx, crate::host::DirtyOutcome::Discard),
            "the dialog must be shown once"
        );
        let mut pending_applies = Vec::new();
        let mut pending_save = None;
        poll_pending_confirm(&mut pending, &tx, &mut pending_applies, &mut pending_save);
        assert!(pending_save.is_none(), "Discard must not park a Save");
        assert_eq!(
            pending_applies.len(),
            1,
            "discard re-send must keep its reply for the HUD path"
        );
        let cmd = rx.try_recv().expect("Discard must re-send the command");
        match cmd.payload {
            CommandPayload::ProfileApply {
                name,
                discard_dirty,
            } => {
                assert_eq!(name, "Coding");
                assert!(discard_dirty, "Discard must set discard_dirty=true");
            }
            other => panic!("unexpected payload: {other:?}"),
        }
    }

    #[test]
    fn d2_cancel_sends_no_command() {
        let (tx, rx) = mpsc::channel::<Command>();
        let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
        let mut pending = handle_tray_apply_reply(Err(ApiError::DirtyState), "Coding", &to_ui);
        assert!(answer_confirm(
            &mut ui_rx,
            crate::host::DirtyOutcome::Cancel
        ));
        let mut pending_applies = Vec::new();
        let mut pending_save = None;
        poll_pending_confirm(&mut pending, &tx, &mut pending_applies, &mut pending_save);
        assert!(pending_save.is_none(), "Cancel must not park a Save");
        assert!(pending_applies.is_empty(), "Cancel must not queue an apply");
        assert!(rx.try_recv().is_err(), "Cancel must not send a command");
    }

    /// Tray Save path: the Save answer dispatches a worker Save (parked
    /// outside `pending_applies`), and the clean
    /// `ProfileApply{discard_dirty:false}` retry is dispatched only after
    /// the Save reply succeeds — its reply receiver then joins
    /// `pending_applies` for the HUD path.
    #[test]
    fn d2_save_dispatches_save_then_clean_apply_after_save_success() {
        let (tx, rx) = mpsc::channel::<Command>();
        let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
        let mut pending = handle_tray_apply_reply(Err(ApiError::DirtyState), "Coding", &to_ui);
        assert!(answer_confirm(&mut ui_rx, crate::host::DirtyOutcome::Save));
        let mut pending_applies = Vec::new();
        let mut pending_save = None;
        poll_pending_confirm(&mut pending, &tx, &mut pending_applies, &mut pending_save);
        assert!(pending.is_none());
        assert!(
            pending_applies.is_empty(),
            "the Save reply must not enter pending_applies (it would be misread as an apply result)"
        );
        assert!(pending_save.is_some(), "Save must park its reply receiver");
        let save_cmd = rx.try_recv().expect("Save answer must dispatch Save");
        assert!(
            matches!(save_cmd.payload, CommandPayload::Save),
            "expected Save, got {:?}",
            save_cmd.payload
        );

        // Before the Save reply lands, polling must not dispatch the apply.
        poll_pending_save_for_switch(&mut pending_save, &tx, &mut pending_applies);
        assert!(pending_save.is_some(), "still waiting on the Save reply");
        assert!(pending_applies.is_empty());
        assert!(rx.try_recv().is_err(), "no apply before Save succeeds");

        // Save succeeds: the clean retry is dispatched now.
        save_cmd
            .reply
            .send(Ok(serde_json::json!({ "ok": true })))
            .unwrap();
        poll_pending_save_for_switch(&mut pending_save, &tx, &mut pending_applies);
        assert!(pending_save.is_none());
        assert_eq!(
            pending_applies.len(),
            1,
            "clean retry must keep its reply for the HUD path"
        );
        let apply_cmd = rx.try_recv().expect("Save success must dispatch the apply");
        match apply_cmd.payload {
            CommandPayload::ProfileApply {
                name,
                discard_dirty,
            } => {
                assert_eq!(name, "Coding");
                assert!(
                    !discard_dirty,
                    "Save retry must be clean (discard_dirty=false)"
                );
            }
            other => panic!("unexpected payload: {other:?}"),
        }
        // The apply reply channel is the one parked in pending_applies.
        apply_cmd
            .reply
            .send(Ok(serde_json::json!({ "ok": true })))
            .unwrap();
        assert!(matches!(pending_applies[0].1.try_recv(), Ok(Ok(_))));
    }

    /// Tray Save path failure: a failed Save reply aborts the switch — no
    /// apply is dispatched and nothing is queued.
    #[test]
    fn d2_save_failure_dispatches_no_apply() {
        let (tx, rx) = mpsc::channel::<Command>();
        let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
        let mut pending = handle_tray_apply_reply(Err(ApiError::DirtyState), "Coding", &to_ui);
        assert!(answer_confirm(&mut ui_rx, crate::host::DirtyOutcome::Save));
        let mut pending_applies = Vec::new();
        let mut pending_save = None;
        poll_pending_confirm(&mut pending, &tx, &mut pending_applies, &mut pending_save);
        let save_cmd = rx.try_recv().expect("Save answer must dispatch Save");
        assert!(matches!(save_cmd.payload, CommandPayload::Save));
        save_cmd
            .reply
            .send(Err(ApiError::Internal("boom".into())))
            .unwrap();
        poll_pending_save_for_switch(&mut pending_save, &tx, &mut pending_applies);
        assert!(
            pending_save.is_none(),
            "failed Save must clear the parked state"
        );
        assert!(
            pending_applies.is_empty(),
            "failed Save must not queue an apply"
        );
        assert!(
            rx.try_recv().is_err(),
            "failed Save must not dispatch an apply"
        );
    }

    #[test]
    fn d2_non_dirty_error_does_not_open_dialog() {
        let (_tx, rx) = mpsc::channel::<Command>();
        let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
        let pending =
            handle_tray_apply_reply(Err(ApiError::NotFound("profile".into())), "Coding", &to_ui);
        assert!(pending.is_none());
        assert!(
            ui_rx.try_recv().is_err(),
            "only DirtyState opens the dialog"
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn d2_success_does_not_open_dialog() {
        let (_tx, rx) = mpsc::channel::<Command>();
        let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
        let pending =
            handle_tray_apply_reply(Ok(serde_json::json!({ "ok": true })), "Coding", &to_ui);
        assert!(pending.is_none());
        assert!(ui_rx.try_recv().is_err());
        assert!(rx.try_recv().is_err());
    }

    /* ------------------------- exit confirmation ------------------------ */

    fn test_shutdown() -> ShutdownHandle {
        ShutdownHandle::new(
            Arc::new(NativeQueue::new()),
            SharedEvent::new_test(),
            Arc::new(std::sync::OnceLock::new()),
            tokio::sync::watch::Sender::new(false),
        )
    }

    type ProbeTx = oneshot::Sender<Result<Value, ApiError>>;
    type ProbeRx = Option<oneshot::Receiver<Result<Value, ApiError>>>;

    /// Start an exit probe the way the Action::Exit arm does.
    fn start_exit_probe() -> (ProbeTx, ProbeRx) {
        let (tx, rx) = oneshot::channel();
        (tx, Some(rx))
    }

    /// Answer the pending exit dirty-confirm the way the GPUI dialog would.
    fn answer_exit_confirm(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
        proceed: bool,
    ) -> bool {
        match rx.try_recv() {
            Ok(UiEvent::DirtyConfirm {
                intent: DirtyIntent::Exit,
                reply,
                ..
            }) => {
                let _ = reply.send(if proceed {
                    crate::host::DirtyOutcome::Discard
                } else {
                    crate::host::DirtyOutcome::Cancel
                });
                true
            }
            _ => false,
        }
    }

    fn assert_exit_command_sent(rx: &mpsc::Receiver<Command>) {
        let cmd = rx.try_recv().expect("exit must be forwarded to the worker");
        assert!(
            matches!(cmd.payload, CommandPayload::Action(Action::Exit)),
            "expected Action::Exit, got {:?}",
            cmd.payload
        );
    }

    /// Task 1.6: even a clean worker probe must route through the GUI
    /// decider (it alone can see unapplied form edits) — no exit command
    /// may be sent before the GUI answers.
    #[test]
    fn clean_exit_probe_waits_for_gui_answer_before_exit() {
        let (tx, rx) = mpsc::channel::<Command>();
        let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
        let shutdown = test_shutdown();
        let (probe_tx, mut probe) = start_exit_probe();
        let mut pending = None;
        probe_tx
            .send(Ok(serde_json::json!({ "dirty": false })))
            .unwrap();
        poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
        assert!(probe.is_none() && pending.is_some());
        assert!(
            rx.try_recv().is_err(),
            "no exit command before the GUI answers"
        );
        match ui_rx.try_recv() {
            Ok(UiEvent::DirtyConfirm {
                intent: DirtyIntent::Exit,
                worker_dirty: false,
                reply,
                ..
            }) => {
                reply.send(crate::host::DirtyOutcome::Discard).unwrap();
            }
            _ => panic!("expected clean exit confirm request"),
        }
        poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
        assert!(pending.is_none());
        assert_exit_command_sent(&rx);
    }

    #[test]
    fn dirty_exit_proceed_sends_exit_after_confirm() {
        let (tx, rx) = mpsc::channel::<Command>();
        let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
        let shutdown = test_shutdown();
        let (probe_tx, mut probe) = start_exit_probe();
        let mut pending = None;
        probe_tx
            .send(Ok(serde_json::json!({ "dirty": true })))
            .unwrap();
        poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
        assert!(pending.is_some(), "dirty exit must wait for confirmation");
        assert!(rx.try_recv().is_err(), "no exit before the answer");
        // `true` = proceed (GUI saved the draft, or user discarded it).
        match ui_rx.try_recv() {
            Ok(UiEvent::DirtyConfirm {
                intent: DirtyIntent::Exit,
                worker_dirty: true,
                reply,
                ..
            }) => {
                reply.send(crate::host::DirtyOutcome::Discard).unwrap();
            }
            _ => panic!("expected dirty exit confirm request"),
        }
        poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
        assert!(pending.is_none());
        assert_exit_command_sent(&rx);
    }

    #[test]
    fn dirty_exit_cancel_aborts_without_command() {
        // Covers both explicit Cancel and the GUI Save&Exit failure path:
        // both answer `false`, and the app must stay alive untouched.
        let (tx, rx) = mpsc::channel::<Command>();
        let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
        let shutdown = test_shutdown();
        let (probe_tx, mut probe) = start_exit_probe();
        let mut pending = None;
        probe_tx
            .send(Ok(serde_json::json!({ "dirty": true })))
            .unwrap();
        poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
        assert!(answer_exit_confirm(&mut ui_rx, false));
        poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
        assert!(pending.is_none());
        assert!(rx.try_recv().is_err(), "cancel must not send exit");
        assert!(!shutdown.is_shutting_down());
    }

    #[test]
    fn exit_probe_error_aborts_without_command() {
        let (tx, rx) = mpsc::channel::<Command>();
        let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
        let shutdown = test_shutdown();
        let (probe_tx, mut probe) = start_exit_probe();
        let mut pending = None;
        probe_tx
            .send(Err(ApiError::Internal("boom".into())))
            .unwrap();
        poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
        assert!(probe.is_none() && pending.is_none());
        assert!(rx.try_recv().is_err(), "an errored probe must not exit");
        assert!(ui_rx.try_recv().is_err());
        assert!(!shutdown.is_shutting_down());
    }

    #[test]
    fn exit_probe_closed_channel_triggers_shutdown() {
        let (tx, rx) = mpsc::channel::<Command>();
        let (to_ui, _ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
        let shutdown = test_shutdown();
        let (probe_tx, mut probe) = start_exit_probe();
        let mut pending = None;
        drop(probe_tx); // worker gone without replying
        poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
        assert!(probe.is_none());
        assert!(
            shutdown.is_shutting_down(),
            "a dead worker must not strand tray Exit"
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn exit_probe_bridge_gone_treated_as_cancel() {
        let (tx, rx) = mpsc::channel::<Command>();
        let (to_ui, ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
        drop(ui_rx); // bridge receiver gone: the confirm send will fail
        let shutdown = test_shutdown();
        let (probe_tx, mut probe) = start_exit_probe();
        let mut pending = None;
        probe_tx
            .send(Ok(serde_json::json!({ "dirty": true })))
            .unwrap();
        poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
        assert!(probe.is_none() && pending.is_none());
        assert!(rx.try_recv().is_err(), "bridge gone must not exit");
        assert!(!shutdown.is_shutting_down());
    }

    /* ---------------------------- shutdown ----------------------------- */

    #[test]
    fn shutdown_trigger_is_idempotent_and_stops_producers() {
        let queue = Arc::new(NativeQueue::new());
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let shutdown = ShutdownHandle::new(
            queue.clone(),
            SharedEvent::new_test(),
            Arc::new(OnceLock::new()),
            stop_tx,
        );
        assert!(!shutdown.is_shutting_down());
        shutdown.trigger();
        shutdown.trigger(); // second call must be a no-op
        assert!(shutdown.is_shutting_down());
        assert!(!queue.accepting(), "no producer may post after shutdown");
        assert!(
            *stop_rx.borrow_and_update(),
            "the UI event stream must be closed"
        );
    }

    #[test]
    fn shutdown_event_is_signaled_even_without_hwnd() {
        use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

        // SAFETY: CreateEventW takes no caller pointers; manual-reset, initially
        // non-signaled, unnamed. Returns a valid handle or an error.
        let event = unsafe { CreateEventW(None, true, false, None) }.expect("CreateEventW failed");
        let queue = Arc::new(NativeQueue::new());
        let (stop_tx, _) = watch::channel(false);
        // Publish an invalid HWND so PostMessageW(WM_STOP) is attempted and
        // fails; the guaranteed SetEvent path must still latch (§3.6 step 4a).
        let hwnd_slot = Arc::new(OnceLock::new());
        let _ = hwnd_slot.set(HwndSend(std::ptr::dangling_mut::<c_void>()));
        let shutdown = ShutdownHandle::new(queue.clone(), SharedEvent(event), hwnd_slot, stop_tx);
        shutdown.trigger();
        // SAFETY: `event` is a valid open handle; a zero timeout only queries
        // its current state without blocking.
        let wait = unsafe { WaitForSingleObject(event, 0) };
        assert_eq!(wait, WAIT_OBJECT_0, "SetEvent must latch without an HWND");
        // SAFETY: close exactly once, after the wait and with no other users.
        unsafe { CloseHandle(event).expect("CloseHandle failed") };
    }
}
