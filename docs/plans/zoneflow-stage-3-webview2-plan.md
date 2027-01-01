# ZoneFlow Stage 3 Plan — Web Panels and Shared Target Experience

**Status:** Plan only. No Stage 3 implementation is authorized by this document.
**Repository:** `Rajendertyagi/ZoneFlow`, current `main` source inspected before drafting.
**Prerequisite:** Stage 2 code (`M1`–`M3-C`, `e355343` / `920cabe`; CI `#53124092202` green) is approved, with the two-monitor mixed-DPI hardware check (`e2e_stage2_multimonitor_and_mixed_dpi_hardware_gate`) explicitly marked `PENDING_HARDWARE` on the single-monitor 96 DPI dev host. Record that limitation and do not claim mixed-DPI hardware coverage until it is run. Stage 3 implementation remains paused until this plan is approved.

## 1. Product result

ZoneFlow will offer three clear choices anywhere a Zone or Dock needs a target:

1. **Desktop app** — launch or attach to a normal Windows application.
2. **Browser URL** — open the URL in the user's default desktop browser. ZoneFlow does not promise to select a particular browser tab.
3. **Web panel** — show the URL in a persistent Microsoft Edge WebView2 window owned by ZoneFlow.

Zones and Docks share the target choices, labels, status messages, and inspector style. Their placement controls remain appropriate to each view. A Web panel is a normal ZoneFlow-owned top-level Win32 window, so Stage 1 tiling and Stage 2 docking continue to do all placement, resize, monitor, and visibility work. Do not build a second geometry engine.

## 2. Single-executable requirement

The release contains **one ZoneFlow executable file: `screenlayout.exe`**. Use that same executable in two modes: the normal ZoneFlow application and a `--web-panel-host` child mode. The child mode is a separate process instance, but it is not a second binary. It must skip the main app's single-instance lock and must not start GPUI, tray, hotkeys, or the main command worker.

Run one Web-panel host child process for all Web panels. The child process's **main thread** serves directly as the WebView2 STA/message-pump thread (do not add another UI thread inside the child), keeping WebView2 outside the parent's `zoneflow-native` thread while all panels share one WebView2 environment and user-data folder. The main ZoneFlow process can then see and manage the child-owned windows through the same Win32 observation and placement path it uses for other applications.

WebView2 also starts Microsoft-managed browser child processes. That is required and separate from ZoneFlow's one-EXE release. Explain both facts in release notes.

Use the **Evergreen WebView2 Runtime** already installed on the PC. The runtime is a separate Microsoft prerequisite and is not part of the one-`screenlayout.exe` deliverable. Note that `GetAvailableCoreWebView2BrowserVersionString` can report non-stable/preview Edge channels (Beta/Dev/Canary) when present, so treat it as diagnostic only (freeing the returned string with `CoTaskMemFree` if calling the raw API) and **not** as proof that the required Evergreen Runtime is installed. Make **stable-only environment creation** (`CreateCoreWebView2EnvironmentWithOptions` configured for the stable Evergreen channel, without enabling preview channels) the deciding Evergreen availability check, and show a clear Microsoft install link if unavailable; never silently fall back to a different target. Do not bundle Fixed Version runtime files in the one-EXE release.

## 3. Architecture based on the existing code

The current application has one GUI binary, a GPUI main thread, one authoritative command worker, and a `zoneflow-native` thread that owns the main app's Win32 windows and pumps messages. Keep those boundaries:

- Keep GPUI and the authoritative worker in the normal parent process. They send panel intents through the existing command dispatcher.
- Start the same `screenlayout.exe --web-panel-host` as one supervised child process when a Web panel is first needed, assigned to a Windows Job Object (`CreateJobObjectW` + `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, already enabled in `Cargo.toml`) for crash cleanup. Enforce a **parent/child startup handshake** (e.g., waiting for an explicit parent-assigned-to-job signal or spawning suspended until `AssignProcessToJobObject` succeeds) so `--web-panel-host` **cannot** create any host windows or WebView2 browser processes until the parent has confirmed Job Object assignment. Dispatch this mode in `src/bin/screenlayout.rs` **before** `acquire_single_instance()` via a safe platform entry point (`screenlayout::platform::web_panel::run_host_process(...)`, keeping zero `unsafe` in `src/bin/screenlayout.rs`), which calls `ensure_per_monitor_v2_awareness()` before creating any host HWND or WebView2 environment; it must not initialize the normal app, GPUI, tray, hotkeys, or a second worker.
- The child process's **main thread** is the WebView2 STA/message-pump thread and owns all Web-panel host HWNDs (do not spawn an extra UI thread inside the child). Initialize COM on that main thread with `CoInitializeEx(None, COINIT_APARTMENTTHREADED)` before WebView2 creation and call `CoUninitialize()` after all controllers and HWNDs close. Do not put WebView2 on the parent's `zoneflow-native` thread.
- This separation is required by the current source: parent WinEvent hooks use `WINEVENT_SKIPOWNPROCESS`, and window discovery/attachment rejects `pid == current_pid`. An in-process WebView window would be skipped. A child process has a distinct PID, so the parent can observe its HWND using the existing app-window path without weakening those exclusions.
- Give each panel a stable configuration ID and monotonic generation, hosted in a fixed ZoneFlow host window class (e.g., `ZoneFlowWebPanelHost`). Never use mutable webpage titles as identity, and never persist HWND, PID, or process creation time. The child authoritatively maps `(panel_id, generation)` to its live HWND over IPC; the parent then captures and verifies the complete five-field `WindowIdentity` (`hwnd`, `pid == child_pid`, `process_creation_time`, `exe_path_normalized`, `class_name` via `capture_window_identity` in `src/platform/win32/matching.rs`) before binding.
- Add a focused `src/platform/web_panel/` module for the child's host and WebView2 COM lifetime. Gate the WebView2 binding behind GUI/Windows Cargo features so `cargo test --no-default-features` stays WebView2-free, and preserve `tests/layer_boundaries.rs` (both `ALLOWED_IMPORT_VIOLATIONS` and `ALLOWED_UNSAFE_OUTSIDE_PLATFORM` remain empty `&[]`): `src/platform/web_panel/` may import only `crate::core::*` (never `api` or `gui`), `src/gui/` may never import `platform`, and all `unsafe` COM/Win32 code stays strictly inside `src/platform/`.
- Use one bounded, versioned local IPC channel between parent and child for create/navigate/reload/close and lifecycle results. Prove request timeouts, child crash handling, and shutdown ordering in the spike; do not block the parent's native hotkey/message loop waiting on WebView2.
- Route verified child HWNDs through existing observation, identity verification, pending-move queue, and dock/tiling paths. Do not special-case WebView2 geometry in the solver or reparent foreign windows.

### WebView2 calls and threading contract

Use the documented WebView2 COM sequence on the child process's main STA thread (`CoInitializeEx(None, COINIT_APARTMENTTHREADED)` ... `CoUninitialize()`): optionally query `GetAvailableCoreWebView2BrowserVersionString` for diagnostics only (recognizing it can report preview Edge channels, and freeing the returned string with `CoTaskMemFree` if calling the raw API), use **stable-only `CreateCoreWebView2EnvironmentWithOptions`** as the deciding Evergreen Runtime availability check and shared environment creation step, create a controller for the host HWND with `CreateCoreWebView2Controller`, then navigate through `ICoreWebView2`. Synchronize the controller with host window lifecycle: call `put_Bounds` from the host client rectangle on `WM_SIZE` (skipping bounds updates when minimized or zero-sized), call `NotifyParentWindowPositionChanged` on host moves (`WM_MOVE` / `WM_MOVING`), update rasterization scale (`put_RasterizationScale` via `ICoreWebView2Controller3`) and bounds on host DPI changes (`WM_DPICHANGED`), keep `put_IsVisible` in sync when the host is hidden, minimized, or restored, and call `Close()` to release the controller before destroying the HWND. Keep all WebView2 interface calls and callbacks on that owning main STA/message-pump thread, and never block it waiting for an async WebView2 callback.

The WebView2 COM API is Microsoft's API. Rust does not have a Microsoft-maintained first-party WebView2 SDK today. Use the `webview2-com` Rust projection (`0.39.1` candidate) over Microsoft's COM API, gated behind GUI/Windows Cargo features so headless `cargo test --no-default-features` stays clean; its current `windows-core 0.62` basis matches ZoneFlow's `windows = 0.62` generation. It is a community binding, not a Microsoft product. Before accepting it, verify the exact locked crate graph, license, MSVC release link, and generated API coverage. Its MSVC path should statically link `WebView2LoaderStatic.lib`, so no `WebView2Loader.dll` is shipped. Prove that from the actual release artifact. Do not hand-roll COM vtables. Keep the Evergreen Runtime separately installed.

## 4. Data and lifecycle contract

Keep three concepts separate: **launch choice**, **window identity**, and **placement**.

- Define **one canonical target model** shared by Zones and Dock slots: desktop app, browser URL, or Web panel ID. Migrate legacy Zone target fields (`exe`, `path`, `launcher_path`, `launch_mode`, `title_match`, `url`, `tab_behavior` in `src/core/config/schema.rs`) and Dock slot target fields into this single canonical target model so all existing behavior is preserved—**without** retaining duplicate legacy target fields alongside the new target model where they could disagree. Preserve each feature's non-target placement and behavior fields identically.
- Keep app matching separate from launch configuration. Desktop apps can be launched or attached using the existing match rules. Browser URLs use the existing URL launch path and do not claim precise tab identity. A Web panel is resolved by its stable panel ID to the currently live, fully verified ZoneFlow host window.
- Add a Web panel definition with stable ID, user-visible name, URL, enabled state, and profile key. Do not store runtime COM objects, HWNDs, PIDs, or cookies in config.
- Because `src/core/config/io.rs` stores `ScreenLayout.json` (and `src/bin/screenlayout.rs` writes `zoneflow.log`) portably beside `screenlayout.exe` with no existing per-user data directory, use `%LOCALAPPDATA%\ZoneFlow\WebView2` explicitly as the default app-owned persistent WebView2 user data folder (writable even under read-only install folders, keeping Chromium caches out of the portable directory and off network drives), plus an explicit `--udf <path>` CLI override for isolated automated tests. The single child host owns one `CoreWebView2Environment` shared by all panels, with one default persistent profile. Do not create one environment or user-data folder per panel. Add named profiles only if a real account-separation requirement is confirmed; WebView2 supports multiple profiles under one user-data folder.
- Config migration must preserve all existing Zone and Dock behavior without duplicate target authority. When WP-3B introduces the canonical target model, bump `SCHEMA_VERSION` once (`4 -> 5` in `src/core/config/schema.rs`), migrate legacy Zone and Dock target fields into the single canonical target representation (removing duplicate legacy target fields from the v5 persisted schema), and add an idempotent migration with `.v4.backup` provenance and `future_schema_readonly` write protection in `src/core/config/io.rs`. Old configs must open and behave identically.
- Runtime states exposed to the UI: `Stopped`, `Starting`, `Ready`, `Navigating`, `Failed`, and `Closing`. Every async create/navigation completion must include the panel ID and generation so a late callback cannot revive a closed or replaced panel.
- Clean shutdown follows the exact barrier order in `src/bin/screenlayout.rs`: the command `worker` completes `run_shutdown_release` first, then the parent supervisor sends a bounded graceful IPC shutdown to `--web-panel-host` (child closes controllers via `Close()`, destroys host HWNDs, releases the shared environment/UDF handles, and calls `CoUninitialize()` before exiting), and finally the parent closes the Job Object handle (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), which also guarantees crash cleanup if the parent terminates unexpectedly. Child shutdown failures or timeouts must never strand the 15 s worker or 5 s native join barriers.

## 5. Work packages

### WP-3A — Native host proof (no UI redesign)

Build the smallest real Windows 11 prototype by adding a `--web-panel-host` child mode to the existing `screenlayout.exe`. It runs one supervised Web-panel host child process whose main thread is the WebView2 STA/message-pump thread, sharing one WebView2 environment and hosting one or more ordinary top-level panel HWNDs. Load a local test page and expose lifecycle status. Prove:

- The main app's existing `WINEVENT_SKIPOWNPROCESS` and `pid == current_pid` filters still exclude its own windows while discovering the panel child HWNDs; no production guard is weakened.
- WebView2's async callbacks and slow page loads do not stall the parent's `zoneflow-native` hotkeys, tray, or WinEvent processing.
- Each panel has a stable ID and a full five-field identity that the parent freshly captures and verifies; its HWND moves through unchanged Stage 1/2 code.
- Parent/child IPC is versioned and bounded, handles launch races and child crashes, and cannot leave stale panel identities after restart.
- Startup handshake guarantees `--web-panel-host` creates no host windows or WebView2 processes until assigned to the parent's Job Object; move (`NotifyParentWindowPositionChanged`), resize (`put_Bounds`, skipped when minimized/zero-sized), DPI change (`WM_DPICHANGED` / `put_RasterizationScale`), hide/minimize/restore (`put_IsVisible`), close, app shutdown, and process restart leave no orphan host or controller; include a live Windows crash-cleanup test verifying that closing the parent's Job Object terminates `--web-panel-host` and testing whether its WebView2 browser child processes are also terminated.
- The shared UDF preserves a test cookie across restart and multiple panels use the same environment/profile.
- Missing runtime and environment/controller failures produce clear errors.
- Release output contains one ZoneFlow `screenlayout.exe` and no WebView2 loader DLL; report the required Evergreen Runtime and Microsoft runtime child processes separately.

Do not lock the shared target schema or begin the large UI pass until these checks pass.

### WP-3B — Shared target contract and persistence

Implement the shared target model, Web panel configuration, migration, commands, and runtime DTOs. Reuse the existing worker and native queue. Keep panel creation explicit and bounded; no background scan of arbitrary web windows. Add Browser URL handling through the existing default-browser launch route. Route Web panel windows through ordinary exact identity and placement paths.

### WP-3C — Consistent Zones and Docks UI

Use the same target selector, inspector layout, state labels, error messages, spacing, theme tokens, and Save/Apply behavior in Zones and Docks. Keep each center canvas purpose-built. Add panel name/URL editing, open/close/reload, and profile status. Do not put WebView2 controls inside GPUI; the Web panel is a separate native HWND managed by the existing engine.

### WP-3D — Final reliability and release check

Run the repository CI matrix plus focused Windows tests. Record cold creation time, steady idle CPU, private bytes, working set, and one/two/four-panel growth on the same Windows 11 machine and report methodology. Optimize only a measured regression. Verify the one-EXE packaging and missing-runtime user path. Run the mixed-DPI WebView2 move/DPI-change test and re-run the pending Stage 2 multi-monitor/mixed-DPI hardware gate when suitable mixed-DPI hardware is available; otherwise leave real multi-monitor hardware coverage explicitly marked `PENDING_HARDWARE`.

## 6. Required tests

- Pure tests: target conversion, migration, validation, stable panel-ID uniqueness, stale generation rejection, and old-config parity.
- Native Windows tests: Job Object startup handshake (verifying no windows or WebView2 processes are created before Job assignment), stable-only Evergreen environment/controller creation, asynchronous failure, move/resize/visibility synchronization, mixed-DPI WebView2 test covering DPI-change (`WM_DPICHANGED`) and rasterization-scale (`put_RasterizationScale`) behavior (leaving real multi-monitor hardware coverage explicitly marked `PENDING_HARDWARE` if a mixed-DPI monitor setup is unavailable), focus behavior, multiple panel IDs sharing one environment/UDF, cookie persistence across restart, ordered shutdown, and Job Object crash cleanup (verifying whether WebView2 child processes terminate alongside `--web-panel-host`).
- Dock/tiling integration: attach exact Web panel identity (authoritative `(panel_id, generation)` → HWND + verified 5-field `WindowIdentity`, unaffected by webpage title changes); move/resize through the normal pending-move queue; minimize/restore; detach/release; close panel while a move is pending; close/reopen with a new HWND and same panel ID.
- GUI tests: target selector for all three choices, runtime states and errors, dirty-draft/save/apply behavior, and identical target controls in Zones and Docks.
- Release checks (matching `.github/workflows/ci.yml`): `cargo fmt --check`, `cargo clippy --no-default-features --all-targets -- -D warnings`, `cargo clippy --features gui --all-targets -- -D warnings`, headless `cargo test --no-default-features` (WebView2-free), `cargo test --features gui-test`, `cargo build --release --bin screenlayout`, and `cargo audit` (present in CI with `continue-on-error: true` as an advisory, non-blocking check). Add no tests that depend on live third-party sites or credentials; use a local fixture page.

## 7. Explicit non-goals for the first release

- Browser extensions or exact tab selection in Chrome/Edge/Brave.
- Copying or sharing cookies with the user's normal browser profile.
- A WebView2-specific layout/docking engine.
- Bundling the Evergreen or Fixed Version runtime into the EXE.
- Arbitrary host-to-page native scripting bridge, injected JavaScript, or automatic sign-in.
- Multi-profile UI until a concrete need justifies it.
- Unmeasured optimization work.

## 8. Approval gates

1. Stage 2 independent audit approval (hardware item may remain explicitly pending).
2. WP-3A API/binding compatibility and one-EXE build proof.
3. WP-3A lifecycle, identity, persistence, and docking proof.
4. WP-3B migration and old-config parity tests.
5. WP-3C headless GUI regressions.
6. WP-3D CI and Windows evidence review before release.

A failed gate pauses the next package. Keep one distributable `screenlayout.exe`; the supervised child mode must use that same file. Do not add a second ZoneFlow binary, or weaken existing docking identity/settlement guarantees.
