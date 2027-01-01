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

The shipped ZoneFlow application remains **one `screenlayout.exe`**. Do not add a ZoneFlow helper executable, local server, service, extension, or second worker process.

WebView2 itself uses Microsoft-managed browser child processes. That is required by WebView2 and does not create another ZoneFlow application executable. Explain this distinction in release notes.

Use the **Evergreen WebView2 Runtime** already installed on the PC. The runtime is a separate Microsoft prerequisite and cannot honestly be packed into one small self-contained EXE. At startup, detect runtime availability and show a clear Microsoft install link if missing; never silently fall back to a different target. Do not bundle Fixed Version runtime files in the one-EXE release.

## 3. Architecture based on the existing code

The current application has one GUI binary, a GPUI main thread, one authoritative command worker, and a `zoneflow-native` thread that owns Win32 windows and pumps messages. Keep those boundaries:

- Keep GPUI on the existing main thread. It sends user intent through the existing command dispatcher.
- Host WebView2 on the existing `zoneflow-native` thread, which already owns ZoneFlow's Win32 windows and message loop. Initialize COM as STA on that thread before creating WebView2; uninitialize it after all WebView2 controllers and host windows are closed.
- Add a focused `src/platform/native/webview2.rs` module. It owns WebView2 COM interfaces and unsafe calls. The core, API state, and GUI must not call WebView2 COM directly.
- Extend the existing native message queue for create, navigate, reload, close, and status events. Keep the worker as the authority for application state. Do not add another worker or polling loop.
- Create one ordinary top-level host HWND per panel. Give each panel a stable configuration ID, but never persist HWND, PID, or process creation time. Recreate the HWND after restart and let the existing identity/attachment flow bind the new handle.
- Pass the host HWND through the existing window observation, identity verification, pending-move queue, and dock/tiling paths. Do not special-case WebView2 geometry in the solver and do not reparent foreign windows.

### WebView2 calls and threading contract

Use the documented WebView2 COM sequence: create/share an environment with `CreateCoreWebView2EnvironmentWithOptions`, create a controller for the host HWND with `CreateCoreWebView2Controller`, then navigate through `ICoreWebView2`. Set controller bounds from the host client rectangle on `WM_SIZE`, and release the controller before destroying the HWND. Keep all WebView2 interface calls and callbacks on the owning STA/message-pump thread. Never block that thread waiting for an async WebView2 callback.

The WebView2 COM API is Microsoft's API. Rust does not have a Microsoft-maintained first-party WebView2 SDK today. For the Rust projection, evaluate the small `webview2-com` binding against this repository's existing `windows = 0.62` toolchain before adding it. Confirm its license, MSVC link behavior, and current API coverage in the spike. Use only the official Microsoft WebView2 COM interfaces. Do not hand-roll COM vtables. The binding must not require shipping a separate loader DLL in the MSVC one-EXE build; if that check fails, stop and revise the dependency decision before implementation. The Evergreen Runtime remains separately installed.

## 4. Data and lifecycle contract

Keep three concepts separate: **launch choice**, **window identity**, and **placement**.

- Add a shared target choice for Zones and Dock slots: desktop app, browser URL, or Web panel ID. Preserve each feature's existing placement and behavior fields.
- Keep app matching separate from launch configuration. Desktop apps can be launched or attached using the existing match rules. Browser URLs use the existing URL launch path and do not claim precise tab identity. A Web panel is resolved by its stable panel ID to the currently live, fully verified ZoneFlow host window.
- Add a Web panel definition with stable ID, user-visible name, URL, enabled state, and profile key. Do not store runtime COM objects, HWNDs, PIDs, or cookies in config.
- Use one app-owned persistent WebView2 user data folder under the existing per-user ZoneFlow data directory. Start with one default profile shared by ZoneFlow Web panels, so login state persists and panels can share the same runtime/profile. Do not create one folder/environment per panel. Add named profiles only if a real account-separation requirement is confirmed; WebView2 supports profiles within one user data folder.
- Config migration must preserve all existing Zone and Dock behavior. If this adds persisted target fields, bump the current schema once and add an idempotent migration with a backup and future-schema write protection, following the existing config rules. Old configs must open and behave identically.
- Runtime states exposed to the UI: `Stopped`, `Starting`, `Ready`, `Navigating`, `Failed`, and `Closing`. Every async create/navigation completion must include the panel ID and generation so a late callback cannot revive a closed or replaced panel.
- Clean shutdown closes controllers, then host HWNDs, then the shared environment/UDF handles before the native thread exits. Startup failures must not strand the worker/native shutdown barrier.

## 5. Work packages

### WP-3A — Native host proof (no UI redesign)

Build the smallest real Windows 11 prototype behind a test-only or developer command. It creates a host HWND, initializes the WebView2 environment/controller asynchronously, loads a local test page, and exposes lifecycle status. Prove:

- WebView2 stays on the existing native thread and message pump without blocking GPUI or worker commands.
- The host has a stable, verified five-field `WindowIdentity` and is movable through the unchanged Stage 1/2 path.
- Move, resize, minimize, restore, close, app shutdown, and process restart leave no orphan host or controller.
- The same configured UDF preserves a test cookie across restart.
- Missing runtime and environment/controller failures produce clear errors.
- Release output is one ZoneFlow EXE; report WebView2 child processes separately.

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

A failed gate pauses the next package. Do not silently change the one-EXE contract, add another ZoneFlow process, or weaken existing docking identity/settlement guarantees.
