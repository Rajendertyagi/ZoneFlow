//! Native main-thread lifecycle (architecture §3.4 / §3.6 / §3.7).
//!
//! The main thread (`zoneflow-native`) owns **all** Win32 windows: the hidden
//! message-only wake-up window, the layered drag overlay, the profile HUD, the
//! Snap Assist picker, the tray icon, and the global hotkey manager. It runs a
//! single `MsgWaitForMultipleObjectsEx` loop with a variable timeout (150 ms
//! idle gesture detection → 16 ms active drag tracking) and a manual-reset
//! shutdown event as handle 0.
//!
//! ## Submodule & thread-ownership map
//! - [`queue`]: `NativeQueue` (`Mutex<QueueInner>`, multi-producer / native-consumer),
//!   `WND_QUEUE` (`OnceLock`, set once in `NativeLoop::new()` before `CreateWindowExW`),
//!   `NativeNotifier`, `ShutdownHandle`.
//! - [`hooks`]: `WIN_EVENT_PENDING` + `WIN_EVENT_GUARD` (`thread_local!`, native thread),
//!   `win_event_proc`, Auto-Snap (F7) & drag-start unsnap restore (F4).
//! - [`gesture`]: `GestureState` (native loop stack), `THRESHOLD` & `RESIZE_CURSORS`
//!   (`OnceLock`, read-only after first poll), drag transparency.
//! - [`overlay`]: `overlay_wndproc`, DIB software renderer, flash timer (native thread).
//! - [`hud`]: `hud_wndproc`, profile-switch HUD (native thread).
//! - [`snap_assist`]: `ASSIST_STATE` + `ASSIST_PENDING_CLICK` (`thread_local!`),
//!   `ASSIST_CLASS_ONCE` (`Once`), `assist_wndproc` (native thread).
//! - `mod.rs`: `PENDING` (`thread_local!`), `wndproc`, `NativeLoop` lifecycle
//!   (`new`, `run`, `apply_pending`, `finish`, `Drop`), tray confirm & exit probes.

mod gesture;
mod hooks;
mod hud;
mod overlay;
mod queue;
mod snap_assist;
#[cfg(test)]
mod tests;

use gesture::{
    cursor_pos, drag_threshold, escape_down, gesture_inputs, gesture_step, is_resize_cursor,
    next_span_anchor, span_union_for, DragTransparency, GestureState, GestureStep, VK_LBUTTON,
};
pub use gesture::{DragSnapOptions, GestureInputs};
use hooks::{apply_auto_snap_result, DockEventProducer, ShowDebounce};
#[cfg(feature = "bench-counters")]
pub use hooks::{
    bench_clear_pending_geometry, bench_clear_pending_lifecycle, bench_drain_location_burst,
    bench_invoke_win_event_hide, bench_invoke_win_event_locationchange,
    bench_location_events_received, bench_reset_hook_counters, bench_set_tracked_hwnds,
    bench_worker_commands_dispatched,
};
use hud::{hud_wndproc, HUD_CLASS};
pub use overlay::OverlayZone;
use overlay::{
    blit_rect, loop_timeout_ms, overlay_wndproc, overlay_zone_at, parse_tint, truncate_label,
    OVERLAY_CLASS,
};
pub use queue::{
    DockNativeSyncSnapshot, DockProducerAcks, HwndSend, NativeMessage, NativeNotifier, NativeQueue,
    SharedEvent, ShutdownHandle,
};
use queue::{NativeMutationGuard, WND_QUEUE};
use snap_assist::assist_hide;
pub use snap_assist::AssistCandidate;

use crate::core::config::AppConfig;
use crate::core::contracts::commands::{ApiError, Command, CommandPayload, TrayMenuState};
use crate::core::engine_core::Rect;
use crate::platform::host::{DirtyIntent, UiEvent, View};
use crate::platform::system::{Action, HotkeyFailures, System};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tokio::sync::{mpsc as tokio_mpsc, oneshot};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Gdi::{HBITMAP, HDC, HGDIOBJ};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::UI::Accessibility::HWINEVENTHOOK;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, KillTimer,
    MsgWaitForMultipleObjectsEx, PeekMessageW, PostQuitMessage, RegisterClassW, SetTimer,
    TranslateMessage, HWND_MESSAGE, MSG, MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_DESTROY, WM_QUIT, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const CLASS: PCWSTR = w!("ZoneFlow.MsgHost.7f3a9b7c");
pub(super) const WM_WAKE: u32 = WM_APP + 1;
pub(super) const WM_STOP: u32 = WM_APP + 2;
const TIMER_SAFETY_DRAIN: usize = 1;
pub(super) const IDLE_MS: u32 = 150;
pub(super) const ACTIVE_MS: u32 = 16;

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
) -> Option<(
    String,
    oneshot::Receiver<crate::platform::host::DirtyOutcome>,
)> {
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
    pending: &mut Option<(
        String,
        oneshot::Receiver<crate::platform::host::DirtyOutcome>,
    )>,
    cmd_tx: &mpsc::Sender<Command>,
    pending_applies: &mut Vec<(String, oneshot::Receiver<Result<Value, ApiError>>)>,
    pending_save_for_switch: &mut Option<(String, oneshot::Receiver<Result<Value, ApiError>>)>,
) {
    let state = match pending.as_mut() {
        None => return,
        Some((_, rx)) => rx.try_recv(),
    };
    match state {
        Ok(crate::platform::host::DirtyOutcome::Save) => {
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
        Ok(crate::platform::host::DirtyOutcome::Discard) => {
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
        Ok(crate::platform::host::DirtyOutcome::Cancel) => {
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
    Confirm(oneshot::Receiver<crate::platform::host::DirtyOutcome>),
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
    pending: &mut Option<oneshot::Receiver<crate::platform::host::DirtyOutcome>>,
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
            Ok(
                crate::platform::host::DirtyOutcome::Save
                | crate::platform::host::DirtyOutcome::Discard,
            ) => {
                pending.take();
                send_exit_command(cmd_tx, shutdown);
            }
            Ok(crate::platform::host::DirtyOutcome::Cancel) => {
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

fn drain_into_pending() {
    let queue = WND_QUEUE.with(|cell| cell.borrow().clone());
    if let Some(queue) = queue {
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
    /// Dock-gated `EVENT_SYSTEM_MOVESIZEEND` hook; null when `hooks_needed == false`.
    dock_movesize_end_hook: HWINEVENTHOOK,
    /// Dock-gated `EVENT_SYSTEM_MINIMIZESTART..MINIMIZEEND` hook; null when `hooks_needed == false`.
    dock_minimize_hook: HWINEVENTHOOK,
    /// Dock-gated `EVENT_OBJECT_DESTROY` hook; null when `hooks_needed == false`.
    dock_destroy_hook: HWINEVENTHOOK,
    /// Dock-gated `EVENT_OBJECT_HIDE` hook (pre-filtered to tracked HWNDs); null when `hooks_needed == false`.
    dock_hide_hook: HWINEVENTHOOK,
    /// Dock-gated `EVENT_OBJECT_LOCATIONCHANGE` hook; null when `hooks_needed == false`.
    dock_location_hook: HWINEVENTHOOK,
    /// True while `self.overlay` is registered with `WTSRegisterSessionNotification`
    /// so `WTSUnRegisterSessionNotification` executes strictly once before destroy.
    wts_registered: bool,
    /// Fixed-credit (hard `<= 4` commands in `cmd_tx`) dock event producer.
    dock_producer: DockEventProducer,
    /// F7 SHOW settle-debounce (first-seen per hwnd).
    show_debounce: ShowDebounce,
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
    /// Shared native queue handle; its independent `RwLock<HashSet<isize>>`
    /// holds the authoritative dock-protected HWND set synced synchronously
    /// before any dock window mutation.
    queue: Arc<NativeQueue>,
    /// Feature A: deadline until which the zones stay flashed after a
    /// profile switch; `None` when no flash is showing.
    flash_until: Option<Instant>,
    /// Feature B: saved state + per-HWND native mutation guard of the window
    /// made transparent for the current drag; `None` when transparency is not
    /// applied. The guard stays alive until `restore_drag_transparency`
    /// completes cleanup.
    drag_transparency: Option<(DragTransparency, NativeMutationGuard)>,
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
        // Verify effective Per-Monitor V2 DPI awareness on the native thread and
        // publish it into `NativeQueue` so worker-side mixed-DPI gating sees it.
        let native_dpi = crate::platform::win32::verify_thread_per_monitor_v2_awareness();
        queue.record_native_dpi_status(native_dpi);
        if !native_dpi.is_verified() {
            tracing::warn!(
                "zoneflow-native thread Per-Monitor V2 DPI awareness could not be verified"
            );
        }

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
        WND_QUEUE.with(|cell| {
            *cell.borrow_mut() = Some(queue.clone());
        });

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

        let work = crate::platform::win32::work_area();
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

        // Register WTS session lock/unlock notifications on the top-level overlay
        // window (HWND_MESSAGE windows do not receive WM_WTSSESSION_CHANGE).
        // SAFETY: `overlay` is a valid top-level window created above on this thread.
        let wts_registered =
            match unsafe { WTSRegisterSessionNotification(overlay, NOTIFY_FOR_THIS_SESSION) } {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "WTSRegisterSessionNotification failed; session lock notifications degraded"
                    );
                    false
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
                // Partial init: unregister WTS once and destroy the windows already
                // created so a failed startup never leaks handles.
                // SAFETY: both handles are valid windows created above on this
                // thread; kill the safety timer and unregister WTS before destroy.
                unsafe {
                    let _ = KillTimer(Some(hidden), TIMER_SAFETY_DRAIN);
                    if wts_registered {
                        let _ = WTSUnRegisterSessionNotification(overlay);
                    }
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
            dock_enabled: cfg.dock.enabled,
            dock_slots: cfg
                .dock
                .slots
                .iter()
                .map(|s| crate::core::contracts::commands::TrayDockSlotState {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    side: format!("{:?}", s.side),
                    enabled: s.enabled,
                    status_label: if cfg.dock.enabled && s.enabled {
                        "Watching".into()
                    } else {
                        "Disabled".into()
                    },
                    active: false,
                })
                .collect(),
        });
        notifier.set_toggle_label(true);
        // Startup overlay zones include labels from the selected profile so the
        // very first drag already shows index badges and short zone names.
        let initial_zones: Vec<OverlayZone> = {
            let area = crate::platform::win32::work_area();
            let profile = cfg.active();
            crate::core::engine_core::compute_zones(profile, area)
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
            dock_movesize_end_hook: HWINEVENTHOOK(std::ptr::null_mut()),
            dock_minimize_hook: HWINEVENTHOOK(std::ptr::null_mut()),
            dock_destroy_hook: HWINEVENTHOOK(std::ptr::null_mut()),
            dock_hide_hook: HWINEVENTHOOK(std::ptr::null_mut()),
            dock_location_hook: HWINEVENTHOOK(std::ptr::null_mut()),
            wts_registered,
            dock_producer: DockEventProducer::default(),
            show_debounce: ShowDebounce::default(),
            attempted: HashMap::new(),
            snapped: HashSet::new(),
            unsnap_mirror: HashMap::new(),
            applied_zones: Vec::new(),
            queue,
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
        if !this.wts_registered {
            this.dock_producer.record_lifecycle(
                crate::core::contracts::commands::DockLifecycleEvent::WtsRegistrationDegraded,
            );
        }
        Ok(this)
    }

    /// Publish the hidden HWND to producers (startup step 4 gate).
    pub fn publish_hwnd(&self, slot: &Arc<OnceLock<HwndSend>>) {
        let _ = slot.set(HwndSend(self.hidden.0));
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
        let mut pending_confirm: Option<(
            String,
            oneshot::Receiver<crate::platform::host::DirtyOutcome>,
        )> = None;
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
        let mut pending_exit: Option<oneshot::Receiver<crate::platform::host::DirtyOutcome>> = None;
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
                    dock_enabled,
                    dock_slots,
                } => {
                    // Mirror the authoritative enabled flag so gesture
                    // detection can suppress the overlay while disabled (D4).
                    self.enabled = enabled;
                    self.system.rebuild_profiles(&TrayMenuState {
                        applied,
                        selected,
                        profiles,
                        enabled,
                        dock_enabled,
                        dock_slots,
                    });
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
                    dock_enabled,
                    dock_slots,
                } => {
                    // Mirror the authoritative enabled flag so gesture
                    // detection can suppress the overlay while disabled (D4).
                    self.enabled = enabled;
                    self.system.rebuild_profiles(&TrayMenuState {
                        applied,
                        selected,
                        profiles,
                        enabled,
                        dock_enabled,
                        dock_slots,
                    });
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

        // Unregister WTS session notifications strictly once BEFORE destroying
        // `self.overlay` (idempotent — the Drop backstop becomes a no-op).
        self.unregister_wts_once();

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

        // Clear thread-local queue reference after the hidden window is destroyed.
        WND_QUEUE.with(|cell| {
            *cell.borrow_mut() = None;
        });

        // Unregistering classes at process exit is optional; skip it to avoid
        // racing any other in-process instance.
    }

    /// Unregister `WTSRegisterSessionNotification` strictly once before `self.overlay`
    /// is destroyed (shared by `finish()` and the `Drop` backstop).
    fn unregister_wts_once(&mut self) {
        if self.wts_registered {
            self.wts_registered = false;
            if !self.overlay.is_invalid() {
                // SAFETY: `self.overlay` was registered on this thread and has not
                // been destroyed yet.
                if let Err(e) = unsafe { WTSUnRegisterSessionNotification(self.overlay) } {
                    tracing::debug!(error = %e, "WTSUnRegisterSessionNotification failed");
                }
            }
        }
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
        // Backstop for finish(): unregister WTS strictly once before any window drop.
        self.unregister_wts_once();
        // Backstop for finish(): restore is a no-op once taken.
        self.restore_drag_transparency();
        // Backstop for finish(): release is a no-op once handles are invalid.
        self.release_overlay_dib();
    }
}
