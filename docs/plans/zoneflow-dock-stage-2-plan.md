# ZoneFlow — Stage 2: Generic Window and Monitor Docking

**Status:** Reconciled implementation plan (codebase- and Win32-API-verified against `66d84a3`); ready for independent audit and user sign-off before implementation.
**Baseline:** `Rajendertyagi/ZoneFlow`, `66d84a3f45fab35231b0c966be267cc9bba51416` (Stage 1 closed & verified: CI [#52739924240](https://github.com/Rajendertyagi/ZoneFlow/actions/runs/52739924240), live Windows 11 E2E 4/4, live Windows 11 Benchmarks 11/11).
**Goal:** Dock any eligible desktop application to any eligible window or monitor at a user-defined position, with optional coordinated resizing (`MakeRoom`) and visibility following (`hide_with_target`). Zero application-specific recipes in the engine, zero forced screen-edge placement, zero new external crates.

## 1. Scope and Product Contract

- **Stage 1 parity:** Preserve Stage 1 screen-edge reservation, tiling, hotkeys, tray, startup, settings, and restoration identically for existing configurations.
- **Generic placement modes:** Relative to an eligible app window (`AppAnchor`) or relative to a selected monitor work area (`Monitor`). Support all four sides, all corners, centered/offset/partial-length alignment, stretch, arbitrary rectangular position and size (`Free`), and explicit overlap (`allow_overlap`). Corner/grid presets are UI shortcuts that populate generic fields; the solver never branches on a named app or preset.
- **Capacity & grouping:** Support multiple unrelated dock groups and multiple companions attached to one shared anchor. Preserve the existing global eight-slot cap (`MAX_DOCK_SLOTS = 8` in `src/core/config/dock.rs:12`) for Stage 2; no new per-app limitation. Never silently truncate existing user settings on migration. Raising the cap beyond eight is an explicit future decision based on measured overhead.
- **Units & interactions:** User-selectable pixels or percentages per dimension; custom signed position offsets; drag-to-learn placement, resize-to-learn, drag-to-undock, optional topmost, attach/retry/release, startup, and reattach policies continue to work. Zero forced topmost or focus activation.
- **Anchor ownership & visibility:** Read-only window anchor (`Observe`) by default; optional `MakeRoom` explicitly permits resizing a target window. Optional `hide_with_target` follows target minimization/hiding without terminating applications. Generic anchors reuse Stage 1 exact executable-path + optional title/class matching, including identical-app multiple-window ambiguity resolution. No auto-launch of App Anchors in Stage 2 (anchors wait for the user's app; existing companion launch policies remain available).
- **Monitor-aware placement:** Support any active monitor, including negative virtual-screen coordinates, portrait displays, mixed DPI scaling, and disconnected-display recovery. Stage 2 does **not** turn Stage 1 into a multi-monitor global tiler: relative placements never reserve OS/global tiling space, and Stage 1 reservations remain scoped to the existing Stage 1 primary work area.
- **Eligibility & explicit boundaries:** Eligible means a movable user-session top-level `HWND` with sufficient access and confirmed 5-field identity. Protected/system/child/own-GUI windows, non-cooperative windows, UAC secure desktop, exclusive fullscreen, and unavailable virtual desktops are out of scope. Never reparent foreign windows (`SetParent`), inject DLLs, attach foreign input threads, or manipulate shell windows. No recursive anchor graphs, cycles, companion-as-anchor chains, self-docking, single-companion multi-monitor spanning, or non-rectangular hole carving out of an anchor.
- **Deferred fullscreen protection:** Automatic fullscreen game/video detection and suppression (e.g., `SHQueryUserNotificationState` / `QUNS_RUNNING_D3D_FULL_SCREEN`) is explicitly **deferred** beyond Stage 2 until reliable detection and recovery can be demonstrated on live Windows 11 fixtures.
- **Stage 3 boundary:** External web companions / WebView2 / GMcp remain out of scope for Stage 2, and must be able to dock via ordinary Stage 2 configuration later with zero custom engine logic.

### Example Configurations (Illustrative Only)

| User choice | Generic representation |
| --- | --- |
| Chat beside editor, vertically centered | App anchor (`Observe`) + outside right edge, 35% width, custom length, center |
| Notes along bottom of browser, left-aligned | App anchor (`Observe`) + outside bottom, 240 px height, 60% length, start |
| Floating tool at upper-right of video player | App anchor (`Observe`) + `Free` rect anchored at upper-right, `allow_overlap: true` |
| Dashboard anywhere on second monitor | Monitor anchor (`Fixed`) + `Free` rect with percentage coordinates and dimensions |
| Two companions left and right of editor, resizing editor | One shared app anchor (`MakeRoom`), two `Edge` + `Stretch` splits |
| Companion in bottom-left corner of portrait display | Monitor-relative `Inside` edge or `Free` rect, percentage dimensions |

## 2. Codebase Baseline & Architectural Decisions (`66d84a3`)

Verified source files on `66d84a3`:
- Config & migration: `src/core/config/dock.rs`, `src/core/config/migrate.rs` (line 37 sets `SCHEMA_VERSION` in `< 3` branch), `src/core/config/io.rs` (lines 65–76, 91–145: `.v2.backup` exists; no `.v3.backup` or future-schema guard yet).
- Pure core dock: `src/core/dock/geometry.rs`, `src/core/dock/ownership.rs` (lines 10–15: `ManagedTarget { slot_id }` needs typed owner key), `src/core/dock/queue.rs` (lines 122–127, 256–330, 345–371: `PendingMove` and `QuarantinedMove` always require rect tolerance match).
- Worker & runtime: `src/api/dock/mod.rs`, `src/api/dock/relayout.rs` (`ActiveRelayout` is screen-edge reservation specific), `src/api/worker.rs`, `src/api/commands/dock.rs`, `src/api/state/mod.rs`.
- Platform & native: `Cargo.toml` (no `Win32_UI_HiDpi` feature; no `.manifest` file in repo), `src/bin/screenlayout.rs`, `src/platform/win32/window.rs` (`work_area()` is primary-only `SPI_GETWORKAREA`), `src/platform/win32/mover.rs`, `src/platform/win32/matching.rs`, `src/platform/native/hooks.rs` (lines 802–827: lacks `EVENT_OBJECT_HIDE`; `MOVESIZESTART` gated only on `drag_snap.restore_unsnap_size`), `src/platform/native/overlay.rs` (lines 115–120: already handles `WM_DISPLAYCHANGE`, `WM_DPICHANGED`, `WM_SETTINGCHANGE`), `src/platform/native/queue.rs`.
- GUI & contracts: `src/core/contracts/commands.rs`, `src/gui/dock/mod.rs`, `src/gui/picker/mod.rs`.
- CI: `.github/workflows/ci.yml` (exact 6 commands verified).

**Reuse & layering rules:**
- Extend the existing worker, `NativeLoop`, `AppStore`, command dispatcher, picker, and tray — never create a parallel docking service or extra worker thread.
- Strict 4-layer boundary enforced by `tests/layer_boundaries.rs`: zero `unsafe` outside `src/platform/`; `src/core/` stays pure and Win32-free; `src/gui/` remains an intent producer that never moves windows.
- Keep Stage 1's `ActiveRelayout` strictly for `ScreenEdge` slots. Never fabricate global reservations for relative placements or force multi-window group transactions into one-slot/one-window accounting.

## 3. Configuration v4 — Unified Generic Placement Model

Logical data contract (Rust identifiers follow existing `src/core/config/` conventions; zero duplicate fields with competing authority):

```text
DockConfig = existing global settings + slots[] + app_anchors[]
AppAnchorConfig = { id, name, matcher: DockAnchorTargetSpec { exe_path, title_contains?, class_name? },
                    mode: Observe | MakeRoom,
                    split_precedence: TopBottomFirst (default) | LeftRightFirst,
                    min_target_width_px: i32 (default 480, floor 160),
                    min_target_height_px: i32 (default 320, floor 120) }
DockSlotConfig = existing slot identity, target, and behavior fields + placement: DockPlacement
DockPlacement = ScreenEdge (default / absent for v3 configs)
              | Relative { anchor: DockAnchorRef, geometry: RelativeGeometry,
                           destination: RelativeDestination,
                           min_width_px: i32 (default 120), min_height_px: i32 (default 120),
                           hide_with_target: bool,
                           on_anchor_maximize: YieldWhileMaximized (default) | KeepDocked }
DockAnchorRef = App { anchor_id: String } | Monitor { selector: MonitorSelector }
MonitorSelector = Primary | Fixed { display_name: String } | OnAttach
RelativeDestination = AnchorMonitor (default) | AnyWorkArea | Fixed { display_name: String }
RelativeGeometry = Edge { side: DockSide, relation: EdgeRelation (Inside | Outside),
                          thickness: DockLength, span: EdgeSpan (Stretch | Length(DockLength)),
                          alignment: EdgeAlignment (Start | Center | End | Fraction(f32)),
                          along_offset: DockOffset, gap: DockLength }
                 | Free { anchor_point: PointFraction, self_point: PointFraction,
                          offset_x: DockOffset, offset_y: DockOffset,
                          width: DockLength, height: DockLength,
                          allow_overlap: bool }
DockLength = Px(i32) | Percent(f32)
DockOffset = Px(i32) | Percent(f32)
```

### Schema & Validation Invariants

- **Anchor groups:** Identified by immutable `anchor_id`, independent of mutable display names and runtime HWNDs. One `AppAnchorConfig` is shared by all companions referencing it. `Monitor` anchors have no HWND, cannot enable `MakeRoom` or `hide_with_target`, and resolve destination directly to their selected monitor work area.
- **Zero legacy fallback:** Stage 1 fields (`side`, `size_value`, `size_unit`, `gap_px`, `reserve_space`) are authoritative **only** for `DockPlacement::ScreenEdge`. `Relative` placements read exclusively from `RelativeGeometry` and their per-axis `min_width_px` / `min_height_px` bounds (with destination work area as the natural max ceiling — no redundant max fields) and treat `reserve_space` as inactive (explained clearly in GUI). Shared behavior flags (`always_on_top`, `allow_min_size_expand`, `drag_to_undock`, `learn_size_on_drag`, `remember_floating_rect`, `auto_reattach`, startup policies) continue to apply with explicit axis semantics. `split_precedence` and `min_target_width_px` / `min_target_height_px` apply only when `AppAnchorConfig::mode == MakeRoom`.
- **Bounds & rejection:** Do not apply Stage 1's `1600 px` / `60%` thickness clamp to arbitrary `Relative` rectangles. Validate finite floats, positive lengths, checked integer arithmetic, and sane upper bounds derived from supported desktop coordinate range (`-32768..=32767`). Reject NaN, infinity, zero/negative dimensions, unknown variants, dangling `anchor_id`, `Monitor` + `Outside`, `MakeRoom` + non-`Stretch`/`Free`, or `MakeRoom` + non-`AnchorMonitor` destination on `Apply`/`DockApply` before any window movement. Never silently fall back to `ScreenEdge`.
- **Monitor selector semantics:**
  - `OnAttach`: binds to the companion's monitor at explicit attach and holds that binding for the runtime attachment; re-evaluates only on display topology change, never oscillating due to its own programmatic moves.
  - `Fixed { display_name }`: matches `MONITORINFOEXW::szDevice` (e.g. `\\.\DISPLAY2`). Because Windows display device names are session-scoped selectors rather than permanent hardware IDs, if `display_name` is missing or ambiguous after topology change, report unavailable and suspend the slot — **never** silently substitute primary. Offer explicit user re-selection. Never persist `HMONITOR`.
- **Matching & identity:** Exact executable path + optional title/class matching (reusing `src/platform/win32/matching.rs`), zero fuzzy heuristics. Multiple candidate windows or competing slots enter `Ambiguous`/`CompetingSlots` and wait for explicit user pick using the full 5-field `WindowIdentity` DTO. Never auto-select the first returned HWND or persist HWND/PID.
- **State separation:** Preserve Stage 1 Draft / Saved / Applied / Runtime isolation. Anchor CRUD and relative slot patches are revision-tracked draft commands; `Save` persists only; `Apply`/`DockApply` validates before movement and promotes only verified outcomes; `Reload` follows existing Apply semantics; runtime toggles never mutate Draft, Saved, or `apply_epoch`. Hotkeys remain Saved-slot-ID based (`Inner::saved_dock_slot_ids()`). Preserve Undo/Redo/Revert and ensure learned geometry updates never overwrite unrelated dirty draft fields.
- **v3 → v4 migration, backup provenance & future-schema guard (`src/core/config/migrate.rs`, `src/core/config/io.rs`):**
  1. Fix `src/core/config/migrate.rs:37` to assign literal `cfg.schema_version = 3;` in the `< 3` branch, then add an independent `if cfg.schema_version < 4` branch setting `cfg.schema_version = 4` (with `#[serde(default)]` empty `app_anchors` and `DockPlacement::ScreenEdge`).
  2. Preserve exact backup provenance in `src/core/config/io.rs`:
     - On-disk `schema_version < 3`: create `<path>.v2.backup` only (never mislabel original v2 bytes as `.v3.backup`).
     - On-disk `schema_version == 3`: atomically create `<path>.v3.backup` (`.tmp` → rename) before the first durable v4 write; abort write if backup creation fails.
     - Failed atomic save preserves the existing config and cleans up `.json.tmp`.
  3. **Future-schema protection:** In `load_config_from`, inspect raw JSON `schema_version` before deserializing. If `on_disk_version > SCHEMA_VERSION` (4), flag the loaded state as `future_schema_readonly` and refuse destructive overwrites in `save_config_to` with an explicit error so unknown future fields are never silently destroyed.
  4. Test actual v2 and v3 fixture files, v4 roundtrip, migration idempotence, backup-failure injection, future-schema write rejection, and temp config path isolation.

## 4. Pure Generic Geometry and Monitor Rules

Implement pure integer geometry in `src/core/dock/relative.rs` (zero Win32 coupling), reusing `Rect` and `DockSide`. All coordinates are signed physical virtual-screen pixels (`i32`, right/bottom exclusive) with checked/widened (`i64`) intermediate arithmetic. Percentage lengths derive from the anchor's **original/accepted** width or height on the matching axis (never an already-shrunk live target or whole virtual desktop). Round once at the pixel boundary with deterministic tie-breaks (configured slot order, then `slot_id`).

### Edge and Free Solver

- **Edge mode:**
  - `Outside`: perpendicular origin is immediately beyond the anchor edge + `gap`. `Inside`: immediately within the anchor edge − `gap`.
  - `Span::Stretch` fills the anchor's along-edge axis; `Span::Length(len)` uses `alignment` (`Start` = `0.0`, `Center` = `0.5`, `End` = `1.0`, or `Fraction(f)` in `[0.0, 1.0]`) over available along-edge travel plus signed `along_offset`.
  - `Monitor` + `Outside` is rejected by validation. `App` + `Inside` is permitted only with `MakeRoom` or explicit `Free { allow_overlap: true }`, never accidental overlap.
- **Free mode:**
  - `origin = anchor.origin + round(anchor.size * anchor_point) + offset - round(companion.size * self_point)` with `anchor_point` and `self_point` fractions in `[0.0, 1.0]`.
  - Monitor reference is its work area rect; App reference is its observed visible frame (DWM extended frame bounds).
  - `allow_overlap: false` rejects intersection with the anchor; `allow_overlap: true` permits it. Intersection between two ZoneFlow-managed companions is rejected unless **both** explicitly set `allow_overlap: true`. Never fall back to overlap on `NoSpace`.
- **Destination & work-area containment:**
  - Default destination for `App` anchors is `AnchorMonitor`; `Observe` groups may explicitly choose `AnyWorkArea` or `Fixed { display_name }`.
  - `AnyWorkArea`: the computed rectangle must be fully contained within **one** real monitor work area (never the virtual desktop bounding box, which can span dead gaps between monitors).
  - `Fixed`: the computed rectangle must fit inside that exact monitor's work area without silent clamping/translation.
  - An anchor window spanning multiple monitors is assigned to the monitor with the greatest intersection area (tie-break: primary, then monitor enumeration order).
  - `MakeRoom` always uses `AnchorMonitor`; if its envelope cannot fit inside one work area, report `Blocked` until the user moves the anchor.
  - Signed negative `x`/`y` coordinates are never clamped to `0`.
  - On the **primary monitor**, subtract Stage 1's effective reservations (committed + in-flight + quarantined exclusions). On **secondary monitors**, do not subtract primary reservations. Never call `SPI_SETWORKAREA` or register a shell AppBar.
- **No-space & min-size policy:** Validate against min/max bounds and destination containment. On failure, return explicit `NoSpace` without moving any window — never silently shrink, flip edges, change monitors, or enable overlap. Existing `allow_min_size_expand` accepts a larger observed app minimum only if the recomputed layout remains valid within bounded retries.
- **Shared occupancy view:** Derive occupied managed regions from the single authoritative worker state (committed + in-flight + quarantined), never a second reservation owner. Collisions block the conflicting slot cleanly without moving unrelated desktop windows.

### Make-Room Solver

- Partitions a shared original/accepted anchor envelope into disjoint edge strips plus the remaining target interior. Only `Edge` + `Stretch` companions participate; `Free` or partial-span companions are rejected in `MakeRoom` mode (use `Observe` mode instead).
- Allocation order follows `AppAnchorConfig::split_precedence`: `TopBottomFirst` (default: top/bottom strips, then left/right strips from remaining interior) or `LeftRightFirst` (full-height left/right sidebars, then top/bottom strips from remaining interior); multiple slots on the same side consume in configured slot order (user-reorderable via UI Up/Down). Percentage thicknesses derive from the original/accepted envelope axis; `gap` is consumed once between adjacent edges.
- Enforces the anchor's configured `min_target_width_px` / `min_target_height_px` (bounded by safe floor `160 × 120`, default `480 × 320`) plus each companion's `min_width_px` / `min_height_px`; rejects invalid groups before moving any window. Never repeatedly subtract companions from an already-shrunk live target frame.
- **Target lifecycle & user intent:**
  - Initially minimized/hidden target waits without moving. Initially maximized target is normalized only with explicit `MakeRoom` permission after capturing `OriginalWindowState`.
  - Preserve **two** distinct rects for a `MakeRoom` target: (1) `original_state` captured once at `(HWND, identity_epoch)` for final detach/shutdown restoration, and (2) `accepted_envelope` representing the latest user-accepted outer bounds.
  - During a verified user drag (`MOVESIZESTART` → `MOVESIZEEND` on target), translate `accepted_envelope` by observed displacement. During a verified user resize on the target, reconstruct the intended envelope by re-adding current strip extents, then re-validate once after `MOVESIZEEND`.
  - **Coupled shared-border resizing:** When a user finishes resizing a `MakeRoom` companion's shared inner border (`MOVESIZESTART` → `MOVESIZEEND` with `learn_size_on_drag: true`), invert the observed landed thickness via the pure inverse geometry helper, re-solve the entire `MakeRoom` group inside `accepted_envelope` (enforcing `min_target_width_px`/`min_target_height_px` and all companion minima), and dispatch the coupled companion + anchor interior update through the existing 2-phase `ActiveGroupTransaction` barrier (persisting the learned companion thickness via save-only config update on verified settlement; snapping back cleanly without corrupting `accepted_envelope` if invalid).
  - Never treat self-induced programmatic moves, OS snap constraints, or rejected moves as learned geometry.
  - Releasing one companion recomputes the remaining group inside `accepted_envelope`; releasing the last companion restores the managed strip delta (preserving user-accepted moves rather than snapping back to a stale pre-drag original rect unless an explicit restore action is requested).

## 5. Transactions, Ownership, and 2-Phase Group Barrier

### Unified Ownership Registry (`src/core/dock/ownership.rs`)

- Replace `ManagedTarget { slot_id }` with a typed owner key:
  - `WindowOwner::Docked { slot_id: String, tentative: bool }`
  - `WindowOwner::ManagedTarget { anchor_id: String, tentative: bool }`
  - `DockOwnerKey = Slot(String) | AnchorGroup(String)`
- Update `claim_tentative`, `commit_owner`, `release_owner`, `protected_cache` derivation, and `Inner::claim_dock_tentative` callers consistently.
- `Observe` targets are **tracked** (for WinEvent hooks), never claimed as `ManagedTarget` — ordinary tiling/snapping of an observed target triggers follower updates instead of fighting it.
- `MakeRoom` targets are claimed as `ManagedTarget { anchor_id }` and protected in `protected_cache` from ordinary tiling, auto-snap, profile repositioning, and competing dock ownership.
- A window can never be both a docked companion and an anchor target (or belong to two groups/slots); reject role/owner conflicts before claim, including post-picker races.

### Per-HWND Queue & Visibility-Only Moves (`src/core/dock/queue.rs`)

- Reuse `PendingMoveQueue` per HWND for all target/companion geometry, restore, and visibility transitions — zero competing queues.
- Extend `MoveKind`:
  - `AttachOrRelayout` (geometry + show-state + topmost)
  - `DetachRestore` / `RollbackRestore` (restores `OriginalWindowState` or prior `accepted_envelope`)
  - `MinimizeFollow` (visibility-only: dispatches `ShowWindowAsync(hwnd, SW_SHOWMINNOACTIVE)`; both `PendingMove::evaluate_verify` and `QuarantinedMove::observed_state_matches` verify `observed.is_iconic == true` and **skip** `rect_within_tolerance`, because minimized windows report iconic sentinel coordinates `-32000, -32000`)
  - `RestoreFollow` (dispatches `ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE)` followed by verified geometry reconciliation to `desired_visible` + `observed.is_iconic == false`)
- **Cross-monitor DPI settlement in `PendingMove`:** When a move crosses monitors with different DPI scales (`origin_monitor_dpi != target_monitor_dpi`), `PendingMove` uses a bounded extended initial settle interval (e.g., `60 ms` vs. `30 ms` for same-DPI moves) before its first stability read so Per-Monitor-DPI-aware target apps finish processing `WM_DPICHANGED` without premature clamping or wasted retries. This remains strictly non-blocking, introduces zero permanent polling, and preserves the existing hard `DEFAULT_MOVE_DEADLINE_MS` (`600 ms`) and `DEFAULT_MOVE_MAX_ATTEMPTS` (`3`) bounds.
- Full 5-field `WindowIdentity` (`hwnd`, `pid`, `creation_time`, `exe_path`, `class_name`) is verified before every write, retry, and restore with distinct `ConfirmedSame`, `GoneOrReplaced`, and `QueryFailure` outcomes. Never write on `GoneOrReplaced`; retain protection/quarantine and retry within existing budget on `QueryFailure`.

### Strict 2-Phase Group Barrier (Separate from Stage 1 `ActiveRelayout`)

- Worker-owned `ActiveGroupTransaction` keyed by `(group_id, layout_generation, apply_epoch)`, tracking participant `tx_id`s and terminal outcomes. Stage 1 `ActiveRelayout` remains untouched for `ScreenEdge` slots.
- **Pre-flight:** Validate IDs, geometry, effective runtime/matching config, and 5-field identities before acquiring claims. On partial claim failure, release only claims acquired for the attempted generation and preserve the prior committed group.
- **Deterministic 2-phase execution (eliminates transient collisions without unbounded retries):**
  - **Phase 1 (Vacate / Shrink):** Identify participants whose target rect shrinks or vacates space intersecting another participant's target rect (e.g., `MakeRoom` anchor shrinking from full envelope to interior, or a companion vacating an edge being claimed by a sibling). Dispatch Phase 1 moves via `PendingMoveQueue` and wait for verified settlement.
  - **Phase 2 (Enter / Expand):** Once Phase 1 settles, dispatch remaining participants into the vacated space and wait for verified settlement.
  - **Single-phase fast path:** When no participant's target rect intersects another participant's current rect (all `Observe` updates and disjoint `MakeRoom` additions), Phase 1 is empty and all moves dispatch immediately in Phase 2.
- **Atomic promotion & bounded compensating rollback:**
  - Promote `PendingApplySlot` / group committed state **only** when all required participants in the barrier settle cleanly. Never report a group as applied if the target succeeds and a companion fails.
  - If Phase 1 settles and any Phase 2 participant fails (clamped past bounds, timed out, or identity gone), issue **one** bounded compensating restore (`MoveKind::RollbackRestore`) returning Phase 1 participants to their prior `accepted_envelope`, preserve unresolved live ownership/quarantine for any timed-out HWND, and mark the failing slot `Blocked`/`Quarantined`.
  - Coalesce newer pending desired generations for the same group while waiting for conflicting in-flight/quarantined HWNDs to settle; late completions from superseded generations never resurrect cancelled state.
- **Cross-mode transitions:** Converting a slot between `ScreenEdge` and `Relative` executes as a clean detach → reclaim lifecycle; Stage 1 screen reservations are removed only once safe. Changes in raw work area or Stage 1 primary reservations trigger revalidation of affected primary-monitor relative groups.

## 6. Win32 and Lifecycle Integration (`windows = 0.62`)

### DPI Awareness & Coordinate Integrity

- **Verified gap on `66d84a3`:** No application manifest exists and `Win32_UI_HiDpi` is not yet enabled in `Cargo.toml`.
- **Plan requirement:** Enable `"Win32_UI_HiDpi"` in `Cargo.toml` (feature flag only, zero new crates). Call `SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)` once at process entry in `src/bin/screenlayout.rs` (before GPUI/window creation) and at the start of Windows E2E/benchmark binaries so headless tests, worker thread, and native thread all operate in consistent Per-Monitor v2 physical coordinates. Handle `ERROR_ACCESS_DENIED` gracefully if already set by a host/test runner.
- Never equate a target app's `GetDpiForWindow` (which can report 96 DPI for DPI-unaware/system-aware apps) with the monitor's physical DPI. Keep `DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS)` and `SetWindowPos` outer-frame border compensation in physical coordinates. When a window crosses monitors of different DPI scales, `PendingMove`'s existing `Settling` → `mover_delta` corrective retry (up to 3 attempts) absorbs asymmetric border changes and `WM_DPICHANGED` reflows without blocking the worker.

### Monitor Enumeration, Topology, Sleep & Session Lock/Unlock Recovery

- Use `MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL)` (explicit fallback policy, never silent primary substitution) and `GetMonitorInfoW` with `MONITORINFOEXW` (`cbSize = size_of::<MONITORINFOEXW>() as u32`) to read physical `rcWork`, `rcMonitor`, `dwFlags & MONITORINFOF_PRIMARY`, and `szDevice`, plus `GetDpiForMonitor` (from `Win32_UI_HiDpi`) for monitor DPI metadata.
- Call `EnumDisplayMonitors(None, None, ...)` **only** on initial topology snapshot, debounced `WM_DISPLAYCHANGE` / `WM_SETTINGCHANGE` / `WM_DPICHANGED` (already wired in `src/platform/native/overlay.rs:115–120` → `mark_work_area_changed()`), power resume / session unlock, or explicit user picker refresh. Filter invalid/zero-area pseudo-monitors. Zero timer-driven monitor polling when idle.
- **Event-driven sleep, session lock/unlock & display-topology debounce:**
  - Handle `WM_POWERBROADCAST` (`PBT_APMSUSPEND`, `PBT_APMRESUMEAUTOMATIC`, `PBT_APMRESUMESUSPEND`) and `WM_WTSSESSION_CHANGE` (`WTS_SESSION_LOCK`, `WTS_SESSION_UNLOCK`, registered via `WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION)` and unregistered on teardown via `WTSUnRegisterSessionNotification` on `zoneflow-native`) in `overlay.rs`.
  - While the session is locked or the system is suspending, enter a `topology_suspended` state: pause new dock/reconcile dispatches and **preserve all existing ownership claims, `accepted_envelope`, and pending transactions** (never detach healthy slots or drop ownership due to transient lock/sleep display collapse).
  - Apply a bounded event-driven debounce window (`300 ms`) on `WM_DISPLAYCHANGE` / `PBT_APMRESUMEAUTOMATIC` / `WTS_SESSION_UNLOCK` before enumerating monitors and advancing `topology_gen: u64`. Re-verify live 5-field identities and reconcile only once topology settles. Zero idle wakeups once the single debounce deadline fires.

### WinEvent Hooks & Lifecycle (`src/platform/native/hooks.rs`)

- **Verified additions needed on `66d84a3`:**
  1. Add `EVENT_OBJECT_HIDE` (`0x8003`) to `reconcile_dock_hooks()` when `hooks_needed` is true, pre-filtered strictly against thread-local `DOCK_TRACKED_HWNDS` in `win_event_proc` (same zero-lock, store-only fast path as `EVENT_OBJECT_LOCATIONCHANGE`, adding zero overhead for untracked windows) so anchors hiding to tray (`SW_HIDE`) are detected immediately.
  2. Gate `EVENT_SYSTEM_MOVESIZESTART` on `self.dock_producer.hooks_needed || self.drag_snap.restore_unsnap_size` so Make-Room anchors reliably detect user drag/resize starts even when drag-unsnap is disabled.
  3. Add `DockLifecycleEvent::Hidden { hwnd, binding_epoch }` to `src/core/contracts/commands.rs`.
  4. Keep `EVENT_OBJECT_CLOAKED` (`0x8017`) / `EVENT_OBJECT_UNCLOAKED` (`0x8018`) / `DWMWA_CLOAKED` checks consistent: cloaked windows (virtual desktop switch or suspended UWP) are treated as temporarily unavailable/hidden rather than destroyed.
- Extend `DockNativeSyncSnapshot` tracked entries with lightweight role/epoch metadata (`TrackedRole::Companion | TrackedRole::AnchorObserve | TrackedRole::AnchorMakeRoom`) so `win_event_proc` remains store-only, zero-lock, zero-Win32-call, and preserves the exact `<= 4` global batch credit model and `>= 99%` coalescing budget.

### Visibility Following (`hide_with_target`) & Shutdown

- When a tracked anchor minimizes (`IsIconic`) or hides (`!IsWindowVisible` / cloaked), freeze its last valid geometry (never read iconic `-32000` coordinates). For each attached companion with `hide_with_target: true` that is not already manually minimized, enqueue `MoveKind::MinimizeFollow` (`ShowWindowAsync(hwnd, SW_SHOWMINNOACTIVE)`) and record a runtime `zoneflow_minimized_token` on that slot.
- Distinguish user-minimized companions from ZoneFlow-minimized companions: if the user manually restores or minimizes a companion while the anchor is hidden/visible, clear/override the follow token until the next meaningful anchor visibility transition (no forced minimize loop).
- When the anchor returns (un-minimizes / shows), for each companion still holding `zoneflow_minimized_token`, enqueue `MoveKind::RestoreFollow` (`ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE)` + verified geometry reconciliation), then clear the token.
- **Anchor maximize policy (`on_anchor_maximize`):** When an anchor maximizes externally, slots configured with `YieldWhileMaximized` (default) pause following without fighting the user and resume automatically when the anchor un-maximizes; slots configured with `KeepDocked` remain docked against the maximized anchor frame (or report `NoSpace` if outside bounds).
- If the anchor closes (`Destroyed` + `GoneOrReplaced`), release the anchor binding and restore eligible companions per configured lifecycle.
- On explicit detach or app shutdown, clear ZoneFlow-induced minimization when safe even if `restore_on_exit` is false (so ZoneFlow never leaves a user's app unexpectedly minimized). `restore_on_exit` covers both docked companions and `MakeRoom` targets using the existing shared bounded shutdown budget (`<= 1,500 ms` aggregate). `WINDOWPLACEMENT` workspace coordinates are never passed raw to `SetWindowPos`.

## 7. GUI, Interaction, and Persistence

- Extend existing `src/gui/dock/`, `src/gui/picker/`, `AppStore`, `CommandPayload`, and `StateSnapshot.dock` using `gpui-kit` and `ActiveTheme`. Zero separate UI stores, settings DBs, pickers, or tray subsystems.
- Add an **Anchor Groups** editor section (group name, target picker reusing `PickerState`, `Observe` / `MakeRoom` toggle, live anchor status & monitor badge, plus a collapsible `Advanced` drawer for `MakeRoom`-only `split_precedence` and `min_target_width_px` / `min_target_height_px`) and per-slot **Placement** controls:
  - **Primary UI:** Mode selector (`Screen Edge` | `App Anchor` | `Monitor`), Geometry selector (`Edge` | `Free`) with a **9-point visual grid preset** (all corners, edges, center) alongside editable `px`/`%` size & signed offset inputs, a **"Capture current position"** button (read-only capture of live observed visible frames for verified anchor + companion identities — or monitor work area — reusing the pure inverse geometry helper to populate Draft fields under `draft_rev` without touching Saved/Applied or moving windows), Destination selector (`Anchor Monitor` | `Any Work Area` | `Fixed Monitor`), `hide_with_target` toggle and `on_anchor_maximize` (`Yield while maximized` | `Keep docked`) selector (hidden for Monitor anchors), **Move Up / Move Down** slot reorder buttons for stacking order, and clear messaging that `reserve_space` applies only to `Screen Edge`.
  - **Collapsible `Advanced` drawer:** Per-axis `min_width_px` / `min_height_px` for `Relative` slots alongside existing Stage 1 advanced behavior toggles (keeps primary UI uncluttered).
  - Monitor list fetched on-demand via a worker command (`MonitorsList`), never enumerated per render; missing `Fixed` monitor displays a clear unavailable badge with an explicit **Reselect** action.
- **Live placement preview:** Render a compact scaled preview inside the Dock editor driven directly by the pure `src/core/dock/relative.rs` solver over a sample or live observed anchor rect — zero duplicate UI math. Show valid vs. blocked/collision rects; the 9-point grid and corner/edge presets write standard draft fields directly.
- **Commands & revision safety:** Extend revisioned `DockSlotPatchDto`, add `DockSlotReorder` (draft `Vec::swap` with existing `draft_rev` + Undo/Redo), add `DockCaptureCurrentPosition` (verifies live 5-field identities and `draft_rev`, computes inverse `RelativeGeometry` in the slot's configured `Px`/`Percent` units, and patches Draft atomically without mutating Saved/Applied), and add `DockAnchorCreate` / `DockAnchorUpdate` / `DockAnchorDelete` (reject deleting an anchor still referenced by slots unless atomically reassigned). Keep `StateSnapshot.dock` runtime DTO compact (anchor status, resolved monitor, resolved rect, last error — no duplicated full config).
- **Drag-to-learn persistence:** On verified drag/resize completion (never per `LOCATIONCHANGE`), persist only the changed relative dimension/offset fields via the existing save-only path, converting pixels into the slot's configured `Px`/`Percent` units against the anchor's **original/accepted** extent. Preserve unrelated dirty draft edits and roll back cleanly on save failure.

## 8. Implementation Milestones (3 Batches, Mandatory Audit Gates)

### M1 — Headless Foundation (WP-1 to WP-3)
1. **WP-1 (`src/core/config/`):** Config v4 schema (`AppAnchorConfig`, `DockPlacement`, `RelativeGeometry`, `MonitorSelector`), strict validation, `migrate.rs:37` literal-3 fix + v4 branch, `io.rs` `.v3.backup` + v2 provenance preservation + future-schema read-only/refuse-write guard. Golden legacy parity tests + v2/v3/v4/future-schema tests.
2. **WP-2 (`src/core/dock/relative.rs`, `src/platform/win32/monitors.rs`):** Pure relative edge/free/make-room solver **and pure inverse geometry helpers** (shared by Capture Current Position, drag-to-learn, and coupled `MakeRoom` shared-border resize) with checked arithmetic and injectable monitor work-area/DPI inputs; isolated Win32 monitor helpers (`MonitorFromWindow`, `GetMonitorInfoW`/`MONITORINFOEXW`, `EnumDisplayMonitors`, `GetDpiForMonitor`). Exhaustive unit & table tests (negative coords, portrait, mixed px/%, all sides/corners, signed offsets, multi-slot splits, inverse roundtrip, min/max, `NoSpace`, explicit overlap).
3. **WP-3 (`src/core/dock/ownership.rs`, `src/core/dock/queue.rs`, `src/api/dock/`, `src/api/state/`, `src/api/worker.rs`):** Typed `DockOwnerKey` ownership registry, `MoveKind::MinimizeFollow`/`RestoreFollow` and cross-DPI extended first-settle beat in `PendingMoveQueue` & `QuarantinedMove` (strictly within `600 ms` deadline / 3 attempts), 2-phase `ActiveGroupTransaction` barrier (including coupled `MakeRoom` shared-border resize re-solve), worker routing, pending Apply promotion, runtime toggle isolation, ScreenEdge ↔ Relative conversion, and rollback/quarantine regressions through production worker paths with fake observations.

**M1 Exit:** All 6 CI gates green + headless production-path tests + independent source audit before M2.

### M2 — Native and Lifecycle Integration (WP-4 to WP-5)
4. **WP-4 (`Cargo.toml`, `src/bin/screenlayout.rs`, `src/platform/native/`, `src/platform/win32/`):** Enable `Win32_UI_HiDpi` + `Win32_System_RemoteDesktop` (feature flags only, zero new crates), Per-Monitor v2 DPI initialization, `EVENT_OBJECT_HIDE` + `MOVESIZESTART` dock hook additions, role/epoch `DockNativeSyncSnapshot`, event-driven sleep (`WM_POWERBROADCAST`), session lock/unlock (`WM_WTSSESSION_CHANGE` via `WTSRegisterSessionNotification`), bounded `300 ms` topology debounce (`topology_gen`) in `overlay.rs`, and bounded overflow reconciliation.
5. **WP-5 (`src/api/commands/`, `src/api/dock/`, `src/api/worker.rs`):** Full anchor/companion attach & match lifecycle, `DockCaptureCurrentPosition` command (5-field identity verification + revision-safe Draft patch), `hide_with_target` follow/override/restore + `on_anchor_maximize`, Make-Room user drag/resize envelope learning and coupled shared-border resizing through the 2-phase barrier, sleep/lock suspend + wake/unlock recovery preserving ownership and pending transactions, startup/reattach, bounded shutdown (including targets & ZoneFlow-minimized tokens), save-only learned geometry persistence, and work-area/topology change reconciliation across all command paths.

**M2 Exit:** All 6 CI gates + native Windows fixture smoke tests + deterministic lifecycle/stale-event/sleep-lock/cross-DPI/hung-window regressions + independent audit before GUI.

### M3 — GUI and Measured Live Windows 11 Acceptance (WP-6 to WP-7)
6. **WP-6 (`src/gui/dock/`, `src/gui/picker/`, `src/core/contracts/`):** GPUI Anchor Groups editor, per-slot placement & destination controls, 9-point grid preset, **Capture current position** button, slot Up/Down reorder, pure-solver visual preview, on-demand monitor chooser, ambiguity/error banners, tray/hotkey parity, and `gui-test` interaction tests covering Capture Current Position (`draft_rev` guard), Save/Apply/Reload/runtime isolation, and stale-revision protection.
7. **WP-7 (`tests/dock_e2e_win32.rs`, `tests/dock_benchmarks.rs`, new Stage 2 ignored tests):** Live Windows 11 cross-process fixtures (Job Object `KILL_ON_JOB_CLOSE`, env-gated libtest child entry, isolated temp config) covering Observe, MakeRoom 2-phase transitions, coupled shared-border resizing, Capture Current Position roundtrip, `hide_with_target`, sleep/lock/topology debounce recovery, cross-DPI `PendingMove` settlement, hung anchor/companion quarantine, and full benchmark comparison against the `66d84a3` baseline (including verifying zero idle wakeups after topology debounce).

**M3 Exit:** Exact SHA CI green, full live Windows 11 E2E & benchmark report, known limitations documented, independent audit sign-off. Stage 3 remains paused.

## 9. Acceptance Matrix (Mandatory)

| Area | Required Evidence |
| --- | --- |
| Legacy parity | v2/v3 migration with `.v2.backup`/`.v3.backup` provenance; future-schema write rejection; existing Stage 1 tests & identical legacy geometry; disabled docking zero-impact |
| Generic solver | All side/alignment/corner/free/overlay combinations, signed offsets, negative monitor origins, portrait, mixed px/%, inverse geometry roundtrip (Capture Current Position & drag-to-learn), zero/NaN/overflow rejection, `NoSpace`, multi-companion same-side & all-edge `MakeRoom` splits (`TopBottomFirst` & `LeftRightFirst`) |
| Ownership | Self/cycle/companion-as-anchor rejection, competing slots, same-process multi-window ambiguity, HWND reuse with PID/creation/path/class mismatch, atomic group claims, ownership preserved across sleep/lock/topology debounce, tiling blocked only for `Docked`/`ManagedTarget` (not `Observe` targets) |
| Transactions | 2-phase vacate→enter ordering, coupled `MakeRoom` shared-border resize through 2-phase barrier (valid re-solve & invalid snap-back), cross-DPI extended first-settle beat within `600 ms` deadline, target before/after sibling settlement, Phase 2 failure → 1-step Phase 1 rollback to prior `accepted_envelope`, queued Apply/toggle/reload, mid-flight anchor change, timeout/query-failure/quarantine, late-completion suppression, ScreenEdge ↔ Relative conversion |
| Lifecycle | Anchor missing/start/relaunch/hide-to-tray/minimize/cloak/restore/maximize (`YieldWhileMaximized` & `KeepDocked`)/snap/drag/resize/close; sleep/suspend & session lock/unlock topology debounce preserving pending transactions; manual companion minimize/restore override; independent stop/retry; overflow rescue; shutdown with in-flight moves, user-moved targets, and ZoneFlow-minimized companions |
| Monitor / DPI | Per-Monitor v2 physical coordinates, negative x/y, mixed scaling (e.g. 100%/150%/200%), cross-monitor `WM_DPICHANGED` settlement & border compensation, portrait, taskbar/work-area change, disconnect/reconnect, missing `Fixed` selector suspension (no silent primary fallback), gap-spanning rejection. *Real multi-display/mixed-DPI hardware gate must be run on actual multi-monitor hardware/VM; if unavailable during dev, mark explicitly **Pending Hardware** — never pass on synthetic rects alone.* |
| GUI / State | All v4 fields editable, Capture Current Position (verified 5-field identity + `draft_rev` guard, zero Saved/Applied mutation), 9-point grid preset, slot reorder, preview driven by pure solver, anchor & monitor pickers, ambiguity/error UX, stale-revision rejection, learned geometry preserves dirty edits, saved-only hotkey authority, GUI/tray/hotkey equivalence, save-failure rollback |
| Native responsiveness | Responsive & hung cross-process fixtures, event bursts, zero focus stealing, zero idle wakeups after topology debounce, zero helper leaks, zero synchronous cross-process blocking, bounded shutdown (`<= 1,500 ms`), clean ownership on responsive exit & expected quarantine on hung exit |
| Deferred (post-Stage 2) | Fullscreen game/video protection (`SHQueryUserNotificationState` / `QUNS_RUNNING_D3D_FULL_SCREEN`) — deferred until reliable detection and recovery can be demonstrated on live Windows 11 fixtures |

## 10. CI and Performance Gates

Exact 6 baseline CI commands verified from `.github/workflows/ci.yml`:

```powershell
cargo fmt --check
cargo clippy --no-default-features --all-targets -- -D warnings
cargo clippy --features gui --all-targets -- -D warnings
cargo test --no-default-features
cargo test --features gui-test
cargo build --release --bin screenlayout
```

Live Windows 11 ignored suites (`--release --no-default-features`, `--test-threads=1 --nocapture`, opt-in `--features bench-counters` for benchmarks):
- Existing Stage 1 suites (`dock_e2e_win32`, `dock_benchmarks`) must remain 100% passing.
- New Stage 2 ignored E2E and benchmark tests must guard child fixture entry via env var so normal `--ignored` runs stay fast and safe.

### Pinned Stage 1 Baseline (`66d84a3`, 3840×2112, Real `NativeLoop`) & Stage 2 Budgets

| Metric | Stage 1 Baseline (`66d84a3`) | Stage 2 Hard Gate |
| --- | --- | --- |
| Pure layout solver (8 slots) | 0.80 µs p50 / 1.50 µs p95 / 1.90 µs p99 | `< 5 µs p50` (and target `<= 5 µs p95`) |
| `win_event_proc` store-only fast path | 0.000 µs p50 / 0.100 µs p99 | `< 1 µs p50` (including `EVENT_OBJECT_HIDE`) |
| Untracked `LOCATIONCHANGE` drain (1,000 ev) | 3.00 µs p50 (`0 cmds`) | `< 200 µs p50, 0 cmds` |
| Tracked `LOCATIONCHANGE` coalescing (500→1) | 18.00 µs p50 / 44.10 µs p99 | `1 cmd (>= 99% coalescing)` |
| Worker cmd latency (active docks) | 0.123 ms p50 / 0.269 ms p99 | `p50 <= 0.5 ms, p99 <= 5 ms` |
| Worker cmd latency (with hung target) | 0.131 ms p50 / 0.412 ms p99 | `p99 <= 10 ms` |
| Bounded shutdown (active + hung, 5x) | 457.2 ms p50 / 458.2 ms max | `<= 1,500 ms max` |
| Idle CPU (60s, disabled / 2 settled docks) | 0.0033%, `w=0` / 0.0033%, `w=0` | `<= 0.05%` disabled / `<= 0.10%` active, `0` wakeups |
| RSS delta (disabled / 4 active docks) | +112.0 KiB / +180.0 KiB | `<= +256 KiB` disabled / `<= +2 MiB` active |

No threshold may be loosened to pass; any material regression in RSS, idle CPU, binary size, or startup vs. `66d84a3` must be optimized or explicitly justified before approval.

## 11. Official Win32 & `windows = 0.62` API Authority

- **Monitors & topology (`Win32_Graphics_Gdi`):** `MonitorFromWindow` (`MONITOR_DEFAULTTONULL`), `GetMonitorInfoW` with `MONITORINFOEXW` (`cbSize` initialized), `EnumDisplayMonitors`, `MONITORINFOF_PRIMARY`.
- **DPI awareness (`Win32_UI_HiDpi` — feature flag addition only):** `SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)`, `GetDpiForMonitor` (when reporting display scale in picker/diagnostics), `DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS)` + `GetWindowRect` for physical border compensation.
- **Non-blocking placement & visibility (`Win32_UI_WindowsAndMessaging`):** `SetWindowPos` (`SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE`), `ShowWindowAsync` (`SW_SHOWMINNOACTIVE` for non-activating minimize follow, `SW_SHOWNOACTIVATE` for non-activating restore follow), `GetWindowPlacement` / `SetWindowPlacement` (`WPF_ASYNCWINDOWPLACEMENT`, workspace coordinates kept distinct from screen coordinates), `IsIconic`, `IsWindowVisible`, `IsHungAppWindow`, `DWMWA_CLOAKED`.
- **Event-driven hooks, power & session notifications (`Win32_UI_Accessibility`, `Win32_UI_WindowsAndMessaging`, `Win32_System_RemoteDesktop` — feature flag addition only):** `SetWinEventHook` (`WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS`) for `EVENT_OBJECT_LOCATIONCHANGE`, `EVENT_OBJECT_DESTROY`, `EVENT_OBJECT_SHOW`, `EVENT_OBJECT_HIDE` (`0x8003`), `EVENT_SYSTEM_MOVESIZESTART`, `EVENT_SYSTEM_MOVESIZEEND`, `EVENT_SYSTEM_MINIMIZESTART..EVENT_SYSTEM_MINIMIZEEND`, plus `WM_DISPLAYCHANGE`, `WM_SETTINGCHANGE`, `WM_DPICHANGED`, `WM_POWERBROADCAST` (`PBT_APMSUSPEND`, `PBT_APMRESUMEAUTOMATIC`, `PBT_APMRESUMESUSPEND`), and `WM_WTSSESSION_CHANGE` (`WTS_SESSION_LOCK`, `WTS_SESSION_UNLOCK` via `WTSRegisterSessionNotification` / `WTSUnRegisterSessionNotification` with `NOTIFY_FOR_THIS_SESSION`) in `src/platform/native/overlay.rs`.
