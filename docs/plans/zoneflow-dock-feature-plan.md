# ZoneFlow — Dock Feature Plan (Stage 1 Authoritative Architecture)

- **Document Status:** Revised for Stage 1 Approval (aligned to approved Stage 0 baseline at commit `da400a1`)
- **Scope:** Stage 1 — Generic Screen-Edge Docking (single-monitor, four edges, multiple docks, native GPUI UI, hotkeys, tray, persistence)
- **Deferred Scope:** Stage 2 (App-to-App Docking) and Stage 3 (WebView2 Companion Surface) — explicitly out of scope for Stage 1; no premature infrastructure permitted.
- **Repository Baseline:** `main` @ `da400a1` (518 headless tests / 575 GPUI tests passing; `tests/layer_boundaries.rs` green).

---

## 1. Non-Negotiable Architectural Requirements

1. **Lean, Generic, Durable Architecture:** Stage 1 supports docking *any* compatible top-level Win32 window (attached live or launched via existing launcher infrastructure) on any of the four screen edges (`Left`, `Right`, `Top`, `Bottom`), with zero app-specific hacks.
2. **Strict Four-Layer Architecture (Enforced by `tests/layer_boundaries.rs`):**
   - `src/core/` (pure domain logic, schemas, geometry, state machines — zero Win32, zero GPUI, zero `unsafe`).
   - `src/platform/` (Win32 APIs, hooks, mover, matching, launcher, tray/hotkeys — the **only** layer permitted to contain `unsafe`).
   - `src/api/` (single worker thread `zoneflow-worker`, `Inner` state authority, command dispatch, persistence orchestration).
   - `src/gui/` (GPUI views, `gpui_kit` widgets, theme tokens — zero `std::fs`, zero Win32).
3. **Zero New Dependencies:** No new crates in `[dependencies]` or `[dev-dependencies]`. Retain the exact crate set in `Cargo.toml` at `da400a1` (see Section 8).
4. **Single-Authority Reuse (No Duplication):**
   - One authoritative effective work area (`Inner::effective_work_area()` backed by `core::dock::effective_work_area()`).
   - One authoritative ownership registry (`DockOwnershipRegistry` in `src/core/dock.rs`, mirrored out-of-band to `NativeQueue::dock_protection` in `src/platform/native/queue.rs`).
   - One native hook/event pump (`zoneflow-native` in `src/platform/native/`) and one command worker (`zoneflow-worker` in `src/api/worker.rs`).
   - One atomic persistence & partial-save pipeline (`save_config_to` in `src/core/config/io.rs` and `saved_baseline_config` / `persist_patched_saved` private helpers inside `src/api/state/mod.rs`, exposed via focused `save_*_only()` methods).
   - One window-placement engine (`src/platform/win32/mover.rs` + `src/platform/win32/apply.rs`).
5. **No Temporary Patches or Speculative Abstractions:** No trait hierarchies for single implementations, no Stage 2/3 scaffolding, no polling threads, and no per-event disk writes.
6. **Zero-Regression No-Dock Guarantee:** When docking is globally disabled or no dock slots are active, ZoneFlow behaves identically to pre-dock `main` with negligible idle overhead (0 verification timers, 0 additional hooks, O(1) empty-set short-circuits).

---

## 2. Approved Stage 0 Baseline (`da400a1`) — What Already Exists and Must Be Reused

The previous plan pre-dated Stage 0 and contained superseded descriptions (including a now-prohibited rule allowing premature ownership release after timeout). Stage 1 builds **strictly** on the following verified Stage 0 primitives at `da400a1`:

| Layer | File | Verified Stage 0 Primitives to Reuse Directly |
|---|---|---|
| `core` | `src/core/dock.rs` | `MIN_EFFECTIVE_W = 480`, `MIN_EFFECTIVE_H = 320`, `DEFAULT_MOVE_MAX_ATTEMPTS = 3`, `DEFAULT_MOVE_DEADLINE_MS = 600`, `DEFAULT_VERIFY_INTERVAL_MS = 30`; `DockSide`, `DockReservation`, `DockReservationError` (`InvalidWorkArea`, `InvalidExtent`, `ExceedsTilingFloor`, `InvalidDockRect`, `OverlapsEffectiveWorkArea`, `OutsideReservedStrip`); `effective_work_area()`, `validate_dock_reservation(raw, existing, candidate, actual_dock_rect)`, `rects_overlap()`, `rect_contained_in()`, `rect_within_tolerance()`; `WindowOwner` (`Unmanaged`, `Tiled`, `Docked { slot_id, tentative }`, `ManagedTarget { slot_id, tentative }`), `DockOwnershipRegistry` (cached `protected_hwnds()`, `claim_tentative`, `commit_slot`, `release_hwnd`, `release_slot`, `is_dirty`/`mark_synced`); `DockTransactionPhase` (`Detached`, `Attaching`, `Active`, `Detaching`, `Minimized`, `WaitingForApp`, `WaitingForTarget`), `ObservedWindowState`, `MoveAttemptPhase`, `PendingMove` (`with_expected_state`, `observed_state_matches`, `rebase_for_dispatch`, `evaluate_verify`), `PendingMoveOutcome`, `MoveCompletion`, `QuarantinedMove { tx_id, desired_visible, degraded }`, `PendingMoveQueue` (`enqueue`, `finish_active(hwnd, tx_id, ...)`, `reconcile_quarantined(hwnd, tx_id, ...)`, `clear_if_identity_gone(hwnd, tx_id, ...)`, `clear_for_tx(hwnd, tx_id)`). |
| `platform` | `src/platform/win32/mover.rs` | `is_hung_window`, `show_window_async`, `read_visible_frame`, `compute_outer_for_visible`, `place_window_once`, `capture_window_state`, `restore_window_state_async`, `OriginalWindowState`. |
| `platform` | `src/platform/win32/matching.rs` | 5-field `WindowIdentity` (`hwnd`, `pid`, `process_creation_time`, `exe_path_normalized`, `class_name`), `process_creation_time`, `capture_window_identity`, `verify_window_identity`, `normalize_path`. |
| `platform` | `src/platform/win32/apply.rs` | All tiling, retile, cycle, maximize, and restore paths already take explicit `(area: Rect, excluded_hwnds: &HashSet<isize>)`. |
| `platform` | `src/platform/native/queue.rs` | `NativeQueue` (`QUEUE_CAP = 256`, `(kind, Option<isize>)` coalescing, non-droppable `Shutdown`) + independent short-locked `dock_protection: Mutex<DockProtectionState>` (`set_dock_protected`, `try_claim_dock_protected`, `try_begin_native_mutation` → RAII `NativeMutationGuard`). |
| `api` | `src/api/state/mod.rs` | `Inner::raw_work_area()`, `Inner::effective_work_area()`, `Inner::dock_protected_hwnds()`, `Inner::claim_dock_tentative()`, `Inner::release_dock_slot()`, `Inner::release_dock_hwnd()`, `Inner::commit_dock_reservation()`, `Inner::history: Vec<Snapshot>`, `Inner::save()`, `Inner::save_to()`, `Inner::saved_baseline_config()`, `Inner::persist_patched_saved()`, `Inner::save_custom_apps_only()`, `Inner::save_hotkey_bindings_only()`, `Inner::revert_draft()`, `Inner::reload_from_disk()`. |
| `api` | `src/api/worker.rs` | Single `zoneflow-worker` thread with startup + dirty-gated `sync_unsnap_mirror` and `sync_dock_protected` backstop that runs **even when a command returns `Err`**. |

---

## 3. Transaction, Ownership & Recovery Architecture

### 3.1 Core Invariants (Stage 0 Preserved & Extended)
1. **Claim-Before-Mutate:** Every dock placement or restore MUST claim tentative ownership in `DockOwnershipRegistry` and synchronize `NativeQueue::dock_protection` *before* issuing any Win32 mutation (`SetWindowPos` / `ShowWindowAsync` / `SetWindowPlacement`).
2. **Per-HWND Busy Gate:** Before touching an HWND on either `zoneflow-worker` or `zoneflow-native`, acquire `NativeQueue::try_begin_native_mutation(hwnd)` (`NativeMutationGuard`). Conflicting mutations from Auto-Snap or tiling are rejected immediately rather than interleaved.
3. **Full-State Verification:** Per Stage 0 (`da400a1`), a `PendingMove` is complete **only** when `ObservedWindowState` matches **all** expected properties: visible DWM frame (within tolerance), show-state (`SW_SHOWNORMAL` vs `SW_SHOWMAXIMIZED` / `SW_SHOWMINIMIZED`), and topmost flag (`WS_EX_TOPMOST`). A matching rect alone never reports completion while a show-state or topmost mutation is still pending.
4. **Transaction-ID-Guarded Queue Cleanup:** Every completion, reconciliation, or identity-gone cleanup MUST pass `(hwnd, tx_id)` to `PendingMoveQueue::finish_active`, `reconcile_quarantined`, `clear_if_identity_gone`, or `clear_for_tx`. Stale callbacks or earlier timers can **never** clear a newer transaction for the same HWND.
5. **No Premature Ownership Release on Timeout (CRITICAL CORRECTION):** If a move exceeds `DEFAULT_MOVE_MAX_ATTEMPTS = 3` or `DEFAULT_MOVE_DEADLINE_MS = 600`, ownership is **never** released. The HWND transitions to **`Quarantined`** — remaining in `DockOwnershipRegistry` and `NativeQueue::dock_protection` so Auto-Snap and tiling cannot collide with a still-in-flight `SWP_ASYNCWINDOWPOS` or hung window — until explicitly reconciled or proven destroyed.

### 3.2 Complete Transaction State Machine

```text
                       ┌──────────────────────────┐
                       │           Idle           │ (No HWND bound to slot)
                       └────────────┬─────────────┘
                                    │ Attach / AutoReattach / LaunchMatched
                                    ▼
                       ┌──────────────────────────┐
        ┌─────────────▶│         Pending          │ (Tentative claim in Registry + NativeQueue;
        │              │ (Active in MoveQueue)    │  OriginalWindowState captured; async move issued)
        │              └──┬──────────┬─────────┬──┘
        │                 │          │         │
  Re-layout /       Verify OK   Timeout /   Identity Gone /
  Resize /          (frame +    Hung /      Destroyed /
  Latest-Intent     state +     UIPI /      Min-Size Violation
  Coalesce          topmost)    Partial     (post-verify)
        │                 │     Failure        │
        │                 ▼          │         ▼
        │        ┌────────────────┐  │  ┌────────────────┐
        ├────────│     Active     │  │  │   Releasing    │ (Restore OriginalWindowState
        │        │ (Committed     │  │  │ (Tracked in    │  via PendingMoveQueue; keeps
        │        │  Reservation)  │  │  │  MoveQueue)    │  ownership until verified or
        │        └────────┬───────┘  │  └───────┬────────┘  proven gone)
        │                 │          │          │
        │           Detach / Disable /    Verify Restore OK
        │           Drag-to-Undock /      or Identity Gone
        │           Slot Deleted                │
        │                 │                     ▼
        │                 │             ┌────────────────┐
        │                 └────────────▶│    Released    │──▶ Idle
        │                               └────────────────┘
        │                            │
        │                            ▼ (Timeout / Unresponsive / Unresolved)
        │                 ┌────────────────────────┐
        │   User Retry /  │      Quarantined       │ (Ownership RETAINED; Reservation NOT
        └───Reconcile─────┤ (Protected from Tiling │  committed or held stale; polled on
            OK or Force   │  and Auto-Snap)        │  bounded backoff / user action)
            Unmanage ──▶  └────────────────────────┘
```

### 3.3 Detailed Transition & Edge-Case Rules
- **Latest-Intent Coalescing (`PendingMoveQueue::enqueue`):** Rapid attach → resize → detach or multi-step drag-resize on the same HWND does not cancel an in-flight Win32 call mid-flight. Instead, the newest intent is stored in `queued_latest` (replacing any prior superseded queued intent). When the active transaction finishes or settles, `PendingMoveQueue` rebases and dispatches `queued_latest` with a fresh `tx_id`.
- **Cancellation:** Canceling a `Pending` attach transitions intent to `Releasing` (queued as `queued_latest` if a Win32 call is active, or dispatched immediately if between attempts) so the window is restored to its captured `OriginalWindowState` before releasing ownership.
- **Quarantine & Recovery:**
  - Triggered when an attach, resize, or restore hits `DEFAULT_MOVE_DEADLINE_MS` (600 ms) or `DEFAULT_MOVE_MAX_ATTEMPTS` (3), or when `is_hung_window(hwnd)` becomes true mid-transaction.
  - While `Quarantined`:
    1. `DockOwnershipRegistry` retains protection (`WindowOwner::Docked { slot_id, tentative }`) and quarantine state lives exclusively in `PendingMoveQueue::quarantined` (`QuarantinedMove { tx_id, desired_visible, degraded }`) so Auto-Snap and tiling ignore the HWND without adding duplicate state to `WindowOwner`.
    2. If the window was *never* successfully committed, **no** `DockReservation` is committed (preventing phantom reservations). If it *was* previously committed and a resize/re-layout timed out, the existing reservation is validated against the actual observed frame or dropped if the window left the strip.
    3. Bounded background reconciliation checks quarantined HWNDs only on lifecycle events or a low-frequency backoff tick (1s → 2s → 5s, capped; stopped immediately when quarantine is empty).
    4. If `verify_window_identity(&expected)` fails (window destroyed or HWND recycled to a different process/class/creation time), `clear_if_identity_gone(hwnd, tx_id, false)` releases ownership and returns the slot to `Idle`.
    5. User-initiated **Retry** re-enters `Pending`; user-initiated **Force Unmanage** clears ownership and reservation *only* after checking `is_hung_window` and warning in UI that the app did not confirm restoration.
- **Partial Failures:**
  - If `SetWindowPos` succeeds on position/size but fails on `WS_EX_TOPMOST` (or `ShowWindowAsync` fails to unmaximize), `ObservedWindowState` fails verification, triggering bounded retry and then `Quarantined` with a specific diagnostic (`TopmostRejected` / `ShowStateMismatch`) rather than silently reporting `Active`.
- **Stale Events & Recycled HWNDs:** Every hook event and verification tick validates the full 5-field `WindowIdentity` (`hwnd`, `pid`, `process_creation_time`, `exe_path_normalized`, `class_name`) via `verify_window_identity(&expected)` (`src/platform/win32/matching.rs:529`). Windows reuses HWND values rapidly within the same process (e.g., Electron/Chromium transient windows) and across processes; `process_creation_time` + `class_name` + `exe_path_normalized` reject recycled HWNDs immediately.
- **Bounded Shutdown & Unresolved Recovery:**
  - On app exit (`src/bin/screenlayout.rs` already gives `zoneflow-worker` a 15 s join budget and `zoneflow-native` a 5 s join budget):
    1. Worker enters `ShutdownDockRelease` with a strict **total budget of 1,500 ms** across all active/pending docks (leaving ample headroom inside the 15 s worker join).
    2. For each responsive docked HWND (`!is_hung_window(hwnd)` and `verify_window_identity` passes), issue `restore_window_state_async` (`SetWindowPlacement` with `WPF_ASYNCWINDOWPLACEMENT` + topmost restore) and poll verification up to a per-window slice (capped at 250 ms, total ≤ 1,500 ms).
    3. For **hung or unresponsive windows**, **do not block** and **do not falsely claim restoration succeeded**: log a structured `tracing::warn!` with slot ID, executable name, and reason (`hung_window` / `shutdown_budget_exhausted`), skip synchronous Win32 waits, and exit cleanly.
    4. Persist no ephemeral HWND state to disk (only explicit user config survives restarts).

---

## 4. Screen-Edge Geometry & Reservation Architecture

### 4.1 Internal Reserved Area vs. Windows System-Wide Work Area
Stage 1 explicitly implements a **ZoneFlow-internal reserved area**, **not** a Windows system-wide work-area reservation (`SHAppBarMessage(ABM_NEW / ABM_SETPOS)` or `SystemParametersInfoW(SPI_SETWORKAREA)`):

| Dimension | ZoneFlow Internal Reserved Area (Stage 1) | Windows System-Wide AppBar (`SHAppBarMessage`) |
|---|---|---|
| Mechanism | Subtract committed `DockReservation` strips from `raw_work_area()` (`SPI_GETWORKAREA`) inside `core::dock::effective_work_area()`. | Register a shell AppBar window with `explorer.exe` (`SHAppBarMessage`, [Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shappbarmessage)). |
| Crash Safety | **100% crash-safe:** if ZoneFlow crashes or is killed, OS work area is untouched. | Orphaned AppBar can leave a stuck desktop dead zone until Explorer restarts. |
| Scope of Effect | All ZoneFlow layouts, tiling, retiling, Auto-Snap, and ZoneFlow maximize respect `effective_work_area()`. | Affects native OS maximize (`Win+Up`) of third-party apps, but triggers global `WM_SETTINGCHANGE` storms across all apps on every resize. |
| Multi-Dock & Arbitrary Apps | Works natively for any third-party HWND without subclassing or injecting into foreign processes. | Requires a ZoneFlow-owned HWND per AppBar strip and complex Explorer coordination. |

*Documented Limitation (Section 10):* Native Windows maximize (`Win+Up` or title-bar Maximize button) on an *unmanaged* third-party window still maximizes to the OS `raw_work_area()`, which may overlap a non-topmost dock. Users who want a dock always visible over natively maximized windows can enable per-slot **Always on Top** (`topmost: true`).

### 4.2 Deterministic Multi-Dock Layout & Corner Allocation
All geometry calculations are pure functions in `src/core/dock.rs`, always computed **from scratch from `raw_work_area()`** (never incrementally from a prior `effective_work_area()`), eliminating progressive shrinking by construction.

1. **Deterministic Slot Ordering:** Active, enabled dock slots are ordered deterministically by `(edge_priority, slot_order, slot_id)` where `slot_order` is the user's ordered slot index in config.
2. **Corner Allocation Rule (Horizontal-First):**
   - `Top` and `Bottom` strips claim full `raw_work_area.width` first (spanning left-to-right corners).
   - `Left` and `Right` strips occupy the remaining vertical span `[top_reserved_bottom, bottom_reserved_top]` between `Top` and `Bottom`.
   - This rule is deterministic, matches standard desktop shell conventions (taskbar/panel horizontal priority), and guarantees zero corner overlap between perpendicular edges.
3. **Multiple Docks on the Same Edge:**
   - Multiple active docks on the same edge stack **inward** in `slot_order` (index 0 closest to the screen edge, index 1 adjacent inward, separated by `dock_gap_px`).
   - Each strip's outer boundary is computed from the cumulative thickness of prior strips on the same edge plus `dock_gap_px`.
   - `effective_work_area()` subtracts the total thickness (sum of committed strips + inter-dock gaps + outer edge gap) per side from `raw_work_area()`.
4. **Sizing (`ExtentSpec`) & Work-Area Floor:**
   - Each slot specifies `ExtentSpec::Px(i32)` or `ExtentSpec::Percent(f32)` (clamped to `[5.0, 45.0]` % of the raw axis length).
   - Before any placement is dispatched, the solver checks that the resulting `effective_work_area()` satisfies `width >= MIN_EFFECTIVE_W (480)` and `height >= MIN_EFFECTIVE_H (320)`.
   - If adding or growing a dock would breach the floor:
     - On **initial attach / enable**: reject the slot cleanly with `DockReservationError::ExceedsTilingFloor` (status `Blocked (Work Area Floor)`), leaving existing docks untouched.
     - On **interactive resize**: clamp the requested thickness to the maximum legal value that preserves `MIN_EFFECTIVE_W × MIN_EFFECTIVE_H` and non-overlap with opposite-edge docks.
     - On **display resolution shrink** (`WM_DISPLAYCHANGE` / `WM_SETTINGCHANGE`): proportionally shrink percentage docks first, then clamp pixel docks down to their minimum, and if the floor is still violated, automatically detach the lowest-priority (highest `slot_order`) dock(s) with status `Detached (Display Too Small)` rather than corrupting the work area.

### 4.3 Post-Landed Geometry Validation & Edge-Case Behavior
- **Validate Actual Landed Geometry Before Committing:**
  - After `PendingMove` reports frame + show-state + topmost settled, read the actual visible DWM frame (`read_visible_frame`) and run `validate_dock_reservation(raw_work_area, &existing_reservations, candidate, actual_dock_rect)` (`src/core/dock.rs:134`).
  - `validate_dock_reservation` enforces: non-empty valid rect, `OutsideReservedStrip` (the landed window must fit inside its assigned strip within `FRAME_TOLERANCE_PX`), no overlap with any other committed `DockReservation` (`rects_overlap`), no overlap with the resulting `effective_work_area()`, and preservation of `MIN_EFFECTIVE_W × MIN_EFFECTIVE_H`.
- **App-Enforced Minimum Sizes (`WM_GETMINMAXINFO`):**
  - Some apps (e.g., Chromium/Electron, Visual Studio, Teams) enforce a minimum window width/height larger than the requested dock strip.
  - If the landed visible frame exceeds the requested strip width/height:
    1. If expanding the strip to the app's actual landed dimension *still* satisfies `MIN_EFFECTIVE_W × MIN_EFFECTIVE_H` and does not overlap any other dock, Stage 1 can either **auto-fit** (if `allow_min_size_expand: true`, default `true` for initial attach) and record the actual landed reservation, **or** fail cleanly if it exceeds the tiling floor (`Blocked (Min Size)`), restoring `OriginalWindowState` and never committing a phantom reservation.
- **Maximize / Minimize / Drag-to-Undock on a Docked Window:**
  - **User minimizes docked window** (`EVENT_SYSTEM_MINIMIZESTART` / `IsIconic`): temporarily **suspend** its `DockReservation` (reclaiming the strip for tiling) while retaining slot binding (`Status::Minimized`); on restore (`EVENT_SYSTEM_MINIMIZEEND`), re-attach into its strip if the floor still permits.
  - **User maximizes docked window** (`IsZoomed`): treated as an explicit user override — detach the dock cleanly (release ownership & reservation, mark `Detached (User Maximized)`) rather than fighting the user in an infinite snap loop.
  - **User drags docked window away (`drag_to_undock: true`):** When `EVENT_SYSTEM_MOVESIZEEND` fires for a docked HWND, compare its new visible frame against its committed strip:
    - If **only the inner edge** moved (resize along the dock axis) and the window stayed anchored to the screen edge: treat as **interactive dock resize**, clamp to valid bounds, update reservation, retile non-docked windows, and persist the learned extent via `persist_patched_saved()` (never saving unrelated draft edits).
    - If the window was **moved away from the edge** by more than `drag_undock_threshold_px` (default `48 px`): treat as **drag-to-undock** — release ownership and reservation cleanly (keep the user's new window position, do *not* snap it back to `OriginalWindowState`), mark slot `Detached (User Dragged)`.
- **Display, DPI & Taskbar Changes:**
  - On `WM_DISPLAYCHANGE`, `WM_SETTINGCHANGE` (`SPI_SETWORKAREA` / `"WorkArea"`), or `WM_DPICHANGED`, recompute all active dock target rects from the fresh `raw_work_area()` (`SPI_GETWORKAREA`), dispatch coalesced `PendingMove` updates, re-validate landed frames, and retile the active layout if `effective_work_area()` changed.

---

## 5. Native Events, Win32 Delivery & Performance Architecture

### 5.1 Critical Win32 Finding — Broadcast Message & DPI Routing
Inspection of `src/platform/native/mod.rs` (lines 592–643) and `src/platform/native/overlay.rs` (line 80) against official Microsoft Learn documentation revealed a critical defect in the previous plan:

- `hidden` (`src/platform/native/mod.rs:592–608`) is created with `hwndParent = Some(HWND_MESSAGE)` (a **message-only window**). Per Microsoft Learn ([*Window Features — Message-Only Windows*](https://learn.microsoft.com/en-us/windows/win32/winmsg/window-features)), message-only windows **do not receive broadcast messages** (`WM_DISPLAYCHANGE`, `WM_SETTINGCHANGE`) and do not receive top-level `WM_DPICHANGED`.
- `overlay` (`src/platform/native/mod.rs:615–643`, handled by `overlay_wndproc` in `src/platform/native/overlay.rs:80`) **is** a top-level `WS_POPUP` window (`hwndParent = None`) running on the exact same `zoneflow-native` thread.
- **Stage 1 Fix:** Handle `WM_DISPLAYCHANGE` ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/gdi/wm-displaychange)), `WM_SETTINGCHANGE` filtered to `wParam == SPI_SETWORKAREA` or `lParam` matching `"WorkArea"` / null ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/winmsg/wm-settingchange)), and `WM_DPICHANGED` ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/hidpi/wm-dpichanged)) in **`overlay_wndproc`**. On receipt, update `overlay` bounds to the fresh `raw_work_area()` and enqueue a coalesced `NativeEvent::WorkAreaChanged` to `NativeQueue`.

### 5.2 Win32 API Grounding (Verified Against Microsoft Learn)
- **`SetWindowPos` + `SWP_ASYNCWINDOWPOS`** ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowpos)): Prevents the calling thread from blocking if the target window belongs to a hung thread by posting the request asynchronously to the target's message queue. Because it returns *before* the target processes the move, immediate `read_visible_frame` cannot verify completion — hence Stage 0's `PendingMoveQueue` asynchronous verification loop (`DEFAULT_VERIFY_INTERVAL_MS = 30`, `DEFAULT_MOVE_DEADLINE_MS = 600`).
- **`SetWindowPlacement` + `WPF_ASYNCWINDOWPLACEMENT`** ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowplacement), [`WINDOWPLACEMENT`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-windowplacement)): Used by `restore_window_state_async` so restoring normal/maximized state never blocks on a hung target. Coordinates are workspace coordinates (already handled consistently by `capture_window_state`).
- **`ShowWindowAsync`** ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-showwindowasync)): Posts show-state change without waiting for target thread response; verified via `ObservedWindowState` before reporting completion.
- **`SetWinEventHook` (`WINEVENT_OUTOFCONTEXT`)** ([Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwineventhook)): Delivers events asynchronously and sequentially to the `zoneflow-native` message loop without DLL injection. Because delivery is out-of-context, events may arrive after a window has already closed or its HWND has been reused — therefore every event handler validates `WindowIdentity` before acting.
- **`PeekMessageW` / `SendMessageTimeoutW`** ([`PeekMessageW`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-peekmessagew), [`SendMessageTimeoutW`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendmessagetimeoutw)): Never issue blocking `SendMessageW` to foreign HWNDs from `zoneflow-native` or `zoneflow-worker`.

### 5.3 Event Routing, Coalescing & Overflow Recovery
1. **Extend Existing Hook Module (`src/platform/native/hooks.rs`):**
   - Already installed on `zoneflow-native` today (separate toggleable lifecycles): `EVENT_SYSTEM_MOVESIZESTART` (`set_movesize_hook`, gated by `restore_unsnap_size`) and `EVENT_OBJECT_SHOW` (`set_auto_snap`, gated by `auto_snap_enabled`).
   - **Stage 1 extension (lazy, gated by docking state):** Add dock lifecycle hook registration inside `hooks.rs` for `EVENT_SYSTEM_MOVESIZEEND`, `EVENT_OBJECT_DESTROY`, `EVENT_SYSTEM_MINIMIZESTART`, `EVENT_SYSTEM_MINIMIZEEND`, and (only while a dock slot is active or armed) `EVENT_OBJECT_LOCATIONCHANGE`, reusing the existing store-only `win_event_proc` + `WIN_EVENT_PENDING` (`WIN_EVENT_PENDING_CAP = 1024`) drain on `zoneflow-native`. When docking is globally disabled and no slots are armed, **zero** dock hooks are installed.
   - **Zero new WinEvent hook threads** and **zero polling loops** when idle.
   - **Fast-Path Filtering in Hook Callback:** Check `NativeQueue::dock_protection` (short-locked mutex, < 1 µs) first. If no dock slots are active AND `auto_reattach` has no armed detached slots, dock hook logic short-circuits in O(1) with zero allocations.
2. **Bounded Geometry Coalescing & Lifecycle Overflow Recovery (`src/platform/native/queue.rs`):**
   - `NativeQueue` (`QUEUE_CAP = 256`) already coalesces by `(kind, Option<isize>)` and preserves `Shutdown` as non-droppable.
   - **Lifecycle Overflow Protection:** Mark `WorkAreaChanged`, `DockDestroyed`, and a dedicated coalescing `LifecycleOverflowResync` sentinel as **high-priority / non-droppable** (if `QUEUE_CAP` is reached during a geometry storm, drop lowest-priority `LocationChange` events first; if a lifecycle event would ever be dropped, set the coalescing `LifecycleOverflowResync` flag).
   - On `LifecycleOverflowResync`, `zoneflow-worker` runs a **bounded reconciliation pass** over *only* the currently registered/armed dock slots (typically 1–8 HWNDs, never a full desktop `EnumWindows` scan unless an explicit user-triggered "Re-scan" is requested) to detect missed `DESTROY`, `MINIMIZE`, or geometry drift.
3. **Dock Precedence Over Auto-Snap (Without Blocking Unrelated Windows):**
   - When `EVENT_OBJECT_SHOW` or `EVENT_SYSTEM_MOVESIZEEND` arrives for an HWND:
     1. If `try_claim_dock_protected(hwnd)` returns `false` (already owned/quarantined by a dock), Auto-Snap skips it immediately.
     2. If an armed detached dock slot has `auto_reattach: true`, the worker evaluates dock slot matchers **before** Auto-Snap. If it uniquely matches a single slot (`match_count == 1`), Dock claims it and Auto-Snap is skipped. If it does not match any dock slot (or is ambiguous), Auto-Snap proceeds normally with zero blocking delay.
4. **Reliable Verification Scheduling (Zero Idle Wakeups):**
   - `zoneflow-worker` uses a bounded `recv_timeout(next_deadline)` on its command/event channel **only** while `PendingMoveQueue` has active moves (`30 ms` interval) or quarantined moves (`1s → 2s → 5s` backoff).
   - When `PendingMoveQueue` is empty (the normal idle state, and always when docking is disabled), `zoneflow-worker` blocks indefinitely on `recv()` — **0.0% idle CPU, 0 timer wakeups**.
5. **Defensive Handling of Missed `SHOW`/`DESTROY` & Same-Process HWND Reuse:**
   - Every slot interaction, resize, work-area change, and bounded quarantine tick verifies `IsWindow(hwnd)` + `verify_window_identity(&expected)`.
   - If a docked app silently closes without delivering `EVENT_OBJECT_DESTROY` (e.g., process termination under load), the next work-area event, layout apply, or user interaction detects `!IsWindow(hwnd)` / identity mismatch, clears `DockOwnershipRegistry` + `DockReservation`, and transitions the slot cleanly to `Detached`.

---

## 6. Configuration, State Model & Persistence Architecture

### 6.1 Four-State Model (Explicitly Separated)
Stage 1 preserves ZoneFlow's existing separation in `src/api/state/mod.rs` and extends it cleanly to `config.dock`:

| State | Authority | Contents | Mutated By |
|---|---|---|---|
| **Draft** | `Inner::config` | Editable `AppConfig` (including `dock: DockConfig`), tracked in `Inner::history` for Undo/Redo. | GUI edits on Dock/Editor/Settings pages, Undo/Redo, `revert_draft`, `reload_from_disk`. |
| **Applied** | `Inner::applied_profile` + `Inner::applied_dock_config` | Last configuration snapshot applied to live windows. | `Apply` command, startup apply, profile/dock apply. |
| **Saved** | Disk JSON (`ScreenLayout.json` next to `current_exe()`) mirrored by `Inner::saved_baseline_config()` | Last explicitly persisted configuration on disk. | `Save` command, `persist_patched_saved()` (via focused `save_*_only()` methods). |
| **Live Runtime** | `Inner::dock_runtime` (`DockOwnershipRegistry`, `PendingMoveQueue`, active `DockReservation`s, per-slot `DockSlotStatus`, `OriginalWindowState`) | Ephemeral OS window bindings and in-flight transactions (never written to `ScreenLayout.json`). | Attach/detach/resize/reconcile/shutdown/native events. |

### 6.2 Operations & Semantics
- **Apply:** Validates `Draft.dock`, computes target layout against `raw_work_area()`, reconciles live slots against `Draft.dock` (detaching removed/disabled slots, re-laying out resized/moved slots, attaching newly enabled slots if configured), and updates `Applied` on success. **Does not write to disk.**
- **Save:** Validates and atomically writes the full `Draft` via `save_config_to` (`.json.tmp` → `rename`), updating `Saved` baseline.
- **Discard (`revert_draft`):** Reverts `Draft` to `Saved` baseline (pushing/clearing dirty state) without unexpectedly detaching already-applied docks unless the user clicks **Apply**.
- **Reload (`reload_from_disk`):** Reloads `ScreenLayout.json` (running idempotent migration if needed), replaces `Draft` and `Saved`, and leaves live runtime coherent (reconciling if auto-apply is triggered).
- **Undo / Redo (`Inner::history`):** Snapshots `cfg_json` (which includes `dock: DockConfig`), so Dock configuration edits participate in the exact same Undo/Redo stack as zones and profiles with zero duplicate history code.
- **Partial-Failure Semantics:** If `Apply` succeeds on Slot A and fails on Slot B (e.g., Slot B's target app is elevated or violates the work-area floor), Slot A remains `Active` with its validated reservation while Slot B reports its specific failure status (`Blocked (Elevated)` / `Blocked (Work Area Floor)`). The command returns a structured per-slot result rather than rolling back healthy docks or leaving phantom reservations.
- **Isolated Partial Saves (Zero Unrelated Draft Leakage):**
  - Learned geometry (interactive edge resize of a live dock), dock hotkey bindings, and tray enable/disable toggles MUST persist through `Inner::persist_patched_saved()` (the exact same pattern as `save_custom_apps_only` and `save_hotkey_bindings_only` in `src/api/state/mod.rs`).
  - This patches *only* the specific field in `saved_baseline_config()` on disk while updating the matching field in `Draft`, **never** writing unrelated unsaved draft edits (e.g., half-edited zones or unsaved profile renames) to `ScreenLayout.json`.

### 6.3 Schema v2 → v3 Idempotent Migration & Backup
- `SCHEMA_VERSION` in `src/core/config/schema.rs` bumps from `2` to `3`, adding `#[serde(default)] pub dock: DockConfig` to `AppConfig`.
- `DockConfig`:
  - `enabled: bool` (default `false` — preserves exact no-dock behavior on upgrade)
  - `gap_px: i32` (default `0`, clamped `[0, 32]`)
  - `drag_undock_threshold_px: i32` (default `48`, clamped `[16, 200]`)
  - `slots: Vec<DockSlotConfig>` (default empty; max 8 slots to keep geometry/UI bounded)
- `DockSlotConfig`:
  - `id: String` (stable UUID/slug), `name: String`, `enabled: bool`
  - `side: DockSide` (`Left` | `Right` | `Top` | `Bottom`)
  - `extent: ExtentSpec` (`Px(i32)` | `Percent(f32)`)
  - `topmost: bool` (default `false`), `drag_to_undock: bool` (default `true`), `allow_min_size_expand: bool` (default `true`)
  - `auto_reattach: bool` (default `false`), `auto_attach_on_startup: bool` (default `false`), `auto_launch_on_startup: bool` (default `false`)
  - `target: DockTargetSpec`: `exe_path: String`, `args: Vec<String>`, `working_dir: Option<String>`, `title_contains: Option<String>`, `class_name: Option<String>`
- **Idempotent Migration (`src/core/config/migrate.rs` + `src/core/config/io.rs`):**
  1. Loading a `v2` file migrates it in memory to `v3` (`dock: DockConfig::default()`).
  2. **Backup-Before-Write:** Before the *first* `v3` write to `<path>`, if the existing file on disk is `schema_version < 3` and `<path>.v2.backup` does **not** already exist, copy the original raw `v2` bytes atomically to `<path>.v2.backup` (never overwriting an existing `.v2.backup`).
  3. Running `migrate()` on an already-`v3` config is a pure no-op (idempotent).
  4. Corrupt JSON continues to reuse `io.rs`'s `.json.bad` / `.json.bad.read` preservation.

### 6.4 Deleted Slots, Changed Configs, Disabled Docks & Startup Restoration
- **Deleted Slot:** On `Apply`, any live HWND owned by a deleted `slot_id` is transitioned to `Releasing` (restoring `OriginalWindowState` asynchronously), its `DockReservation` is removed, and tiling re-runs on the expanded `effective_work_area()`.
- **Changed Slot Config:**
  - Edge or extent changed → dispatch coalesced `PendingMove` to new strip; re-validate landed frame before updating reservation.
  - `target` changed while another window is attached → release old HWND cleanly first, then attempt attach for new target.
- **Disabled Dock (Global or Per-Slot):** Releases live docked HWND(s) and reservations cleanly without deleting slot definitions from config.
- **Startup Restoration:** Runs once after `zoneflow-worker` initializes `raw_work_area()` if `dock.enabled == true`. Only slots with `enabled && auto_attach_on_startup` are evaluated; if no live window matches and `auto_launch_on_startup == true`, launches via `src/platform/launcher.rs` and arms a bounded startup match window (10 s) for `EVENT_OBJECT_SHOW`. Never blocks GUI startup.

---

## 7. Generic Window Selection, Identity & GUI Architecture

### 7.1 Deterministic Window Selection & Ambiguity Policy
1. **Two Ways to Bind a Slot:**
   - **Attach Existing Window:** Reuses `PickerState` / live window enumeration to pick a running top-level window; captures its `exe_path_normalized`, `class_name`, and optional title discriminator into `DockTargetSpec` and immediately binds its 5-field `WindowIdentity`.
   - **Launch Application:** Reuses `src/platform/launcher.rs` (`ScriptLaunch` / `spawn_script`) for `.bat`/`.cmd` script launches (Job-object attributed), and existing `CreateProcessW` spawning in `platform/` for direct `.exe` launches with `args` and `working_dir`, then matches the spawned window by normalized executable path + optional `class_name` / `title_contains` discriminators.
2. **Strict No-Auto-Selection on Ambiguity:**
   - When matching live windows against `DockTargetSpec` (on Attach, Auto-Reattach, or Startup):
     - `0` matches → `Status::WaitingForWindow` (or launch if `auto_launch_on_startup` / user clicked Launch).
     - `1` match → proceed to `Pending` attach.
     - `> 1` matches → **NEVER auto-select** by Z-order, PID, or recency. Transition slot to `Status::Ambiguous { candidates: Vec<WindowCandidate> }` and prompt the user in the Dock GUI to pick the exact window (or refine `title_contains` / `class_name`).
3. **Graceful Handling of Incompatible Windows:**
   - **Elevated (UIPI):** Detected via `OpenProcess` / `SetWindowPos` `ERROR_ACCESS_DENIED` → `Status::Blocked(DockBlockReason::ElevatedWindow)` with clear explanation ("Run ZoneFlow as administrator or choose a non-elevated window").
   - **Hung:** Detected via `is_hung_window(hwnd)` → `Status::Blocked(DockBlockReason::HungWindow)` (or `Quarantined` if hung mid-move).
   - **Unsupported:** Cloaked UWP background windows, child/tool windows (`WS_EX_TOOLWINDOW`), or non-resizable dialogs → filtered from picker and rejected with `Status::Blocked(DockBlockReason::UnsupportedWindow)`.
   - **Min-Size Constrained:** Detected on landed-frame validation → auto-fit if permitted and within floor, else `Status::Blocked(DockBlockReason::MinSizeExceedsFloor { min_px, max_allowed_px })`.

### 7.2 Native GPUI Dock Page, Hotkeys & Tray Integration
- **Navigation & View (`src/core/contracts/ui.rs`, `src/gui/shell/mod.rs`, `src/gui/dock/`):**
  - Add `View::Dock` to the existing shell sidebar alongside `Home`, `Editor`, `Hotkeys`, and `Settings`.
  - Built 100% with existing `gpui_kit` components (`Button`, `Switch`, `Input`, `Select`, `Card`, `Badge`, `Collapsible`) and `ActiveTheme` / `CanvasTokens`. Zero `std::fs` or Win32 calls in `src/gui/`.
- **Layout & Progressive Disclosure:**
  - **Header Bar:** Global Dock master toggle, quick summary of active reservations + remaining `effective_work_area()` dimensions, and Apply / Save / Discard controls integrated with existing dirty-state banner (`DirtyIntent` / `DirtyOutcome`).
  - **Basic Controls (Always Visible per Slot):** Slot name, enable switch, 4-edge selector (`Left` / `Right` / `Top` / `Bottom`), size control (`px` or `%` toggle + numeric input), Target App picker ("Pick Open Window" / "Browse Executable"), primary action button (**Attach** / **Detach** / **Launch & Attach**), and a clear **Runtime Status Badge** with plain-language explanation and contextual recovery buttons (**Pick Candidate** when `Ambiguous`, **Retry** / **Force Unmanage** when `Quarantined`, **Release** when `Active`).
  - **Advanced Settings (Collapsible per Slot):** Command-line arguments, working directory, optional `title_contains` and `class_name` discriminators, Always on Top toggle, Drag-to-Undock toggle, Allow Min-Size Auto-Fit toggle, Auto-Reattach toggle, Auto-Attach / Auto-Launch on Startup toggles, and global Dock Gap / Drag-Undock Threshold controls.
- **Hotkeys (`src/core/contracts/hotkeys.rs`, `src/platform/system/mod.rs`):**
  - Extend `Action` enum and `action_for_name` using the existing `"profile_switch:"` prefix pattern:
    - `"dock_toggle_all"` → `Action::DockToggleAll` (toggle global dock enable/disable).
    - `"dock_toggle:<slot_id>"` → `Action::DockToggleSlot(String)` (attach/detach a specific slot).
  - Configurable on the existing Hotkeys page; persisted via `save_hotkey_bindings_only()`.
- **System Tray (`src/platform/system/mod.rs`):**
  - Extend existing tray menu using the `"profile:<name>"` `MenuId` prefix pattern:
    - `"dock_toggle_all"` check item + per-slot `"dock:<slot_id>"` check items showing live attached/detached state.
  - Tray toggles route through `persist_patched_saved()` (never leaking unrelated unsaved draft edits).

---

## 8. Package & Dependency Audit

**Policy:** Zero new dependencies in `[dependencies]` or `[dev-dependencies]`. Every required capability is already covered by `Cargo.toml` at `da400a1`:

| Crate (at `da400a1`) | Role in Stage 1 | Audit Verdict |
|---|---|---|
| `windows = "0.62"` | Win32 windowing (`Win32_UI_WindowsAndMessaging`), WinEvent hooks (`Win32_UI_Accessibility`), DWM frame reads (`Win32_Graphics_Dwm`), GDI/display (`Win32_Graphics_Gdi`), Job objects (`Win32_System_JobObjects`), process creation time (`Win32_System_Threading`). | **Retain** — all required Win32 APIs are already enabled in `Cargo.toml`. |
| `gpui-kit = "=1.0.0"` (optional `gui`) | Native GPUI Dock page, theme tokens, badges, inputs, collapsible sections, picker integration. | **Retain** — avoids UI divergence and keeps binary/compile lean. |
| `serde = "1"` + `serde_json = "1"` | Schema v3 config, idempotent v2→v3 migration, Undo/Redo snapshots, IPC DTOs. | **Retain** — already powers all config & history. |
| `global-hotkey = "0.11"` | `dock_toggle_all` and `dock_toggle:<slot_id>` global shortcuts. | **Retain** — prefix routing extends cleanly with zero new crates. |
| `tray-icon = "0.28"` | Tray menu dock toggles and live status checkmarks. | **Retain** — `MenuId` prefix routing extends cleanly. |
| `tokio = "1.54.1"` (`macros`, `sync` only) | Channel primitives only (no `rt`, no `time`). | **Retain as-is** — do **not** enable `rt` or `time`; `zoneflow-worker` stays a single deterministic OS thread. |
| `tracing` / `tracing-subscriber` / `tracing-log` | Structured diagnostics for transactions, quarantine, overflow recovery, and shutdown budgets. | **Retain** — sufficient for runtime diagnostics and benchmark tracing. |

**Explicitly Rejected Additions:**
- **No async runtime (`tokio::rt` / `async-std`):** Unnecessary for a single deterministic worker thread + Win32 message loop; would add thread pools, latency jitter, and shutdown complexity.
- **No embedded DB (`sqlite` / `sled`):** Config is a small human-readable JSON file with atomic rename and `.v2.backup`; runtime state is strictly ephemeral.
- **No event bus or window-management crate:** `NativeQueue`, `DockOwnershipRegistry`, `PendingMoveQueue`, and `mover.rs` already provide exact Win32 semantics with zero abstraction tax.
- **No Stage 2 / Stage 3 crates (`webview2-com`, etc.):** Deferred strictly to Stage 2 and Stage 3.

---

## 9. Stage 1 Implementation Plan (7 Dependency-Ordered Work Packages)

Each package is independently auditable, leaves `cargo test` and `tests/layer_boundaries.rs` green, and satisfies explicit exit criteria before the next package begins.

### WP-1: Configuration Schema v3 & Idempotent Migration
- **Dependencies:** Stage 0 (`da400a1`).
- **Source Files:** `src/core/config/schema.rs`, `src/core/config/migrate.rs`, `src/core/config/io.rs`, `src/core/config/tests.rs`.
- **Reused Functions:** `migrate()`, `save_config_to()`, `load_config_from()`, existing `.json.bad` corrupt handling.
- **Architectural Invariants:**
  - `SCHEMA_VERSION = 3`; `DockConfig::default().enabled == false`.
  - Pure `core/` types only (zero Win32/GPUI).
  - First `v3` write creates `<path>.v2.backup` from raw `v2` bytes *before* overwriting `<path>`, and never clobbers an existing `.v2.backup`.
  - `migrate()` is strictly idempotent (`migrate(migrate(v2)) == migrate(v2)`).
- **Failure Handling:** Invalid extents/edges/duplicate slot IDs caught by validation with descriptive errors; corrupt JSON preserved as `.json.bad`.
- **Regression Tests:** v2→v3 migration round-trip, idempotency test, `.v2.backup` creation & no-clobber test, default no-dock parity test, validation boundary tests (max 8 slots, extent clamping, empty `exe_path`).
- **Exit Criteria:** All config unit tests pass; existing v2 fixtures load cleanly with docking disabled; `tests/layer_boundaries.rs` green.

### WP-2: Transaction Coordinator, Quarantine & Ownership Recovery
- **Dependencies:** WP-1.
- **Source Files:** `src/core/dock.rs`, `src/api/state/mod.rs`, `src/api/dock.rs` (new focused coordinator module in `api/`), `src/api/worker.rs`.
- **Reused Functions:** `DockOwnershipRegistry`, `PendingMoveQueue` (`enqueue`, `finish_active`, `reconcile_quarantined`, `clear_if_identity_gone`, `clear_for_tx`), `PendingMove::with_expected_state`, `ObservedWindowState`, `Inner::claim_dock_tentative`, `Inner::release_dock_slot`, `Inner::release_dock_hwnd`, `sync_dock_protected`, `capture_window_state`, `restore_window_state_async`, `verify_window_identity`, `is_hung_window`.
- **Architectural Invariants:**
  - Claim-before-mutate and `NativeMutationGuard` acquired on every mutation.
  - Full-state verification (frame + show-state + topmost) required before `Active` or `Released`.
  - Timeout/hung transitions to `Quarantined` (ownership retained, reservation never fabricated).
  - All queue cleanup guarded by `(hwnd, tx_id)`.
  - Zero timer wakeups when `PendingMoveQueue` is empty.
- **Failure Handling:** UIPI `ERROR_ACCESS_DENIED` → `Blocked(ElevatedWindow)`; `is_hung_window` → `Blocked(HungWindow)` or `Quarantined`; identity mismatch → `clear_if_identity_gone` + `Detached`.
- **Regression Tests:** Full state-machine transition matrix tests, rapid attach→resize→detach latest-intent coalescing, stale `tx_id` rejection, timeout-to-quarantine (verifying ownership stays protected), quarantine recovery on identity-gone and on user Retry / Force Unmanage.
- **Exit Criteria:** All coordinator & state-machine tests pass; worker verification tick sleeps indefinitely when queue is empty.

### WP-3: Screen-Edge Multi-Dock Geometry & Reservation Engine
- **Dependencies:** WP-1, WP-2.
- **Source Files:** `src/core/dock.rs`, `src/api/dock.rs`, `src/api/state/mod.rs`, `src/platform/win32/mover.rs`.
- **Reused Functions:** `effective_work_area()`, `validate_dock_reservation()`, `rects_overlap()`, `rect_contained_in()`, `rect_within_tolerance()`, `compute_outer_for_visible()`, `read_visible_frame()`, `Inner::raw_work_area()`, `Inner::effective_work_area()`.
- **Architectural Invariants:**
  - All strip rects computed strictly from `raw_work_area()` (zero incremental shrinking).
  - Horizontal-first corner allocation (`Top`/`Bottom` full width; `Left`/`Right` between them); same-edge docks stack inward by `slot_order` with `gap_px`.
  - `validate_dock_reservation` runs on actual landed DWM frame *before* committing any reservation.
  - `MIN_EFFECTIVE_W (480)` × `MIN_EFFECTIVE_H (320)` floor enforced on attach, resize, and display shrink.
- **Failure Handling:** Floor breach rejects attach (`ExceedsTilingFloor`), clamps interactive resize, or detaches lowest-priority slot on display shrink; app min-size violation either auto-fits within floor or fails cleanly (`MinSizeExceedsFloor`) and restores `OriginalWindowState`.
- **Regression Tests:** 4-edge corner allocation tests, multi-dock same-edge stacking + gap tests, repeated re-layout zero-shrink invariance tests, interactive resize clamping tests, min-size auto-fit vs reject tests, display-shrink cascading detach tests, phantom-reservation prevention tests.
- **Exit Criteria:** 100% pure geometry & reservation tests green; tiling (`apply.rs`) automatically consumes updated `effective_work_area()` with zero duplicate work-area math.

### WP-4: Native Events, Display/DPI Routing & Lifecycle Integration
- **Dependencies:** WP-2, WP-3.
- **Source Files:** `src/platform/native/overlay.rs`, `src/platform/native/hooks.rs`, `src/platform/native/queue.rs`, `src/platform/native/mod.rs`, `src/platform/launcher.rs`, `src/api/worker.rs`, `src/api/dock.rs`.
- **Reused Functions:** `overlay_wndproc`, `NativeQueue` (`dock_protection`, `try_claim_dock_protected`, `try_begin_native_mutation`), existing `hooks.rs` store-only `win_event_proc` + `WIN_EVENT_PENDING` drain (extended with lazy dock-lifecycle hooks), `ScriptLaunch` / `spawn_script` (for `.bat`/`.cmd`), `verify_window_identity(&expected)`.
- **Architectural Invariants:**
  - `WM_DISPLAYCHANGE`, `WM_SETTINGCHANGE` (`SPI_SETWORKAREA` / `"WorkArea"`), and `WM_DPICHANGED` routed via top-level `overlay_wndproc` (never `HWND_MESSAGE`).
  - `LifecycleOverflowResync` sentinel guarantees queue overflow never leaves stale ownership; recovery scans only registered/armed slots.
  - Dock auto-reattach takes precedence over Auto-Snap without blocking unrelated windows.
  - Ambiguous target matches (`> 1` live windows) **never** auto-select; emit `Status::Ambiguous`.
  - Zero permanent new threads; O(1) short-circuit when docking is disabled.
- **Failure Handling:** Missed `DESTROY` caught on next lifecycle/reconcile/apply via `IsWindow` + `verify_window_identity`; same-process HWND reuse rejected via `process_creation_time` + `class_name`; elevated/hung/unsupported windows classified without blocking hooks.
- **Regression Tests:** Queue-overflow sentinel & bounded resync tests, Dock-vs-Auto-Snap precedence tests (matched, unmatched, ambiguous), drag-resize vs drag-to-undock threshold tests, minimize-suspend / unminimize-restore tests, maximize-override detach tests, same-process HWND reuse rejection tests.
- **Exit Criteria:** Hook & queue tests green; zero new threads spawned; `overlay_wndproc` verified to receive display/work-area/DPI changes.

### WP-5: Persistence Isolation, Partial Saves & Bounded Shutdown
- **Dependencies:** WP-1, WP-2, WP-4.
- **Source Files:** `src/api/state/mod.rs`, `src/api/worker.rs`, `src/api/dock.rs`, `src/bin/screenlayout.rs`.
- **Reused Functions:** `Inner::history`, `Inner::save()`, `Inner::revert_draft()`, `Inner::reload_from_disk()`, `Inner::saved_baseline_config()`, `Inner::persist_patched_saved()`, `save_config_to()`, `restore_window_state_async()`, `join_with_timeout()`.
- **Architectural Invariants:**
  - Clear 4-state separation (Draft / Applied / Saved / Live Runtime).
  - Learned resize geometry and hotkey/tray dock toggles use `persist_patched_saved()` and **never** persist unrelated unsaved draft changes.
  - Undo/Redo restores `Draft.dock` seamlessly via existing `Snapshot` history.
  - Shutdown release obeys strict 1,500 ms total budget (250 ms/window cap), skips hung windows with structured warning, and never hangs app exit.
- **Failure Handling:** Partial `Apply` failures report per-slot errors without rolling back healthy docks; disk write errors preserve `Saved` baseline and surface error to UI; unresponsive apps at shutdown logged and skipped cleanly.
- **Regression Tests:** Learned-resize partial-save isolation test (unsaved zone/profile draft untouched on disk), Apply/Save/Discard/Reload/Undo/Redo matrix tests, deleted-slot & disabled-dock cleanup tests, startup auto-attach/auto-launch bounded test, shutdown budget test with simulated hung window.
- **Exit Criteria:** All persistence & shutdown tests pass; zero disk writes during drag/move/verify events (writes occur only on explicit Save or settled resize/toggle).

### WP-6: Native GPUI Dock Page, Hotkeys & Tray Integration
- **Dependencies:** WP-1 through WP-5.
- **Source Files:** `src/core/contracts/ui.rs`, `src/core/contracts/hotkeys.rs`, `src/platform/system/mod.rs`, `src/gui/shell/mod.rs`, `src/gui/dock/mod.rs` (and submodules for slot card / advanced section / candidate picker), `src/gui/hotkeys/mod.rs`.
- **Reused Functions:** `action_for_name()` prefix routing, `System` tray menu builder (`MenuId` prefix routing), `PickerState`, `ActiveTheme` / `CanvasTokens`, `gpui_kit` controls, `DirtyIntent` / `DirtyOutcome`.
- **Architectural Invariants:**
  - Zero `std::fs` and zero Win32 in `src/gui/` (`tests/layer_boundaries.rs`).
  - Every `DockConfig` and `DockSlotConfig` field is configurable in the GUI; basic controls stay clean and advanced settings live in a collapsible section.
  - All runtime statuses (`Attached`, `Detached`, `Pending`, `Quarantined`, `Ambiguous`, `Blocked (*)`) show plain-language explanations and recovery actions.
- **Failure Handling:** Ambiguous window picker lets user select exact candidate or add discriminator; hotkey registration conflicts reuse `HotkeyFailures` banner; tray reflects live runtime status accurately.
- **Regression Tests:** GPUI view render & state-binding tests, hotkey `dock_toggle_all` / `dock_toggle:<slot_id>` parsing & dispatch tests, tray `MenuId` routing tests, layer boundary check (`tests/layer_boundaries.rs`).
- **Exit Criteria:** Full GPUI suite passes (`cargo test --features gui`), all settings verified interactive in UI, zero layer violations.

### WP-7: End-to-End Regression, Real-Win32 & Performance Verification
- **Dependencies:** WP-1 through WP-6.
- **Source Files:** `tests/dock_e2e_win32.rs` (real cross-thread Windows integration tests), `tests/dock_benchmarks.rs` (reproducible performance harness, zero new crates — uses `std::time::Instant` + Win32 `GetProcessMemoryInfo` / `GetProcessTimes`), `docs/plans/zoneflow-dock-feature-plan.md` (sign-off record).
- **Reused Functions:** Public `api` + `platform::win32` + `core::dock` APIs.
- **Architectural Invariants:**
  - Green CI alone is **not** accepted as proof of runtime correctness; all real-Windows tests and benchmarks below must execute and pass on a live Windows desktop session.
- **Exit Criteria:** 100% of Section 10 test matrix and benchmark thresholds measured and passing on Windows, with zero regressions in existing no-dock tests.

---

## 10. Verification Matrix & Reproducible Performance Benchmarks

### 10.1 Required Automated & Real-Windows Test Matrix
1. **Real Cross-Thread Windows Tests:** Spawn a real Win32 test window on a separate thread with its own message pump; attach to each of the 4 edges, verify visible DWM frame + show-state + topmost, resize, drag-to-undock, and restore `OriginalWindowState`.
2. **Unresponsive-Window Tests:** Freeze the test window's message pump (simulating a hung app); verify:
   - `zoneflow-worker` and `zoneflow-native` remain responsive (never block).
   - Transaction transitions to `Quarantined` after 600 ms without releasing ownership or committing a phantom reservation.
   - Shutdown completes within the 1,500 ms budget and logs a structured warning.
   - Unfreezing the test window allows bounded reconciliation / Retry to recover cleanly.
3. **Rapid-Transition Tests:** Fire 50 rapid attach → resize → edge-switch → detach commands on the same HWND in < 100 ms; verify latest-intent coalescing, zero duplicate/overlapping reservations, and clean final state.
4. **Queue-Overflow Tests:** Flood `NativeQueue` beyond `QUEUE_CAP = 256` with synthetic `LocationChange` events interleaved with `DockDestroyed` / `WorkAreaChanged`; verify `LifecycleOverflowResync` triggers, no stale ownership persists, and `Shutdown` is never dropped.
5. **Multi-Dock Geometry Tests:** Simultaneously dock 4+ windows across all 4 edges (including 2 stacked on the same edge); verify zero overlap, horizontal-first corner allocation, exact `effective_work_area()`, tiling inside the remaining area, and cascading clamp/detach on simulated display shrink.
6. **Migration & Partial-Save Tests:** Load real `v2` config → verify `.v2.backup` created before `v3` write → re-run migration (idempotent) → make unsaved draft edit to a zone → resize a live dock → verify disk has updated dock extent while unsaved zone edit is NOT written.
7. **No-Dock Regression Tests:** Run the entire existing ZoneFlow tiling, Auto-Snap, profile-switch, hotkey, and tray test suite with `dock.enabled = false` and confirm 100% parity.

### 10.2 Reproducible Performance Benchmarks & Acceptance Thresholds
Benchmarks run via `cargo test --release --test dock_benchmarks -- --ignored --nocapture` on a live Windows machine (zero external benchmark crates):

| Benchmark | Measurement Method | Acceptance Threshold |
|---|---|---|
| **Worker Responsiveness (Normal)** | Send 1,000 ping/query commands while 2 docks are active + 1 window is being resized. | p50 ≤ 0.5 ms, p99 ≤ 5 ms, max ≤ 15 ms |
| **Worker Responsiveness (Hung Target)** | Send 100 commands to unrelated windows while 1 docked window's thread is frozen. | p99 ≤ 10 ms (zero blocking on hung HWND) |
| **Idle CPU (Dock Disabled)** | Sample `GetProcessTimes` over 60 s idle with `dock.enabled = false`. | ≤ 0.05% CPU delta vs `da400a1` baseline; 0 worker wakeups |
| **Idle CPU (2 Docks Active, Idle)** | Sample `GetProcessTimes` over 60 s idle with 2 settled docks. | ≤ 0.1% CPU; 0 verification timer wakeups |
| **Memory Overhead (RSS / Working Set)** | Sample `GetProcessMemoryInfo` (`WorkingSetSize`) idle with dock disabled vs 4 docks active. | ≤ +2 MiB delta (disabled: ≤ +256 KiB) |
| **Event Coalescing Efficiency** | Inject 2,000 `LocationChange` events for 1 HWND over 100 ms. | ≥ 95% coalesced before worker dispatch; queue never drops `Shutdown` or `LifecycleOverflowResync` |
| **Shutdown Latency (2 Active + 1 Hung)** | Trigger ordered shutdown with 2 responsive docks and 1 frozen dock. | Total dock shutdown ≤ 1,500 ms; responsive docks restored; hung dock logged & skipped |

**Verification Gate Rule:** Green headless CI (`cargo test`, `cargo clippy`, `tests/layer_boundaries.rs`) is necessary but **not sufficient**. Stage 1 cannot be marked complete until all 7 real-Windows test categories and all 7 benchmark thresholds above are executed and recorded on Windows.

---

## 11. Remaining Risks & Windows Platform Limitations

1. **No System-Wide Work-Area Reservation (Intentional):** Because Stage 1 does not register a Windows `SHAppBarMessage` AppBar, native Windows maximize (`Win+Up`) on unmanaged third-party apps maximizes to the OS `raw_work_area()`. *Mitigation:* Per-slot `topmost` option and clear documentation in UI tooltips.
2. **UIPI (Elevated Windows):** A standard-privilege ZoneFlow process cannot move, resize, or query full process paths of elevated (Administrator) windows due to Windows User Interface Privilege Isolation. *Mitigation:* Explicit `Blocked (Elevated)` status with actionable guidance.
3. **Hung or Unresponsive Applications:** Win32 cannot force a frozen application to repaint or process `SWP_ASYNCWINDOWPOS` / `WPF_ASYNCWINDOWPLACEMENT`. *Mitigation:* Quarantine with retained ownership, bounded shutdown (1,500 ms cap), and honest logging/UI status — never falsely claiming restoration.
4. **App-Enforced Minimum Sizes & Custom Chrome:** Electron/Chromium, UWP, and custom-drawn windows may enforce minimum dimensions via `WM_GETMINMAXINFO` or asynchronously override their own placement after `SetWindowPos`. *Mitigation:* Post-landed DWM frame validation (`read_visible_frame` + `validate_dock_reservation`), optional min-size auto-fit within the tiling floor, and `Blocked (Min Size)` fallback.
5. **Single-Monitor Scope:** Stage 1 operates on the primary monitor's `SPI_GETWORKAREA`, matching ZoneFlow's current single-monitor architecture. Multi-monitor docking is explicitly deferred until ZoneFlow adopts multi-monitor work areas globally.
6. **Virtual Desktops / Cloaked Windows:** Windows on inactive virtual desktops are DWM-cloaked; Stage 1 filters cloaked windows from live selection and treats newly cloaked docked windows similarly to minimized/hidden windows rather than issuing off-desktop moves.

---

## 12. Summary of Changes From Previous Plan

| Area | Previous Plan (Pre-Stage 0) | Revised Plan (`da400a1` Authoritative Baseline) |
|---|---|---|
| **Timeout & Ownership** | Permitted releasing ownership after move timeout. | **Removed & prohibited.** Timeout transitions to `Quarantined` with ownership retained and no phantom reservation; reuses Stage 0 `PendingMoveQueue` + `tx_id`-guarded cleanup. |
| **Move Verification** | Checked window rect only. | Reuses Stage 0 `ObservedWindowState` full-state verification (DWM visible frame + show-state + topmost). |
| **Display / DPI / Taskbar Events** | Assumed hidden message window received `WM_DISPLAYCHANGE` / `WM_SETTINGCHANGE`. | **Corrected against Microsoft Learn & codebase:** `hidden` is `HWND_MESSAGE` (receives no broadcasts); routed through top-level `overlay_wndproc` (`src/platform/native/overlay.rs`). |
| **Geometry & Multi-Dock** | Underspecified corner order, min-size handling, and AppBar distinction. | Added deterministic horizontal-first corner allocation, same-edge inward stacking, raw-work-area recalculation (no progressive shrinking), `OutsideReservedStrip` post-landed validation, and explicit Internal vs. `SHAppBarMessage` distinction. |
| **Native Queue Overflow** | Unbounded drop risk for lifecycle events. | Added `LifecycleOverflowResync` non-droppable sentinel + bounded registered-slot reconciliation (zero full-desktop scans). |
| **Config & Persistence** | Did not isolate learned geometry/hotkeys from unsaved drafts or specify `.v2.backup` ordering. | Defined 4-state model (Draft/Applied/Saved/Live), backup-before-write idempotent v2→v3 migration, and `persist_patched_saved()` isolation. |
| **Window Selection** | Ambiguous multi-window matching behavior unspecified. | Strictly forbids auto-selecting ambiguous windows (`Status::Ambiguous` + GUI candidate picker); adds explicit UIPI/hung/unsupported/min-size diagnostics. |
| **Verification & Benchmarks** | Relied primarily on unit tests / CI. | Added 7 dependency-ordered work packages, real cross-thread & hung-window Windows tests, and 7 reproducible performance benchmarks with hard thresholds. |
| **Stage 2 / Stage 3 Scope** | Mixed forward scaffolding hints into Stage 1. | Strictly isolated: Stage 2 (app-to-app) and Stage 3 (WebView2) excluded with zero premature infrastructure. |
