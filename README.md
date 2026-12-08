# ZoneFlow Studio (Rust)

A lightweight Windows window-tiling and automation studio — a pure-Rust replacement for the
original AutoHotkey script, now with a **native desktop editor**. One process hosts:

- a **GPUI** editor window (Rust-rendered, no WebView or browser),
- the system tray, global hotkeys and the translucent drag-to-snap overlay,
- and an authoritative command worker that owns configuration, undo history and the Win32
  tiling engine.

The migration from the earlier headless Rust + Axum + Svelte editor is documented in
[`docs/plans/zoneflow-gpui-native-ui-migration.md`](docs/plans/zoneflow-gpui-native-ui-migration.md).

Your original AHK files are untouched at `E:\Apps\Hotkeys\ScreenLayout.ahk`. Stop the AHK script
before running ZoneFlow — it grabs the same global hotkeys. Hotkey registration fails
gracefully (logged as a warning) if a binding is already taken.

## Features

- **Native editor**: GPUI window with Home / Editor / Hotkeys / Settings views.
- **Three-pane editor**: app library, drawable zone canvas, and zone inspector.
- **Profiles & zones**: named workspaces of zones stored as percentages of the work area.
- **Layout wizard**: templates (Duo / Trio / Quad / Focus rail / Stack / Single / custom grid)
  with a live preview, or draw zones directly on the canvas.
- **App assignment**: assign from installed/running apps or a file picker; replacing a zone with
  custom rules asks first.
- **Drag-to-snap overlay**: `Ctrl`+drag a window title bar to show zone overlays; release to snap.
- **Global hotkeys**: 17 keyboard bindings plus the mouse gesture (see below), editable in-app.
- **Undo/redo** over zone and profile edits.
- **Tray menu**: profile list with applied/selected markers, editor/settings focus, Enable /
  Disable, Re-tile, Reload, Exit.
- **Autostart** at Windows login (optional).
- **Config persistence**: versioned JSON (`ScreenLayout.json`, schema v1) with migration of
  older configs; appearance preferences live separately in `appearance.json`.

## Build

Requires Rust **1.100.1** (pinned in `rust-toolchain.toml`; GPUI Kit needs ≥ 1.100).

```powershell
cargo build --release
```

The executable is produced at `target\release\screenlayout.exe`. The `gui` feature is on by
default; pass `--no-default-features` for the headless library/tests without the GPU stack.

Development checks:

```powershell
cargo fmt --check
cargo clippy --features gui --all-targets -- -D warnings
cargo test --no-default-features # headless: config, engine, worker, pure UI logic
cargo test --features gui-test   # + GPUI interaction tests (TestAppContext)
```

`.cargo/config.toml` enables `rust-lld` and `sccache` (install with `cargo install sccache`).

## Run

Double-click `target\release\screenlayout.exe`. The GPUI window opens and the tray icon appears;
closing the window follows your close-action preference (ask / minimize to tray / exit). Exit
from the tray or the window to stop the process.

The loopback HTTP API and embedded Svelte editor of the previous architecture were retired in
the final migration phase; the native UI talks to the worker in-process.

## Config & logs

- **`ScreenLayout.json`** — next to the `.exe`, schema v1. Back it up freely. New installs start
  with three empty starter profiles (Website / Coding / Trading). Unreadable files are renamed
  to `ScreenLayout.json.bad` instead of being wiped.
- **`appearance.json`** — editor theme mode/preset, independent of the workspace draft.
- **`zoneflow.log`** — next to the `.exe`; level via `RUST_LOG` (default `info`).

## Hotkeys

Defaults mirror the original AHK script and are editable in the Hotkeys view.

| Hotkey | Action |
|---|---|
| `Ctrl+Shift+1` … `Ctrl+Shift+9` | Launch/focus app by index |
| `Ctrl+Shift+0` | Re-tile all apps |
| `Ctrl+Alt+Left/Right/Up/Down` | Move active window between zones |
| `Win+Up` / `Win+Down` | Maximize / restore active window |
| `Ctrl+Alt+R` | Reload script/config |
| `Ctrl` + drag title bar | Drag-to-snap with zone overlays |

`Win+Up` / `Win+Down` may be reserved by Windows and fail to register; the app reports that in
the Hotkeys view instead of silently ignoring it.

## Architecture

Three long-lived threads:

1. **GPUI (main)** — owns the editor window, dialogs and the in-process bridge.
2. **Native** — owns the tray, global hotkeys, layered drag overlay and hidden message window;
   runs the `MsgWaitForMultipleObjectsEx` loop.
3. **Worker** — authoritative state, history and synchronous engine calls.

The UI sends the same `CommandPayload`s over an mpsc channel and refreshes on the worker's
`state-changed` broadcast. Shutdown is barrier-ordered so native resources are destroyed after
the worker join, on the thread that created them.

Key modules: `src/gui/` (GPUI shell, canvas, picker, inspector, settings, wizard),
`src/ui_core/` (pure, headless-tested geometry/selection/workflow/templates),
`src/native_loop.rs`, `src/system.rs`, `src/engine*.rs`, `src/api/`.

## Testing

`cargo test --no-default-features` covers config, engine math, the command worker, the API DTOs,
and the pure UI logic in `ui_core` (plain `cargo test` additionally compiles the GUI code).
`cargo test --features gui-test` adds GPUI interaction tests. Windows has no
headless GPUI renderer, so visual checks (themes, canvas gestures, IME) remain a manual
checklist; see `docs/manual-verification-checklist.md` where still applicable.

## Known limitations

- **Primary monitor only** — the work area is the primary display's.
- Running-app discovery is a short-TTL cache, not live.
- Shortcut arguments/working directory are not preserved when resolving `.lnk` targets.
- Display/resolution changes are not detected at runtime; restart after a change.
- Startup auto-launch of assigned apps is not implemented.
- Installer, code signing and i18n centralization remain out of scope.
