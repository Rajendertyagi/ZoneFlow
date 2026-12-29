//! WinEvent hooks for Auto-Snap (F7) and drag-start unsnap restore (F4) (Layer 2).
//!
//! ## Thread ownership & reentrancy
//! - `WIN_EVENT_PENDING` and `WIN_EVENT_GUARD` (`thread_local!`): owned exclusively by
//!   `zoneflow-native`. `win_event_proc` is store-only (no Win32 calls, no locks) and
//!   guarded against reentrancy by `WIN_EVENT_GUARD`.
//! - `SetWinEventHook` / `UnhookWinEvent` run strictly on `zoneflow-native` inside
//!   `set_movesize_hook`, `set_auto_snap`, and `unhook_win_events` (also called from `Drop`).

use super::{is_resize_cursor, NativeLoop};
use crate::core::contracts::commands::{Command, CommandPayload};
use crate::core::contracts::dto::RectDto;
use crate::core::engine_core::Rect;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetWindow, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible, EVENT_OBJECT_SHOW, EVENT_SYSTEM_MOVESIZESTART, GWL_EXSTYLE,
    GWL_STYLE, GW_OWNER, OBJID_WINDOW, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WS_CHILD,
    WS_EX_TOOLWINDOW,
};

/* ===================== WinEvent hooks (F7/F4, Pass 3) ==================== */

/// Settle debounce for SHOW candidates (F7): Electron/UWP windows often
/// show before they are sized; ~400 ms lets the real size land before the
/// eligibility re-check at processing time.
pub(super) const SHOW_SETTLE: Duration = Duration::from_millis(400);
/// `attempted` entries older than this expire (dropped `AutoSnapResult`
/// recovery, F7).
pub(super) const ATTEMPTED_TTL: Duration = Duration::from_secs(30);
/// Hard bound for the callback pending store between tick drains; the
/// oldest half is dropped when full (event-storm hardening).
pub(super) const WIN_EVENT_PENDING_CAP: usize = 1024;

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
    /// Protected by docking (either a docked window or a Make-Room target).
    pub in_dock_protected: bool,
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
    if f.pid == f.own_pid
        || f.elevation_blocked
        || f.in_attempted
        || f.in_snapped
        || f.in_dock_protected
    {
        return false;
    }
    true
}

/// SHOW settle-debounce state (F7): first-seen `Instant` per hwnd; a hwnd
/// becomes ready once `settle` has elapsed since first sighting. Pure
/// (injected clock) so the state machine is unit-testable.
#[derive(Default)]
pub(super) struct ShowDebounce {
    first_seen: HashMap<isize, Instant>,
}

impl ShowDebounce {
    pub(super) fn observe(&mut self, hwnd: isize, at: Instant) {
        self.first_seen.entry(hwnd).or_insert(at);
    }

    /// Drain every hwnd whose settle window has elapsed at `now`.
    pub(super) fn ready(&mut self, now: Instant, settle: Duration) -> Vec<isize> {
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

    pub(super) fn is_empty(&self) -> bool {
        self.first_seen.is_empty()
    }
}

/// Apply one `AutoSnapResult` to the native attempted/snapped sets (F7):
/// `snapped=true` moves the hwnd attempted→snapped; `false` drops it from
/// `attempted` (eligible again on the next SHOW). Pure so the transition
/// matrix is unit-testable.
pub(super) fn apply_auto_snap_result(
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
pub(super) enum DragStartAction {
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
pub(super) fn drag_start_action(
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
    if crate::core::engine_core::window_matches_zone(current, zones)
        || crate::core::engine_core::window_matches_zone(current, applied_zones)
    {
        DragStartAction::Restore(rect)
    } else {
        DragStartAction::Stale
    }
}

/// Build a fresh unsnap mirror from one full-state `UnsnapMirror`
/// payload (F4 Pass 3). Pure: wholesale replacement is inherent — the
/// returned map contains exactly `entries`, nothing carried over.
pub(super) fn mirror_from_entries(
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
    in_dock_protected: bool,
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
        let cloaked = crate::platform::win32::is_cloaked(h);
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
            elevation_blocked: crate::platform::win32::elevation_blocks(h),
            in_attempted: attempted.contains_key(&hwnd),
            in_snapped: snapped.contains(&hwnd),
            in_dock_protected,
            min_window_px,
        }
    }
}

impl NativeLoop {
    /// Install/unhook ONLY the MOVESIZESTART hook (F4 drag-start restore),
    /// gated by `restore_unsnap_size`. Idempotent via handle null checks.
    pub(super) fn set_movesize_hook(&mut self, enabled: bool) {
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
    pub(super) fn set_auto_snap(&mut self, enabled: bool) {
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
    pub(super) fn unhook_win_events(&mut self) {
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
    pub(super) fn set_unsnap_mirror(
        &mut self,
        entries: Vec<(isize, RectDto)>,
        applied_zones: Vec<RectDto>,
    ) {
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
    pub(super) fn process_win_events(&mut self, cmd_tx: &mpsc::Sender<Command>) {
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
        let min_window_px = crate::core::config::loaded_settings().min_window_px;
        for hwnd in ready {
            let dock_protected = self.queue.is_dock_protected(hwnd);
            if self.attempted.contains_key(&hwnd) || self.snapped.contains(&hwnd) || dock_protected
            {
                continue;
            }
            let facts = gather_auto_snap_facts(
                hwnd,
                min_window_px,
                &self.attempted,
                &self.snapped,
                dock_protected,
            );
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
    pub(super) fn prune_auto_snap_sets(&mut self, now: Instant) {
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
        if self.queue.is_dock_protected(hwnd) || !self.unsnap_mirror.contains_key(&hwnd) {
            return;
        }
        // Current window frame rect for the snapped check. Zone rects are
        // visible-frame rects, so this must use DWM extended frame bounds
        // (via the engine helper), not `GetWindowRect`, whose invisible
        // resize borders would inflate the size past the 2px tolerance
        // and misclassify every snapped window as stale. A failed read
        // yields a zero rect, which matches no zone (→ Stale for a dead
        // window).
        let current = crate::platform::win32::window_frame_rect(HWND(hwnd as *mut _));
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
                // Atomically verify `hwnd` is unprotected and mark it busy under
                // a short lock, then release the lock BEFORE running the Win32
                // restore so unrelated worker claims never block.
                match self.queue.try_begin_native_mutation(hwnd) {
                    Some(_guard) => {
                        let restored = crate::platform::win32::restore_window_size_keep_top_left(
                            HWND(hwnd as *mut _),
                            rect,
                        );
                        tracing::info!(hwnd, restored, "drag-start unsnap restore");
                    }
                    None => {
                        tracing::info!(
                            hwnd,
                            "drag-start unsnap restore skipped: window became dock-protected"
                        );
                    }
                }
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
}

/// Whether `hwnd` still names a live window (F7 set pruning).
pub(super) fn window_alive(hwnd: isize) -> bool {
    // SAFETY: IsWindow takes the handle by value and reads no caller memory.
    unsafe { IsWindow(Some(HWND(hwnd as *mut _))).as_bool() }
}
