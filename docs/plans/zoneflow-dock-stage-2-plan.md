# ZoneFlow — Stage 2: Generic Window and Monitor Docking

**Status:** Reconciled implementation plan (codebase- and Win32-API-verified against `66d84a3`; all audit findings from `3a642db` and `d9598e4` structurally resolved); paused in Plan Mode awaiting final independent audit approval before implementation.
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
- Worker & runtime: `src/api/dock/mod.rs` (lines 339–349: `apply_epoch`, `applied_dock_global`, `applied_dock_slots`, `pending_apply_slots`, `pending_apply_removals`), `src/api/dock/relayout.rs` (`ActiveRelayout` is screen-edge reservation specific), `src/api/worker.rs`, `src/api/commands/mod.rs` (lines 899–928: `reconcile_live_docks_for_config`), `src/api/commands/dock.rs`, `src/api/state/mod.rs` (lines 1123–1293: `begin_dock_apply_epoch`, `applied_dock_config`, `effective_runtime_dock_config`, `matching_dock_config`).
- Platform & native: `Cargo.toml` (no `Win32_UI_HiDpi` or `Win32_System_RemoteDesktop` features; no `.manifest` or `build.rs` in repo), `src/bin/screenlayout.rs`, `src/platform/win32/window.rs` (`work_area()` is primary-only `SPI_GETWORKAREA`), `src/platform/win32/mover.rs`, `src/platform/win32/matching.rs`, `src/platform/native/hooks.rs` (lines 802–827: lacks `EVENT_OBJECT_HIDE`; `MOVESIZESTART` gated only on `drag_snap.restore_unsnap_size`), `src/platform/native/overlay.rs` (lines 115–120: already handles `WM_DISPLAYCHANGE`, `WM_DPICHANGED`, `WM_SETTINGCHANGE`), `src/platform/native/queue.rs`.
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
- **Bounds & rejection:** Do not apply Stage 1's `1600 px` / `60%` thickness clamp to arbitrary `Relative` rectangles. Validate finite floats, positive lengths, checked integer arithmetic, and sane upper bounds derived from supported desktop coordinate range (`-32768..=32767`). Reject NaN, infinity, zero/negative dimensions, unknown variants, dangling `anchor_id`, `Monitor` + `Outside`, `MakeRoom` + `EdgeRelation::Outside`, `MakeRoom` + `EdgeSpan::Length`, `MakeRoom` + `Free`, or `MakeRoom` + non-`AnchorMonitor` destination on `Apply`/`DockApply` before any window movement. Never silently fall back to `ScreenEdge`.
- **Monitor selector semantics:**
  - `OnAttach`: binds to the companion's monitor at explicit attach and holds that binding for the runtime attachment; re-evaluates only on display topology change, never oscillating due to its own programmatic moves.
  - `Fixed { display_name }`: matches `MONITORINFOEXW::szDevice` (e.g. `\\.\DISPLAY2`). Because Windows display device names are session-scoped selectors rather than permanent hardware IDs, if `display_name` is missing or ambiguous after topology change, report unavailable and suspend the slot — **never** silently substitute primary. Offer explicit user re-selection. Never persist `HMONITOR`.
- **Matching & identity:** Exact executable path + optional title/class matching (reusing `src/platform/win32/matching.rs`), zero fuzzy heuristics. Multiple candidate windows or competing slots enter `Ambiguous`/`CompetingSlots` and wait for explicit user pick using the full 5-field `WindowIdentity` DTO. Never auto-select the first returned HWND or persist HWND/PID.
- **Committed & pending anchor configuration authority (Apply epoch model):**
  - Preserve strict Draft / Saved / Applied / Runtime isolation across both slots **and** anchors. On `66d84a3`, `begin_dock_apply_epoch()` (`src/api/state/mod.rs:1125`) and `reconcile_live_docks_for_config()` (`src/api/commands/mod.rs:918`) overwrite `applied_dock_global = next_dock.clone()` immediately; therefore `applied_dock_global` must **never** serve as the committed source of truth for `app_anchors` (mirroring how `applied_dock_slots` already overrides `applied_dock_global.slots`).
  - Add committed and pending anchor maps to `DockRuntime` (`src/api/dock/mod.rs`):
    - `applied_dock_anchors: BTreeMap<String, AppAnchorConfig>` (authoritative committed anchor definitions; mutated **only** on verified settlement).
    - `pending_apply_anchors: BTreeMap<String, PendingApplyAnchor>` (staged per `apply_epoch` with `apply_epoch`, `originating_tx_id`, `config: AppAnchorConfig`).
    - `pending_apply_anchor_removals: BTreeMap<String, PendingApplyAnchorRemoval>` (staged removals/replacements awaiting clean detach/restore of all referencing slots and any bound `ManagedTarget`).
  - `begin_dock_apply_epoch(next_dock)` stages added/modified anchors into `pending_apply_anchors` and removed/disabled anchors into `pending_apply_anchor_removals` without mutating `applied_dock_anchors`. Anchors with zero live/pending referencing slots and zero bound `ManagedTarget` settle immediately; anchors with active groups or a bound `ManagedTarget` promote (or finalize deletion) **only** when their originating group barrier / detach transactions for that exact `apply_epoch` settle cleanly. Matcher changes or `MakeRoom` ↔ `Observe` transitions on a live anchor cleanly detach/restore the prior group before binding the new anchor definition, preventing premature promotion, deletion, or matcher replacement.
  - Integrate every config consumer with the single epoch authority (`src/api/state/mod.rs:1209–1293`):
    - `applied_dock_config()` reconstructs both `cfg.slots` (from `applied_dock_slots`) and `cfg.app_anchors` (from `applied_dock_anchors`) in deterministic order.
    - `effective_runtime_dock_config()` starts from `applied_dock_config()` and overlays runtime-only toggle overrides (`runtime_enabled_override`, `runtime_slot_enabled_overrides`), never mutating Draft, Saved, `applied_dock_anchors`, or `apply_epoch`.
    - `matching_dock_config()` starts from `applied_dock_config()`, overlays current-epoch `pending_apply_slots` and `pending_apply_anchors` (excluding `pending_apply_removals` / `pending_apply_anchor_removals` for new-epoch matching), then applies runtime-only toggle overrides. All matching, `WindowShown`, `DockRetrySlot`, `DockAttachWindow`, `DockReconcile`, `Reload`, `DockToggleAll`/`DockToggleSlot`, startup scans, `step_busy_claims`, and native `watching_show` sync consume these accessors.
    - `has_live_or_pending` in `src/api/commands/mod.rs:911` includes `applied_dock_anchors`, `pending_apply_anchors`, `pending_apply_anchor_removals`, and `next_dock.app_anchors`.
  - Anchor CRUD and relative slot patches remain revision-tracked draft commands; `Save` persists only; hotkeys remain Saved-slot-ID based (`Inner::saved_dock_slot_ids()`); Undo/Redo/Revert and learned geometry updates never overwrite unrelated dirty draft fields.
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
  - `Monitor` + `Outside` is rejected by validation; `Monitor` + `Inside` places the companion inside the selected monitor's work area (containment is required, not overlap).
  - For `App` anchors: `EdgeRelation::Inside` is valid **only** for `MakeRoom` groups (which require `EdgeRelation::Inside` + `EdgeSpan::Stretch` to carve disjoint strips inside the anchor's `accepted_envelope`). For `Observe` `App` anchors, `EdgeRelation::Inside` is rejected by validation — use `Free { allow_overlap: true }` for intentional overlay over an observed app window.
- **Free mode:**
  - `origin = anchor.origin + round(anchor.size * anchor_point) + offset - round(companion.size * self_point)` with `anchor_point` and `self_point` fractions in `[0.0, 1.0]`.
  - Monitor reference is its work area rect; App reference is its observed visible frame (DWM extended frame bounds).
  - **Overlap semantics (monitor containment is NOT anchor overlap):**
    - For `App` anchors, `allow_overlap: false` rejects any intersection with the anchor's visible frame; `allow_overlap: true` permits it.
    - For `Monitor` anchors, the companion is *required* to be contained inside the monitor work area — monitor containment never counts as anchor overlap regardless of `allow_overlap` (so monitor-relative `Free` with `allow_overlap: false` is fully valid).
    - Across both `App` and `Monitor` anchors, intersection between two ZoneFlow-managed companions (or with a `ScreenEdge` reserved/excluded region) is rejected unless **both** intersecting companions explicitly set `allow_overlap: true`. Never fall back to overlap on `NoSpace`.
- **Inverse geometry & Capture Current Position roundtrip contract:**
  - Provide pure inverse helpers in `src/core/dock/relative.rs` shared by `DockCaptureCurrentPosition`, drag-to-learn, and coupled `MakeRoom` shared-border resizing.
  - **Mode & permission preservation:** `DockCaptureCurrentPosition` must never silently switch placement modes (`Edge` ↔ `Free`), anchor types (`App` ↔ `Monitor`), edge side/relation, or permissions (`allow_overlap: false` → `true`, `Observe` → `MakeRoom`).
  - For any observed live companion rect that is representable under the slot's current mode, side/relation, destination, and `allow_overlap` policy, inverse geometry produces parameters in the slot's configured `Px`/`Percent` units that roundtrip cleanly through the forward solver within `<= 1 px` rounding tolerance (`solve(invert(observed))` matches `observed`).
  - If the observed live rect is not representable under the slot's current mode or permissions (e.g., overlapping an `App` anchor while `allow_overlap == false`, outside the destination work area, or misaligned with the configured `Edge` side/relation), reject the capture with an explicit, actionable diagnostic without modifying Draft.
- **Destination & work-area containment:**
  - Default destination for `App` anchors is `AnchorMonitor`; `Observe` groups may explicitly choose `AnyWorkArea` or `Fixed { display_name }`.
  - `AnyWorkArea`: the computed rectangle must be fully contained within **one** real monitor work area (never the virtual desktop bounding box, which can span dead gaps between monitors).
  - `Fixed`: the computed rectangle must fit inside that exact monitor's work area without silent clamping/translation.
  - An anchor window spanning multiple monitors is assigned to the monitor with the greatest intersection area (tie-break: primary, then monitor enumeration order).
  - `MakeRoom` always uses `AnchorMonitor`; if its envelope cannot fit inside one work area, report `Blocked` until the user moves the anchor.
  - Signed negative `x`/`y` coordinates are never clamped to `0`.
  - On the **primary monitor**, subtract Stage 1's effective reservations (committed + in-flight + quarantined exclusions). On **secondary monitors**, do not subtract primary reservations. Never call `SPI_SETWORKAREA` or register a shell AppBar.
- **No-space & min-size policy:** Validate against min/max bounds and destination containment. On failure, return explicit `NoSpace` without moving any window — never silently shrink, flip edges, change monitors, or enable overlap. Existing `allow_min_size_expand` accepts a larger observed app minimum only if the recomputed layout remains valid within bounded retries.
- **Shared occupancy view:** Derive occupied managed regions from the single authoritative worker state (committed + in-flight + quarantined across `ScreenEdge` and all relative groups), never a second reservation owner. Collisions block the conflicting slot cleanly without moving unrelated desktop windows.

### Make-Room Solver

- Partitions a shared original/accepted anchor envelope into disjoint inward edge strips plus the remaining target interior. Only `RelativeGeometry::Edge { relation: EdgeRelation::Inside, span: EdgeSpan::Stretch, .. }` companions on `AnchorMonitor` participate; `EdgeRelation::Outside`, `Span::Length`, `Free`, and non-`AnchorMonitor` companions are rejected in `MakeRoom` mode (use `Observe` mode instead).
- Allocation order follows `AppAnchorConfig::split_precedence`: `TopBottomFirst` (default: top/bottom strips, then left/right strips from remaining interior) or `LeftRightFirst` (full-height left/right sidebars, then top/bottom strips from remaining interior); multiple slots on the same side consume in configured slot order (user-reorderable via UI Up/Down). Percentage thicknesses derive from the original/accepted envelope axis; `gap` is consumed once between adjacent edges.
- Enforces the anchor's configured `min_target_width_px` / `min_target_height_px` (bounded by safe floor `160 × 120`, default `480 × 320`) plus each companion's `min_width_px` / `min_height_px`; rejects invalid groups before moving any window. Never repeatedly subtract companions from an already-shrunk live target frame.
- **Target lifecycle & user intent:**
  - Initially minimized/hidden target waits without moving. Initially maximized target is normalized only with explicit `MakeRoom` permission after capturing `OriginalWindowState`.
  - Preserve **two** distinct rects for a `MakeRoom` target: (1) `original_state` captured once at `(HWND, identity_epoch)` for final detach/shutdown restoration, and (2) `accepted_envelope` representing the latest user-accepted outer bounds.
  - During a verified user drag (`MOVESIZESTART` → `MOVESIZEEND` on target), translate `accepted_envelope` by observed displacement. During a verified user resize on the target, reconstruct the intended envelope by re-adding current strip extents, then re-validate once after `MOVESIZEEND`.
  - **Coupled shared-border resizing:** When a user finishes resizing a `MakeRoom` companion's shared inner border (`MOVESIZESTART` → `MOVESIZEEND` with `learn_size_on_drag: true`), invert the observed landed thickness via the pure inverse geometry helper, re-solve the entire `MakeRoom` group inside `accepted_envelope` (enforcing `min_target_width_px`/`min_target_height_px` and all companion minima), and dispatch the coupled companion + anchor interior update through the dependency-ordered `ActiveGroupTransaction` barrier (persisting the learned companion thickness via save-only config update on verified settlement; compensating back cleanly without corrupting `accepted_envelope` if invalid or if any participant fails).
  - Never treat self-induced programmatic moves, OS snap constraints, or rejected moves as learned geometry.
  - Releasing one companion recomputes the remaining group inside `accepted_envelope`; releasing the last companion restores the managed strip delta (preserving user-accepted moves rather than snapping back to a stale pre-drag original rect unless an explicit restore action is requested).

## 5. Transactions, Ownership, and Dependency-Ordered Group Barrier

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
  - `DetachRestore` / `RollbackRestore` (restores `OriginalWindowState` or verified pre-transaction state / prior `accepted_envelope`)
  - `MinimizeFollow` (visibility-only: dispatches `ShowWindowAsync(hwnd, SW_SHOWMINNOACTIVE)`; both `PendingMove::evaluate_verify` and `QuarantinedMove::observed_state_matches` verify `observed.is_iconic == true` and **skip** `rect_within_tolerance`, because minimized windows report iconic sentinel coordinates `-32000, -32000`)
  - `RestoreFollow` (dispatches `ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE)` followed by verified geometry reconciliation to `desired_visible` + `observed.is_iconic == false`)
- **Conservative cross-monitor settlement in `PendingMove`:** When a move crosses monitors (`origin_monitor != target_monitor`, determined from monitor identity / `MONITORINFOEXW::szDevice` without calling `GetDpiForMonitor`), `PendingMove` uses a conservative bounded extended initial settle interval (`60 ms` vs. `30 ms` for same-monitor moves) before its first stability read so Per-Monitor-DPI-aware target apps finish processing `WM_DPICHANGED` and asymmetric DWM border updates without premature clamping or wasted retries. This remains strictly non-blocking, introduces zero permanent polling, and preserves the existing hard `DEFAULT_MOVE_DEADLINE_MS` (`600 ms`) and `DEFAULT_MOVE_MAX_ATTEMPTS` (`3`) bounds.
- Full 5-field `WindowIdentity` (`hwnd`, `pid`, `creation_time`, `exe_path`, `class_name`) is verified before every write, retry, and restore with distinct `ConfirmedSame`, `GoneOrReplaced`, and `QueryFailure` outcomes. Never write on `GoneOrReplaced`; retain protection/quarantine and retry within existing budget on `QueryFailure`.

### Bounded Dependency-Ordered Group Barrier (Separate from Stage 1 `ActiveRelayout`)

- Worker-owned `ActiveGroupTransaction` keyed by `(group_id, topology_gen, layout_generation, apply_epoch)`, tracking participant `tx_id`s, wave assignments, verified pre-transaction snapshots, mutated-participant ledger, and terminal outcomes. Stage 1 `ActiveRelayout` remains untouched for `ScreenEdge` slots.
- **Pre-flight & bidirectional `ScreenEdge` ↔ `Relative` occupancy coordination:**
  - Before acquiring claims or dispatching any move, validate IDs, geometry, effective runtime/matching config, and 5-field identities.
  - Enforce **bidirectional** pre-dispatch occupancy validation against the single worker-authoritative **shared occupancy view** (committed + in-flight + quarantined across Stage 1 `ScreenEdge` reservations/exclusions and all relative groups):
    1. **Relative → `ScreenEdge` & other groups:** Before Wave 0, validate every relative participant's target rect against Stage 1 `ScreenEdge` reservations/exclusions on the primary monitor, all other active/in-flight/quarantined relative groups' occupied rects, and sibling participants (rejecting collisions unless explicitly permitted by `allow_overlap: true` on both companions).
    2. **`ScreenEdge` → Relative:** Before dispatching Stage 1 `ScreenEdge` relayout moves on the primary monitor, validate candidate `ScreenEdge` target rects against committed + in-flight + quarantined primary-monitor relative dock occupancy (deferring/blocking conflicting dispatches or coordinating relative group vacate/re-solve first — never dispatching a `ScreenEdge` window into an occupied relative region and reconciling only afterward).
  - Acquire tentative ownership claims atomically for all participants before Wave 0; on partial claim failure, release only claims acquired for the attempted generation and preserve the prior committed group.
- **Bounded dependency-ordered waves & cycle rejection (replaces unsafe strict 2-phase assumption):**
  - Construct a directed dependency graph over **distinct** transaction participants (`V <= MAX_DOCK_SLOTS + 1 = 9`, strictly `u != v`): add edge `u -> v` whenever participant `u`'s verified **pre-transaction** rect intersects participant `v`'s **target** rect (so `u` must vacate before `v` enters). Explicitly **exclude** self-overlap (`u == v`) and exclude any pair `(u, v)` whose overlap is explicitly permitted (`allow_overlap: true` on both companions, or `allow_overlap: true` with an `App` anchor).
  - Compute topological wave layers via Kahn's algorithm (`waves <= participants.len()`, strictly bounded).
  - **Impossible cycle rejection:** If the dependency graph contains a cycle (e.g., two windows swapping overlapping rects with no free intermediate region), reject the transaction deterministically at pre-flight (`CycleConflict` / `NoSpace`) with zero window moves — never attempt an unsafe swap or unbounded retries.
  - **Single-wave fast path:** When the dependency graph has zero edges (all `Observe` updates and disjoint `MakeRoom` additions), all participants belong to Wave 0 and dispatch immediately in one wave.
  - **Wave dispatch:** Dispatch Wave `k` participants via `PendingMoveQueue` and wait for verified settlement of Wave `k` before dispatching Wave `k + 1`. Record every participant whose move was dispatched or settled across **any** wave in `mutated_participants`, paired with its verified pre-transaction state `(hwnd, identity_epoch, pre_tx_rect, pre_tx_show_state, pre_tx_accepted_envelope)`.
- **Atomic promotion & dependency-ordered compensating rollback across any wave:**
  - Promote `PendingApplySlot`, `PendingApplyAnchor`, `PendingApplyAnchorRemoval`, and updated `accepted_envelope` **only** when every required participant in the final wave settles cleanly for the current `(topology_gen, layout_generation, apply_epoch)`. Never report a group or anchor as applied if any participant fails.
  - **Partial failure in ANY wave:** If any participant in Wave 0, an intermediate wave, or the final wave fails (clamped past bounds, timed out, `GoneOrReplaced`, or `QueryFailure` exhausting retry budget):
    1. Immediately cancel all undispatched subsequent waves and transition the transaction to `RollingBack`.
    2. Compute a **dependency-ordered rollback plan** over `mutated_participants` (excluding `GoneOrReplaced` HWNDs and unresolved timed-out/`QueryFailure` HWNDs that remain in quarantine): build the reverse dependency graph (`u != v`, excluding permitted overlaps) where edge `u -> v` means `u`'s current observed rect intersects `v`'s verified pre-transaction rect, then dispatch **one** bounded compensating restore (`MoveKind::RollbackRestore`) per mutated participant in topological waves back to its verified pre-transaction state / prior `accepted_envelope` (falling back to safe vacate-first / quarantine preservation if a rollback cycle is induced by external movement).
    3. Skip writes for any `GoneOrReplaced` HWND; retain unresolved live ownership and quarantine for any timed-out or `QueryFailure` HWND; mark the failing slot `Blocked`/`Quarantined` without promoting pending Apply state.
  - Coalesce newer pending desired generations for the same group while waiting for conflicting in-flight/quarantined HWNDs to settle; late completions from superseded `(topology_gen, layout_generation, apply_epoch)` never resurrect cancelled state or promote stale anchors/slots.
- **Cross-mode transitions:** Converting a slot between `ScreenEdge` and `Relative` (or changing an anchor's matcher / `MakeRoom` ↔ `Observe` mode) executes as a clean detach → reclaim lifecycle; Stage 1 screen reservations and committed `applied_dock_anchors` entries are removed/replaced only once safe. Raw work-area changes trigger coordinated revalidation of primary-monitor `ScreenEdge` and relative groups under the bidirectional occupancy gate.

## 6. Win32 and Lifecycle Integration (`windows = 0.62`)

### DPI Awareness & Coordinate Integrity

- **Verified gap on `66d84a3`:** No application manifest or `build.rs` exists and `Win32_UI_HiDpi` is not yet enabled in `Cargo.toml`.
- **Manifest-based Per-Monitor V2 awareness (primary mechanism, zero new crates):**
  - Add an application manifest (`assets/screenlayout.manifest`) declaring `<dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>` per Microsoft's official recommendation for process default DPI awareness.
  - Embed the manifest into `screenlayout.exe` via a minimal `build.rs` passing MSVC linker arguments (`/MANIFEST:EMBED`, `/MANIFESTINPUT:...` guarded on `CARGO_CFG_TARGET_ENV == "msvc"`, zero external build crates).
- **Platform-wrapped effective thread context verification (`src/platform/win32/dpi.rs`):**
  - Keep **all** Win32 DPI API calls inside `src/platform/win32/dpi.rs` (zero direct Win32 calls in `src/bin/screenlayout.rs` or test binaries). Enable `Win32_UI_HiDpi` in `Cargo.toml` (feature flag only, zero new crates).
  - Expose `ensure_per_monitor_v2_awareness() -> DpiAwarenessStatus` which inspects the effective thread context via `GetThreadDpiAwarenessContext()` + `AreDpiAwarenessContextsEqual(..., DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)` (and `GetAwarenessFromDpiAwarenessContext`).
  - Only when a process/test harness is not already Per-Monitor V2 (e.g. `cargo test` E2E/benchmark runners without the app manifest) does the wrapper call `SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)` once, handle `ERROR_ACCESS_DENIED` gracefully, and re-verify the effective thread context via `GetThreadDpiAwarenessContext()`.
  - **Safe-failure DPI policy:** If effective Per-Monitor V2 context cannot be confirmed (e.g., locked down by a host process or compatibility policy), fail safely: record `DpiAwarenessStatus::Unverified` in runtime diagnostics and block mixed-DPI relative/multi-monitor positioning writes with an explicit diagnostic rather than silently issuing physical-coordinate `SetWindowPos` calls under virtualized DPI scaling.
- **No `GetDpiForMonitor` on per-monitor-aware threads:** Following Microsoft's official Win32 HiDPI guidance, remove all reliance on `GetDpiForMonitor` from per-monitor-aware threads (zero `GetDpiForMonitor` calls in monitor enumeration, `PendingMove`, solver, or picker). All window and monitor geometry stays strictly in physical virtual-screen coordinates using `GetMonitorInfoW` (`MONITORINFOEXW`), `DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS)`, and `GetWindowRect` border compensation. Cross-monitor settlement uses conservative monitor-change detection (`origin_monitor != target_monitor`) inside `PendingMove`'s bounded `60 ms` initial settle beat + existing `Settling` → `mover_delta` corrective retries (within the hard `600 ms` deadline / 3 attempts).

### Monitor Enumeration, Topology, Sleep & Session Lock/Unlock Recovery

- Use `MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL)` (explicit fallback policy, never silent primary substitution) and `GetMonitorInfoW` with `MONITORINFOEXW` (`cbSize = size_of::<MONITORINFOEXW>() as u32`) to read physical `rcWork`, `rcMonitor`, `dwFlags & MONITORINFOF_PRIMARY`, and `szDevice`.
- Call `EnumDisplayMonitors(None, None, ...)` **only** on initial topology snapshot, debounced `WM_DISPLAYCHANGE` / `WM_SETTINGCHANGE` / `WM_DPICHANGED` (already wired in `src/platform/native/overlay.rs:115–120` → `mark_work_area_changed()`), power resume / session unlock, or explicit user picker refresh. Filter invalid/zero-area pseudo-monitors. Zero timer-driven monitor polling when idle.
- **Independent suspend, session-lock, and topology-settling states:**
  - Handle `WM_POWERBROADCAST` (`PBT_APMSUSPEND`, `PBT_APMRESUMEAUTOMATIC`, `PBT_APMRESUMESUSPEND`) and `WM_WTSSESSION_CHANGE` (`WTS_SESSION_LOCK`, `WTS_SESSION_UNLOCK`, registered via `WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION)` and unregistered on teardown via `WTSUnRegisterSessionNotification` on `zoneflow-native`) in `overlay.rs`.
  - Track **three independent runtime states** in `DockRuntime` (never collapsed into one flag):
    1. `system_suspended: bool` — set `true` on `PBT_APMSUSPEND`; cleared on `PBT_APMRESUMEAUTOMATIC` or `PBT_APMRESUMESUSPEND`. Automatic wake (`PBT_APMRESUMEAUTOMATIC`) clears `system_suspended` only — it **never** clears `session_locked` because automatic wake does not imply user unlock.
    2. `session_locked: bool` — set `true` on `WTS_SESSION_LOCK`; cleared **only** on `WTS_SESSION_UNLOCK`.
    3. `topology_settling: Option<TopologySettleState>` — one-shot bounded debounce (`300 ms`) armed on `WM_DISPLAYCHANGE`, `WM_SETTINGCHANGE`, `WM_DPICHANGED`, `PBT_APMRESUMEAUTOMATIC`, `PBT_APMRESUMESUSPEND`, or `WTS_SESSION_UNLOCK`.
  - While `system_suspended || session_locked || topology_settling.is_some()`, pause new dock/reconcile dispatches and **preserve all existing ownership claims, `accepted_envelope`, committed `applied_dock_slots` / `applied_dock_anchors`, and pending/quarantined transactions** (never detach healthy slots or drop ownership due to transient lock/sleep display collapse).
- **Explicit recovery semantics (zero permanent polling, zero unresolved ownership leaks):**
  - **Expired transactions & unresolved async moves during suspend/lock (preserving `PendingMoveQueue` serialization):** If a `PendingMove` or `ActiveGroupTransaction` deadline elapses while `system_suspended || session_locked`, do **not** treat it as a hung-app timeout and do **not** release ownership. Transition it to `SuspendedPendingVerify` (preserving ownership, per-HWND `PendingMoveQueue` occupancy, and verified pre-transaction state). Once `!system_suspended && !session_locked` and the `300 ms` topology settle timer fires, advance `topology_gen: u64` and re-verify 5-field identity and live observed state — **never** redispatching a new move over an unresolved asynchronous `SetWindowPos` / `ShowWindowAsync` operation (which Windows may still execute):
    - `GoneOrReplaced`: release ownership cleanly and discard the unresolved entry.
    - `QueryFailure`: transition into `QuarantinedMove` under existing bounded quarantine policy (preserving ownership).
    - `ConfirmedSame` with an unresolved in-flight async move: first check whether the prior async request has already settled (`observed_state_matches` on target rect / visibility); if settled, close the prior `PendingMove` and only then enqueue any needed `topology_gen` reconciliation move. If **not** yet settled, preserve `PendingMoveQueue` serialization by extending one bounded post-resume observation window (or transitioning into `QuarantinedMove` if it still fails to settle) before allowing any new dispatch for that HWND.
  - **Stale generations & delayed completions:** Any completion or WinEvent tagged with a superseded `(topology_gen, layout_generation, apply_epoch)` never promotes Apply state or mutates committed geometry; if a delayed completion arrives for an owned/quarantined HWND, update only its verified observation and allow current-generation reconciliation to resolve it once the per-HWND queue slot is clear, without releasing unresolved ownership.
  - **`WTSRegisterSessionNotification` registration failure:** Surface a non-fatal degraded-session-notification status in runtime diagnostics, keep `session_locked = false` so docking is not permanently wedged, rely on `WM_POWERBROADCAST`, `WM_DISPLAYCHANGE`, and 5-field identity / monitor-availability checks on resume, and **never** fall back to periodic polling.
  - **Zero idle wakeups:** Once the single one-shot `300 ms` debounce timer fires and reconciliation settles, disarm the timer completely (0 wakeups while idle, locked, or suspended).

### WinEvent Hooks & Lifecycle (`src/platform/native/hooks.rs`)

- **Verified additions needed on `66d84a3`:**
  1. Add `EVENT_OBJECT_HIDE` (`0x8003`) to `reconcile_dock_hooks()` when `hooks_needed` is true, pre-filtered strictly against thread-local `DOCK_TRACKED_HWNDS` in `win_event_proc` (same zero-lock, store-only fast path as `EVENT_OBJECT_LOCATIONCHANGE`, adding zero overhead for untracked windows) so anchors hiding to tray (`SW_HIDE`) are detected immediately.
  2. Gate `EVENT_SYSTEM_MOVESIZESTART` on `self.dock_producer.hooks_needed || self.drag_snap.restore_unsnap_size` so Make-Room anchors reliably detect user drag/resize starts even when drag-unsnap is disabled.
  3. Add `DockLifecycleEvent::Hidden { hwnd, binding_epoch }` to `src/core/contracts/commands.rs`.
  4. Keep `EVENT_OBJECT_CLOAKED` (`0x8017`) / `EVENT_OBJECT_UNCLOAKED` (`0x8018`) / `DWMWA_CLOAKED` checks consistent: cloaked windows (virtual desktop switch or suspended UWP) are treated as temporarily unavailable/hidden rather than destroyed.
- Extend `DockNativeSyncSnapshot` tracked entries with lightweight role/epoch metadata (`TrackedRole::Companion | TrackedRole::AnchorObserve | TrackedRole::AnchorMakeRoom`) so `win_event_proc` remains store-only, zero-lock, zero-Win32-call, and preserves the exact `<= 4` global batch credit model and `>= 99%` coalescing budget.

### Visibility Following (`hide_with_target`) & Shutdown

- **Identity- and transaction-scoped visibility-follow tokens:**
  - Track ZoneFlow-induced minimization via a structured token on the companion slot runtime:
    `VisibilityFollowToken { hwnd: isize, identity_epoch: u64, anchor_id: String, anchor_visibility_gen: u64, follow_tx_id: u64, state: Minimizing | CancellingMinimize { cancelled_tx_id: u64 } | MinimizedByZoneFlow | Restoring }`.
  - **Pre-condition & manual-hide respect:** When a tracked anchor minimizes (`IsIconic`) or hides (`!IsWindowVisible` / cloaked), freeze its last valid geometry (never read iconic `-32000` coordinates) and increment `anchor_visibility_gen`. For each attached companion with `hide_with_target: true`, verify 5-field identity (`ConfirmedSame`) and check `observed.is_iconic == false && observed.is_visible == true`. If the companion is already manually minimized or hidden by the user, do **not** dispatch `MinimizeFollow` and do **not** mint a token (so ZoneFlow will never restore a user-hidden window when the anchor returns).
  - **Verified minimization settlement:** Mint the token in `Minimizing` state with `(hwnd, identity_epoch, anchor_visibility_gen, follow_tx_id)` and enqueue `MoveKind::MinimizeFollow` (`ShowWindowAsync(hwnd, SW_SHOWMINNOACTIVE)`). Advance to `MinimizedByZoneFlow` **only** when `PendingMove` / `QuarantinedMove` verifies `observed.is_iconic == true` for that exact `(hwnd, identity_epoch, follow_tx_id)`.
  - **Verified restoration settlement:** When the anchor returns (un-minimizes / shows, advancing `anchor_visibility_gen`), enqueue `MoveKind::RestoreFollow` (`ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE)` + verified `observed.is_iconic == false` + geometry reconciliation) **only** for companions whose token is `MinimizedByZoneFlow` with matching `(hwnd, identity_epoch)` and currently `observed.is_iconic == true`. Transition to `Restoring` and clear the token **only** after restoration and geometry verify cleanly.
  - **Programmatic-event isolation vs. manual override handling:**
    - Correlate incoming `EVENT_SYSTEM_MINIMIZESTART` / `EVENT_OBJECT_HIDE` / restore WinEvents for `(hwnd, identity_epoch)` against any active `Minimizing`, `CancellingMinimize`, or `Restoring` `follow_tx_id` (and in-flight `PendingMove` / `QuarantinedMove` of `MinimizeFollow` / `RestoreFollow`). Programmatic minimize/restore events caused by ZoneFlow's own in-flight `follow_tx_id` are treated as expected settlement signals — **never** as manual user overrides.
    - Only when no matching programmatic visibility transaction is in-flight for `(hwnd, identity_epoch)` (i.e., user manually restores a settled `MinimizedByZoneFlow` companion while the anchor is hidden, or user manually minimizes/hides a settled visible companion while the anchor is visible) does ZoneFlow immediately clear the token and record a per-`anchor_visibility_gen` manual-override guard so it never fights the user or restores a manually hidden window.
  - **Cancellation provenance, timeout, and late completion:**
    - *Cancellation while `Minimizing` is in-flight:* If the anchor returns before `MinimizeFollow` settles, do **not** discard the in-flight `follow_tx_id` under generic stale-completion rejection. Transition the token to `CancellingMinimize { cancelled_tx_id }` while preserving `(hwnd, identity_epoch, cancelled_tx_id)` provenance until verified settlement or quarantine resolution (preserving `PendingMoveQueue` serialization). If the delayed OS `SW_SHOWMINNOACTIVE` lands (`observed.is_iconic == true` on completion or WinEvent for that `(hwnd, identity_epoch, cancelled_tx_id)`), deterministically issue **one** bounded compensating `RestoreFollow`; once settled without minimizing (or after compensating `RestoreFollow` verifies), clear the token.
    - *Timeout / `QueryFailure`:* Move to bounded quarantine while retaining `(hwnd, identity_epoch, follow_tx_id)` / `CancellingMinimize` provenance; never blindly drop a pending `Minimizing` / `CancellingMinimize` token (which could strand a late-minimized window) and never write to a `GoneOrReplaced` HWND.
    - *Unrelated stale completions / HWND reuse:* Drop completions whose `(hwnd, identity_epoch, tx_id)` matches neither the active `follow_tx_id` nor an active `CancellingMinimize { cancelled_tx_id }`; discard the token immediately on `GoneOrReplaced`.
- **Anchor maximize policy (`on_anchor_maximize`):** When an anchor maximizes externally, slots configured with `YieldWhileMaximized` (default) pause following without fighting the user and resume automatically when the anchor un-maximizes; slots configured with `KeepDocked` remain docked against the maximized anchor frame (or report `NoSpace` if outside bounds).
- If the anchor closes (`Destroyed` + `GoneOrReplaced`), release the anchor binding and restore eligible companions per configured lifecycle.
- On explicit detach or app shutdown, clear verified ZoneFlow-induced minimization (`MinimizedByZoneFlow` / `CancellingMinimize` / settled `Minimizing`) when safe even if `restore_on_exit` is false (never restoring user-minimized windows). `restore_on_exit` covers both docked companions and `MakeRoom` targets using the existing shared bounded shutdown budget (`<= 1,500 ms` aggregate). `WINDOWPLACEMENT` workspace coordinates are never passed raw to `SetWindowPos`.

## 7. GUI, Interaction, and Persistence

- Extend existing `src/gui/dock/`, `src/gui/picker/`, `AppStore`, `CommandPayload`, and `StateSnapshot.dock` using `gpui-kit` and `ActiveTheme`. Zero separate UI stores, settings DBs, pickers, or tray subsystems.
- Add an **Anchor Groups** editor section (group name, target picker reusing `PickerState`, `Observe` / `MakeRoom` toggle, live anchor status & monitor badge, plus a collapsible `Advanced` drawer for `MakeRoom`-only `split_precedence` and `min_target_width_px` / `min_target_height_px`) and per-slot **Placement** controls:
  - **Primary UI:** Mode selector (`Screen Edge` | `App Anchor` | `Monitor`), Geometry selector (`Edge` | `Free`) with a **9-point visual grid preset** (all corners, edges, center) alongside editable `px`/`%` size & signed offset inputs, a **"Capture current position"** button (read-only capture of live observed visible frames for verified anchor + companion identities — or monitor work area — reusing the pure inverse geometry helper to populate Draft fields under `draft_rev` without touching Saved/Applied or moving windows), Destination selector (`Anchor Monitor` | `Any Work Area` | `Fixed Monitor`), `hide_with_target` toggle and `on_anchor_maximize` (`Yield while maximized` | `Keep docked`) selector (hidden for Monitor anchors), **Move Up / Move Down** slot reorder buttons for stacking order, and clear messaging that `reserve_space` applies only to `Screen Edge`.
  - **Collapsible `Advanced` drawer:** Per-axis `min_width_px` / `min_height_px` for `Relative` slots alongside existing Stage 1 advanced behavior toggles (keeps primary UI uncluttered).
  - Monitor list fetched on-demand via a worker command (`MonitorsList`), never enumerated per render; missing `Fixed` monitor displays a clear unavailable badge with an explicit **Reselect** action.
- **Live placement preview:** Render a compact scaled preview inside the Dock editor driven directly by the pure `src/core/dock/relative.rs` solver over a sample or live observed anchor rect — zero duplicate UI math. Show valid vs. blocked/collision rects; the 9-point grid and corner/edge presets write standard draft fields directly.
- **Commands & revision safety:** Extend revisioned `DockSlotPatchDto`, add `DockSlotReorder` (draft `Vec::swap` with existing `draft_rev` + Undo/Redo), add `DockCaptureCurrentPosition` (verifies live 5-field identities and `draft_rev`, preserves the slot's existing mode/side/relation/permissions, computes inverse `RelativeGeometry` in the slot's configured `Px`/`Percent` units, rejects non-representable positions cleanly with actionable error without mutating Draft, and patches Draft atomically without mutating Saved/Applied), and add `DockAnchorCreate` / `DockAnchorUpdate` / `DockAnchorDelete` (reject deleting an anchor still referenced by slots unless atomically reassigned). Keep `StateSnapshot.dock` runtime DTO compact (anchor status, resolved monitor, resolved rect, last error — no duplicated full config).
- **Drag-to-learn persistence:** On verified drag/resize completion (never per `LOCATIONCHANGE`), persist only the changed relative dimension/offset fields via the existing save-only path, converting pixels into the slot's configured `Px`/`Percent` units against the anchor's **original/accepted** extent. Preserve unrelated dirty draft edits and roll back cleanly on save failure.

## 8. Implementation Milestones (3 Batches, Mandatory Audit Gates)

### M1 — Headless Foundation (WP-1 to WP-3)
1. **WP-1 (`src/core/config/`):** Config v4 schema (`AppAnchorConfig`, `DockPlacement`, `RelativeGeometry`, `MonitorSelector`), strict validation (including explicit `MakeRoom` `EdgeRelation::Inside` + `EdgeSpan::Stretch` enforcement and rejecting `Monitor` + `Outside` / `Observe` + `EdgeRelation::Inside`), `migrate.rs:37` literal-3 fix + v4 branch, `io.rs` `.v3.backup` + v2 provenance preservation + future-schema read-only/refuse-write guard. Golden legacy parity tests + v2/v3/v4/future-schema tests.
2. **WP-2 (`src/core/dock/relative.rs`, `src/platform/win32/monitors.rs`):** Pure relative edge/free/make-room solver (explicitly separating monitor work-area containment from `App` anchor overlap) **and pure inverse geometry helpers** (shared by Capture Current Position, drag-to-learn, and coupled `MakeRoom` shared-border resize, preserving placement mode and `allow_overlap` permissions with `<= 1 px` roundtrip) with checked arithmetic and injectable monitor work-area inputs; isolated Win32 monitor helpers (`MonitorFromWindow`, `GetMonitorInfoW`/`MONITORINFOEXW`, `EnumDisplayMonitors`, zero `GetDpiForMonitor` calls). Exhaustive unit & table tests (negative coords, portrait, mixed px/%, monitor-relative `Free` with `allow_overlap: false`, `MakeRoom` `Inside`-only rejection, all sides/corners, signed offsets, multi-slot splits, inverse roundtrip + non-representable rejection, min/max, `NoSpace`, explicit overlap).
3. **WP-3 (`src/core/dock/ownership.rs`, `src/core/dock/queue.rs`, `src/api/dock/`, `src/api/state/`, `src/api/worker.rs`, `src/api/commands/`):** Typed `DockOwnerKey` ownership registry; `applied_dock_anchors` / `pending_apply_anchors` / `pending_apply_anchor_removals` committed & pending anchor authority integrated across `begin_dock_apply_epoch`, `applied_dock_config`, `effective_runtime_dock_config`, `matching_dock_config`, `reconcile_live_docks_for_config`, retry, reload, and runtime toggle paths; `MoveKind::MinimizeFollow`/`RestoreFollow` with identity- & transaction-scoped `VisibilityFollowToken` (including `CancellingMinimize` provenance and programmatic-event vs. manual-override separation) and conservative cross-monitor (`origin_monitor != target_monitor`) extended first-settle beat in `PendingMoveQueue` & `QuarantinedMove` (strictly within `600 ms` deadline / 3 attempts); bounded dependency-ordered `ActiveGroupTransaction` barrier (distinct-participant `u != v` graph excluding self-overlap and permitted overlaps, topological waves, cycle rejection, **bidirectional** `ScreenEdge` ↔ `Relative` pre-dispatch occupancy validation, dependency-ordered compensating rollback of every mutated participant across any wave, coupled `MakeRoom` shared-border resize re-solve); independent `system_suspended` / `session_locked` / `topology_settling` state machine with `SuspendedPendingVerify` serialization-preserving resume recovery (never redispatching over unresolved async moves); and deterministic headless production-path regressions for every invariant.

**M1 Exit:** All 6 CI gates green + headless production-path tests + independent source audit before M2.

### M2 — Native and Lifecycle Integration (WP-4 to WP-5)
4. **WP-4 (`Cargo.toml`, `build.rs`, `assets/screenlayout.manifest`, `src/platform/win32/dpi.rs`, `src/platform/native/`, `src/platform/win32/`):** Enable `Win32_UI_HiDpi` + `Win32_System_RemoteDesktop` (feature flags only, zero new crates); embed Per-Monitor V2 application manifest via `build.rs` (MSVC linker args, zero new crates); implement platform-wrapped `src/platform/win32/dpi.rs` effective thread context verification (`GetThreadDpiAwarenessContext` / `AreDpiAwarenessContextsEqual`, fallback `SetProcessDpiAwarenessContext` for unmanifested test runners, safe-failure gating when PMv2 cannot be verified, zero direct Win32 calls in `src/bin/screenlayout.rs`, zero `GetDpiForMonitor` on per-monitor-aware threads); `EVENT_OBJECT_HIDE` + `MOVESIZESTART` dock hook additions; role/epoch `DockNativeSyncSnapshot`; event-driven sleep (`WM_POWERBROADCAST`), session lock/unlock (`WM_WTSSESSION_CHANGE` via `WTSRegisterSessionNotification` with non-polling registration-failure fallback), bounded `300 ms` one-shot topology debounce (`topology_gen`) in `overlay.rs`; and bounded overflow reconciliation.
5. **WP-5 (`src/api/commands/`, `src/api/dock/`, `src/api/worker.rs`):** Full anchor/companion attach & match lifecycle under committed/pending anchor epoch authority, `DockCaptureCurrentPosition` command (5-field identity verification + mode/permission-preserving inverse geometry + revision-safe Draft patch), identity- and transaction-scoped `hide_with_target` follow/verify/programmatic-event-isolation/manual-override/`CancellingMinimize`-provenance/timeout/late-completion handling + `on_anchor_maximize`, Make-Room user drag/resize envelope learning and coupled shared-border resizing through the dependency-ordered barrier, independent sleep/lock/topology recovery (`SuspendedPendingVerify` preserving `PendingMoveQueue` serialization without redispatching over unresolved async moves, stale-generation suppression, ownership preservation), startup/reattach, bounded shutdown (including targets & verified ZoneFlow-minimized tokens), save-only learned geometry persistence, and bidirectional `ScreenEdge` ↔ `Relative` work-area/topology reconciliation across all command paths.

**M2 Exit:** All 6 CI gates + native Windows fixture smoke tests + deterministic lifecycle/stale-event/anchor-epoch/wave-rollback/bidirectional-occupancy/visibility-token/sleep-lock-serialization/dpi-safe-fail/cross-monitor/hung-window regressions + independent audit before GUI.

### M3 — GUI and Measured Live Windows 11 Acceptance (WP-6 to WP-7)
6. **WP-6 (`src/gui/dock/`, `src/gui/picker/`, `src/core/contracts/`):** GPUI Anchor Groups editor, per-slot placement & destination controls, 9-point grid preset, **Capture current position** button (showing clear feedback on non-representable position without silently changing mode/permissions), slot Up/Down reorder, pure-solver visual preview, on-demand monitor chooser, ambiguity/error banners, tray/hotkey parity, and `gui-test` interaction tests covering Capture Current Position (`draft_rev` guard + mode preservation), Save/Apply/Reload/runtime isolation, and stale-revision protection.
7. **WP-7 (`tests/dock_e2e_win32.rs`, `tests/dock_benchmarks.rs`, new Stage 2 ignored tests):** Live Windows 11 cross-process fixtures (Job Object `KILL_ON_JOB_CLOSE`, env-gated libtest child entry, isolated temp config) covering: Observe & MakeRoom dependency-ordered waves (excluding self-overlap & permitted overlaps) + dependency-ordered partial-failure rollback; bidirectional `ScreenEdge` ↔ `Relative` pre-dispatch occupancy enforcement; committed vs. pending anchor Apply/matcher-change/delete isolation; verified PMv2 effective thread context (plus safe-failure diagnostic test) & cross-monitor `PendingMove` settlement; independent suspend/lock/unlock/topology debounce recovery (including automatic wake while still locked & `SuspendedPendingVerify` serialization without redispatching over unresolved async moves); Capture Current Position roundtrip & non-representable rejection; coupled shared-border resizing; `hide_with_target` verified minimize/restore, programmatic-event vs. manual-hide separation, and `CancellingMinimize` provenance late-completion compensation; hung anchor/companion quarantine; and full benchmark comparison against the `66d84a3` baseline (including verifying zero idle wakeups after topology debounce).

**M3 Exit:** Exact SHA CI green, full live Windows 11 E2E & benchmark report, known limitations documented, independent audit sign-off. Stage 3 remains paused.

## 9. Acceptance Matrix (Mandatory)

| Area | Required Evidence |
| --- | --- |
| Legacy parity | v2/v3 migration with `.v2.backup`/`.v3.backup` provenance; future-schema write rejection; existing Stage 1 tests & identical legacy geometry; disabled docking zero-impact |
| Generic solver & geometry | All side/alignment/corner/free/overlay combinations, signed offsets, negative monitor origins, portrait, mixed px/%; monitor-relative `Free` with `allow_overlap: false` accepted (monitor containment != anchor overlap); `MakeRoom` `EdgeRelation::Inside` + `Stretch` enforced (`Outside`/`Length`/`Free` rejected); Capture Current Position inverse roundtrip (`<= 1 px`) preserving mode & `allow_overlap` + explicit rejection of non-representable rects; zero/NaN/overflow rejection, `NoSpace`, multi-companion same-side & all-edge `MakeRoom` splits (`TopBottomFirst` & `LeftRightFirst`) |
| Anchor epoch authority | Committed `applied_dock_anchors` isolated from `applied_dock_global` & unverified `pending_apply_anchors` / `pending_apply_anchor_removals`; failed/superseded Apply never promotes, deletes, or swaps a live anchor's matcher/mode; `applied_dock_config` / `effective_runtime_dock_config` / `matching_dock_config` consistency across match, retry, reload, runtime toggle, and reconcile |
| Ownership | Self/cycle/companion-as-anchor rejection, competing slots, same-process multi-window ambiguity, HWND reuse with PID/creation/path/class mismatch, atomic group claims, ownership preserved across suspend/lock/topology debounce, tiling blocked only for `Docked`/`ManagedTarget` (not `Observe` targets) |
| Transactions & rollback | Bounded dependency-ordered topological waves (`u != v` graph excluding self-overlap & permitted overlaps; 0-edge fast path + multi-wave ordering); impossible swap-cycle rejection at pre-flight with zero moves; **bidirectional** `ScreenEdge` ↔ `Relative` pre-dispatch occupancy coordination (including `ScreenEdge` relayout checking relative occupancy before dispatch); partial failure in Wave 0 or any later wave compensates **every** mutated participant in dependency-safe rollback waves to verified pre-transaction state / prior `accepted_envelope`; coupled `MakeRoom` shared-border resize through barrier (valid re-solve & invalid rollback); conservative cross-monitor extended first-settle beat within `600 ms` deadline; timeout/query-failure/quarantine; late-completion suppression; ScreenEdge ↔ Relative conversion |
| Visibility following | Identity- & transaction-scoped `VisibilityFollowToken`; verified `MinimizeFollow` (`is_iconic == true`) & `RestoreFollow` (`is_iconic == false` + geometry); already-hidden/user-minimized companions never minted or restored; programmatic minimize/restore events correlated with active `follow_tx_id` never misclassified as manual overrides; manual restore/minimize override clears token cleanly; anchor return during in-flight `Minimizing` transitions to `CancellingMinimize { cancelled_tx_id }` preserving provenance until settlement/quarantine so delayed OS minimize deterministically compensates once; timeout/quarantine & `GoneOrReplaced` late-completion safety; shutdown restores only verified ZoneFlow-minimized companions |
| Sleep / lock / topology | Independent `system_suspended`, `session_locked`, and `topology_settling` states; `PBT_APMRESUMEAUTOMATIC` clears `system_suspended` without unlocking `session_locked`; expired deadlines during suspend/lock enter `SuspendedPendingVerify` without dropping ownership or redispatching over unresolved async moves (`PendingMoveQueue` serialization & quarantine invariants preserved); `WTSRegisterSessionNotification` failure degrades gracefully without permanent polling; stale `topology_gen` / `apply_epoch` delayed completions suppressed; zero idle wakeups once `300 ms` debounce fires |
| Monitor / DPI | Manifest-based Per-Monitor V2 awareness (`assets/screenlayout.manifest` via `build.rs`, zero new crates) + platform-wrapped `GetThreadDpiAwarenessContext` verification (`src/platform/win32/dpi.rs`) with safe-failure gating when PMv2 is unavailable; zero `GetDpiForMonitor` calls on per-monitor-aware threads; negative x/y, mixed scaling (100%/150%/200%), cross-monitor `WM_DPICHANGED` conservative settlement & border compensation, portrait, taskbar/work-area change, disconnect/reconnect, missing `Fixed` selector suspension (no silent primary fallback), gap-spanning rejection. *Real multi-display/mixed-DPI hardware gate must be run on actual multi-monitor hardware/VM; if unavailable during dev, mark explicitly **Pending Hardware** — never pass on synthetic rects alone.* |
| GUI / State | All v4 fields editable, Capture Current Position (verified 5-field identity, `draft_rev` guard, mode/permission preservation, zero Saved/Applied mutation), 9-point grid preset, slot reorder, preview driven by pure solver, anchor & monitor pickers, ambiguity/error UX, stale-revision rejection, learned geometry preserves dirty edits, saved-only hotkey authority, GUI/tray/hotkey equivalence, save-failure rollback |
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
- **DPI awareness (Application Manifest + `Win32_UI_HiDpi` — feature flag addition only, zero new crates):** Manifest `<dpiAwareness>PerMonitorV2</dpiAwareness>` embedded via `build.rs` (`/MANIFEST:EMBED`, `/MANIFESTINPUT:...`); platform-wrapped `GetThreadDpiAwarenessContext`, `AreDpiAwarenessContextsEqual`, `GetAwarenessFromDpiAwarenessContext`, fallback `SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)` inside `src/platform/win32/dpi.rs` for unmanifested test runners; `DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS)` + `GetWindowRect` for physical border compensation. Zero `GetDpiForMonitor` calls on per-monitor-aware threads.
- **Non-blocking placement & visibility (`Win32_UI_WindowsAndMessaging`):** `SetWindowPos` (`SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE`), `ShowWindowAsync` (`SW_SHOWMINNOACTIVE` for non-activating minimize follow, `SW_SHOWNOACTIVATE` for non-activating restore follow), `GetWindowPlacement` / `SetWindowPlacement` (`WPF_ASYNCWINDOWPLACEMENT`, workspace coordinates kept distinct from screen coordinates), `IsIconic`, `IsWindowVisible`, `IsHungAppWindow`, `DWMWA_CLOAKED`.
- **Event-driven hooks, power & session notifications (`Win32_UI_Accessibility`, `Win32_UI_WindowsAndMessaging`, `Win32_System_RemoteDesktop` — feature flag addition only):** `SetWinEventHook` (`WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS`) for `EVENT_OBJECT_LOCATIONCHANGE`, `EVENT_OBJECT_DESTROY`, `EVENT_OBJECT_SHOW`, `EVENT_OBJECT_HIDE` (`0x8003`), `EVENT_SYSTEM_MOVESIZESTART`, `EVENT_SYSTEM_MOVESIZEEND`, `EVENT_SYSTEM_MINIMIZESTART..EVENT_SYSTEM_MINIMIZEEND`, plus `WM_DISPLAYCHANGE`, `WM_SETTINGCHANGE`, `WM_DPICHANGED`, `WM_POWERBROADCAST` (`PBT_APMSUSPEND`, `PBT_APMRESUMEAUTOMATIC`, `PBT_APMRESUMESUSPEND`), and `WM_WTSSESSION_CHANGE` (`WTS_SESSION_LOCK`, `WTS_SESSION_UNLOCK` via `WTSRegisterSessionNotification` / `WTSUnRegisterSessionNotification` with `NOTIFY_FOR_THIS_SESSION`) in `src/platform/native/overlay.rs`.
