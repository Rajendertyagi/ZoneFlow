# ZoneFlow — Dock Feature Plan (Stage 1 Authoritative Architecture — Finalized)

- **Document Status:** PLAN MODE ONLY — Stage 1 Authoritative Architecture (finalized at `8be3615` against approved Stage 0 implementation at `da400a1`; awaiting independent approval before implementation).
- **Scope:** Stage 1 — Generic Screen-Edge Docking (single-monitor `SPI_GETWORKAREA`, four screen edges, multiple reserved & non-reserved docks, native GPUI UI, hotkeys, tray, atomic persistence).
- **Deferred Scope (No Premature Infrastructure):** Stage 2 (App-to-App Docking / `make_room` / `hide_with_target`) and Stage 3 (`companion/` WebView2 `zoneflow-web.exe` / GMcp preset).
- **Repository Baseline:** `main` @ `da400a1` (518 headless / 575 GPUI tests passing; `tests/layer_boundaries.rs` green; zero new dependencies).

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
   - One worker post-step synchronization/notification pipeline (`flush_worker_side_effects` extracted from `src/api/worker.rs:71–119`).
   - One atomic persistence pipeline (`save_config_to` + `saved_baseline_config` / `persist_patched_saved`) and one Undo/Redo history (`Inner::history`).
   - One window-placement engine (`platform/win32/mover.rs` + `platform/win32/apply.rs`).
5. **No-Dock Parity (Including Post-Cleanup):** When `dock.enabled == false` or 0 slots are active/watching/pending/releasing/quarantined, existing tiling, Auto-Snap, Snap Assist, hotkeys, tray, and idle CPU/memory remain unchanged. If docking is disabled or all slots are deleted while a transaction is still `Pending`, `Releasing`, or `Quarantined`, dock hooks and verification timers remain active *only* until those final transactions settle or are `ConfirmedGoneOrReplaced`, immediately restoring 0-wakeup no-dock parity afterward.

---

## 2. Approved Stage 0 Primitives Reused (`da400a1`)

Stage 1 builds strictly on these verified Stage 0 primitives without duplicating or weakening them:

| Layer | File | Verified Stage 0 Primitives |
|---|---|---|
| `core` | `src/core/dock.rs` | `MIN_EFFECTIVE_W = 480`, `MIN_EFFECTIVE_H = 320`, `DEFAULT_MOVE_MAX_ATTEMPTS = 3`, `DEFAULT_MOVE_DEADLINE_MS = 600`, `DEFAULT_VERIFY_INTERVAL_MS = 30`; `DockSide`, `DockReservation`, `DockReservationError` (`InvalidWorkArea`, `InvalidExtent`, `ExceedsTilingFloor`, `InvalidDockRect`, `OverlapsEffectiveWorkArea`, `OutsideReservedStrip`); `effective_work_area()`, `validate_dock_reservation()`, `rects_overlap()`, `rect_contained_in()`, `rect_within_tolerance()`; `WindowOwner`, `DockOwnershipRegistry` (`protected_hwnds()`, `claim_tentative`, `commit`, `release_hwnd`, `release_slot`, `is_dirty`/`mark_synced`); `DockTransactionPhase`, `ObservedWindowState`, `MoveAttemptPhase`, `PendingMove` (`with_expected_state`, `observed_state_matches`, `rebase_for_dispatch`, `evaluate_verify`), `PendingMoveOutcome`, `MoveCompletion`, `QuarantinedMove`, `PendingMoveQueue` (`enqueue`, `is_in_flight`, `is_quarantined`, `quarantine`, `finish_active`, `reconcile_quarantined`, `clear_if_identity_gone`, `clear_for_tx`). |
| `platform` | `src/platform/win32/mover.rs` | `is_hung_window`, `show_window_async`, `read_visible_frame`, `compute_outer_for_visible`, `place_window_once`, `capture_window_state`, `restore_window_state_async`, `OriginalWindowState`. |
| `platform` | `src/platform/win32/matching.rs` | 5-field `WindowIdentity` (`hwnd`, `pid`, `process_creation_time`, `exe_path_normalized`, `class_name`), `process_creation_time`, `capture_window_identity`, `verify_window_identity`, `normalize_path` (extended in Stage 1 with 3-way `IdentityVerification`). |
| `platform` | `src/platform/win32/apply.rs` | All tiling/retile/cycle/maximize/restore paths take explicit `(area: Rect, excluded_hwnds: &HashSet<isize>)`. |
| `platform` | `src/platform/native/queue.rs` | `NativeQueue` (`QUEUE_CAP = 256`, `(kind, Option<isize>)` coalescing, non-droppable `Shutdown`) + short-locked `dock_protection: Mutex<DockProtectionState>` with `set_dock_protected`, `try_claim_dock_protected` (mutating worker claim), `is_dock_protected` (read-only query), `try_begin_native_mutation` → RAII `NativeMutationGuard` (native-thread non-dock mutation guard). |
| `api` | `src/api/state/mod.rs` & `src/api/worker.rs` | `Inner::raw_work_area()`, `Inner::effective_work_area()`, `Inner::dock_protected_hwnds()`, `Inner::claim_dock_tentative()`, `Inner::release_dock_slot()`, `Inner::release_dock_hwnd()`, `Inner::history: Vec<Snapshot>`, `Inner::save()`, `Inner::save_to()`, `Inner::saved_baseline_config()`, `Inner::persist_patched_saved()`, `Inner::revert_draft()`, `Inner::reload_from_disk()`, worker post-step sync (`worker.rs:71–119`). |

---

## 3. Ownership, Quarantine Serialization & Transaction Safety (Re-Audit P1 #1)

### 3.1 Exact Synchronization Contract (`NativeQueue::dock_protection`)
Verified against `src/platform/native/queue.rs:235–310`:
- **`NativeMutationGuard` (`try_begin_native_mutation`):** Exclusively for native-thread non-dock mutations (e.g., drag-start restore in `hooks.rs:583`). It checks `if g.protected.contains(&hwnd) { return None; }` and **rejects** dock-protected HWNDs. **Dock-owned mutations NEVER call `try_begin_native_mutation`.**
- **`try_claim_dock_protected(hwnd)` (`queue.rs:253`):** Mutating worker-thread pre-claim; returns `false` without blocking if `native_busy[hwnd] > 0`, otherwise marks `hwnd` protected and returns `true`.
- **`is_dock_protected(hwnd)` (`queue.rs:267`):** Read-only O(1) query used by native hooks, Auto-Snap (`hooks.rs:489`), and drag-start restore (`hooks.rs:557`).

### 3.2 Strict Preservation of Stage 0 `PendingMoveQueue` Serialization (`core/dock.rs:787–905`)
In Stage 0 (`src/core/dock.rs:787–795`), `PendingMoveQueue::enqueue(pm)` **refuses to dispatch** (`returns None`, storing `pm` in `self.queued`) whenever `self.active.contains_key(&hwnd) || self.quarantined.contains_key(&hwnd)`. **Stage 1 strictly preserves this invariant across Retry, Detach, Disable, and Shutdown:**

1. **Full Expected State in `QuarantinedMove` (`src/core/dock.rs:753–757`) & Identity-Scoped Queue Cleanup:**
   - Extend `QuarantinedMove` (`core/dock.rs:753–757`) to preserve the full expected window state copied from the timed-out `PendingMove` (`desired_visible: Rect`, `expected_show_state`, and `expected_topmost`, not just `desired_visible`), so quarantine reconciliation verifies full `ObservedWindowState` (frame + show-state + topmost) identically to `PendingMove::observed_state_matches`.
   - When `IdentityVerification::ConfirmedGoneOrReplaced` clears an active/quarantined `(hwnd, tx_id)`, clear any queued intent in `self.queued` **only** if that queued intent belongs to the same destroyed `WindowIdentity` (or same transaction lineage) — **never** clearing a queued intent belonging to a newer attachment on a recycled/rebound HWND.
2. **Quarantine Retry (NEVER bypasses `PendingMoveQueue`):**
   - When the user clicks **Retry** on a `Quarantined` slot `(hwnd, tx_id)`:
     1. Run a **read-only probe** first: `verify_window_identity_detailed(&expected)` (Section 5.2) and `observe_window_state(hwnd)` (DWM frame + show-state + topmost) compared against `QuarantinedMove`'s full expected state.
     2. If `IdentityVerification::ConfirmedGoneOrReplaced` → call `PendingMoveQueue::clear_if_identity_gone(hwnd, tx_id, false)` (clearing only queued intents for that destroyed identity), release `DockOwnershipRegistry`, and transition to `Idle`.
     3. If `IdentityVerification::Match` AND `observed_state_matches` (the prior timed-out OS mutation has now settled) → call `PendingMoveQueue::reconcile_quarantined(hwnd, tx_id, true, current_visible, now)`, which clears quarantine and promotes any coalesced `queued` intent (or allows a new `enqueue()`).
     4. If `IdentityVerification::Match` AND `!observed_state_matches`, OR `IdentityVerification::QueryFailure` → **fail closed in `Quarantined`**. Do **not** issue a conflicting Win32 mutation. Queue the desired intent via `PendingMoveQueue::enqueue(next_pm)` (stored in `self.queued`, returning `None`) so it promotes **only** once the prior operation settles or the window is confirmed gone.
3. **Preserving `OriginalWindowState` Across Rapid Transitions:**
   - Capture `OriginalWindowState` **once** when an unmanaged or tiled window first enters a dock slot (`Idle` → `Pending`), and **never overwrite it** during rapid `Pending` ↔ `Active` ↔ `Releasing` transitions (including rapid `Attach` → `Detach` → `Attach` before `Idle` is reached). Clear `OriginalWindowState` only when the slot reaches `Idle` after verified restoration or `ConfirmedGoneOrReplaced`.
4. **Detach / Disable / Slot Deletion While `Active` (in-flight) or `Quarantined`:**
   - Never issues raw `restore_window_state_async` directly while `PendingMoveQueue::is_in_flight(hwnd)` is true.
   - Constructs the restore `PendingMove` (targeting the preserved `OriginalWindowState` or `saved_floating_rect`) and calls `PendingMoveQueue::enqueue(restore_pm)`:
     - If `!is_in_flight(hwnd)` (settled `Active` dock): `enqueue` returns `Some(&PendingMove)` immediately and dispatches `restore_window_state_async`.
     - If `active` or `quarantined`: `enqueue` stores the restore intent in `self.queued` (latest wins) and returns `None`, deferring dispatch until `finish_active(Settled)` or `reconcile_quarantined(true)` completes (retaining `DockOwnershipRegistry` protection until restoration verifies or `ConfirmedGoneOrReplaced`).
5. **Shutdown While `Active` (in-flight) or `Quarantined` (Zero Stale Queued Promotion):**
   - **Never** bypasses `PendingMoveQueue` or dispatches a conflicting restore on an already-`quarantined` HWND or an `active` HWND whose prior OS mutation has not settled.
   - **Mandatory pre-teardown queue purge (`PendingMoveQueue::clear_all_queued()`):** Because `PendingMoveQueue::finish_active(Settled)` and `reconcile_quarantined(true)` (`src/core/dock.rs:856–905`) automatically promote `self.queued`, `ShutdownDockRelease` MUST call `PendingMoveQueue::clear_all_queued()` **first** — before any active-move polling, quarantine probe, or restore enqueue — guaranteeing that **zero** pre-shutdown queued attach, resize, or relayout intents can ever execute during teardown.
   - If `dock.restore_on_exit == false`: after `clear_all_queued()`, dispatch zero restores, release ownership only for settled non-in-flight/non-quarantined slots (logging `tracing::warn!` for any unresolved `active`/`quarantined` HWNDs), and exit cleanly.
   - If `dock.restore_on_exit == true` (after `clear_all_queued()`):
     - **Settled responsive docks (`!is_in_flight(hwnd)` && `!is_hung_window(hwnd)`):** enqueue `restore_pm` through `PendingMoveQueue::enqueue` (dispatches immediately) and poll verification within the bounded slice.
     - **`Active` (in-flight) docks:** enqueue **only** `restore_pm` into `PendingMoveQueue::enqueue` (occupying the freshly purged `self.queued` slot) and poll verification of the active move within the bounded slice; if the active move settles before the slice expires, `finish_active(Settled)` promotes and dispatches **only** `restore_pm`.
     - **`Quarantined` docks:** run one read-only reconciliation probe against `QuarantinedMove`'s full expected state; **only** if `reconcile_quarantined(true)` clears quarantine (with `self.queued` already purged so no stale intent promotes), enqueue and dispatch `restore_pm` via `PendingMoveQueue::enqueue`. Otherwise log `tracing::warn!(slot_id, reason = "quarantined_unresolved")` and exit without issuing a conflicting Win32 call.
6. **No Unsafe Force Unmanage:** Permanently prohibited. Quarantined ownership exits **only** via `reconcile_quarantined(true)` or `clear_if_identity_gone` on `IdentityVerification::ConfirmedGoneOrReplaced`.

### 3.3 Complete Transaction State Machine
```text
  Idle ──(Attach/AutoReattach/Launch)──▶ Pending (active in PendingMoveQueue)
                                           │  │  │
                     Full-State Verify OK ─┘  │  └─ ConfirmedGoneOrReplaced ──▶ Idle
                     (frame+show+topmost)     │
                                              ▼ (600 ms timeout / hung / QueryFailure)
  Active ◀─────────────────────────────  Quarantined (ownership RETAINED; enqueue queues only;
    │                                      │   NEVER dispatches conflicting OS mutations;
    │ (Detach/Disable/Undock/Delete)       │   exits ONLY on reconcile_quarantined(true)
    ▼                                      │   or ConfirmedGoneOrReplaced)
  Releasing (serialized via PendingMoveQueue) ──▶ Verify Restore OK / ConfirmedGoneOrReplaced ──▶ Idle
```

---

## 4. Coordinated Multi-Dock Geometry, Atomic Reservations & Rollback (Re-Audit P1 #2)

### 4.1 Atomic Reservation Replacement & Layout Generations (`state/mod.rs:275–287`)
At `da400a1`, `Inner::commit_dock_reservation` (`src/api/state/mod.rs:275–287`) is append-only (`self.dock_reservations.push(candidate)`), which cannot atomically replace an existing slot's reservation on resize/move or replace a multi-dock set cleanly.

**Stage 1 Structural Replacement:**
1. Attach `slot_id: String` to `DockReservation` (keeping `side`, `thickness_px`, `gap_px`, etc.) and add pure **`core::dock::validate_dock_reservation_set(raw: Rect, entries: &[(DockReservation, Rect)]) -> Result<Rect, DockReservationError>`** which validates the **entire** candidate set atomically (no duplicate `slot_id`, no overlapping dock rects, every actual rect inside its assigned strip within tolerance, zero overlap with resulting `effective_work_area()`, and `effective_work_area() >= 480×320`).
2. Replace append-only commits in `Inner` with **`Inner::replace_dock_reservations(entries: Vec<(DockReservation, Rect)>) -> Result<Rect, DockReservationError>`**, which validates the full set via `validate_dock_reservation_set` and swaps `self.dock_reservations` **atomically** (all-or-nothing; on `Err`, prior committed reservations remain untouched).
3. **Cross-Slot Layout Generations (`layout_generation: u64`) — Reject Stale Commits Without Stalling Transactions:**
   - Every coordinated `solve_dock_layout()` batch increments `Inner::dock_layout_generation: u64`.
   - Every `PendingMove` in that batch carries `(tx_id, layout_generation)`.
   - **Separate transaction settlement from reservation commit:** If a newer generation (`G+1`) is triggered before an active move from `G` finishes, `G`'s active `PendingMove` MUST **still settle** through `PendingMoveQueue::finish_active(hwnd, tx_id, Settled | TimedOut, ...)` so `PendingMoveQueue` clears `G` and **promotes** `G+1`'s coalesced move from `self.queued` (or quarantines `G` fail-closed on timeout). Only the **reservation commit** (`replace_dock_reservations`) is gated on `pm.layout_generation == Inner::dock_layout_generation` — stale generation `G` never commits over `G+1` and never leaves `self.active` stuck.
4. **Safe `effective_work_area()` Throughout Asynchronous Relayout (Expansion, Shrinking, Partial Failure & Unresolved Rollback):**
   - All participating HWNDs stay protected in `DockOwnershipRegistry` across the entire relayout generation.
   - **Two-layer conservative tiling envelope (zero phantom commits, zero tiling overlap):** `Inner` maintains both `committed_reservations: Vec<DockReservation>` (mutated **only** via atomic `replace_dock_reservations()` after landed-frame verification passes) and ephemeral `in_flight_reservations: Option<Vec<DockReservation>>` (the validated candidate reserved strips for active generation `G`, cleared when `G` commits, settles rollback, or is cancelled). `Inner::effective_work_area()` subtracts the **per-edge maximum (conservative union)** of `committed_reservations` and `in_flight_reservations` (bounded by the pre-validated `480×320` floor):
     - **Expansion / New Attach (in-flight):** `in_flight` edge depth > `committed` edge depth → `effective_work_area()` immediately protects the wider candidate strip while the async Win32 move is in flight, preventing concurrent tiling or Auto-Snap from overlapping an expanding/attaching dock **without** committing a phantom reservation to `committed_reservations`.
     - **Shrinking / Detach (in-flight):** `committed` edge depth > `in_flight` edge depth → `effective_work_area()` retains the wider prior `committed` strip until shrink/restore verification passes, preventing tiling from encroaching before the window actually leaves the strip.
   - **Settled partial-failure rollback:** If Slot B fails in generation `G` (min-size floor breach, UIPI, etc.) and its rollback via `PendingMoveQueue::enqueue` **settles** (or `ConfirmedGoneOrReplaced`), drop Slot B from `in_flight_reservations`, advance to `generation = G+1`, run `solve_dock_layout()` over the remaining healthy slots, relayout any dependent slots (e.g., `Left`/`Right` reclaiming a corner after a `Top` dock fails), set `in_flight_reservations` to `G+1`'s validated set, and atomically swap `committed_reservations` via `replace_dock_reservations()` (clearing `in_flight_reservations`) once `G+1` verifies.
   - **Unresolved / quarantined rollback safety:** If Slot B's rollback times out or hangs (`Quarantined`) while Slot B is still live:
     - Once healthy slots in `G+1` verify and commit, clear `in_flight_reservations`.
     - For the stranded `Quarantined` Slot B: if Slot B is confirmed live (`IdentityVerification::Match` or `QueryFailure`) and its last observed visible frame (`read_visible_frame`) physically occupies its dock edge strip (whether from a prior committed reservation OR a partially landed initial attach/expansion), retain a tagged **quarantine exclusion strip** in `effective_work_area()` covering Slot B's observed occupied edge depth (clamped so `effective_work_area() >= 480×320`, or falling back to its prior committed reservation if any) — **never** promoted to `committed_reservations` as a healthy slot — until Slot B reconciles or is `ConfirmedGoneOrReplaced`. If Slot B never entered the dock strip (still at its floating/original rect), add **zero** reservation for it while retaining `DockOwnershipRegistry` protection so tiling/Auto-Snap never move it.

### 4.2 Optional Reserved Space & Resolved Same-Edge / Cross-Edge Overlap Policy
Stage 1 implements a **ZoneFlow-internal reserved area** (`effective_work_area()`), **not** a Windows system-wide `SHAppBarMessage` AppBar ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shappbarmessage)).
- **Reserved docks (`reserve_space: true`, default):** Allocated first from `raw_work_area()` (horizontal-first corners: `Top`/`Bottom` full width; `Left`/`Right` between `Top` and `Bottom`; same-edge docks stack inward by `slot_order` with `gap_px`). Subtracted from `raw_work_area()` to form `effective_work_area()` (enforcing `480×320` floor).
- **Non-reserved docks (`reserve_space: false`):** Do **not** shrink `effective_work_area()` and do **not** fail the `480×320` tiling floor.
- **Explicit Same-Edge & Cross-Edge Overlap Policy:**
  - **Same edge:** Reserved docks claim the outermost strip(s) first; any non-reserved dock(s) on that edge are placed **inward of the reserved strip(s) + `gap_px`** (stacking inward by `slot_order` with `gap_px`), overlapping *only* the tiling area as intended by `reserve_space: false`.
  - **Cross edge (corners):** Horizontal-first corner clamping applies to **both** reserved and non-reserved docks — `Left`/`Right` docks (reserved or non-reserved) clamp their vertical span strictly to `[top_occupied_bottom + gap_px, bottom_occupied_top - gap_px]` across all active `Top`/`Bottom` docks so **no two docks on perpendicular edges ever overlap at corners**.
  - All docks (reserved and non-reserved) receive full `DockOwnershipRegistry` protection so tiling/Auto-Snap never move them.

### 4.3 Min-Size Constraints, Display Shrink & DPI/Taskbar Changes
- **App-enforced minimum sizes (`WM_GETMINMAXINFO`):** If landed visible frame exceeds requested strip thickness, re-run `solve_dock_layout` with the landed thickness (if `allow_min_size_expand == true`, capped by `max_size_px`). If valid within `480×320`, commit atomically (`Status::ClampedByApp`); otherwise roll back via `PendingMoveQueue` (`Blocked (Min Size)`).
- **Display shrink / taskbar / DPI (`WM_DISPLAYCHANGE`, `WM_SETTINGCHANGE`, `WM_DPICHANGED`):** Recompute from fresh `raw_work_area()` (`SPI_GETWORKAREA`): shrink percentage docks proportionally first, clamp pixel docks to `min_size_px`, and if the `480×320` floor is still breached, detach lowest-priority (highest `slot_order`) reserved dock(s) cleanly (`Detached (Display Too Small)`).

---

## 5. Win32 Correctness, Three-Way Identity & Minimize/Restore Verification (Re-Audit P1 #4 & Item #5)

### 5.1 Asynchronous Win32 Caveats (Microsoft Learn Grounded)
- **`SetWindowPos` (`SWP_ASYNCWINDOWPOS`)** ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowpos)) & **`SetWindowPlacement` (`WPF_ASYNCWINDOWPLACEMENT`)** ([`SetWindowPlacement`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowplacement), [`WINDOWPLACEMENT`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-windowplacement)): Guaranteed asynchronous **only when calling and target threads are attached to different input queues**. ZoneFlow never calls `AttachThreadInput` and checks `is_hung_window` before mutations, but externally attached input queues remain an explicit OS caveat (not an unconditional kernel non-blocking guarantee).
- **Coordinate Spaces:** `WINDOWPLACEMENT.rcNormalPosition` uses workspace coordinates (preserved raw in `OriginalWindowState` for lossless restoration); dock strips and `saved_floating_rect` use screen-pixel DWM visible bounds (`read_visible_frame` / `compute_outer_for_visible`).
- **`ShowWindowAsync`** ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-showwindowasync)): Asynchronous; verified via `ObservedWindowState`.

### 5.2 Three-Way `WindowIdentity` Verification (`matching.rs:529–534`) — Re-Audit P1 #4
At `da400a1`, `verify_window_identity` (`src/platform/win32/matching.rs:529–534`) returns `bool`, collapsing `capture_window_identity() -> None` (both `!IsWindow` and `OpenProcess`/`GetProcessTimes`/`process_path` failures) into `false`.

**Stage 1 Structural Fix:** Add `verify_window_identity_detailed(id: &WindowIdentity) -> IdentityVerification` in `src/platform/win32/matching.rs`:
```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityVerification {
    /// `IsWindow(hwnd)` is true and all 5 captured fields match `id`.
    Match,
    /// Confirmed gone (`!IsWindow(hwnd)`) OR live window metadata was successfully
    /// read and differs (`pid`, `process_creation_time`, `exe_path_normalized`, or `class_name`).
    ConfirmedGoneOrReplaced,
    /// `IsWindow(hwnd)` is true, but querying PID, process creation time, exe path,
    /// or class name failed (e.g. UIPI `ERROR_ACCESS_DENIED` or transient OS error).
    QueryFailure,
}
```
- **Invariant:** `PendingMoveQueue::clear_if_identity_gone(hwnd, tx_id, ...)` and ownership release are permitted **ONLY** on `IdentityVerification::ConfirmedGoneOrReplaced`. On `IdentityVerification::QueryFailure`, ownership is **retained** fail-closed (`Quarantined` / `Blocked`).
- **Same-Process HWND Reuse (Honest OS Limitation):** Windows has no kernel HWND generation counter; rapid destroy+create of an identical-class window within one long-lived process if `EVENT_OBJECT_DESTROY` was missed cannot be guaranteed detectable. `WindowIdentity` + `EVENT_OBJECT_DESTROY` is defensive validation, not an absolute guarantee.

### 5.3 WinEvent Callbacks, Hook Lifetime & Minimize/Restore State Verification
1. **Store-Only Reentrancy-Safe Callbacks:** Preserves `hooks.rs`'s `WIN_EVENT_GUARD` (`Cell<bool>`) + store-only `win_event_proc` (0 Win32 calls, 0 mutex locks, 0 message pumping; [Microsoft Learn `SetWinEventHook`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwineventhook)).
2. **Exact Hook Registrations & Lifetime (Corrected for `Pending` / `Quarantined`):**
   - At `da400a1`, `NativeLoop` registers only `EVENT_OBJECT_SHOW` and `EVENT_SYSTEM_MOVESIZESTART`.
   - Stage 1 keeps dock lifecycle hooks (`DESTROY`, `MOVESIZESTART`, `MOVESIZEEND`, `MINIMIZESTART..=MINIMIZEEND`) and pre-filtered `LOCATIONCHANGE` installed whenever **any** slot is `Active`, `Minimized`, `Pending`, `Releasing`, OR **`Quarantined`** — ensuring `EVENT_OBJECT_DESTROY` or state transitions on pending/quarantined HWNDs are never missed. They are unhooked only when 0 slots are in any of those states. `SHOW` stays hooked when `auto_snap_enabled || dock_watching_show`.
3. **Overlay Broadcast/DPI Routing:** `hidden` (`native/mod.rs:593`) is `HWND_MESSAGE` (receives no broadcasts per [Microsoft Learn *Window Features*](https://learn.microsoft.com/en-us/windows/win32/winmsg/window-features)). `overlay` (`native/mod.rs:616`, `overlay_wndproc`) is a top-level `WS_POPUP` window alive for the entire `NativeLoop` lifetime and handles `WM_DISPLAYCHANGE` ([Learn](https://learn.microsoft.com/en-us/windows/win32/gdi/wm-displaychange)), `WM_SETTINGCHANGE` (`SPI_SETWORKAREA` / `"WorkArea"` / null, [Learn](https://learn.microsoft.com/en-us/windows/win32/winmsg/wm-settingchange)), and `WM_DPICHANGED` ([Learn](https://learn.microsoft.com/en-us/windows/win32/hidpi/wm-dpichanged)).
4. **Minimize / Restore Event Verification (Microsoft Learn):**
   - Per [Microsoft Learn Event Constants](https://learn.microsoft.com/en-us/windows/win32/winauto/event-constants), `EVENT_SYSTEM_MINIMIZESTART` signals a window is *about to be* minimized, and `EVENT_SYSTEM_MINIMIZEEND` signals it is *about to be* restored — **not** that the transition has completed.
   - Stage 1 therefore **never** mutates reservations on the raw event alone: on `MINIMIZESTART` / `MINIMIZEEND`, the worker schedules a short non-blocking state-verification check (30–100 ms via the existing worker verification timer) that verifies actual `IsIconic(hwnd)` + `IsWindowVisible(hwnd)` + `read_visible_frame(hwnd)`:
     - Only when `IsIconic(hwnd) == true` is confirmed → suspend reservation (`replace_dock_reservations`), set `Status::Minimized`.
     - Only when `!IsIconic(hwnd) && IsWindowVisible(hwnd)` is confirmed → run `solve_dock_layout()` and re-attach through `PendingMoveQueue`.

---

## 6. Worker Pipeline Reuse, Bounded Backpressure & Lifecycle (Re-Audit P1 #3 & P2 #5/#6)

### 6.1 Reusing the Existing Worker Synchronization & Notification Pipeline (`worker.rs:71–119`) — Re-Audit P1 #3
At `da400a1`, `src/api/worker.rs:71–119` synchronizes `set_zones`, `sync_unsnap_mirror`, `sse_tx` (`state-changed`), and `sync_dock_protected` **only** inside the command-handling branch.

**Stage 1 Structural Fix:**
1. Extract `src/api/worker.rs:71–119` into one shared helper:
   ```rust
   fn flush_worker_side_effects(
       inner: &mut Inner,
       notifier: &NativeNotifier,
       sse_tx: &broadcast::Sender<String>,
       last_synced_applied_zones: &mut Vec<RectDto>,
       state_changed: bool,
   )
   ```
   This helper runs:
   - If `state_changed`: `notifier.set_zones(inner.drag_zones())` + broadcast `state-changed` on `sse_tx`.
   - If `state_changed || inner.unsnap_cache.dirty`: dirty-gated `notifier.sync_unsnap_mirror(...)`.
   - Unconditionally if `inner.dock_ownership.is_dirty()`: `notifier.sync_dock_protected(inner.dock_protected_hwnds())` + `mark_synced()`.
   - Unconditionally if `inner.dock_runtime.native_state_dirty`: publish tracked-HWND/hook state and producer ack generations directly into `NativeQueue`'s **overflow-safe out-of-band state** (Section 6.2) + call `notifier.post_wake()` (`src/platform/native/queue.rs:438`), then `mark_native_state_synced()`.
2. **Both** the command-handling branch **and** `step_dock_verifications(&mut inner)` call `flush_worker_side_effects(...)`.
3. **Starvation-Free Worker Loop:** Compute `next_verify_at: Option<Instant>` from `PendingMoveQueue` + pending minimize/restore checks + active startup-match deadlines. Block on `rx.recv()` when `None` (0 idle wakeups); use `rx.recv_timeout(remaining)` when `Some`, and check `if next_verify_at.is_some_and(|t| Instant::now() >= t)` **after every command AND on timeout** so verification deadlines can never starve under sustained command traffic.

### 6.2 Overflow-Safe Native Sync & Genuinely Bounded Delivery Across ALL Producers (`native/queue.rs:328–346`)
At `da400a1`, `NativeQueue::push` (`src/platform/native/queue.rs:328–346`) evicts the oldest replaceable `NativeMessage` when `items.len() >= QUEUE_CAP (256)`, and `cmd_tx`/`cmd_rx` (`src/bin/screenlayout.rs:112`) is an unbounded `mpsc::channel()`. Therefore:

1. **Overflow-Safe Out-of-Band Native Sync & Acknowledgements (NEVER in evictable FIFO `items`):**
   - Store dock native sync state (`tracked_hwnds: HashSet<isize>`, `watching_show: bool`, `hooks_needed: bool`, `state_gen: u64`) and **all four** producer acknowledgement generations (`location_ack_gen: HashMap<isize, u64>`, `work_area_ack_gen: u64`, `reconcile_ack_gen: u64`, `lifecycle_ack_gen: u64`) inside `NativeQueue`'s **independent short-locked out-of-band mutex** (alongside `dock_protection: Mutex<DockProtectionState>`, completely immune to FIFO `QUEUE_CAP` eviction), woken via existing `NativeNotifier::post_wake()` (`src/platform/native/queue.rs:438`).
   - `zoneflow-native` reads `state_gen` and all ack generations on every wake/drain tick — guaranteeing tracked HWNDs, hook lifetimes, and producer acks can **never** be dropped by FIFO queue overflow.
2. **Store-Only Bounded Callback Buffers (`hooks.rs`):**
   - `WIN_EVENT_GEOMETRY_PENDING` (cap 512): `EVENT_OBJECT_LOCATIONCHANGE` only, pre-filtered against thread-local `DOCK_TRACKED_HWNDS` (zero locks, zero Win32 calls). Overflow drops oldest geometry entries only.
   - `WIN_EVENT_LIFECYCLE_PENDING` (cap 512): `SHOW`, `DESTROY`, `MOVESIZESTART`, `MOVESIZEEND`, `MINIMIZESTART`, `MINIMIZEEND`. Never evicted by geometry storms.
3. **Genuinely Bounded In-Flight Delivery Across ALL Dock Producers (`<= tracked_hwnds.len() + 3` Hard Cap in `cmd_tx`):**
   - **`DockLocationChanged`:** Coalesced to latest-only per tracked HWND on `zoneflow-native`, gated to **at most 1 in-flight per tracked HWND** until worker advances `location_ack_gen[hwnd]` out-of-band.
   - **`DockWorkAreaChanged` & `DockReconcile`:** Coalesced latest-wins, each gated to **at most 1 in-flight globally** until worker advances `work_area_ack_gen` / `reconcile_ack_gen` out-of-band.
   - **`DockLifecycleBatch { gen: u64, events: Vec<LifecycleEvent> }` (covers `SHOW`, `DESTROY`, `MOVESIZESTART`, `MOVESIZEEND`, `MINIMIZESTART`, `MINIMIZEEND`):** Gated to **at most 1 batch in-flight globally** until worker advances `lifecycle_ack_gen` out-of-band (up to 64 events per batch). Preserves **exact FIFO WinEvent causal order** (collapsing only *consecutive* identical `(hwnd, kind)` duplicates, never reordering distinct kinds such as `MINIMIZESTART` → `MINIMIZEEND` or `DESTROY` → `SHOW`).
   - **Missed-Event Overflow Recovery:** While a `DockLifecycleBatch` is awaiting ack, `zoneflow-native` drains `WIN_EVENT_LIFECYCLE_PENDING` into its local bounded ring buffer (cap 512). If the ring overflows (>512 pending events), it evicts **only the oldest non-`DESTROY` entry** (preserving `EVENT_OBJECT_DESTROY` signals so gone/recycled HWNDs are never lost), sets `lifecycle_overflow_resync = true`, and triggers the single gated `CommandPayload::DockReconcile` (`O(active_and_minimized_slots)` inspection — zero full-desktop `EnumWindows` scans, zero polling threads).
   - **Resulting Hard Memory Bound:** Even if `zoneflow-worker` stalls indefinitely, dock producers can place **at most `tracked_hwnds.len() + 3` commands total** in unbounded `cmd_tx`.

### 6.3 Resize-Loop Prevention, Startup Deadlines, Race Elimination & Manual Detach Latch (Re-Audit P2 #5)
1. **Three-Layer Resize-Loop Prevention (Restored):**
   - **Layer 1:** Per-HWND **150 ms self-move suppression window** + `±2 px` expected-rect tolerance on `EVENT_OBJECT_LOCATIONCHANGE`.
   - **Layer 2:** `in_user_movesize` (`MOVESIZESTART` → `MOVESIZEEND`) suspends programmatic snap-back mid-drag; on `MOVESIZEEND`, inner-edge drag learns new size (`learn_size_on_drag`) via `save_dock_geometry_only()`, while titlebar drag-away (`> drag_undock_threshold_px`) cleanly undocks and sets `auto_reattach_suppressed = true`.
   - **Layer 3:** Bounded `PendingMove` retries (`max_attempts = 3`, `600 ms` deadline) transitioning to `ClampedByApp` / `Quarantined` on app refusal.
2. **Bounded Startup Matching (Restored):**
   - On startup (`dock.enabled == true`), slots with `enabled && auto_attach_on_startup` attempt immediate match; if 0 live matches and `auto_launch_on_startup == true`, launch via `platform/launcher.rs` and arm a **10 s bounded deadline (`startup_match_deadline: Instant`)** per launched slot (driven by `EVENT_OBJECT_SHOW` + worker deadline timer, zero polling). On expiry → `Status::LaunchTimedOut`.
3. **Unified `WindowShown` & Manual Detach Latch:**
   - When `dock_watching_show` is true, `zoneflow-native` sends unified `CommandPayload::WindowShown { hwnd }` to `zoneflow-worker`. Worker evaluates armed dock slots **before** Auto-Snap in the same single-threaded turn: 1 unique match → Dock claims atomically (Auto-Snap skipped); `> 1` candidates or `> 1` competing slots → `Status::Ambiguous` / `Status::CompetingSlots` (never auto-selects, skips Auto-Snap); 0 matches → existing `auto_snap_window` runs immediately.
   - Explicit user **Detach**, **Drag-to-Undock**, **Maximize Override**, or **Hotkey/Tray Toggle-Off** sets ephemeral `auto_reattach_suppressed = true`, cleared only on explicit user Attach, slot re-enable, fresh launch after prior window closes, or app restart.

---

## 7. Configuration Defaults, 4-State Semantics, Persistence & Shutdown (Re-Audit Items #6 & #7)

### 7.1 Complete Configuration Schema v3 Defaults (`src/core/config/dock.rs`)
- **`DockConfig`** (`#[serde(default)]` on `AppConfig`, `SCHEMA_VERSION = 3`):
  - `enabled: bool` (`false` — preserves no-dock behavior on upgrade)
  - `auto_retile_on_dock_change: bool` (`true`)
  - `restore_on_exit: bool` (`true`)
  - `drag_undock_threshold_px: i32` (`48`, clamped `[16, 200]`)
  - `slots: Vec<DockSlotConfig>` (`[]`, max `8` slots)
- **`DockSlotConfig`** (zero HWNDs/PIDs/tx state ever persisted):
  - `id: String` (unique slug/UUID), `name: String`, `enabled: bool` (`true`)
  - `side: DockSide` (`Right`), `size_value: f32` (`360.0`), `size_unit: DockSizeUnit` (`Px` | `Percent`, default `Px`)
  - `min_size_px: i32` (`200`, clamped `[120, 1200]`), `max_size_px: i32` (`800`, clamped `[min_size_px, 1600]`), `gap_px: i32` (`0`, clamped `[0, 32]`)
  - `reserve_space: bool` (`true`), `always_on_top: bool` (`false`), `allow_min_size_expand: bool` (`true`)
  - `drag_to_undock: bool` (`true`), `learn_size_on_drag: bool` (`true`), `remember_floating_rect: bool` (`false`), `saved_floating_rect: Option<RectDto>` (`None`)
  - `auto_reattach: bool` (`false`), `auto_attach_on_startup: bool` (`false`), `auto_launch_on_startup: bool` (`false`)
  - `target: DockTargetSpec` (`exe_path`, `launch_args: Vec<String>`, `working_dir: Option<String>`, `title_contains: Option<String>`, `class_name: Option<String>`, `launch_mode`)

### 7.2 Four-State Semantics, Apply/Save Isolation & Atomic Persistence
- **Explicit Apply vs. Save Isolation:**
  - **Apply** reconciles `Draft.dock` into `Applied` (`applied_dock_global` + per-slot `applied_dock_slots: BTreeMap<String, DockSlotConfig>`) and `Live Runtime` — **zero disk writes**. Partial `Apply` failures update only succeeded slots in `applied_dock_slots` while failed slots retain prior applied state.
  - **Save** atomically writes `Draft` → `Saved` (`ScreenLayout.json`) via `save_config_to()` — **zero live window mutations**.
  - **Undo / Redo (`Inner::history`):** Updates `Draft` only; live runtime reconciles when the user clicks **Apply** (consistent with existing zone/profile behavior).
  - **Discard (`revert_draft`) / Reload (`reload_from_disk`):** `revert_draft` resets `Draft` to `Saved` without tearing down live docks until **Apply**; `reload_from_disk` reloads `Draft` + `Saved` and reconciles live runtime cleanly.
- **Backup-Before-Write Inside `save_config_to(path, cfg)` (`src/core/config/io.rs:89`):** Covers **every** persistence entry point. Before the first v3 write over an on-disk `schema_version < 3` file, atomically creates `<path>.v2.backup` (`.tmp` → rename) without overwriting an existing backup; **aborts the v3 write with `Err` if backup creation fails**.
- **Isolated Partial Saves (`persist_patched_saved()`):** `save_dock_geometry_only()` (learned drag-edge size & `saved_floating_rect`), `save_hotkey_bindings_only()`, and tray toggles patch only that field in `saved_baseline_config()` without persisting unrelated unsaved draft edits. If a live slot does not yet exist in `saved_baseline_config()`, update `Draft`/`Applied` in memory only (`SkippedUnsavedSlot`) and skip disk write.

### 7.3 Shutdown Ordering & Shutdown Admission Gate (`src/bin/screenlayout.rs:293–306`)
In `src/bin/screenlayout.rs:293–306`, **every** exit path (Tray Quit, GPUI window/app quit, `ZONEFLOW_SMOKE_EXIT_MS`, GPUI panic `catch_unwind`, native spawn failure) converges on:
1. `shutdown.trigger()` (`src/platform/native/queue.rs:680`; sets shutdown flag + stops new native hook/Auto-Snap work; `zoneflow-native` stays alive waiting for `finish_tx`).
2. **Shutdown admission gate:** Once `shutdown.is_shutting_down()` (`src/platform/native/queue.rs:674`) or `Inner::shutting_down` is latched, `zoneflow-worker` **rejects all new Attach, Auto-Reattach, Launch, and startup-match commands immediately** — preventing any new dock or child process from starting during teardown.
3. `bridge_cmd_tx.take()` + `drop(cmd_tx)` → `zoneflow-worker`'s `rx` disconnects.
4. **`ShutdownDockRelease` executes inside `zoneflow-worker`'s post-loop teardown** (`src/api/worker.rs:122`, **before** `drop(notifier)` and `drop(sse_tx)`):
   - Because `zoneflow-native` has not yet run `native.finish()`, `notifier` and `NativeQueue`'s out-of-band sync/protection state remain valid.
   - Calls `PendingMoveQueue::clear_all_queued()` **first** so zero pre-shutdown queued attach/resize/relayout intents can promote during teardown (Section 3.2 #5).
   - If `dock.restore_on_exit == true`, runs bounded serialized restoration through `PendingMoveQueue` (target budget: 1,500 ms total, 250 ms/window cap; skips hung or unresolved `quarantined`/`active` HWNDs with `tracing::warn!`).
5. `join_with_timeout(worker, 15s)` → `finish_tx.send(())` → `join_with_timeout(native, 5s)`.

---

## 8. Feature Completeness & Deferred Scope

- **All Stage 1 Features Included (100% GUI-configurable in `View::Dock` using `gpui_kit` + `ActiveTheme`):** 4 screen edges, multiple docks, optional `reserve_space`, `always_on_top`, px/% dimensions + min/max + `gap_px`, drag-edge size learning, drag-to-undock, remembered floating geometry, `auto_retile_on_dock_change`, `restore_on_exit`, running-window picker (`PickerState`) & app launcher (`platform/launcher.rs`), `auto_reattach` + `Ambiguous` / `CompetingSlots` UI resolution, bounded 10 s startup launch-match, `"dock_toggle_all"` / `"dock_toggle:<slot_id>"` hotkeys (`action_for_name`), tray `"dock:<slot_id>"` toggles (`MenuId`), simple basic controls + collapsible Advanced panel, meaningful status badges & safe Retry/Release controls (no Force Unmanage).
- **Explicitly Deferred (Zero Premature Infrastructure):** Stage 2 (`make_room`, `hide_with_target`, `TargetApp`), Stage 3 (`companion/` `zoneflow-web.exe`, `windows-webview`, `web_profile_id`, GMcp preset).

---

## 9. Package & Dependency Verification

Zero new dependencies in `[dependencies]` or `[dev-dependencies]`: retain `windows = "0.62"` (existing Win32 features), `gpui-kit = "=1.0.0"` (opt `gui`), `serde = "1"` + `serde_json = "1"`, `global-hotkey = "0.11"`, `tray-icon = "0.28"`, `tokio = "1.54.1"` (`macros` + `sync` only — no `rt`/`time`), `tracing` / `tracing-subscriber` / `tracing-log`. No async runtime, database, event bus, extra window-management crate, or `criterion`.

---

## 10. Stage 1 Implementation Plan — 7 Dependency-Ordered Work Packages

Each package is independently testable and carries an explicit audit gate before the next begins:

1. **WP-1 — Config Schema v3 & Idempotent Migration** (`src/core/config/{schema,dock,migrate,io}.rs`): Complete `DockConfig`/`DockSlotConfig` defaults & validation; idempotent `migrate()`; backup-before-write inside `save_config_to()` with abort-on-backup-failure. *Tests:* v2→v3 round-trip, idempotency, `.v2.backup` no-clobber, backup-failure abort, default no-dock parity.
2. **WP-2 — Transaction Coordinator, Quarantine Serialization & Three-Way Identity** (`src/core/dock.rs`, `src/platform/win32/matching.rs`, `src/api/{dock,worker,state/mod}.rs`): Full expected state in `QuarantinedMove` (`core/dock.rs:753–757`); identity-scoped queued-intent cleanup on `ConfirmedGoneOrReplaced`; `PendingMoveQueue::clear_all_queued()` for teardown safety; `IdentityVerification` (`Match`, `ConfirmedGoneOrReplaced`, `QueryFailure`); `PendingMoveQueue`-serialized Retry/Detach/Disable (zero quarantine bypasses, zero Force Unmanage); preserved `OriginalWindowState` across rapid transitions; extracted `flush_worker_side_effects`; starvation-free worker loop. *Tests:* `QuarantinedMove` full-state reconciliation test, destroyed-identity cleanup without clearing newer attachment, `clear_all_queued()` blocking stale attach/resize promotion on shutdown reconciliation, `OriginalWindowState` preservation across rapid attach→detach→attach, quarantine retry/detach/shutdown serialization, `QueryFailure`-retains-ownership, `NativeMutationGuard` vs `try_claim_dock_protected`, verification-tick side-effect sync, 500-command starvation test.
3. **WP-3 — Coordinated Multi-Dock Geometry & Atomic Reservations** (`src/core/dock.rs`, `src/api/{dock,state/mod}.rs`, `src/platform/win32/mover.rs`): `solve_dock_layout()`, `validate_dock_reservation_set()`, atomic `Inner::replace_dock_reservations()`, two-layer conservative `effective_work_area()` (`committed_reservations` + ephemeral `in_flight_reservations` union + tagged quarantine exclusion strip), `layout_generation` stale-commit rejection while still settling underlying `PendingMove`s, same-edge + cross-edge reserved/non-reserved non-overlap rules, min-size & display-shrink handling. *Tests:* in-flight expansion & shrinking tiling-envelope safety (zero overlap & zero phantom commit), stale-generation settlement + promotion of `G+1` without stale commit, partial-failure `G` → `G+1` corner reclaim, unresolved/quarantined rollback exclusion strip (prior-committed, partially-landed initial attach, and unmoved floating window), atomic replacement & rollback, 4-edge cross-edge corner + same-edge reserved/non-reserved coexistence, zero progressive shrinking, min-size & display-shrink tests.
4. **WP-4 — Native Events, Overflow-Safe Sync, Bounded Delivery & Lifecycle** (`src/platform/native/{overlay,hooks,queue,mod}.rs`, `src/platform/launcher.rs`, `src/api/{dock,worker}.rs`): Out-of-band overflow-safe `NativeQueue` sync & all 4 ack generations (`location_ack_gen`, `work_area_ack_gen`, `reconcile_ack_gen`, `lifecycle_ack_gen`) woken via `NativeNotifier::post_wake()` (immune to FIFO `QUEUE_CAP` eviction); genuinely bounded in-flight delivery across ALL dock producers (`<= tracked_hwnds.len() + 3` hard cap in `cmd_tx`) with order-preserving `DockLifecycleBatch` (cap 64/batch, max 1 in-flight) and `DESTROY`-preserving ring overflow fallback to `DockReconcile`; gated hooks kept alive during `Active`/`Minimized`/`Pending`/`Releasing`/`Quarantined` (and unhooked cleanly post-cleanup for no-dock parity); store-only `WIN_EVENT_GUARD` split lanes; `overlay_wndproc` `WM_DISPLAYCHANGE`/`WM_SETTINGCHANGE`/`WM_DPICHANGED`; confirmed `IsIconic`/`IsWindowVisible` minimize/restore verification; 3-layer resize-loop prevention; 10 s bounded startup matching; unified `WindowShown` (carried inside `DockLifecycleBatch`) & `auto_reattach_suppressed` latch. *Tests:* FIFO `QUEUE_CAP` flood confirming out-of-band dock state & acks never drop, stalled-worker hard-cap proof (`<= tracked_hwnds.len() + 3` across all producers), `DockLifecycleBatch` causal-order preservation (`MINIMIZESTART`→`MINIMIZEEND`, `DESTROY`→`SHOW`) & `DESTROY`-preserving overflow fallback to `DockReconcile`, hook lifetime through `Pending`/`Quarantined` + post-cleanup unhook parity, unconfirmed vs confirmed `MINIMIZESTART`/`MINIMIZEEND`, 150 ms self-move suppression, 10 s startup deadline expiry, Dock-vs-Auto-Snap race, `CompetingSlots` & manual-detach latch.
5. **WP-5 — Persistence Isolation, Partial Saves & Universal Shutdown** (`src/api/{state/mod,dock,worker}.rs`, `src/bin/screenlayout.rs`): Explicit Apply/Save isolation, per-slot `applied_dock_slots`, Undo/Redo/Discard/Reload semantics, `save_dock_geometry_only()` with `SkippedUnsavedSlot`, `shutdown.is_shutting_down()` admission gate rejecting new attach/launch after `shutdown.trigger()`, post-loop `ShutdownDockRelease` inside `zoneflow-worker` calling `clear_all_queued()` first and covering every exit path without bypassing `PendingMoveQueue`. *Tests:* Apply-no-disk-write & Save-no-window-move isolation, partial-Apply per-slot state, draft-isolated partial saves, unsaved-slot skip, shutdown admission gate rejecting attach/launch after trigger, shutdown reconciliation with pre-queued attach/resize intents verifying zero non-restore promotions, shutdown across settled/active/quarantined/hung docks.
6. **WP-6 — Native GPUI Dock Page, Hotkeys & Tray** (`src/core/contracts/{ui,hotkeys}.rs`, `src/platform/system/mod.rs`, `src/gui/{shell/mod,dock/mod,hotkeys/mod}.rs`): Complete `View::Dock` page (`gpui_kit` + `ActiveTheme`, collapsible Advanced, ambiguity/competing-slot picker, safe Retry/Release — no Force Unmanage), `"dock_toggle_all"` / `"dock_toggle:<slot_id>"` hotkeys, tray `"dock:<slot_id>"` toggles. *Tests:* GPUI render/state tests, hotkey/tray routing, `tests/layer_boundaries.rs`.
7. **WP-7 — End-to-End Real-Windows Regression & Performance Verification** (`tests/dock_e2e_win32.rs`, `tests/dock_benchmarks.rs`): Full Section 11 test matrix & benchmark execution on live Windows 11.

---

## 11. Verification Matrix & Achievable Performance Targets

**Verification Gate Rule:** Green CI (`cargo test`, `cargo clippy --all-targets -- -D warnings`, `tests/layer_boundaries.rs`) is necessary but **not sufficient**; all real-Windows runtime tests and benchmarks below must pass on Windows 11.

### 11.1 Mandatory Verification Matrix
1. `NativeMutationGuard` vs. `try_claim_dock_protected` concurrency & `is_dock_protected` read-only checks.
2. `QuarantinedMove` full expected-state reconciliation, destroyed-identity queued cleanup without clearing newer attachments, `PendingMoveQueue::clear_all_queued()` blocking stale attach/resize promotion during shutdown reconciliation, and Retry/Detach/Disable/Shutdown serialization through `PendingMoveQueue`.
3. `IdentityVerification::QueryFailure` retains ownership vs. `ConfirmedGoneOrReplaced` releases cleanly.
4. Verification-tick side-effect synchronization (`set_zones`, `sync_unsnap_mirror`, `sync_dock_protected`, out-of-band dock state/acks via `post_wake()`, `sse_tx` `state-changed`).
5. Atomic multi-dock `replace_dock_reservations`, stale `layout_generation` settling & promoting `G+1` without stale commit, and two-layer conservative `effective_work_area()` during in-flight expansion, shrinking, partial failure (`G` → `G+1`), and unresolved/quarantined rollback.
6. Reserved + non-reserved dock coexistence across both same-edge and cross-edge corners (zero dock-on-dock overlap; zero work-area shrink from non-reserved docks).
7. Overflow-safe out-of-band native sync/acks under FIFO `QUEUE_CAP` flood, hard global in-flight bound (`<= tracked_hwnds.len() + 3`) across ALL dock producers under a stalled worker, causal-order preservation in `DockLifecycleBatch` with `DESTROY`-preserving overflow fallback to `DockReconcile`, and hook lifetime through `Pending`/`Quarantined` + post-cleanup no-dock parity.
8. Minimize/restore verification (transient `MINIMIZESTART`/`MINIMIZEEND` confirmed via `IsIconic` + `IsWindowVisible` before reservation mutation).
9. 3-layer resize-loop prevention, preserved `OriginalWindowState` across rapid transitions, 10 s bounded startup-match deadline, `Ambiguous` / `CompetingSlots`, and manual-detach latch.
10. Verification starvation under 500 sustained rapid commands and `shutdown.is_shutting_down()` admission gate rejecting new attach/launch after `shutdown.trigger()`.
11. Real cross-thread Windows apps + frozen-pump hung app + `WM_DISPLAYCHANGE`/`WM_SETTINGCHANGE`/`WM_DPICHANGED` via `overlay_wndproc`.
12. Migration `.v2.backup` abort-on-failure, Apply/Save isolation, `save_dock_geometry_only` isolation, `SkippedUnsavedSlot`, and full no-dock regression parity.

### 11.2 Achievable Performance Targets (Distinguished From Unconditional OS Guarantees)
Executed via `cargo test --release --test dock_benchmarks -- --ignored --nocapture` (zero external crates). These are **engineering acceptance targets for responsive desktop windows on unattached input queues**, not unconditional Win32 kernel guarantees (externally attached input queues or severe OS scheduler contention can exceed wall-clock targets):

| Benchmark | Acceptance Target (Responsive Unattached Windows) |
|---|---|
| `effective_work_area()` + `solve_dock_layout()` (≤ 8 slots) | **< 5 µs** median |
| `win_event_proc` store-only fast path (0 locks, 0 Win32) | **< 1 µs** median |
| Untracked `LOCATIONCHANGE` drain (1,000 events) | **< 200 µs**, 0 worker commands |
| Tracked `LOCATIONCHANGE` coalescing (500 events, 1 HWND) | Collapses to **1** worker command (≥ 99% coalesced) |
| Worker command latency (active docks / hung target) | p50 **≤ 0.5 ms**, p99 **≤ 5 ms** (hung target p99 **≤ 10 ms**) |
| Idle CPU (60 s `GetProcessTimes`) | Disabled: **≤ 0.05%** delta, 0 wakeups; 2 settled docks: **≤ 0.1%**, 0 verify wakeups |
| Working-set RSS delta | Disabled: **≤ +256 KiB**; 4 active docks: **≤ +2 MiB** |
| Bounded shutdown (`ShutdownDockRelease`, 2 active + 1 hung) | **≤ 1,500 ms** target (responsive restored; hung/unresolved logged & skipped) |

---

## 12. Remaining Risks & Genuine Windows Platform Limitations

1. **Non-Universal Async Placement (`SWP_ASYNCWINDOWPOS` / `WPF_ASYNCWINDOWPLACEMENT`):** Only asynchronous across unattached input queues; externally attached input queues can block synchronously.
2. **Same-Process HWND Reuse:** No kernel HWND generation counter; defensive validation via `EVENT_OBJECT_DESTROY` + `WindowIdentity`, not an absolute guarantee.
3. **No System-Wide Work-Area Reservation:** Unmanaged native `Win+Up` maximize uses OS `raw_work_area()`; mitigated by per-slot `always_on_top`.
4. **UIPI (Elevated Windows):** Non-elevated ZoneFlow receives `ERROR_ACCESS_DENIED` (`IdentityVerification::QueryFailure` / `Blocked (Elevated)`).
5. **Unresponsive Applications:** Windows cannot force a frozen app to restore on detach or exit; handled fail-closed via quarantine and honest shutdown logging.
6. **App-Enforced Min Sizes & Custom Chrome:** Handled via post-landed DWM frame validation, optional auto-fit within floor, and `Blocked (Min Size)` rollback.
7. **Single-Monitor & Virtual Desktops:** Single-monitor `SPI_GETWORKAREA` scope; DWM-cloaked windows excluded from live selection.

---

## 13. Summary of Finalization Corrections (`8be3615` Self-Audit & Hardening)

| Finalization Item | Architectural Resolution |
|---|---|
| **Shutdown reconciliation vs. queued attach intents (§3.2 #5, §7.3)** | Added mandatory `PendingMoveQueue::clear_all_queued()` at the start of `ShutdownDockRelease` (before active polling, quarantine probes, or restore enqueue) so `finish_active(Settled)` and `reconcile_quarantined(true)` can **never** promote a pre-shutdown attach/resize/relayout intent during teardown. |
| **Safe tiling geometry across async expansion, shrinking, partial failure & unresolved rollback (§4.1 #4)** | Defined a two-layer conservative tiling envelope (`committed_reservations` + ephemeral `in_flight_reservations` union) in `Inner::effective_work_area()` — protecting wider strips during in-flight expansion without phantom commits, preserving wider prior strips during in-flight shrinking, advancing `G` → `G+1` on settled partial-failure rollback, and retaining a tagged quarantine exclusion strip if a stranded live window physically occupies an edge. |
| **Genuinely bounded native delivery & causal ordering across ALL producers (§6.2)** | Replaced per-tick rate limiting with single-in-flight ordered `DockLifecycleBatch` (cap 64 events/batch, out-of-band `lifecycle_ack_gen` via `NativeNotifier::post_wake()`), enforcing a hard `<= tracked_hwnds.len() + 3` in-flight bound in `cmd_tx` across ALL producers while preserving exact WinEvent causal order and `DESTROY`-preserving ring overflow fallback to `DockReconcile`. |
| **End-to-end Stage 0 source-code symbol audit (`da400a1`)** | Fixed `ShutdownHandle::is_shutting_down()` (`src/platform/native/queue.rs:674`, replacing erroneous `is_triggered()`), anchored out-of-band wakes to `NativeNotifier::post_wake()` (`queue.rs:438`), and verified all 7 work packages, 12 regression-matrix items, CI gates, and zero-dependency guarantees. |
