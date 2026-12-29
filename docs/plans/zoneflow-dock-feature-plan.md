# ZoneFlow — Dock Feature Plan (Final Stage 1 Authoritative Architecture)

- **Document Status:** PLAN MODE ONLY — Final Stage 1 Architecture & Plan Correction (aligned to approved Stage 0 implementation at `da400a1`, superseding `796f8de`).
- **Scope:** Stage 1 — Generic Screen-Edge Docking (single-monitor `SPI_GETWORKAREA`, four screen edges, multiple reserved & non-reserved docks, native GPUI UI, hotkeys, tray, atomic persistence).
- **Deferred Scope (No Premature Infrastructure):** Stage 2 (App-to-App Docking / `make_room` / `hide_with_target`) and Stage 3 (`companion/` WebView2 `zoneflow-web.exe` / GMcp preset).
- **Repository Baseline:** `main` @ `da400a1` (518 headless / 575 GPUI tests passing; `tests/layer_boundaries.rs` green; `Cargo.toml` zero new dependencies).

---

## 1. Non-Negotiable Architectural Requirements

1. **Lean, Generic, Feature-Rich, Optimized & Durable:** Supports docking any compatible top-level Win32/Chromium/Electron/UWP window (attached live or launched via existing launcher infrastructure) on any of the four screen edges (`Left`, `Right`, `Top`, `Bottom`), with zero app-specific hacks.
2. **Strict Four-Layer Architecture (`tests/layer_boundaries.rs`):**
   - `src/core/`: Pure domain logic, config schemas, geometry solver, ownership/transaction state machines (0 Win32, 0 GPUI, 0 `unsafe`).
   - `src/platform/`: Sole `unsafe` layer (Win32 mover, matching, hooks, `NativeQueue`, overlay/tray/hotkeys, launcher).
   - `src/api/`: Single authoritative `zoneflow-worker` thread, `Inner` state authority, command handlers, persistence orchestration.
   - `src/gui/`: Native GPUI views using `gpui_kit` and theme tokens (0 `std::fs`, 0 Win32).
3. **Zero New Dependencies:** Zero additions to `[dependencies]` or `[dev-dependencies]` (verified in Section 9).
4. **Single-Authority Reuse (No Duplication):**
   - One authoritative effective work area (`core::dock::effective_work_area()` + `Inner::effective_work_area()`).
   - One authoritative ownership registry (`DockOwnershipRegistry`) mirrored out-of-band to `NativeQueue::dock_protection`.
   - One native message/hook loop (`zoneflow-native`) and one command worker (`zoneflow-worker`).
   - One atomic persistence pipeline (`save_config_to` + `saved_baseline_config` / `persist_patched_saved`) and one Undo/Redo history (`Inner::history`).
   - One window-placement engine (`platform/win32/mover.rs` + `platform/win32/apply.rs`).
5. **No-Dock Parity:** When `dock.enabled == false` or 0 slots are active/watching, existing tiling, Auto-Snap, Snap Assist, hotkeys, tray, and idle CPU/memory remain unchanged.

---

## 2. Approved Stage 0 Primitives Reused (`da400a1`)

Stage 1 builds strictly on these verified Stage 0 primitives without duplicating or weakening them:

| Layer | File | Verified Stage 0 Primitives |
|---|---|---|
| `core` | `src/core/dock.rs` | `MIN_EFFECTIVE_W = 480`, `MIN_EFFECTIVE_H = 320`, `DEFAULT_MOVE_MAX_ATTEMPTS = 3`, `DEFAULT_MOVE_DEADLINE_MS = 600`, `DEFAULT_VERIFY_INTERVAL_MS = 30`; `DockSide`, `DockReservation`, `DockReservationError` (`InvalidWorkArea`, `InvalidExtent`, `ExceedsTilingFloor`, `InvalidDockRect`, `OverlapsEffectiveWorkArea`, `OutsideReservedStrip`); `effective_work_area()`, `validate_dock_reservation()`, `rects_overlap()`, `rect_contained_in()`, `rect_within_tolerance()`; `WindowOwner`, `DockOwnershipRegistry` (`protected_hwnds()`, `claim_tentative`, `commit`, `release_hwnd`, `release_slot`, `is_dirty`/`mark_synced`); `DockTransactionPhase`, `ObservedWindowState`, `MoveAttemptPhase`, `PendingMove` (`with_expected_state`, `observed_state_matches`, `rebase_for_dispatch`, `evaluate_verify`), `PendingMoveOutcome`, `MoveCompletion`, `QuarantinedMove`, `PendingMoveQueue` (`enqueue`, `finish_active`, `reconcile_quarantined`, `clear_if_identity_gone`, `clear_for_tx`). |
| `platform` | `src/platform/win32/mover.rs` | `is_hung_window`, `show_window_async`, `read_visible_frame`, `compute_outer_for_visible`, `place_window_once`, `capture_window_state`, `restore_window_state_async`, `OriginalWindowState`. |
| `platform` | `src/platform/win32/matching.rs` | 5-field `WindowIdentity` (`hwnd`, `pid`, `process_creation_time`, `exe_path_normalized`, `class_name`), `process_creation_time`, `capture_window_identity`, `verify_window_identity`, `normalize_path`. |
| `platform` | `src/platform/win32/apply.rs` | All tiling/retile/cycle/maximize/restore paths take explicit `(area: Rect, excluded_hwnds: &HashSet<isize>)`. |
| `platform` | `src/platform/native/queue.rs` | `NativeQueue` (`QUEUE_CAP = 256`, `(kind, Option<isize>)` coalescing, non-droppable `Shutdown`) + short-locked `dock_protection: Mutex<DockProtectionState>` with `set_dock_protected`, `try_claim_dock_protected` (mutating worker claim), `is_dock_protected` (read-only query), `try_begin_native_mutation` → RAII `NativeMutationGuard` (native-thread non-dock mutation guard). |
| `api` | `src/api/state/mod.rs` & `src/api/worker.rs` | `Inner::raw_work_area()`, `Inner::effective_work_area()`, `Inner::dock_protected_hwnds()`, `Inner::claim_dock_tentative()`, `Inner::release_dock_slot()`, `Inner::release_dock_hwnd()`, `Inner::commit_dock_reservation()`, `Inner::history: Vec<Snapshot>`, `Inner::save()`, `Inner::save_to()`, `Inner::saved_baseline_config()`, `Inner::persist_patched_saved()`, `Inner::revert_draft()`, `Inner::reload_from_disk()`, worker dirty-gated `sync_dock_protected` backstop (runs even on `Err`). |

---

## 3. Ownership, Transaction Safety & Recovery (Audit Section 2.A)

### 3.1 Exact Synchronization Contract (`NativeQueue::dock_protection`)
The previous revision (`796f8de`) contained two integration-contract contradictions that are corrected here against `src/platform/native/queue.rs` (lines 235–310):

1. **`NativeMutationGuard` (`try_begin_native_mutation`) is EXCLUSIVELY for native-thread non-dock mutations (e.g., drag-start unsnap restore in `hooks.rs:583`):**
   - `try_begin_native_mutation(hwnd)` checks `if g.protected.contains(&hwnd) { return None; }` and increments `native_busy[hwnd]`. It intentionally **rejects** dock-protected HWNDs.
   - **Dock-owned mutations NEVER call `try_begin_native_mutation`.** Dock mutations run exclusively on the single authoritative `zoneflow-worker` thread, serialized per HWND by `DockOwnershipRegistry` + `PendingMoveQueue`.
2. **`try_claim_dock_protected(hwnd)` vs. `is_dock_protected(hwnd)`:**
   - `try_claim_dock_protected(hwnd)` (`queue.rs:253`) is a **mutating** worker-thread pre-claim: if `native_busy[hwnd] == 0`, it atomically inserts `hwnd` into `g.protected` and returns `true`; if a native-thread non-dock mutation is currently running on `hwnd`, it returns `false` without blocking so the worker can defer claiming `hwnd` without stalling unrelated commands.
   - `is_dock_protected(hwnd)` (`queue.rs:267`) is the **read-only** O(1) query used by native hooks, Auto-Snap (`hooks.rs:489`), and drag-start restore (`hooks.rs:557`) to skip dock-owned HWNDs. It is **never** replaced by `try_claim_dock_protected`.

### 3.2 Complete Transaction State Machine & Invariants

```text
                       ┌──────────────────────────┐
                       │           Idle           │ (No HWND bound to slot)
                       └────────────┬─────────────┘
                                    │ Attach / AutoReattach / LaunchMatched
                                    ▼
                       ┌──────────────────────────┐
        ┌─────────────▶│         Pending          │ (try_claim_dock_protected + tentative
        │              │ (Active in MoveQueue)    │  claim in Registry; OriginalWindowState
        │              └──┬──────────┬─────────┬──┘  captured once; async move issued)
        │                 │          │         │
  Relayout /        Full-State  Timeout /   Confirmed
  Resize /          Verify OK   Hung /      !IsWindow /
  Latest-Intent     (frame +    Partial     Min-Size
  Coalesce          show +      Failure     Reject
        │           topmost)         │         │
        │                 │          │         ▼
        │                 ▼          │  ┌────────────────┐
        │        ┌────────────────┐  │  │   Releasing    │ (Restore OriginalWindowState
        ├────────│     Active     │  │  │ (Tracked in    │  or saved_floating_rect via
        │        │ (Committed     │  │  │  MoveQueue)    │  PendingMoveQueue; ownership
        │        │  if reserved)  │  │  └───────┬────────┘  kept until verified/gone)
        │        └────────┬───────┘  │          │
        │                 │          │   Full-State Restore OK
        │           Detach / Disable /   or Confirmed !IsWindow
        │           Drag-to-Undock /            │
        │           Slot Deleted                ▼
        │                 │             ┌────────────────┐
        │                 └────────────▶│    Released    │──▶ Idle
        │                            │  └────────────────┘
        │                            ▼ (Deadline 600 ms / Hung / Unresolved)
        │                 ┌────────────────────────┐
        │   User Retry /  │      Quarantined       │ (Ownership RETAINED indefinitely
        └───Reconcile─────┤ (Protected from Tiling │  while OS mutations may be in-flight;
            OK or         │  and Auto-Snap; NO     │  NO Force Unmanage; released ONLY on
            !IsWindow     │  phantom reservation)  │  verified settle or confirmed !IsWindow)
                          └────────────────────────┘
```

### 3.3 Mandatory Safety Rules (No Force Unmanage, Ordered Transactions)
- **Full-State Verification:** A `PendingMove` completes only when `ObservedWindowState` matches expected DWM visible frame (within `±1 px`), expected show-state (`SW_SHOWNORMAL` / `SW_SHOWMAXIMIZED` / `SW_SHOWMINIMIZED`), and expected `WS_EX_TOPMOST`.
- **Transaction-ID-Guarded Cleanup:** All queue transitions (`finish_active`, `reconcile_quarantined`, `clear_if_identity_gone`, `clear_for_tx`) require matching `(hwnd, tx_id)` so stale ticks or superseded outcomes can never clear a newer transaction.
- **No Unsafe "Force Unmanage" (Removed):** Stage 1 **forbids** releasing quarantined ownership while earlier asynchronous OS mutations remain unresolved and `IsWindow(hwnd)` is still true. Releasing ownership prematurely would allow Auto-Snap or tiling to race a still-queued Win32 move or un-restored window. Quarantined ownership exits **only** via:
  1. **Observed full-state reconciliation** for that `tx_id` (`reconcile_quarantined`),
  2. **Confirmed window destruction** (`IsWindow(hwnd) == false`, distinct from transient query errors — see Section 5.3), or
  3. **User-triggered Retry** (re-issues a serialized attach or restore under a new `tx_id` in `PendingMoveQueue`, retaining ownership until that transaction verifies or the window is destroyed).
- **Rapid Transitions, Cancellation & Rollback Ordering:**
  - `PendingMoveQueue::enqueue` serializes per-HWND operations: at most one active mutation runs per HWND, while the newest intent replaces `queued_latest`.
  - Canceling a `Pending` attach queues an ordered `Releasing` rollback to the already-captured `OriginalWindowState` (never overwriting `OriginalWindowState` with mid-transition coordinates).
  - Re-attaching during `Releasing` queues a new attach intent while preserving the original `OriginalWindowState`.
- **Safe Bounded Shutdown (`restore_on_exit`):**
  - If `dock.restore_on_exit == true`, `zoneflow-worker` executes `ShutdownDockRelease` within a strict **1,500 ms total budget** (250 ms per-window verification cap, well inside `screenlayout.rs`'s 15 s worker join timeout).
  - Responsive docks (`!is_hung_window(hwnd)` and confirmed live) receive `restore_window_state_async` (restoring `OriginalWindowState` or `saved_floating_rect` per slot preference, plus original topmost state) and are verified up to their slice.
  - Hung or still-unresponsive windows are **never blocked on** and **never falsely reported as restored**: worker logs a structured `tracing::warn!` (`slot_id`, `exe_path`, `reason = "hung_window" | "shutdown_budget_exhausted"`) and exits cleanly.
  - If `dock.restore_on_exit == false`, ZoneFlow releases internal tracking and exits immediately without moving docked windows.

---

## 4. Coordinated Multi-Dock Geometry & Reservations (Audit Section 2.B)

### 4.1 Internal Reserved Area vs. Windows System-Wide AppBar
Stage 1 implements a **ZoneFlow-internal reserved area** (`core::dock::effective_work_area()`), **not** a system-wide `SHAppBarMessage` AppBar ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shappbarmessage)) or `SPI_SETWORKAREA` mutation. This is crash-safe (no orphaned OS dead zones if killed), avoids global `WM_SETTINGCHANGE` storms across all desktop apps, and works generically for arbitrary third-party windows. *Limitation:* Native OS maximize (`Win+Up`) on unmanaged third-party apps still uses OS `raw_work_area()`; users who want a dock above natively maximized windows enable per-slot `always_on_top: true`.

### 4.2 Optional Reserved Space (`reserve_space: bool`)
Space reservation is **independent of docking**:
- **Reserved docks (`reserve_space: true`, default):** Subtract their validated strip (+ inter-dock/outer `gap_px`) from `raw_work_area()` to form the single authoritative `effective_work_area()`. Tiling, retile, Auto-Snap, and Snap Assist operate strictly inside `effective_work_area()`.
- **Non-reserved docks (`reserve_space: false`):** Dock cleanly to their configured screen edge with their configured dimensions, `gap_px`, and `always_on_top`, **without** subtracting from `effective_work_area()` and **without** failing the `480×320` tiling floor check. Non-reserved docks still receive full ownership protection (`DockOwnershipRegistry`) so tiling/Auto-Snap never overwrite them.
- **Coexistence on the same edge:** Reserved docks allocate strips first from `raw_work_area()` (horizontal-first corners: `Top`/`Bottom` span full width, `Left`/`Right` span between `Top` and `Bottom`; same-edge reserved docks stack inward by `slot_order` with `gap_px`). Non-reserved docks compute their edge strip independently against `raw_work_area()` without displacing reserved strips or shrinking `effective_work_area()`; if two non-reserved docks target the same edge, they stack inward cleanly with `gap_px` (preventing overlap) without altering `effective_work_area()`.

### 4.3 Atomic Whole-Layout Solver, Coordinated Relayout & Partial-Failure Rollback
1. **Whole-Layout Pre-Validation (`core::dock::solve_dock_layout`):**
   - Whenever any dock is attached, resized, moved to another edge, toggled (`reserve_space`), or removed, `solve_dock_layout(raw_work_area, &active_slots)` computes the **complete proposed geometry for every active dock from scratch from `raw_work_area()`** (eliminating progressive shrinking by construction).
   - Validates the **entire** proposed layout *before* dispatching any Win32 placement: zero overlapping reserved strips, zero overlap with `effective_work_area()`, every strip within `raw_work_area()`, and `effective_work_area()` ≥ `MIN_EFFECTIVE_W (480)` × `MIN_EFFECTIVE_H (320)`.
   - If the proposed layout violates the floor:
     - **New attach / enable:** Reject the triggering slot cleanly (`Blocked (Work Area Floor)`) with zero mutations to existing docks.
     - **Interactive resize:** Clamp the resized slot's extent to the maximum legal value that preserves the `480×320` floor and non-overlap.
     - **Display shrink (`WM_DISPLAYCHANGE` / `WM_SETTINGCHANGE`):** Recompute percentage docks proportionally first, clamp pixel docks down to `min_size_px`, and if the floor is still violated, detach the lowest-priority (highest `slot_order`) reserved dock(s) with status `Detached (Display Too Small)`.
2. **Coordinated Relayout & Partial-Failure Recovery:**
   - Adding/resizing a `Top`/`Bottom` reserved dock changes the vertical span of `Left`/`Right` reserved docks; resizing an outer same-edge dock shifts inner same-edge docks. `solve_dock_layout` identifies the minimal changed subset and dispatches coalesced `PendingMove` updates for all affected slots.
   - Reservations are committed **only** after `read_visible_frame()` passes `validate_dock_reservation()` (`OutsideReservedStrip`, non-overlap, floor).
   - **Partial-failure rollback:** If a coordinated relayout updates `[Slot A, Slot B]` and Slot B fails (hung, UIPI, or app-enforced `WM_GETMINMAXINFO` min-size violation that breaches the floor):
     - Slot B's reservation is **never committed** (preventing phantom reservations) and Slot B rolls back to its prior state/original bounds.
     - `solve_dock_layout` immediately re-runs with only the verified healthy set (excluding Slot B) and dispatches a follow-up relayout for any dependent slot (e.g., `Left`/`Right` docks reclaim the corner if a `Top` dock failed), keeping `effective_work_area()` 100% consistent with actual landed windows.
3. **App-Enforced Minimum Sizes (`WM_GETMINMAXINFO`):**
   - If a window's landed DWM visible frame exceeds its requested strip thickness:
     - Re-run `solve_dock_layout` with the app's actual landed dimension (if `allow_min_size_expand: true`, capped by slot `max_size_px`). If the whole layout still satisfies non-overlap and `480×320`, commit the actual landed reservation (`Status::ClampedByApp`).
     - Otherwise, reject cleanly (`Blocked (Min Size)`), roll back to `OriginalWindowState`, and never commit a phantom reservation.

---

## 5. Win32 Correctness & Genuine OS Limitations (Audit Section 2.C)

### 5.1 Asynchronous Win32 Placement Caveats (Microsoft Learn Grounded)
- **`SetWindowPos` + `SWP_ASYNCWINDOWPOS`** ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowpos)):
  - **Exact OS Contract:** Posts the request asynchronously **only when the calling thread and the target window's thread are attached to different input queues**. If input queues are shared or attached (e.g., same thread or `AttachThreadInput`), `SetWindowPos` executes synchronously.
  - **Stage 1 Handling:** `zoneflow-worker` never shares a window/input queue with third-party apps (and never calls `AttachThreadInput`), and `is_hung_window(hwnd)` is checked before every mutation. Nevertheless, Stage 1 explicitly documents that `SWP_ASYNCWINDOWPOS` is **not an unconditional kernel non-blocking guarantee** under externally attached input queues.
- **`SetWindowPlacement` + `WPF_ASYNCWINDOWPLACEMENT`** ([`SetWindowPlacement`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowplacement), [`WINDOWPLACEMENT`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-windowplacement)):
  - Same unattached-thread condition applies.
  - **Coordinate-Space Correctness:** `WINDOWPLACEMENT.rcNormalPosition` is in **workspace coordinates** (relative to the monitor work area, not screen coordinates, and subject to process DPI awareness), whereas `DWMWA_EXTENDED_FRAME_BOUNDS` and `SetWindowPos` use **screen pixel coordinates**. Stage 1 never mixes these spaces: `OriginalWindowState` stores the raw `WINDOWPLACEMENT` returned by `GetWindowPlacement` for lossless restoration via `SetWindowPlacement`, while dock strip geometry and `saved_floating_rect` use screen-pixel DWM visible bounds converted via `compute_outer_for_visible`.
- **`ShowWindowAsync`** ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-showwindowasync)): Posts show-state transitions asynchronously; verified via `ObservedWindowState` before reporting completion.

### 5.2 WinEvent Hook Registrations, Reentrancy & Overlay Message Routing
Verified directly against `src/platform/native/hooks.rs` (lines 41–84, 334–435) and `src/platform/native/mod.rs` (lines 592–669):
1. **Store-Only Reentrancy-Safe Callbacks (`SetWinEventHook`):**
   - Per Microsoft Learn ([`SetWinEventHook`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwineventhook)), `WINEVENT_OUTOFCONTEXT` delivers events asynchronously on `zoneflow-native`'s message loop, and nested/reentrant invocations can occur if a callback pumps messages or invokes Win32 APIs.
   - Stage 1 preserves `hooks.rs`'s existing `WIN_EVENT_GUARD` (`Cell<bool>`) + store-only `win_event_proc`: **zero Win32 calls, zero mutex locks, zero message pumping** inside the callback — only an O(1) thread-local `DOCK_TRACKED_HWNDS` check for geometry events and a bounded `Vec` push.
2. **Actual Hook Registrations (Exact Delta From `da400a1`):**
   - Currently at `da400a1`, `NativeLoop` registers **only two** hooks: `EVENT_OBJECT_SHOW` (gated by `auto_snap_enabled`) and `EVENT_SYSTEM_MOVESIZESTART` (gated by `restore_unsnap_size`).
   - Stage 1 extends `NativeLoop` with **strictly gated** lifecycle/geometry hooks (installed **only** when `dock.enabled` and ≥1 slot is active or armed for auto-reattach; unhooked immediately when 0 slots need them):
     - Shared `EVENT_OBJECT_SHOW` (installed when `auto_snap_enabled || dock_watching_show`).
     - Shared `EVENT_SYSTEM_MOVESIZESTART` (installed when `restore_unsnap_size || dock_has_active`).
     - New dock lifecycle hooks (installed only when `dock_has_active`): `EVENT_SYSTEM_MOVESIZEEND`, `EVENT_SYSTEM_MINIMIZESTART..=EVENT_SYSTEM_MINIMIZEEND`, `EVENT_OBJECT_DESTROY`.
     - New dock geometry hook (installed only when `dock_has_active`): `EVENT_OBJECT_LOCATIONCHANGE`, **pre-filtered inside `win_event_proc`** against thread-local `DOCK_TRACKED_HWNDS` into a separate bounded geometry buffer so unrelated desktop windows are dropped in < 1 µs and never evict lifecycle events.
3. **Overlay Window Lifetime & Broadcast/DPI Routing:**
   - `hidden` (`src/platform/native/mod.rs:593`) is created with `HWND_MESSAGE`. Per Microsoft Learn ([*Window Features*](https://learn.microsoft.com/en-us/windows/win32/winmsg/window-features)), message-only windows **do not receive broadcast messages** (`WM_DISPLAYCHANGE`, `WM_SETTINGCHANGE`) or `WM_DPICHANGED`.
   - `overlay` (`src/platform/native/mod.rs:616`, `overlay_wndproc` in `src/platform/native/overlay.rs`) **is** a top-level `WS_POPUP` window (`hwndParent = None`) created at `NativeLoop::new()` and kept alive for the entire lifetime of `NativeLoop` until shutdown (`DestroyWindow(overlay)`).
   - Stage 1 handles `WM_DISPLAYCHANGE` ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/gdi/wm-displaychange)), `WM_SETTINGCHANGE` filtered to `SPI_SETWORKAREA` / `"WorkArea"` / null ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/winmsg/wm-settingchange)), and `WM_DPICHANGED` ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/hidpi/wm-dpichanged)) in **`overlay_wndproc`**, updating `overlay` bounds to the fresh `raw_work_area()` and forwarding a coalesced `CommandPayload::DockWorkAreaChanged` to `zoneflow-worker`.

### 5.3 Confirmed Destruction vs. Query Failure & Same-Process HWND Reuse
- **Confirmed Destruction vs. Temporary Query Failure:**
  - `IsWindow(hwnd) == false` is **confirmed window destruction** → safe to clear `DockOwnershipRegistry`, `PendingMoveQueue` (`clear_if_identity_gone`), and `DockReservation`.
  - If `IsWindow(hwnd) == true` but `OpenProcess` / `GetProcessTimes` / `QueryFullProcessImageNameW` / `DwmGetWindowAttribute` fails (e.g., `ERROR_ACCESS_DENIED` due to UIPI, transient handle/DWM error), this is a **query failure**, **NOT** confirmed destruction. Ownership MUST be retained (transitioning to `Quarantined` / `Blocked`) rather than falsely declaring the window gone.
- **Same-Process HWND Reuse (Honest OS Limitation):**
  - 5-field `WindowIdentity` (`hwnd`, `pid`, `process_creation_time`, `exe_path_normalized`, `class_name`) reliably detects cross-process HWND reuse and PID reuse.
  - However, if one long-lived process destroys a window and immediately creates a new window of the identical class receiving the same recycled HWND value *and* `EVENT_OBJECT_DESTROY` was missed, Windows provides no kernel generation counter on HWNDs. Stage 1 treats `WindowIdentity` + `EVENT_OBJECT_DESTROY` as **defensive best-effort validation**, not an absolute guarantee against same-process HWND reuse.

---

## 6. Events, Verification Scheduling & Lifecycle (Audit Section 2.D)

### 6.1 Preventing Verification Starvation Under Sustained Command Traffic
At `da400a1`, `zoneflow-worker` (`src/api/worker.rs:53`) loops on `while let Ok(cmd) = rx.recv()`. Simply switching to `rx.recv_timeout(remaining)` and only stepping `PendingMoveQueue` on `Timeout` would **starve** verification deadlines whenever GUI or native commands arrive faster than 30 ms.

**Stage 1 Starvation-Free Worker Loop:**
1. Compute `next_verify_at: Option<Instant>` from `PendingMoveQueue` (30 ms for active moves; 1 s → 2 s → 5 s bounded backoff for quarantined moves; `None` when empty).
2. When `next_verify_at` is `None`, block indefinitely on `rx.recv()` (**0 idle wakeups**).
3. When `next_verify_at` is `Some(deadline)`, wait via `rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))`.
4. **On EVERY loop iteration — both after processing a command AND on timeout** — check `if next_verify_at.is_some_and(|t| Instant::now() >= t)` and run `step_dock_verifications(&mut inner, &notifier)`. This guarantees 30 ms verify ticks and 600 ms deadlines cannot starve under sustained command traffic.

### 6.2 Split Event Lanes, Overflow Recovery & Out-of-Band Ownership Sync
- **Out-of-Band Ownership Sync:** Preserves Stage 0's `NativeQueue::dock_protection` (independent short-locked mutex) + worker `sync_dock_protected` backstop — completely immune to FIFO queue overflow.
- **Split Native Event Lanes (`src/platform/native/hooks.rs`):**
  1. **Geometry lane (`WIN_EVENT_GEOMETRY_PENDING`, cap 512):** `EVENT_OBJECT_LOCATIONCHANGE` only, pre-filtered against thread-local `DOCK_TRACKED_HWNDS`, collapsed to latest-only per HWND on drain. Overflow drops oldest geometry entries and sets `geometry_overflowed = true`.
  2. **Lifecycle lane (`WIN_EVENT_LIFECYCLE_PENDING`, cap 512):** `SHOW`, `DESTROY`, `MOVESIZESTART`, `MOVESIZEEND`, `MINIMIZESTART`, `MINIMIZEEND`. Never evicted by geometry storms.
  3. **Bounded Overflow Recovery (`LifecycleOverflowResync`):** If the lifecycle lane or worker command channel overflows, set a coalescing `lifecycle_overflow_resync` flag that dispatches a single `CommandPayload::DockReconcile`. `DockReconcile` inspects **only** the `O(active_and_minimized_slots)` bound HWNDs (`IsWindow`, `IsIconic`, `IsZoomed`, `is_hung_window`, `read_visible_frame`) to recover missed `DESTROY`, `MINIMIZE`, `RESTORE`, or geometry drift — **zero continuous desktop enumeration (`EnumWindows`) and zero permanent polling threads**.
  4. **Missed `SHOW` Recovery:** No continuous polling; missed `SHOW` for an armed `auto_reattach` slot is recovered on explicit user **Attach / Re-scan**, `Apply`, or next `EVENT_OBJECT_SHOW` / `DockWorkAreaChanged`.

### 6.3 Dock vs. Auto-Snap Race Elimination, Ambiguity & Manual Detach Latch
1. **Zero Dock / Auto-Snap Race:**
   - When `EVENT_OBJECT_SHOW` settles (`SHOW_SETTLE = 400 ms` in `hooks.rs:33`), `zoneflow-native` checks `is_dock_protected(hwnd)` first.
   - If `dock_watching_show` is true, instead of sending `AutoSnapWindow` directly, `zoneflow-native` sends a single unified `CommandPayload::WindowShown { hwnd }` to `zoneflow-worker` (when `dock_watching_show` is false, the existing `AutoSnapWindow` path runs unchanged).
   - On `zoneflow-worker` (single-threaded authority), **Dock auto-reattach evaluates first**:
     - If `hwnd` uniquely matches **exactly 1** armed slot (and **0** other armed slots match it, and **0** other live windows match that slot): Dock claims `hwnd` atomically via `try_claim_dock_protected(hwnd)` + `DockOwnershipRegistry`, and Auto-Snap is **skipped**.
     - If `hwnd` matches **> 1 competing slots** OR a slot matches **> 1 candidate windows**: transition affected slot(s) to `Status::Ambiguous { candidates }` / `Status::CompetingSlots`, **never auto-attach**, and skip Auto-Snap for that candidate so the user can pick without the window jumping away.
     - If `hwnd` matches **0** armed dock slots: immediately run existing `auto_snap_window` logic in the same worker turn with zero extra round-trip.
2. **Preventing Unwanted Immediate Reattachment After Explicit User Detach:**
   - Every slot has an ephemeral runtime latch `auto_reattach_suppressed: bool` (default `false`).
   - Explicit user **Detach**, **Drag-to-Undock**, **User Maximize Override**, or **Hotkey/Tray Toggle-Off** sets `auto_reattach_suppressed = true` for that slot — preventing `EVENT_OBJECT_SHOW` or `DockReconcile` from immediately snapping the window back.
   - The latch clears only when: (a) the user explicitly clicks **Attach** / toggles the slot back on, (b) the previously detached window closes (`EVENT_OBJECT_DESTROY`) and a *new* instance later launches (fresh-launch reattach), or (c) ZoneFlow restarts.
3. **Drag-Edge Size Learning vs. Drag-to-Undock & Minimize/Restore:**
   - On `MOVESIZESTART` for a docked HWND, set `in_user_movesize = true` (suspending snap-back).
   - On `MOVESIZEEND`:
     - If anchored to the dock edge and only the inner edge moved (`learn_size_on_drag == true`): clamp to valid bounds, run `solve_dock_layout`, update reservation, optionally retile (`auto_retile_on_dock_change`), and persist via `save_dock_geometry_only()`.
     - If dragged away from the edge by `> drag_undock_threshold_px` (default `48 px`) and `drag_to_undock == true`: release reservation & ownership cleanly, keep the user's new window position (optionally update `saved_floating_rect` if `remember_floating_rect == true`), and set `auto_reattach_suppressed = true`.
   - On `MINIMIZESTART`: suspend `DockReservation` (reclaiming tiling space) while keeping ownership & slot binding (`Status::Minimized`); on `MINIMIZEEND`, re-run `solve_dock_layout` and re-attach.

---

## 7. Configuration, 4-State Semantics & Atomic Persistence (Audit Section 2.E)

### 7.1 Four-State Model (Reusing `Inner` Directly)

| State | Authority in `src/api/state/mod.rs` | Contents |
|---|---|---|
| **Draft** | `Inner::config` (`AppConfig`, tracked in `Inner::history`) | Editable user config including `dock: DockConfig`. |
| **Applied** | `Inner::applied_profile` + `Inner::applied_dock_global` + `Inner::applied_dock_slots: BTreeMap<String, DockSlotConfig>` | **Per-slot** snapshot of what is actually applied live. After a partial `Apply` failure (Slot A succeeds, Slot B fails), Slot A is updated in `applied_dock_slots` while Slot B retains its prior applied entry (or absent). |
| **Saved** | `ScreenLayout.json` on disk, mirrored by `Inner::saved_baseline_config()` | Last explicitly persisted config. |
| **Live Runtime** | `Inner::dock_runtime` (`DockOwnershipRegistry`, `PendingMoveQueue`, committed `DockReservation`s, per-slot `DockSlotStatus`, `OriginalWindowState`, `auto_reattach_suppressed`) | Strictly ephemeral (zero HWNDs/PIDs/tx state ever serialized). |

### 7.2 Apply, Save, Discard, Reload, Undo/Redo & Partial Saves
- **Undo / Redo (`Inner::history`):** Edits to `Draft.dock` push onto existing `Inner::history` (`Snapshot { cfg_json, ... }`). Executing Undo/Redo updates `Draft.dock`; live runtime reconciles when the user clicks **Apply**, keeping Undo/Redo consistent with existing zone/profile behavior.
- **Discard (`revert_draft`):** Resets `Draft` to `Saved` baseline without unexpectedly tearing down live docks unless **Apply** is invoked.
- **Reload (`reload_from_disk`):** Reloads & migrates `ScreenLayout.json`, updates `Draft` and `Saved`, and reconciles `Live Runtime` cleanly (detaching any live slot removed from disk).
- **Backup-Before-Write at EVERY Persistence Entry Point (`src/core/config/io.rs`):**
  - All config writes (`save_config`, `Inner::save`, `Inner::save_to`, `persist_patched_saved`) already flow through **`save_config_to(path, cfg)`** (`io.rs:89`).
  - Place the migration backup guard **directly inside `save_config_to(path, cfg)`**:
    1. If `path` exists on disk and its `schema_version < 3` and `<path>.v2.backup` does **not** exist: read raw bytes from `path`, write atomically to `<path>.v2.backup.tmp`, and `fs::rename` to `<path>.v2.backup`.
    2. **Abort on backup failure:** If creating `<path>.v2.backup` fails for any reason (permissions, disk full, I/O error), `save_config_to` MUST return `Err(...)` immediately **without overwriting `path`**.
    3. Never overwrite an existing `<path>.v2.backup`.
  - `migrate()` (`src/core/config/migrate.rs`) is strictly idempotent (`migrate(migrate(v2)) == migrate(v2)`).
- **Isolated Partial Saves & Unsaved-Slot Guard (`persist_patched_saved`):**
  - Learned drag-edge size (`save_dock_geometry_only`), `saved_floating_rect`, dock hotkeys (`save_hotkey_bindings_only`), and tray enable/disable toggles route through `Inner::persist_patched_saved()`, patching **only** that specific field in `saved_baseline_config()` while updating `Draft` in memory — **never** persisting unrelated unsaved zone/profile/dock draft edits.
  - **Live slot not yet in `Saved`:** If a slot was created in `Draft`, applied live, and drag-resized (or toggled via tray) *before* the user ever clicked **Save**, `saved_baseline_config()` does not contain that `slot_id`. In that case, `persist_patched_saved()` updates `Draft` and `applied_dock_slots` in memory **only** and skips writing to disk (`SkippedUnsavedSlot`), preventing silent persistence of an unsaved slot or partial draft.

---

## 8. Feature Completeness Comparison vs. Original Plan (`da400a1`) (Audit Section 2.F)

Every Stage 1 capability from the original plan (`da400a1`) is preserved and accounted for below — zero silent removals:

| Capability (Original Plan @ `da400a1`) | Status in Revised Stage 1 Plan | Schema / Runtime Representation |
|---|---|---|
| Optional reserved space (`reserve_space`) | **Restored & Enhanced** | `DockSlotConfig::reserve_space: bool` (default `true`); full reserved vs. non-reserved geometry contract (Section 4.2). |
| Always on top (`always_on_top`) | **Included** | `DockSlotConfig::always_on_top: bool` (default `false`); verified via `ObservedWindowState`. |
| Configurable dock dimensions & gaps | **Included** | `size_value`, `size_unit` (`Px` \| `Percent`), `min_size_px`, `max_size_px`, per-slot `gap_px` + global defaults. |
| Drag-edge size learning (`learn_size_on_drag`) | **Restored** | `DockSlotConfig::learn_size_on_drag: bool` (default `true`); persisted via `save_dock_geometry_only()`. |
| Remembered floating geometry | **Restored** | `remember_floating_rect: bool` + `saved_floating_rect: Option<RectDto>` (screen DWM visible bounds); persisted via `save_dock_geometry_only()`. |
| Automatic retiling preference | **Restored** | `DockConfig::auto_retile_on_dock_change: bool` (default `true`). |
| Restore-on-exit preference | **Restored** | `DockConfig::restore_on_exit: bool` (default `true`); bounded 1,500 ms shutdown with safe hung-window skipping. |
| Running-window selection & app launching | **Included** | Reuses `PickerState` + `platform/launcher.rs` (`exe_path`, `launch_args`, `working_dir`, `launch_mode`). |
| Automatic reattachment & ambiguity resolution | **Included & Hardened** | `auto_reattach: bool`, `title_contains`, `class_name`, `Status::Ambiguous`, `Status::CompetingSlots`, `auto_reattach_suppressed` manual-detach latch. |
| Drag-to-undock | **Included** | `drag_to_undock: bool` + `drag_undock_threshold_px` (default `48 px`). |
| Configurable hotkeys & tray controls | **Included** | `"dock_toggle_all"`, `"dock_toggle:<slot_id>"` (`action_for_name`), tray `"dock:<slot_id>"` (`MenuId`). |
| Complete native GPUI Dock page | **Included** | `View::Dock` (`src/gui/dock/`) using `gpui_kit` + `ActiveTheme`; simple basic controls, collapsible Advanced panel, runtime status badges & recovery controls. |
| `make_room`, `hide_with_target`, `TargetApp` | **Explicitly Deferred → Stage 2** | App-to-app docking; intentionally excluded from Stage 1 to avoid premature complexity. |
| `zoneflow-web.exe`, `web_profile_id`, GMcp preset | **Explicitly Deferred → Stage 3** | WebView2 companion (`companion/` crate); plugs into generic Stage 1/2 engine later without changing Stage 1 contracts. |

---

## 9. Package & Dependency Verification (Audit Section 3)

Verified directly against `Cargo.toml` at `da400a1` (**zero new dependencies in `[dependencies]` or `[dev-dependencies]`**):

| Installed Crate & Version | Enabled Features | Stage 1 Usage & Verdict |
|---|---|---|
| `windows = "0.62"` | `Win32_Foundation`, `Win32_UI_WindowsAndMessaging`, `Win32_UI_Accessibility`, `Win32_UI_Shell`, `Win32_System_Threading`, `Win32_System_JobObjects`, `Win32_Graphics_Dwm`, `Win32_Graphics_Gdi`, `Win32_System_SystemInformation`, `Win32_UI_Input_KeyboardAndMouse`, `Win32_System_Registry`, `Win32_System_LibraryLoader`, `Win32_Security`, `Win32_System_DataExchange`, `Win32_System_Memory`, `Win32_System_Ole`, `Win32_System_Com`, `Win32_Storage_FileSystem` | **Retain.** Covers 100% of Stage 1 Win32 APIs (hooks, DWM bounds, async placement, process times, job launcher, display/DPI messages, CPU timing via `GetProcessTimes`). *(Memory RSS benchmarks read working set via PowerShell/OS counters or `GlobalMemoryStatusEx` without adding crates or extra `windows` features.)* |
| `gpui-kit = "=1.0.0"` (opt `gui`) | Default | **Retain.** Powers native `View::Dock` with existing theme tokens and components. |
| `serde = "1"` (`derive`) + `serde_json = "1"` | Default | **Retain.** Schema v3 config, migration, Undo/Redo snapshots, IPC DTOs. |
| `global-hotkey = "0.11"` | Default | **Retain.** Extends `action_for_name` with `"dock_toggle:"` prefix. |
| `tray-icon = "0.28"` | Default | **Retain.** Extends `MenuId` with `"dock:"` prefix. |
| `tokio = "1.54.1"` | `macros`, `sync` only | **Retain strictly without `rt`/`time`.** Single deterministic worker thread remains intact. |
| `tracing = "0.1"`, `tracing-subscriber = "0.3"`, `tracing-log = "=0.2.0"` | Default / opt `gui` | **Retain.** Structured diagnostics for transactions, quarantine, and shutdown budgets. |

**No new crates are justified or required:** no async runtime, no SQLite/DB, no event bus, no extra window-management crate, and no `criterion` dev-dependency.

---

## 10. Stage 1 Implementation Plan — 7 Dependency-Ordered Work Packages (Audit Section 4)

Each work package is independently testable and carries its own audit gate before the next package starts.

### WP-1: Configuration Schema v3 & Idempotent Migration
- **Source Files:** `src/core/config/schema.rs`, `src/core/config/dock.rs` (new), `src/core/config/migrate.rs`, `src/core/config/io.rs`.
- **Reused Functions:** `migrate()`, `save_config_to()`, `load_config_from()`, `AppConfig::validate()`.
- **Invariants:** `SCHEMA_VERSION = 3`; `DockConfig::default().enabled == false`; backup-before-write lives inside `save_config_to()` and **aborts** the write if `.v2.backup` creation fails; `migrate()` is idempotent; zero runtime HWNDs/tx state in schema.
- **Scope:** `DockConfig` (`enabled`, `auto_retile_on_dock_change`, `restore_on_exit`, `drag_undock_threshold_px`, `slots`), `DockSlotConfig` (all Section 8 fields), validation & clamping (max 8 slots, unique IDs, valid bounds).
- **Failure & Recovery:** Backup I/O failure aborts v3 write preserving original v2 file untouched; corrupt JSON continues to preserve `.json.bad` / `.json.bad.read`.
- **Regression Tests:** v2→v3 round-trip, idempotency, `.v2.backup` creation & no-clobber, backup-failure abort test, default no-dock parity, validation boundary tests.
- **Exit Criteria & Audit Gate:** All config tests + `tests/layer_boundaries.rs` green; zero Win32/GPUI imports in `src/core/config/`.

### WP-2: Transaction Coordinator, Quarantine & Ownership Recovery
- **Source Files:** `src/core/dock.rs`, `src/api/state/mod.rs`, `src/api/dock.rs` (new), `src/api/worker.rs`.
- **Reused Functions:** `DockOwnershipRegistry`, `PendingMoveQueue` (`enqueue`, `finish_active`, `reconcile_quarantined`, `clear_if_identity_gone`, `clear_for_tx`), `PendingMove::with_expected_state`, `ObservedWindowState`, `Inner::claim_dock_tentative`, `Inner::release_dock_slot`, `Inner::release_dock_hwnd`, `sync_dock_protected`, `NativeQueue::try_claim_dock_protected`, `capture_window_state`, `restore_window_state_async`, `verify_window_identity`, `is_hung_window`.
- **Invariants:** Dock mutations NEVER call `try_begin_native_mutation`; `try_claim_dock_protected` used only for worker claim; `is_dock_protected` used for read-only checks; no Force Unmanage; `Quarantined` ownership released only on verified settle or confirmed `!IsWindow`; starvation-free worker verification loop (checks `next_verify_at` after every command AND on timeout; sleeps indefinitely when empty).
- **Scope:** Transactional attach/detach/cancel/rollback/retry state machine, `OriginalWindowState` preservation across rapid transitions, confirmed-destruction vs query-failure distinction.
- **Failure & Recovery:** Timeout/hung → `Quarantined` (ownership retained, zero phantom reservations); UIPI/query failure while `IsWindow == true` → retains ownership / `Blocked(ElevatedWindow)`; confirmed `!IsWindow` → `clear_if_identity_gone` + `Idle`.
- **Regression Tests:** State-machine matrix, `NativeMutationGuard` vs `try_claim_dock_protected` concurrency test, stale `tx_id` rejection, rapid attach→detach→attach `OriginalWindowState` preservation, starvation test under 500 rapid commands, query-failure-is-not-destruction test.
- **Exit Criteria & Audit Gate:** All coordinator & worker tests green; zero idle timer wakeups verified.

### WP-3: Coordinated Multi-Dock Geometry & Reservation Engine
- **Source Files:** `src/core/dock.rs`, `src/api/dock.rs`, `src/api/state/mod.rs`, `src/platform/win32/mover.rs`.
- **Reused Functions:** `effective_work_area()`, `validate_dock_reservation()`, `rects_overlap()`, `rect_contained_in()`, `rect_within_tolerance()`, `compute_outer_for_visible()`, `read_visible_frame()`, `Inner::raw_work_area()`, `Inner::effective_work_area()`.
- **Invariants:** `solve_dock_layout()` computes complete multi-dock geometry from `raw_work_area()` and pre-validates the full layout before dispatch; reserved docks enforce `480×320` floor with horizontal-first corners and inward same-edge stacking; non-reserved docks never shrink `effective_work_area()`; post-landed `validate_dock_reservation()` gates every reservation commit.
- **Scope:** Multi-dock coordinated relayout, reserved vs. non-reserved handling, interactive resize clamping, app min-size auto-fit vs. reject, display-shrink cascading clamp/detach, partial-failure rollback & dependent-slot relayout.
- **Failure & Recovery:** Partial relayout failure rolls back failed slot without committing reservation and re-layouts dependent slots against the verified committed set.
- **Regression Tests:** 4-edge corner & same-edge stacking tests, reserved + non-reserved coexistence tests, repeated relayout zero-shrink invariance, multi-dock partial-failure rollback tests, min-size auto-fit vs reject, display-shrink cascading detach.
- **Exit Criteria & Audit Gate:** 100% pure geometry & coordinator tests pass; zero duplicate work-area math anywhere in `src/`.

### WP-4: Native Events, Win32 Routing & Lifecycle Integration
- **Source Files:** `src/platform/native/overlay.rs`, `src/platform/native/hooks.rs`, `src/platform/native/queue.rs`, `src/platform/native/mod.rs`, `src/platform/launcher.rs`, `src/api/dock.rs`, `src/api/worker.rs`.
- **Reused Functions:** `overlay_wndproc`, `WIN_EVENT_GUARD`, `win_event_proc`, `NativeQueue::is_dock_protected`, `NativeQueue::try_begin_native_mutation`, `ShowDebounce`, `ScriptLaunch` / launcher, `verify_window_identity`.
- **Invariants:** `win_event_proc` stays strictly store-only (0 Win32 calls, 0 locks); split geometry/lifecycle lanes with thread-local `DOCK_TRACKED_HWNDS` pre-filtering; `WM_DISPLAYCHANGE`/`WM_SETTINGCHANGE`/`WM_DPICHANGED` routed via top-level `overlay_wndproc`; unified `WindowShown` eliminates Dock-vs-Auto-Snap races; `auto_reattach_suppressed` prevents immediate reattach after explicit detach; zero auto-selection on ambiguous candidates or competing slots; zero new threads or continuous desktop scanning.
- **Scope:** Gated lifecycle/geometry hook registration, `LifecycleOverflowResync` bounded recovery, drag-edge learn vs. drag-to-undock, minimize-suspend / restore, maximize-override detach, running-window & launch matching.
- **Failure & Recovery:** Queue overflow triggers bounded `O(active_slots)` `DockReconcile`; missed `DESTROY`/`MINIMIZE` recovered on reconcile/apply; elevated/hung/unsupported windows classified without stalling hooks.
- **Regression Tests:** Split-lane overflow & `LifecycleOverflowResync` tests, Dock-vs-Auto-Snap race/precedence tests, competing-slots & ambiguous-candidates tests, manual-detach latch test, drag-learn vs drag-undock tests, minimize/restore/maximize lifecycle tests, zero-hook-when-disabled test.
- **Exit Criteria & Audit Gate:** Native hook & lifecycle tests pass; verified `overlay_wndproc` handles display/DPI/taskbar messages; zero Win32 calls inside `win_event_proc`.

### WP-5: Persistence Isolation, Partial Saves & Bounded Shutdown
- **Source Files:** `src/api/state/mod.rs`, `src/api/dock.rs`, `src/api/worker.rs`, `src/bin/screenlayout.rs`.
- **Reused Functions:** `Inner::history`, `Inner::save()`, `Inner::revert_draft()`, `Inner::reload_from_disk()`, `Inner::saved_baseline_config()`, `Inner::persist_patched_saved()`, `save_config_to()`, `restore_window_state_async()`, `join_with_timeout()`.
- **Invariants:** Explicit 4-state separation with per-slot `applied_dock_slots`; `save_dock_geometry_only()` and tray/hotkey partial saves never persist unrelated unsaved drafts and skip disk writes for slots not yet in `Saved`; zero per-event disk writes; shutdown respects `restore_on_exit` and 1,500 ms total / 250 ms per-window budget.
- **Scope:** Per-slot applied tracking, partial-Apply reporting, Undo/Redo/Discard/Reload runtime reconciliation, `save_dock_geometry_only()` (learned extent + `saved_floating_rect`), startup restoration (`auto_attach_on_startup` / `auto_launch_on_startup`), bounded `ShutdownDockRelease`.
- **Failure & Recovery:** Disk write / backup failure surfaces error without corrupting `Saved`; hung windows on shutdown logged with `tracing::warn!` and skipped cleanly.
- **Regression Tests:** Partial-Apply per-slot state test, partial-save draft isolation test, unsaved-slot partial-save skip test, Undo/Redo/Discard/Reload matrix, deleted/disabled slot cleanup, bounded shutdown with hung window test.
- **Exit Criteria & Audit Gate:** All persistence & shutdown tests green; zero disk writes during drag/move/verify ticks.

### WP-6: Native GPUI Dock Page, Hotkeys & Tray Integration
- **Source Files:** `src/core/contracts/ui.rs`, `src/core/contracts/hotkeys.rs`, `src/platform/system/mod.rs`, `src/gui/shell/mod.rs`, `src/gui/dock/mod.rs` (plus focused submodules), `src/gui/hotkeys/mod.rs`.
- **Reused Functions:** `action_for_name()`, `System` tray menu builder (`MenuId` prefix routing), `PickerState`, `ActiveTheme` / `CanvasTokens`, `gpui_kit` controls, `DirtyIntent` / `DirtyOutcome`.
- **Invariants:** Zero `std::fs` and zero Win32 in `src/gui/`; 100% of Stage 1 `DockConfig` / `DockSlotConfig` fields configurable in UI; basic controls clean, advanced controls collapsible; no full GUI refreshes on geometry ticks (only on actual state transitions).
- **Scope:** `View::Dock` sidebar tab, global dock controls + `effective_work_area()` readout, slot cards (edge, px/%, reserve_space, target picker/launcher, attach/detach, status badge + ambiguity picker + retry/release controls, collapsible advanced settings), `"dock_toggle_all"` & `"dock_toggle:<slot_id>"` hotkeys, tray `"dock:<slot_id>"` toggles.
- **Failure & Recovery:** Ambiguous window & competing-slot selectors in UI; hotkey conflicts reuse `HotkeyFailures`; error banners for backup/save/elevation/min-size failures.
- **Regression Tests:** GPUI render/state tests, hotkey & tray prefix routing tests, `tests/layer_boundaries.rs`.
- **Exit Criteria & Audit Gate:** `cargo test --features gui` and `cargo clippy --all-targets -- -D warnings` green; zero layer violations.

### WP-7: End-to-End Real-Windows Regression & Performance Verification
- **Source Files:** `tests/dock_e2e_win32.rs`, `tests/dock_benchmarks.rs`.
- **Reused Functions:** Public `api`, `platform::win32`, `core::dock` test harnesses (`REAL_WINDOW_TEST_LOCK`, `pump_messages()`, `wait_until()`).
- **Invariants:** Green CI alone is **not** sufficient; all Section 11 real-Windows tests and benchmarks must be executed and verified on a live Windows 11 desktop.
- **Exit Criteria & Audit Gate:** 100% of Section 11 test matrix and benchmark thresholds recorded and passing with zero no-dock regressions.

---

## 11. Final Verification Matrix & Performance Benchmarks (Audit Sections 2.G & 5)

### 11.1 Mandatory Verification Test Matrix
1. **Dock ownership & `NativeMutationGuard` interaction:** Concurrent native drag-start restore (`try_begin_native_mutation`) vs. worker dock claim (`try_claim_dock_protected`), verifying non-blocking deferral and zero interleaving.
2. **Stale transactions & unresolved async operations:** Out-of-order/stale `tx_id` verification ticks rejected; `PendingMove` never completes until frame + show-state + topmost all match.
3. **Quarantine & safe shutdown:** Frozen target enters `Quarantined` at 600 ms with ownership retained and zero phantom reservation; shutdown completes ≤ 1,500 ms, restores responsive docks, logs & skips hung dock.
4. **Multi-dock partial failures & rollback:** Coordinated relayout across 3 docks where 1 fails min-size/hang rolls back only the failed dock and re-layouts dependent docks cleanly.
5. **Reserved & non-reserved docks:** Coexistence on same and perpendicular edges; non-reserved docks never alter `effective_work_area()` or trigger floor errors.
6. **Ambiguous windows & competing slots:** Multiple matching windows → `Status::Ambiguous`; multiple armed slots matching 1 window → `Status::CompetingSlots`; zero auto-selection.
7. **Missed lifecycle events & queue overflow:** 2,000 `LocationChange` storm overflows only geometry lane; lifecycle overflow triggers single bounded `DockReconcile` repairing missed `DESTROY`/`MINIMIZE`.
8. **Verification starvation under sustained traffic:** 500 continuous commands at 2 ms intervals while a `PendingMove` is active; verify tick fires on schedule and completes well within 600 ms.
9. **Real cross-thread & hung Windows apps:** Real separate-thread Win32 windows across all 4 edges (attach, resize, drag-learn, drag-undock, restore) + frozen-pump window test.
10. **DPI, taskbar & display changes:** Simulated/real `WM_DISPLAYCHANGE`, `WM_SETTINGCHANGE` (`SPI_SETWORKAREA`), and `WM_DPICHANGED` via `overlay_wndproc` → `DockReconcile` + `effective_work_area()` update.
11. **Migration & partial-save failures:** v2→v3 `.v2.backup` creation, backup-failure abort, `save_dock_geometry_only()` draft isolation, unsaved-slot skip.
12. **No-dock regression suite:** Full existing tiling, Auto-Snap, Snap Assist, profile, hotkey, and tray suite with `dock.enabled = false`.

### 11.2 Reproducible Performance Benchmarks & Preserved Thresholds
Executed via `cargo test --release --test dock_benchmarks -- --ignored --nocapture` (zero external crates). Preserves all realistic targets from the original plan (`da400a1`) and adds idle/memory/shutdown thresholds:

| Benchmark | Method | Acceptance Threshold |
|---|---|---|
| `effective_work_area()` + `solve_dock_layout()` | 10,000 iterations, ≤ 8 active slots (`Instant`) | **< 5 µs** median *(preserved from original plan)* |
| `win_event_proc` fast-path push | 10,000 synthetic callbacks (0 locks, 0 Win32) | **< 1 µs** median *(preserved from original plan)* |
| Untracked `LOCATIONCHANGE` storm drain | 1,000 untracked events | **< 200 µs**, 0 worker commands *(preserved from original plan)* |
| Tracked `LOCATIONCHANGE` coalescing | 500 events for 1 tracked HWND | Collapses to **1** worker command (≥ 99% coalesced) *(preserved)* |
| Worker latency (active docks / hung target) | 1,000 commands during resize + 100 during hung dock | p50 **≤ 0.5 ms**, p99 **≤ 5 ms** (hung p99 **≤ 10 ms**) *(preserved)* |
| Idle CPU (disabled vs. 2 settled docks) | 60 s `GetProcessTimes` sample | Disabled: **≤ 0.05%** delta, 0 wakeups; 2 docks idle: **≤ 0.1%**, 0 verify wakeups |
| Memory RSS delta | Working set idle (disabled vs. 4 active docks) | Disabled: **≤ +256 KiB**; 4 active docks: **≤ +2 MiB** |
| Bounded shutdown (2 active + 1 hung) | Wall-clock `ShutdownDockRelease` | **≤ 1,500 ms** total (responsive restored; hung logged & skipped) |

---

## 12. Remaining Risks & Genuine Windows Platform Limitations

1. **Non-Universal Async Placement (`SWP_ASYNCWINDOWPOS` / `WPF_ASYNCWINDOWPLACEMENT`):** Only asynchronous across unattached input queues; externally attached input queues can still block briefly. *Mitigation:* `is_hung_window` pre-check and zero `AttachThreadInput` usage in ZoneFlow.
2. **Same-Process HWND Reuse:** Windows has no kernel HWND generation counter; rapid destroy+create of an identical-class window inside one long-lived process with a missed `EVENT_OBJECT_DESTROY` cannot be guaranteed detectable. *Mitigation:* `EVENT_OBJECT_DESTROY` + 5-field `WindowIdentity` defensive validation.
3. **No System-Wide Work-Area Reservation:** Native OS maximize (`Win+Up`) on unmanaged third-party apps maximizes to OS `raw_work_area()`. *Mitigation:* Per-slot `always_on_top: true` and clear UI documentation.
4. **UIPI (Elevated Windows):** Non-elevated ZoneFlow cannot reposition or inspect full process paths of Administrator windows (`ERROR_ACCESS_DENIED`). *Mitigation:* Explicit `Blocked (Elevated)` status; never misclassified as destroyed.
5. **Unresponsive Applications:** Windows cannot force a frozen app to restore its position on detach or exit. *Mitigation:* Quarantine with retained ownership, bounded 1,500 ms shutdown, honest logging/UI status.
6. **App-Enforced Min Sizes & Custom Chrome:** Electron/Chromium/UWP apps may clamp sizes via `WM_GETMINMAXINFO` or override placement asynchronously. *Mitigation:* Post-landed DWM frame validation, optional auto-fit within floor, `Blocked (Min Size)` rollback.
7. **Single-Monitor & Virtual Desktops:** Single-monitor `SPI_GETWORKAREA` scope matches ZoneFlow's current architecture; DWM-cloaked windows on other virtual desktops are excluded from live selection.

---

## 13. Evidence-Backed Resolution of Audit Findings (Summary of Changes From `796f8de`)

1. **Ownership & `NativeMutationGuard` (2.A):** Corrected the contradiction where `796f8de` required `NativeMutationGuard` for dock mutations (`queue.rs:297` rejects dock-protected HWNDs); replaced incorrect read-only use of `try_claim_dock_protected` with `is_dock_protected` (`queue.rs:267`); removed unsafe Force Unmanage.
2. **Coordinated Multi-Dock Geometry & Optional Reserved Space (2.B):** Added atomic whole-layout `solve_dock_layout()` pre-validation, coordinated relayout with partial-failure rollback, and restored independent `reserve_space: bool` with explicit reserved vs. non-reserved geometry rules.
3. **Win32 Correctness (2.C):** Removed unconditional non-blocking claims for `SWP_ASYNCWINDOWPOS`/`WPF_ASYNCWINDOWPLACEMENT`, documented `WINDOWPLACEMENT` workspace vs. DWM screen coordinate spaces, corrected hook inventory against `hooks.rs` (only `SHOW` + `MOVESIZESTART` exist at `da400a1`), verified `overlay` lifetime in `native/mod.rs:616`, separated confirmed `!IsWindow` destruction from query failures, and documented same-process HWND reuse honestly.
4. **Events, Starvation & Lifecycle (2.D):** Eliminated worker verification starvation under sustained command traffic (check `next_verify_at` after every command + on timeout), unified `WindowShown` to prevent Dock-vs-Auto-Snap races, added `Status::CompetingSlots`, and added the `auto_reattach_suppressed` manual-detach latch.
5. **Configuration & Persistence (2.E):** Placed backup-before-write (with abort-on-failure) inside `save_config_to()` (`io.rs:89`) so every persistence entry point is covered; added per-slot `applied_dock_slots` for partial `Apply` failures; defined `SkippedUnsavedSlot` behavior when a live slot is not yet in `Saved`.
6. **Feature Completeness (2.F):** Restored all unintentionally omitted Stage 1 capabilities (`reserve_space`, `learn_size_on_drag`, `remember_floating_rect`/`saved_floating_rect`, `auto_retile_on_dock_change`, `restore_on_exit`, `min_size_px`/`max_size_px`) with an explicit comparison matrix.
7. **Benchmarks & Readiness (2.G, 3, 4, 5):** Restored the original `< 5 µs` / `< 1 µs` / `< 200 µs` / 500→1 coalescing targets alongside idle CPU, RSS, worker latency, and shutdown thresholds, with 7 independently auditable work packages.
