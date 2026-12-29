# ZoneFlow — Generic Dock Feature Plan (Revised, PLAN MODE ONLY)

- **Status:** PLAN MODE ONLY — architecture, data model, stage plan, and verification specification (no implementation, commit, or push yet).
- **Baseline:** `main` at `09a5ca6` (4-layer modular restructure complete, canonical import paths, `cargo test` 549 passed, `cargo clippy --all-targets -- -D warnings` 0 warnings).
- **Scope:** Single-monitor Windows 11 desktop (`SPI_GETWORKAREA`). No multi-monitor or virtual-desktop logic.
- **Core Goals:** Lean, generic, app-agnostic, feature-rich, optimized, durable, 100% GUI-configurable, zero duplicate infrastructure, and **zero new dependencies** (including `dev-dependencies`) in Stages 0–2.
- **Compatibility Scope:** Designed for standard top-level Win32, Chromium/Electron, and UWP/WinUI desktop windows that accept cross-process `SetWindowPos` / `SetWindowPlacement`. Explicit Windows OS limits apply: UIPI blocks non-elevated ZoneFlow from controlling elevated windows, apps with fixed/minimum size constraints clamp cleanly (`ClampedByApp`), and exclusive-fullscreen or custom-shell windows may ignore external placement.

---

## 1. Architectural Decisions & Codebase Integration

### 1.1 Preserve the Strict 4-Layer Architecture
Integrates strictly within ZoneFlow's enforced 4-layer hierarchy (`core/` ← `platform/` ← `api/` ← `gui/`, guarded by `tests/layer_boundaries.rs`: 0 forbidden imports, 0 `unsafe` outside `src/platform/`, 0 `std::fs` in `src/gui/`):

| Layer | New / Extended Modules | Responsibility |
|---|---|---|
| **Layer 1: `src/core/`** (pure, 0 `unsafe`) | `core/contracts/dock.rs` (new)<br>`core/dock.rs` (new)<br>`core/config/dock.rs` + `migrate.rs` + `validate.rs`<br>`core/contracts/hotkeys.rs` | Pure DTOs, ownership & transaction state machines (`DockTransactionPhase`, `PendingMove`, `WindowOwner`); `effective_work_area()` + floor clamping; non-shrinking make-room math; self-move loop guard; window-selection & ambiguity rules; persisted `DockConfig` (schema v3) & migration; `"dock_toggle:"` hotkey prefix routing (reusing `"profile_switch:"`). |
| **Layer 2: `src/platform/`** (sole `unsafe` layer) | `platform/win32/mover.rs`<br>`platform/win32/apply.rs`<br>`platform/win32/matching.rs`<br>`platform/native/hooks.rs`<br>`platform/native/queue.rs`<br>`platform/native/mod.rs` | Async Win32 positioning (`SWP_ASYNCWINDOWPOS`, `SetWindowPlacement(WPF_ASYNCWINDOWPLACEMENT)`, `ShowWindowAsync`, `IsHungAppWindow`); DWM visible-frame read-back; `WindowIdentity` (`hwnd`, `pid`, `process_creation_time`, `exe_path`, `class_name`); refactor `apply.rs` to accept explicit `(area, excluded_hwnds)`; extend `zoneflow-native` `hooks.rs` with split geometry/lifecycle queues + `WM_DISPLAYCHANGE`/`WM_SETTINGCHANGE`/`WM_DPICHANGED` forwarding; extend `NativeQueue` with replaceable `SetDockState`. |
| **Layer 3: `src/api/`** (authoritative worker) | `api/state/mod.rs` + `api/state/dock.rs` (new)<br>`api/commands/dock.rs` (new)<br>`api/commands/{auto_snap,profiles,actions,mod}.rs` | Single authoritative `Inner::effective_work_area()` and `Inner::dock_protected_hwnds()`; `DockOwnershipRegistry`; transactional attach/detach/rollback coordinator; bounded state reconciliation; integration with `Inner`'s existing `history`/`hindex` Undo/Redo and partial-save persistence; ordered shutdown restore. |
| **Layer 4: `src/gui/`** (GPUI, 0 `std::fs`) | `gui/dock/` (new)<br>`gui/shell/`, `gui/settings/`, tray menu | 100% GUI-configurable Dock page (Installed/Running/Browse `.exe` picker, edge/target anchor, side/size controls, ambiguity resolver, live status badges, presets incl. optional GMcp WebView preset, collapsible Advanced panel), reusing existing `GroupBox`, inputs, toggles, badges, and theme tokens. |
| **Optional Companion (Stage 3)** | `companion/` (isolated Cargo crate → `zoneflow-web.exe`) | Generic WebView2 desktop host for any URL, with **GMcp (`http://127.0.0.1:8788`)** as a one-click optional preset. Plugs into the exact same generic Dock engine. |

---

### 1.2 One Authoritative Effective Work Area
All **15 production `work_area()` call sites** on `main` (`09a5ca6`) route through one pure function `core::dock::effective_work_area(raw: Rect, reservations: &[DockReservation]) -> Rect` and one authoritative accessor `Inner::effective_work_area(&self) -> Rect`:

- **Minimum Safe Floor:** Cumulative reservations are clamped so the remaining tiling area never falls below `MIN_EFFECTIVE_W = 480` px and `MIN_EFFECTIVE_H = 320` px. Reservations are only active for slots in `DockTransactionPhase::Active` (never tentative/failed/minimized slots).
- **Call-Site Unification Matrix:**
  - `src/platform/win32/apply.rs` (`535, 594, 693, 743, 791` + `apply`): Accept `area: Rect` explicitly from `api/commands/`; **zero direct `work_area()` calls remain in `apply.rs`**.
  - `src/api/state/mod.rs` (`564, 608`), `src/api/commands/auto_snap.rs` (`139`), `profiles.rs` (`43, 406`), `actions.rs` (`111`), `mod.rs` (`129, 141`): Call `inner.effective_work_area()`.
  - `src/platform/native/mod.rs` (`604`): Full-screen click-through overlay creation keeps `raw_work_area` (covers the full primary monitor while painted zone rects come from `SetZones`).
  - `src/platform/native/mod.rs` (`678`): Startup `initial_zones` uses `effective_work_area` and is immediately refreshed by worker `SetZones`.
- **Dynamic OS Work-Area Changes:** `WM_DISPLAYCHANGE`, `WM_SETTINGCHANGE` (`SPI_SETWORKAREA` — taskbar move, resize, or auto-hide toggle), and `WM_DPICHANGED` on `zoneflow-native` emit a coalesced `CommandPayload::DockReconcile` so the worker recomputes `raw_work_area` → `effective_work_area()`, re-places active docks, refreshes `SetZones`, and optionally retiles.

---

### 1.3 Exclusive Window Ownership (Protecting Both Docked Windows AND Make-Room Targets)
Every live `HWND` is tracked in `DockOwnershipRegistry` (`src/api/state/dock.rs`) under one exclusive owner:
```rust
pub enum WindowOwner {
    Unmanaged,
    Tiled,
    Docked { slot_id: String, tentative: bool },
    ManagedTarget { slot_id: String, tentative: bool },
}
```
`Inner::dock_protected_hwnds(&self) -> HashSet<isize>` returns the union of **all `Docked` AND all `ManagedTarget` HWNDs** (both `tentative` and committed).

| Subsystem / Operation | Behavior for `Docked` & `ManagedTarget` Windows |
|---|---|
| `apply` / `retile` (`platform/win32/apply.rs`) | Skipped via `excluded_hwnds: &HashSet<isize>`. Neither docked windows nor Make-Room targets are overwritten by profile apply or retile. |
| `auto_snap_window` & `AutoSnapFacts` (`hooks.rs` / `auto_snap.rs`) | `AutoSnapFacts.in_dock_protected = true` → excluded. On `EVENT_OBJECT_SHOW`, Dock auto-reattach runs *before* Auto-Snap. |
| Snap Assist (`assist_candidates` & `assist_zone_occupied`) | Excluded from Snap Assist candidates and zone occupancy checks. |
| `cycle_zone`, `cycle_zone_axis`, `cycle_window_in_zone`, `restore_active` (`Win+Down`) | No-op when foreground window is `Docked` or `ManagedTarget`; omitted from zone stack cycling. |
| Drag-Snap (`MoveWindow` / `MoveWindowUnion`) | **Explicit handoff:** Dragging a `Docked` window into a tiling zone initiates transactional detach first (releasing ownership & reservation) before tiling claims it. Dragging a `ManagedTarget` into a tiling zone releases its Make-Room management (detaching/restoring the dock or re-anchoring after the drop) before tiling claims it. |
| **Cross-slot conflict** | A second dock slot cannot claim any `HWND` already owned as `Docked` or `ManagedTarget` by another slot (`DockStatus::OwnershipConflict { owner_slot_id }`). |
| **Handoff: `Tiled` → `Docked` / `ManagedTarget`** | Before moving the window, peek `inner.unsnap_cache`. If present, adopt that pre-snap outer rect into `OriginalWindowState` and remove the `HWND` from `unsnap_cache` so restoration returns the window to its true pre-ZoneFlow state. |

---

### 1.4 Genuinely Non-Blocking Win32 Positioning, Restoration & Split Event Coalescing

#### A. Why Removing `sleep` Is Not Enough
Synchronous cross-process `SetWindowPos`, `ShowWindow`, and `GetWindowTextW` send messages directly to the target thread's message queue and **block the caller** if the target app is hung, busy, or inside a modal dialog.

#### B. Asynchronous Win32 Primitives (`src/platform/win32/mover.rs`)
1. **Hung-window pre-check:** Call `IsHungAppWindow(hwnd)` before every mutation. If hung, abort the step without calling placement APIs and surface `DockStatus::TargetUnresponsive`.
2. **Async positioning (`place_window_once`):** Always include **`SWP_ASYNCWINDOWPOS`** (`SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE | ...`) so cross-thread `SetWindowPos` posts the request to the target thread's message queue when the calling and target threads do not share an attached input queue (returning without waiting for the target window procedure, though it is not universally non-blocking when input queues are attached).
3. **Async restoration & show-state changes (`restore_window_state`, `set_window_show_state_async`):**
   - Use **`SetWindowPlacement` with `WPF_ASYNCWINDOWPLACEMENT`** (already imported in `mover.rs`) to restore `rcNormalPosition` and `showCmd`.
   - Use **`ShowWindowAsync`** (never synchronous `ShowWindow`) for minimize, unmaximize, and restore transitions.
4. **Non-blocking read probes & standard caption reads:** `DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS)`, `GetWindowRect`, `GetWindowPlacement`, `GetWindowThreadProcessId`, `GetProcessTimes`, `IsWindow`, `IsIconic`, `IsZoomed` do not send blocking messages to the target window procedure. For standard cross-process window captions during explicit discovery/reattach, reuse existing `GetWindowTextW` (which reads the caption directly from the window's internal buffer cross-process without sending `WM_GETTEXT`) — strictly **off the hot worker path** (never called during per-tick geometry/follow events).
5. **Non-blocking verification (`PendingMove`):** Reuses `invisible_borders`, `compensate_rect`, and `mover_delta`. After an async placement, schedules a 30 ms verify tick (only while `pending_moves` is non-empty):
   - Two consecutive `DWMWA_EXTENDED_FRAME_BOUNDS` reads within `±1 px` → **Verified**.
   - Off by `> 1 px` with `attempt < max_attempts` (default 3) and within the `600 ms` wall-clock deadline → apply `mover_delta`, issue one corrective `SWP_ASYNCWINDOWPOS`.
   - Still off after `max_attempts` → stop cleanly, record actual landed rect, set `DockStatus::ClampedByApp`.

#### C. Split Event Queues & Bounded Reconciliation (`src/platform/native/hooks.rs` & `queue.rs`)
Reuse the single `zoneflow-native` thread, `WIN_EVENT_GUARD`, and store-only `win_event_proc` (no Win32 calls, no locks) with **two separate bounded buffers** so `LOCATIONCHANGE` storms can **never** evict lifecycle transitions:
1. **Geometry lane (`WIN_EVENT_GEOMETRY_PENDING`, cap 512) with early filtering:** `EVENT_OBJECT_LOCATIONCHANGE` only. Filter irrelevant geometry events **before buffering** inside `win_event_proc` against a thread-local `DOCK_TRACKED_HWNDS` set on `zoneflow-native` (store-only O(1) lookup, zero locks, zero Win32 calls) so untracked desktop windows never enter the buffer. On overflow, drop oldest geometry entries and set `geometry_overflowed = true`. On drain, collapse bursts to **latest-only per HWND** before forwarding.
2. **Lifecycle lane (`WIN_EVENT_LIFECYCLE_PENDING`, cap 512):** Must-not-drop transitions: `EVENT_OBJECT_SHOW`, `EVENT_OBJECT_DESTROY`, `EVENT_SYSTEM_MOVESIZESTART`, `EVENT_SYSTEM_MOVESIZEEND`, `EVENT_SYSTEM_MINIMIZESTART`, `EVENT_SYSTEM_MINIMIZEEND`, plus native window messages `WM_DISPLAYCHANGE`, `WM_SETTINGCHANGE` (`SPI_SETWORKAREA`), and `WM_DPICHANGED`. Never evicted by geometry storms.
3. **Overflow fallback → Bounded State Reconciliation (`CommandPayload::DockReconcile`):**
   - Triggered if the lifecycle lane ever overflows, on OS display/taskbar/DPI change, or on a low-frequency 2 s safety check **only** while ≥1 dock slot is active/minimized.
   - Performs a bounded `O(active_slots)` inspection (`IsWindow`, `WindowIdentity`, `IsIconic`, `IsZoomed`, `IsHungAppWindow`, `DWMWA_EXTENDED_FRAME_BOUNDS`) to repair any missed minimize, restore, maximize, close, or work-area drift without scanning unrelated desktop windows.
4. **`NativeQueue` reuse:** One replaceable `NativeMessage::SetDockState { tracked_hwnds, protected_hwnds, hook_needed, active_verify }` keyed on `(kind, None)` (latest wins). When 0 slots are active or watching, `dock_hook` is unhooked and `active_verify` is off (negligible idle overhead — only ZoneFlow's existing 100 ms native safety timer remains).

---

### 1.5 Transactional Attach / Detach, Partial-Failure Rollback & Rapid-Transition Safety

Every attach/detach operation executes as a tracked transaction with a monotonically increasing `tx_id: u64`:

```rust
pub enum DockTransactionPhase {
    Detached,
    Attaching { tx_id: u64, deadline: Instant },
    Active,
    Detaching { tx_id: u64, deadline: Instant },
    Minimized,
    WaitingForApp,
    WaitingForTarget,
}
```

#### Transactional Attach (`Detached` → `Attaching { tx_id }` → `Active` | Rollback)
1. **Preflight (read-only, zero mutations):** Validate slot config, resolve unambiguous `WindowIdentity` for dock (and target if Stage 2), verify `!elevation_blocks`, `!IsHungAppWindow`, exclusive ownership available, and `effective_work_area()` floor satisfied.
2. **Capture immutable snapshots:** Record `dock_original: OriginalWindowState` (and `target_original` + `target_baseline_rect` if `make_room = true`).
3. **Tentative ownership claim (reservation NOT yet active):** Insert `tentative: true` entries in `DockOwnershipRegistry` so tiling/auto-snap cannot touch either window mid-transaction.
4. **Async placement:** Issue `SWP_ASYNCWINDOWPOS` / `ShowWindowAsync` for target (if `make_room`) and dock, attaching `PendingMove { tx_id, ... }`.
5. **Commit on verification:** Only once both placements verify (or target verifies and dock lands cleanly as `ClampedByApp` under policy):
   - Flip `tentative` → `false` in `DockOwnershipRegistry`,
   - Activate `effective_work_area()` reservation (if `reserve_space = true`),
   - Transition phase → `Active`, push `SetZones` + `SetDockState`, and retile if `auto_retile_on_dock_change = true`.
6. **Partial-Failure Rollback:** If *either* window dies (`!IsWindow`), becomes hung (`IsHungAppWindow`), fails placement/verification before `deadline` (`600 ms`), or is rejected by UIPI:
   - Never activate (or immediately clear) any work-area reservation,
   - Immediately issue async restoration for whichever window was already moved back to its captured `OriginalWindowState` (`SetWindowPlacement(WPF_ASYNCWINDOWPLACEMENT)` + `ShowWindowAsync` + topmost restore),
   - Release tentative `DockOwnershipRegistry` entries **only** for windows whose full observed post-restoration state (visible frame, show state, and topmost) settles for that `tx_id` or whose original `WindowIdentity` is confirmed gone (`!IsWindow` or PID/creation-time mismatch). If rollback/verification times out or the target is unresponsive (`IsHungAppWindow`) while its original `WindowIdentity` still exists, fail closed into degraded quarantine and **retain `DockOwnershipRegistry` recovery ownership** until observed state reconciles for that `tx_id` or the window identity ceases to exist (preventing tiling/Auto-Snap from racing a still-queued OS move),
   - Transition cleanly to the exact failure status (`TargetUnresponsive`, `BlockedElevated`, `AttachFailed`) and log the failure.

#### Transactional Detach (`Active` → `Detaching { tx_id }` → `Detached`)
1. Immediately release the `effective_work_area()` reservation and push updated `SetZones` + `SetDockState` so tiling reclaims space without waiting on a slow app.
2. Issue async restoration (`SetWindowPlacement(WPF_ASYNCWINDOWPLACEMENT)` + `ShowWindowAsync` + restore original topmost flag only if ZoneFlow added it) for both the docked window and any `ManagedTarget`.
3. Verify full observed restoration (visible frame, show state, and topmost) within a bounded `600 ms` deadline (or finish immediately only if the original `WindowIdentity` is confirmed gone via `!IsWindow` or PID/creation-time mismatch), then release `DockOwnershipRegistry` entries and transition to `Detached` (or `WaitingForApp`/`WaitingForTarget` on close). If the `600 ms` deadline expires or the target is unresponsive (`IsHungAppWindow`) while its original `WindowIdentity` still exists, keep the work-area reservation released, enter degraded quarantine, and **retain `DockOwnershipRegistry` recovery ownership** until observed post-restoration state reconciles for that `tx_id` or the original window identity ceases to exist.

#### Rapid Attach / Detach Transitions & Asynchronous Operation Ordering
- **Serialization of conflicting async operations:** `tx_id` invalidates stale verification events, but it **cannot cancel** Win32 `SWP_ASYNCWINDOWPOS` / `ShowWindowAsync` / `SetWindowPlacement(WPF_ASYNCWINDOWPLACEMENT)` requests already queued in a target thread's message queue. Therefore, conflicting per-HWND operations are serialized (at most one active mutation phase per HWND; a pending detach/rollback waits for quiescence or issues ordered restoration after the prior async step settles) and **full observed restoration** (visible frame, show state, and topmost) is verified—or original `WindowIdentity` loss is confirmed—before releasing `DockOwnershipRegistry` ownership; on timeout or unresponsive target (`IsHungAppWindow`), the HWND fails closed into degraded quarantine with ownership retained until reconciliation or identity loss.
- Every `PendingMove` and `DockVerifyTick` carries `tx_id`; stale ticks from superseded `tx_id`s are discarded immediately.
- Calling **Detach** while `Attaching` cancels the in-flight attach and queues ordered rollback to the captured `OriginalWindowState` before releasing ownership.
- Calling **Attach** while `Detaching` waits/serializes cleanly and preserves the already-captured `OriginalWindowState` (never overwriting original bounds with mid-detach coordinates).

---

### 1.6 Strong Live Window Identity & Ambiguity-Free Automatic Reattachment

#### A. Live Window Identity (`WindowIdentity`)
```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowIdentity {
    pub hwnd: isize,
    pub pid: u32,
    pub process_creation_time: u64, // GetProcessTimes(creation_time) — defeats PID reuse
    pub exe_path_normalized: String,
    pub class_name: String,
}
```
Every operation against an attached dock or target verifies all 5 fields (fast Win32 checks). Any mismatch immediately treats the previous window as closed and triggers detach/reconcile—preventing cross-process recycled `HWND`s or reused `PID`s from being moved. **Known OS limitation:** same-process `HWND` reuse (where one long-lived process destroys a window and immediately creates another with the same class name and recycled handle value) remains theoretically possible on Windows; therefore `WindowIdentity` is treated as **defensive validation**, not an absolute guarantee.

#### B. Deterministic Selection & Zero Ambiguous Auto-Reattach
Reuses `platform/win32/matching.rs` normalized full exe paths + hard exclusions (`own_pid`, `elevation_blocks`, `WS_CHILD`, `WS_EX_TOOLWINDOW`, `DWMWA_CLOAKED`, visible `GW_OWNER`, shell classes, `< min_window_px`, already-owned HWNDs):
- **Optional per-slot discriminators (GUI-configurable):** `title_contains: Option<String>`, `class_name: Option<String>`, and `web_profile_id: Option<String>`.
- **Automatic reattachment (`auto_reattach = true`):**
  - If **exactly 1** eligible candidate matches → attach automatically.
  - If **`> 1`** eligible candidates match → **never guess**. Transition to `DockStatus::AmbiguousWindow { candidate_count }` and prompt the user in the Dock GUI to either click **Pick Running Window** or add a title/profile discriminator.
- **Multiple `zoneflow-web.exe` profiles sharing one executable:**
  - Every `zoneflow-web.exe` instance launched via a ZoneFlow Web/GMcp preset receives `--profile <profile_id>` and a deterministic, unique title marker (e.g., `GMcp [profile:gmcp]`).
  - The Dock slot automatically stores `web_profile_id` and matches on `exe_path == zoneflow-web.exe` **and** that unique profile marker, guaranteeing multiple `zoneflow-web.exe` instances (e.g., GMcp + Docs + Dashboard) never collide or steal each other's slot.

---

### 1.7 Preventing Resize Loops & Progressive Shrinking
- **Resize-loop prevention (three-layer guard):**
  1. Per-HWND 150 ms self-move suppression window + `±2 px` expected-rect check for `EVENT_OBJECT_LOCATIONCHANGE`.
  2. `in_user_movesize` (`MOVESIZESTART` → `MOVESIZEEND`) suspends snap-back mid-drag; on `MOVESIZEEND`, inner-edge drags learn the new size (if `learn_size_on_drag = true`) and titlebar drag-aways cleanly undock.
  3. Bounded `PendingMove` retries (`max_attempts = 3`, `600 ms` deadline) transitioning to `ClampedByApp` on min-size refusal, preventing oscillation in practice across standard desktop apps.
- **Progressive-shrinking prevention (App-to-App `make_room`):**
  - Capture `target_original: OriginalWindowState` (`rcNormalPosition`, `showCmd`, `was_zoomed`, `was_topmost`) **once** on initial attach; never overwrite during programmatic moves.
  - Derive `target_baseline_rect` (`effective_work_area` if `was_zoomed`, else original visible rect). Every make-room calculation computes `(new_target, dock_rect)` purely from `target_baseline_rect`—never subtracting from an already-shrunk rect.
  - Only an explicit user `MOVESIZEEND` on the target updates `target_baseline_rect` to the new intended union (`target_new ∪ dock`).
  - If the user maximizes a managed target (`IsZoomed` detected on `LOCATIONCHANGE`/reconcile), unmaximize into `effective_work_area - dock_strip` (preserving `was_zoomed = true` in `target_original`) or pause `make_room` per slot policy, and always restore `SW_MAXIMIZE` on detach/exit.

---

### 1.8 Persisted Config vs. Runtime State & Apply / Save / Undo / Redo Semantics

#### A. Strict Separation
- **Persisted (`ScreenLayout.json`, schema v3 — `src/core/config/dock.rs`):** `DockConfig { enabled, auto_retile_on_dock_change, restore_on_exit, slots: Vec<DockSlot> }`. Each `DockSlot` holds user preferences only (`id`, `name`, `enabled`, `app` incl. `exe_path`, `launch_args`, `working_dir`, `title_contains`, `class_name`, `web_profile_id`, `launch_mode`, `anchor`, `side`, `size_value`, `size_unit`, `min_size_px`, `max_size_px`, `gap_px`, `reserve_space`, `always_on_top`, `learn_size_on_drag`, `remember_floating_rect`, `saved_floating_rect`, `make_room`, `hide_with_target`, `auto_reattach`, `hotkey`). **Zero HWNDs, PIDs, `WindowIdentity`s, or transient statuses are ever serialized.**
- **Ephemeral Runtime (`src/api/state/dock.rs` — memory only):** `DockRuntimeState` (`ownership: DockOwnershipRegistry`, per-slot `phase: DockTransactionPhase`, `status: DockStatus`, `dock_identity: Option<WindowIdentity>`, `dock_original: Option<OriginalWindowState>`, `target_identity: Option<WindowIdentity>`, `target_original: Option<OriginalWindowState>`, `target_baseline_rect: Option<Rect>`, `pending_moves: HashMap<isize, PendingMove>`, `self_move_suppress`, `in_user_movesize`, `next_tx_id: u64`). Projected read-only via `StateSnapshot.dock_runtime`.

#### B. Apply / Save / Undo / Redo & Rollback Semantics (Reusing `Inner`)
Integrates directly with `Inner`'s existing `draft`, `history: Vec<AppConfig>`, `hindex`, `last_saved_json`, `save()`, and partial-save helpers (`src/api/state/mod.rs`):
- **Draft edits & Undo/Redo:** Every GUI edit to `draft.dock` pushes a snapshot onto the existing `inner.history` / `hindex` stack—giving full **Undo / Redo** with zero duplicate history infrastructure.
- **Apply vs. Save:**
  - Editing a slot updates `draft.dock` (sets `dirty = true`).
  - **Apply / Dock Toggle** reconciles `DockRuntimeState` against the current `draft.dock` (transactionally detaching disabled/removed slots and attaching/updating active slots).
  - **Save** runs existing atomic `inner.save()` (`.json.tmp` → rename; one-time `.v2.backup` on first v2→v3 save).
- **Partial Saves (never clobbering unrelated unsaved drafts):**
  - Dock toggle hotkeys (`"dock_toggle:<id>"`) use existing `save_hotkey_bindings_only()`.
  - Live drag-edge learned size and `saved_floating_rect` updates use a targeted `save_dock_geometry_only()` (mirroring `save_custom_apps_only()`): patches only those geometry fields in `saved_baseline_config()` so dragging a docked edge never silently saves unrelated unsaved profile/zone edits.
- **Discard / Reload / Undo Rollback:** Reloading `ScreenLayout.json` or executing Undo/Redo reconciles `DockRuntimeState` back to the resulting `draft.dock`—transactionally detaching & restoring any window whose slot was undone or removed, and re-applying restored slot settings so runtime state never drifts from config.

---

## 2. Companion App & Dependency Justification

- **Stages 0, 1, 2: Zero new crates (including `dev-dependencies`).**
  - `Cargo.toml` already depends on `windows = "0.62"` with `Win32_UI_Accessibility`, `Win32_UI_WindowsAndMessaging`, `Win32_Graphics_Dwm`, `Win32_System_Threading`, and `Win32_UI_Shell`.
  - No `criterion` crate: performance benchmarks run as `#[ignore]`d `std::time::Instant` tests inside the existing `cargo test` harness (`cargo test --release -- --ignored --nocapture`).
- **Stage 3 (`companion/` → `zoneflow-web.exe`): `windows-webview = "0.101"` (isolated crate, subject to Stage 3a compile & runtime compatibility test).**
  - **Generic design:** Hosts *any* URL (`--url`, `--title`, `--profile`, `--width`, `--height`, `--devtools`) with isolated per-profile WebView2 user-data folders, offline/unreachable retry UI, and WebView2 runtime check. **GMcp (`http://127.0.0.1:8788`)** is a one-click optional preset in ZoneFlow's Dock GUI.
  - **Verified `windows-webview` `0.101` APIs (`microsoft/windows-rs`):** `WebViewWindow::new(title).size(w, h).run(|host| ...)` initializes COM STA, creates window + WebView2, and runs the message loop; `WebViewHost::builder` supports caller-owned `HWND`s; supports profiles, settings, virtual hosts, request interception + deferred responses, cookies, downloads, permissions, JS ↔ Rust messaging, and CDP (`call_dev_tools_protocol_method`, `on_dev_tools_protocol_event`). Mandatory safety rules: COM STA only, `host.retain(...)` for window-lifetime `EventRegistration`s, drop all WebView/host/event objects before COM teardown, treat JS messages as untrusted input.
  - **`windows-window` policy (adopt ONLY if necessary):** Stage 3a uses `windows-webview` alone (`WebViewWindow`) because ZoneFlow's generic Dock engine already owns bounds, docking, topmost, and saved floating geometry. Adopt `windows-window = "0.101"` + `WebViewHost::builder(hwnd)` in Stage 3b **only if** Stage 3a proves a hard need for custom `HWND` loop control (`WM_CLOSE` hide-to-tray interception, `WM_COPYDATA` single-instance URL handoff, or custom window class/chrome).

---

## 3. Implementation Stages

### Stage 0 — Authoritative Work Area, Ownership Registry & Async Mover Foundation (0 new deps)
- Add `src/core/dock.rs` (`effective_work_area()` + `480×320` floor, `PendingMove`, `DockTransactionPhase`, `WindowOwner`).
- Unify all 15 production `work_area()` call sites behind `Inner::effective_work_area()`.
- Thread `excluded_hwnds: &HashSet<isize>` (`dock_protected_hwnds`) through `platform/win32/apply.rs` and `api/commands/auto_snap.rs`.
- Add async Win32 primitives (`IsHungAppWindow`, `SWP_ASYNCWINDOWPOS`, `SetWindowPlacement(WPF_ASYNCWINDOWPLACEMENT)`, `ShowWindowAsync`, `WindowIdentity` with `GetProcessTimes`, reusing `GetWindowTextW`) to `platform/win32/{mover,matching}.rs`.
- **Exit Gate:** All 549 existing tests + `tests/layer_boundaries.rs` + `cargo clippy --all-targets -- -D warnings` pass with zero behavior changes when 0 docks are configured.

### Stage 1 — Generic Screen-Edge Dock, Transactional Lifecycle, Schema v3 & GUI (0 new deps)
- Persisted schema v3 (`src/core/config/dock.rs`, `migrate.rs`, `validate.rs`) with atomic one-time `.v2.backup` before first v3 write.
- `DockRuntimeState`, `DockOwnershipRegistry`, transactional attach/detach/rollback (`tx_id`), Undo/Redo & `save_dock_geometry_only()` integration in `src/api/state/`.
- Split geometry/lifecycle WinEvent buffers + `WM_DISPLAYCHANGE`/`WM_SETTINGCHANGE`/`WM_DPICHANGED` forwarding + `DockReconcile` in `src/platform/native/{hooks,queue,mod}.rs`.
- `"dock_toggle:<id>"` hotkeys + Tray quick toggles + complete GPUI **Dock** page (`src/gui/dock/`) with ambiguity resolution and collapsible Advanced panel.
- **Exit Gate:** Any supported Windows app docks to any screen edge, resizes via GUI or drag-edge learn, toggles via hotkey/tray, survives minimize/close/reopen/DPI/taskbar/shutdown cleanly, and coexists with tiling via `effective_work_area()`.

### Stage 2 — App-to-App Dock, Protected Make-Room Targets & Coalesced Follow (0 new deps)
- `DockTarget::TargetApp` with full `WindowIdentity` verification and ambiguity-free `auto_reattach`.
- Protect both `Docked` and `ManagedTarget` HWNDs in `DockOwnershipRegistry`; transactional attach/rollback across both windows.
- Coalesced `LOCATIONCHANGE` follow + immutable `target_baseline_rect` make-room (normal & maximized targets, zero progressive shrinking), `hide_with_target`, and full target restoration on undock/minimize/close/exit.
- **Exit Gate:** Docking one app beside another tracks move/resize/maximize/minimize/close smoothly without resize loops, progressive shrinking, or tiling interference on either window.

### Stage 3 — Optional `zoneflow-web.exe` Companion (`windows-webview = "0.101"` in `companion/`)
- **Stage 3a (Compatibility & MVP):** Verify `windows-webview = "0.101"` builds cleanly in isolated `companion/` crate alongside `rustc 1.100.1` and passes Windows 11 runtime checks (COM STA init/teardown, isolated profiles, multi-instance profile title disambiguation, offline retry UI, WebView2 runtime check). Wire one-click **Web App** & **GMcp (`http://127.0.0.1:8788`)** presets in ZoneFlow's Dock GUI.
- **Stage 3b (Conditional):** Adopt `windows-window` + `WebViewHost::builder` *only* if Stage 3a identifies a blocking `HWND`-level requirement.
- **Exit Gate:** Multiple `zoneflow-web.exe` profiles (including GMcp + arbitrary URLs) dock, follow, reattach unambiguously, and tear down with zero lingering WebView2 processes.

---

## 4. Verification, Migration Safety, Benchmarks & Acceptance Criteria

### 4.1 Config Migration Safety
- Additive `#[serde(default)]` schema v3; v2 `ScreenLayout.json` loads unchanged (`dock.enabled = false`, `slots = []`).
- One-time atomic `ScreenLayout.json.v2.backup` created before first v3 write; `save_config_to` atomic `.json.tmp` → rename and `.json.bad` corrupt preservation remain intact.
- `migrate()` is idempotent; `validate()` clamps sizes/gaps, deduplicates slot IDs, and validates hotkey bindings.

### 4.2 Performance Benchmarks (Zero External Benchmark Crates)
Implemented as `#[ignore]`d `std::time::Instant` tests in `tests/dock_benchmarks.rs` (`cargo test --release -- --ignored --nocapture`):
- `effective_work_area()` + dock rect math: `< 5 µs` median (≤8 active slots).
- `win_event_proc` fast-path push: `< 1 µs` median (0 Win32 calls, 0 locks).
- Drain/coalesce 1,000 untracked `LOCATIONCHANGE` events: `< 200 µs` (`0` worker commands); 500 `LOCATIONCHANGE` events for 1 tracked HWND collapse to `1` worker command.
- Non-blocking worker dispatch during async dock moves/restores: `< 5 ms` p99 command latency (no `thread::sleep`, no synchronous cross-process `SetWindowPos`/`ShowWindow`).

### 4.3 Automated Regression Tests (Headless / Pure + Layer Guards)
1. **Layer guard (`tests/layer_boundaries.rs`):** 0 forbidden imports, 0 `unsafe` outside `src/platform/`, 0 `std::fs` in `src/gui/`.
2. **Geometry & floor:** Left/Right/Top/Bottom edge rects, px ↔ % conversion, multi-dock cumulative insets, `480×320` floor clamping.
3. **Exclusive ownership:** Both `Docked` AND `ManagedTarget` HWNDs rejected by `apply`, `retile`, `auto_snap_eligible`, `assist_candidates`, `assist_zone_occupied`, `cycle_*`, `restore_active`; cross-slot conflict rejected (`OwnershipConflict`); `Tiled → Docked/ManagedTarget` transfers `UnsnapCache`.
4. **Transactional rollback & rapid transitions:** Simulated partial failure (target succeeds, dock fails or hangs) restores target to `target_original`, leaves `effective_work_area()` unchanged, and releases tentative ownership only once full observed restoration settles or original `WindowIdentity` is gone (retaining quarantined recovery ownership on timeout/hang); rapid Attach→Detach→Attach cancels superseded `tx_id` cleanly without corrupting `OriginalWindowState`.
5. **Split-queue overflow & reconciliation:** Flooding 1,000 `LOCATIONCHANGE` events overflows only the geometry lane while preserving 100% of `DESTROY`/`MINIMIZE`/`SHOW` lifecycle events; overflowing the lifecycle lane triggers exactly one coalesced `DockReconcile`.
6. **Window identity & ambiguity:** PID reuse (`process_creation_time` mismatch) invalidates attachment; `> 1` matching candidates on `auto_reattach` transitions to `AmbiguousWindow` (never guesses); distinct `zoneflow-web.exe` profiles match their own slot unambiguously.
7. **Apply/Save/Undo/Redo:** Edit → Undo restores prior `draft.dock` and reconciles runtime; `save_dock_geometry_only()` persists learned size without saving unrelated unsaved profile edits; v2→v3 migration preserves all existing fields byte-for-byte.

### 4.4 Windows Runtime Acceptance Tests (Real Win32 Windows)
Executed on Windows 11 using the existing `REAL_WINDOW_TEST_LOCK` + `pump_messages()` + `wait_until()` harness plus end-to-end desktop checks:
1. **Screen-edge dock + work area:** Dock real Win32 test windows, Notepad, Windows Terminal, and Chromium/Edge to Left/Right/Top/Bottom → DWM visible bounds land within `±1 px`; `apply`, `retile`, drag overlay, Auto-Snap, and Snap Assist all operate strictly inside `effective_work_area()`.
2. **Dual exclusive ownership:** With window A docked (`make_room = true`) beside target window B, invoke `apply`, `retile`, `cycle_zone`, `cycle_window_in_zone`, `Win+Down`, and Snap Assist → **neither A nor B** is altered by tiling. Dragging A or B into a zone cleanly releases dock ownership before tiling.
3. **Non-blocking against unresponsive window:** Create a test window that intentionally stops pumping messages (`IsHungAppWindow` / stalled WndProc) → attempting attach/detach/restore does **not** hang ZoneFlow's worker or GUI, surfaces `TargetUnresponsive`, and rolls back cleanly.
4. **Maximize / Restore / Drag-edge learn / Zero progressive shrinking:** Move, resize, maximize, and unmaximize target B 10× while A is docked with `make_room = true` → A tracks smoothly, B never progressively shrinks, dragging A's inner edge learns new size without snap-back, and undocking A restores B to its exact pre-dock size or maximized state.
5. **DPI & Taskbar changes:** Toggle Windows taskbar auto-hide / move taskbar / change display scale (`WM_SETTINGCHANGE` / `WM_DISPLAYCHANGE` / `WM_DPICHANGED`) → `DockReconcile` recomputes `effective_work_area()` and repositions active docks without overlap or drift.
6. **Minimize / Close / Reopen / Rapid attach-detach / Shutdown:**
   - Minimize/restore dock and target (`hide_with_target`); close & relaunch (`auto_reattach` beats Auto-Snap; multi-instance app triggers `AmbiguousWindow` instead of wrong grab).
   - Spam Dock/Undock hotkey 10× rapidly → no orphaned reservations, no corrupted `OriginalWindowState`, final state matches last toggle.
   - Graceful ZoneFlow shutdown → all docked windows and Make-Room targets restore to original placement and original topmost state.
7. **Stage 3 (`zoneflow-web.exe`):** Compile & run `windows-webview` `0.101` compatibility test; launch two simultaneous profiles (GMcp `http://127.0.0.1:8788` + an external HTTPS URL) → isolated sessions, unambiguous auto-reattach per profile, clean offline error UI when GMcp is stopped, and clean COM/WebView2 teardown on exit.
