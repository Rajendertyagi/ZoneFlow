# ZoneFlow Stage 3 Plan — Web Panels and Shared Target Experience

**Status:** Plan only. No Stage 3 implementation is authorized by this document.
**Repository:** `Rajendertyagi/ZoneFlow`, current `main` source inspected before drafting.
**Prerequisite:** Keep Stage 3 implementation paused until the independent Stage 2 audit is approved. The existing Stage 2 plan still marks the two-monitor mixed-DPI hardware check as pending; record that limitation and do not claim hardware coverage until it is run.

## 1. Product result

ZoneFlow will offer three clear choices anywhere a Zone or Dock needs a target:

1. **Desktop app** — launch or attach to a normal Windows application.
2. **Browser URL** — open the URL in the user's default desktop browser. ZoneFlow does not promise to select a particular browser tab.
3. **Web panel** — show the URL in a persistent Microsoft Edge WebView2 window owned by ZoneFlow.

Zones and Docks share the target choices, labels, status messages, and inspector style. Their placement controls remain appropriate to each view. A Web panel is a normal ZoneFlow-owned top-level Win32 window, so Stage 1 tiling and Stage 2 docking continue to do all placement, resize, monitor, and visibility work. Do not build a second geometry engine.

## 2. Single-executable requirement

The release contains **one ZoneFlow executable file: `screenlayout.exe`**. Use that same executable in two modes: the normal ZoneFlow application and a `--web-panel-host` child mode. The child mode is a separate process instance, but it is not a second binary. It must skip the main app's single-instance lock and must not start GPUI, tray, hotkeys, or the main command worker.

Run one Web-panel host child process for all Web panels. This gives WebView2 its own STA message loop, outside `zoneflow-native`, while all panels share one WebView2 environment and user-data folder. The main ZoneFlow process can then see and manage the child-owned windows through the same Win32 observation and placement path it uses for other applications.

WebView2 also starts Microsoft-managed browser child processes. That is required and separate from ZoneFlow's one-EXE release. Explain both facts in release notes.

Use the **Evergreen WebView2 Runtime** already installed on the PC. The runtime is a separate Microsoft prerequisite and is not part of the one-`screenlayout.exe` deliverable. Check for it and show a clear Microsoft install link if missing; never silently fall back to a different target. Do not bundle Fixed Version runtime files in the one-EXE release.

## 3. Architecture based on the existing code

The current application has one GUI binary, a GPUI main thread, one authoritative command worker, and a `zoneflow-native` thread that owns the main app's Win32 windows and pumps messages. Keep those boundaries:

- Keep GPUI and the authoritative worker in the normal parent process. They send panel intents through the existing command dispatcher.
- Start the same `screenlayout.exe --web-panel-host` as one supervised child process when a Web panel is first needed. Dispatch this mode in `src/bin/screenlayout.rs` **before** `acquire_single_instance()`; it must not initialize the normal app, GPUI, tray, hotkeys, or a second worker.
- The child process owns a dedicated Web-panel STA thread/message loop and all Web-panel host HWNDs. Initialize COM as STA before WebView2 creation and uninitialize after all controllers and HWNDs close. Do not put WebView2 on the parent's `zoneflow-native` thread.
- This separation is required by the current source: parent WinEvent hooks use `WINEVENT_SKIPOWNPROCESS`, and window discovery/attachment rejects `pid == current_pid`. An in-process WebView window would be skipped. A child process has a distinct PID, so the parent can observe its HWND using the existing app-window path without weakening those exclusions.
- Give each panel a stable configuration ID and a unique, stable title/class marker. Never persist HWND, PID, or process creation time. The child reports live HWNDs to the parent; the parent captures and verifies the full five-field `WindowIdentity` before binding.
- Add a focused `src/platform/web_panel/` module for the child's host and WebView2 COM lifetime. Keep unsafe COM and Win32 hosting calls in `src/platform/`.
- Use one bounded, versioned local IPC channel between parent and child for create/navigate/reload/close and lifecycle results. Prove request timeouts, child crash handling, and shutdown ordering in the spike; do not block the parent's native hotkey/message loop waiting on WebView2.
- Route verified child HWNDs through existing observation, identity verification, pending-move queue, and dock/tiling paths. Do not special-case WebView2 geometry in the solver or reparent foreign windows.

### WebView2 calls and threading contract

Use the documented WebView2 COM sequence: create/share an environment with `CreateCoreWebView2EnvironmentWithOptions`, create a controller for the host HWND with `CreateCoreWebView2Controller`, then navigate through `ICoreWebView2`. Set controller bounds from the host client rectangle on `WM_SIZE`, and release the controller before destroying the HWND. Keep all WebView2 interface calls and callbacks on the owning STA/message-pump thread. Never block that thread waiting for an async WebView2 callback.

The WebView2 COM API is Microsoft's API. Rust does not have a Microsoft-maintained first-party WebView2 SDK today. Use the `webview2-com` Rust projection (`0.39.1` candidate) over Microsoft's COM API; its current `windows-core 0.62` basis matches ZoneFlow's `windows = 0.62` generation. It is a community binding, not a Microsoft product. Before accepting it, verify the exact locked crate graph, license, MSVC release link, and generated API coverage. Its MSVC path should statically link `WebView2LoaderStatic.lib`, so no `WebView2Loader.dll` is shipped. Prove that from the actual release artifact. Do not hand-roll COM vtables. Keep the Evergreen Runtime separately installed.

## 4. Data and lifecycle contract

Keep three concepts separate: **launch choice**, **window identity**, and **placement**.

- Add a shared target choice for Zones and Dock slots: desktop app, browser URL, or Web panel ID. Preserve each feature's existing placement and behavior fields.
- Keep app matching separate from launch configuration. Desktop apps can be launched or attached using the existing match rules. Browser URLs use the existing URL launch path and do not claim precise tab identity. A Web panel is resolved by its stable panel ID to the currently live, fully verified ZoneFlow host window.
- Add a Web panel definition with stable ID, user-visible name, URL, enabled state, and profile key. Do not store runtime COM objects, HWNDs, PIDs, or cookies in config.
- Use one app-owned persistent WebView2 user data folder under the existing per-user ZoneFlow data directory. The single child host owns one `CoreWebView2Environment` shared by all panels, with one default persistent profile. Do not create one environment or user-data folder per panel. Add named profiles only if a real account-separation requirement is confirmed; WebView2 supports multiple profiles under one user-data folder.
- Config migration must preserve all existing Zone and Dock behavior. If this adds persisted target fields, bump the current schema once and add an idempotent migration with a backup and future-schema write protection, following the existing config rules. Old configs must open and behave identically.
- Runtime states exposed to the UI: `Stopped`, `Starting`, `Ready`, `Navigating`, `Failed`, and `Closing`. Every async create/navigation completion must include the panel ID and generation so a late callback cannot revive a closed or replaced panel.
- Clean shutdown closes controllers, then host HWNDs, then the shared environment/UDF handles before the child host exits. The parent supervises child startup, unexpected exit, and bounded shutdown; failures must not strand the main worker/native shutdown barrier.

## 5. Work packages

### WP-3A — Native host proof (no UI redesign)

Build the smallest real Windows 11 prototype by adding a child mode to the existing `screenlayout.exe`. It creates one Web-panel host process with a dedicated STA/message loop, one shared WebView2 environment, and one or more ordinary top-level panel HWNDs. Load a local test page and expose lifecycle status. Prove:

- The main app's existing `WINEVENT_SKIPOWNPROCESS` and `pid == current_pid` filters still exclude its own windows while discovering the panel child HWNDs; no production guard is weakened.
- WebView2's async callbacks and slow page loads do not stall the parent's `zoneflow-native` hotkeys, tray, or WinEvent processing.
- Each panel has a stable ID and a full five-field identity that the parent freshly captures and verifies; its HWND moves through unchanged Stage 1/2 code.
- Parent/child IPC is versioned and bounded, handles launch races and child crashes, and cannot leave stale panel identities after restart.
- Move, resize, minimize, restore, close, app shutdown, and process restart leave no orphan host or controller.
- The shared UDF preserves a test cookie across restart and multiple panels use the same environment/profile.
- Missing runtime and environment/controller failures produce clear errors.
- Release output contains one ZoneFlow `screenlayout.exe` and no WebView2 loader DLL; report the required Evergreen Runtime and Microsoft runtime child processes separately.

Do not lock the shared target schema or begin the large UI pass until these checks pass.

### WP-3B — Shared target contract and persistence

Implement the shared target model, Web panel configuration, migration, commands, and runtime DTOs. Reuse the existing worker and native queue. Keep panel creation explicit and bounded; no background scan of arbitrary web windows. Add Browser URL handling through the existing default-browser launch route. Route Web panel windows through ordinary exact identity and placement paths.

### WP-3C — Consistent Zones and Docks UI

Use the same target selector, inspector layout, state labels, error messages, spacing, theme tokens, and Save/Apply behavior in Zones and Docks. Keep each center canvas purpose-built. Add panel name/URL editing, open/close/reload, and profile status. Do not put WebView2 controls inside GPUI; the Web panel is a separate native HWND managed by the existing engine.

### WP-3D — Final reliability and release check

Run the repository CI matrix plus focused Windows tests. Record cold creation time, steady idle CPU, private bytes, working set, and one/two/four-panel growth on the same Windows 11 machine and report methodology. Optimize only a measured regression. Verify the one-EXE packaging and missing-runtime user path. Re-run the pending Stage 2 multi-monitor/mixed-DPI hardware gate when suitable hardware is available; otherwise leave it clearly marked pending.

## 6. Required tests

- Pure tests: target conversion, migration, validation, stable panel-ID uniqueness, stale generation rejection, and old-config parity.
- Native Windows tests: environment/controller creation, asynchronous failure, resize synchronization, focus behavior, multiple panel IDs sharing one environment/UDF, cookie persistence across restart, and ordered shutdown.
- Dock/tiling integration: attach exact Web panel identity; move/resize through the normal pending-move queue; minimize/restore; detach/release; close panel while a move is pending; close/reopen with a new HWND and same panel ID.
- GUI tests: target selector for all three choices, runtime states and errors, dirty-draft/save/apply behavior, and identical target controls in Zones and Docks.
- Release checks: `cargo fmt --all -- --check`, both existing Clippy configurations, headless tests, `gui-test`, release build, and `cargo audit` using the repository's current CI workflow. Add no tests that depend on live third-party sites or credentials; use a local fixture page.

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
