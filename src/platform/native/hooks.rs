//! WinEvent hooks for Auto-Snap (F7) and drag-start unsnap restore (F4) (Layer 2).
//!
//! ## Thread ownership & reentrancy
//! - `WIN_EVENT_PENDING` and `WIN_EVENT_GUARD` (`thread_local!`): owned exclusively by
//!   `zoneflow-native`. `win_event_proc` is store-only (no Win32 calls, no locks) and
//!   guarded against reentrancy by `WIN_EVENT_GUARD`.
//! - `SetWinEventHook` / `UnhookWinEvent` run strictly on `zoneflow-native` inside
//!   `set_movesize_hook`, `set_auto_snap`, and `unhook_win_events` (also called from `Drop`).

use super::queue::DockNativeSyncSnapshot;
use super::{is_resize_cursor, NativeLoop};
use crate::core::contracts::commands::{
    Command, CommandPayload, DockLifecycleEvent, DockReconcileReasons, TrackedRole,
};
use crate::core::contracts::dto::RectDto;
use crate::core::engine_core::Rect;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetWindow, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE,
    EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_SHOW, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZESTART, GWL_EXSTYLE,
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
/// Hard bound for the geometry callback pending store between tick drains.
pub(super) const WIN_EVENT_GEOMETRY_PENDING_CAP: usize = 512;
/// Hard bound for the lifecycle callback pending store between tick drains.
pub(super) const WIN_EVENT_LIFECYCLE_PENDING_CAP: usize = 512;
/// Local coalesced geometry map cap inside [`DockEventProducer`].
pub(crate) const DOCK_GEOMETRY_LOCAL_CAP: usize = 64;
/// Local lifecycle FIFO ring cap inside [`DockEventProducer`].
pub(crate) const DOCK_LIFECYCLE_LOCAL_CAP: usize = 512;
/// Max lifecycle events sent in a single `DockLifecycleBatch` command.
pub(crate) const DOCK_LIFECYCLE_BATCH_LIMIT: usize = 64;

#[cfg(feature = "bench-counters")]
mod bench_counters {
    use std::sync::atomic::{AtomicU64, Ordering};

    pub(super) static LOCATION_EVENTS_RECEIVED: AtomicU64 = AtomicU64::new(0);
    pub(super) static WORKER_COMMANDS_DISPATCHED: AtomicU64 = AtomicU64::new(0);

    pub fn location_events_received() -> u64 {
        LOCATION_EVENTS_RECEIVED.load(Ordering::Relaxed)
    }

    pub fn worker_commands_dispatched() -> u64 {
        WORKER_COMMANDS_DISPATCHED.load(Ordering::Relaxed)
    }

    pub fn reset() {
        LOCATION_EVENTS_RECEIVED.store(0, Ordering::Relaxed);
        WORKER_COMMANDS_DISPATCHED.store(0, Ordering::Relaxed);
    }
}

#[cfg(feature = "bench-counters")]
pub use bench_counters::{
    location_events_received as bench_location_events_received, reset as bench_reset_hook_counters,
    worker_commands_dispatched as bench_worker_commands_dispatched,
};

#[cfg(feature = "bench-counters")]
pub fn bench_set_tracked_hwnds(tracked: &HashMap<isize, u64>) {
    let with_roles: HashMap<isize, (u64, TrackedRole)> = tracked
        .iter()
        .map(|(&h, &ep)| (h, (ep, TrackedRole::Companion)))
        .collect();
    sync_thread_local_tracked_hwnds(&with_roles);
}

#[cfg(feature = "bench-counters")]
pub fn bench_clear_pending_geometry() {
    WIN_EVENT_GEOMETRY_PENDING.with(|p| p.borrow_mut().clear());
    WIN_EVENT_GEOMETRY_OVERFLOW.with(|ov| ov.set(false));
}

#[cfg(feature = "bench-counters")]
pub fn bench_clear_pending_lifecycle() {
    WIN_EVENT_LIFECYCLE_PENDING.with(|p| p.borrow_mut().clear());
    WIN_EVENT_LIFECYCLE_OVERFLOW.with(|ov| ov.set(false));
}

#[cfg(feature = "bench-counters")]
pub fn bench_invoke_win_event_locationchange(hwnd: isize) {
    unsafe {
        win_event_proc(
            HWINEVENTHOOK::default(),
            EVENT_OBJECT_LOCATIONCHANGE,
            HWND(hwnd as *mut std::ffi::c_void),
            OBJID_WINDOW.0,
            0,
            0,
            0,
        );
    }
}

#[cfg(feature = "bench-counters")]
pub fn bench_invoke_win_event_hide(hwnd: isize) {
    unsafe {
        win_event_proc(
            HWINEVENTHOOK::default(),
            EVENT_OBJECT_HIDE,
            HWND(hwnd as *mut std::ffi::c_void),
            OBJID_WINDOW.0,
            0,
            0,
            0,
        );
    }
}

#[cfg(feature = "bench-counters")]
pub fn bench_drain_location_burst(
    tracked: &HashMap<isize, u64>,
    hwnd: isize,
    count: usize,
) -> usize {
    let with_roles: HashMap<isize, (u64, TrackedRole)> = tracked
        .iter()
        .map(|(&h, &ep)| (h, (ep, TrackedRole::Companion)))
        .collect();
    sync_thread_local_tracked_hwnds(&with_roles);
    bench_clear_pending_geometry();
    let mut producer = DockEventProducer::default();
    producer.apply_sync(&DockNativeSyncSnapshot {
        state_gen: 1,
        hooks_needed: !with_roles.is_empty(),
        watching_show: false,
        tracked_hwnds: with_roles,
        ..DockNativeSyncSnapshot::default()
    });
    for _ in 0..count {
        bench_invoke_win_event_locationchange(hwnd);
    }
    if WIN_EVENT_GEOMETRY_OVERFLOW.with(|ov| ov.replace(false)) {
        producer.record_geometry_overflow();
    }
    let geo_events = WIN_EVENT_GEOMETRY_PENDING.with(|p| std::mem::take(&mut *p.borrow_mut()));
    for (h, ep) in geo_events {
        producer.record_geometry_with_epoch(h, ep);
    }
    let mut dispatched = 0usize;
    producer.flush(|_payload| {
        dispatched += 1;
        true
    });
    dispatched
}
thread_local! {
    /// Tracked dock HWNDs `(binding_epoch, TrackedRole)` mirrored on `zoneflow-native`
    /// so `win_event_proc` pre-filters `EVENT_OBJECT_LOCATIONCHANGE` and
    /// `EVENT_OBJECT_HIDE` with zero locks and zero Win32 calls.
    static DOCK_TRACKED_HWNDS: RefCell<HashMap<isize, (u64, TrackedRole)>> =
        RefCell::new(HashMap::new());
    /// Store-only bounded geometry buffer (`EVENT_OBJECT_LOCATIONCHANGE` only):
    /// stores `(hwnd, captured_binding_epoch)` at WinEvent capture time so a later
    /// `sync_dock_native_state()` can never re-stamp stale events with a newer epoch.
    static WIN_EVENT_GEOMETRY_PENDING: RefCell<Vec<(isize, u64)>> =
        const { RefCell::new(Vec::new()) };
    /// Store-only latch set when `WIN_EVENT_GEOMETRY_PENDING` overflows.
    static WIN_EVENT_GEOMETRY_OVERFLOW: Cell<bool> = const { Cell::new(false) };
    /// Store-only bounded lifecycle buffer (`SHOW`, `HIDE`, `DESTROY`, `MOVESIZE*`, `MINIMIZE*`):
    /// stores `(hwnd, event, at, captured_binding_epoch)` at capture time.
    static WIN_EVENT_LIFECYCLE_PENDING: RefCell<VecDeque<(isize, u32, Instant, u64)>> =
        const { RefCell::new(VecDeque::new()) };
    static WIN_EVENT_LIFECYCLE_OVERFLOW: Cell<bool> = const { Cell::new(false) };
    /// Store-only power/session transition queue populated by `overlay_wndproc`,
    /// isolated from `WIN_EVENT_LIFECYCLE_PENDING` so WinEvent bursts can never
    /// evict `WM_POWERBROADCAST` or `WM_WTSSESSION_CHANGE` notifications.
    static POWER_SESSION_PENDING: RefCell<VecDeque<DockLifecycleEvent>> =
        const { RefCell::new(VecDeque::new()) };
    /// Store-only latch set by `overlay_wndproc` on display/work-area/DPI changes.
    static WORK_AREA_CHANGED_PENDING: Cell<bool> = const { Cell::new(false) };
    /// Reentrancy guard: a nested callback invocation returns immediately.
    static WIN_EVENT_GUARD: Cell<bool> = const { Cell::new(false) };
}

/// Record a display/work-area/DPI change from `overlay_wndproc` (store-only, zero locks).
pub(super) fn mark_work_area_changed() {
    WORK_AREA_CHANGED_PENDING.with(|c| c.set(true));
}

fn take_work_area_changed() -> bool {
    WORK_AREA_CHANGED_PENDING.with(|c| c.replace(false))
}

/// Record a `WM_POWERBROADCAST` / `WM_WTSSESSION_CHANGE` transition from
/// `overlay_wndproc` (store-only, zero locks, isolated from WinEvent overflow).
pub(super) fn record_power_or_session_event(ev: DockLifecycleEvent) {
    POWER_SESSION_PENDING.with(|pending| {
        if let Ok(mut q) = pending.try_borrow_mut() {
            if q.back() == Some(&ev) {
                return;
            }
            if q.len() >= 64 {
                // Coalesce within the same power/session domain rather than blindly
                // dropping the oldest transition (so an opposite state never vanishes).
                let is_power = matches!(
                    ev,
                    DockLifecycleEvent::PowerSuspend
                        | DockLifecycleEvent::PowerResumeAutomatic
                        | DockLifecycleEvent::PowerResumeSuspend
                );
                let is_session = matches!(
                    ev,
                    DockLifecycleEvent::SessionLock
                        | DockLifecycleEvent::SessionUnlock
                        | DockLifecycleEvent::WtsRegistrationDegraded
                );
                if let Some(pos) = q.iter().position(|e| {
                    (is_power
                        && matches!(
                            e,
                            DockLifecycleEvent::PowerSuspend
                                | DockLifecycleEvent::PowerResumeAutomatic
                                | DockLifecycleEvent::PowerResumeSuspend
                        ))
                        || (is_session
                            && matches!(
                                e,
                                DockLifecycleEvent::SessionLock
                                    | DockLifecycleEvent::SessionUnlock
                                    | DockLifecycleEvent::WtsRegistrationDegraded
                            ))
                }) {
                    q.remove(pos);
                }
            }
            q.push_back(ev);
        }
    });
}

fn take_power_or_session_events() -> VecDeque<DockLifecycleEvent> {
    POWER_SESSION_PENDING.with(|pending| std::mem::take(&mut *pending.borrow_mut()))
}

pub(super) fn sync_thread_local_tracked_hwnds(tracked: &HashMap<isize, (u64, TrackedRole)>) {
    DOCK_TRACKED_HWNDS.with(|cell| {
        if let Ok(mut map) = cell.try_borrow_mut() {
            map.clear();
            map.extend(tracked.iter().map(|(&h, &meta)| (h, meta)));
        }
    });
}

/// WinEvent callback (F7/F4/Dock): store-only by construction — no Win32 calls,
/// no locks, no message pumping. Both `LOCATIONCHANGE` and `HIDE` are pre-filtered
/// against thread-local `DOCK_TRACKED_HWNDS` so untracked system tooltips/popups
/// never enter `WIN_EVENT_LIFECYCLE_PENDING`, and geometry storms can never evict
/// `DESTROY`/`SHOW`/`HIDE`/`MOVESIZE*`/`MINIMIZE*`.
unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _ms: u32,
) {
    if id_object != OBJID_WINDOW.0 || id_child != 0 || hwnd.0.is_null() {
        return;
    }
    WIN_EVENT_GUARD.with(|guard| {
        if guard.get() {
            return;
        }
        guard.set(true);
        let raw_hwnd = hwnd.0 as isize;
        let captured_epoch = DOCK_TRACKED_HWNDS.with(|t| {
            t.try_borrow()
                .ok()
                .and_then(|m| m.get(&raw_hwnd).map(|&(ep, _)| ep))
                .unwrap_or(0)
        });
        if event == EVENT_OBJECT_LOCATIONCHANGE {
            if captured_epoch > 0 {
                #[cfg(feature = "bench-counters")]
                bench_counters::LOCATION_EVENTS_RECEIVED
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                WIN_EVENT_GEOMETRY_PENDING.with(|pending| {
                    if let Ok(mut v) = pending.try_borrow_mut() {
                        if v.len() >= WIN_EVENT_GEOMETRY_PENDING_CAP {
                            let drop_n = v.len() / 2;
                            v.drain(..drop_n);
                            WIN_EVENT_GEOMETRY_OVERFLOW.with(|ov| ov.set(true));
                        }
                        v.push((raw_hwnd, captured_epoch));
                    }
                });
            }
        } else if event == EVENT_OBJECT_HIDE && captured_epoch == 0 {
            // Pre-filter untracked HIDE events (system tooltips, menus, popups)
            // in the zero-lock fast path before touching WIN_EVENT_LIFECYCLE_PENDING.
        } else {
            WIN_EVENT_LIFECYCLE_PENDING.with(|pending| {
                if let Ok(mut q) = pending.try_borrow_mut() {
                    if q.len() >= WIN_EVENT_LIFECYCLE_PENDING_CAP {
                        // Prefer evicting oldest non-DESTROY; if all are DESTROY, evict oldest DESTROY.
                        if let Some(pos) = q
                            .iter()
                            .position(|(_, ev, _, _)| *ev != EVENT_OBJECT_DESTROY)
                        {
                            q.remove(pos);
                        } else {
                            q.pop_front();
                        }
                        WIN_EVENT_LIFECYCLE_OVERFLOW.with(|ov| ov.set(true));
                    }
                    q.push_back((raw_hwnd, event, Instant::now(), captured_epoch));
                }
            });
        }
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

/// Cheap pre-filter for a `SHOW` candidate when Dock is watching for new windows.
/// Rejects tooltips/menus/shell/own-process/dock-protected/minimized/invisible
/// windows on `zoneflow-native` before crossing to `zoneflow-worker`.
pub(crate) fn dock_show_candidate_eligible(f: &AutoSnapFacts) -> bool {
    if !f.visible || f.minimized || f.child || f.cloaked || f.in_dock_protected {
        return false;
    }
    if f.pid == f.own_pid {
        return false;
    }
    if AUTO_SNAP_EXCLUDED_CLASSES
        .iter()
        .any(|c| f.class.eq_ignore_ascii_case(c))
    {
        return false;
    }
    true
}

/// Fixed-credit (hard constant `<= 4` commands in `cmd_tx`) native-side Dock
/// event producer. Pure (no Win32 calls) so every credit, overflow, causal-order,
/// and churn invariant is unit-testable headlessly.
#[derive(Clone, Debug, Default)]
pub(crate) struct DockEventProducer {
    pub tracked_hwnds: HashMap<isize, (u64, TrackedRole)>,
    pub watching_show: bool,
    pub hooks_needed: bool,
    pub state_gen: u64,
    power_suspended: bool,
    session_locked: bool,
    pending_geometry: HashMap<isize, u64>,
    pending_lifecycle: VecDeque<DockLifecycleEvent>,
    pending_work_area: bool,
    pending_reconcile: DockReconcileReasons,
    geometry_sent_gen: u64,
    geometry_ack_gen: u64,
    lifecycle_sent_gen: u64,
    lifecycle_ack_gen: u64,
    work_area_sent_gen: u64,
    work_area_ack_gen: u64,
    reconcile_sent_gen: u64,
    reconcile_ack_gen: u64,
}

impl DockEventProducer {
    /// Apply an out-of-band [`DockNativeSyncSnapshot`] from `NativeQueue`.
    ///
    /// Returns `(state_changed, watching_show_newly_enabled)`.
    /// Credits are NEVER released by `state_gen` or `tracked_hwnds` changes —
    /// only by advancing the 4 scalar `*_ack_gen` counters.
    pub fn apply_sync(&mut self, snap: &DockNativeSyncSnapshot) -> (bool, bool) {
        let mut state_changed = false;
        let mut watching_show_newly_enabled = false;
        if snap.state_gen > self.state_gen
            || snap.watching_show != self.watching_show
            || snap.hooks_needed != self.hooks_needed
        {
            if snap.watching_show && !self.watching_show {
                watching_show_newly_enabled = true;
            }
            self.tracked_hwnds = snap.tracked_hwnds.clone();
            self.watching_show = snap.watching_show;
            self.hooks_needed = snap.hooks_needed;
            self.state_gen = self.state_gen.max(snap.state_gen);
            state_changed = true;
        }
        self.geometry_ack_gen = self.geometry_ack_gen.max(snap.acks.geometry_ack_gen);
        self.lifecycle_ack_gen = self.lifecycle_ack_gen.max(snap.acks.lifecycle_ack_gen);
        self.work_area_ack_gen = self.work_area_ack_gen.max(snap.acks.work_area_ack_gen);
        self.reconcile_ack_gen = self.reconcile_ack_gen.max(snap.acks.reconcile_ack_gen);
        (state_changed, watching_show_newly_enabled)
    }

    pub fn is_paused(&self) -> bool {
        self.power_suspended || self.session_locked
    }

    pub fn tracked_binding_epoch(&self, hwnd: isize) -> Option<u64> {
        self.tracked_hwnds.get(&hwnd).map(|&(ep, _)| ep)
    }

    #[cfg(test)]
    pub fn record_geometry(&mut self, hwnd: isize) {
        if let Some(&(binding_epoch, _)) = self.tracked_hwnds.get(&hwnd) {
            self.record_geometry_with_epoch(hwnd, binding_epoch);
        }
    }

    /// Record a geometry update stamped with its capture-time `captured_epoch`.
    /// Drops stale events whose capture-time epoch no longer matches the current
    /// tracked binding epoch for `hwnd`, and suppresses geometry capture while
    /// paused (`power_suspended || session_locked`).
    pub fn record_geometry_with_epoch(&mut self, hwnd: isize, captured_epoch: u64) {
        if self.is_paused()
            || captured_epoch == 0
            || self.tracked_binding_epoch(hwnd) != Some(captured_epoch)
        {
            return;
        }
        if let std::collections::hash_map::Entry::Occupied(mut e) =
            self.pending_geometry.entry(hwnd)
        {
            e.insert(captured_epoch);
            return;
        }
        if self.pending_geometry.len() >= DOCK_GEOMETRY_LOCAL_CAP {
            self.pending_reconcile.geometry_overflow = true;
            return;
        }
        self.pending_geometry.insert(hwnd, captured_epoch);
    }
    pub fn record_geometry_overflow(&mut self) {
        self.pending_reconcile.geometry_overflow = true;
    }

    pub fn record_lifecycle_overflow(&mut self) {
        self.pending_reconcile.lifecycle_overflow = true;
    }

    pub fn record_work_area_changed(&mut self) {
        self.pending_work_area = true;
    }

    pub fn record_reconcile(&mut self, reasons: DockReconcileReasons) {
        self.pending_reconcile.merge(reasons);
    }

    /// Push one lifecycle event into the strictly bounded FIFO ring (cap 512).
    /// Collapses only *consecutive* identical events (never reorders distinct
    /// events); on overflow, evicts oldest non-critical event first, then oldest
    /// non-power/session event (`Destroyed`) so power/session transitions survive
    /// overflow, and latches `lifecycle_overflow`.
    pub fn record_lifecycle(&mut self, event: DockLifecycleEvent) -> Option<DockLifecycleEvent> {
        match event {
            DockLifecycleEvent::PowerSuspend => {
                self.power_suspended = true;
                self.pending_geometry.clear();
            }
            DockLifecycleEvent::PowerResumeAutomatic | DockLifecycleEvent::PowerResumeSuspend => {
                // Automatic wake clears `power_suspended` only — NEVER `session_locked`.
                self.power_suspended = false;
            }
            DockLifecycleEvent::SessionLock => {
                self.session_locked = true;
                self.pending_geometry.clear();
            }
            DockLifecycleEvent::SessionUnlock | DockLifecycleEvent::WtsRegistrationDegraded => {
                self.session_locked = false;
            }
            _ => {}
        }
        if self.pending_lifecycle.back() == Some(&event) {
            return None;
        }
        let evicted = if self.pending_lifecycle.len() >= DOCK_LIFECYCLE_LOCAL_CAP {
            let ev = if let Some(pos) = self
                .pending_lifecycle
                .iter()
                .position(|e| !e.is_must_not_evict())
            {
                self.pending_lifecycle.remove(pos)
            } else if let Some(pos) = self
                .pending_lifecycle
                .iter()
                .position(|e| !e.is_power_or_session())
            {
                self.pending_lifecycle.remove(pos)
            } else if !event.is_power_or_session() {
                // Queue is saturated with power/session events: drop the incoming
                // non-power/session event instead of evicting a power/session transition.
                self.pending_reconcile.lifecycle_overflow = true;
                return Some(event);
            } else {
                // Coalesce an older redundant power/session event of the same domain
                // so power and session state transitions are never silently lost.
                let is_power = matches!(
                    event,
                    DockLifecycleEvent::PowerSuspend
                        | DockLifecycleEvent::PowerResumeAutomatic
                        | DockLifecycleEvent::PowerResumeSuspend
                );
                if let Some(pos) = self.pending_lifecycle.iter().position(|e| {
                    is_power
                        == matches!(
                            e,
                            DockLifecycleEvent::PowerSuspend
                                | DockLifecycleEvent::PowerResumeAutomatic
                                | DockLifecycleEvent::PowerResumeSuspend
                        )
                }) {
                    self.pending_lifecycle.remove(pos)
                } else {
                    // Queue is saturated with the other power/session domain: evict
                    // the oldest redundant entry from that domain so the first
                    // cross-domain transition (e.g. SessionLock during power storm)
                    // is never dropped.
                    self.pending_lifecycle.pop_front()
                }
            };
            self.pending_reconcile.lifecycle_overflow = true;
            ev
        } else {
            None
        };
        self.pending_lifecycle.push_back(event);
        evicted
    }

    /// Emit at most 1 in-flight batch per channel (hard constant `<= 4`
    /// commands total across all dock producers). Flushes `DockLifecycleBatch`
    /// before `DockGeometryBatch` and suppresses `DockGeometryBatch` dispatch
    /// while paused (`power_suspended || session_locked`).
    pub fn flush(&mut self, mut emit: impl FnMut(CommandPayload) -> bool) {
        // 1. DockLifecycleBatch FIRST (1 global credit, up to 64 FIFO events/batch)
        if self.lifecycle_sent_gen == self.lifecycle_ack_gen && !self.pending_lifecycle.is_empty() {
            let next_gen = self.lifecycle_sent_gen.saturating_add(1);
            let count = self.pending_lifecycle.len().min(DOCK_LIFECYCLE_BATCH_LIMIT);
            let events: Vec<DockLifecycleEvent> =
                self.pending_lifecycle.iter().take(count).copied().collect();
            if emit(CommandPayload::DockLifecycleBatch {
                gen: next_gen,
                events,
            }) {
                self.lifecycle_sent_gen = next_gen;
                self.pending_lifecycle.drain(..count);
            }
        }

        // 2. DockGeometryBatch (1 global credit; suppressed while paused OR while
        //    any lifecycle events remain pending so geometry can never overtake them).
        if !self.is_paused()
            && self.pending_lifecycle.is_empty()
            && self.lifecycle_sent_gen == self.lifecycle_ack_gen
            && self.geometry_sent_gen == self.geometry_ack_gen
            && !self.pending_geometry.is_empty()
        {
            let next_gen = self.geometry_sent_gen.saturating_add(1);
            let updates: Vec<(isize, u64)> = self
                .pending_geometry
                .iter()
                .map(|(&h, &e)| (h, e))
                .collect();
            if emit(CommandPayload::DockGeometryBatch {
                gen: next_gen,
                updates,
            }) {
                self.geometry_sent_gen = next_gen;
                self.pending_geometry.clear();
            }
        }

        // 3. DockWorkAreaChanged (1 global credit, coalesced latest-wins)
        if self.work_area_sent_gen == self.work_area_ack_gen && self.pending_work_area {
            let next_gen = self.work_area_sent_gen.saturating_add(1);
            if emit(CommandPayload::DockWorkAreaChanged { gen: next_gen }) {
                self.work_area_sent_gen = next_gen;
                self.pending_work_area = false;
            }
        }

        // 4. DockReconcile (1 global credit, coalesced bitwise-OR reasons)
        if self.reconcile_sent_gen == self.reconcile_ack_gen && !self.pending_reconcile.is_empty() {
            let next_gen = self.reconcile_sent_gen.saturating_add(1);
            let reasons = self.pending_reconcile;
            if emit(CommandPayload::DockReconcile {
                gen: next_gen,
                reasons,
            }) {
                self.reconcile_sent_gen = next_gen;
                self.pending_reconcile = DockReconcileReasons::default();
            }
        }
    }

    #[cfg(test)]
    pub fn in_flight_credits(&self) -> usize {
        usize::from(self.geometry_sent_gen > self.geometry_ack_gen)
            + usize::from(self.lifecycle_sent_gen > self.lifecycle_ack_gen)
            + usize::from(self.work_area_sent_gen > self.work_area_ack_gen)
            + usize::from(self.reconcile_sent_gen > self.reconcile_ack_gen)
    }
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
    /// Reconcile `EVENT_OBJECT_SHOW` hook lifetime against
    /// `self.auto_snap_enabled || self.dock_producer.watching_show`.
    /// When transitioning uninstalled → installed while `watching_show == true`,
    /// bumps out-of-band `show_hook_installed_gen` and triggers
    /// `DockReconcile(startup_hook_ready)`.
    pub(super) fn reconcile_show_hook(&mut self, watching_show_newly_enabled: bool) {
        let want_show = self.auto_snap_enabled || self.dock_producer.watching_show;
        let was_installed = !self.show_hook.0.is_null();
        if want_show && !was_installed {
            let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
            // SAFETY: `win_event_proc` is a plain extern "system" fn with
            // the WINEVENTPROC signature; hmod None (out-of-context, no DLL injection).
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
                tracing::warn!("SHOW hook installation failed");
                return;
            }
            self.show_hook = show_hook;
            tracing::info!("SHOW hook installed");
            if self.dock_producer.watching_show {
                self.queue.bump_show_hook_installed_gen();
                self.dock_producer.record_reconcile(DockReconcileReasons {
                    startup_hook_ready: true,
                    ..Default::default()
                });
            }
        } else if want_show && was_installed && watching_show_newly_enabled {
            self.queue.bump_show_hook_installed_gen();
            self.dock_producer.record_reconcile(DockReconcileReasons {
                startup_hook_ready: true,
                ..Default::default()
            });
        } else if !want_show && was_installed {
            // SAFETY: `self.show_hook` is a live handle installed on this thread
            // and not yet unhooked (nulled immediately below).
            unsafe {
                let _ = UnhookWinEvent(self.show_hook);
            }
            self.show_hook = HWINEVENTHOOK(std::ptr::null_mut());
            self.show_debounce.clear();
            tracing::info!("SHOW hook removed");
        }
    }

    /// Install/unhook ONLY the MOVESIZESTART hook, gated by
    /// `self.drag_snap.restore_unsnap_size || self.dock_producer.hooks_needed`.
    pub(super) fn set_movesize_hook(&mut self, _enabled: bool) {
        let want = self.drag_snap.restore_unsnap_size || self.dock_producer.hooks_needed;
        if want && self.movesize_hook.0.is_null() {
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
                    "MOVESIZESTART hook installation failed; drag-start restore/dock movesize off"
                );
                return;
            }
            self.movesize_hook = hook;
            tracing::info!("MOVESIZESTART hook installed");
        } else if !want && !self.movesize_hook.0.is_null() {
            // SAFETY: `self.movesize_hook` is a live handle installed on
            // this thread and not yet unhooked (nulled immediately below).
            unsafe {
                let _ = UnhookWinEvent(self.movesize_hook);
            }
            self.movesize_hook = HWINEVENTHOOK(std::ptr::null_mut());
            tracing::info!("MOVESIZESTART hook removed");
        }
    }

    /// Install/unhook dock-only WinEvent hooks (`MOVESIZEEND`, `MINIMIZE*`,
    /// `DESTROY`, `HIDE`, `LOCATIONCHANGE`) strictly gated by `dock_producer.hooks_needed`.
    pub(super) fn reconcile_dock_hooks(&mut self) {
        let want = self.dock_producer.hooks_needed;
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let specs = [
            (
                EVENT_SYSTEM_MOVESIZEEND,
                EVENT_SYSTEM_MOVESIZEEND,
                &mut self.dock_movesize_end_hook,
                "dock MOVESIZEEND",
            ),
            (
                EVENT_SYSTEM_MINIMIZESTART,
                EVENT_SYSTEM_MINIMIZEEND,
                &mut self.dock_minimize_hook,
                "dock MINIMIZE",
            ),
            (
                EVENT_OBJECT_DESTROY,
                EVENT_OBJECT_DESTROY,
                &mut self.dock_destroy_hook,
                "dock DESTROY",
            ),
            (
                EVENT_OBJECT_HIDE,
                EVENT_OBJECT_HIDE,
                &mut self.dock_hide_hook,
                "dock HIDE",
            ),
            (
                EVENT_OBJECT_LOCATIONCHANGE,
                EVENT_OBJECT_LOCATIONCHANGE,
                &mut self.dock_location_hook,
                "dock LOCATIONCHANGE",
            ),
        ];
        for (min_ev, max_ev, slot, label) in specs {
            if want && slot.0.is_null() {
                // SAFETY: `win_event_proc` is a plain extern "system" fn; out-of-context hook.
                let h = unsafe {
                    SetWinEventHook(min_ev, max_ev, None, Some(win_event_proc), 0, 0, flags)
                };
                if h.0.is_null() {
                    tracing::warn!(hook = label, "dock WinEvent hook installation failed");
                } else {
                    *slot = h;
                    tracing::info!(hook = label, "dock WinEvent hook installed");
                }
            } else if !want && !slot.0.is_null() {
                // SAFETY: live handle installed on this thread; nulled immediately below.
                unsafe {
                    let _ = UnhookWinEvent(*slot);
                }
                *slot = HWINEVENTHOOK(std::ptr::null_mut());
                tracing::info!(hook = label, "dock WinEvent hook removed");
            }
        }
        self.set_movesize_hook(self.drag_snap.restore_unsnap_size);
    }

    /// Sync out-of-band dock native state & scalar acks from `NativeQueue`,
    /// updating thread-local `DOCK_TRACKED_HWNDS` and gated hook lifetimes.
    pub(super) fn sync_dock_native_state(&mut self) {
        let snap = self.queue.dock_sync_snapshot();
        let (state_changed, watching_show_newly_enabled) = self.dock_producer.apply_sync(&snap);
        if state_changed {
            sync_thread_local_tracked_hwnds(&self.dock_producer.tracked_hwnds);
            self.reconcile_dock_hooks();
            self.reconcile_show_hook(watching_show_newly_enabled);
        }
    }

    /// Install/unhook ONLY the SHOW hook (F7 auto-snap) to match the
    /// auto-snap toggle.
    pub(super) fn set_auto_snap(&mut self, enabled: bool) {
        if enabled == self.auto_snap_enabled {
            return;
        }
        self.auto_snap_enabled = enabled;
        if !enabled {
            self.attempted.clear();
            self.snapped.clear();
        }
        self.reconcile_show_hook(false);
        if enabled && self.show_hook.0.is_null() {
            self.auto_snap_enabled = false;
        }
    }

    /// Unhook all WinEvent hooks exactly once (handles nulled after the
    /// call, so repeat calls are no-ops).
    pub(super) fn unhook_win_events(&mut self) {
        for hook in [
            &mut self.show_hook,
            &mut self.movesize_hook,
            &mut self.dock_movesize_end_hook,
            &mut self.dock_minimize_hook,
            &mut self.dock_destroy_hook,
            &mut self.dock_hide_hook,
            &mut self.dock_location_hook,
        ] {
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
        // 1. Always sync out-of-band dock state + 4 scalar acks first (immune to FIFO overflow).
        self.sync_dock_native_state();

        // 1b. Drain power/session transitions BEFORE geometry/lifecycle so pause
        //     state takes effect immediately and suppresses geometry dispatch.
        for ev in take_power_or_session_events() {
            self.dock_producer.record_lifecycle(ev);
        }

        // 2. Work-area / DPI change latched by overlay_wndproc.
        if take_work_area_changed() {
            self.work = crate::platform::win32::work_area();
            self.overlay_full_dirty = true;
            if self.dock_producer.hooks_needed || self.dock_producer.watching_show {
                self.dock_producer.record_work_area_changed();
            }
        }

        // 3. Drain store-only geometry buffer (`LOCATIONCHANGE`, pre-filtered).
        if WIN_EVENT_GEOMETRY_OVERFLOW.with(|ov| ov.replace(false)) {
            self.dock_producer.record_geometry_overflow();
        }
        let geo_events = WIN_EVENT_GEOMETRY_PENDING.with(|p| std::mem::take(&mut *p.borrow_mut()));
        for (hwnd, captured_epoch) in geo_events {
            self.dock_producer
                .record_geometry_with_epoch(hwnd, captured_epoch);
        }

        // 4. Drain store-only lifecycle buffer (`SHOW`, `DESTROY`, `MOVESIZE*`, `MINIMIZE*`).
        if WIN_EVENT_LIFECYCLE_OVERFLOW.with(|ov| ov.replace(false)) {
            self.dock_producer.record_lifecycle_overflow();
        }
        let events = WIN_EVENT_LIFECYCLE_PENDING.with(|p| std::mem::take(&mut *p.borrow_mut()));
        let now = Instant::now();
        for (hwnd, event, at, captured_epoch) in events {
            let epoch_matches = captured_epoch > 0
                && self.dock_producer.tracked_binding_epoch(hwnd) == Some(captured_epoch);
            match event {
                EVENT_OBJECT_SHOW => self.show_debounce.observe(hwnd, at),
                EVENT_SYSTEM_MOVESIZESTART => {
                    if epoch_matches {
                        self.dock_producer
                            .record_lifecycle(DockLifecycleEvent::MoveSizeStart {
                                hwnd,
                                binding_epoch: captured_epoch,
                            });
                    }
                    self.on_move_size_start(hwnd, cmd_tx);
                }
                EVENT_SYSTEM_MOVESIZEEND => {
                    if epoch_matches {
                        self.dock_producer
                            .record_lifecycle(DockLifecycleEvent::MoveSizeEnd {
                                hwnd,
                                binding_epoch: captured_epoch,
                            });
                    }
                }
                EVENT_SYSTEM_MINIMIZESTART => {
                    if epoch_matches {
                        self.dock_producer
                            .record_lifecycle(DockLifecycleEvent::MinimizeStart {
                                hwnd,
                                binding_epoch: captured_epoch,
                            });
                    }
                }
                EVENT_SYSTEM_MINIMIZEEND => {
                    if epoch_matches {
                        self.dock_producer
                            .record_lifecycle(DockLifecycleEvent::MinimizeEnd {
                                hwnd,
                                binding_epoch: captured_epoch,
                            });
                    }
                }
                EVENT_OBJECT_HIDE if epoch_matches => {
                    self.dock_producer
                        .record_lifecycle(DockLifecycleEvent::Hidden {
                            hwnd,
                            binding_epoch: captured_epoch,
                        });
                }
                EVENT_OBJECT_DESTROY if epoch_matches => {
                    self.dock_producer
                        .record_lifecycle(DockLifecycleEvent::Destroyed {
                            hwnd,
                            binding_epoch: captured_epoch,
                        });
                }
                _ => {}
            }
        }

        // 5. SHOW settle debounce (400 ms) — preserve exact Auto-Snap parity.
        self.prune_auto_snap_sets(now);
        let dock_watching = self.dock_producer.watching_show;
        let auto_snap_active = self.auto_snap_enabled && self.enabled;
        if !auto_snap_active && !dock_watching {
            self.show_debounce.clear();
        } else {
            let ready = self.show_debounce.ready(now, SHOW_SETTLE);
            if !ready.is_empty() {
                let min_window_px = crate::core::config::loaded_settings().min_window_px;
                if !dock_watching {
                    // Exact no-dock Auto-Snap fast path unchanged.
                    for hwnd in ready {
                        let dock_protected = self.queue.is_dock_protected(hwnd);
                        if self.attempted.contains_key(&hwnd)
                            || self.snapped.contains(&hwnd)
                            || dock_protected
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
                            tracing::warn!(
                                error = %e,
                                hwnd,
                                "failed to forward auto-snap to worker"
                            );
                            self.attempted.remove(&hwnd);
                        }
                    }
                } else {
                    // Dock-watching path: preserve SHOW_SETTLE + auto_snap_eligible + attempted/snapped.
                    for hwnd in ready {
                        if !window_alive(hwnd) {
                            continue;
                        }
                        let dock_protected = self.queue.is_dock_protected(hwnd);
                        let facts = gather_auto_snap_facts(
                            hwnd,
                            min_window_px,
                            &self.attempted,
                            &self.snapped,
                            dock_protected,
                        );
                        let dock_candidate = dock_show_candidate_eligible(&facts);
                        let auto_snap_ok = auto_snap_active && auto_snap_eligible(&facts);
                        if !dock_candidate && !auto_snap_ok {
                            continue;
                        }
                        if auto_snap_ok {
                            self.attempted.insert(hwnd, now);
                        }
                        if let Some(DockLifecycleEvent::WindowShown {
                            hwnd: evicted_hwnd, ..
                        }) =
                            self.dock_producer
                                .record_lifecycle(DockLifecycleEvent::WindowShown {
                                    hwnd,
                                    auto_snap_eligible: auto_snap_ok,
                                })
                        {
                            self.attempted.remove(&evicted_hwnd);
                        }
                    }
                }
            }
        }

        // 6. Flush bounded fixed-credit dock batches (hard constant <= 4 in-flight).
        self.dock_producer.flush(|payload| {
            let (reply, _) = oneshot::channel();
            match cmd_tx.send(Command { payload, reply }) {
                Ok(()) => {
                    #[cfg(feature = "bench-counters")]
                    bench_counters::WORKER_COMMANDS_DISPATCHED
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    true
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to forward dock batch to worker");
                    false
                }
            }
        });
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

#[cfg(test)]
mod lifecycle_eviction_tests {
    use super::{DockEventProducer, DOCK_LIFECYCLE_LOCAL_CAP};
    use crate::core::contracts::commands::DockLifecycleEvent;

    #[test]
    fn lifecycle_overflow_returns_evicted_window_shown_event() {
        let mut prod = DockEventProducer::default();
        for i in 0..DOCK_LIFECYCLE_LOCAL_CAP {
            let evicted = prod.record_lifecycle(DockLifecycleEvent::WindowShown {
                hwnd: (i + 1) as isize,
                auto_snap_eligible: true,
            });
            assert!(evicted.is_none());
        }
        let evicted = prod.record_lifecycle(DockLifecycleEvent::WindowShown {
            hwnd: 99_999,
            auto_snap_eligible: true,
        });
        assert_eq!(
            evicted,
            Some(DockLifecycleEvent::WindowShown {
                hwnd: 1,
                auto_snap_eligible: true,
            })
        );
    }

    #[test]
    fn stale_win_event_captured_before_reattach_is_rejected_after_sync() {
        let mut prod = DockEventProducer::default();
        // Window 555 is initially synced at binding epoch 1.
        let mut snap1 = crate::platform::native::DockNativeSyncSnapshot {
            state_gen: 1,
            ..Default::default()
        };
        snap1.tracked_hwnds.insert(
            555,
            (1, crate::core::contracts::commands::TrackedRole::Companion),
        );
        prod.apply_sync(&snap1);
        assert_eq!(prod.tracked_binding_epoch(555), Some(1));

        // Simulate a reattach bumping hwnd 555 to binding epoch 2.
        let mut snap2 = crate::platform::native::DockNativeSyncSnapshot {
            state_gen: 2,
            ..Default::default()
        };
        snap2.tracked_hwnds.insert(
            555,
            (2, crate::core::contracts::commands::TrackedRole::Companion),
        );
        prod.apply_sync(&snap2);
        assert_eq!(prod.tracked_binding_epoch(555), Some(2));

        // A stale geometry event captured at epoch 1 MUST be rejected (never re-stamped with epoch 2).
        prod.record_geometry_with_epoch(555, 1);
        assert!(
            prod.pending_geometry.is_empty(),
            "stale geometry event captured before reattach must be dropped"
        );

        // Fresh geometry event captured at epoch 2 IS accepted with epoch 2.
        prod.record_geometry_with_epoch(555, 2);
        assert_eq!(prod.pending_geometry.get(&555), Some(&2));
    }

    #[test]
    fn win_event_hide_non_window_child_control_short_circuits_without_touching_lifecycle_queue() {
        use super::{
            sync_thread_local_tracked_hwnds, win_event_proc, DOCK_TRACKED_HWNDS,
            WIN_EVENT_LIFECYCLE_OVERFLOW, WIN_EVENT_LIFECYCLE_PENDING,
        };
        use crate::core::contracts::commands::TrackedRole;
        use std::collections::HashMap;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::Accessibility::HWINEVENTHOOK;
        use windows::Win32::UI::WindowsAndMessaging::{
            EVENT_OBJECT_HIDE, OBJID_CLIENT, OBJID_WINDOW,
        };

        let tracked_hwnd: isize = 0x5150;
        let untracked_hwnd: isize = 0x6160;
        let mut tracked = HashMap::new();
        tracked.insert(tracked_hwnd, (7u64, TrackedRole::AnchorObserve));
        sync_thread_local_tracked_hwnds(&tracked);
        WIN_EVENT_LIFECYCLE_PENDING.with(|p| p.borrow_mut().clear());
        WIN_EVENT_LIFECYCLE_OVERFLOW.with(|ov| ov.set(false));

        // 1. Non-window object (OBJID_CLIENT) on a TRACKED HWND must short-circuit in O(1).
        unsafe {
            win_event_proc(
                HWINEVENTHOOK::default(),
                EVENT_OBJECT_HIDE,
                HWND(tracked_hwnd as *mut std::ffi::c_void),
                OBJID_CLIENT.0,
                0,
                0,
                0,
            );
        }
        assert!(
            WIN_EVENT_LIFECYCLE_PENDING.with(|p| p.borrow().is_empty()),
            "OBJID_CLIENT EVENT_OBJECT_HIDE must short-circuit without touching WIN_EVENT_LIFECYCLE_PENDING"
        );

        // 2. Non-zero child ID (id_child != 0) on a TRACKED HWND must short-circuit in O(1).
        unsafe {
            win_event_proc(
                HWINEVENTHOOK::default(),
                EVENT_OBJECT_HIDE,
                HWND(tracked_hwnd as *mut std::ffi::c_void),
                OBJID_WINDOW.0,
                1,
                0,
                0,
            );
        }
        assert!(
            WIN_EVENT_LIFECYCLE_PENDING.with(|p| p.borrow().is_empty()),
            "child-control (id_child != 0) EVENT_OBJECT_HIDE must short-circuit without touching WIN_EVENT_LIFECYCLE_PENDING"
        );

        // 3. Untracked top-level window HIDE must also pre-filter without touching WIN_EVENT_LIFECYCLE_PENDING.
        unsafe {
            win_event_proc(
                HWINEVENTHOOK::default(),
                EVENT_OBJECT_HIDE,
                HWND(untracked_hwnd as *mut std::ffi::c_void),
                OBJID_WINDOW.0,
                0,
                0,
                0,
            );
        }
        assert!(
            WIN_EVENT_LIFECYCLE_PENDING.with(|p| p.borrow().is_empty()),
            "untracked EVENT_OBJECT_HIDE must not enter WIN_EVENT_LIFECYCLE_PENDING"
        );

        // 4. Tracked top-level window HIDE (OBJID_WINDOW, id_child == 0) DOES enqueue with captured epoch.
        unsafe {
            win_event_proc(
                HWINEVENTHOOK::default(),
                EVENT_OBJECT_HIDE,
                HWND(tracked_hwnd as *mut std::ffi::c_void),
                OBJID_WINDOW.0,
                0,
                0,
                0,
            );
        }
        WIN_EVENT_LIFECYCLE_PENDING.with(|p| {
            let q = p.borrow();
            assert_eq!(q.len(), 1);
            assert_eq!(q[0].0, tracked_hwnd);
            assert_eq!(q[0].1, EVENT_OBJECT_HIDE);
            assert_eq!(q[0].3, 7);
        });

        // Clean up thread-local state.
        WIN_EVENT_LIFECYCLE_PENDING.with(|p| p.borrow_mut().clear());
        DOCK_TRACKED_HWNDS.with(|t| t.borrow_mut().clear());
    }
}
