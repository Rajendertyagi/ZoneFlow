# ZoneFlow - GPUI Component Adoption Plan

Status: proposed (2026-12-08). Supersedes nothing; complements `docs/ui-issues.md`
(defect audit) and `zoneflow-gpui-native-ui-migration.md` (framework migration).

## Why this plan exists

The app migrated to native GPUI + gpui-kit, but several surfaces still
hand-roll what gpui-kit 0.12.0 already ships as a component. The goal is to
replace hand-rolled UI with the library component wherever the library owns
the behaviour, and to keep custom code only where no component expresses the
contract.

## Research basis (verified, not re-derived)

- Full gpui-kit documentation dump (v0.12.0, 103,169 lines) read locally:
  `Toolbar`, `StatusBar`, `Resizable`, `Settings`, `TitleBar`, `Dialog`,
  `PopupMenu`/`ContextMenuExt`, `DescriptionList`, `Tag`, `Kbd`, `NumberInput`,
  `Select`, `Toggle`/`ToggleGroup`, `Switch`, `Empty`, `Skeleton`, `Spinner`,
  `Progress`, `Stepper`, `Accordion`, `Tooltip`, `Alert`, `GroupBox`, `Form`,
  `Radio`, `Sidebar`, `List`, `VirtualList`.
- Pinned source on disk:
  `C:\Users\RTPC\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f\{gpui-kit,gpui-component,gpui-base,gpui-pre}-0.12.0`.
- App already renders under `gpui_kit::component::Root`
  (`src/gui/shell/mod.rs:2071`), which is required for `Dialog`/`Sheet`
  overlays.
- Current library usage inventory (from source): `Button`, `Input`/`InputState`,
  `Label`, `TabBar`/`Tab`, `Scrollbar`, `Notification`, `DropdownMenu`/
  `PopupMenuItem`, `GroupBox`, `Switch`, `Theme`.

## Principles

1. **Adopt when the component owns behaviour, not just looks.** A library
   component replaces code, state or accessibility work; otherwise the
   visual delta is not enough.
2. **One source of truth.** Our draft/Apply model, worker-owned config and
   GUI-owned sidecars stay authoritative. A component's internal state is
   presentation only.
3. **Preserve the product contract.** Inline validation, dirty tracking,
   debug selectors used by tests/UIA, keyboard capture and single-instance
   behaviour are non-negotiable.
4. **No new dependencies.** Everything comes from the pinned `gpui-kit`.
5. **Check the pinned source before use.** No guessed signatures or
   behaviour.
6. **One phase at a time.** Coder -> manager spot-check -> `iceman-free`
   audit -> real-app smoke -> user visual check -> commit.

## Adoption inventory

| Surface | Today | gpui-kit component | Verdict |
| --- | --- | --- | --- |
| Settings page | scrolling GroupBox column | `Settings` (`SettingPage`/`SettingGroup`/`SettingItem`/`SettingField`) | **Adopt (F12, in progress)** |
| Sidebar/inspector dividers | already `h_resizable` + `resizable_panel().fixed()` since the migration | `Resizable` (standalone handle lacks drag-end) | **Already adopted (F13a verified + regression test)** |
| Editor toolbar | gpui-kit `Toolbar` + groups | `Toolbar` (small, wrapping) | **Adopted (F13b)** |
| Status bar | gpui-kit `StatusBar` regions | `StatusBar` | **Adopted (F13c)** |
| Modals (wizard, picker, dirty/confirm) | custom overlays | `Dialog` / `AlertDialog` via `window.open_dialog` | **Adopt (F13d)** |
| Canvas context menu | custom overlay + div items | `PopupMenu` via `ContextMenuExt::context_menu` | **Adopt (F13e)** |
| Numeric settings | text inputs | `NumberInput` (+ `Slider` for alphas) | **Adopt (F14a)** |
| Applied/Selected pills | hand-rolled rounded divs | `Tag` (success/secondary) | **Adopt (F14b)** |
| Switch controls (Settings/Inspector/Picker) | `Switch` at `Large` (44x24) | `Switch` at `XSmall` (28x16) | **Adopt (decided)** |
| Empty/loading states | plain labels | `Empty`, `Skeleton`, `Spinner` | **Adopt (F14c)** |
| Shortcut display | plain text | `Kbd` | **Adopt (F14d)** |
| Icon-only buttons | no tooltip | `Tooltip` (also the accessible name) | **Adopt (F14d)** |
| Failure messages | plain coloured labels | `Alert` (error/warning) | **Adopt (F14e)** |
| Home layout toggle | Button with flipping label | `Toggle` / segmented `ToggleGroup` / `Switch` | **Adopt (F15a, pick one)** |
| Home profile cards | hand-rolled bordered div | `GroupBox` (fill/outline) | **Adopt (F15b)** |
| Caption bar | hand-rolled controls | `TitleBar` (+ `TitleBar::window_options()`) | **Evaluate (F16a)** |
| Library rows | GPUI `uniform_list` | `List` / `VirtualList` (delegate pattern) | **Evaluate (F16b)** - only if it replaces code |
| Ratio presets | `DropdownMenu` | `Select` | **Evaluate (F16c)** |
| Library search | Input | `InputGroup` | **Evaluate (F16d)** |
| Wizard steps | custom | `Stepper` | **Evaluate (F16e)** |
| Apply/launch feedback | text rows | `Progress` (in status bar) | **Evaluate (F16f)** |
| Inspector sections | custom rows | `Accordion` / `DescriptionList` | **Evaluate (F16g)** |

## Keep-custom register (strict)

Each entry must name the missing contract; revisit if the library grows one.

1. **Editor canvas** - zone painting, drag-move, edge/corner resize, snapping,
   hit-testing, merge/split geometry. No catalog component expresses this;
   `GridLayout` is a draggable dashboard-widget board with a different
   interaction contract, and `Resizable` is for panel splits, not geometry.
2. **Mini layout preview thumbnail** - static rect-map rendering of a
   profile. `GridLayout` would add interaction state we do not want; `Plot`
   is for charts, not layout maps.
3. **Tray icon/menu, global hotkeys, overlay window** - Win32/OS shell
   integration owned by the worker thread. `NativeMenu` is an in-window OS
   popup menu tied to a GPUI window, not `Shell_NotifyIcon` tray hosting.
4. **Zone domain semantics** - the canvas menu *items* and their effects stay
   ours; only the menu surface moves to `PopupMenu`.

## Phases and work packages

### F12 - Settings two-pane (in progress)

- Scope: replace the Settings view's scrolling column with `Settings`,
  five pages (Appearance, Editor, Startup & close, Overlay, Advanced), keep
  the Hotkeys view untouched, keep the fixed Apply/Reload footer.
- Startup & close page (user request): improve it while restructuring -
  proper item titles + descriptions ("Launch ZoneFlow when you sign in"),
  the Start-with-Windows switch at `XSmall`, and a clearer close-action
  choice where each option says what it does (Ask = show a dialog,
  Minimize = keep running in the tray, Exit = quit). Behaviour and the
  draft/Apply model stay exactly the same.
- Acceptance: draft/validation/dirty semantics unchanged; every old debug
  selector still resolves or tests + `tests-ui/uia-audit.ps1` are updated
  deliberately; suite counts do not drop.
- Status: dispatched, awaiting result + audit.

### F13 - Shell structure

- **F13a Resizable panels (closed).** Premise check showed the Editor has
  used `h_resizable` + fixed panels since the GPUI migration; the standalone
  `resize_handle` was rejected (no drag-end hook - the group owns drag/cancel/
  settling/drag-end), so no component swap was needed. Added a regression
  test proving drag-end-only persistence (layout moves live, `panels.json`
  untouched mid-drag, saved on release), the hidden-inspector guard and the
  force-open override. No behaviour change. iceman-free APPROVE WITH CHANGES
  (mid-drag bounds assertion + panic-safe sidecar restore) - both applied.
- **F13b Toolbar (closed).** Adopted `Toolbar` (Small) with wrapping groups
  rendered through `content()` so `Launch & Arrange` keeps its primary style
  and groups can wrap as units; roving focus is disabled so the Editor's
  Left/Right nudge bindings stay focus-independent. Wrap is preserved via the
  component's trailing style refinement (pinned-verified) and guarded by
  640px in-bounds + multi-row tests. iceman-free APPROVE WITH CHANGES
  (misleading size comment, narrow wrap proof) - both applied. Known visual
  change: hosted buttons are now ghost+compact Small (24px) instead of Medium
  (32px); the bar's 32px min height is unchanged.
- **F13c StatusBar (closed).** Bottom bar moved onto `StatusBar` (status
  segments on the left, trailing message on the right, centre unused). Same
  text, order, tones, width caps, debug selectors and dynamic fields; the
  hotkey-failures segment remains the only clickable one as a ghost xsmall
  Button with identical click semantics. Inherent component deltas: card
  background, `text_xs`, tighter padding. Pre-existing a11y defect fixed:
  status Labels shared one call-site ElementId; they now get unique ids.
  iceman-free APPROVE WITH CHANGES - id de-dup applied; the ghost hover
  foreground change is accepted as standard button feedback (a custom
  variant would lose the ghost treatment).
- **F13d Dialogs.** Move wizard, picker and confirm/dirty dialogs onto
  `Dialog`/`AlertDialog` (Root already present). Preserve initial focus,
  Esc/scrim behaviour, dirty-dialog decision semantics, and the wizard's
  template logic. One dialog per work package if needed.
- **F13e Canvas context menu.** Replace the custom overlay with
  `ContextMenuExt::context_menu` on the canvas, keeping every item and
  effect, keyboard access (Shift+F10), dismiss handling and disabled states.
  Acceptance: real-app right-click + every item verified as in F10.

### F14 - Fields and feedback

- **F14a NumberInput/Slider.** Numeric settings fields get `NumberInput`
  with min/max/step matching existing validation; alphas may use `Slider`.
  Errors stay inline and danger-tinted.
- **F14b Tag.** Applied/Selected pills (Profile rail + Home cards) become
  `Tag::success()` / `Tag::secondary()` at a consistent size.
- **F14c Empty/Skeleton/Spinner.** Library no-results, console empty,
  profiles empty, settings loading and library scanning get `Empty`,
  `Skeleton`, `Spinner`.
- **F14d Kbd/Tooltip.** Hotkey rows and menu shortcuts show `Kbd`; every
  icon-only button gets a `Tooltip` that doubles as its accessible name.
- **F14e Alert.** Hotkey registration failures and apply/preview errors use
  `Alert` instead of plain labels.

### F15 - Home

- **F15a Layout toggle (decided).** Replace the label-flipping Button with a
  `Switch` at `XSmall`, labeled "Layout enabled", with a semantic colour
  (`color(...)`: success when enabled; verify the pinned `Switch::color` API).
  No segmented group, no `Toggle`.
- **F15b Home polish (closed).** Stat cards became an even responsive grid (`section_flex`: flex_1 + min width + equal heights); profile cards moved to `GroupBox` with `Tag` pills and now share the row instead of a fixed 13.75rem; the results panel's Dismiss is a right-aligned ghost Small button (was a full-width bar); one vertical rhythm on Home. Whole-card click, Apply/Edit stop-propagation, ids, selectors and texts unchanged. iceman-free APPROVE WITH CHANGES gated on real-size screenshots - smoke ran after the user closed the app (1600x900 + 960x600) and passed.

### F16 - Evaluate (only if it replaces code)

- **F16a TitleBar** for the caption bar (Windows custom controls,
  `WindowControlArea`, `TitleBar::window_options()`); verify it can host our
  nav `TabBar` and Inspector toggle without losing drag regions, and that
  Restore/maximize works correctly.
- **F16b List/VirtualList** for the library delegate (sections, selection,
  keyboard nav). Drop if it is a lateral move over `uniform_list`.
- **F16c Select** for Ratio presets; **F16d InputGroup** for search;
  **F16e Stepper** for wizard progress; **F16f Progress** for apply/launch in
  the status bar; **F16g Accordion/DescriptionList** for inspector sections.

## Verification per work package

- `cargo fmt --check`, clippy (`--no-default-features` and `--features gui`)
  with `-D warnings`.
- `cargo test` and `cargo test --features gui-test` (twice).
- Real-app smoke on the release exe with screenshots; UIA audit
  (`tests-ui/uia-audit.ps1`) 0 failures / 0 warnings.
- Independent `iceman-free` audit before commit.
- User visual check for anything that changes appearance.

## Decisions (resolved 2026-12-08)

1. **Switch size:** `XSmall` (28x16 track, 12 thumb) everywhere, replacing
   the current `Large` (44x24). Includes Settings, Inspector and Picker.
2. **Home layout idiom:** `Switch` at `XSmall`, labeled "Layout enabled",
   with a semantic colour. Not a segmented group, not a `Toggle`.
3. **Hotkeys:** do NOT merge into the Settings sidebar; it stays its own
   top-level tab.
4. **Startup & close:** improve within the F12 Settings page (titles,
   descriptions, clearer close-action options, XSmall switch); behaviour
   and draft semantics unchanged.

## Execution model

Subagent coding (`muse-ember-1.1-free` after `tinsel-alpha-free` was
deprecated) -> manager spot-check -> `iceman-free` audit -> fixes -> APPROVE ->
real-app verification -> user check -> commit/push only when authorized.
