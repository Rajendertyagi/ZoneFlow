# Independent ZoneFlow Dock Stage 0 source audit

**Verdict: NOT APPROVED — keep Stage 1 stopped.**

- Audit date: 2026-12-29 (IST).
- Repository: Rajendertyagi/ZoneFlow, branch `main`.
- Baseline before Stage 0: [09a5ca6](https://github.com/Rajendertyagi/ZoneFlow/commit/09a5ca6cb4d55d7f8a3b5405be92847392f14a7c).
- Audited source: [aae3c32](https://github.com/Rajendertyagi/ZoneFlow/commit/aae3c3262943aa1df08b736217ebd09b6c0aa2ba).
- Full scope: [baseline comparison](https://github.com/Rajendertyagi/ZoneFlow/compare/09a5ca6cb4d55d7f8a3b5405be92847392f14a7c...aae3c3262943aa1df08b736217ebd09b6c0aa2ba); four commits, 21 changed files, +3,232 / −172 lines. This is a cumulative audit, not just a review of the latest fixes.
- Contract: [docs/plans/zoneflow-dock-feature-plan.md:209](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/docs/plans/zoneflow-dock-feature-plan.md#L209), including exit gate, architecture, ownership, asynchronous operations and performance.
- Method: GitHub commit/tree/diff and exact-revision source retrieval (138 Rust/manifests/workflow/plan files); review of all changed files and cross-cutting call-site sweeps; Microsoft API documentation; CI jobs. No runtime measurements or independently executed Windows tests; GitHub CI results are distinguished below. Source was not modified; publication adds only this report.

## Executive assessment

The foundation is materially improved, with no new dependencies and no Stage 1 lifecycle/UI implementation prematurely added. Existing global Win32 tiling paths now consume centralized effective geometry and protected HWND exclusions. Reservation validation cannot be bypassed by omitting the actual visible rectangle. Timeout coalescing is a good direction. However, the timeout drain probe does not establish the guarantee its name and documentation assert, and ownership synchronization introduces an unbounded cross-window worker dependency. These are architectural foundation defects, not requests to implement Stage 1 early.

| Area | Assessment |
|---|---|
| Core/platform/API layering | Pass on reviewed boundaries |
| Effective work area and 480×320 floor | Pass for Stage 0 geometry; F4 admission requirement before activation |
| Ownership exclusions and mirror | Pass on path coverage; fail on concurrency (F2) |
| Async placement/restore primitives | Conditional; fail on completion/serialization (F1) |
| Identity capture | Pass as defensive process/window fingerprint; not proof of lifetime |
| Regression tests | CI passed; important contracts remain untested |
| Dependencies | Pass: zero new dependencies, no manifests/lockfile changes |
| Resource usage | No new permanent thread/poll loop; responsiveness not established |
| Stage 0 exit | Not approved |

## Findings

### F1 — P1 blocker: WM_NULL responsiveness is not proof of async queue drain

Evidence: [src/platform/win32/mover.rs:688](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/win32/mover.rs#L688)–715; [src/core/dock.rs:610](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/core/dock.rs#L610)–696; [src/platform/win32/tests.rs:1730](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/win32/tests.rs#L1730)–1753.

The queue now correctly quarantines timed-out HWNDs and coalesces later moves until `confirm_drained`. But the proposed proof is `SendMessageTimeoutW(WM_NULL, SMTO_ABORTIFHUNG | SMTO_NORMAL)` returning nonzero. A sent message can be serviced before previously posted messages/internal async work. Microsoft documents the message retrieval ordering and the fact that the timeout is ignored when the receiving window belongs to the same input queue. The return value establishes that the probe was handled, not that an earlier SetWindowPos/ShowWindowAsync/SetWindowPlacement operation was completed.

Failure scenario: an external window stops pumping after an async placement is submitted; placement times out; a conflicting restore/re-attach is coalesced. The window resumes, services the sent WM_NULL, but the earlier async request may still be outstanding. `confirm_drained` promotes the next operation and invalidates the per-HWND serialization guarantee. A stale operation can still affect position or z-order. The probe regression pauses/resumes a window with no asserted outstanding mutation, testing liveness only. The real cross-thread rollback test also describes WM_NULL as a drain barrier and checks a state that was initially non-topmost, so it cannot alone prove both placements applied in sequence.

Required correction (lean): do not present or use WM_NULL as a queue barrier. Keep unresolved mutation state quarantined until the outstanding operation is safely reconciled (or the verified original window identity ceases to exist). If completion cannot be reliably established for a third-party window, fail closed with a recoverable/degraded status rather than promoting conflicting work. Retain ownership until safe, and do not call a possibly synchronous probe on the authoritative worker as a latency guarantee. Prefer observed state and explicit reconciliation rather than a generic foreign-thread barrier, extra library, arbitrary sleep or unbounded retry. Stable visible geometry alone does not prove unrelated or delayed operations completed, especially for no-op geometry/z-order-only operations; document the limits and avoid unsafe promotion.

Regression gate: exercise a paused cross-thread target with actual outstanding async mutations; allow sent-message servicing independently of queued placement, establish that liveness cannot release quarantine, and assert final full state/ordering. Cover timeout → latest-wins enqueue → safe terminal state, window destruction/identity change, and repeated timeout. For restoration verify placement, show state, and topmost, not merely receipt of a request.

Official references:
- [PeekMessageW: sent/posted message processing order](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-peekmessagew)
- [SendMessageTimeoutW: timeout and same-queue behavior](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendmessagetimeoutw)
- [SetWindowPos: SWP_ASYNCWINDOWPOS input-queue condition](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowpos)

### F2 — P1 blocker: global ownership lock spans native mutations

Evidence: [src/platform/native/queue.rs:191](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/native/queue.rs#L191)–231; [src/platform/native/hooks.rs:579](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/native/hooks.rs#L579)–598; [src/platform/win32/mover.rs:424](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/win32/mover.rs#L424)–478; [src/api/state/mod.rs:209](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/api/state/mod.rs#L209)–220; [src/api/worker.rs:113](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/api/worker.rs#L113)–119; [src/platform/native/gesture.rs:209](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/native/gesture.rs#L209) and [src/platform/native/gesture.rs:290](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/native/gesture.rs#L290); [src/platform/native/tests/queue_tests.rs:250](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/native/tests/queue_tests.rs#L250)–304.

The read guard in `with_unprotected_window` prevents an ownership check-to-mutation race, but spans external Win32 operations. The existing drag-start restore can sleep repeatedly for up to 500 ms waiting for a minimized target, and performs synchronous Win32 operations. The worker synchronously acquires the global write lock when publishing protection. A native mutation on HWND A can therefore block the entire worker while it claims HWND B, even though the windows are independent. The concurrency test explicitly requires the writer to block; it demonstrates mutual exclusion, not the required worker responsiveness. Drag transparency is restored later outside the same guard, so a new claim may also interleave with the gesture cleanup.

Required correction: keep the protection snapshot independent of the overflow-prone native FIFO, but never hold a global shared lock across OS calls or waits. Use the smallest per-HWND in-progress marker/gate necessary: atomically begin a native mutation only if unprotected, release shared lock before the external operation, defer a conflicting same-HWND ownership claim while the native mutation/gesture cleanup is outstanding, and allow unrelated claims and commands to proceed. The worker must not wait on native/foreign-window execution. Account for cancellation, cleanup and identity loss; do not skip required transparency restoration or let it mutate newly-owned state unexpectedly.

Regression gate: pause a native mutation of A; verify the worker can process ordinary commands and claim B without waiting; claim A is safely deferred/retried until native mutation/cleanup is complete; no new native mutation starts after ownership is claimed. Retain overflow, startup and failed-command protection synchronization tests. Measure worker dispatch under contention against the plan's p99 target.

### F3 — P2: terminal queue operations need transaction identity

Evidence: [src/core/dock.rs:501](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/core/dock.rs#L501)–510, [src/core/dock.rs:652](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/core/dock.rs#L652)–696.

Verification checks tx_id, but `finish_active` removes active state using only HWND, and `confirm_drained` clears quarantine using only HWND. Neither enforces the identity of the specific in-flight/quarantined operation. A stale terminal signal could remove a newer active move or release a newer quarantine if a future caller mishandles an earlier event.

Before Stage 1 wires the coordinator, require matching generation/tx identity on terminal transitions (including quarantine identity), or enforce a single synchronous owner path that makes stale terminal events structurally impossible. Add stale completion, stale reconciliation and identity-loss tests. Fold into F1 rather than introducing another service.

### F4 — P2 Stage 1 admission gate: reservation must correspond to an actual dock strip

Evidence: [src/core/dock.rs:128](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/core/dock.rs#L128)–184, [src/api/state/mod.rs:258](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/api/state/mod.rs#L258)–271.

The required rectangle closes the earlier bypass: invalid sizes, insufficient remaining tiling floor and overlap are rejected. However, a nonempty off-screen rectangle or rectangle on the wrong edge can also be disjoint from the remaining tiling area. That is insufficient proof of a successfully landed dock and can create phantom reservation space if Stage 1 commits such a result. The current Stage 0 primitives are not wired to live docking.

At coordinator integration, validate actual visible bounds against the intended monitor/edge/strip and owned slot, not just absence of overlap. Maintain one committed reservation per slot with transactional replace/release; failed attach leaves effective area unchanged. Add actual off-screen, wrong-edge, duplicate slot, resize, monitor/work-area change and floor rejection tests. Do not implement the complete Stage 1 lifecycle as part of this audit.

## Full architectural and regression review

### Work area and tiling exclusion
- [src/api/state/mod.rs:186](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/api/state/mod.rs#L186)–203 centralizes raw/effective area and exposes a borrowed protected set. [src/core/dock.rs:79](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/core/dock.rs#L79)–118 performs bounded edge insets with no-reservation identity and a floor limited by the available OS area.
- Production sweep of direct `work_area()` calls finds the authoritative raw wrapper and two intentional native initialization uses: [src/platform/native/mod.rs:608](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/native/mod.rs#L608) physical overlay creation and [src/platform/native/mod.rs:682](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/native/mod.rs#L682) provisional startup zone seeding. Worker startup then publishes authoritative geometry. No dock reservations are active in Stage 0. Stage 1 must ensure first/live overlay state and OS work-area changes use authoritative effective zone rectangles.
- [src/platform/win32/apply.rs:507](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/win32/apply.rs#L507) through the retile, maximize, restore and cycle paths accept exclusions; [src/api/commands/auto_snap.rs:119](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/api/commands/auto_snap.rs#L119) and its assist/restore helpers apply protection. Both dock and managed target roles, including tentative claims, are included, not just final dock HWNDs.
- Native snapshot is separately synchronized rather than competing with the FIFO. Startup and dirty-gated backstop sync preserve coverage, including failed worker commands. The remaining F2 is about the scope of synchronization, not a reason to restore the overflow-prone message design.
- `DockOwnershipRegistry` caches protected HWNDs, maintains slot/role conflicts and provides constant-time membership (see [src/core/dock.rs:216](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/core/dock.rs#L216)). Keep this central registry; avoid parallel ownership truth sources. Stage 1 must own claim/commit/release and unsnap transfer in one coordinator with verified restoration.

### Win32 correctness
- [src/platform/win32/mover.rs:511](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/win32/mover.rs#L511)–599 adds hung check, ShowWindowAsync, DWM visible frame/outer compensation and asynchronous placement, preserving z-order when desired with SWP_NOZORDER and suppressing activation when requested. SWP_ASYNCWINDOWPOS is conditional on different input queues, not universal nonblocking execution; hung detection is a heuristic, not a guarantee. Verify return values as submission, not completed mutation.
- [src/platform/win32/mover.rs:603](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/win32/mover.rs#L603)–685 captures WINDOWPLACEMENT (initialized length), zoomed and topmost states; restores using WPF_ASYNCWINDOWPLACEMENT and explicitly restores original z-order band. Unconditional HWND_NOTOPMOST avoids stale pre-attach style reads. Partial failure after an earlier successful submission remains a coordinator responsibility: retain recovery state until resolved. F1 prevents treating the current probe as an acknowledgment.
- [src/platform/win32/matching.rs:475](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/win32/matching.rs#L475)–534 captures process creation time with limited process rights and closes the opened handle; verifies HWND/PID/creation time/path/class. This reduces PID reuse risk but cannot distinguish every same-process/same-class HWND recycling race; keep identity/lifecycle checks at dispatch and verification, invalidate on destruction, never guess ambiguous matches. No cross-process memory injection is needed.
- DPI, maximized/minimized, elevated/hung/same-input-queue windows, monitor topology and third-party minimum-size behavior require real Windows runtime acceptance later. The existing primary-monitor architecture is retained; this is not a claim of general multi-monitor docking support.

### Performance, dependencies and simplicity
- No Cargo.toml/Cargo.lock or CI workflow change in the cumulative diff; appropriate reuse of the existing Windows bindings and native infrastructure. No new dependency is justified for Stage 0/1. No new permanent background thread or periodic polling loop was added by Stage 0.
- Fast empty geometry path, cached protected set and dirty-gated snapshots are appropriate. Geometry recomputation on state-changing commands and extra native membership checks are modest costs, not measured zero overhead. Avoid cloning the protected set per window; do not add another subsystem for synchronization.
- F2 invalidates any unconditional worker latency claim. F1 invalidates calling an arbitrarily timed sent-message probe nonblocking. Measure rather than infer: geometry median under 5 µs, native event push median under 1 µs, 1,000-event drain under 200 µs and worker p99 under 5 ms as specified at [docs/plans/zoneflow-dock-feature-plan.md:245](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/docs/plans/zoneflow-dock-feature-plan.md#L245)–248; the location-change event lane targets apply when that future feature is integrated. No benchmark results or real desktop workload measurements were independently obtained.
- Stage 1 generic screen-edge docking should remain independent of app-specific integrations; no WebView, app SDK, async runtime or extra queue crate is needed to close F1/F2. Stage 3 browser packaging remains deferred; validate exact windows-webview/windows-window APIs and compatibility with the existing Windows bindings in a minimal compile/runtime spike before adopting them. Do not add them now.

## All changed files (cumulative coverage)

| File | Diff | Review focus |
|---|---:|---|
| [docs/plans/zoneflow-dock-feature-plan.md](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/docs/plans/zoneflow-dock-feature-plan.md) | +270/−0 | Stage boundary, requirements and acceptance criteria; clarify safe rollback. |
| [src/api/commands/actions.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/api/commands/actions.rs) | +49/−14 | Effective area and exclusion of protected windows from movement actions. |
| [src/api/commands/auto_snap.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/api/commands/auto_snap.rs) | +38/−6 | Auto-snap, assist candidate/occupancy, restore/consumed guards. |
| [src/api/commands/mod.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/api/commands/mod.rs) | +2/−2 | Command routing and effective-area use. |
| [src/api/commands/profiles.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/api/commands/profiles.rs) | +3/−2 | Profile geometry uses effective area. |
| [src/api/commands/tests/auto_snap_tests.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/api/commands/tests/auto_snap_tests.rs) | +118/−19 | Exclusion and protected-window regression coverage. |
| [src/api/state/mod.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/api/state/mod.rs) | +101/−2 | Authoritative area, registry and reservation gateway; F2, F4. |
| [src/api/state/tests.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/api/state/tests.rs) | +37/−0 | Geometry and state integration tests. |
| [src/api/worker.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/api/worker.rs) | +181/−9 | Startup/dirty protection sync and geometry mirroring; F2. |
| [src/core/dock.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/core/dock.rs) | +1260/−0 | Pure reservation, ownership and movement logic; F1, F3, F4. |
| [src/core/mod.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/core/mod.rs) | +1/−0 | Core module registration. |
| [src/platform/native/gesture.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/native/gesture.rs) | +77/−58 | Native drag filtering/style mutation; F2. |
| [src/platform/native/hooks.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/native/hooks.rs) | +40/−9 | Drag-start restore and native hook filtering; F2. |
| [src/platform/native/mod.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/native/mod.rs) | +5/−0 | Protection wiring; raw physical overlay geometry/startup seed. |
| [src/platform/native/queue.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/native/queue.rs) | +65/−2 | Out-of-band protection snapshot; F2. |
| [src/platform/native/tests/hooks_tests.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/native/tests/hooks_tests.rs) | +2/−0 | Native hook fixture coverage. |
| [src/platform/native/tests/queue_tests.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/native/tests/queue_tests.rs) | +93/−0 | Snapshot/overflow and concurrency tests; F2. |
| [src/platform/win32/apply.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/win32/apply.rs) | +85/−33 | Apply/retile/cycle/restore/maximize exclusions. |
| [src/platform/win32/matching.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/win32/matching.rs) | +118/−7 | Identity capture/validation and title/path matching. |
| [src/platform/win32/mover.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/win32/mover.rs) | +225/−5 | Async placement and restoration; F1, Win32 caveats. |
| [src/platform/win32/tests.rs](https://github.com/Rajendertyagi/ZoneFlow/blob/aae3c3262943aa1df08b736217ebd09b6c0aa2ba/src/platform/win32/tests.rs) | +462/−4 | Real-window and cross-thread tests; F1. |

## CI and testing evidence

[GitHub Actions run #120](https://github.com/Rajendertyagi/ZoneFlow/actions/runs/52453729377) at the audited source SHA was inspected through its job-step results. At the time of review:
- Formatting, Clippy (headless and GUI), Test (headless and GPUI), and security audit: **success**.
- Release build and upload: **success**; the workflow job concluded successfully. Test counts and local manual desktop checks were not independently verified for this revision.
- Existing regression suites include pure geometry/ownership/queue tests, state and auto-snap protection, native queue overflow and Win32 real-window coverage. The layer guard is included in the test workflow; no new forbidden dependency direction or platform unsafe code in core/API was identified.
- Green tests do not prove F1/F2: the relevant new tests currently verify responsiveness and writer blocking, respectively, not safe completion and nonblocking ownership coordination.
- No independent local Windows build, desktop exercise, latency benchmark, or manual acceptance run was performed. This is a source and CI audit, not a certified runtime test report.

## Stage boundaries and exit criteria

Stage 0 includes the foundations and no new packages. Stage 1's live attach/detach/rollback, persistence migration, GUI, undo/redo, shutdown recovery, actual reservation lifecycle and full Windows runtime acceptance are intentionally not implemented yet; Stage 2 Make-Room and Stage 3 web companion work are not part of this gate. Do not penalize their absence now and do not silently relax Stage 0 requirements in the plan.

Clarify plan rollback acceptance: releasing tentative ownership after a bounded timeout is not safe if mutation/restoration is still uncertain. No phantom committed reservation; preserve recovery ownership until the operation is safely reconciled or the original identity is gone. Amend the plan before live integration without introducing a second ownership authority.

**Mandatory before Stage 1:** close F1 and F2 structurally, cover F3 as part of the completion contract, update the tests to assert the intended invariants, verify CI for the exact replacement commit including release build, and independently re-audit the whole Stage 0 cumulative diff. Carry F4 into the Stage 1 admission gate before enabling any actual reservation; no live docking may bypass it. Confirm the no-dock behavior with targeted Windows regression checks; benchmark before claiming performance budgets. Preserve the dependency-free Stage 0 boundary.

**Final verdict: HOLD Stage 1.** No source changes authorized or performed by this audit. This decision applies to the pinned source revision, not to any subsequent changes.
