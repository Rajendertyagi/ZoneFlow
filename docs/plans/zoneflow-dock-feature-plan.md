# ZoneFlow — Dock Feature Plan (Stage 1 Authoritative Architecture — Finalized)

- **Document Status:** PLAN MODE ONLY — Stage 1 Authoritative Architecture (Milestone 1 APPROVED at `52f44a9`; Milestone 2 APPROVED at `32e27f2`; Milestone 3 plan updated against `32e27f2` per independent plan audit — awaiting independent Milestone 3 plan sign-off before implementation).
- **Scope:** Stage 1 — Generic Screen-Edge Docking (single-monitor `SPI_GETWORKAREA`, four screen edges, multiple reserved & non-reserved docks, native GPUI UI, hotkeys, tray, atomic persistence).
- **Deferred Scope (No Premature Infrastructure):** Stage 2 (App-to-App Docking / `make_room` / `hide_with_target`) and Stage 3 (`companion/` WebView2 `zoneflow-web.exe` / GMcp preset).
- **Repository Baseline:** `main` @ `32e27f2` (Milestone 1 & Milestone 2 APPROVED; all six GitHub CI gates green on run `52703253206`; zero new dependencies).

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
   - One worker post-step synchronization/notification pipeline (`flush_worker_side_effects`, `src/api/worker.rs:32–66`).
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
| `api` | `src/api/state/mod.rs` & `src/api/worker.rs` | `Inner::raw_work_area()`, `Inner::effective_work_area()`, `Inner::dock_protected_hwnds()`, `Inner::claim_dock_tentative()`, `Inner::release_dock_slot()`, `Inner::release_dock_hwnd()`, `Inner::history: Vec<Snapshot>`, `Inner::save()`, `Inner::save_to()`, `Inner::saved_baseline_config()`, `Inner::persist_patched_saved()`, `Inner::revert_draft()`, `Inner::reload_from_disk()`, `flush_worker_side_effects` (`src/api/worker.rs:32–66`). |

---

## 3. Ownership, Quarantine Serialization & Transaction Safety (Re-Audit P1 #1)

### 3.1 Exact Synchronization Contract (`NativeQueue::dock_protection` & Synchronous Pre-Mutation Protection)
Verified against `src/platform/native/queue.rs:235–310` and `src/api/state/mod.rs:275–299`:
- **`NativeMutationGuard` (`try_begin_native_mutation`):** Exclusively for native-thread non-dock mutations (e.g., drag-start restore in `hooks.rs:583`). It checks `if g.protected.contains(&hwnd) { return None; }` and **rejects** dock-protected HWNDs. **Dock-owned mutations NEVER call `try_begin_native_mutation`.**
- **`try_claim_dock_protected(hwnd)` (`queue.rs:253`):** Mutating worker-thread pre-claim; returns `false` without blocking if `native_busy[hwnd] > 0`, otherwise marks `hwnd` protected and returns `true`.
- **`is_dock_protected(hwnd)` (`queue.rs:267`):** Read-only O(1) query used by native hooks, Auto-Snap (`hooks.rs:489`), and drag-start restore (`hooks.rs:557`).
- **Mandatory Synchronous Native Protection Before Every Initial Dock Mutation (`Inner::claim_dock_tentative`, `src/api/state/mod.rs:275–299`):**
  - Milestone 1's `coordinator::attach_slot` (`src/api/dock/coordinator.rs:154`) calls `ownership.claim_tentative(...)` in memory only, which leaves a race window before `flush_worker_side_effects` publishes to `NativeQueue::dock_protection`.
  - **Milestone 2 Hard Contract:** Every initial dock attachment entry point (manual Attach, `Apply` attaching a matched window, `WindowShown` auto-reattach, startup auto-attach / launch-match, and ambiguity-picker resolution) MUST invoke **`Inner::claim_dock_tentative(hwnd, slot_id, false, notifier)`** (`src/api/state/mod.rs:275–299`) **synchronously before** calling `coordinator::attach_slot`, `plan_and_dispatch_relayout`, `capture_window_state`, or any Win32 mutation (`show_window_async` / `place_window_once`).
  - **Busy Rejection (`Err("native_mutation_in_progress")`):** If `zoneflow-native` currently holds a `NativeMutationGuard` on `hwnd`, `Inner::claim_dock_tentative` atomically rolls back `DockOwnershipRegistry` and returns `Err("native_mutation_in_progress")` without mutating `hwnd` or enqueuing a `PendingMove`. Callers handle this non-fatally by scheduling a bounded retry (`50 ms` interval via existing `next_verify_at()`, max 3 attempts / `300 ms`) before surfacing `Deferred (Window Busy)` (interactive Attach/Apply) or cleanly yielding (auto-reattach).
  - **Coordinator Alignment:** `coordinator::attach_slot` remains idempotent when `ownership` already holds `WindowOwner::Docked(slot_id)` from `Inner::claim_dock_tentative` (and production API wrappers assert the synchronous claim succeeded first), guaranteeing **zero** code path can issue an initial dock Win32 mutation while `NativeQueue::dock_protection` is unprotected.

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
4. **Safe `effective_work_area()` Throughout Asynchronous Relayout (Pre-Dispatch Combined Envelope Validation, Tiling Deferral & Cross-Generation Quarantine Preservation):**
   - All participating HWNDs stay protected in `DockOwnershipRegistry` across the entire relayout generation.
   - **Three-source un-clamped envelope (`combined_work_area`):** `Inner` maintains `committed_reservations: Vec<DockReservation>` (mutated **only** via atomic `replace_dock_reservations()` after landed-frame verification passes), ephemeral `in_flight_reservations: Option<Vec<DockReservation>>` (candidate reserved strips for active generation `G`), and `quarantined_exclusions: BTreeMap<String, QuarantinedExclusion>` (exact observed occupied edge strips of live stranded `Quarantined` slots, never promoted to `committed_reservations`). Pure **`core::dock::combined_work_area(raw, committed, in_flight, quarantined) -> Result<Rect, DockReservationError>`** computes the exact **un-clamped** per-edge union across all three sets — **never silently clamping away occupied space**:
     - **Pre-dispatch validation:** Before dispatching generation `G`, validate both post-settle safety (`combined_work_area(raw, &candidate_G, None, quarantined)`) and transient safety (`combined_work_area(raw, committed, Some(&candidate_G), quarantined)`):
       - If `candidate_G ∪ quarantined` violates `480×320`: **reject `candidate_G` before dispatch**.
       - If `candidate_G ∪ quarantined` is valid (`>= 480×320`) **and** `committed ∪ candidate_G ∪ quarantined` is valid (`>= 480×320`): dispatch `G` normally; `effective_work_area()` returns the combined envelope — protecting wider strips during **expansion / new attach** without phantom commits, and retaining wider prior strips during **shrinking / detach** until verified.
       - If `candidate_G ∪ quarantined` is valid, **but** the transient combined union `committed ∪ candidate_G ∪ quarantined` falls below `480×320` (e.g., moving a wide dock from `Left` to `Right` in one generation): **never clamp occupied space** — latch `Inner::tiling_deferred_for_relayout = true` so affected tiling, Auto-Snap, and retile operations are **deferred cleanly** until generation `G` verifies and commits (or settles rollback), at which point `in_flight_reservations` clears and any deferred `auto_retile_on_dock_change` runs against the newly committed `effective_work_area()`.
   - **Settled partial-failure rollback:** If Slot B fails in generation `G` (min-size floor breach, UIPI, etc.) and its rollback via `PendingMoveQueue::enqueue` **settles** (or `ConfirmedGoneOrReplaced`), drop Slot B from `in_flight_reservations`, advance to `generation = G+1`, run `solve_dock_layout()` over the remaining healthy slots (respecting any active `quarantined_exclusions`), relayout dependent slots (e.g., `Left`/`Right` reclaiming a corner after a `Top` dock fails), validate the `G+1` combined envelope, and atomically swap `committed_reservations` via `replace_dock_reservations()` (clearing `in_flight_reservations` and `tiling_deferred_for_relayout`) once `G+1` verifies.
   - **Unresolved / quarantined rollback preserved across layout generations:** If Slot B's rollback times out or hangs (`Quarantined`) while Slot B is still live:
     - If Slot B is confirmed live (`IdentityVerification::Match` or `QueryFailure`) and its last observed visible frame (`read_visible_frame`) physically occupies its dock edge strip (whether from a prior committed reservation OR a partially landed initial attach/expansion), record its exact un-clamped occupied strip in `Inner::quarantined_exclusions` and **preserve it across all subsequent layout generations (`G`, `G+1`, `G+2`, …)** until Slot B reconciles or is `ConfirmedGoneOrReplaced`.
     - Every subsequent `solve_dock_layout()` for healthy slots treats active `quarantined_exclusions` as immutable reserved constraints; if `committed ∪ quarantined_exclusions` leaves `< 480×320`, tiling/Auto-Snap is cleanly deferred (`WorkAreaConstrainedByQuarantine`) rather than silently clamping away or overlapping a live stranded window.
     - If Slot B never entered the dock strip (still at its floating/original rect), add **zero** entry to `quarantined_exclusions` while retaining `DockOwnershipRegistry` protection so tiling/Auto-Snap never move it.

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

### 5.3 WinEvent Callbacks, Hook Lifetime, Missed Drag-End Recovery & Delayed Minimize/Restore Verification
1. **Store-Only Reentrancy-Safe Callbacks (`src/platform/native/hooks.rs:41–84`):** Preserves `hooks.rs`'s `WIN_EVENT_GUARD` (`Cell<bool>`) + store-only `win_event_proc` (0 Win32 calls, 0 mutex locks, 0 message pumping; [Microsoft Learn `SetWinEventHook`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwineventhook)).
2. **Exact Hook Registrations & Lifetime (Corrected for `Pending` / `Quarantined`):**
   - At `52f44a9`, `NativeLoop` registers only `EVENT_OBJECT_SHOW` and `EVENT_SYSTEM_MOVESIZESTART`.
   - Stage 1 keeps dock lifecycle hooks (`DESTROY`, `MOVESIZESTART`, `MOVESIZEEND`, `MINIMIZESTART..=MINIMIZEEND`) and pre-filtered `LOCATIONCHANGE` installed whenever **any** slot is `Active`, `Minimized`, `Pending`, `Releasing`, OR **`Quarantined`** — ensuring `EVENT_OBJECT_DESTROY` or state transitions on pending/quarantined HWNDs are never missed. They are unhooked only when 0 slots are in any of those states. `SHOW` stays hooked when `auto_snap_enabled || dock_watching_show`.
3. **Overlay Broadcast/DPI Routing:** `hidden` (`src/platform/native/mod.rs:593`) is `HWND_MESSAGE` (receives no broadcasts per [Microsoft Learn *Window Features*](https://learn.microsoft.com/en-us/windows/win32/winmsg/window-features)). `overlay` (`src/platform/native/mod.rs:616`, `overlay_wndproc` in `src/platform/native/overlay.rs:80`) is a top-level `WS_POPUP` window alive for the entire `NativeLoop` lifetime and handles `WM_DISPLAYCHANGE` ([Learn](https://learn.microsoft.com/en-us/windows/win32/gdi/wm-displaychange)), `WM_SETTINGCHANGE` (`SPI_SETWORKAREA` / `"WorkArea"` / null, [Learn](https://learn.microsoft.com/en-us/windows/win32/winmsg/wm-settingchange)), and `WM_DPICHANGED` ([Learn](https://learn.microsoft.com/en-us/windows/win32/hidpi/wm-dpichanged)).
4. **Missed Drag-End (`EVENT_SYSTEM_MOVESIZEEND`) Recovery via Native Win32 `GetGUIThreadInfo`:**
   - Because `MOVESIZEEND` can be missed due to WinEvent ring overflow, modal/focus interruption, or mid-drag window destruction, `in_user_movesize = true` MUST NEVER remain stuck indefinitely.
   - Using existing `windows = "0.62"` (`Win32_UI_WindowsAndMessaging` + `Win32_UI_Input_KeyboardAndMouse`, zero new crates): while any slot has `in_user_movesize == true`, `zoneflow-worker` schedules a low-frequency bounded check (`250 ms` via existing `next_verify_at()`; **0 wakeups when no slot is being dragged**) and also runs it during `DockReconcile`:
     1. Run `verify_window_identity_detailed(&slot.identity)`: if `ConfirmedGoneOrReplaced` → clear `in_user_movesize`, release ownership/reservations, and transition to `Idle`.
     2. Query `GetWindowThreadProcessId(hwnd, None)` → `GetGUIThreadInfo(tid, &mut info)` ([Microsoft Learn `GetGUIThreadInfo`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getguithreadinfo), [`GUITHREADINFO`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-guithreadinfo)) and test `(info.flags & GUI_INMOVESIZE).0 != 0 && info.hwndMoveSize == hwnd`.
     3. Require **2 consecutive negative checks** (avoiding false-positive termination during transient modal sub-loops) before concluding `MOVESIZEEND` was missed; once confirmed ended, clear `in_user_movesize = false` and invoke the exact same post-drag completion handler as `MOVESIZEEND` (`drag_to_undock` threshold check → `learn_size_on_drag` → snap-back if needed).
     4. **UIPI / Query Failure Fallback:** If `GetGUIThreadInfo` fails (e.g., `ERROR_ACCESS_DENIED`), fall back to bounded inactivity recovery (`1,500 ms` with unchanged `read_visible_frame` and left mouse button released via `GetAsyncKeyState(VK_LBUTTON)`) before finalizing or quarantining fail-closed.
5. **Delayed Minimize / Restore Transitions (`MINIMIZESTART` / `MINIMIZEEND`, Microsoft Learn):**
   - Per [Microsoft Learn Event Constants](https://learn.microsoft.com/en-us/windows/win32/winauto/event-constants), `EVENT_SYSTEM_MINIMIZESTART` signals a window is *about to be* minimized, and `EVENT_SYSTEM_MINIMIZEEND` signals it is *about to be* restored — **not** that the transition has completed, and animated/Electron windows routinely take `> 100 ms` to finish transitioning.
   - Stage 1 therefore **never** mutates reservations on the raw event alone and **never** relies on a single-shot check: on `MINIMIZESTART` / `MINIMIZEEND`, the worker records `PendingVisibilityTransition { expected_iconic: bool, deadline: Instant, next_poll_at: Instant }` (`poll_interval = 40 ms`, `deadline = now + 600 ms` matching `DEFAULT_MOVE_DEADLINE_MS`), scheduled via existing `next_verify_at()` (**0 idle wakeups when no transition is pending**):
     - A newer opposite event (`MINIMIZESTART` → `MINIMIZEEND` or vice versa) overwrites `PendingVisibilityTransition` (last-event-wins with a fresh `600 ms` deadline).
     - Each poll verifies `verify_window_identity_detailed` (`ConfirmedGoneOrReplaced` releases cleanly) and observes `IsIconic(hwnd)` + `IsWindowVisible(hwnd)` + `read_visible_frame(hwnd)`:
       - When `expected_iconic == true` and `IsIconic(hwnd) == true` is confirmed → clear transition, suspend reservation atomically via `replace_dock_reservations()`, set `Status::Minimized`.
       - When `expected_iconic == false` and `!IsIconic(hwnd) && IsWindowVisible(hwnd)` is confirmed → clear transition, run `solve_dock_layout()`, and re-attach through `PendingMoveQueue`.
     - On `600 ms` deadline expiry without reaching `expected_iconic` (e.g., app cancelled its own minimize/restore): clear `PendingVisibilityTransition` and reconcile from actual observed state (`IsIconic` / `IsWindowVisible` / `read_visible_frame`) without corrupting reservations or leaking wakeups.

---

## 6. Worker Pipeline Reuse, Fixed-Credit Backpressure & Lifecycle (Re-Audit P1 #3, P2 #5/#6 & `52f44a9` Plan Audit)

### 6.1 Reusing the Existing Worker Synchronization & Notification Pipeline (`src/api/worker.rs:32–66`)
At `52f44a9`, `flush_worker_side_effects` (`src/api/worker.rs:32–66`) already unifies command-path and verification-tick side-effect synchronization (`set_zones`, `sync_unsnap_mirror`, `sse_tx` `state-changed`, and `sync_dock_protected`), and `run_worker_loop_with` (`src/api/worker.rs:504–604`) runs the starvation-free `next_verify_at()` scheduler.

**Milestone 2 Extension (Extending `flush_worker_side_effects` Without New Loops or Threads):**
1. Extend `flush_worker_side_effects` (`src/api/worker.rs:32–66`) with one additional dirty-gated out-of-band sync block — and call out-of-band ack/state publication **unconditionally on both `Ok` and `Err` command outcomes** in `run_worker_loop_with` (`src/api/worker.rs:582–595`):
   - Unconditionally (regardless of whether `handle()` returned `Ok` or `Err`) if `inner.dock_runtime.native_state_dirty` or any producer ack generation advanced: publish tracked-HWND binding map (`tracked_hwnds: HashMap<isize, u64>` mapping `hwnd -> binding_epoch`), `watching_show`, `hooks_needed`, `state_gen`, and the **4 scalar `u64` producer ack generations** (`geometry_ack_gen`, `lifecycle_ack_gen`, `work_area_ack_gen`, `reconcile_ack_gen`) directly into `NativeQueue`'s **overflow-safe out-of-band state** (Section 6.2) + call `notifier.post_wake()` (`src/platform/native/queue.rs:438`), then `mark_native_state_synced()`.
2. **Starvation-Free Worker Loop & Immediate Shutdown Gate (`src/api/worker.rs:525–604`):** `next_verify_at()` incorporates `PendingMoveQueue` + `PendingVisibilityTransition` + active `in_user_movesize` recovery checks + active `startup_match_deadline` + bounded busy-claim retries (block on `rx.recv()` when `None` for 0 idle wakeups; check live `shutdown.is_shutting_down()` at loop entry AND immediately before every mutation dispatch inside verification ticks per Section 7.3).

### 6.2 Overflow-Safe Native Sync, Fixed Global Batch Credits (`<= 4` Hard Cap) & Event Recovery (`native/queue.rs:328–346`)
At `52f44a9`, `NativeQueue::push` (`src/platform/native/queue.rs:328–346`) evicts the oldest replaceable `NativeMessage` when `items.len() >= QUEUE_CAP (256)`, and `cmd_tx`/`cmd_rx` (`src/bin/screenlayout.rs:112`) is an unbounded `mpsc::channel()`. Pruning per-HWND in-flight maps on `state_gen` changes would break the promised queue bound because unread commands for pruned HWNDs remain inside `cmd_tx`. Therefore, Milestone 2 uses **fixed global batch credits** with **zero per-HWND in-flight credit pruning**:

1. **Overflow-Safe Out-of-Band Native Sync & 4 Scalar Ack Generations (NEVER in evictable FIFO `items`):**
   - Store dock native sync state (`tracked_hwnds: HashMap<isize, u64>` mapping `hwnd -> binding_epoch`, `watching_show: bool`, `hooks_needed: bool`, `state_gen: u64`, `show_hook_installed_gen: u64`) and **four plain scalar `u64` producer ack generations** (`geometry_ack_gen`, `lifecycle_ack_gen`, `work_area_ack_gen`, `reconcile_ack_gen`) inside `NativeQueue`'s **independent short-locked out-of-band mutex** (alongside `dock_protection: Mutex<DockProtectionState>`, completely immune to FIFO `QUEUE_CAP` eviction), woken via existing `NativeNotifier::post_wake()` (`src/platform/native/queue.rs:438`).
   - `zoneflow-native` reads `state_gen` and all 4 scalar ack generations on every wake/drain tick — guaranteeing tracked HWNDs, binding epochs, hook lifetimes, and producer acks can **never** be dropped by FIFO queue overflow.
2. **Store-Only Bounded Callback Buffers (`src/platform/native/hooks.rs`):**
   - `WIN_EVENT_GEOMETRY_PENDING` (cap 512): `EVENT_OBJECT_LOCATIONCHANGE` only, pre-filtered against thread-local `DOCK_TRACKED_HWNDS` (zero locks, zero Win32 calls). On overflow, drops oldest geometry entries **and** sets thread-local `WIN_EVENT_GEOMETRY_OVERFLOW: Cell<bool> = true` (store-only).
   - `WIN_EVENT_LIFECYCLE_PENDING` (cap 512): `SHOW`, `DESTROY`, `MOVESIZESTART`, `MOVESIZEEND`, `MINIMIZESTART`, `MINIMIZEEND`. Never evicted by geometry storms.
3. **Fixed Global Batch Credits Across ALL Dock Producers (Strict Constant `<= 4` Commands Total in `cmd_tx`):**
   - **1 Global Credit — `CommandPayload::DockGeometryBatch { gen: u64, updates: Vec<(isize, u64)> }`:** `zoneflow-native` coalesces latest geometry updates per `(hwnd, binding_epoch)` into a bounded local map (cap `64` entries; on local overflow sets `geometry_overflow = true`), and sends at most **1 batch in-flight globally** (`geometry_sent_gen == geometry_ack_gen`).
   - **1 Global Credit — `CommandPayload::DockLifecycleBatch { gen: u64, events: Vec<LifecycleEvent> }`:** Covers `WindowShown { hwnd, auto_snap_eligible }`, `Destroyed { hwnd, binding_epoch }`, `MoveSizeStart { hwnd, binding_epoch }`, `MoveSizeEnd { hwnd, binding_epoch }`, `MinimizeStart { hwnd, binding_epoch }`, `MinimizeEnd { hwnd, binding_epoch }`. Sends at most **1 batch in-flight globally** (`lifecycle_sent_gen == lifecycle_ack_gen`, up to 64 events/batch), preserving **exact FIFO WinEvent causal order** (collapsing only *consecutive* identical `(hwnd, binding_epoch, kind)` duplicates, never reordering distinct kinds such as `MINIMIZESTART` → `MINIMIZEEND` or `DESTROY` → `SHOW`).
   - **1 Global Credit — `CommandPayload::DockWorkAreaChanged { gen: u64 }`:** Coalesced latest-wins, at most **1 in-flight globally** (`work_area_sent_gen == work_area_ack_gen`).
   - **1 Global Credit — `CommandPayload::DockReconcile { gen: u64, reasons: ReconcileReasons }`:** Coalesced bitwise-OR of reason flags (`lifecycle_overflow`, `geometry_overflow`, `startup_hook_ready`, `drag_recovery`), at most **1 in-flight globally** (`reconcile_sent_gen == reconcile_ack_gen`).
   - **Hard Constant Bound & Unconditional Ack Invariant:** Credits are **NEVER** released by `state_gen` changes, HWND replacement, or local buffer pruning — a credit is released **solely** when `zoneflow-worker` finishes processing that batch and advances its scalar `u64` ack generation out-of-band. **Crucially, ack advancement and out-of-band publication + `post_wake()` MUST execute unconditionally even when command processing returns `Err`** (in `run_worker_loop_with`, `src/api/worker.rs:582–595`, outside the `if succeeded` branch), so a failing handler can never leak a global credit or permanently stall batch delivery. Even if `zoneflow-worker` stalls indefinitely while HWNDs churn arbitrarily fast, dock producers can place **at most 4 commands total** in unbounded `cmd_tx`.
4. **Stale Binding Event Rejection (`binding_epoch`):**
   - Every tracked-HWND entry in `DockGeometryBatch` and `DockLifecycleBatch` carries the `binding_epoch: u64` read from `tracked_hwnds` when queued.
   - `zoneflow-worker` drops any incoming geometry or tracked-HWND lifecycle event where `event.binding_epoch != slot.identity_epoch` (or where `hwnd` is no longer bound to a tracked slot) — preventing stale pre-detach/pre-recycle events from mutating a newly bound window, `in_user_movesize`, minimize state, or reservations.
5. **Honest Bounded Overflow Recovery (Lifecycle Overflow + Geometry Overflow):**
   - **Lifecycle Overflow:** Both `WIN_EVENT_LIFECYCLE_PENDING` (cap 512) and `zoneflow-native`'s local pending lifecycle ring (cap 512) are strictly bounded FIFO rings. On overflow (>512 pending events, even if all 512 are `DESTROY`), evict the oldest entry (preferring non-`DESTROY` if present, otherwise oldest `DESTROY`), latch `reasons.lifecycle_overflow = true`, and trigger the single gated `DockReconcile`:
     - **Bounded identity & state invalidation (`O(slots)` ≤ 8):** `zoneflow-worker` runs `verify_window_identity_detailed()` + `observe_window_state()` + `GetGUIThreadInfo` drag-end check (Section 5.3 #4) across all bound slots (`Active`, `Minimized`, `Pending`, `Releasing`, `Quarantined`), invalidating any `ConfirmedGoneOrReplaced` HWND (recovering dropped `DESTROY`) and resyncing missed minimize/restore/movesize transitions.
     - **Missed `SHOW` recovery for watching slots:** When `reasons.lifecycle_overflow && watching_show`, `DockReconcile` runs a single bounded top-level match pass (`platform/win32/matching.rs`) against watching `auto_reattach`/`startup_match_deadline` slots (zero continuous polling).
   - **Geometry Overflow:** When `WIN_EVENT_GEOMETRY_OVERFLOW` (or local geometry map cap) triggers, `zoneflow-native` latches `reasons.geometry_overflow = true` on `DockReconcile`. On `zoneflow-worker`, `DockReconcile(geometry_overflow)` observes `read_visible_frame` for every settled `Active` (non-`in_user_movesize`, non-`in_flight`) bound slot and reconciles any missed position/size drift without requiring an extra `LOCATIONCHANGE` event.

### 6.3 Resize-Loop Prevention, Race-Free Startup Matching, Auto-Snap Parity & Manual Detach Latch
1. **Three-Layer Resize-Loop Prevention:**
   - **Layer 1:** Per-HWND **150 ms self-move suppression window** + `±2 px` expected-rect tolerance on `DockGeometryBatch`.
   - **Layer 2:** `in_user_movesize` (`MOVESIZESTART` → `MOVESIZEEND` or confirmed `GetGUIThreadInfo` recovery per Section 5.3 #4) suspends programmatic snap-back mid-drag; on drag end, inner-edge drag learns new size (`learn_size_on_drag`) via `save_dock_geometry_only()` (Section 7.2), while titlebar drag-away (`> drag_undock_threshold_px`) cleanly undocks and sets `auto_reattach_suppressed = true`.
   - **Layer 3:** Bounded `PendingMove` retries (`max_attempts = 3`, `600 ms` deadline) transitioning to `ClampedByApp` / `Quarantined` on app refusal.
2. **Closing the Startup Hook-Registration / Launch / Window-Matching Race (Zero New Threads or Polling):**
   - When `dock.enabled == true` and any slot has `enabled && (auto_attach_on_startup || auto_launch_on_startup || auto_reattach)`:
     1. `zoneflow-worker` publishes `watching_show = true` and `hooks_needed = true` to `NativeQueue`'s out-of-band state and calls `notifier.post_wake()` **before** running initial matching or spawning any startup apps.
     2. Slots with `auto_attach_on_startup` run an immediate live-window match pass (`platform/win32/matching.rs`); if 0 live matches and `auto_launch_on_startup == true`, launch via `platform/launcher.rs` and arm a **10 s bounded deadline (`startup_match_deadline: Instant`)** per launched slot (and run one immediate post-launch check).
     3. On `zoneflow-native`, whenever `SetWinEventHook(EVENT_OBJECT_SHOW)` transitions from uninstalled → installed while `watching_show == true`, `zoneflow-native` increments out-of-band `show_hook_installed_gen` and triggers the single gated `CommandPayload::DockReconcile { reasons: ReconcileReasons { startup_hook_ready: true, .. } }`.
     4. On `DockReconcile(startup_hook_ready)` — and once as a final bounded check right before declaring `Status::LaunchTimedOut` at `startup_match_deadline` — `zoneflow-worker` runs a single bounded top-level match pass against armed `startup_match_deadline` / `auto_reattach` slots. Any window shown *between* `launch()` and `SetWinEventHook(EVENT_OBJECT_SHOW)` is therefore deterministically matched with zero continuous polling.
3. **Preserving Existing Auto-Snap Eligibility, `SHOW_SETTLE` (400 ms) Debounce & `attempted`/`snapped` Invariants (`src/platform/native/hooks.rs:33, 467–514`):**
   - **No-dock fast path (`dock_watching_show == false`):** `hooks.rs` executes the **exact** existing `CommandPayload::AutoSnapWindow { hwnd }` path unchanged (100% no-dock parity).
   - **Dock-watching path (`dock_watching_show == true`):**
     - `EVENT_OBJECT_SHOW` continues to pass through `hooks.rs`'s existing `show_debounce.observe(hwnd, at)` and **`SHOW_SETTLE` (`400 ms`) debounce** so Electron/UWP windows settle their real size, class, and visibility before either Dock or Auto-Snap evaluates them.
     - Once settled on `zoneflow-native`, compute:
       - `dock_candidate`: cheap native pre-filter (`IsWindow`, `IsWindowVisible`, `!IsIconic`, `!is_dock_protected(hwnd)`, `pid != own_pid`, not in `AUTO_SNAP_EXCLUDED_CLASSES`) so tooltips, menus, and own windows never cross to the worker.
       - `auto_snap_ok`: `self.auto_snap_enabled && self.enabled && !self.attempted.contains_key(&hwnd) && !self.snapped.contains(&hwnd) && auto_snap_eligible(&facts)` (preserving the exact `gather_auto_snap_facts` + `auto_snap_eligible` filter matrix in `hooks.rs:90–185`).
     - Drop immediately on `zoneflow-native` if `!dock_candidate && !auto_snap_ok`.
     - Otherwise, insert `self.attempted.insert(hwnd, now)` **only when `auto_snap_ok == true`**, and enqueue `LifecycleEvent::WindowShown { hwnd, auto_snap_eligible: auto_snap_ok }` into the bounded `DockLifecycleBatch` (1 global credit).
     - On `zoneflow-worker`, evaluate armed dock slots **before** Auto-Snap in the same single-threaded turn:
       - **1 unique dock match:** Claim atomically via `Inner::claim_dock_tentative()` (Section 3.1), skip Auto-Snap (and if `auto_snap_eligible`, emit `AutoSnapResult { hwnd, snapped: false }` so `attempted` stays clean).
       - **`> 1` candidates or `> 1` competing slots:** Set `Status::Ambiguous` / `Status::CompetingSlots` (never auto-selects), skip Auto-Snap.
       - **0 dock matches:** If `auto_snap_eligible && !is_dock_protected(hwnd)`, run the **exact existing** `auto_snap_window` handler and send `AutoSnapResult` back to `zoneflow-native` unchanged.
4. **Manual Detach Latch:** Explicit user **Detach**, **Drag-to-Undock**, **Maximize Override**, or **Hotkey/Tray Toggle-Off** sets ephemeral `auto_reattach_suppressed = true`, cleared only on explicit user Attach, slot re-enable, fresh launch after prior window closes, or app restart.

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

### 7.2 Four-State Semantics, Asynchronous Apply Settlement, Drag Geometry Saves & Draft Isolation
Verified against `src/api/state/mod.rs:847–968`:
- **Explicit Apply vs. Save Isolation:**
  - **Save** atomically writes `Draft` → `Saved` (`ScreenLayout.json`) via `save_config_to()` (`src/core/config/io.rs`) — **zero live window mutations**.
  - **Undo / Redo (`Inner::history`):** Updates `Draft` only; live runtime reconciles only when the user clicks **Apply** (consistent with existing zone/profile behavior).
  - **Discard (`revert_draft`) / Reload (`reload_from_disk`):** `revert_draft` resets `Draft` to `Saved` without tearing down live docks until **Apply**; `reload_from_disk` reloads `Draft` + `Saved` and reconciles live runtime cleanly.
- **Asynchronous `Apply` Settlement & Failed-Slot Semantics (`apply_epoch` + originating `tx_id` binding):**
  - Because dock `Apply` dispatches asynchronous `PendingMove`s and subsequent automatic relayouts (`replan_after_partial_failure`, `replan_remaining_healthy_slots`, `ReconcileRelayoutNeeded`, `ClampedByApp` expansion, or display/DPI work-area changes) can advance `layout_generation` before a slot settles, `Inner` tracks pending Apply configs using a monotonic **`apply_epoch: u64`** (incremented **only** on explicit `Apply` or `reload_from_disk`, **never** on automatic relayouts) and per-slot `pending_apply_slots: BTreeMap<String, (u64, u64, DockSlotConfig)>` storing `(apply_epoch, originating_tx_id, slot_cfg)` + `pending_apply_removals: BTreeMap<String, (u64, u64)>` storing `(apply_epoch, originating_tx_id)`:
    1. **Immediate at `Apply` dispatch (zero disk writes):** Increment `apply_epoch`. Global non-geometry flags (`enabled`, `auto_retile_on_dock_change`, `restore_on_exit`, `drag_undock_threshold_px`) and slots requiring **no** async window move (disabled slots, watching/unattached slots with no live window) commit to `applied_dock_global` / `applied_dock_slots` immediately. Slots with in-flight moves (`Pending` / `RelayoutInFlight` / `Releasing`) store `(apply_epoch, mv.tx_id, slot_cfg)` in `pending_apply_slots` (or `(apply_epoch, mv.tx_id)` in `pending_apply_removals` for deleted slots), stamp `mv.apply_epoch = apply_epoch` on the dispatched `PendingMove`, and do **not** overwrite `applied_dock_slots[slot_id]` at dispatch time.
    2. **Surviving automatic relayouts & rejecting older transactions:** Automatic relayouts advance `layout_generation` without incrementing `apply_epoch` and **carry forward** the slot's `(apply_epoch, new_mv.tx_id)` onto any replacement `PendingMove` they dispatch (updating `originating_tx_id` to `new_mv.tx_id` **only** when that automatic replan replaces the slot's move for the same `apply_epoch`). When a transaction settles (`ReadyToCommit`, `MoveSettled`, or `DetachCompleted` / `ConfirmedGoneOrReplaced`), promote its pending entry into `applied_dock_slots` (or remove it for `pending_apply_removals`) **only if both `mv.apply_epoch == entry.apply_epoch == current_apply_epoch` AND `mv.tx_id == entry.originating_tx_id`**, then clear the pending entry. If an older transaction settles after a newer `Apply` (or after a newer replan transaction replaced it), it is **ignored** and can **never** promote a newer configuration.
    3. **Failed slots (pre-dispatch validation failure, min-size rollback `Blocked (Min Size)`, UIPI `Blocked (Elevated)`, `LaunchTimedOut`, or `Quarantined` without landing):** Clear the slot's pending entry on terminal failure and **retain `applied_dock_slots[slot_id]` at its prior applied config** (or absent if never previously applied); never overwrite it with the failed draft config, and record the failure reason in `ManagedSlotRuntime::last_error` / `DockSlotStatus`.
    4. **`ClampedByApp` (succeeded with app-enforced expansion within `480×320`):** Promote `applied_dock_slots[slot_id]` from `pending_apply_slots` while keeping the user's configured `size_value` and `size_unit` intact (actual landed thickness is tracked in `committed_reservations` / `last_landed_rect` and surfaced via `Status::ClampedByApp`).
- **Backup-Before-Write Inside `save_config_to(path, cfg)` (`src/core/config/io.rs`):** Covers **every** persistence entry point. Before the first v3 write over an on-disk `schema_version < 3` file, atomically creates `<path>.v2.backup` (`.tmp` → rename) without overwriting an existing backup; **aborts the v3 write with `Err` if backup creation fails**.
- **Drag Geometry Saves (`save_dock_geometry_only`), Unit Preservation & 3-Way Isolation From Newer Draft Edits:**
  - Triggered **only** on verified user drag-end (`MOVESIZEEND` or confirmed `GetGUIThreadInfo` recovery): inner-edge resize (`learn_size_on_drag == true`, producing canonical `landed_px` clamped to `[min_size_px, max_size_px]` and validated against `480×320`) or drag-to-undock (`remember_floating_rect == true`).
  - **Unit-Preserving Conversion Helper (`size_value_for_unit(landed_px, unit, axis_extent_px)`):** Converts `landed_px` into **each target config's own `size_unit`** (`DockSizeUnit::Px` → `landed_px as f32`; `DockSizeUnit::Percent` → `(landed_px as f32 / axis_extent_px as f32) * 100.0` against the current `raw_work_area()` axis extent, bounded to valid percent range) — **never** writing a pixel value into a `Percent` slot or a percent value into a `Px` slot, and **never** mutating any config's `size_unit`.
  - **1. `Saved` (`ScreenLayout.json`):** Loads `saved_baseline_config()` (`src/api/state/mod.rs:887`). If `slot_id` exists in `saved.dock.slots`, patches **only** that slot's `size_value` (converted to `saved_slot.size_unit`) and/or `saved_floating_rect` and writes via `persist_patched_saved(&saved)` (`src/api/state/mod.rs:921`) — **zero unrelated unsaved draft edits are written to disk** and `last_zones_persist_pending` is untouched. If `slot_id` does not yet exist in `saved.dock.slots`, skips disk write and returns `SkippedUnsavedSlot`.
  - **2. `Applied` (`applied_dock_slots[slot_id]`):** Updated in memory with `size_value` converted to `applied_slot.size_unit` (and/or `saved_floating_rect`).
  - **3. `Draft` (`inner.draft.dock.slots`) — Unit-Preserving & Isolated From Newer Unsaved Edits:** Updated for that slot's `size_value` (converted to `draft_slot.size_unit`) or `saved_floating_rect` **only if** the draft slot still exists and its geometry fields (`size_value`, `size_unit`, `side` for resize; `saved_floating_rect` for undock) still equal the pre-drag `applied_dock_slots[slot_id]` (i.e., the user has **not** independently edited that slot's geometry or unit in `Draft` since the last Apply). If the user already made newer unsaved edits to that slot's `size_value`, `size_unit`, or `side` in `Draft` (or deleted it in `Draft`), **preserve the newer `Draft` edits untouched** while `Saved` and `Applied` hold the learned live geometry in their respective units. Because `persist_patched_saved` refreshes `last_saved_json`, `is_dirty()` remains `false` when no other draft edits exist and remains `true` whenever newer unsaved draft edits exist.

### 7.3 Shutdown Ordering & Immediate Worker Shutdown Gate (`src/bin/screenlayout.rs:293–306`, `src/api/worker.rs:302–604`)
In `src/bin/screenlayout.rs:293–306`, **every** exit path (Tray Quit, GPUI window/app quit, `ZONEFLOW_SMOKE_EXIT_MS`, GPUI panic `catch_unwind`, native spawn failure) converges on:
1. `shutdown.trigger()` (`src/platform/native/queue.rs:680`; sets `ShutdownHandle` atomic flag + stops new native payloads/hooks; `zoneflow-native` stays alive waiting for `finish_tx`).
2. **Immediate Shutdown Gate Blocking Commands, Verification Retries, Relayouts & Deferred Launches:**
   - **Top-of-loop check (`src/api/worker.rs:525`):** At the start of **every** `run_worker_loop_with` iteration — **before** checking `next_verify_at()`, **before** calling `run_dock_verification_tick_with`, and **before** dispatching any command — check `if shutdown.is_shutting_down()`.
   - The moment `shutdown.is_shutting_down()` is true:
     1. Immediately latch `inner.dock_runtime.begin_shutdown()`.
     2. Immediately discard `inner.dock_runtime.deferred_tiling_op = None` (blocking any pending deferred `Retile` or `ApplyProfile { launch: true }` launch) and clear all active `startup_match_deadlines`, `PendingVisibilityTransition`s, and busy-claim retries.
     3. Drain any already-buffered commands in `rx` via `try_recv()` replying `Err(ApiError::internal("shutdown_in_progress"))` (so no waiting caller hangs) without invoking `handle()` or spawning processes, and **break immediately** out of the main loop into `ShutdownDockRelease`.
   - **Live Shutdown Signal Before Every Mutation Dispatch (Including Mid-Verification):** Pass `&ShutdownHandle` into `run_dock_verification_tick_with` (`src/api/worker.rs:302`), `handle_relayout_outcome`, and `replan_remaining_healthy_slots`, and re-check live `shutdown.is_shutting_down()` **immediately before every Win32 mutation or replan dispatch** (`ops.dispatch_move`, `ops.retry_move`, `replan_after_partial_failure`, `replan_remaining_healthy_slots`, `ReconcileRelayoutNeeded`, and `ops.run_deferred_tiling` for `Retile` / deferred `ApplyProfile { launch: true }`). If `shutdown.trigger()` fires **mid-verification** (e.g., between two actions in `step.actions` or between `step_verifications` and `deferred_tiling_op`), immediately latch `inner.dock_runtime.begin_shutdown()`, discard `deferred_tiling_op`, abort all remaining dispatches in that tick, and exit directly into `ShutdownDockRelease`. Likewise, `handle()` checks live `ctx.shutdown.is_shutting_down()` before mutating or spawning anything and rejects with `Err("shutdown_in_progress")`.
3. `bridge_cmd_tx.take()` + `drop(cmd_tx)` → `zoneflow-worker`'s `rx` disconnects (even if the loop already exited on `shutdown.is_shutting_down()`).
4. **`ShutdownDockRelease` executes inside `zoneflow-worker`'s post-loop teardown** (`src/api/worker.rs:598`, **before** `drop(notifier)` and `drop(sse_tx)`):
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

## 10. Stage 1 Implementation Plan — 3 Milestones (7 Work Packages) & Modular Layout

The seven dependency-ordered work packages are consolidated into **three reviewable milestones**, while **retaining every individual WP's completion criteria and tests** and requiring an **independent audit gate after each milestone** before the next begins.

### 10.1 Modularization by Responsibility (Zero Breaking Interface Changes)
To keep files lean, single-responsibility, and easy to audit without growing monoliths (e.g., `src/core/dock.rs` is already 62 KB at `da400a1`), Stage 1 organizes dock code into three focused directory modules matching the repo's existing pattern (`src/core/config/`, `src/api/commands/`, `src/gui/settings/`), preserving all existing public interfaces (`crate::core::dock::*`) and avoiding unnecessary abstractions, premature modularization, or unrelated refactoring:

- **`src/core/dock/`** (split from `src/core/dock.rs` with full re-exports in `mod.rs`): `geometry.rs` (reservations, `combined_work_area`, `solve_dock_layout`, `validate_dock_reservation_set`), `ownership.rs` (`WindowOwner`, `DockOwnershipRegistry`), `queue.rs` (`PendingMove`, `QuarantinedMove`, `PendingMoveQueue`), `tests.rs`.
- **`src/api/dock/`**: `mod.rs` (runtime state & public worker entry points), `coordinator.rs` (slot lifecycle, serialized Retry/Detach/Disable, `OriginalWindowState`, `step_dock_verifications`), `relayout.rs` (coordinated multi-dock dispatch, `layout_generation`, `G` → `G+1` rollback & `quarantined_exclusions`), `shutdown.rs` (`ShutdownDockRelease` + `clear_all_queued()`), `tests.rs`.
- **`src/gui/dock/`**: `mod.rs` (`View::Dock` page & state), `slot_cards.rs` (basic slot controls, status badges, safe Retry/Release & ambiguity picker), `advanced.rs` (collapsible Advanced panel), `tests.rs`.

### 10.2 Milestone 1 — Headless Dock Engine (WP-1 + WP-2 + WP-3)
*Independent audit gate required upon completion (full headless `cargo test`, `cargo clippy --all-targets -- -D warnings`, `tests/layer_boundaries.rs`).*

1. **WP-1 — Config Schema v3 & Idempotent Migration** (`src/core/config/{schema,dock,migrate,io,tests}.rs`): Complete `DockConfig`/`DockSlotConfig` defaults & validation; idempotent `migrate()`; backup-before-write inside `save_config_to()` with abort-on-backup-failure. *Tests:* v2→v3 round-trip, idempotency, `.v2.backup` no-clobber, backup-failure abort, default no-dock parity.
2. **WP-2 — Transaction Coordinator, Quarantine Serialization & Three-Way Identity** (`src/core/dock/{mod,ownership,queue,tests}.rs`, `src/platform/win32/matching.rs`, `src/api/dock/{mod,coordinator,tests}.rs`, `src/api/{worker,state/mod}.rs`): Full expected state in `QuarantinedMove` (`core/dock.rs:753–757`); identity-scoped queued-intent cleanup on `ConfirmedGoneOrReplaced`; `PendingMoveQueue::clear_all_queued()` for teardown safety; `IdentityVerification` (`Match`, `ConfirmedGoneOrReplaced`, `QueryFailure`); `PendingMoveQueue`-serialized Retry/Detach/Disable (zero quarantine bypasses, zero Force Unmanage); preserved `OriginalWindowState` across rapid transitions; extracted `flush_worker_side_effects`; starvation-free worker loop. *Tests:* `QuarantinedMove` full-state reconciliation test, destroyed-identity cleanup without clearing newer attachment, `clear_all_queued()` blocking stale attach/resize promotion on shutdown reconciliation, `OriginalWindowState` preservation across rapid attach→detach→attach, quarantine retry/detach/shutdown serialization, `QueryFailure`-retains-ownership, `NativeMutationGuard` vs `try_claim_dock_protected`, verification-tick side-effect sync, 500-command starvation test.
3. **WP-3 — Coordinated Multi-Dock Geometry & Atomic Reservations** (`src/core/dock/{geometry,tests}.rs`, `src/api/dock/{relayout,tests}.rs`, `src/api/state/mod.rs`, `src/platform/win32/mover.rs`): `solve_dock_layout()`, `validate_dock_reservation_set()`, atomic `Inner::replace_dock_reservations()`, un-clamped three-source `combined_work_area()` (`committed_reservations` + ephemeral `in_flight_reservations` + cross-generation `quarantined_exclusions`), pre-dispatch combined-envelope validation with clean tiling deferral (`tiling_deferred_for_relayout` / `WorkAreaConstrainedByQuarantine`, never silently clamping occupied space), `layout_generation` stale-commit rejection while still settling underlying `PendingMove`s, same-edge + cross-edge reserved/non-reserved non-overlap rules, min-size & display-shrink handling. *Tests:* combined-envelope invalid-union deferral (e.g., wide `Left`→`Right` swap deferring tiling without clamping occupied space), in-flight expansion & shrinking tiling-envelope safety (zero overlap & zero phantom commit), `quarantined_exclusions` preserved across `G` → `G+1` → `G+2` without silent clamping, stale-generation settlement + promotion of `G+1` without stale commit, partial-failure `G` → `G+1` corner reclaim, atomic replacement & rollback, 4-edge cross-edge corner + same-edge reserved/non-reserved coexistence, zero progressive shrinking, min-size & display-shrink tests.

### 10.3 Milestone 2 — Native Integration, Persistence & Shutdown (WP-4 + WP-5)
*Independent audit gate required upon completion.*

4. **WP-4 — Native Events, Fixed-Credit Bounded Delivery, Synchronous Pre-Claim & Event/Startup Recovery** (`src/platform/native/{overlay,hooks,queue,mod}.rs`, `src/platform/win32/{matching,mover}.rs`, `src/platform/launcher.rs`, `src/api/dock/{mod,coordinator,tests}.rs`, `src/api/state/mod.rs`, `src/api/worker.rs`):
   - **Fixed global batch credits (`<= 4` hard constant cap in `cmd_tx`) & unconditional acks:** Out-of-band overflow-safe `NativeQueue` sync (`tracked_hwnds: HashMap<isize, u64>` mapping `hwnd -> binding_epoch`, `watching_show`, `hooks_needed`, `state_gen`, `show_hook_installed_gen`) + **4 scalar `u64` ack generations** (`geometry_ack_gen`, `lifecycle_ack_gen`, `work_area_ack_gen`, `reconcile_ack_gen`) woken via `NativeNotifier::post_wake()`. Credits are released **only** on worker ack, never on `state_gen`/HWND pruning; worker ack advancement and out-of-band publication run **unconditionally on both `Ok` and `Err` command outcomes** so handler errors can never stall batch delivery.
   - **Event recovery:** `binding_epoch` stale-event rejection on worker; `WIN_EVENT_GEOMETRY_OVERFLOW` → `DockReconcile(geometry_overflow)` reconciling settled active docks; bounded `WIN_EVENT_LIFECYCLE_PENDING` (cap 512) & local ring (cap 512) overflow → `DockReconcile(lifecycle_overflow)` (bounded identity invalidation + watching-slot missed-`SHOW` recovery); missed `MOVESIZEEND` recovery via native Win32 `GetGUIThreadInfo` (`GUI_INMOVESIZE`, 2 consecutive negative checks, UIPI fallback with `GetAsyncKeyState(VK_LBUTTON)`); delayed minimize/restore bounded multi-poll verification (`40 ms` poll, `600 ms` deadline, last-event-wins, reconcile on expiry); `overlay_wndproc` (`src/platform/native/overlay.rs:80`) `WM_DISPLAYCHANGE`/`WM_SETTINGCHANGE`/`WM_DPICHANGED`; gated hooks kept alive through `Active`/`Minimized`/`Pending`/`Releasing`/`Quarantined` + post-cleanup unhook parity.
   - **Synchronous ownership protection:** Every initial dock attachment entry point calls `Inner::claim_dock_tentative()` (`src/api/state/mod.rs:275–299`) synchronously before any Win32 mutation, handling `Err("native_mutation_in_progress")` with bounded non-fatal retry (`50 ms`, max 3 attempts).
   - **Startup race closure & Auto-Snap parity:** `watching_show` published before launch + `show_hook_installed_gen` → `DockReconcile(startup_hook_ready)` + pre-timeout catch-up scan closing the hook/launch/match race; existing `hooks.rs:33, 467–514` `SHOW_SETTLE` (`400 ms`) debounce, `auto_snap_eligible(&facts)`, `attempted`/`snapped`, `AutoSnapResult`, and no-dock `AutoSnapWindow` fast path preserved verbatim; 3-layer resize-loop prevention; manual-detach latch.
   - *Deterministic Regression Tests:* FIFO `QUEUE_CAP` flood proving out-of-band dock state & scalar acks never drop; stalled-worker + rapid HWND churn/replacement proving **hard `<= 4` command cap in `cmd_tx`** (never broken by pruning); **failed batch command (`Err`) still advancing out-of-band ack generation and unblocking subsequent batches (zero credit leak/stall)**; stale `binding_epoch` geometry/lifecycle event rejection; `WIN_EVENT_GEOMETRY_OVERFLOW` triggering `DockReconcile(geometry_overflow)` and correcting missed drift; all-`DESTROY` >512 overflow triggering `DockReconcile(lifecycle_overflow)` identity invalidation + missed-`SHOW` recovery; `DockLifecycleBatch` causal-order preservation; missed `MOVESIZEEND` recovered via `GetGUIThreadInfo` (2 negative checks) + UIPI fallback; delayed `MINIMIZESTART`/`MINIMIZEEND` (>100 ms, within 600 ms) + last-event-wins + deadline-expiry reconciliation; synchronous `Inner::claim_dock_tentative()` rejecting concurrent `NativeMutationGuard` before any Win32 mutation; startup window shown before `SetWinEventHook(EVENT_OBJECT_SHOW)` recovered via `DockReconcile(startup_hook_ready)`; Auto-Snap `SHOW_SETTLE` (400 ms) debounce, eligibility matrix & `attempted`/`snapped` parity when `dock_watching_show` is both `false` and `true`; hook lifetime through `Pending`/`Quarantined` + post-cleanup unhook parity; 150 ms self-move suppression; 10 s startup deadline expiry; Dock-vs-Auto-Snap race; `CompetingSlots` & manual-detach latch.
5. **WP-5 — Asynchronous Apply Persistence, Unit-Preserving Drag Geometry & Immediate Universal Shutdown** (`src/api/state/mod.rs`, `src/api/dock/{mod,shutdown,tests}.rs`, `src/api/worker.rs`, `src/bin/screenlayout.rs`):
   - **Persistence & async Apply:** Monotonic `apply_epoch` + per-slot `pending_apply_slots` / `pending_apply_removals` bound to **both `apply_epoch` and `originating_tx_id`** (surviving automatic relayout generation bumps `G` → `G+1` by carrying forward the entry's `apply_epoch` and updating `originating_tx_id` on replacement moves, while an older settling transaction can **never** promote a newer configuration); failed/quarantined slots retaining prior `applied_dock_slots`; `ClampedByApp` preserving user `size_value`/`size_unit`; explicit Apply/Save/Undo/Redo/Discard/Reload isolation; `save_dock_geometry_only()` converting `landed_px` into each target's own `size_unit` (`Px` vs `Percent`) across `Saved`, `Applied`, and `Draft`, preserving newer unsaved `Draft` geometry/unit edits untouched (`SkippedUnsavedSlot`, consistent `is_dirty()`).
   - **Immediate universal shutdown:** Live `shutdown.is_shutting_down()` checked at the top of every `run_worker_loop_with` iteration AND immediately before every mutation dispatch inside `run_dock_verification_tick_with` / `handle_relayout_outcome` / `replan_remaining_healthy_slots` / `handle()` (including mid-verification shutdown), immediately latching `begin_shutdown()`, discarding `deferred_tiling_op` (blocking deferred `Retile` and `ApplyProfile { launch: true }`), aborting remaining retries/relayouts, drain-rejecting buffered commands (`Err("shutdown_in_progress")`), and entering `ShutdownDockRelease` inside `zoneflow-worker` (calling `clear_all_queued()` first before bounded serialized restore, covering every exit path without bypassing `PendingMoveQueue`).
   - *Deterministic Regression Tests:* Apply-no-disk-write & Save-no-window-move isolation; async `Apply` settling `applied_dock_slots` only after verification; **pending Apply snapshot surviving automatic relayout generation bump (`G` → `G+1` partial-failure / display replan) and still promoting on settlement**, **while an older settling transaction (`tx_id` or `apply_epoch` mismatch) never promotes a newer configuration**; failed/quarantined slot retaining prior `applied_dock_slots`; `ClampedByApp` preserving configured `size_value`/`size_unit`; **`save_dock_geometry_only()` preserving `Px` vs `Percent` units across `Saved`, `Applied`, and `Draft` (including mixed-unit `Saved = Percent` vs `Applied = Px` and untouched `Draft` when `Draft` changed `size_unit`)**, preserving unrelated draft edits and newer unsaved geometry edits (`is_dirty()` stays `true`); unsaved-slot `SkippedUnsavedSlot`; `shutdown.trigger()` immediately blocking pending verification `RetryMove`, `replan_after_partial_failure`, `replan_remaining_healthy_slots`, `ReconcileRelayoutNeeded`, and `DeferredTilingOp::ApplyProfile { launch: true }` **both at loop entry AND when triggered mid-verification between actions in a single tick**; shutdown drain-rejecting buffered commands; shutdown reconciliation with pre-queued attach/resize intents verifying zero non-restore promotions; shutdown across settled/active/quarantined/hung docks.

### 10.4 Milestone 3 — GUI, Hotkeys, Tray & End-to-End Verification (WP-6 + WP-7)
*Independent plan approval required before implementation; independent code audit + live Windows 11 E2E & benchmark sign-off required upon completion. Zero new dependencies (`gpui-kit = "=1.0.0"`, `windows = "0.62"`, `global-hotkey = "0.11"`, `tray-icon = "0.28"` suffice).*

#### 10.4.1 GUI Architecture: Dock Commands, Runtime DTOs & `AppStore` Integration

1. **Authoritative Worker Commands (`src/core/contracts/commands.rs` → `src/api/commands/dock.rs`):**
   Every GUI, hotkey, and tray dock operation routes through `zoneflow-worker` via `CommandPayload` (zero direct Win32 or filesystem access in `src/gui/`). Exhaustive `emits_state_change()` rules prevent idle feedback loops:
   - **Draft mutations (`emits_state_change() == true`, record `Inner::history` undo snapshot, never move windows, never write `config.json`):**
     - `DockSettingsSet { enabled: bool, auto_retile_on_dock_change: bool, restore_on_exit: bool, drag_undock_threshold_px: i32 }` — updates all 4 top-level `DockConfig` fields (clamped/validated via `core::config::dock`).
     - `DockSlotCreate { slot: DockSlotConfig }` — appends a new slot (enforces `MAX_DOCK_SLOTS = 8`, auto-assigns stable `dock-N` ID if empty, validates non-empty unique `id`, min/max/gap/unit ranges).
     - `DockSlotUpdate { id: String, slot: DockSlotConfig }` — updates an existing slot by immutable `id` (covers all 19 `DockSlotConfig` fields including `saved_floating_rect: Option<RectDto>` clear/set and all 6 `DockTargetSpec` fields: `exe_path`, `launch_args`, `working_dir`, `title_contains`, `class_name`, `launch_mode`).
     - `DockSlotDelete { id: String }` — removes the slot from `draft.dock.slots` and prunes any `dock_toggle:<id>` hotkey entry on next save/apply/re-registration.
     - `DockSlotReorder { ordered_ids: Vec<String> }` — deterministic priority ordering for tie-breaking/corner ownership.
     - `SetDockSlotHotkey { slot_id: String, binding: String }` — mirrors `SetProfileHotkey`: validates grammar via `core::contracts::hotkeys::validate_binding`, persists `dock_toggle:<slot_id>` (or clears on empty string), and triggers `reregister_hotkeys(&combined_bindings(&cfg))`.
   - **Authoritative runtime operations (`emits_state_change() == true`, routed through existing `PendingMoveQueue` / `Inner::claim_dock_tentative` / `reconcile_live_docks_for_config` — zero duplicated business logic):**
     - `DockApply` — applies current `draft.dock` without writing `config.json` and without disturbing unrelated zone layout edits (calls `reconcile_live_docks_for_config` under a new `apply_epoch`, triggering `auto_retile_on_dock_change` if enabled and work area changed).
     - `DockToggleAll` — invokes the shared `toggle_all_docks(inner, ctx)` runtime operation (identical to hotkey `Action::DockToggleAll` and tray `dock_toggle_all`).
     - `DockToggleSlot { slot_id: String }` — invokes the shared `toggle_dock_slot(inner, ctx, &slot_id)` runtime operation (identical to hotkey `Action::DockToggleSlot(id)` and tray `dock:<slot_id>`).
     - `DockRetrySlot { slot_id: String }` — clears `LaunchTimedOut` / `Degraded` / manual-detach latch for `slot_id` and dispatches a bounded serialized re-attach or retry through `PendingMoveQueue` (never bypasses quarantine).
     - `DockReleaseSlot { slot_id: String }` — safe detach/restore through `PendingMoveQueue` (`OriginalWindowState` or `saved_floating_rect` per slot config) and latches manual detach; never offers Force Unmanage.
     - `DockAttachWindow { slot_id: String, hwnd: isize, pid: u32, process_creation_time: u64 }` — explicitly attaches a user-selected live window (manual pick or `Ambiguous`/`CompetingSlots` resolution) after three-way `WindowIdentity` revalidation (§10.4.3).
   - **Read-only query (`emits_state_change() == false`):**
     - `DockListWindows { slot_id: Option<String> }` — enumerates live eligible desktop windows via `platform::win32::matching`, returning `Vec<DockWindowCandidateDto>` (optionally annotated with `matches_slot_target: bool` for `slot_id`) without mutating state or emitting `state-changed`.

2. **Runtime DTOs (`src/core/contracts/dto.rs` / `src/api/dto.rs`) & `StateSnapshot` / `AppStore` Integration:**
   - **Zero parallel stores:** `StateSnapshot` (`src/api/dto.rs`) gains one field `pub dock: DockStateDto` (built inside `Inner::state_snapshot()`). `AppStore` (`src/gui/state/app_store.rs`) continues to be the sole snapshot mirror updated via SSE `state-changed` + `CommandPayload::StateGet`; `View::Dock` observes `AppStore` via `cx.observe(&app_store, ...)` just like `Home`/`Editor`/`Settings`. Local GPUI inputs (`DockViewState` in `src/gui/dock/mod.rs`) hold only transient UI-only editing buffers (selected slot ID, collapsible Advanced disclosure state, focus-protected numeric/text `InputState`s matching `RootView`'s `gap_signature` pattern).
   - **`DockStateDto`:**
     - `draft: DockConfig` (also reachable via `snapshot.draft.dock`, mirrored here for self-contained Dock rendering)
     - `saved_dock: DockConfig` (from `saved_baseline_config.dock`, enabling exact `Draft` vs `Saved` diff indicators)
     - `applied_global: DockAppliedGlobalDto` (`enabled`, `auto_retile_on_dock_change`, `restore_on_exit`, `drag_undock_threshold_px`)
     - `applied_slots: BTreeMap<String, DockSlotConfig>` (authoritative `Inner.applied_dock_slots`, settled only after transaction verification)
     - `runtime_enabled_override: Option<bool>` and `runtime_slot_enabled_overrides: BTreeMap<String, bool>` (explicit runtime-only toggle state from `DockToggleAll` / `DockToggleSlot`)
     - `raw_work_area: RectDto` and `effective_work_area: RectDto` (un-clamped combined work area vs raw work area so the UI shows exact reserved strip impact)
     - `tiling_deferred_for_relayout: bool` and `work_area_constrained_by_quarantine: bool`
     - `pending_apply_epoch: Option<u64>` (set while async `Apply` verification is in flight)
     - `slots: Vec<DockSlotRuntimeDto>` (in deterministic slot order)
   - **`DockSlotRuntimeDto`:**
     - `slot_id: String`, `status: DockSlotStatusDto` (1:1 serde mirror of `DockSlotStatus`: `Disabled`, `Watching`, `Attached`, `RelayoutInFlight`, `Degraded`, `Quarantined`, `Minimized`, `Ambiguous`, `CompetingSlots`, `LaunchTimedOut`), `status_label: String` (single human-readable badge string shared by GUI and tray), `attached_hwnd: Option<isize>`, `attached_title: Option<String>`, `attached_exe: Option<String>`, `last_landed_rect: Option<RectDto>`, `last_error: Option<String>`, `has_pending_apply: bool`, `has_unsaved_changes: bool`, `has_unapplied_changes: bool`, `is_manually_detached: bool`, `ambiguous_candidates: Vec<DockWindowCandidateDto>` (populated only when `status` is `Ambiguous` or `CompetingSlots`, capped at 16 entries).
   - **`DockWindowCandidateDto`:**
     - `hwnd: isize`, `pid: u32`, `process_creation_time: u64`, `exe_path: String`, `title: String`, `class_name: String`, `is_elevated: bool`, `is_minimized: bool`, `already_docked_slot_id: Option<String>`, `matches_slot_target: bool`.

3. **GUI Surface (`View::Dock` in `src/core/contracts/ui.rs`, `src/gui/shell/mod.rs`, `src/gui/dock/{mod,slot_cards,advanced,tests}.rs`):**
   - `View` gains `View::Dock` in header navigation alongside `Home`, `Editor`, `Hotkeys`, `Settings` (with dirty-state dot and active-dock count badge).
   - **Complete coverage of every dock option (100% `gpui_kit` + `ActiveTheme`, zero raw hardcoded theme hexes):**
     - **Header Bar:** Global `enabled` toggle, runtime `Toggle All Docks` button (shared runtime toggle), `Apply Docks` (`DockApply`), `Save` (`Save`), `Revert` (`Revert`), `Undo`/`Redo` (reusing existing `Inner::history`), and compact effective-vs-raw work-area pill.
     - **Global Settings Strip:** `auto_retile_on_dock_change`, `restore_on_exit`, `drag_undock_threshold_px` (16–200 px).
     - **Slot Cards (`slot_cards.rs`):** Per-slot basic controls (`name`, `enabled`, `side` 4-edge selector, `size_value` + `size_unit` `Px`/`%`, `reserve_space`, `always_on_top`, target summary + `Pick App / Window` button), live status badge (`DockSlotStatusDto` + `Draft`/`Saved`/`Applied` mismatch pills), inline `Toggle`, `Retry`, `Release` (safe `PendingMoveQueue` restore — zero Force Unmanage), and inline `Ambiguous` / `CompetingSlots` candidate resolution list.
     - **Collapsible Advanced Panel (`advanced.rs`):** `min_size_px` (120–1200), `max_size_px` (`min..=1600`), `gap_px` (0–32), `allow_min_size_expand`, `drag_to_undock`, `learn_size_on_drag`, `remember_floating_rect` + read-only `saved_floating_rect` indicator with `Clear` button, `auto_reattach`, `auto_attach_on_startup`, `auto_launch_on_startup`, and full `DockTargetSpec` fields (`exe_path`, `launch_args`, `working_dir`, `title_contains`, `class_name`, `launch_mode` selector).

#### 10.4.2 Configuration Model: `Draft`, `Saved`, `Applied` & Live-Runtime Separation

All four state planes remain strictly separated and independently observable in `DockStateDto`, preserving every Milestone 1 & Milestone 2 invariant:

| Plane | Authoritative Storage | Mutated By | Side Effects & Invariants |
|---|---|---|---|
| **1. Draft** | `Inner.draft.dock` | `DockSettingsSet`, `DockSlotCreate/Update/Delete/Reorder`, `Undo`, `Redo`, `Revert`, `Reload`, `save_dock_geometry_only` (only when slot has no newer unsaved draft geometry/unit edit) | Participates in `Inner::is_dirty()` (`draft != saved_baseline_config`) and `Inner::history`. **Never** moves windows and **never** writes `config.json`. |
| **2. Saved** | `config.json` on disk & `Inner.saved_baseline_config.dock` | `Save` (writes full `draft`), `save_dock_geometry_only` (patches only learned slot size in its own `size_unit` via `persist_patched_saved`) | Backup-before-write (`.v2.backup` no-clobber, abort on backup failure). **`Save` never moves windows.** |
| **3. Applied** | `Inner.applied_dock_global` & `Inner.applied_dock_slots` | Promoted **only** when `Apply` / `DockApply` / `ProfileApply` / startup transactions settle via matching `(apply_epoch, originating_tx_id)` | Failed, `LaunchTimedOut`, or `Quarantined` slots retain their prior `applied_dock_slots` entry (never prematurely promoted). UI compares `draft` vs `applied` per slot to render an `Unapplied changes` badge. |
| **4. Live Runtime** | `Inner.dock_runtime` (`ManagedSlotRuntime`, `PendingMoveQueue`, `DockOwnershipRegistry`, `runtime_enabled_override`, `runtime_slot_enabled_overrides`) | `DockToggleAll`, `DockToggleSlot`, `DockRetrySlot`, `DockReleaseSlot`, `DockAttachWindow`, WinEvents, drag-to-undock, minimize/restore, display/DPI changes, shutdown | Runtime toggles (`DockToggleAll` / `DockToggleSlot`) mirror `Action::ToggleEnabled`: they flip live runtime state and reconcile/restore windows through `PendingMoveQueue` **without** mutating `Draft`, **without** setting `is_dirty()`, and **without** writing `config.json`. An explicit `DockApply` / `Apply` clears runtime toggle overrides for slots explicitly applied so applied config becomes authoritative again. |

- **Cross-Verb Isolation & Dirty-Draft Guard:**
  - `Save` writes `draft` to `config.json` and updates `saved_baseline_config` (0 window moves); `Apply` / `DockApply` reconciles live windows from `draft` (0 disk writes); `Revert` restores `draft` from `saved_baseline_config` (0 window moves, 0 disk writes); `Reload` reloads `config.json` from disk and reconciles live docks per existing WP-5 rules.
  - Switching profiles via tray/hotkey or closing with unsaved dock edits reuses the existing `DialogService` (`DirtyIntent` Save / Discard / Cancel) so dock draft edits obey the exact same unsaved-changes guard as zone edits.

#### 10.4.3 Window Picker, Three-Way Identity Revalidation & Ambiguity Resolution

1. **Reusing `PickerState` (`src/gui/picker/mod.rs`) Without Duplicating Picker Plumbing:**
   - Generalize `EditorStore.picker_zone: Option<i32>` / `PickerState` with `PickerTarget`:
     - `PickerTarget::Zone(i32)` — existing zone assignment flow (`Installed` / `Running` / `Browse` → `CommandPayload::ZoneAssign`, unchanged).
     - `PickerTarget::DockTarget(String)` — configures `DockTargetSpec` in `Draft` for a dock slot (`Installed` / `Running` / `Browse` / `Windows` → `CommandPayload::DockSlotUpdate`, no window movement).
     - `PickerTarget::DockLiveWindow(String)` — picks one specific live window (`Windows` tab default, powered by `CommandPayload::DockListWindows { slot_id: Some(id) }`) to attach immediately via `CommandPayload::DockAttachWindow`.
   - **`PickerSource::Windows` tab (individual HWND selection):** Lists every non-cloaked top-level window returned by `DockListWindows` with title, exe basename, class name, PID badge, minimized badge, elevated warning (`Blocked (Elevated)` — disabled for selection with clear tooltip), and `Already docked in <slot>` indicator. Search filter matches title, exe, or class name.

2. **Three-Way `WindowIdentity` Revalidation on `DockAttachWindow`:**
   - GUI passes `(slot_id, hwnd, pid, process_creation_time)` — never trusts stale picker lists.
   - Before any Win32 mutation, `zoneflow-worker` executes:
     1. Reject if `shutdown.is_shutting_down()` (`Err("shutdown_in_progress")`) or slot does not exist (`not_found`).
     2. Revalidate `WindowIdentity { hwnd, pid, process_creation_time }` via existing three-way `verify_window_identity()`:
        - `ConfirmedGoneOrReplaced` → return explicit `Err("window_no_longer_exists")` (no state corruption; UI refreshes `DockListWindows`).
        - `QueryFailure` (e.g., UIPI `ERROR_ACCESS_DENIED` on elevated target) → return explicit `Err("window_access_denied_elevated")` (retains any existing ownership untouched).
        - `Match` → continue.
     3. Check `DockOwnershipRegistry`: if `hwnd` is already owned by another slot (or quarantined), return `Err("window_already_docked")` (never steals ownership silently).
     4. Synchronously call `Inner::claim_dock_tentative()` (handling `native_mutation_in_progress` with existing bounded busy retry) and route exclusively through the authoritative `attach_validated_dock_window()` + `PendingMoveQueue` + `relayout` pipeline (preserving `OriginalWindowState` and `layout_generation` invariants).

3. **Inline `Ambiguous` & `CompetingSlots` Resolution:**
   - When runtime matching enters `DockSlotStatus::Ambiguous` (multiple windows match one slot's `DockTargetSpec`) or `DockSlotStatus::CompetingSlots` (one window matches multiple enabled slots), the worker populates `DockSlotRuntimeDto.ambiguous_candidates` (capped at 16, each with exact `(hwnd, pid, process_creation_time, title, exe_path, class_name)`).
   - The slot card renders an inline resolution strip showing the exact matching windows with one-click `Attach` buttons (calling `CommandPayload::DockAttachWindow` with full `WindowIdentity`) plus a `Refine Target…` shortcut opening `PickerTarget::DockTarget(slot_id)` to add `title_contains` or `class_name`. Resolving one competing slot clears the competition on the remaining slot cleanly during the next reconciliation pass without duplicating matching rules in GUI.

#### 10.4.4 Shared Hotkeys & Tray Runtime Operations, Stable Slot IDs & Synchronized Status

1. **Single Authoritative Toggle Logic (`src/api/commands/dock.rs`):**
   - `toggle_all_docks(inner, ctx)` and `toggle_dock_slot(inner, ctx, &slot_id)` are the **sole** implementations for toggling docking globally or per slot.
   - GUI (`CommandPayload::DockToggleAll` / `CommandPayload::DockToggleSlot`), global hotkeys (`Action::DockToggleAll` / `Action::DockToggleSlot(String)`), and tray clicks (`MenuId("dock_toggle_all")` / `MenuId("dock:<slot_id>")`) all dispatch into these exact two functions.
   - Both functions are **runtime-only** (never dirty `Draft`, never write `config.json`), honor `shutdown.is_shutting_down()`, route all attach/detach transitions through `reconcile_live_docks_for_config` + `PendingMoveQueue`, and trigger `flush_worker_side_effects` (syncing `dock_protection`, `rebuild_menu`, and `sse_tx` `state-changed`).

2. **Stable Slot IDs & Dynamic Hotkey Registration (`src/core/contracts/hotkeys.rs`, `src/platform/system/mod.rs`, `src/gui/settings/hotkeys.rs`):**
   - Action keys use immutable `DockSlotConfig.id` (e.g., `"dock_toggle_all"` and `"dock_toggle:<slot_id>"` such as `"dock_toggle:dock-1"`), **never** display `name`. Renaming a slot's `name` preserves its hotkey and tray binding automatically.
   - `Action` (`src/core/contracts/hotkeys.rs`) adds `Action::DockToggleAll` and `Action::DockToggleSlot(String)`. `action_for_name(name)` resolves `"dock_toggle_all"` and `"dock_toggle:<id>"` (rejecting empty `<id>`), mirroring `"profile_switch:<name>"`.
   - `combined_bindings(cfg)` (`src/platform/system/mod.rs`) merges `cfg.hotkeys`, `profile_switch:<name>`, and any non-empty `dock_toggle:<slot_id>` entries (filtering out deleted slot IDs so orphaned bindings are never registered).
   - `SettingsForm` (`src/gui/settings/hotkeys.rs`) adds a **Dock Hotkeys** section (`dock_toggle_all` + one row per slot in `draft.dock.slots` showing `slot.name` while keying by `slot.id`) participating in the **same** `validate_hotkey_rows` duplicate-detection & capture-suspend (`HotkeysSuspend`/`HotkeysResume`) pipeline as global and profile hotkeys, dispatching `SetDockSlotHotkey` / `HotkeysSet`.

3. **Synchronized Tray Status (`src/core/contracts/commands.rs`, `src/api/state/mod.rs`, `src/platform/system/mod.rs`, `src/api/worker.rs`):**
   - Extend `TrayMenuState` with:
     - `pub dock_enabled: bool` (effective runtime global dock enabled state)
     - `pub dock_slots: Vec<TrayDockSlotState>` where `TrayDockSlotState { pub id: String, pub name: String, pub side: String, pub enabled: bool, pub status_label: String, pub active: bool }`
   - `System` (`src/platform/system/mod.rs`) adds a `Docks` submenu (hidden or showing `(No docks configured)` when `dock_slots.is_empty()` to preserve no-dock tray minimalism):
     - Top toggle `MenuId("dock_toggle_all")`: `"Disable all docks"` / `"Enable all docks"`
     - Per-slot `CheckMenuItem` with stable `MenuId(format!("dock:{}", slot.id))`, label `"{name} ({side}) — {status_label}"`, checked when `slot.enabled && slot.active`.
   - `System::poll()` maps `"dock_toggle_all"` → `Action::DockToggleAll` and `id.strip_prefix("dock:")` → `Action::DockToggleSlot(id.to_string())`.
   - **Synchronization guarantee:** `flush_worker_side_effects()` (`src/api/worker.rs`) compares `inner.tray_menu_state()` against the last pushed `TrayMenuState` and emits `notifier.rebuild_menu(state)` whenever applied or runtime dock state changes (including async verification settlement, drag-to-undock, minimize/restore, quarantine, or hotkey/GUI toggle), keeping tray checkmarks, tray status labels, and GPUI `AppStore` badges strictly in sync without redundant menu rebuilds when unchanged.

#### 10.4.5 WP-6 & WP-7 Deliverables & Acceptance Tests

6. **WP-6 — Native GPUI Dock Page, Window Picker, Hotkeys & Tray** (`src/core/contracts/{ui,hotkeys,commands,dto}.rs`, `src/api/{dto,state/mod,worker,commands/mod,commands/actions,commands/dock}.rs`, `src/platform/system/mod.rs`, `src/gui/{shell/mod,picker/mod,settings/hotkeys}.rs`, `src/gui/dock/{mod,slot_cards,advanced,tests}.rs`):
   - Implements §10.4.1–§10.4.4 completely with focused modules, zero `unsafe` outside `src/platform/`, zero new dependencies, and zero regression to no-dock mode.
   - *Deterministic Automated Tests:*
     - Command contract & 4-state separation tests (`Draft`/`Saved`/`Applied`/live runtime isolation, `Save`-no-move, `Apply`-no-write, runtime toggle does not dirty `Draft`, `SetDockSlotHotkey` validation/pruning on slot delete).
     - `DockListWindows` & `DockAttachWindow` three-way identity revalidation tests (`Match`, `ConfirmedGoneOrReplaced`, `QueryFailure`, already-docked rejection, `Ambiguous`/`CompetingSlots` candidate resolution).
     - Shared toggle parity tests proving GUI `DockToggleAll`/`DockToggleSlot`, hotkey `Action::DockToggleAll`/`Action::DockToggleSlot`, and tray `dock_toggle_all`/`dock:<slot_id>` execute the exact same runtime path and emit synchronized `TrayMenuState` + `StateSnapshot`.
     - Dynamic hotkey registration (`action_for_name`, `combined_bindings`, slot rename preserves binding, slot delete prunes binding) & tray label/submenu unit tests.
     - GPUI render/state tests (`src/gui/dock/tests.rs`) covering all 4 `DockConfig` + 19 `DockSlotConfig` + 6 `DockTargetSpec` controls, collapsible Advanced panel, `Ambiguous`/`CompetingSlots` inline chooser, and `tests/layer_boundaries.rs`.
7. **WP-7 — End-to-End Real-Windows Regression & Performance Verification** (`tests/dock_e2e_win32.rs`, `tests/dock_benchmarks.rs`):
   - Executes the full §11.1 Verification Matrix and §11.2 Performance Targets on live Windows 11 using the reproducible fixtures, guaranteed cleanup, and benchmark methodology defined in §11.3.

---

## 11. Verification Matrix & Achievable Performance Targets

**Verification Gate Rule:** Green CI (`cargo test`, `cargo clippy --all-targets -- -D warnings`, `tests/layer_boundaries.rs`) is necessary but **not sufficient**; all real-Windows runtime tests and benchmarks below must pass on Windows 11.

### 11.1 Mandatory Verification Matrix
1. `NativeMutationGuard` vs. synchronous `Inner::claim_dock_tentative()` / `try_claim_dock_protected` pre-mutation protection (zero initial dock Win32 mutations while native mutation is active; bounded non-fatal busy retry) & `is_dock_protected` read-only checks.
2. `QuarantinedMove` full expected-state reconciliation, destroyed-identity queued cleanup without clearing newer attachments, `PendingMoveQueue::clear_all_queued()` blocking stale attach/resize promotion during shutdown reconciliation, and Retry/Detach/Disable/Shutdown serialization through `PendingMoveQueue`.
3. `IdentityVerification::QueryFailure` retains ownership vs. `ConfirmedGoneOrReplaced` releases cleanly.
4. Verification-tick side-effect synchronization (`set_zones`, `sync_unsnap_mirror`, `sync_dock_protected`, out-of-band dock state & 4 scalar acks via `post_wake()`, `sse_tx` `state-changed`).
5. Atomic multi-dock `replace_dock_reservations`, stale `layout_generation` settling & promoting `G+1` without stale commit, pre-dispatch un-clamped `combined_work_area()` validation (deferring tiling on transient combined-envelope breach without silently clamping occupied space), and `quarantined_exclusions` preserved across layout generations (`G` → `G+1` → `G+2`).
6. Reserved + non-reserved dock coexistence across both same-edge and cross-edge corners (zero dock-on-dock overlap; zero work-area shrink from non-reserved docks).
7. Overflow-safe out-of-band native sync/acks under FIFO `QUEUE_CAP` flood; **fixed global batch credits (`<= 4` commands hard constant cap in `cmd_tx`)** across ALL dock producers under a stalled worker and rapid HWND churn/replacement; **unconditional ack advancement on `Err` command outcomes (zero credit leak/stall)**; stale `binding_epoch` event rejection; `WIN_EVENT_GEOMETRY_OVERFLOW` → `DockReconcile(geometry_overflow)` drift recovery; causal-order preservation in `DockLifecycleBatch`; all-`DESTROY` >512 overflow recovery via `DockReconcile(lifecycle_overflow)` identity invalidation + watching-slot missed-`SHOW` recovery; and hook lifetime through `Pending`/`Quarantined` + post-cleanup no-dock parity.
8. Delayed minimize/restore multi-poll verification (`40 ms` poll / `600 ms` deadline, last-event-wins, deadline reconciliation) AND missed `MOVESIZEEND` recovery via Win32 `GetGUIThreadInfo` (`GUI_INMOVESIZE`, 2 consecutive negative checks, UIPI fallback).
9. 3-layer resize-loop prevention, preserved `OriginalWindowState` across rapid transitions, startup hook-registration/launch/match race closure (`show_hook_installed_gen` + `DockReconcile(startup_hook_ready)` + 10 s deadline), Auto-Snap `SHOW_SETTLE` (400 ms) debounce + eligibility matrix + `attempted`/`snapped` parity, `Ambiguous` / `CompetingSlots`, and manual-detach latch.
10. Verification starvation under 500 sustained rapid commands AND immediate live `shutdown.is_shutting_down()` blocking of new/buffered commands, verification-driven retries/relayouts (`RetryMove`, `replan_after_partial_failure`, `replan_remaining_healthy_slots`, `ReconcileRelayoutNeeded`), and `DeferredTilingOp` (`Retile` / `ApplyProfile { launch: true }`) **including mid-verification shutdown between actions**.
11. Real cross-thread Windows apps + frozen-pump hung app + `WM_DISPLAYCHANGE`/`WM_SETTINGCHANGE`/`WM_DPICHANGED` via `overlay_wndproc` (`src/platform/native/overlay.rs:80`).
12. Migration `.v2.backup` abort-on-failure, Apply/Save isolation, asynchronous `Apply` settlement (bound to **both** `originating_tx_id` and `apply_epoch`, surviving automatic relayout generation bumps while rejecting older transactions) & failed-slot retention of `applied_dock_slots`, unit-preserving (`Px`/`Percent`) `save_dock_geometry_only` with 3-way isolation from newer unsaved draft edits (`SkippedUnsavedSlot`, `is_dirty()`), and full no-dock regression parity.

### 11.2 Achievable Performance Targets (Distinguished From Unconditional OS Guarantees)
Executed via `cargo test --release --test dock_benchmarks -- --ignored --test-threads=1 --nocapture` (zero external crates; methodology in §11.3). These are **engineering acceptance targets for responsive desktop windows on unattached input queues**, not unconditional Win32 kernel guarantees (externally attached input queues or severe OS scheduler contention can exceed wall-clock targets):

| Benchmark | Sample Plan (§11.3) | Acceptance Target (Responsive Unattached Windows) |
|---|---|---|
| `effective_work_area()` + `solve_dock_layout()` (≤ 8 slots) | 1,000 warmup / 10,000 samples | **< 5 µs** median (p50) |
| `win_event_proc` store-only fast path (0 locks, 0 Win32) | 1,000 warmup / 10,000 samples | **< 1 µs** median (p50) |
| Untracked `LOCATIONCHANGE` drain (1,000 events) | 100 warmup / 1,000 bursts | **< 200 µs** p50, **0** worker commands |
| Tracked `LOCATIONCHANGE` coalescing (500 events, 1 HWND) | 100 warmup / 1,000 bursts | Collapses to **1** worker command (≥ 99% coalesced) |
| Worker command latency (active docks / hung target) | 20 warmup / 200 commands | p50 **≤ 0.5 ms**, p99 **≤ 5 ms** (hung target p99 **≤ 10 ms**) |
| Idle CPU (60 s `GetProcessTimes`) | 5 s settle + 60 s continuous window | Disabled: **≤ 0.05%** delta, **0** wakeups; 2 settled docks: **≤ 0.1%**, **0** verify wakeups |
| Working-set RSS delta (`GetProcessMemoryInfo`) | 5 s settle + 3 snapshots @ 20 s | Disabled: **≤ +256 KiB**; 4 active docks: **≤ +2 MiB** |
| Bounded shutdown (`ShutdownDockRelease`, 2 active + 1 hung) | 5 consecutive trials | **≤ 1,500 ms** max across trials (responsive restored; hung/unresolved logged & skipped) |

### 11.3 Reproducible Windows 11 E2E Fixtures, Cleanup & Benchmark Methodology

1. **Self-Contained Reproducible Child-Process Win32 Fixtures (Zero External Apps, Zero New Crates):**
   - Both `tests/dock_e2e_win32.rs` and `tests/dock_benchmarks.rs` spawn real cross-process Win32 windows by re-executing their own compiled test binary (`std::env::current_exe()`) with an internal fixture flag (`--zoneflow-test-fixture`) or a small dedicated child helper—**never** depending on Notepad, Calculator, Edge, or user desktop apps.
   - Each fixture child creates a real top-level `WS_OVERLAPPEDWINDOW` shown non-activating (`SW_SHOWNOACTIVATE` with distinct `pid`, `process_creation_time`, configurable window title/class, optional `WM_GETMINMAXINFO` min-width/min-height floor, and optional stdin/event-controlled `--freeze-pump` mode that intentionally stops calling `GetMessageW`/`DispatchMessageW` to deterministically test hung-window quarantine and bounded shutdown).
   - Multi-instance ambiguity & competing-slot tests spawn 2–3 fixture children sharing the same executable path with controlled titles/classes so `Ambiguous`, `CompetingSlots`, `DockListWindows`, and `DockAttachWindow` three-way `WindowIdentity` revalidation are 100% deterministic.

2. **Guaranteed RAII Cleanup & Isolation (Zero Orphan Windows, Zero User Config Touch):**
   - **Process-tree cleanup:** The test harness creates a Windows Job Object (`CreateJobObjectW` + `SetInformationJobObject(JobObjectExtendedLimitInformation)` with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) and assigns every spawned fixture process to it. A `FixtureGuard` `Drop` implementation signals graceful exit, waits up to 250 ms, calls `TerminateJobObject`, and closes the handle—guaranteeing zero orphan windows or processes even on assertion panic or `Ctrl+C`.
   - **Config & registry isolation:** Every E2E test runs against a unique temp directory (`std::env::temp_dir().join(format!("zoneflow-e2e-{pid}-{seq}"))`) for `config.json` and `.v2.backup`, removed automatically on `Drop`, and never touches the user's real `%APPDATA%` config or Windows autostart registry keys.
   - **Post-test cleanliness assertion:** After worker `ShutdownHandle::trigger()` and thread join, every E2E test asserts that (a) responsive fixture windows were restored within DWM tolerance (or preserved when `restore_on_exit = false`), (b) `DockOwnershipRegistry` and `PendingMoveQueue` are empty, and (c) zero fixture processes remain alive.

3. **Execution Commands & Pre-Flight Environment Checks:**
   - **Live E2E suite:** `cargo test --release --test dock_e2e_win32 -- --ignored --test-threads=1 --nocapture`
   - **Live benchmark suite:** `cargo test --release --test dock_benchmarks -- --ignored --test-threads=1 --nocapture`
   - Both suites use `#[ignore]` so standard headless `cargo test` and GitHub CI stay deterministic and fast; `--test-threads=1` is mandatory so live desktop windows, hooks, and CPU/RSS measurements do not cross-contaminate.
   - Pre-flight check verifies an interactive Windows 11 desktop session with usable `SPI_GETWORKAREA` (`>= 1024×768`) and logs OS build, monitor work area, and elevation state in the test header.

4. **Benchmark Sampling, Percentiles & Pass/Fail Reporting:**
   - **Microbenchmarks & latency:** Discard warmup iterations, record raw `std::time::Instant` durations into a `Vec<Duration>`, sort ascending, and compute nearest-rank `p50`, `p95`, and `p99` (`idx = ((pct * n).ceil() as usize).saturating_sub(1).min(n - 1)`).
   - **Idle CPU (`GetProcessTimes`):** Measure `(kernel_delta + user_delta) / (wall_delta * logical_cpus) * 100.0` over a 60 s steady-state window after a 5 s settle period, and assert `verify_wakeups == 0` via worker instrumentation counters.
   - **Working-set RSS (`GetProcessMemoryInfo` / `PROCESS_MEMORY_COUNTERS::WorkingSetSize`):** Record baseline RSS before enabling docks, then take 3 snapshots at 20 s intervals after 5 s settle and assert the median delta against the §11.2 ceiling.
   - **Acceptance gate:** Every benchmark prints a structured summary table (`metric | p50 | p95 | p99 | target | PASS/FAIL`) to stdout and fails the test with an explicit assertion if any §11.2 target is exceeded.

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

## 13. Summary of Finalization & Independent Audit Resolutions

| Audit / Finalization Item | Architectural Resolution |
|---|---|
| **`e7f1450` #1 — Combined geometry envelope invalidity & clamping (§4.1 #4)** | Added pre-dispatch un-clamped `combined_work_area(raw, committed, in_flight, quarantined)`: rejects post-settle floor breaches before dispatch, defers affected tiling (`tiling_deferred_for_relayout` / `WorkAreaConstrainedByQuarantine`) instead of silently clamping occupied space when a transient union drops below `480×320`, and preserves `quarantined_exclusions` across layout generations (`G`, `G+1`, …) until reconciled or `ConfirmedGoneOrReplaced`. |
| **3-Milestone Consolidation & Responsibility-Based Modularity (§10)** | Consolidated the 7 WPs into 3 audited milestones (**M1:** WP-1+2+3 Headless Engine [APPROVED @ `52f44a9`]; **M2:** WP-4+5 Native/Persistence/Shutdown [APPROVED @ `32e27f2`]; **M3:** WP-6+7 GUI/Hotkeys/Tray/E2E) retaining all individual WP acceptance criteria, and specified modular directory layouts (`src/core/dock/`, `src/api/dock/`, `src/gui/dock/`) preserving all existing public interfaces. |
| **`8be3615` — Shutdown reconciliation & Stage 0 symbol alignment (§3.2, §6.2, §7.3)** | Added mandatory `PendingMoveQueue::clear_all_queued()` before `ShutdownDockRelease`, aligned `ShutdownHandle::is_shutting_down()` (`queue.rs:674`) and `NativeNotifier::post_wake()` (`queue.rs:438`), and preserved all 12 regression-matrix items, CI gates, and zero-new-dependency guarantees. |
| **`52f44a9` M2 Audit P1 #1 — Event queue fixed global batch credits (§6.2, §10.3, §11.1)** | Replaced per-HWND `location_in_flight` pruning (which broke the queue bound under HWND churn) with **4 fixed global batch credits** (`DockGeometryBatch`, `DockLifecycleBatch`, `DockWorkAreaChanged`, `DockReconcile`) backed by 4 scalar `u64` out-of-band acks; credits are released only on worker ack, guaranteeing a strict constant `<= 4` command cap in `cmd_tx`. |
| **`52f44a9` M2 Audit P1 #2 — Immediate shutdown blocking of verification retries, relayouts & deferred launches (§7.3, §10.3, §11.1)** | Required `shutdown.is_shutting_down()` check at the top of every `run_worker_loop_with` iteration and inside `run_dock_verification_tick_with` / `handle()`, immediately latching `begin_shutdown()`, discarding `deferred_tiling_op` (`Retile` / `ApplyProfile { launch: true }`), blocking verification-driven retries/relayouts, drain-rejecting buffered commands, and entering `ShutdownDockRelease`. |
| **`52f44a9` M2 Audit P1 #3 — Stale binding, geometry overflow, missed drag-end & delayed minimize/restore recovery (§5.3, §6.2, §10.3, §11.1)** | Added `binding_epoch` tagging (`tracked_hwnds: HashMap<isize, u64>`) to drop stale events; `WIN_EVENT_GEOMETRY_OVERFLOW` → `DockReconcile(geometry_overflow)`; native Win32 `GetGUIThreadInfo` (`GUI_INMOVESIZE`, 2 consecutive negative checks + UIPI fallback) for missed `MOVESIZEEND`; and bounded multi-poll verification (`40 ms` poll / `600 ms` deadline, last-event-wins) for delayed `MINIMIZESTART`/`MINIMIZEEND`. |
| **`52f44a9` M2 Audit P1 #4 — Startup hook/launch/match race & Auto-Snap parity (§6.3, §10.3, §11.1)** | Published `watching_show` before launch + `show_hook_installed_gen` → `DockReconcile(startup_hook_ready)` + pre-timeout catch-up scan; preserved `hooks.rs:33, 467–514` `SHOW_SETTLE` (400 ms) debounce, `auto_snap_eligible(&facts)`, `attempted`/`snapped`, `AutoSnapResult`, and no-dock `AutoSnapWindow` fast path verbatim. |
| **`52f44a9` M2 Audit P1 #5 — Synchronous native protection via `Inner::claim_dock_tentative()` (§3.1, §10.3, §11.1)** | Mandated synchronous `Inner::claim_dock_tentative()` (`src/api/state/mod.rs:275–299`) before every initial dock mutation across all attachment paths, with bounded non-fatal retry (`50 ms`, max 3 attempts) on `Err("native_mutation_in_progress")`. |
| **`52f44a9` M2 Audit P2 #6 — Async Apply settlement, failed slots & drag geometry save draft isolation (§7.2, §10.3, §11.1)** | Defined per-slot `pending_apply_slots` keyed by monotonic `apply_epoch` (surviving automatic relayout generation bumps while superseded only by explicit `Apply`, retaining prior `applied_dock_slots` on failure/quarantine, preserving user `size_value`/`size_unit` on `ClampedByApp`), and unit-preserving (`Px` vs `Percent`) 3-way isolation for `save_dock_geometry_only()` preserving both unrelated draft edits and newer unsaved geometry/unit edits on the same slot. |
| **`c061c9e` M2 Re-Audit — Four final corrections (§6.1–6.2, §7.2, §7.3, §10.3, §11.1)** | (1) Decoupled pending Apply snapshots from `layout_generation` via `apply_epoch` + `originating_tx_id` binding (automatic replans carry forward `apply_epoch` and update `originating_tx_id`; older transactions can never promote newer configs); (2) required live `shutdown.is_shutting_down()` checks immediately before every mutation dispatch inside verification ticks (blocking mid-verification shutdown races); (3) mandated unconditional out-of-band ack advancement on both `Ok` and `Err` command outcomes (preventing credit leaks/stalls); (4) added `size_value_for_unit(landed_px, unit, axis_extent_px)` so learned drag geometry preserves `Px`/`Percent` units across `Saved`, `Applied`, and `Draft`. |
| **`32e27f2` M3 Plan Audit — Five missing Milestone 3 specifications (§10.4, §11.2, §11.3)** | Updated Milestone 3 (WP-6 + WP-7) against approved Milestone 2 baseline `32e27f2` (CI run `52703253206`): (1) **GUI architecture** — exact `CommandPayload` variants, `emits_state_change()` rules, `DockStateDto`/`DockSlotRuntimeDto`/`DockWindowCandidateDto` in `StateSnapshot`, single `AppStore` mirroring, and full 100% `DockConfig`/`DockSlotConfig`/`DockTargetSpec` coverage in `View::Dock`; (2) **Configuration** — explicit 4-plane `Draft`/`Saved`/`Applied`/live-runtime separation table, cross-verb isolation, and `DialogService` dirty guard; (3) **Window picker** — `PickerState` reuse with `PickerTarget` + `PickerSource::Windows`, per-HWND `DockListWindows`, three-way `WindowIdentity` revalidation on `DockAttachWindow`, and inline `Ambiguous`/`CompetingSlots` resolution; (4) **Hotkeys & tray** — single shared `toggle_all_docks`/`toggle_dock_slot` authority, immutable `slot_id` keys (`dock_toggle:<id>`, `dock:<id>`), dynamic `combined_bindings`/`SettingsForm` registration, and `flush_worker_side_effects`-synchronized `TrayMenuState`; (5) **Testing** — reproducible self-re-exec Win32 child fixtures (including `--freeze-pump`), Job Object RAII cleanup & temp-dir isolation, exact `--ignored --test-threads=1` invocations, and warmup/sample/percentile/`GetProcessTimes`/`GetProcessMemoryInfo` benchmark methodology. |
