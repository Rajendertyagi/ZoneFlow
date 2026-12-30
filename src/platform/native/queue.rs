//! Thread-safe message queue, notifier, and shutdown handle for `NativeLoop` (Layer 2).
//!
//! ## Thread ownership & locking
//! - `NativeQueue::inner` (`Mutex<QueueInner>`): acquired from any producer thread
//!   (worker, GUI, Tokio) and drained from `zoneflow-native` (`wndproc` / `finish`).
//!   Never nested with any other lock; poison-safe via `unwrap_or_else(into_inner)`.
//! - `WND_QUEUE` (`thread_local! RefCell<Option<Arc<NativeQueue>>>`): initialized on `zoneflow-native`
//!   in `NativeLoop::new()` before `CreateWindowExW`, read by `wndproc`, and cleared in `finish()`.
//! - `NativeNotifier::hwnd` / `ShutdownHandle::hwnd` (`OnceLock<HwndSend>`): published
//!   once on `zoneflow-native` via `NativeLoop::publish_hwnd()` before producers post.

use super::{parse_tint, AssistCandidate, DragSnapOptions, OverlayZone, WM_STOP, WM_WAKE};
use crate::core::contracts::commands::{TrackedRole, TrayMenuState};
use crate::core::contracts::dto::RectDto;
use crate::core::engine_core::Rect;
use crate::platform::win32::DpiAwarenessStatus;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::watch;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::SetEvent;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

pub(super) const QUEUE_CAP: usize = 256;

thread_local! {
    /// Thread-local queue read by `wndproc` on `zoneflow-native`.
    /// Set at startup in `NativeLoop::new()` before the hidden window is created,
    /// and cleared in `NativeLoop::finish()`.
    pub(super) static WND_QUEUE: std::cell::RefCell<Option<Arc<NativeQueue>>> =
        const { std::cell::RefCell::new(None) };
}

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
        dock_enabled: bool,
        dock_slots: Vec<crate::core::contracts::commands::TrayDockSlotState>,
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
        zones: Vec<crate::core::ui_core::geometry::RectPct>,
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
    pub(super) fn kind(&self) -> u8 {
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

/// Authoritative dock-protection set and per-HWND active native mutation
/// reference counts.
///
/// The lock around this state is strictly short-lived (hash lookups/inserts
/// only) and is NEVER held across external Win32 calls, sleeps, or waits.
#[derive(Default)]
struct DockProtectionState {
    protected: HashSet<isize>,
    native_busy: HashMap<isize, u32>,
}

/// Four scalar `u64` producer ack generations for the 4 fixed global batch
/// credits (`DockGeometryBatch`, `DockLifecycleBatch`, `DockWorkAreaChanged`,
/// `DockReconcile`). Stored out-of-band so FIFO `QUEUE_CAP` eviction can never
/// drop a producer ack.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DockProducerAcks {
    pub geometry_ack_gen: u64,
    pub lifecycle_ack_gen: u64,
    pub work_area_ack_gen: u64,
    pub reconcile_ack_gen: u64,
}

impl DockProducerAcks {
    pub fn merge_max(&mut self, other: Self) {
        self.geometry_ack_gen = self.geometry_ack_gen.max(other.geometry_ack_gen);
        self.lifecycle_ack_gen = self.lifecycle_ack_gen.max(other.lifecycle_ack_gen);
        self.work_area_ack_gen = self.work_area_ack_gen.max(other.work_area_ack_gen);
        self.reconcile_ack_gen = self.reconcile_ack_gen.max(other.reconcile_ack_gen);
    }
}

/// Overflow-safe out-of-band snapshot shared from `zoneflow-worker` to
/// `zoneflow-native` (and `show_hook_installed_gen` published back).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DockNativeSyncSnapshot {
    pub tracked_hwnds: HashMap<isize, (u64, TrackedRole)>,
    pub watching_show: bool,
    pub hooks_needed: bool,
    pub state_gen: u64,
    pub show_hook_installed_gen: u64,
    pub acks: DockProducerAcks,
}

/// RAII guard marking `hwnd` as undergoing an active native-thread Win32
/// mutation or drag-transparency lifecycle (begin → end cleanup).
///
/// Acquired under a short lock via [`NativeQueue::try_begin_native_mutation`]
/// and released on drop so the shared lock is never held across OS calls, while
/// worker-thread dock claims on `hwnd` safely defer without blocking claims on
/// unrelated windows or ordinary worker commands.
pub struct NativeMutationGuard {
    queue: Arc<NativeQueue>,
    hwnd: isize,
}

impl Drop for NativeMutationGuard {
    fn drop(&mut self) {
        let mut g = self
            .queue
            .dock_protection
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(count) = g.native_busy.get_mut(&self.hwnd) {
            *count -= 1;
            if *count == 0 {
                g.native_busy.remove(&self.hwnd);
            }
        }
    }
}

/// Bounded, coalescing payload queue shared between the worker and main.
///
/// Also holds the authoritative dock-protected HWND set and per-HWND native
/// mutation markers behind an independent short-locked `Mutex` so ownership
/// updates are published synchronously before any Win32 mutation, can never be
/// discarded by FIFO queue overflow, and never block unrelated worker claims
/// while native Win32 operations run.
pub struct NativeQueue {
    inner: Mutex<QueueInner>,
    dock_protection: Mutex<DockProtectionState>,
    dock_sync: Mutex<DockNativeSyncSnapshot>,
    /// Effective DPI awareness verified on `zoneflow-native` (`0` = unknown,
    /// `1` = `PerMonitorV2`, `2` = `Unverified`).
    native_dpi_status: AtomicU8,
}

impl NativeQueue {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(QueueInner {
                items: VecDeque::new(),
                accepting: true,
            }),
            dock_protection: Mutex::new(DockProtectionState::default()),
            dock_sync: Mutex::new(DockNativeSyncSnapshot::default()),
            native_dpi_status: AtomicU8::new(0),
        }
    }

    /// Record the effective DPI awareness status verified on `zoneflow-native`.
    pub fn record_native_dpi_status(&self, status: DpiAwarenessStatus) {
        let code = match status {
            DpiAwarenessStatus::PerMonitorV2 => 1,
            DpiAwarenessStatus::Unverified => 2,
        };
        self.native_dpi_status.store(code, Ordering::Release);
    }

    /// Read the effective DPI awareness status verified on `zoneflow-native`, if reported.
    pub fn native_dpi_status(&self) -> Option<DpiAwarenessStatus> {
        match self.native_dpi_status.load(Ordering::Acquire) {
            1 => Some(DpiAwarenessStatus::PerMonitorV2),
            2 => Some(DpiAwarenessStatus::Unverified),
            _ => None,
        }
    }

    /// Publish out-of-band dock native sync state and/or advance scalar
    /// producer ack generations. Completely immune to FIFO `QUEUE_CAP` eviction.
    #[allow(clippy::type_complexity)]
    pub fn publish_dock_sync_and_acks(
        &self,
        sync_state: Option<(HashMap<isize, (u64, TrackedRole)>, bool, bool, u64)>,
        acks: DockProducerAcks,
    ) {
        let mut g = self.dock_sync.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((tracked_hwnds, watching_show, hooks_needed, state_gen)) = sync_state {
            g.tracked_hwnds = tracked_hwnds;
            g.watching_show = watching_show;
            g.hooks_needed = hooks_needed;
            g.state_gen = g.state_gen.max(state_gen);
        }
        g.acks.merge_max(acks);
    }

    /// Read a consistent snapshot of the out-of-band dock sync state and scalar acks.
    pub fn dock_sync_snapshot(&self) -> DockNativeSyncSnapshot {
        self.dock_sync
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Read only the 4 scalar producer ack generations (zero allocations).
    pub fn dock_acks_snapshot(&self) -> DockProducerAcks {
        self.dock_sync
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .acks
    }

    /// Increment `show_hook_installed_gen` when `EVENT_OBJECT_SHOW` transitions
    /// from uninstalled → installed on `zoneflow-native`.
    pub fn bump_show_hook_installed_gen(&self) -> u64 {
        let mut g = self.dock_sync.lock().unwrap_or_else(|e| e.into_inner());
        g.show_hook_installed_gen = g.show_hook_installed_gen.saturating_add(1);
        g.show_hook_installed_gen
    }

    /// Replace the authoritative dock-protected HWND set synchronously.
    /// Never acquires `inner`, so it cannot deadlock with queue push/drain and
    /// is completely immune to FIFO queue overflow.
    pub fn set_dock_protected(&self, hwnds: &HashSet<isize>) {
        let mut g = self
            .dock_protection
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        g.protected.clear();
        g.protected.extend(hwnds.iter().copied());
    }

    /// Non-blocking pre-mutation claim for a single `hwnd` from the worker
    /// thread.
    ///
    /// Returns `false` immediately (without blocking) if a native-thread
    /// mutation or drag-transparency cleanup is currently in progress on
    /// `hwnd`, allowing the worker to defer claiming `hwnd` while continuing
    /// to process ordinary commands and claims for unrelated windows.
    /// Returns `true` and marks `hwnd` dock-protected when idle, preventing
    /// any new native mutation on `hwnd` from starting.
    pub fn try_claim_dock_protected(&self, hwnd: isize) -> bool {
        let mut g = self
            .dock_protection
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if g.native_busy.get(&hwnd).copied().unwrap_or(0) > 0 {
            return false;
        }
        g.protected.insert(hwnd);
        true
    }

    /// Fast read-only check used by native hooks and gesture handlers to skip
    /// dock-owned (`Docked` / `ManagedTarget`) windows.
    pub fn is_dock_protected(&self, hwnd: isize) -> bool {
        self.dock_protection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .protected
            .contains(&hwnd)
    }

    /// Whether a native mutation or gesture-cleanup guard is currently active
    /// on `hwnd` (diagnostics / tests).
    #[allow(dead_code)]
    pub fn is_native_mutation_in_progress(&self, hwnd: isize) -> bool {
        self.dock_protection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .native_busy
            .get(&hwnd)
            .copied()
            .unwrap_or(0)
            > 0
    }

    /// Atomically verify that `hwnd` is NOT dock-protected and register an
    /// active native mutation guard for `hwnd`, then immediately release the
    /// lock BEFORE any Win32 call runs.
    ///
    /// Returns `None` if `hwnd` is already dock-protected. While the returned
    /// [`NativeMutationGuard`] is alive, worker claims on `hwnd` return
    /// non-blocking `false` from [`Self::try_claim_dock_protected`] while
    /// unrelated HWNDs remain completely unblocked.
    pub fn try_begin_native_mutation(self: &Arc<Self>, hwnd: isize) -> Option<NativeMutationGuard> {
        let mut g = self
            .dock_protection
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if g.protected.contains(&hwnd) {
            return None;
        }
        *g.native_busy.entry(hwnd).or_insert(0) += 1;
        Some(NativeMutationGuard {
            queue: Arc::clone(self),
            hwnd,
        })
    }

    /// Snapshot of the current dock-protected HWND set (diagnostics / tests).
    #[allow(dead_code)]
    pub fn dock_protected_snapshot(&self) -> HashSet<isize> {
        self.dock_protection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .protected
            .clone()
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
            dock_enabled: state.dock_enabled,
            dock_slots: state.dock_slots,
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
    pub fn sync_drag_snap_options(&self, settings: &crate::core::config::Settings) {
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
    pub fn sync_auto_snap(&self, settings: &crate::core::config::Settings) {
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
        cache: &crate::platform::win32::UnsnapCache,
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

    /// Publish the worker's full dock-protected HWND set synchronously into
    /// the shared native state. Takes effect immediately before any subsequent
    /// Win32 mutation and cannot be lost to FIFO queue overflow.
    pub fn sync_dock_protected(&self, hwnds: &HashSet<isize>) {
        self.queue.set_dock_protected(hwnds);
    }

    /// Non-blocking single-HWND protection claim before a dock attachment
    /// mutates `hwnd`. Returns `false` if a native mutation or drag-transparency
    /// cleanup is currently in progress on `hwnd` (caller should defer without
    /// blocking unrelated windows).
    pub fn try_claim_dock_protected(&self, hwnd: isize) -> bool {
        self.queue.try_claim_dock_protected(hwnd)
    }

    /// Publish out-of-band dock sync state and/or advance scalar producer acks
    /// into [`NativeQueue`] and wake `zoneflow-native` via `WM_WAKE`.
    #[allow(clippy::type_complexity)]
    pub fn publish_dock_sync_and_wake(
        &self,
        sync_state: Option<(HashMap<isize, (u64, TrackedRole)>, bool, bool, u64)>,
        acks: DockProducerAcks,
    ) {
        self.queue.publish_dock_sync_and_acks(sync_state, acks);
        self.post_wake();
    }

    /// Read the effective DPI awareness status verified on `zoneflow-native`, if reported.
    pub fn native_dpi_status(&self) -> Option<DpiAwarenessStatus> {
        self.queue.native_dpi_status()
    }

    /// Access the underlying [`NativeQueue`] (used by tests and diagnostics).
    #[cfg(test)]
    pub fn queue(&self) -> &Arc<NativeQueue> {
        &self.queue
    }

    /// Show the profile HUD (F5) with the profile name and its zone
    /// preview (percent rects). Full-state and kind-coalesced.
    pub fn show_profile_hud(
        &self,
        name: &str,
        zones: Vec<crate::core::ui_core::geometry::RectPct>,
    ) {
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
    pub fn sync_overlay_style(&self, settings: &crate::core::config::Settings) {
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

impl crate::core::contracts::shutdown::ShutdownSignal for ShutdownHandle {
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
