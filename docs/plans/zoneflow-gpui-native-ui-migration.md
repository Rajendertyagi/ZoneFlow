# ZoneFlow native GPUI UI migration plan

**Status:** v12, final. All six phases implemented; Phase 6 (web-stack retirement) audited with APPROVE WITH CHANGES and the remaining doc/manual items addressed.
**Scope:** replace the Svelte editor with a native GPUI window, keeping the Rust backend.
**Verified against:** Rust 1.100.1, `gpui-kit 0.12.0` (pins `gpui-pre 0.3.15`), `gpui-component 0.12.0`, `gpui-base 0.12.0`, `gpui-kit-assets 0.12.0`, `global-hotkey 0.11`, `tray-icon 0.28`, `windows 0.62`.

---

## 1. Goal, motivation and non-goals

### Goal

A **single native product binary** for ZoneFlow: one GPUI window with the four editor views,
the three-pane canvas editor, inspector, app picker, wizard and profile management, plus the
tray, global hotkeys, drag-to-snap overlay and the authoritative worker in the same process.

At parity the legacy web stack is **deleted**: `frontend/`, `dist/`, `src/web/`, `src/browser.rs`,
`api/routes.rs`, `api/events.rs`, the Axum HTTP/SSE server, the embedded assets and the Svelte UI.
No permanent dual UI, no permanent fallback, no web runtime.

### Why GPUI (recorded so the choice can be re-examined)

The requirement is a desktop editor. GPUI is the mature GPU-accelerated Rust UI framework with a
styled component ecosystem (`gpui-kit`), and the backend is already Rust.

| Option | Strength | Cost |
|---|---|---|
| **GPUI + gpui-kit** | Native, no web runtime, Rust-first, styled components, spiked | Pre-1.0, Windows least mature, custom canvas |
| **WebView2 + existing Svelte** | 1–2 weeks, exact parity | WebView2 runtime, ~100 MB+ memory, still a web UI |
| **egui** | Fast compiles, easy canvas | Forms/dialogs/tables hand-rolled; already removed here |
| **Slint** | Declarative forms | Custom drag/snap canvas fights layout |

GPUI is justified if the goal is a native, polished, web-runtime-free editor. If "a native
window" were the only requirement, WebView2 would be cheaper. The project has chosen GPUI.

### Non-goals

- No engine/config/hotkey/zone-math changes.
- No `windows` crate major upgrade.
- No multi-monitor work.
- No `gpui-fast` during migration (revisit after parity with benchmarks).
- No true hide-window (GPUI has none); minimize is destroy + recreate, documented.
- No dual UI in the end state. During development the Svelte app remains runnable from the
  legacy binary as scaffolding only; it is deleted at the parity gate.

---

## 2. Verified facts

### 2.1 GPUI

- `Application::run` blocks for the app's lifetime and owns the main thread; `App` must be
  constructed on it. On Windows the loop is `GetMessageW`/`TranslateMessage`/`DispatchMessageW`.
- `App`, `Context`, `AsyncApp`, `AsyncWindowContext`, `ForegroundExecutor` are `!Send`; foreign
  threads bridge through a `Send` channel into a GPUI task (or `SendForegroundExecutor`).
- Quit: `cx.quit()` in GPUI code; `cx.update(|app| app.quit())` from an `AsyncApp` task.
- Executors accept any `Future`; `tokio::sync` channels work without a tokio reactor.
  `tokio::time` does **not** (no reactor in GPUI tasks).
- **`QuitMode` defaults to quit-on-last-window on Windows** → use `QuitMode::Explicit`.
- Close is vetoable with `Window::on_window_should_close -> bool`.
- **No hide/show.** `minimize_window` = taskbar minimize; `remove_window` destroys;
  `activate_window` restores/focuses.
- COM: GPUI's Windows backend initializes COM on its STA file-dialog threads; do not assume a
  main-thread apartment. Keep COM work off the GPUI thread.
- GPUI's Windows platform crate uses **`windows 0.62`**, the same major as this project.
- `ShutdownHandle` is `Send + Sync`.
- Tests need `test-support`. The Windows headless renderer is `None`, so interaction tests use
  `TestAppContext`/`VisualTestContext`; pure logic is tested elsewhere.
- Used components: `resizable`, `sidebar`, `list`, `searchable_list`, `input`, `select`, `switch`,
  `slider`, `color_picker`, `dialog`, `notification`, `menu`, `tooltip`, `kbd`, `tab`, `toolbar`,
  `form`, `setting`, `theme`, `scroll`, `virtual_list`, `TitleBar`, `Root`.
- Assets: `gpui_kit::assets::Assets` (default Lucide subset; `AllAssets` unused).

### 2.2 Current ZoneFlow threads (legacy binary)

| Thread | Owns | Blocks on |
|---|---|---|
| main | `NativeLoop`, tray, hotkeys, overlay, hidden window, clipboard, `System` | `MsgWaitForMultipleObjectsEx` |
| `zoneflow-http` | tokio current_thread, Axum, SSE | `axum::serve` |
| `zoneflow-worker` | authoritative `Inner`, history, config | `cmd_rx.recv()` |

- `NativeLoop` is `!Send`; construct, run and finish on one thread.
- Tray, hotkeys, hidden window, overlay, clipboard, `MessageBoxW` are pump-affine.
- `ShutdownHandle::trigger()` is idempotent: stops the queue, ends SSE, fires Axum shutdown,
  signals the event, posts `WM_STOP`.
- `hwnd_slot` is a one-shot `OnceLock`; `WND_QUEUE` a process-global one-shot; `PENDING` is
  `thread_local`.

### 2.3 Phase 0 spike

`gpui-kit 0.12.0` builds and runs on Windows 11 with Rust 1.100.1. Debug binary ~57 MB; release
size/startup measured in Phase 1.

---

## 3. Target architecture

### During migration

Two binaries from one library:

- `screenlayout` (`src/main.rs`): the legacy tray + HTTP + Svelte binary, untouched behavior,
  kept only as development scaffolding.
- `zoneflow-gui` (`src/bin/zoneflow-gui.rs`, `required-features = ["gui"]`): tray + native thread
  + GPUI window + worker. **No HTTP server, no Axum thread, no port.** The in-process bridge is
  all it needs. Shared bootstrap lives in `src/host.rs` in the library.

### End state (after the parity gate)

One binary, `screenlayout.exe`, containing GPUI + tray + native thread + worker. The legacy
binary, web stack and their dependencies are deleted (Phase 6). No tokio runtime, no HTTP thread.

```
main thread (GPUI owns it)
└─ Application::run  (QuitMode::Explicit)
   ├─ GPUI editor window (resizable panes, canvas, dialogs)
   ├─ bridge task (foreground, stored): commands, state updates, ui events
   └─ shutdown watcher task (foreground, stored): stop_rx -> app.quit()

native thread (dedicated)
└─ NativeLoop::new → run → (barrier) → finish
   ├─ tray + menu (System)
   ├─ global hotkeys (System)
   ├─ layered drag overlay
   ├─ hidden message-only window + MsgWait loop
   ├─ clipboard
   └─ dirty-confirm requests routed to the GPUI dialog (oneshot reply polled)

worker thread └─ authoritative state, history, NativeNotifier
```

App discovery and file scanning stay on the worker; file dialogs run on GPUI's STA dialog thread.

---

## 4. Thread contract

1. GPUI owns the main thread; nothing else creates windows there.
2. The native thread owns every Win32 object that needs a message pump, and runs
   construct → run → finish.
3. The worker owns state. GPUI never touches `Inner`, `System`, `NativeLoop` or the overlay.
4. Cross-thread traffic is `Send` data only: `Command`, `StateSnapshot`, `ApiError`, `UiEvent`,
   `watch::Receiver<bool>`, oneshot replies.
5. No GPUI type crosses a thread boundary.
6. The native thread never blocks on GPUI.
7. Shutdown is barrier-ordered (section 7.3).
8. **No joins or blocking waits inside GPUI callbacks or tasks.** Failures trigger shutdown and
   quit; joins happen after `Application::run` returns.
9. **No panics in callbacks, paint code or bridge tasks:** no `unwrap`/`expect`. A panic hook logs
   to `zoneflow.log` (windows-subsystem panics are otherwise invisible).

---

## 5. Window lifecycle and close semantics

### 5.1 Quit mode and close veto

- `Application::with_quit_mode(QuitMode::Explicit)`.
- `Window::on_window_should_close` **always returns `false`** (veto) and enters the close state
  machine. The window is destroyed deliberately with `remove_window` only for minimize; the app
  quits only on explicit exit.
- OS X, Alt+F4 and the titlebar X all arrive as `WM_CLOSE`.
- `close_in_progress` prevents re-entry while the close dialog is open.
- Residual risk (documented): the platform wrapper allows the close if `cx.update` fails while
  the `AppCell` is borrowed, so the veto is best-effort in that rare case.

### 5.2 Close action

Mirror `app_options.close_action` (`ask | minimize | exit`):

```
close requested (veto, enter state machine)
├─ ask      → CloseDialog (Cancel / Minimize to tray / Exit, remember switch)
├─ minimize → persist if remembered → Save → destroy window (tray keeps running)
└─ exit     → persist if remembered → Save → trigger shutdown → quit GPUI
```

- Persist via `AppOptionsSet`, then `Save`; abort on either failure. Values come from the
  **snapshot draft** (Svelte parity), not buffered form state. `remember = false` resets the stored
  choice to `ask`.
- Exit and minimize auto-save a dirty draft.
- After a successful save, call `ShutdownHandle::trigger()` **directly** from GPUI (it is
  `Send + Sync`) and `cx.quit()`; do not queue another command.
- **Lost-state exception (worker dead):** if `ConnectionState::Lost`, skip persist/save (log a
  warning) and call `trigger()` + `quit()` directly. The user can always exit.
- Cancel does nothing.

**Minimize is `Window::remove_window` (destroy)**, matching the web semantics. The titlebar "-"
control is a normal taskbar minimize (`SW_MINIMIZE`), documented as a separate affordance; hide it
if the API allows.

### 5.3 App-level services survive window destruction

`AppServices` is stored **only** in a GPUI global (`cx.set_global`). It must never be stored
inside a task that AppServices holds (a cycle would leak the bridge's `cmd_tx` and hang the
worker join).

```rust
struct AppServices {
    app_store: Entity<AppStore>,
    editor_store: Entity<EditorStore>,
    resizable_state: Entity<ResizableState>,   // with_state, survives recreate
    bridge_task: Task<()>,
    shutdown_task: Task<()>,
    cmd_requests_tx: UnboundedSender<CommandRequest>,
    to_ui_tx: UnboundedSender<UiEvent>,         // keeps the native channel open
    pending_view: Option<View>,
    window_open: bool,                        // reset on destroy/close
    window_handle: Option<AnyWindowHandle>,
    shutdown: ShutdownHandle,                 // for the direct trigger path
    quit_subscription: Option<Subscription>,  // on_app_quit; stored, never dropped early
    window_closed_sub: Option<Subscription>,   // resets window_open/window_handle
    appearance_sub: Option<Subscription>,      // observe_window_appearance
    dialog_service: Entity<DialogService>,
    startup_failed: Arc<AtomicBool>,           // main-owned; init/window/GPU failures
    last_window_bounds: Option<WindowBounds>,  // keeps Maximized/Fullscreen
    appearance: AppearancePreference,
}
```

Pane sizes, active view, canvas mode, inspector visibility, split ratio, gap toggle, window bounds
and appearance are restored on recreate. `last_window_bounds` is captured with
`window.window_bounds()` in the minimize path before `remove_window` (the closed observer runs
too late to query it). `window_open` and `window_handle` are cleared in the
minimize path and by the window-closed observer; if
`window_handle.update(cx, |_, window, _| window.activate_window())` returns `Err`, they are
cleared and the window is reopened. `appearance_sub` is re-registered on each window open;
`window_closed_sub` is registered once, and the window-closed observer resolves all
`DialogService` entries and resets `close_in_progress`. **Form drafts do not survive** (same as
closing a browser tab). Focus and scroll offsets reset (documented).

### 5.4 Tray actions in the GUI build

Intercept in the existing native-loop action match (like `DirtyConfirm`):

- `OpenEditor` → `UiEvent::FocusEditor { view: Editor }`.
- `ShowSettings` → `UiEvent::FocusEditor { view: Settings }`.
- `CopyEditorUrl` → the GUI presenter removes or relabels it at **Phase 1** (the legacy presenter
  keeps it). The GUI worker gets an empty `editor_url`, so stray `OpenEditor`/`ShowSettings`
  command arms cannot open a dead browser URL.
- Profile apply / exit / etc. → unchanged worker path. **`Action::Exit` only:** if
  `cmd_tx.send` fails (worker dead), call `shutdown.trigger()` instead of warn-only.
  `ProfileApply` keeps its pending-reply / discard-resend path.

`UiEvent`, `View` and the presenter trait live in **always-compiled** code (`src/host.rs` or
`ui_core`); `native_loop` never checks `cfg(feature = "gui")`. Each binary passes its presenter at
runtime (`host::run_legacy` / `host::run_gui`). The presenter reaches **both** `NativeLoop::new`
(tray-menu construction: `CopyEditorUrl` label/removal) and `NativeLoop::run` (focus events,
dirty-confirm). Sketch:

```rust
trait UiPresenter: Send {
    fn open_editor(&self, view: View);
    fn copy_editor_url_label(&self) -> Option<&'static str>; // None removes the tray item
    fn confirm_dirty(&self, profile: &str, reply: oneshot::Sender<bool>); // GUI: async via UiEvent; legacy: modal MessageBox
}
```

The GUI implementation sends `UiEvent`s and never blocks the native loop; the legacy
implementation opens the browser and blocks on the MessageBox. Callers/tests are updated.

### 5.5 Titlebar and window options

**Decision (Phase 2): server decorations** with `TitlebarOptions.title` set, plus an in-app
header row. The X goes through the OS `WM_CLOSE` → veto path; the "-" control is taskbar
minimize. (`gpui_component::TitleBar` was the original choice; server decorations avoid a
double caption on Windows. Revisit only with DPI/drag evidence either way.)

Initial `WindowOptions`: `window_bounds` 1280×800 (restored from `WindowBounds`), `window_min_size`
960×600, `TitlebarOptions.title = "ZoneFlow Studio"`. On Windows the window icon comes from the
exe resource (`WindowOptions.icon` is X11-only).

---

## 6. State, commands, events and UI policies

### 6.1 Ownership split

```rust
// Send data only; views hold the sender.
struct CommandRequest {
    payload: CommandPayload,
    reply: tokio::sync::oneshot::Sender<Result<serde_json::Value, ApiError>>,
}

// native thread:
let (to_ui_tx, to_ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();

// GPUI bridge task owns:
cmd_tx: std::sync::mpsc::Sender<Command>,       // clone
to_ui_rx
cmd_requests_rx: tokio::sync::mpsc::UnboundedReceiver<CommandRequest>
```

- **GPUI → worker:** the same `CommandPayload`s, with a oneshot reply. Views hold
  `cmd_requests_tx` (cloned) and never call the worker directly. The bridge forwards the view's
  sender straight into the worker `Command`, so the view's own task awaits the result; on
  `cmd_tx.send` failure the bridge replies `Err(Internal)` and sets `Lost` so waiting views
  unblock.
- **worker → GPUI:** the existing broadcast; only `state-changed` refreshes.
- **native → GPUI:** `UiEvent` over unbounded mpsc.
- **GPUI → native:** none; exit triggers `ShutdownHandle` directly.
- **shutdown → GPUI:** the watcher task.

### 6.2 Bridge and watcher

Inside the `Application::run` callback, before opening a window:

1. `gpui_kit::init(cx)`.
2. **Shutdown watcher** (foreground, stored):

```rust
let mut stop_rx = stop_rx.clone();
let task = cx.spawn(async move |cx| {
    if !*stop_rx.borrow() {
        let _ = stop_rx.wait_for(|v| *v).await; // Err (sender closed) = shutdown too
    }
    cx.update(|app| app.quit());
});
```

3. **Bridge task** (foreground, stored), a `tokio::select!` loop:
   - `events.recv()`: `state-changed` → drain all pending events (`try_recv`) → one refresh;
     `Lagged` → one refresh; `Closed` → set `Lost`, disable this arm.
   - `to_ui_rx.recv()`: `FocusEditor` → activate or open (guarded by `window_open`);
     `ShutdownRequested` → quit; `DirtyConfirm` → open dialog (opening the window first if
     needed); `NativeReady` → one `StateGet` (re-fetch `hotkey_failures`).
   - `cmd_requests_rx.recv()`: send `Command { payload, reply }` directly.
     If `cmd_tx.send` fails → reply `Err(Internal)` + set `Lost` + error dialog.
   - Closed `to_ui_rx`/`cmd_requests_rx` arms are disabled, not left to return immediately
     (otherwise the loop busy-spins at 100% CPU).
   - **Refresh ordering:** the bridge loop holds the in-flight `StateGet` reply as
     `Option<oneshot::Receiver<...>>` and awaits it as its own `select!` arm (no spawned refresh
     task, no extra `cmd_tx` clone); when the receiver is `None` the arm is pending/disabled, like
     the closed arms. Single-flight plus FIFO ordering already prevents stale overwrites. If a
     refresh is requested while one is in flight, set `refresh_pending` and fetch once more after
     it completes. A refresh send failure sets `Lost`. A refresh reply `Err` (sender dropped)
     clears the stored receiver (`take()` → `None`), sets `Lost`, and does not retry until the
     next `state-changed`.
   - No `tokio::time` in GPUI tasks.
4. Open the window via `gpui_kit::open_window` (the `Root` wrapper is required for dialogs and
   notifications), setting `window_open = true` and `window_handle = Some(..)`, **only if a fresh
   `stop_rx.borrow()` is false**; otherwise quit without flashing a window. `NativeReady` is not
   required for init/window/watcher.

### 6.3 Connection state

`Connecting` until the first snapshot, `Connected` while the bridge is alive, `Lost` when the
broadcast closes or a reply channel is lost. In `Lost`, the UI keeps the last snapshot and exit
still works (5.2). Worker-panic detection is indirect (the broadcast may stay open because other
senders exist; a lost reply surfaces it).

### 6.4 Guarded flows

- **409 `DirtyState`** (load/select/apply): discard/cancel dialog; discard re-sends with
  `discard_dirty: true`.
- **Client-side pre-revert** (create/rename/delete/duplicate): port `confirmDiscardIfDirty`
  exactly, including "create names the currently selected profile". These endpoints have no
  backend guard.
- D3 replace, destructive profile operations, wizard assignment loss and close choice keep
  their confirmations.

### 6.5 Dialog service

`DialogService` entity rendered by `Root`, holding entries:

```rust
enum DialogEntry {
    Confirm { req: ConfirmRequest, reply: oneshot::Sender<bool> },
    Prompt  { req: PromptRequest, state: Entity<InputState>, reply: oneshot::Sender<Option<String>> },
}
```

- At most one Confirm and one Prompt are open; a new request **replaces** the previous one
  (resolving it `false` / `None`). The wizard is a separate gpui-component dialog, and that
  combination is what the stacking test covers.
- Prompt `InputState` entities are created before the dialog opens (builders may re-run).
- Enter submits trimmed non-empty; Escape cancels.
- Window destroy/shutdown resolves all pending entries.
- `has_open()` is checked together with `window.has_active_dialog(cx)` because a custom service is
  not registered in gpui-component's active-dialog list.

### 6.6 Form policies

| Form | Policy |
|---|---|
| Settings | Buffered; reseed only on snapshot signature change; deep copy; registry-seeded `auto_start`. |
| Hotkeys | Buffered; reseed on signature change; Reset/Save enabled only when changed. |
| Inspector | Text inputs commit on Enter or focus loss; selects/switches commit immediately (Svelte parity) with `stripAppIdentity`; invalid launcher drafts stay local keyed by zone id. |
| Picker | Seed on open; local search/browse state. |
| Wizard | Local template/grid/replace state until Apply. |

Settings parsing ports the Svelte rules: snap-point split/filter (finite, 0..100), numeric fallback,
tint hex validation (the backend clamps anyway).

### 6.7 Browse and file dialogs

The worker's `rfd` browse stalls it for a whole modal dialog and hangs shutdown. The GUI build uses GPUI `prompt_for_paths` (async; App-level in pinned gpui-pre with an STA dialog thread; the Phase-1 spike verifies owner/cancellation):

- `.exe`: prompt (`files = true`, `directories = false`, `multiple = false`), then build the entry in GPUI, reusing `apps::clean_label` / `identity_key` (make them `pub`), and validate; reject with a toast if invalid.
- `.bat`/`.cmd`: prompt, then validate with `engine_core::validate_script_path` (do not re-port it).

The worker's `rfd` commands remain only in the legacy binary until it is deleted.

### 6.8 Appearance

`AppearanceMode { System, Light, Dark }` (GPUI `ThemeMode` has no System) + `Preset { Amber, Caffeine }` in `appearance.json`: parent from `config_path()`, atomic tmp+rename, corrupt → renamed `.bad` + defaults, read-only dir → log and continue. It never sends a `Command` and never dirties the draft.

`apply_appearance(cx, window, mode, preset)` resolves System through `window.appearance()`, selects the registered `ThemeConfig`, calls `Theme::change`, and updates a `CanvasTokens` global. `Window::observe_window_appearance` handles OS changes. Fonts: Segoe UI / Cascadia Code with fallbacks.

The existing browser `localStorage` theme preference is not migrated; the native app starts from defaults (one-time reset, documented).

### 6.9 Initial `hotkey_failures`

Registration completes on the native thread before `NativeReady`; re-fetch `StateGet` on
`NativeReady` so the first snapshot cannot race it.

### 6.10 Selection reconciliation

The **canvas owns the selection locally** (`EditorStore.selected_zone`). Backend `selected_zone`
is only a fallback (there is no command to set it). Port `selection.ts` exactly:

- clear the local selection when `active_profile` changes,
- reconcile against the snapshot only after undo/redo,
- never keep an id across a profile switch (zone ids are per-profile and collide).

The inspector renders the local selection.

### 6.11 Concurrent editing

Only one UI exists in the end state. During migration, the two binaries cannot share a worker
(and the named mutex prevents dual-run). The "safe, not coordinated" rule applies only if both
UIs are ever pointed at the same worker; GPUI geometry commits still use the geometry-only batch
update.

### 6.12 Keyboard and focus

Root key handling using `has_active_dialog` / `has_focused_input` (gpui-component `WindowExt`) plus
`dialog_service.has_open()`:

- undo/redo only in the Editor view, no dialog, no focused input, `can_undo`/`can_redo`;
- canvas focus on mouse down; Escape cancels drag/merge; `Shift+F10`/Menu opens the context menu;
- prompt Enter/Escape rules from 6.5.

---

## 7. Startup, shutdown and failure paths

### 7.1 Startup (GUI binary)

1. `init_logging` (with the `log` bridge: `tracing-log` `LogTracer` before the subscriber, since GPUI logs through `log`), panic hook to file, `load_config`.
2. Channels: `cmd`, `stop`, `to_ui`, `cmd_requests`, and the state-update `broadcast` (subscribe
   before the first `StateGet`).
3. Shared native objects; clone `stop_rx` for GPUI first.
4. Spawn the worker; a spawn failure is a `Result` (no `expect`). On failure: set the flag,
   `trigger()`, drop `cmd_tx`, MessageBox, exit 1 (no native thread, no GPUI).
5. Spawn the native thread; on spawn failure do the same, then join the worker (MessageBox after
   the join). `NativeLoop::new`
   error is handled on the native thread: **set `startup_failed` first**, then `trigger()`,
   `to_ui_tx.send(ShutdownRequested)`, and exit the thread. On success publish HWND, send
   `NativeReady`, `run(...)`.
6. Main: `gpui_kit::application().with_assets(...).with_quit_mode(...).run(...)`; inside: init,
   query reduced motion (`SPI_GETCLIENTAREAANIMATION`, inverted) and `cx.set_reduce_motion(...)`,
   spawn watcher and bridge (capturing entity/channel clones), register
   `on_app_quit → trigger()` (keep the returned `Subscription`), construct `AppServices` from
   their handles and the subscription, `cx.set_global(AppServices)`, then open the window.
   The stores, `DialogService` and `ResizableState` are `cx.new`-created before the bridge spawn
   and cloned into it; the bridge touches the `AppServices` global only after `set_global` (the
   callback has no yield point in between); `appearance_sub` starts `None` and is set in the
   window-open build closure.
7. After `run` returns (or a caught panic): the shutdown sequence (7.3).

**Single instance:** at the start of `host::run_legacy`/`run_gui`, before
`init_logging`/`load_config` and any thread spawn, shared `host.rs` acquires a named mutex
(`Local\ZoneFlowStudio.SingleInstance`) in **both binaries from Phase 1**. If `CreateMutexW`
reports `ERROR_ALREADY_EXISTS`, show a `MB_SETFOREGROUND` message and exit. On a hard failure
(null handle), fail closed: log, MessageBox, exit 1. The handle is held in a named `MutexGuard`
local of the host entry point until process exit. The legacy binary keeps its fixed-port guard too until Phase 6. This prevents
two workers editing the same config, two tray icons and conflicting hotkeys during the whole
migration. `Local\` scopes the guard to the logon session (the port guard was machine-wide); that
is the intended trade-off.

### 7.2 `cmd_tx` clone/drop table

| Owner | Clone | Dropped when |
|---|---|---|
| main | original | before the worker join |
| native `run(cmd_tx)` | moved into `run` | `run` returns, before the barrier signal |
| bridge task | clone in a shared slot | released explicitly in `on_app_quit` (GPUI does not guarantee task-future teardown on quit) |

No GPUI task is detached. Views await their own command replies in their own tasks. Joins start
only after `run` returns. The GUI bootstrap drops main's original `sse_tx` clone in main right
after `spawn_worker` and before GPUI `run` (the bridge's receiver already exists from channel
creation), so the broadcast can actually close when the worker dies.

### 7.3 Barrier and shutdown sequence

```
native: Running --run() returns--> LoopExited --FinishAllowed--> Finished
        InitFailed: thread exits without waiting

main after run (normal or caught panic):
  trigger()                      // unconditional, idempotent
  drop main cmd_tx
  join worker (15 s timeout)
  send FinishAllowed
  join native (5 s timeout)
  MessageBox if startup_failed; exit code
```

**Timeout mechanism:** std `JoinHandle` has no timed join. Poll `is_finished()` every 10 ms up to
the timeout (main no longer has a UI to freeze), then log, abandon the handle and exit the
process. The worker timeout is 15 s, longer than the 8 s launch poll; a longer legitimate command
is abandoned mid-operation on exit, which is documented (config writes are atomic and the close
flow waits for Save before quitting).

The failure flag `Arc<AtomicBool>` (`startup_failed`) is created in main before GPUI and cloned
into AppServices and the native thread. It is set **before** triggering or sending, on
native-init, window-open, thread-spawn and GPU-panic failures, and read by main after `run` for
the exit code and MessageBox.

`WM_ENDSESSION`: register `on_app_quit → shutdown.trigger()` (store the `Subscription`; dropping
it unsubscribes) so the queue/watch stop before GPUI's synchronous `process::exit(0)` fast path.
That fast path skips joins and `finish`; it is exempted from acceptance criterion 4 (config writes
are atomic, so no corruption; a dirty draft is not auto-saved on logoff). If the fast path does not
run, `run` returns and main unconditionally calls `trigger()` before joins.

### 7.4 Failure matrix (each path tested in Phase 1 with a timeout)

| Path | Behavior |
|---|---|
| Native init fails | flag set, native triggers shutdown + `ShutdownRequested`; watcher quits; main joins the dead thread; MessageBox; exit 1 |
| Native thread panics | `catch_unwind` around the native closure: trigger + log + barrier signal; GPUI quits |
| Thread spawn fails (native or worker) | treated like native init failure: MessageBox + exit 1 |
| GPU/platform init panics | `catch_unwind` around **both** application creation and `run()`; after catch: trigger, joins, MessageBox, exit 1. No-GPU is unsupported. |
| GPUI window open fails | log, set flag, `trigger()`, `app.quit()`; no join in the callback; after `run`: joins, MessageBox, exit 1 |
| Shutdown before window open | watcher's initial `borrow()` sees true and quits |
| Worker dies / channel closed | UI goes `Lost`; exit path forces `trigger()` without persist (5.2) |
| Windows logoff/shutdown | `WM_ENDSESSION`; `on_app_quit` triggers; fast path exempted |
| Close → cancel | nothing |
| Close → minimize | window destroyed, process alive, tray reopen |
| Close → exit | persisted + saved, shutdown, clean exit |

`NativeLoop::new` destroys the hidden/overlay windows if `System` creation fails.

Residual risk: `catch_unwind` cannot catch a panic that aborts across an `extern "system"`
WndProc (debug builds abort, release unwinds are UB-guarded by the platform). The no-panic
discipline (section 4 rule 9) and the panic hook are the mitigation.

### 7.5 Tray dirty-confirm in the GUI build

The D2 `MessageBoxW` blocks the native thread and cannot be dismissed by `WM_STOP`. In the GUI
build the native loop sends `UiEvent::DirtyConfirm { profile: String, reply: oneshot::Sender<bool> }`
(bool = discard) and polls `reply.try_recv()` each iteration alongside `pending_applies`.

- At most one dirty-confirm is pending; further tray applies wait in `pending_applies`.
- GPUI shows the dialog and replies. If no window exists, the bridge opens one first (primary
  path); the MessageBox (with `MB_SETFOREGROUND`) is only a fallback when the send fails. This
  fallback is migration-only: at Phase 6 the native loop treats send failure (and a `Closed`
  reply) as Cancel.
- If the window cannot be opened, the bridge replies Cancel (the native loop treats it as such).
- A `Closed` reply channel is treated as Cancel.
- The native loop does not advance to the next `pending_applies` entry while a dirty-confirm is
  pending.

The legacy binary keeps the MessageBox.

---

## 8. UI composition and parity

### Shell

One window, `TitleBar`, sidebar navigation for the four views, status bar at the bottom.
Collapsible rail and inspector replace the responsive hiding. The compact profile selector below
`lg` is dropped (collapsible rail instead, documented).

### Layout: `resizable`, not `dock`

`ResizablePanelGroup` with a manual inspector collapse matches the existing behavior with far
less API surface. Dock is a post-parity option.

### Screen mapping

| Svelte piece | GPUI replacement |
|---|---|
| `TopBar` nav + hash routing | sidebar nav; in-app `View` enum |
| `HomeView` hero/actions/profile rows | page with `Label`/`Button`; profile list rows |
| `EditorView` toolbars | `toolbar` + `button` groups + toggles + split-ratio input |
| `EditorView` panes | `h_resizable`: sidebar, canvas column, inspector; status bar below |
| `ProfilesPanel`, `AppLibrary` | left pane `list`/`searchable_list` + search/loading/empty |
| `ZoneCanvas` | custom GPUI canvas element (section 9) |
| `ZoneInspector` tabs | `tab` + `form` + `input`/`switch`/`select`; Console tab shows logs |
| `SettingsView` | `setting` module: every section, alphas, tint inputs, advanced |
| `HotkeysView` | `list` rows with `input`, friendly labels, Reset/Save, failure warning |
| `WizardDialog` | `dialog` + template list + live preview (single page) |
| `PickerDialog` | `dialog` + `tab` + `searchable_list` + browse |
| `ConfirmDialog` / `PromptDialog` | dialog service + `AlertDialog` / `input` |
| `CloseDialog` | close state machine + `dialog` |
| Toasts | `notification` (4 kinds, dismiss) |
| Connection banner/pill | status bar from `ConnectionState` |
| `ApplyResults` | panel in Home and Editor, with the `InactiveResult` union |
| duplicate-assignment warning | status bar + editor banner |
| profile thumbnails | static-rect preview painter |
| Lucide icons | `gpui_kit::assets` |
| `mode-watcher` + presets | `apply_appearance` + `CanvasTokens` + appearance file |
| `EventSource` | broadcast receiver in the bridge |

### Behavior with no native analogue

- `beforeunload` → close state machine.
- `window.close()` minimize → destroy + tray reopen.
- `localStorage`/`matchMedia` → appearance file + `observe_window_appearance`.
- `ResizeObserver`/`getScreenCTM` → element bounds + scale factor in the canvas.
- HTML5 drag-and-drop → GPUI drag/drop or pointer drag with a preview entity.
- Browser find/print → out of scope.

### Accessibility and IME

Keep AccessKit roles the components provide. Client decorations lose Windows 11 Snap Layouts
(documented). Windows IME in text inputs is tested in Phase 2 or explicitly scoped out. At
startup, read the OS animation preference (`SPI_GETCLIENTAREAANIMATION`) and call
`cx.set_reduce_motion(...)` (GPUI defaults to false otherwise).

---

## 9. Canvas technical specification

- **Stage geometry:** fit the work-area aspect inside the element bounds with letterboxing
  (`xMidYMid meet`). `pct_to_px` / `px_to_pct` clamp 0..100 like `clientToPct`.
- **Scale:** text, handles and HUD sized from the stage size (Svelte counter-scale), not
  work-area pixels.
- **Gap:** preserve `max(2, gap) / 2` in work-area units; Settings labels it "%". Keep behavior
  and label, document the discrepancy.
- **Hit testing:** pure `hit_test(point, zones, handles) -> Target` (`Zone`, `SharedEdge`,
  `OuterEdge`, `Background`). Handles before bodies; top-most zone first. Unit-tested.
- **Pointer:** hitbox in paint/prepaint; `capture_pointer` on down; preview on move; commit on up;
  abort on cancel; release on up. `set_cursor_style` only in paint.
- **Interactions:** `Move`, `EdgeResize`, `SharedResize` (batch, one undo point), `Draw`. No
  backend call per move.
- **Snap:** guides at `snap_points`, active guide emphasized, HUD `NN.N% · snapped to N%`.
- **Drag preview:** readout `x, y · w×h`.
- **Text:** shape with the window text system; ellipsis to badge-safe width; info thresholds in
  stage pixels; cache `ShapedLine` in prepaint if profiling demands it.
- **Rendering:** state-dependent tint/opacity, stroke, accent bar, number badge, clipped label/exe,
  SRC badge, drop highlight, empty state.
- **Split:** toolbar + context menu, ratio clamped 0.05..0.95, ratio input in the toolbar.
- **Merge:** source badge then target click.
- **App drag-and-drop:** drop calls the guarded assign path only.
- **Context menu:** pointer and keyboard.
- **Keyboard:** Escape cancels; canvas focus handle.
- **Errors:** split/merge/remove failures raise toasts.
- **Optimistic patch:** apply the local patch after commit until the snapshot returns; revert on
  commit failure.
- **Wizard preview** uses stretch (`preserveAspectRatio="none"`); thumbnails use the static painter.
  Both share the rect painter.
- **Geometry port:** `engine_core` has only `snap_percent` and `find_shared_boundaries`. Port the
  rest (`moveZone`, `resizeZoneEdge`, `resizeBoundary`, `zoneEdgeHandles`, `rectFromPoints`,
  `snapRectToGrid`, `clampSplitRatio`, `firstFreeCell`, `blankZone`) with the TS tests, adapting
  `ZoneDto`/`RectPct` and the shared-boundary type.
- **Canvas spike (Phase 1/2, timeboxed):** div + `canvas()` element, capture, drag an app entry
  onto a zone, text shaping. Go/no-go before Phase 3 estimates.

---

## 10. Module plan

```
src/host.rs                 // shared bootstrap + named mutex + presenter trait (always compiled)
src/ui_core/                // ALWAYS compiled, no GPUI dependency, tested by default
├─ geometry.rs              // canvas math + hit_test (ported tests)
├─ selection.rs             // profile-switch clear + undo/redo reconcile
├─ workflow.rs              // rules not already in engine_core
├─ apply_result.rs
├─ form_signature.rs
├─ dialog_resolver.rs
└─ close_action.rs

src/gui/                    // cfg(feature = "gui")
├─ mod.rs                   // run()
├─ services.rs              // AppServices global
├─ bridge.rs                // UiEvent, bridge + shutdown watcher
├─ state.rs                 // AppStore, EditorStore, ConnectionState, toasts
├─ commands.rs              // request channel
├─ window.rs                // open/recreate, close state machine, QuitMode
├─ shell.rs                 // sidebar, status bar, view switch
├─ theme.rs                 // appearance file, ThemeConfig presets, CanvasTokens
├─ canvas/{mod,geometry,paint}.rs
├─ views/{home,editor,hotkeys,settings}.rs
├─ panels/{profiles,app_library,inspector,status_bar,apply_results}.rs
└─ dialogs/{confirm,prompt,wizard,picker,close}.rs
```

GUI-only direct dependencies: `gpui-kit = "=0.12.0"` and `tracing-log = "=0.2.0"` (the `log`
bridge).

`src/bin/zoneflow-gui.rs` needs its own `[[bin]]` entry (`required-features = ["gui"]`) and its
own `#![windows_subsystem = "windows"]`. `gui` stays non-default so `cargo test` and CI stay
headless; GUI tests use `gui-test` (`gui` + `gpui-kit/test-support`). The spike bin and its
`[[bin]]` entry are removed.

Phase 1 pins `rust-toolchain.toml` to `1.100.1` (currently `stable`; gpui-kit needs ≥ 1.100).

---

## 11. Phases, gates and estimates

Estimates are rough developer-days with 30–50% contingency; re-estimate after Phase 1.

| Phase | Work | Gate | Est. |
|---|---|---|---|
| **0. Spike** (done) | gpui-kit builds/runs on Windows | window renders | done |
| **1. Integration** | native thread + GPUI main + bridge + watcher + barrier + clone table; `spawn_worker` returns `Result`; copy-label threaded through `System::with_config`; named-mutex dual-run guard; close/minimize/reopen/exit incl. Lost-state force exit; failure matrix incl. logoff, worker death, native panic, spawn failure; read-only snapshot; tray focus/settings; idle CPU; release size/startup. Spikes: TitleBar X/"-"/Alt+F4, browse prompt, canvas capture/DnD, `gui-test` harness on Windows | every shutdown path exits within a timeout; tray + hotkeys work; reopen after minimize; `hotkey_failures` displayed; no busy loop; two instances prevented | 7–11 d |
| **2. Shell** | window/titlebar, four views, sidebar, theme conversion (Amber first; Caffeine go/no-go), toasts, connection state, status bar; read-only Settings/Hotkeys | all views navigate; themes switch; updates on every backend change; IME test | 5–7 d |
| **3. Canvas** | render, select, move, edge/shared resize, draw, snap/HUD, gap, info, merge, split + ratio, context menu, undo/redo shortcuts, focus/Escape, DnD assign, optimistic patch, error toasts | geometry + hit-test tests; one drag = one undo point; no per-move requests | 15–20 d |
| **4a. Editing surfaces** | inspector tabs (Console logs), app picker (installed/running/browse/launcher), app library | guarded assign/unassign; browse has no worker stall; picker parity | 6–8 d |
| **4b. Wizard & profiles** | wizard templates/preview/multi-command, profiles panel, thumbnails, apply-results, duplicate warning, Preview action | assignment-loss confirm; apply results match backend | 5–7 d |
| **5. Settings, hotkeys, home, close** | full settings form + one-request apply, hotkeys editor, home actions, close-flow polish, appearance persistence | dirty guards, close actions, autostart, appearance persists | 6–8 d |
| **6. Retire the web stack** | parity audit; delete `frontend/`, `dist/`, `src/web/`, `src/browser.rs`, `src/clipboard.rs`, `api/routes.rs`, `api/events.rs`, the Axum parts of `api/mod.rs`, the `AppsBrowse*` payloads/`apps::browse*`/worker browser arms, the legacy `src/main.rs` and the `tower`/`http-body-util` dev-deps; delete `run_legacy`, the `UiPresenter` trait and GUI presenter struct (pass `UnboundedSender<UiEvent>` directly to `NativeLoop`), the `NativeDirtyConfirm`/MessageBox path, the `editor_url` plumbing, `ShutdownHandle.axum_shutdown`, and the worker/clipboard browser arms (`Action::OpenEditor/ShowSettings/CopyEditorUrl`); rename the GUI bin to `screenlayout`; autostart: verify the existing startup `set_auto_start` rewrites the Run value on first launch of the renamed binary, and the stale value is deleted when `auto_start=false`; embed an exe icon (or accept the default); prune axum/rust-embed/open/futures-util/tokio-stream/rfd and trim tokio to `sync`+`macros`; packaging; size/startup/idle measurement; docs | acceptance checklist; `cargo tree` shows no web/HTTP stack; a grep under `src/` finds no `EDITOR_URL`/`open_editor_url`/`run_legacy`/`axum_shutdown`/`clipboard`/`CopyEditorUrl`/`NativeDirtyConfirm`/`UiPresenter`; one binary | 5–7 d |

Total: roughly **49–68 developer-days**. The canvas and Phase 1 concurrency work dominate.

---

## 12. Testing

- **Backend:** the existing Rust tests stay green until the Phase 6 deletions; route tests go with the routes.
- **Pure logic:** `ui_core` is always compiled and tested in the default suite (geometry/hit-test, selection, workflow, apply result, form signatures, dialog resolver, close action).
- **GPUI view tests** (`gui-test`): navigation, dirty dialogs, canvas hit-testing, wizard counts, guarded assignment, dialog stacking, focus/keys, window recreate state. Windows headless rendering is unavailable, so interaction tests plus pure tests carry the weight. **Phase 1 spikes the `gui-test` harness on Windows** before later phases rely on it.
- **Shutdown matrix:** each path has a timeout. Paths that call `process::exit` or a modal MessageBox cannot be tested in-process; use a subprocess wrapper (spawn the binary, wait with a timeout, assert exit code) or a documented manual harness.
- **CI:** keep the default headless job; add a Windows `cargo test --features gui-test` job on pinned 1.100.1; clippy/audit both ways. Remove the Bun/frontend steps in Phase 6.
- **Titlebar matrix:** X, "-", Alt+F4.
- **Window recreate:** pane sizes, view, canvas mode, inspector visibility, bounds, appearance.
- **Idle CPU / command count:** no polling `StateGet`; no busy select arms.
- **Theme:** visual comparison of both presets × both modes (if Caffeine is kept).
- **Manual:** tray, hotkeys, overlay, DPI/resize, light/dark, edit → apply → undo, IME.
- **Parity audit:** frontend inventory as the Phase 6 checklist.

---

## 13. Risks and mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| gpui-kit pre-1.0 | breakage on upgrade | pin `=0.12.0`, commit lockfile, upgrade only with tests |
| Windows least mature | rendering/input bugs | Phase 1 gate; legacy binary until parity |
| Close/quit semantics | hangs, silent exits | `QuitMode::Explicit`, veto + state machine, Lost-state force exit, matrix |
| Watch race | total hang | initial borrow + `wait_for` + Err handling |
| `cmd_tx` held by a task | worker join hangs | clone table + global-only AppServices + stored tasks + timed join |
| Barrier deadlock | hang | state machine + timed joins + panic path |
| Worker death | no exit path | Lost-state force exit + native Exit fallback |
| D2 modal block | shutdown wait | GPUI dialog in the GUI build |
| `NativeLoop` affinity | crashes | construct/run/finish on native thread |
| COM/STA | silent `.lnk` failures | COM on worker/STA only |
| GPU requirement (VM/RDP) | invisible panic | catch creation **and** run; MessageBox; unsupported |
| Binary size/startup | packaging | measure in Phase 1 and 6; scope the 3.65 MB claim to the legacy build until retirement |
| Windows headless tests | weaker coverage | pure tests + interaction tests + subprocess/manual |
| Canvas rewrite | parity gaps | geometry/tests first; parity audit |
| Deleting the web stack | loss of fallback/debug API | parity gate first; legacy binary until then |
| Dev binary rewrites autostart | Run value points at the dev exe during migration | Accepted: it self-heals on the next legacy launch, and Phase 6 verifies the end state |

---

## 14. Questions

### Resolved

- Focus: `activate_window`. Minimize: no hide API; destroy + recreate; "-" is taskbar minimize.
- COM: STA on worker/dialog threads; no COM init on the GPUI thread. Keep COM work off GPUI.
- File prompt: `PathPromptOptions` on Windows, no filter → validate after selection.
- `ShutdownHandle`: `Send + Sync`; GPUI triggers it directly after save.
- GPUI Windows platform uses `windows 0.62`, same major as the app.
- `gpui-fast`: non-goal.
- Wizard: single page, no stepper.
- O6 integrated poll: **dropped**. `run_embedded` still blocks on Windows, and the timer-poll variant would require decomposing the proven `MsgWait` loop, add up to 150 ms hotkey/tray latency, idle wakeups, and put the D2 modal on the UI thread. The dedicated native thread + barrier is cheaper insurance.
- HTTP: the GUI binary has none from Phase 1; the legacy binary keeps it until deletion.
- Separate bins: during migration only. The end state is one binary.
- Named mutex: acquired in both binaries from Phase 1 (dual-run prevention).

### Open (resolve at the named gate)

1. Caffeine preset: convert or drop (Phase 2 gate).
2. GPU-less fallback: unsupported vs headless fallback (Phase 1).
3. Profile thumbnails: keep or drop (Phase 4b).
4. Release size/startup budget (after Phase 1).
5. `gui` feature after retirement: keep non-default for fast tests or make it the only mode (Phase 6).

---

## 15. Acceptance criteria

1. The single `screenlayout` binary opens one window with all four views and reaches parity with
   the Svelte SPA (audited against the frontend inventory).
2. Tray menu, tray profile switch/apply and all hotkeys behave as before; `hotkey_failures` is
   displayed and the Hotkeys warning renders.
3. Drag-to-snap overlay still works, on the native thread.
4. Every exit path shuts down cleanly within a timeout, **except the documented Windows logoff
   fast path and the native-panic path** (unwinding across a WndProc can abort; HWNDs are reclaimed
   by process exit). `finish` runs on the native thread after the joins on all other paths.
5. `cargo test` and `cargo test --features gui-test` are green.
6. Full edit → save → apply → undo cycle from the native UI with dirty-discard guards.
7. Theme and appearance persist without dirtying the draft.
8. Release size, startup and idle CPU are measured and documented.
9. No `windows` crate upgrade.
10. The web stack and its direct dependencies are deleted; `cargo tree -e normal --depth 1` shows
    no Axum/SSE/rust-embed/open/rfd/futures-util/tokio-stream (GPUI may still pull transitive
    crates), and README/docs describe the single binary and build command.

---

## 16. Revision history

- **v1 (2026-12-06):** initial plan.
- **v2 (2026-12-07):** first audit response (B1–B6, majors).
- **v3 (2026-12-07):** second audit response (selection ownership, `WM_ENDSESSION`, AppServices
  global, barrier/bridge details, browse prompt, TitleBar, panic handling, theme, `ui_core`,
  recreate state, keyboard/focus, bin structure, O6 spike).
- **v4 (2026-12-07):** third audit response and lean-direction revision (Lost-state force exit,
  timed joins, GPUI D2 dialog, `on_app_quit`, completed bridge spec, dialog reconciliation,
  `WindowBounds`, O6 dropped, main-owned failure flag, single-open guard, settings/log/browse
  details; GUI binary without HTTP; web stack deleted at parity; one end-state binary).
- **v5 (2026-12-07):** fourth audit response. Named mutex moved to Phase 1 for both binaries;
  `CommandRequest` defined and `AppServices` completed (`window_handle`, `cmd_requests_tx`,
  `shutdown`, stored quit subscription, `startup_failed`); `window_open` reset and window-closed
  observer; presenter/`UiEvent` placed in always-compiled code with per-binary runtime selection;
  Exit-arm-only send-failure fallback; failure flag set before trigger; `DirtyConfirm` fields and
  single-pending policy; dialog replace semantics; worker join timeout raised to 15 s; native-panic
  exemption; WndProc-panic residual risk and spawn-failure row; Phase 6 bin rename, autostart
  rewrite, tokio feature trim and direct-dependency wording; `tracing-log` listed; Windows
  `gui-test` harness spike and subprocess shutdown harness; `NativeReady` bridge arm and
  pre-open stop check.
- **v6 (2026-12-07):** fifth audit response. Presenter extended to `NativeLoop::new`/tray menu
  with a trait sketch; per-command reply tasks removed (the view's own oneshot goes straight into
  the worker `Command`, with `Err` reply + `Lost` on send failure); `AppServices` gains the
  `DialogService` and window-closed/appearance subscriptions, with activate-failure reopen;
  bootstrap spawn failures return `Result`, and `set_global(AppServices)` is an explicit step;
  window opened through `gpui_kit::open_window` (`Root`); dirty-confirm replies Cancel if the
  window cannot open and blocks `pending_applies`; Phase 6 delete list and direct-dependency
  check expanded; autostart rewrite and icon embedding specified; COM, mutex-scope,
  `tracing-log` pin and reduced-motion wording corrected.
- **v7 (2026-12-07):** sixth audit response. Corrected the activate-failure wording to the
  `window_handle.update(...) -> Err` path; specified appearance-subscription re-registration per
  window and the one-time window-closed observer (resolving dialogs, resetting
  `close_in_progress`); specified the in-flight `StateGet` as a stored select arm; fixed the
  commands-module comment, the COM wording, and the reduced-motion startup query; extended the
  Phase 6 deletion list with the legacy presenter/D2/editor-url/axum-shutdown/browser arms and
  added a grep acceptance; corrected the header version and softened the `prompt_for_paths`
  ownership claim pending the Phase 1 spike.
- **v8 (2026-12-07):** seventh audit response. Specified refresh reply-`Err` handling (clear the
  stored receiver, set `Lost`, no retry); reordered run-callback setup (spawn tasks → construct
  `AppServices` → `set_global` → open) and added the reduced-motion query; added the `sse_tx`
  drop note; made mutex acquisition the first host step; specified bounds capture before
  `remove_window`; marked the MessageBox fallback migration-only; added the Phase 1 `Result`
  spawn and copy-label work; extended Phase 6 with `clipboard.rs`, the `UiPresenter` removal and
  the wider grep gate, and corrected the autostart wording to verification.
- **v9 (2026-12-07):** eighth audit response. Header corrected; mutex wording aligned with the
  numbered startup steps; `sse_tx` drop point specified; `None` refresh arm marked
  pending/disabled and the redundant sequence number removed; entity creation and
  post-`set_global` access stated; Phase 6 Cancel wording corrected and `UiPresenter` added to the
  grep gate; explicit main-side handling for worker/native spawn failure; accepted dev-binary
  autostart risk recorded.
- **v10 (2026-12-07):** ninth audit (APPROVE); cosmetic nits folded in: broadcast channel named
  in the startup steps, MessageBox-after-join ordering on spawn failure, and the hard-failure
  policy + handle ownership for the single-instance mutex.
- **v11 (2026-12-07):** implementation audits. Phase 1 (iceman-free): APPROVE after fixing
  legacy-binary mutex, bridge-sender release on all failure paths, close-dialog/dirty-confirm
  wedge, persist/save abort semantics, always-veto `should_close`, dialog-minimize re-entry, and
  the panic hook. Phase 2 (iceman-free): APPROVE WITH CHANGES — preset-name normalization,
  font fallbacks, both-mode registration check, opaque canvas-token fallback, `Theme::change`
  window passthrough, conversion round-trip unit tests, Home selected-profile display, and
  appearance-update failure logging. Titlebar resolved to server decorations (§5.5). Phase 2
  gate exception recorded: IME verification is impossible until the first text inputs land in
  Phase 5; visual preset comparison remains a manual pre-Phase-3 smoke.
- **v12 (2026-12-07):** implementation complete across all phases (each gated by an independent
  iceman-free audit; Tinsel Alpha audited the plan itself). Phase 6 retired the web stack
  (`frontend/`, `dist/`, `src/web/`, `browser.rs`, `clipboard.rs`, `api/routes.rs`,
  `api/events.rs`, the legacy `main.rs`), leaving one `screenlayout` GPUI binary with 10 direct
  dependencies (`tokio` sync+macros only). Final measurements: release binary 29.7 MB, ~535 ms to
  GPU-ready, ~2%/core idle; headless suite 273+3 tests, GPUI suite 278. Remaining manual items
  (IME, visual theme pass, autostart registry check) are listed in
  `docs/manual-verification-checklist.md`.
