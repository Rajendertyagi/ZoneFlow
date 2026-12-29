//! Drag-snap gesture state machine, input polling, and drag transparency (Layer 2).
//!
//! ## Thread ownership
//! - `GestureState` lives on the `zoneflow-native` stack inside `NativeLoop::run()`.
//! - `THRESHOLD` (`OnceLock<i32>`) and `RESIZE_CURSORS` (`OnceLock<Vec<usize>>`) are
//!   initialized once on first poll on `zoneflow-native` and are read-only thereafter.

use super::{overlay_zone_at, NativeLoop};
use crate::core::contracts::commands::{Command, CommandPayload};
use crate::core::contracts::dto::RectDto;
use crate::core::engine_core::Rect;
use std::sync::{mpsc, OnceLock};
use tokio::sync::oneshot;
use windows::Win32::Foundation::{COLORREF, HWND, POINT};
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorInfo, GetCursorPos, GetLayeredWindowAttributes, GetSystemMetrics, GetWindowLongPtrW,
    IsWindow, LoadCursorW, SetLayeredWindowAttributes, SetWindowLongPtrW, CURSORINFO, GWL_EXSTYLE,
    HCURSOR, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, LAYERED_WINDOW_ATTRIBUTES_FLAGS,
    LWA_ALPHA, SM_CXDRAG, SM_CYDRAG, WS_EX_LAYERED,
};

/// Alpha applied to the dragged window while transparency is on.
pub(super) const DRAG_TRANSPARENT_ALPHA: u8 = 160;
pub(super) const VK_CONTROL: i32 = 0x11;
pub(super) const VK_SHIFT: i32 = 0x10;
pub(super) const VK_MENU: i32 = 0x12;
pub(super) const VK_LBUTTON: i32 = 0x01;
pub(super) const VK_RBUTTON: i32 = 0x02;
pub(super) const VK_MBUTTON: i32 = 0x04;
pub(super) const VK_ESCAPE: i32 = 0x1B;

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
    pub fn from_settings(settings: &crate::core::config::Settings) -> Self {
        let modifier_vk = match settings.drag_snap_modifier {
            crate::core::config::DragSnapModifier::Ctrl => VK_CONTROL,
            crate::core::config::DragSnapModifier::Shift => VK_SHIFT,
            crate::core::config::DragSnapModifier::Alt => VK_MENU,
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
pub(super) struct DragTransparency {
    pub(super) hwnd: isize,
    pub(super) was_layered: bool,
    pub(super) prev_colorkey: u32,
    pub(super) prev_alpha: u8,
    pub(super) prev_flags: u32,
}

/// Pure: whether the dragged window may be made transparent.
pub(super) fn should_make_transparent(
    enabled: bool,
    is_own: bool,
    elevation_blocked: bool,
) -> bool {
    enabled && !is_own && !elevation_blocked
}

/// Pure: exstyle with `WS_EX_LAYERED` set (apply step).
pub(super) fn transparency_apply_exstyle(prev_exstyle: isize) -> isize {
    prev_exstyle | (WS_EX_LAYERED.0 as isize)
}

/// Pure: exstyle with `WS_EX_LAYERED` cleared (restore step for a window
/// that was not layered before the drag).
pub(super) fn transparency_clear_exstyle(current_exstyle: isize) -> isize {
    current_exstyle & !(WS_EX_LAYERED.0 as isize)
}

/// Pure restore decision for a saved [`DragTransparency`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TransparencyRestore {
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

pub(super) fn transparency_restore(state: &DragTransparency) -> TransparencyRestore {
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
pub(super) fn secondary_vk(modifier_vk: i32) -> i32 {
    match modifier_vk {
        VK_CONTROL => VK_SHIFT,
        _ => VK_CONTROL,
    }
}

impl NativeLoop {
    /// Refresh the drag-snap trigger options from a Settings change (F1) so
    /// the next drag uses the new modifier/toggles without a restart. Also
    /// gates the MOVESIZESTART hook (F4 drag-start restore) on
    /// `restore_unsnap_size`, independently of the auto-snap toggle
    /// (audit Pass 3 fix 1: the two hooks have separate lifecycles).
    pub fn set_drag_snap_options(&mut self, opts: DragSnapOptions) {
        self.drag_snap = opts;
        self.set_movesize_hook(opts.restore_unsnap_size);
    }

    /// Feature B: make the window under the cursor translucent for the
    /// drag that just Began. Skips our own windows and elevation-blocked
    /// windows; any Win32 failure is logged and leaves the drag normal.
    pub(super) fn begin_drag_transparency(&mut self) {
        if self.drag_transparency.is_some() {
            return;
        }
        let (x, y) = cursor_pos();
        let Some(hwnd) = crate::platform::win32::window_at(x, y) else {
            return;
        };
        if self.queue.is_dock_protected(hwnd.0 as isize) {
            return;
        }
        let window_pid = crate::platform::win32::window_pid(hwnd);
        let own = is_own_pid(window_pid, std::process::id());
        let blocked = crate::platform::win32::elevation_blocks(hwnd);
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
        // Atomically verify `hwnd` is unprotected and register a per-HWND
        // native mutation guard under a short lock, then release the lock
        // BEFORE any Win32 call runs. The guard stays alive until
        // `restore_drag_transparency` completes cleanup so a dock claim on
        // this HWND cannot interleave with transparency begin→end, without
        // blocking unrelated worker commands or claims.
        let Some(guard) = self.queue.try_begin_native_mutation(hwnd.0 as isize) else {
            return;
        };
        // SAFETY: `hwnd` came from `window_at` (WindowFromPoint +
        // GetAncestor) on this thread and is null-checked there; every
        // call below takes it by value and reads no caller memory beyond
        // the out-params declared here. `IsWindow` guards reuse.
        let applied = unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                None
            } else {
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
                windows::Win32::Foundation::SetLastError(windows::Win32::Foundation::WIN32_ERROR(
                    0,
                ));
                let prev = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_exstyle);
                if prev == 0 && windows::Win32::Foundation::GetLastError().0 != 0 {
                    tracing::warn!(
                        hwnd = hwnd.0 as isize,
                        "SetWindowLongPtr(WS_EX_LAYERED) failed; drag proceeds opaque"
                    );
                    None
                } else if let Err(e) =
                    SetLayeredWindowAttributes(hwnd, COLORREF(0), DRAG_TRANSPARENT_ALPHA, LWA_ALPHA)
                {
                    tracing::warn!(error = %e, hwnd = hwnd.0 as isize, "SetLayeredWindowAttributes failed; rolling back exstyle");
                    if !was_layered {
                        let cleared = transparency_clear_exstyle(new_exstyle);
                        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, cleared);
                    }
                    None
                } else {
                    Some(DragTransparency {
                        hwnd: hwnd.0 as isize,
                        was_layered,
                        prev_colorkey,
                        prev_alpha,
                        prev_flags,
                    })
                }
            }
        };
        if let Some(state) = applied {
            tracing::debug!(
                hwnd = state.hwnd,
                was_layered = state.was_layered,
                prev_alpha = state.prev_alpha,
                "drag window made transparent"
            );
            self.drag_transparency = Some((state, guard));
        }
    }

    /// Feature B: restore the dragged window's layered state. Guarded by
    /// `IsWindow`; failures are logged, never panicked on.
    pub(super) fn restore_drag_transparency(&mut self) {
        let Some((state, _guard)) = self.drag_transparency.take() else {
            return;
        };
        let hwnd = HWND(state.hwnd as *mut _);
        // SAFETY: `state.hwnd` was a live window when saved; `IsWindow`
        // re-validates it before any other call touches it. `_guard` stays
        // alive until cleanup completes so no dock claim can interleave.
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

    pub(super) fn zone_rect(&self, id: i32) -> Option<Rect> {
        self.zones.iter().find(|z| z.id == id).map(|z| z.rect)
    }

    pub(super) fn clear_span(&mut self) {
        self.span_anchor = None;
        self.span_union = None;
    }

    pub(super) fn on_drag_release(&self, cmd_tx: &mpsc::Sender<Command>) {
        let (x, y) = cursor_pos();
        let hover = overlay_zone_at(&self.zones, x, y);
        // `window_at` wraps its own Win32 calls with documented SAFETY notes;
        // the overlay is click-through so the underlying app is returned.
        let hwnd = crate::platform::win32::window_at(x, y).map(|h| h.0 as isize);
        let Some(hwnd) = hwnd else {
            return;
        };
        if self.queue.is_dock_protected(hwnd) {
            return;
        }
        // B1: never snap/restore ZoneFlow's own window — a drag ending
        // over our own editor/tray-host window is not a drop target.
        // Covers MoveWindow, MoveWindowUnion and RestoreUnsnap alike.
        let window_pid =
            crate::platform::win32::window_pid(windows::Win32::Foundation::HWND(hwnd as *mut _));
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
pub(super) struct GestureState {
    pub(super) active: bool,
    pub(super) cancelled_until_release: bool,
    pub(super) right_toggle: bool,
    pub(super) prev_right_down: bool,
    /// B1: cursor position recorded on the LMB-down edge. A gesture may
    /// only Begin once the cursor has moved beyond the drag threshold
    /// from this point, so a plain click (always-snap mode included)
    /// never becomes a drag. Cleared on LMB release.
    pub(super) down_pos: Option<(i32, i32)>,
    /// F6 span latch: toggled by a middle-click edge while LMB is held;
    /// reset when LMB is released.
    pub(super) span_latch: bool,
    pub(super) prev_middle_down: bool,
    /// F6 span mode for the current poll: secondary modifier held OR the
    /// span latch is on.
    pub(super) span_active: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum GestureStep {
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
pub(super) fn gesture_step(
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
pub(super) fn drag_threshold() -> i32 {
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
pub(super) fn is_own_pid(window_pid: u32, own_pid: u32) -> bool {
    window_pid != 0 && window_pid == own_pid
}

/// Global modifier/right/left-button state (§3.7, F1). `GetAsyncKeyState`
/// reads physical key state at call time, is focus-independent, and tests
/// the 0x8000 high bit. The modifier VK comes from the live options, so a
/// Settings change takes effect on the next poll.
pub(super) fn gesture_inputs(opts: &DragSnapOptions) -> GestureInputs {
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
pub(super) fn is_resize_cursor() -> bool {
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
pub(super) fn next_span_anchor(
    current: Option<i32>,
    hover: Option<i32>,
    span_active: bool,
) -> Option<i32> {
    if !span_active {
        return None;
    }
    current.or(hover)
}

/// Span union rect for the current frame (F6): bounding box of anchor and
/// hovered zones; `None` (single-zone path) when either is missing.
pub(super) fn span_union_for(anchor: Option<Rect>, hover: Option<Rect>) -> Option<Rect> {
    match (anchor, hover) {
        (Some(a), Some(h)) => Some(crate::core::engine_core::zones_span_union(a, h)),
        _ => None,
    }
}

/// Escape key state (WP5). Focus-independent, like `gesture_inputs`.
pub(super) fn escape_down() -> bool {
    // SAFETY: GetAsyncKeyState takes an i32 virtual-key code by value, reads no
    // caller memory, and has no preconditions beyond a valid VK constant.
    unsafe { (GetAsyncKeyState(VK_ESCAPE) as u16 & 0x8000) != 0 }
}

pub(super) fn cursor_pos() -> (i32, i32) {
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
