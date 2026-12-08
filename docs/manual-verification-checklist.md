# Manual verification checklist — native GPUI editor

**Status: NOT YET PERFORMED.** The automated suites cover the headless logic and the GPUI
interaction harness, but the items below need a real Windows desktop session with the release
binary. Record date, OS build and observed result when performing them.

Build and run:

```powershell
cargo build --release --features gui --bin screenlayout
target\release\screenlayout.exe
```

## Window and tray

- [ ] Window opens with title "ZoneFlow Studio"; tray icon appears.
- [ ] Tray → Open editor / Settings… activates the existing window (no duplicate window).
- [ ] Tray → Exit, and window close → Exit, both stop the process cleanly (no lingering process).
- [ ] Window close → Cancel keeps the app running.
- [ ] Window close → Minimize to tray destroys the window; tray reopen recreates it with the
      same view, pane sizes and appearance.
- [ ] Close-action preference (Ask / Minimize / Exit) and "Remember my choice" round-trip.
- [ ] A second launch shows "ZoneFlow is already running" and exits.

## Hotkeys and overlay

- [ ] Profile hotkeys (`Ctrl+Shift+1..9`), `Ctrl+Shift+0`, `Ctrl+Alt+Arrows` and `Ctrl+Alt+R`
      register and act; `Win+Up`/`Win+Down` failures are shown in the Hotkeys view if Windows
      reserves them.
- [ ] Editing a binding and saving re-registers; an invalid binding is rejected with an error.
- [ ] `Ctrl`+drag a window shows the translucent zone overlay; release inside a zone snaps it.
- [ ] Escape during the drag cancels (window does not move); release outside does nothing.
- [ ] With layout disabled, `Ctrl`+drag shows no overlay.

## Editor

- [ ] Home / Editor / Hotkeys / Settings navigation works.
- [ ] Profiles: select, apply, edit (load), rename, duplicate, delete, create.
- [ ] Dirty-draft guard appears for profile switch/apply/load and for create/rename/duplicate/
      delete (discard or cancel paths).
- [ ] Canvas: select a zone, move it, resize an outer edge, resize a shared divider (one undo
      step for the whole drag), draw a new zone, toggle Gap, snap guides + HUD show.
- [ ] Split ↔/↕ with the ratio field; Merge source → target; Remove zone.
- [ ] App library: installed/running tabs, search, click-assign to the selected zone,
      drag an app onto a zone (D3 confirmation when the zone has custom rules).
- [ ] Picker: installed/running/browse, launcher `.bat/.cmd` selection, EXE override, label,
      console switch; Assign closes only on success.
- [ ] Inspector: Process/Browser/Macro edits commit on Enter or focus loss; switches/selects
      commit immediately; exe/path stay read-only; Console shows logs.
- [ ] Wizard: every template, grid columns/rows, live preview, replace toggle, apply; replacing
      assigned zones asks first; Draw manually switches the canvas to Draw.
- [ ] Undo/redo buttons and `Ctrl+Z` / `Ctrl+Shift+Z` / `Ctrl+Y` (only in the editor, not while a
      dialog is open or a text field is focused).
- [ ] Context menu via right-click and `Shift+F10`; Escape dismisses it.

## Apply results and status

- [ ] Apply, Launch & Arrange and Preview show per-zone results (or an "inactive" message when
      the layout is disabled).
- [ ] Duplicate app-assignment warning appears when two zones share an ambiguous app.

## Settings

- [ ] Every settings field applies in **one** undo step; invalid numbers/colors are rejected.
- [ ] Reload discards local edits.
- [ ] Autostart toggle writes/removes the HKCU Run value (verify in `regedit`).
- [ ] Close action select persists.

## Appearance

- [ ] Amber and Caffeine presets, Light/Dark/System modes; System follows an OS theme change.
- [ ] Appearance persists across restart and never marks the draft dirty or adds undo history.

## Accessibility and text

- [ ] IME input (e.g. Japanese/Chinese) in the settings/hotkey text fields.
- [ ] Keyboard traversal (Tab/Shift+Tab) and visible focus.
- [ ] At 150% and 200% DPI the window, canvas and text remain readable.

## Known accepted limitations

- Primary monitor only; display changes require a restart.
- Windows 11 Snap Layouts are unavailable with the in-app header (server-decorated window).
- No installer or code signing yet.
