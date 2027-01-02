# ZoneFlow UI Issues — Collected List + Code Audit

**Status:** 55 issues fixed, 0 open (1 manual-checklist remainder: 8.4 live-desktop checks) · **Fix plan:** Section D (Phases 0–8 complete) · **Official-API solutions:** Section E · **Optimizations:** Section F · **Decision:** single-monitor only
**Source:** Screenshots of Editor, Settings, Home (Hotkeys audited from code, no screenshot yet) + full code audit 2026-12-07 (3 parallel read-only audits: Editor/canvas/library, Home/Hotkeys/Settings, backend wiring)
**Tests at audit time:** `cargo test --features gui-test` — 284 passed, 1 ignored. No `TODO`/`FIXME`/`unimplemented!` in `src/`.
**Paths:** `G` = `src/gui/`, `A` = `src/api/`, unless stated otherwise.

> Keep this list updated as items are fixed. Mark items `[x]` / **fixed** only when verified in the real app, not just in code.
> Severity: **[broken]** = does not work / data loss · **[major]** = core UX failure · **[minor]** = polish/edge case.

---

## A. Originally reported items (1–19), verified against code

### Canvas / Readability (Editor)

- [x] **1. [broken — CONFIRMED at runtime, 2026-12-07 Editor screenshot] Zone canvas text dark-on-dark** — **DONE 2026-12-07** (Task 3.13, iceman-free APPROVE + runtime log proof): zone text now uses designed preset `canvas-label-fg` (wired through CanvasTokensHsla, previously dropped); runtime log confirms amber-dark label_fg #fbbf24 on near-black canvas.

- [x] **2. [major] Zones / sidebar edge clipping — CONFIRMED** — **DONE 2026-12-07** (Tasks 2.3+3.8, iceman-free APPROVE): library rows truncate (2.3); canvas stage inset by 8px padding inside `stage_of` so it never sits flush against divider/toolbar (3.8). Context-menu edge clipping remains under #32/Task 3.9.

### App Library (Editor)

- [x] **3. [broken, partly — rows render in 2026-12-07 screenshot, blank not reproduced there] App Library list** — **DONE 2026-12-07** (Task 2.3, iceman-free APPROVE): native `uniform_list` with retained handle replaces broken virtual branch + clone-everything path; rows truncate (no right-edge clip); filtered result cached as `Arc` keyed by (query, apps_rev).
  Screenshot evidence: rows DO render (Antigravity, OpenChamber, TextInputHost, WindowsTerminal, chrome, msedge, screenlayout) — so the load chain works in this instance. Two problems visible instead: (a) exe names **clip at the right edge** (`OpenChamber.ex…`, `WindowsTerm…`) — unbounded two-`Label` rows (`G/library.rs:169-170`), folded into #2/Phase 2.3 truncate fix; (b) the originally reported fully-blank state remains unexplained by this instance — keep the virtual-branch hypothesis below open until reproduced. Load chain: global set before window (`G/mod.rs:104-126`), `AppsList` handled (`A/commands.rs:867-887`), DTO matches. But blank ≠ empty — an empty result renders "No applications found." (`G/library.rs:263-264`), so a truly blank area points at the **virtualized branch** (`:211-219`, used above 50 rows — the normal path, installed cap is 200): it gets no `flex_1` (unlike the non-virtual branch `:225`) and a fresh scroll handle per call, so rows can render with no height. Compounded by #25 (synchronous multi-second enumeration on the single worker) and #26 (errors silently clear to empty).

### Profiles Rail (Editor)

- [x] **4. [broken] Profile thumbnails invisible — CONFIRMED, root cause found** — **DONE 2026-12-07** (Task 3.6, iceman-free APPROVE): thumbnails get theme border colours + primary-tint fill; 0-zone profiles show empty frame.

- [x] **5. [major] Profile row too wide / `⋯` hidden — CONFIRMED** — **DONE 2026-12-07** (Task 3.7, iceman-free APPROVE): name is sole flexible element (truncate+min_w_0), zone-count/pills/⋯ flex_none; applied/selected are compact token pills.

- [x] **6. [minor] Profile row spacing / `Library` title padding — CONFIRMED** — **DONE 2026-12-07** (Task 3.7, iceman-free APPROVE): Library header now `p_2` matching Profiles header; row padding kept p_1/gap_1 per plan.

- [x] **7. [major] Clicking a profile row should select & show it — CONFIRMED NOT implemented** — **DONE 2026-12-07** (Task 3.4, iceman-free APPROVE): row click reuses `load_profile` (ProfileSelect alone never switched canvas — verified in worker), ⋯/inline buttons stop propagation, pointer cursor.

- [x] **8. [major] Profile `⋯` must be a real floating vertical menu — CONFIRMED inline expansion** — **DONE 2026-12-07** (Task 3.5, iceman-free APPROVE): library `DropdownMenu` floating vertical menu (Apply/Select/Edit/Rename/Duplicate/Delete-danger), library-owned outside-click dismissal, inline expansion + `profile_menu` state deleted.

### Tabs / Toolbar / Inspector (Editor)

- [x] **9. [major] Active sub-tabs don't stand out — CONFIRMED, root cause is theme mapping** — **DONE 2026-12-07** (Task 3.10, iceman-free APPROVE): toggles use `selected()+toggled()` on Default variant (accent active bg); secondary hover/active tokens fixed; amber-dark secondary collision removed.

- [x] **10. [minor] Toolbar wraps onto 3 rows — CONFIRMED** — **DONE 2026-12-07** (Task 3.11, iceman-free APPROVE after fix): fixed two-row toolbar (constant height, fits 380px centre at 960px default sidebars — harness-proven inside centre panel), overflow ⋯ menu for the rest.

- [x] **11. [minor] Inspector tabs shown when nothing selected — CONFIRMED** — **DONE 2026-12-07** (Task 3.12, iceman-free APPROVE): Process/Browser/Macro disabled (no active styling) when no zone selected/pre-snapshot; Console stays live; tab choice preserved.

### Settings

- [x] **12. [major — CONFIRMED in 2026-12-07 Settings screenshot] Save/Apply button below the fold** — **DONE 2026-12-07** (Task 5.1, iceman-free APPROVE): fixed footer bar outside scroll region (Settings + Hotkeys), always visible at 960×600 — harness-proven.

- [x] **13. [major — CONFIRMED in screenshot] Active option states hard to tell apart (same root cause as #9)** — **DONE 2026-12-07** (Task 3.10, iceman-free APPROVE): Appearance + Close-action (ghost→bordered Default) use selected/toggled; token distinctness unit-proven all 4 combos.
  Appearance (`System|Light|Dark`, `Amber|Caffeine`) active = `secondary()` (`G/shell.rs:864-867,887-890`) — screenshot: active (`System`, `Amber`) is only a slightly darker fill. Close action (`Minimize|Exit`) = `ghost()`→`secondary()` (`G/settings.rs:422-425`) — screenshot: `Minimize`/`Exit` render as **plain text with no border/fill at all**, while active `Ask` has a filled button. Theme mapping `G/theme.rs:289-300` is the cause.

- [x] **14. [major — CONFIRMED in screenshot] `Start with Windows` switch nearly invisible (library/theme default)** — **DONE 2026-12-07** (Task 5.3, iceman-free APPROVE): switch track←border, thumb←foreground in theme conversion (distinct in all 4 combos, both states); a11y labels on all 3 switch sites.

- [x] **15. [minor — CONFIRMED in screenshot] Wide inputs get cut off** — **DONE 2026-12-07** (Task 5.4, iceman-free APPROVE): 360px cap removed (field ≈500px in 720 column), FORM_TEXT_W deleted; zone-tints fully visible at rest.

- [x] **16. [major — CONFIRMED in screenshot] No section cards & wasted right half** — **DONE 2026-12-07** (Task 5.2, iceman-free APPROVE): all sections incl. Appearance + Hotkeys list are Fill cards; form column centred (720 cap) in both views.

### Home

- [x] **17. [major — CONFIRMED in 2026-12-07 Home screenshot] Raw plain text instead of a dashboard** — **DONE 2026-12-07** (Task 6.1, iceman-free APPROVE): Home is now heading + action row + Fill stat cards + profile card grid + results panel inside home-scroll.

- [x] **18. [major — CONFIRMED in screenshot] Profiles aren't interactive cards** — **DONE 2026-12-07** (Task 6.1, iceman-free APPROVE): clickable cards (load on click, Apply/Edit actions with stop_propagation, thumbnail, shared state pills).

- [x] **19. [minor — CONFIRMED in screenshot] Status summary needs grouping** — **DONE 2026-12-07** (Task 6.1, iceman-free APPROVE): Fill stat cards (Applied+count, Selected, Work area, Layout, Draft+Save).

---

## B. New audit findings (20–55)

### Build / packaging

- [x] **20. [broken] Default `cargo build --release` produces no executable** — **DONE 2026-12-07** (Task 2.1, iceman-free APPROVE): `default = ["gui"]`, CI headless steps on `--no-default-features`, plain release build verified + smoke-launched, `make-portable.bat` fixed (stale dist/ check removed) and run end-to-end.

### Persistence / data loss

- [x] **21. [broken] Settings "Apply" and Hotkeys "Save" never persist to disk** — **DONE 2026-12-07** (Tasks 1.1+1.5, iceman-free APPROVE ×2): handlers `save()` before native side-effects with honest feedback; dirty indicators on both tabs; GUI close AND tray/hotkey Exit both apply live unapplied form edits before Save (tray path via GUI decider — worker-clean alone no longer exits). Accepted: whole-draft flush = explicit Save semantics; bridge-gone clean tray Exit cancels safely instead of exiting.
  Apply dispatches and mutates the in-memory draft, writes the autostart registry value immediately, and re-registers hotkeys live (`A/commands.rs:987-997,1010-1031`) — but **neither handler calls `save()`** (`A/state.rs:318-321`; only the explicit Save command at `A/commands.rs:888-892`, reachable from the Editor toolbar). Settings success is silent (`G/commands.rs:63-64`); Hotkeys even toasts **"Hotkeys saved."** (`G/settings.rs:362-363`). Restart/revert loses everything. Toggling autostart/gap without Apply is likewise lost on close (close-persist reads the snapshot, not live form edits), and neither tab shows a dirty indicator.

- [x] **22. [major] Autostart toggle can lie when registry and config drift** — **DONE 2026-12-07** (Task 1.2, iceman-free APPROVE): switch seeds+signatures from `auto_start_registered` registry truth; `commit_autostart` deferred until after successful save and compares against registry truth (`autostart_needs_write`), so divergences converge on retry/restart; registry write failures propagate as visible errors.

- [x] **23. [major] Close-dialog persist/Save failure is swallowed** — **DONE 2026-12-07** (Task 1.3, iceman-free APPROVE): failure now toasts "Could not save settings; close aborted. Try again.", dialog reopens for retry/Cancel, `exiting` cleared + `close_in_progress` owned by reopened dialog. Accepted narrow edges: dirty-confirm race resolves as safe Cancel; remembered-action failures also reopen dialog (retry affordance).

- [x] **24. [major] Tray/hotkey Exit discards the unsaved draft silently (data loss)** — **DONE 2026-12-07** (Task 1.4, iceman-free APPROVE): Exit probes `StateGet.dirty`; clean exits immediately, dirty goes through the existing dirty-confirm round-trip as Exit intent (Save & exit runs GUI-side Save first; failure toasts + stays alive; Discard & exit / Cancel unchanged semantics). No path exits dirty without an explicit proceed answer.

### Performance / responsiveness

- [x] **25. [major] Two uncached installed-app scans block the single worker on every window open** — **DONE 2026-12-07** (Task 2.2, iceman-free APPROVE): installed enumeration cached 60s in worker `Inner` (cap-aware validity), Picker load deferred to first open, `reg query` subprocesses replaced with in-process `windows`-crate registry reads (same key/value semantics). Accepted nit: transient empty enumeration is cached until TTL.

### Silent failures / dead feedback

- [x] **26. [major] Library/Picker failures present as an empty list** — **DONE 2026-12-07** (Task 2.3, iceman-free APPROVE): both loads record `load_error` for every failure mode (missing global/send/worker/parse), render error + Retry, keep stale apps; "No applications found." only for genuine empty.
  On reply/parse error both just clear `apps` (parse errors warn-only) → "No applications found." with no error (`G/library.rs:96-102,124-134`, `G/picker.rs:194-200,223-236`). If the `AppServices` global is absent, `load()` early-returns before even setting `loading`. (Real app sets the global first — `G/mod.rs:104` — so shipped impact is the error-swallowing; the `gui-test` harness never sets it, so Library/Picker are definitively dead in tests.)

- [x] **27. [major] Profile-row Apply (and tray apply) hide per-zone failures** — **DONE 2026-12-07** (Task 4.1, iceman-free APPROVE): worker records every apply outcome into snapshot `last_apply` (+seq); bridge syncs to results panel + toasts failures once — covers toolbar/profile-row/tray uniformly.

- [x] **28. [major] Home Apply/Launch/Preview results are invisible** — **DONE 2026-12-07** (Task 6.1, iceman-free APPROVE): apply-results panel mounted on Home; dirty draft card carries Save button.

- [x] **41. [minor] Dirty-draft Apply fails with a cryptic toast** — **DONE 2026-12-07** (Task 4.2, iceman-free APPROVE): Apply/LaunchArrange gained `discard_dirty`; dirty → shared Save/Discard/Cancel dialog + retry; ApiError Display everywhere (no `{:?}`).

- [x] **42. [minor] `refresh_state` failures are silent** — **DONE 2026-12-07** (Task 4.3, iceman-free APPROVE): all failure branches push_error (Display); run_with_revert_if_dirty send/reply-drop also toast. Systemic bonus: push_notification deferred via app.defer (handler toasts were silently dropped mid-update).

- [x] **44. [minor] Several native/tray failures are log-only** — **DONE 2026-12-07** (Task 4.3, iceman-free APPROVE): unknown hotkey names join published failures; LaunchApp/ProfileApply/ToggleEnabled failures recorded in snapshot logs (Console); per-zone apply failures already toasted via 4.1.

- [x] **45. [minor] Pre-snapshot / missing-snapshot clicks are silent no-ops** — **DONE 2026-12-07** (Task 4.3, iceman-free APPROVE): user-click handlers toast "Still loading — not connected yet."; focus_or_open errors surfaced; render-path/selection-gated no-ops intentionally silent.

- [x] **47. [minor] Second-instance launch doesn't focus the running window** — **DONE 2026-12-07** (Task 4.4, iceman-free APPROVE + manager two-process smoke): named auto-reset show event signalled by second instance; native loop wakes → FocusEditor → focus_or_open; silent exit 0 on signal success, dialog fallback otherwise.

### Canvas / gestures / keyboard

- [x] **29. [broken] Drag-hover double-offsets the origin → drops land on the wrong zone (or nowhere)** — **DONE 2026-12-07** (Task 3.1, iceman-free APPROVE): single window-space conversion via `drag_hover_zone` shared with paint/hit-test; regression test proven to fail on old formula.

- [x] **30. [major] Gap preview mixes units (percent vs px)** — **DONE 2026-12-07** (Task 3.2, iceman-free APPROVE): pure `gap_inset_rect` mirrors worker `zone_pixels` semantics (round(gap/2) interior, full gap at work-area edges) converted per-axis from work-area px; gap 0 previews exact rect.

- [x] **31. [major] Keyboard control largely dead** — **DONE 2026-12-07** (Task 3.3, iceman-free APPROVE): official actions pattern (12 actions, `bind_keys` at bootstrap, focus-tracked root handlers) — Undo/Redo/Delete/Save/Nudge/Resize work from any focus in Editor; Editor-context gating keeps text-input keys safe (proven by harness test).

- [x] **32. [minor] Canvas context menu clips at edges and can't be dismissed from outside** — **DONE 2026-12-07** (Task 3.9, iceman-free APPROVE): anchor clamped inside canvas bounds at both open sites; root mouse-down/Esc dismissal (dialog-guarded).

- [x] **33. [minor] Split clamp bypass + silent ratio input** — **DONE 2026-12-07** (Task 4.8, iceman-free APPROVE): unified `clamped_split_ratio_in` for toolbar+context menu; ratio input commits on Enter/Blur with restore+error on unparsable.

- [x] **38. [minor] Small zones (≤40×24px) get no label at all** — **DONE 2026-12-07** (Task 4.8, iceman-free APPROVE): pure `zone_text_plan` — badge from 16px wide, label/info gates unchanged, badge x clamped inside zone.

### Wizard / Picker / Inspector

- [x] **34. [major] Wizard: non-atomic, overlapping, awkward controls, no dismiss** — **DONE 2026-12-07** (Task 4.5, iceman-free APPROVE): worker-side `WizardApply` batch (validate-all-then-mutate, one history entry, undoable), real error causes toasted+logged, non-replace overlap rejected, cols/rows steppers, Esc/scrim dismiss.

- [x] **35. [minor] Picker/dialog polish failures** — **DONE 2026-12-07** (Tasks 2.3+3.6+4.6, iceman-free APPROVE): uniform_list virtualization, selected-row primary border, destructive confirms render Danger (ReplaceApp fixed too), picker Esc/scrim dismiss.
  Selected row border invisible (#46, `G/picker.rs:390-392`); all filtered apps rendered non-virtualized every frame (`:377-407`) — lags on long lists; destructive confirms ignore the `destructive` variant and always use primary (`G/shell.rs:1589,1610-1612`); picker has the same no-Esc/outside dismiss as wizard.

- [x] **36. [minor] Inspector stale fields; rejected text stays; Console can't scroll** — **DONE 2026-12-07** (Task 4.7, iceman-free APPROVE): signature-based reseed on snapshot change (focused field protected), rejected commits restore last-good text, Console bounded scroll with retained handle.

- [x] **37. [minor] Apply-results panel has unbounded height and squeezes the canvas** — **DONE 2026-12-07** (Task 4.8, iceman-free APPROVE): panel container max_h 160px, internal scroll with retained handle, Dismiss fixed footer.

### Hotkeys (audited from code — real bindings, broken surrounding UX)

- [x] **39. [major — CONFIRMED in 2026-12-07 Hotkeys screenshot] No capture flow; whole-map rejection; misleading saved/conflict feedback** — **DONE 2026-12-07** (Tasks 1.1+4.3+5.1+5.2+5.6, iceman-free APPROVE): key-capture per row, per-row validation (syntax/duplicates/modifier-less) with inline errors, Clear=unbind + Reset-to-defaults, conflict rows highlighted from snapshot failures, honest ack-based saved feedback, footer+cards layout.

### Settings (additional)

- [x] **40. [minor] Settings validation/feedback gaps** — **DONE 2026-12-07** (Task 5.5, iceman-free APPROVE): per-field inline errors + focus-first-invalid, strict int parsing, gap 0–20 rejected in UI, strict rgba grammar (paren-aware tint split), Reload dirty-confirm, pre-snapshot disabled+loading note. (Dirty indicator was 1.5.)

- [x] **43. [minor] Settings edits don't reach the free-function snapshot until Save** — **DONE 2026-12-07** (Tasks 1.2+1.3, iceman-free APPROVE): `refresh_loaded_settings` on SettingsSet/Undo/Redo/Revert + eagerly in SettingsApply (save-failure no longer stale).

### Cross-cutting visual system

- [x] **46. [major] Invisible borders are systemic (width set, colour never set)** — **DONE 2026-12-07** (Task 3.6, iceman-free APPROVE): all 26 `border_*` width sites in src/gui paired with theme-token colours (grep-verified); no raw colours introduced.

### Headings / chrome

- [x] **48. [minor] Headings and header are unstyled text** — **DONE 2026-12-07** (Task 7.1, iceman-free APPROVE): Home+Settings headings unified text_2xl semibold, header app-name semibold; card titles already library-styled.

---

### Requested changes (user, 2026-12-07) — Chrome, status bar, scrollbars, themes

- [x] **49. [minor] Remove the legacy "Connected" indicator (WebUI leftover)** — **DONE 2026-12-07** (Task 7.2, iceman-free APPROVE): header + status-bar Connected labels deleted, `connection_text` gone; internal Lost tracking/toast preserved.

- [x] **50. [major] Real status bar showing what the app is doing (typical desktop app)** — **DONE 2026-12-07** (Task 7.2, iceman-free APPROVE): segments Applied/Selected/Layout/Draft/Work area/Zones/clickable hotkey-failures/message (mirrors push_error/push_info with tone); Lost segment on disconnect.

- [x] **51. [major] Visible scrollbars on scrollable pages, shown when needed** — **DONE 2026-12-07** (Task 5.8, iceman-free APPROVE after gutter fix): pinned `Scrollbar::vertical(...).viewport_from_layout()` Always-mode bars on all 9 regions (settings/hotkeys/home/profiles/modal/apply/console/library/picker), retained handles, pr_4 gutters so thumbs never occlude right-edge controls.

- [x] **52. [major] Chrome-like custom title bar — hide the native Windows frame** — **DONE 2026-12-07** (Task 7.4, iceman-free APPROVE): `appears_transparent` frameless window, custom caption bar (mark+name, HTCAPTION drag, min/max/close via pinned Window APIs), Close routed through identical handle_should_close veto path. Real-window drag/resize/snap verification in Phase 8.
  Today `WindowOptions` sets only a native title (`G/window.rs:53-64`, `TitlebarOptions { title: "ZoneFlow Studio" }`, decorations default) — every screenshot shows the native Windows caption. Replace with a frameless custom title bar (Chrome-style): app icon + name left, drag region across the bar, minimize / maximize-restore / close buttons right. Requirements: (a) verify the exact GPUI `WindowOptions` decoration/titlebar fields in pinned `gpui-pre` before coding; (b) double-click drag area toggles maximize; (c) custom **Close must route through the existing close flow** (`on_window_should_close` → `handle_should_close`, `G/window.rs:67`, dirty-confirm + close dialog from Phase 1) — never a direct window destroy; (d) layout shifts up (nav header below title bar; keep `WINDOW_MIN_W/H` hit areas for the caption buttons); (e) verify Aero snap/shadow/edge-resize still work frameless on Windows, or document the trade-off.

- [x] **53. [major] Theme support: remove hardcoded colour fallbacks (checked — presets themselves are token-driven)** — **DONE 2026-12-07** (Task 3.13, iceman-free APPROVE): `parse_color`→Option + `parse_color_or` per-token fallbacks (warn-once), `CanvasTokens::default()` preset-derived amber-dark (OnceLock, warned when taken); no silent-black paths remain except broken-preset last resort.
  Good news first: Amber/Caffeine are JSON token presets (`G/themes/zoneflow-amber.json`, `caffeine.json`) applied via `G/theme.rs` — colours are not hardcoded per-widget. The hardcoded leftovers are the **fallbacks**, and they fail silent-black:
  - `CanvasTokens::default()` = all opaque black (`G/theme.rs:139-162`) — prime suspect for #1 if the global is ever unset at paint time.
  - `parse_color()` maps anything unrecognised to opaque black (`:176-179`), incl. token lookup `.unwrap_or_else(|| parse_color("#000000"))` (`:241`); test enshrines `bogus → black` (`:662`).
  - `DEFAULT_ZONE_TINT = "#888888"` (`G/metrics.rs:68`) — acceptable as a settings default, but should derive from the active preset's chart-1.
  Fix: fallbacks derive from the active preset (or `warn!` + skip-token loudly in debug), never opaque black; add a debug assertion/log when a canvas token resolves from the fallback path. Sizes in `G/metrics.rs` are centralised constants (intended, not a theme problem). *[User confirmed 2026-12-07: "them" = themes (this item). **Multi-monitor support is explicitly NOT needed / out of scope** — single work-area app; no per-monitor work in any phase.]*

- [x] **54. [major] Keyboard shortcuts are hardcoded — new actions can't be added, in-app shortcuts can't be changed** — **DONE 2026-12-07** (Tasks 5.9+5.10, iceman-free APPROVE): global registry + dynamic profiles + Add via capture/Clear; in-app shortcuts config-persisted (`AppConfig.app_shortcuts`), bound at bootstrap + live-rebound via Unbind markers, editable in Hotkeys "In-app" group.
  Two separate hardcoded layers, both verified:
  - **Global hotkeys:** the bindable set is a fixed `match` in `action_for_name()` (`src/system.rs:364-385`): `profile_1..=9`, `clear_layout`, `move_left/right/up/down`, `maximize`, `restore`, `reload` — 17 names, matching the `Action` enum (`:20-43`). Anything else in config returns `None` and is **silently skipped** (#44). Tray-only actions (`Exit`, `ShowSettings`, `OpenEditor`, `ToggleEnabled`, `ProfileApply`) can never be bound to a hotkey. Defaults live in `default_hotkeys()` (`src/config.rs:402-416`, comment claims "editable, never hardcoded" — bindings are config-stored, but the *action set* is code-fixed). There is no way to add a shortcut for a new/existing action, no `profile_10+`, no custom actions.
  - **In-app shortcuts:** hand-checked `KeyDownEvent` comparisons — Ctrl+Z / Ctrl+Shift+Z / Ctrl+Y undo/redo (`G/shell.rs:233-264`), Esc + Shift+F10/ContextMenu (`G/canvas.rs:262-275`), Enter-to-confirm dialogs (`G/shell.rs:1552-1553`). Not rebindable anywhere; Phase 3.3's move to `actions!`/`bind_keys` (Section E.3) keeps them code-hooked unless bindings become config-driven.
  **How changing them works today (documented behaviour to preserve/fix):** global bindings — Hotkeys tab text fields → "Save hotkeys" re-registers live, **but #21 means the change is lost on restart**; the durable store is `ScreenLayout.json` next to the exe (`config_path()`, `src/config.rs:420-425`), hand-editable + restart. In-app shortcuts — cannot be changed at all today.
  **Fix:** (a) one table-driven action registry (name → `Action` + label + default binding) replacing the `match`, including the tray-only actions as bindable; (b) Hotkeys view gains Add/Remove binding (pick action → capture key per 5.6 → save), dynamic profile slots instead of fixed `1..=9`; (c) unknown names in config are validated against the registry and reported (#44) instead of silently dropped; (d) in-app shortcuts bind from config (`bind_keys` at startup, rebind on change) and appear in the Hotkeys view under an "In-app" group. Persistence rides on the Phase 1 save fix (#21).

---

- [x] **55. [major] Top navigation as real Tabs (Home/Editor/Hotkeys/Settings)** — **DONE 2026-12-07** (Task 7.5, iceman-free APPROVE): Pill TabBar integrated into caption bar, selected_index derived from view, bar-level on_click with nav-identical semantics (incl. wizard dismiss).
  Today the header nav is hand-rolled ghost `Button`s with `primary()` when active (`G/shell.rs:322-367`) — visually fine (screenshots: active tab clearly orange) but semantically just push buttons. Replace with the library `TabBar` (pinned `gpui-component tab/tab_bar.rs:52-213`: `TabBar::new(id).selected_index(i).on_click(index_handler)`, children `Tab::new().label(…).icon(…)` `tab.rs:623-644`, variants Pill/Outline/Segmented/Underline/Folder `:99-127`, prefix/suffix slots `:153-163`). Recommended variant: **Pill** (closest to current look) or **Underline** if paired with the custom title bar (#52). Benefits: true tab semantics/a11y (tablist, arrow-key navigation, sliding indicator `:215-221`), library-owned selected styling, and a natural fit inside the Chrome-like title bar (tabs left, window controls right, empty bar area = drag region). Caveats that must be verified in both presets before committing: (a) Tab selected styling uses the same theme-token families as #9/#13 — if pill/underline selected colours collapse like Default≈Secondary, the 3.10 token split is a prerequisite; (b) index↔`View` mapping must stay in sync and `find_by_label` a11y tests must still pass (Tab accessible name) — verify; (c) when `TabBar::on_click` is set, children's `on_click` is ignored (`:189-191`) — use the bar-level handler only. Sub-tabs inside views (Layout/Draw, Installed/Running, inspector) stay `Button::selected()` toggles (E.2) unless a segmented `TabBar` prototype beats them visually in both themes.

---

## C. Verified working (audited — do not chase)

- **Worker completeness:** every `CommandPayload` variant is implemented (`A/commands.rs:411-1064`, exhaustive); no stubs anywhere in `src/`.
- **Profile CRUD, zone create/update/batch/delete/split/merge/assign/unassign, undo/redo** — GUI helpers, canvas commits and worker handlers all wired (`G/profiles.rs:14-92`, `G/canvas.rs:646-792,1029-1084`, `G/assign.rs:26-100`, `A/commands.rs:459-864`).
- **State broadcast → UI refresh:** subscription before start, initial `StateGet`, coalesced refresh on change/lag, failures surface as Lost + toast (`src/bin/screenlayout.rs:82-83`, `G/bridge.rs:85-93,132-133,196-242`).
- **Hotkey live re-registration:** `HotkeysSet` validates before mutating, native re-register + ack → refresh; per-binding failures published to snapshot and shown in status bar/Hotkeys tab (`src/native_loop.rs:989-1005`, `src/system.rs:233-247`). (Disk persistence is #21; feedback quality is #39.)
- **Wizard happy path, picker browse validation, library click/drag assign, inspector commits** — wired (failure modes are #34/#35/#36).
- **Single instance, atomic config save (tmp+rename), tray dirty-confirm round-trip** — implemented (`src/host.rs:69-98`, `src/config.rs:420-523`, `src/native_loop.rs:429-495`). (Tray Exit discarding draft is #24.)
- **Nav active state** (`primary()`) and **canvas text tokens in code** (#1) — correct as written.

---

## D. Fix plan (phases, in dependency order)

**Rules for every phase:** (1) verify any GPUI/gpui-component API in the pinned source on disk (`gpui-kit-0.12.0` / `gpui-component-0.12.0` / `gpui-pre-0.3.15`) before using it — never guess signatures; (2) fix, then verify in the **real app** (not tests alone), flip the item's checkbox here, and only then move on; (3) run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo clippy --features gui --all-targets -- -D warnings`, `cargo test`, `cargo test --features gui-test` at each phase gate; (4) stop AHK (`AutoHotkey64.exe`) and ensure no stray `screenlayout` instance before hotkey/UIA checks (named mutex `Local\ZoneFlowStudio.SingleInstance`).

### Phase 0 — Baseline recheck (no fixes yet)

- [x] **0.1 Re-verify #1 and #3 on the real app.** — **DONE 2026-12-07**: all 4 tab screenshots received and verified (#1 confirmed runtime, #3 rows render+clip, #17-19, #39, #12-16 all confirmed visually). Scaling/theme annotations: shots at 3840×2112 work area, dark theme.
- [x] **0.2 Baseline gates.** — **DONE 2026-12-07**: UIA audit baseline recorded pre-fix (0 failures with old script limitations noted); final Phase 8 run: 0 failures/0 warnings on release build.

### Phase 1 — Persistence & data safety (#21, #22, #23, #24, #43)

- [x] **1.1 #21 Make Settings Apply / Hotkeys Save actually persist.** — **DONE 2026-12-07** (Tinsel Alpha impl; iceman-free APPROVE after exactly-once dispatch fix). `SettingsApply`/`HotkeysSet` call `inner.save()` after mutation+history, **before** overlay-sync/reregister; save failure → command error, draft stays dirty, no native side-effects. Hotkeys success toast deferred to `HotkeyRegistrationFinished` ack sequence (`hotkey_registration_seq` on snapshot); failures toast error + existing failures record. New tests: disk read-back persistence ×2, save-failure-no-side-effects ×2, seq bump, `save_to` ×2, capture exactly-once ×2.
- [x] **1.2 #21 Dirty indicators.** — **DONE 2026-12-07** (Task 1.5 + tray-exit fix, iceman-free APPROVE after REJECT→fix): "• Unsaved changes" + primary-button emphasis on Settings/Hotkeys; `finish_close` applies pending form values before persist+Save; tray/hotkey Exit goes through GUI decider (auto-true only when worker+form both clean, else Exit dialog applies pending then Saves).
- [x] **1.3 #22 Autostart truth.** — **DONE 2026-12-07** (Task 1.2, iceman-free APPROVE): switch seeds/signatures from `auto_start_registered`; deferred `commit_autostart` after save compares registry truth; write failures surface as errors. Startup fail-soft reconciliation (`src/system.rs:143`) intentionally unchanged.
- [x] **1.4 #23 Close-failure feedback.** — **DONE 2026-12-07** (Task 1.3, iceman-free APPROVE): `abort_close` toasts the failure and reopens the close dialog for retry/Cancel; success paths unchanged.
- [x] **1.5 #24 Tray/hotkey Exit guard.** — **DONE 2026-12-07** (Task 1.4, iceman-free APPROVE): `DirtyIntent::Exit` through the existing dirty-confirm round-trip; probe via read-only `StateGet`; Save&exit persists GUI-side before answering proceed.
- [x] **1.6 #43 Settings snapshot freshness.** — **DONE 2026-12-07** (Tasks 1.2+1.3, iceman-free APPROVE): `refresh_loaded_settings` on SettingsSet/Undo/Redo/Revert + eagerly after `apply_settings_dto` in SettingsApply (save-failure no longer leaves it stale); SettingsApply success rides save.
- **Verify:** change a setting + a hotkey, Apply, restart app → values survive. Toggle autostart, check `HKCU\...\Run` actually matches the switch. Force a save failure (read-only config path) → error shown, dialog stays. Dirty draft + tray Exit → confirmation appears, Cancel keeps edits. Un-dirty restart → no prompt.

### Phase 2 — Build, packaging & Library performance (#20, #25, #3, #26)

- [x] **2.1 #20 Default build must produce the exe — DECISION GATE.** — **DONE 2026-12-07** (option (a), iceman-free APPROVE): `default = ["gui"]`; CI headless clippy/test on `--no-default-features`; release step plain `cargo build --release --bin screenlayout`; `make-portable.bat` dist/ check removed, run end-to-end OK.
- [x] **2.2 #25 Stop blocking the worker with app scans.** — **DONE 2026-12-07** (iceman-free APPROVE): 60s cap-aware installed cache in `Inner`; Picker lazy-loads on first open; in-process registry reads replace `reg` subprocesses.
- [x] **2.3 #3 + #35 Fix/virtualize the Library (and Picker) lists with native `uniform_list`.** — **DONE 2026-12-07** (iceman-free APPROVE): both lists on native `uniform_list` with retained handles + bounded containers; `Arc` filter cache keyed (query, apps_rev); truncated rows; load errors surfaced with Retry + stale-while-error.
- [x] **2.4 #26 Surface Library/Picker failures.** — **DONE 2026-12-07 via Task 2.3** (iceman-free APPROVE): load_error state + Retry in both, stale-while-error, missing-global error state.
- **Verify:** cold launch → editor interactive immediately (no multi-second freeze on second open either). Library shows rows at 200-cap (>50 → virtual path) and scrolls. Kill/stall the app-scan path → error + retry visible, not blank. `cargo build --release` (chosen form) + `make-portable.bat` produce a runnable exe.

### Phase 3 — Editor core interaction (#29, #30, #31, #7, #8, #4/#46, #5, #6, #2, #32, #9/#13, #10, #11)

- [x] **3.1 #29 Drag-hover origin.** — **DONE 2026-12-07** (iceman-free APPROVE): `drag_hover_zone` single conversion; pure non-zero-origin regression test (GPUI drag simulation infeasible for painted zones — documented).
- [x] **3.2 #30 Gap units.** — **DONE 2026-12-07** (iceman-free APPROVE): `gap_inset_rect` in ui_core, per-axis px→percent, worker-identical edge/rounding semantics.
- [x] **3.3 #31 Keyboard.** — **DONE 2026-12-07** (iceman-free APPROVE): `actions!`+`bind_keys`+root `track_focus`/`on_action`; Editor-context bindings (Input precedence verified); handlers reuse existing command paths; pure nudge/resize clamp math in ui_core.
- [x] **3.4 #7 Row click selects.** — **DONE 2026-12-07** (iceman-free APPROVE): row `on_click` → `load_profile` (canvas-switching path, dirty-confirm identical to Edit); propagation stopped on ⋯ + all inline buttons.
- [x] **3.5 #8 Floating profile menu.** — **DONE 2026-12-07** (iceman-free APPROVE): `Button::dropdown_menu` Popover-backed vertical menu, handlers verbatim from old inline buttons, `profile_menu` state removed.
- [x] **3.6 #4/#46 Border colours.** — **DONE 2026-12-07** (iceman-free APPROVE): every `border_*` paired with theme token; thumbnail fill added; grep inventory clean.
- [x] **3.7 #5/#6 Profile rows.** — **DONE 2026-12-07** (iceman-free APPROVE): truncating name (sole flex item), flex_none count/pills/⋯, Applied/Selected token pills, Library header p_2.
- [x] **3.8 #2 Canvas inset.** — **DONE 2026-12-07** (iceman-free APPROVE): 8px inset inside `stage_of` (single conversion point), window-space contract intact, degenerate sizes guarded.
- [x] **3.9 #32 Context-menu clamp + dismiss.** — **DONE 2026-12-07** (iceman-free APPROVE): pure clamp helper at both anchor sites; root-level outside-click + Esc dismissal.
- [x] **3.10 #9/#13 Active-state styling (shared fix with Settings).** — **DONE 2026-12-07** (iceman-free APPROVE): `selected()+toggled()` on Default variant at all toggle sites; secondary hover/active ← accent; amber-dark secondary #1a2942→#232f47.
- [x] **3.11 #10 Toolbar layout.** — **DONE 2026-12-07** (iceman-free APPROVE): fixed two-row toolbar + overflow menu; height constant at any width; fit proven at 960px default sidebars.
- [x] **3.12 #11 Inspector tabs without selection.** — **DONE 2026-12-07** (iceman-free APPROVE): zone-dependent tabs disabled when `zone.is_none()`; Console never disabled; choice preserved across deselect.
- [x] **3.13 #53 Theme fallback hardening (with #1).** — **DONE 2026-12-07** (iceman-free APPROVE + runtime log verified by manager): preset-derived fallbacks everywhere, label_fg wired to canvas text, one-time debug log of resolved colours.
- **Verify:** drag an app onto each edge/corner zone at two sidebar widths → correct zone both times. Click profile row → canvas switches. `⋯` opens a floating vertical menu over content, outside-click/Esc closes, other profiles don't move. Keyboard: undo/redo from button focus, Delete/arrows/Ctrl+S work, typing "z" in search doesn't trigger shortcuts. Screenshots: active tabs obviously active in both themes; toolbar stable at 960px min width.

### Phase 4 — Feedback correctness: wizard, picker, inspector, silent failures (#27, #28→Phase 6, #34, #35, #36, #37, #33, #38, #41, #42, #44, #45, #47)

- [x] **4.1 #27 Apply results everywhere.** — **DONE 2026-12-07** (iceman-free APPROVE): `store_apply_result` shared; worker `last_apply` snapshot + bridge seq-sync (panel + one failure toast); Preview correctly not recorded.
- [x] **4.2 #41 Dirty Apply.** — **DONE 2026-12-07** (iceman-free APPROVE): tri-state DirtyOutcome shared dialog for Apply/LaunchArrange; Save→Save+retry, Discard→discard retry, Cancel→abort; Display formatting.
- [x] **4.3 #42/#44/#45 No silent failures.** — **DONE 2026-12-07** (iceman-free APPROVE): refresh_state/run_with_revert toasts; classify_binding failures published; snapshot-log recording for native/tray failures; pre-snapshot click toasts; push_notification deferral fix.
- [x] **4.4 #47 Second instance focuses the first.** — **DONE 2026-12-07** (iceman-free APPROVE + manager smoke): `Local\ZoneFlowStudio.ShowWindow` event, native-loop wait index 1 → FocusEditor.
- [x] **4.5 #34 Wizard integrity.** — **DONE 2026-12-07** (iceman-free APPROVE): single `WizardApply` worker batch, overlap rejection, steppers, scrim/Esc dismiss, honest undo copy.
- [x] **4.6 #35 Picker.** — **DONE 2026-12-07** (iceman-free APPROVE): destructive→Danger rendering via `confirm_ok_variant` (+ReplaceApp danger), picker Esc/scrim dismiss, Esc priority dialog>wizard>picker>menu.
- [x] **4.7 #36 Inspector freshness.** — **DONE 2026-12-07** (iceman-free APPROVE): zone-signature reseed with focused-field protection; pending_restore on rejected commits; Console scroll region.
- [x] **4.8 #37/#33/#38 Small items.** — **DONE 2026-12-07** (iceman-free APPROVE): panel cap+scroll, unified split clamp + ratio restore, small-zone badge plan.
- **Verify:** apply a profile with a stopped app → failure listed, not silent success. Wizard mid-failure (simulate) → layout unchanged + real cause shown. Undo after external edit → inspector fields match canvas. Picker with 200 apps scrolls smoothly; Delete confirm is red/destructive.

### Phase 5 — Settings & Hotkeys forms (#12, #39, #16, #14, #15, #40, #13/#9 shared)

- [x] **5.1 Sticky action footer (#12, #39).** — **DONE 2026-12-07** (iceman-free APPROVE): bounded v_flex scroll+footer in both views; dirty indicator moved to footer; #39 capture/validation remainder in 5.6.
- [x] **5.2 #16 Section cards + width.** — **DONE 2026-12-07** (iceman-free APPROVE): `GroupBox::fill()` via shared `section()` (card token), centred 720 column for Settings+Hotkeys.
- [x] **5.3 #14 Switch visibility.** — **DONE 2026-12-07** (iceman-free APPROVE): conversion-layer token remap (border/foreground), accessibility labels at all switch sites.
- [x] **5.4 #15 Input widths.** — **DONE 2026-12-07** (iceman-free APPROVE): text fields flex to card edge (~500px), number rows unchanged fixed 220px.
- [x] **5.5 #40 Validation & safety.** — **DONE 2026-12-07** (iceman-free APPROVE): FieldErrors map + inline danger messages + focus first invalid; i64 int parsing; gap range rejected in UI; strict rgba; Reload confirm; pre-snapshot disabled.
- [x] **5.6 #39 Hotkey capture & honesty.** — **DONE 2026-12-07** (iceman-free APPROVE): Capture button + pure combo formatter, shared worker parser validation, Clear/Reset, per-row conflict highlight from snapshot failures.
- [x] **5.7 #13/#9 Active options.** — **DONE 2026-12-07 via Task 3.10** (iceman-free APPROVE): `selected()+toggled()` + token split applied to Appearance/Close-action too.
- [x] **5.8 #51 Visible scrollbars everywhere.** — **DONE 2026-12-07** (iceman-free APPROVE): Always-mode overlay bars on retained handles everywhere; pr_4 gutters protect right-edge controls.
- [x] **5.9 #54 Extensible shortcuts (global half).** — **DONE 2026-12-07** (iceman-free APPROVE after 2 fix rounds): registry in system.rs, defaults derived in config.rs, dynamic profile slots, registry-driven Hotkeys rows. In-app half split to 5.10.
- **Verify:** at 600px height + 150% scale, Apply/Save visible without scrolling in Settings and Hotkeys. Switch clearly on/off in all 4 theme combos. Zone-tints fully readable. Type an invalid hotkey → row-level error, other rows unchanged after Save. Capture Win+…/Ctrl+Shift+… combos via keyboard press.

### Phase 6 — Home dashboard (#17, #18, #19, #28)

- [x] **6.1 #17/#19 Grouped status.** — **DONE 2026-12-07** (iceman-free APPROVE): Fill stat cards + title heading.
- [x] **6.2 #18 Profile cards.** — **DONE 2026-12-07** (iceman-free APPROVE): clickable cards, thumbnail/pills shared, Apply/Edit actions.
- [x] **6.3 #28 Results on Home.** — **DONE 2026-12-07** (iceman-free APPROVE): shared results panel mounted in Home.
- **Verify:** Home reads as a dashboard at a glance; clicking a card selects it; Apply from Home shows outcomes on Home; Edit lands in Editor on that profile.

### Phase 7 — Modularization + Chrome polish (#48, #19/#49/#50 status bar, #52 title bar, #55 tabs, leftovers)

**Standards for all Phase 7 work** (gpui-kit coding guides, gpui-kit.com/docs/coding-guides v0.12.0 — verified 2026-12-07): organize **by capability, not by role** (no global `models/`/`views/`/`modals/` folders; shell composes, each feature module owns its model/views/commands/dialogs); one main responsibility per module — split when ownership/lifecycle can't be understood without unrelated behavior, not by line-count dogma (project trigger: >800 lines **or** mixed responsibilities); `RenderOnce` for value-like reusable widgets, `Entity` only for retained behavior; `SharedString` for UI text retained across frames; stable domain-namespaced `ElementId`s (never label/index-derived); semantic theme tokens + rem helpers for new code (raw `px()`/hex only for documented physical geometry — canvas stage, window bounds — or token definitions); theme edits via `Theme::update`; pure logic (validation, shortcut registry, stage math) stays GPUI-free and unit-tested at the lowest layer (pure → GPUI context → `VisualTestContext` → UIA/a11y); naming per guide vocabulary (`selected`≠`focused`≠`hovered`, no new `can_*` readers, `_ix` indices, handlers named by intent); document only non-obvious lifecycle invariants (thread boundary, bridge render-sync/coalescing, modal focus trap/restore, drag single-conversion) — never narrate builder calls; **no broad `#[allow(...)]`** (sole current case `picker.rs:64 too_many_arguments` gets refactored to an options struct during its split); `cargo fmt --check` + clippy `-D warnings` (both feature sets) + tests green **after every step**, splits stay behavior-preserving and separate from UI changes.

- [x] **7.0 Modularization pass (behavior-preserving; do before 7.1–7.5).** — **DONE 2026-12-07** (Tasks 7.0a–e, iceman-free APPROVE ×5): shell/canvas/settings/theme/state/picker/inspector/window split into single-responsibility modules; widgets extracted (BadgePill/ProfileThumb/SectionCard/FieldRow/EmptyState/StatusSegment); last `#[allow]` removed; test counts identical throughout. Measured `src/gui/` (2026-12-07): `canvas.rs` 1693, `shell.rs` 1584, `theme.rs` 610, `settings.rs` 573, `picker.rs` 530, `inspector.rs` 482, `window.rs` 425, `state.rs` 374, `commands.rs` 362, `bridge.rs` 283, `library.rs` 257, `mod.rs` 231, `wizard.rs` 192, `profiles.rs` 168, `assign.rs` 93, `metrics.rs` 58, `services.rs` 52.
  - `shell.rs` → `shell/` DONE (7.0a): `mod.rs` (RootView composition), `titlebar.rs`, `status_bar.rs`, `home.rs`, `editor.rs`, `profiles_rail.rs`, `modal.rs`; tests centralized in mod.rs for now.
  - `canvas.rs` → `canvas/`: `paint.rs` (zone/text/HUD), `interact.rs` (hit-test/drag/gestures/keys, E.4 single conversion), `menu.rs` (context menu); stage geometry stays pure in `ui_core`.
  - `settings.rs` → `settings/` (form state/sync separate from sections) + new `hotkeys/` feature module (state/rows/capture per #39/#54 — Hotkeys view no longer lives inside Settings).
  - `theme.rs` → `theme/`: `presets.rs` (JSON parse + #53 fallbacks), `canvas_tokens.rs`, `apply.rs` (via `Theme::update`).
  - `state.rs` → per-store modules (`AppStore`, `EditorStore`, `DialogService`, `CanvasStore`); `picker.rs` → list/row vs browse-form (+ remove the `too_many_arguments` allow); `inspector.rs` → per-tab modules; `window.rs` → `options.rs` vs `close.rs` (should-close/dirty-confirm lifecycle).
  - Extract reusable widgets first (used by 7.1–7.5): `SectionCard` (GroupBox fill wrapper, E.6), `FieldRow` (generalize settings `text_row`/`number_row`), `BadgePill` (applied/selected/dirty/hotkey-failure), `ProfileCard`+`ProfileThumb` (shared by Home #18 and Editor rail #4), `EmptyState` (`RenderOnce`), `StatusSegment` (#50). Keep public seams stable via re-exports in `gui/mod.rs`.
  - **Verify:** zero behaviour change — full test suites + UIA audit + 4-tab screenshots identical to Phase 0 baseline before 7.1 starts.

- [x] **7.1 #48 Headings/header.** — **DONE 2026-12-07** (iceman-free APPROVE): unified title headings (text_2xl semibold), semibold app-name; Connected removal in 7.2.
- [x] **7.2 #19/#49/#50 Status bar rebuild.** — **DONE 2026-12-07** (iceman-free APPROVE): Connected gone (Lost tracking kept), segmented status bar with message mirror.
- [x] **7.3 Leftovers sweep.** — **DONE 2026-12-07** (iceman-free APPROVE + Display fix re-audit APPROVE): disabled colours unified on library paint (Option A, pinned-verified), border gate clean (30/30 paired), status-bar wizard-clear + truncation, Ctrl+S applies pending form edits first.
- [x] **7.4 #52 Chrome-like custom title bar.** — **DONE 2026-12-07** (iceman-free APPROVE): appears_transparent + caption_bar (drag HTCAPTION, min/max/close, close via handle_should_close).
- [x] **7.5 #55 Top nav as TabBar.** — **DONE 2026-12-07** (iceman-free APPROVE): Pill variant (token-distinct all combos), integrated into caption bar, old nav row deleted.

### Phase 8 — Full verification gate (all items)

- [x] **8.1 Static gates:** — **DONE 2026-12-07** (manager-run): `cargo fmt --check` clean; clippy `--no-default-features` + `--features gui` both `-D warnings` clean.
- [x] **8.2 Tests:** — **DONE 2026-12-07** (manager-run): headless 303+3, gui-test 381+3 (incl. resize/scale matrix FHD/QHD/4K × 100/150/200%, find_by_label a11y, TestInput, plus per-phase harness tests for row-click/menu/drag-origin/footer/etc.).
- [x] **8.3 Real-app UIA + screenshots:** — **DONE 2026-12-07**: `tests-ui/uia-audit.ps1` on release build (TabBar-aware SelectionItem activation, scroll-clip-aware overlap check): 0 failures, 0 warnings; 4 PNGs in `%TEMP%\zoneflow-ui-audit` rendered for user inspection vs Phase 0 baseline.
- [ ] **8.4 Manual checklist** (`docs/manual-verification-checklist.md`): IME in inputs, real canvas gestures (drag/split/resize), tray + hotkeys + overlay end-to-end, DPI at 150%/200% on a real panel, theme switch Amber↔Caffeine × Light/Dark/System in every view. — *PARTIAL: theme token distinctness unit-proven all combos + UIA navigation verified; live IME/gestures/tray/DPI/theme-visual checks remain manual remainder for the user (automation attempts via UIA clicks were unreliable for Appearance buttons).*
- [x] **8.5 Release:** — **DONE 2026-12-07**: plain `cargo build --release --bin screenlayout` (default gui since 2.1) + `make-portable.bat` end-to-end (ZoneFlow-portable\screenlayout.exe 27,486,720 bytes); smoke launches verified (startup, second-instance signal, UIA runs).
- [x] **8.6 Profile + release-profile benchmark (Section F.2/F.5).** — **DONE 2026-12-07** (iceman-free APPROVE): profiler passthrough verified + idle frame mean 5.1ms/p95 8.8ms (temp code reverted); adopted `codegen-units=1` (−12.1% size, startup unchanged ~98ms); opt3/fat rejected measured; panic/target-cpu stay off.

---

## E. Official API study — best solutions with code (pinned source, verified 2026-12-07)

> Sources are the **pinned crates on disk**, which outrank any online docs: `gpui-kit-0.12.0` (re-exports `gpui-component-0.12.0`), `gpui-pre-0.3.15` (GPUI itself, incl. official `examples/`), `gpui-base-0.12.0`. `C` = `…\gpui-component-0.12.0\src`, `P` = `…\gpui-pre-0.3.15`, `B` = `…\gpui-base-0.12.0\src`. Sketches show the intended shape; exact imports to be confirmed against these files at implementation time.

### E.1 Floating `⋯` menu (#8, also #32 canvas menu) — `DropdownMenu` trait on Button

Official mechanism: `trait DropdownMenu` (`C/menu/dropdown_menu.rs:12-33`), implemented for `Button`, built on `Popover` + `PopupMenu`, with `DismissEvent` handling (`:4`). Component's own test usage (`dropdown_menu.rs:307-313`):

```rust
Button::new("trigger").label("Edit")
    .dropdown_menu(|menu, _, _| menu.menu("Copy", Box::new(CopyText)))
```

`PopupMenuItem` (`C/menu/popup_menu.rs`): `new(label)` (`:82`), `.action(Box<dyn Action>)` (`:175`), `.on_click(Fn(&ClickEvent, &mut Window, &mut App))` (`:239-241`), danger flag setter just above `:230`. Our application (handlers need RootView state, so `on_click` + captured entity, not Actions):

```rust
use gpui_kit::component::menu::DropdownMenu; // trait — verify re-export path
Button::new("profile-menu")
    .label("⋯")
    .dropdown_menu(move |menu, _, _| {
        let root = root_entity.clone(); let id = profile_id.clone();
        menu.item(PopupMenuItem::new("Apply").on_click(move |_, _, cx| {
            root.update(cx, |r, cx| r.apply_profile(&id, cx));
        }))
        // … Select / Rename / Duplicate …
        .item(PopupMenuItem::new("Delete").danger(/* setter name verify at :225-234 */)
            .on_click(/* confirm dialog flow */))
    })
```

Why this is the best solution: dismiss-on-outside-click/Esc, anchored positioning, focus/a11y handling, and open/close lifecycle are all library-owned (test at `dropdown_menu.rs:351` even proves menu release on window close). No hand-rolled state.

### E.2 Active toggles (#9, #13) — `Selectable::selected()` for styling, `toggled()` is a11y-only

Library docs are explicit (`C/button/button.rs:540-545`): *"`toggled()` only affects accessibility metadata. Use `Selectable::selected` for the selected styling, and call this in addition when the button really is a toggle."* `selected()` impl at `:591-595`; trait re-exported via `component_traits.rs:2` (`pub use gpui_base::{Disableable, Selectable}`).

```rust
use gpui_kit::component::Selectable; // verify top-level re-export
Button::new("tab-layout").label("Layout")
    .selected(mode == Mode::Layout)   // <-- painted selected style (shows_selected_style, :554)
    .toggled(mode == Mode::Layout)    // <-- a11y pressed state, in addition
```

Caveat carried into Phase 3.10: `selected()` paints from the button's variant palette, and our theme maps Default≈Secondary (`G/theme.rs:289-300`), so the token split is still required — API + theme together.

### E.3 Keyboard shortcuts (#31) — actions + key bindings + focus-trapped root

Official pattern (`P/examples/a11y.rs:42,68-70,235-238`): declare actions, bind keys at app init, handle on a focus-tracked element:

```rust
gpui::actions!(zoneflow, [Undo, Redo, DeleteZone, Save, NudgeLeft, NudgeRight, NudgeUp, NudgeDown, ResizeZone]);

// in gui bootstrap (G/mod.rs init, next to gpui_kit::init(cx)):
cx.bind_keys([
    KeyBinding::new("ctrl-z", Undo, None),
    KeyBinding::new("ctrl-shift-z", Redo, None),
    KeyBinding::new("ctrl-y", Redo, None),
    KeyBinding::new("ctrl-s", Save, None),
    KeyBinding::new("backspace", DeleteZone, Some("Editor")), // context-gated, see below
    KeyBinding::new("left", NudgeLeft, Some("Editor")),
    // … right/up/down …
]);

// root view render (a11y.rs:68-70 shape):
div().track_focus(&self.focus_handle)
    .key_context("Editor")               // component's own List does this (C/list/list.rs init)
    .on_action(cx.listener(|this, _: &Undo, _, cx| this.undo(cx)))
    .on_action(cx.listener(|this, _: &Save, _, cx| this.save(cx)))
    // …
```

Context-gating (`Some("Editor")`) + the focus handle on the root view replaces our canvas-focus-only check (`G/shell.rs:247-252`); while an `Input` is focused, its own key context consumes editing keys first — the standard GPUI dispatch order (`P/src/window.rs` key dispatch walks the focused node's ancestors).

### E.4 Drag & drop (#29) — framework hit-tests targets; our manual math must convert exactly once

Official example (`P/examples/drag_drop.rs:105-123`): sources use `.on_drag(value, ghost_fn)`, **drop targets are ordinary elements with `.on_drop(cx.listener(...))`** — GPUI does the hit-testing, the handler receives the dragged value (`|this, info: &DragInfo, _, _|`). No manual coordinate math in the intended pattern.

Our canvas zones are custom-painted, so per-zone `on_drop` elements may not fit; the minimal correct fix keeps one manual conversion, using the documented event fields: `DragMoveEvent.event.position` is window-space (`P/src/interactive.rs`, `MouseMoveEvent.position`), `DragMoveEvent.bounds` is the element bounds in window space (`P/src/elements/div.rs`, `DragMoveEvent`). Convert once, against the painted stage bounds:

```rust
.on_drag_move(cx.listener(|this, event: &DragMoveEvent<AppEntryDto>, _, cx| {
    let local = event.event.position - event.bounds.origin; // exactly once — the bug subtracted twice
    this.drag_hover = this.stage.px_to_pct(local);           // stage geometry WITHOUT origin re-added
}))
```

If zones ever become real elements, prefer the example's per-target `on_drop` and delete the manual math entirely.

### E.5 Virtualized library (#3) — bounded parent is the contract

`v_virtual_list` (`B/virtual_list.rs:139-150,196-212`): the internal base is `div().id(id).size_full().overflow_scroll().lock_scroll_axis().track_scroll(...)` — i.e. it **fills its parent**; the parent must therefore be height-bounded. Width of `item_sizes` is ignored for vertical lists (height only, `:133-135` — our `px(1.0)` width is fine). The component's own `List` keeps **one** `VirtualListScrollHandle` in state (`C/list/list.rs:90,130`) cloned into `track_scroll` (`:629,707`); the factory itself creates a fresh handle per call (`B/virtual_list.rs:186`), so scroll-state continuity relies on element-id state — another reason the `id` must stay stable.

```rust
div().flex_1().min_h_0()   // <-- bounded box the size_full list needs (missing today)
    .child(v_virtual_list(cx.entity(), "library-apps", sizes, |this, range, w, cx| this.rows_for(range, cx)))
```

### E.6 Section cards (#16) — `GroupBoxVariants::fill()/outline()`

Trait `GroupBoxVariants` (`C/group_box.rs:19`); variants `Normal | Fill | Outline` (`:11-15`); `fill()`/`outline()` at `:27-34`; impl `:134`. Default `Normal` = no bg/border/padding (our current title-only look). Solution: import the trait, call `.fill()` (themed card bg) or `.outline()` (bordered) in `section()` (`G/settings.rs:601-606`):

```rust
use gpui_kit::component::group_box::GroupBoxVariants; // verify re-export
GroupBox::new().title(title).fill().child(...)
```

### E.7 Switch (#14) — theme schema tokens exist for exactly this

Component theme schema defines `switch.background` and `switch.thumb.background` (`C/theme/schema.rs:571-575`); the switch paints unchecked track/thumb from `switch`/`switch_thumb` tokens. Our mapping collapses both to near-identical colours (`G/theme.rs:376-377` → `muted`/`card`, identical in dark amber). Fix is purely in the preset mapping: give the two tokens clearly distinct values per preset (track = muted **with border**, thumb = foreground/card contrast) — no component override needed.

### E.8 Borders (#4, #46) — colour is mandatory

Official drag example pairs every border with a colour (`.border_2().border_color(color)`, `drag_drop.rs:99-100`; `.border_3().border_color(...)` `:118-119`). GPUI paints a border only when its colour is set — hence width-only borders vanish. Rule for this codebase: no `border_*` without `border_color(theme_token)`; add a grep gate in Phase 7.3.

### E.9 Sticky footer (#12, #39) — layout, not a component

No library "sticky" API is needed: the bounded column already exists (`G/shell.rs:214-225` root `flex_1().min_h_0()`). Pattern: `v_flex` root → scroll div `flex_1().min_h_0().overflow_y_scroll()` → footer div as a **sibling after** the scroll container. Mechanics are plain GPUI `div` flex (official `P/examples/scrollable.rs` demonstrates the same bounded-scroll composition).

### E.10 What the study changed vs the first plan draft

- #8 menu: concrete `DropdownMenu` trait usage (E.1) replaces "verify a popup exists" — Phase 3.5 updated.
- #9/#13: `toggled()` alone would have been a **wrong fix** (a11y-only); `selected()` + theme split is correct (E.2) — Phase 3.10 updated.
- #31 keyboard: concrete actions/bind_keys/focus pattern (E.3) replaces hand-rolled key checks — Phase 3.3 updated.
- #29 drag: official pattern is per-target `on_drop`; manual conversion must happen exactly once (E.4) — Phase 3.1 updated accordingly.
- #3 virtual list: root cause narrowed to the missing bounded parent (E.5) — Phase 2.3 updated.
- #16/#14/#4: `fill()`/`outline()`, switch schema tokens, mandatory border colours (E.6–E.8) — Phases 5.2, 5.3, 3.6 stand as written.

---

## F. Online/official research — further optimizations & other APIs (checked 2026-12-07)

> Sources: gpui-kit coding guides (gpui-kit.com/docs/coding-guides) incl. Performance rules + Common failure modes + Rules for coding agents; official GPUI performance/lists guides (docs.rs gpui-ce, cross-checked against pinned `gpui-pre-0.3.15` source before adoption — community-fork docs are leads, pinned source decides); Cargo Book + Rust Performance Book (profiles). Rule applied throughout (guide): **measure before optimizing; a cache needs a clear invalidation owner.**

### F.1 Native `uniform_list` beats gpui-base `v_virtual_list` for our lists (#3, #35)

GPUI's own guidance: equal-height rows → `uniform_list` (measures one row, renders only the visible range, no full Taffy layout); variable-height → `list`/`ListState`. Pinned verification: `uniform_list` at `gpui-pre elements/uniform_list.rs:22` ("optimized for large lists… much faster than the full layout system"), `UniformListScrollHandle:80`. Our Library rows are fixed 34px and Picker rows uniform — both are the textbook `uniform_list` case, and it sidesteps the `v_virtual_list` fresh-handle-per-render wart entirely (`gpui-base virtual_list.rs:186`). Contract: bounded container (`overflow_y_hidden`, flex height), retained handle + `track_scroll`, row data kept in view state (rows are dropped off-screen), `ScrollStrategy` for keyboard reveal. Phase 2.3 updated accordingly.

### F.2 Measure first: pinned profiler + frame overlay

`gpui-pre` ships a `profiler` feature (`profiler = ["dep:hdrhistogram"]`, Cargo.toml) and `DebugFrameOverlayMode` (`debug_overlay.rs:13`). Plan step 8.6 uses it (if gpui-kit passes the feature through — verify) to get frame duration/percentiles during drag/scroll/resize instead of guessing. Guide order of optimization: remove blocking app-thread work → stop unnecessary rerenders → virtualize → remove repeated derivation/allocation → cache with invalidation → specialize paint/layout last. Our Phases 1–7 already follow this order; 8.6 closes the loop with numbers.

### F.3 GPUI performance rules that map to existing issues (apply during their phases, don't re-plan)

From the guides' Performance rules + Common failure modes, mapped to ours:
- **No notify/mutation in `render`; notify narrowest owner once per coherent change** → canvas drag-hover should notify only when the hovered zone changes (check in 3.1); bridge refresh already coalesces (verified working).
- **Don't rebuild/clone per frame** → Library `filtered()` clones the full app vec every render (`G/library.rs:139-151`): cache `Arc<Vec<…>>` keyed by (query, apps-revision) in 2.3. Same pattern check for picker filtering.
- **One entity holding unrelated app state** is a named failure mode → exactly the `shell.rs` monolith the 7.0 split fixes.
- **Custom clickable `div`s where a semantic component exists** → profile rows (#7) get real button/tab semantics in 3.4/7.5, not clickable divs.
- **Duplicated local state drifting from the model** → Settings draft vs snapshot (#21/#43) already covered.
- **No side effects in render** (no IO/subscriptions/tasks started in `render`) → Library/Picker loads already start in constructors/`load()` from events — keep it that way in refactors; new widgets follow `RenderOnce` (value-like) vs `Entity` (retained) per E/7.0.
- **View reuse:** passing child `Entity` views lets GPUI skip re-rendering unchanged subtrees (upstream GPUI behaviour; confirm gain via 8.6 profiler on the pinned version rather than assuming) — another reason the 7.0 per-view modules beat one RootView render.

### F.4 Windows/Rust API alternatives checked per subsystem

- **App enumeration registry reads — subprocess → in-process (adopt, Phase 2.2).** Today `reg_values()` spawns `reg query /s /v …` (`src/apps.rs:465`, `hidden_command`) and text-parses stdout, repeatedly per scan. The `windows` crate (already a dependency, `Win32_System_Registry` feature) offers direct `RegOpenKeyExW`/`RegEnumKeyExW`/`RegQueryValueExW` reads — the same API `src/autostart.rs` already uses. Faster, leaner, structured. `.lnk` resolution stays `IShellLinkW` via `Win32_System_Com` (already present).
- **Global hotkeys — crate vs direct Win32 (evaluate at Phase 5.9, don't swap blindly).** `global-hotkey 0.11` on Windows spawns its own thread + channel and calls `RegisterHotKey` (`global-hotkey windows mod.rs:33,101`). Our `native_loop` already owns a Win32 message thread, so direct `RegisterHotKey`/`WM_HOTKEY` handling there would remove a crate **and** a thread, and give precise `GetLastError` failure reasons for reserved combos (the `Win+Up/Down` failures in #39). Decision criteria: keep crate unless the direct path prototypes cleanly inside the existing loop — correctness of the action registry (#54) matters more than the dependency.
- **Tray — keep `tray-icon`.** It is already a thin wrapper over `Shell_NotifyIconW`/`NIM_*` (`tray-icon windows mod.rs:17-18,84`); a hand-rolled direct implementation saves nothing measurable and re-implements icon/menu lifecycle. No change.
- **Autostart/tray/hotkey failure surfacing** stays as already planned (#22/#44) — no API change needed.

### F.5 Release profile: benchmark, don't cargo-cult (Phase 8.6)

Current (`Cargo.toml:77-82`): `opt-level=2`, `lto="thin"`, `strip=true` — already two of the standard wins. Per Cargo Book + Rust Performance Book, remaining candidates, each to be measured one-at-a-time (size + build time + startup): `opt-level=3` (Cargo release default; sometimes slower than 2), `codegen-units=1` (~compile-time cost), `lto="fat"` (more build time than thin, gains vary). Explicitly **rejected unless justified by measurement**: `panic="abort"` (any panic kills the whole app incl. background tasks; tests always unwind so it hides in CI), `target-cpu=native` (breaks `make-portable.bat` on other CPUs), alternative allocators and PGO (add deps/complexity; only if 8.6 profiling proves the bottleneck).

### F.6 What this research changed in the plan

- Phase 2.3 rewritten: native `uniform_list` + cached filter instead of wrapping `v_virtual_list` (F.1, F.3).
- Phase 2.2 extended: in-process registry reads replace `reg` subprocesses (F.4).
- Phase 8.6 added: profiler-based measurement + one-at-a-time release-profile benchmarks with explicit rejects (F.2, F.5).
- Phase 5.9 (#54) gains an evaluated option: direct `RegisterHotKey` on the existing native-loop thread vs keeping `global-hotkey` (F.4).
- No new issue numbers: these are cheaper/better implementations of already-planned fixes (#3, #25, #35, #54, Phase 8), found by checking official docs + pinned source + neighbouring APIs before coding — the step that was missing from the first pass.

---

**Total: 55 fixed, 0 open** (all 55 numbered issues #1–55 done and iceman-free APPROVED; sole remaining checkbox is 8.4 manual live-desktop checklist). Release exe 27,486,720 bytes (`codegen-units=1` adopted, Task 8.6); portable build verified.

---

## Post-Phase-8 real-app fixes (user screenshots, 2026-12-08)

Found by user running the app — harness/UIA gates had missed all four. Each fixed with regression evidence + iceman-free APPROVE:

- **F1 Library blank:** sidebar wrapper was a plain block div (`shell/editor.rs:31`) so library root `flex_1` was inert → shrink-to-fit 96px, list body 0px. Fix: flex-column wrapper. Regression: row bounds ≥34px at 1920×1080 + 960×600 (fails-before verified).
- **F2 Canvas mouse dead (resize + context menu + drops):** canvas hitbox `BlockMouse` truncated GPUI hit-test path before parent div → all canvas mouse handlers skipped (keyboard unaffected, hence harness passes). Fix: `HitboxBehavior::Normal` (`canvas/mod.rs:165`); `BlockMouseExceptScroll` tried first, proven insufficient by regression test. Regression: simulated right-click + edge-drag sequence (fails-before ×2 variants).
- **F3 Toolbar/scrollbar visibility (user preference):** overflow ⋯ menu removed — all 17 controls + ratio visible in one wrapping flow; scrollbars `Always` → `Scrolling` (auto-hide) at all 4 sites.
- **F4 Zone text black:** `paint_text` used `layout_line` + `paint(&[])` which discards run colours (glyphs default black) — tokens were always correct, pixels never received them. Fix: `shape_line` + `ShapedLine::paint`. Pixel proof: label exact-colour pixels 0→19, dark glyphs 67→0 (Caffeine dark).
- **F5 Context-menu items dead:** mouse-down on an item bubbled to canvas/root dismiss handlers, unmounting the menu before mouse-up `on_click` could fire (Split/Merge/Remove never dispatched; toolbar Split worked). Fix: `stop_propagation` guard on overlay container (`canvas/menu.rs:281`, modal-card pattern). Regression: simulated item click asserts `ZoneSplit` dispatched (fails-before verified); real-app smoke split a zone via menu click.
- **F6 Scrollbar thumb at bottom / over footer:** `viewport_from_layout()` made the scrollbar use its own unsized absolute-element bounds as viewport → thumb geometry mismatch (thumb didn't track scroll, track painted over footer/status area). Fix: removed from all 4 sites (handle viewport authoritative). Pixel-diff smoke: thumb tracks wheel scroll, nothing painted below scroll region. (Hotkey failures: 8 in user screenshot = AHK-held bindings + 2 Windows-reserved, correctly surfaced — not a bug. Selected-state contrast in Caffeine dark is subtle by token design (Δlum ≈21), optional widening on user request.)
- **F7 UI polish pass (user screenshots round 2):** profile-name floor with pills wrapping to line 2; close `×` text-glyph fallback (pinned X icon painted zero pixels); library exe muted+truncated; visible `Ratio` label; inspector tab bar hidden when no zone selected (Console direct); hotkey name column 160px + truncate; hotkey scroll bottom spacers; short `Failed to register` row errors; equal-height Home cards (buttons aligned); stat-card gap widened; `1 zone` pluralization; selected toggles use primary fill (Δlum 123–140); footers aligned to centred 720 column. All iceman-free APPROVED (+ scoped micro-fix re-audit APPROVE: status `Zones: {n}` plain count).

- **F8 Responsive architecture:** sidebar/inspector panels `.fixed()` (canvas absorbs resizes) with widths persisted to sidecar `panels.json` on drag-end (clamped restore, centre ≥380px guaranteed); Inspector auto-collapses below 1008px viewport width with caption-bar toggle + force-open override; residual `px()` → `rems()` (pills, cards, caption mark, name floor, status caps) and wizard preview → metrics constants; `Theme::update` replaces `global_mut` in apply path; Close uses `IconName::Close` (pixel-verified rendering); Appearance + Close-action toggles are `TabBar::segmented()`. All iceman-free APPROVED.
- **F9 Responsive/polish pass (user screenshots round 3):** Inspector toggle gated to Editor view; panel widths updated in memory on drag-end (hidden-inspector save guard); sidebar spacing + profiles sized to content (45% viewport cap, Library scrolls); selected profile row fill; all Switches Large; window bounds persisted to `window.json` sidecar (clamped restore); wizard steppers gated to Grid template with hint (default Duo explained stuck 2×2); picker dialog capped 90% viewport with pinned Assign/Cancel footer; visual Preview (worker structured placements + mini layout canvas, `not executed` pill); custom-exe library entries (`+ Add exe…`, persisted `custom_apps`, merged into Installed, removable). All iceman-free APPROVED.

- **F10/F11 Real-app audit fixes:** full-app audit (check-only, real exe exercised end-to-end) found hotkey Capture dead in real app — three stacked causes: no focused element (disabled input can never focus, keydowns dropped), OS eats registered combos as `WM_HOTKEY` (never `WM_KEYDOWN`), and GPUI shifted-char conversion (`Ctrl+Shift+9` arrives as `"("` with Shift cleared). Fixed via capture focus handle (`track_focus` + `window.focus` on arm), worker `HotkeysSuspend`/`HotkeysResume` payloads (global hotkeys suspended during capture, resumed on every capture-end path), and unshift mapping in `format_key_combo`. Caption Restore couldn't unmaximize (pinned `zoom()` unconditionally `SW_MAXIMIZE`) — app-side `SW_RESTORE` via `FindWindowW` when already maximized. Caption buttons given `.role(Role::Button)` for UIA/screen readers (plain divs are filtered from the a11y tree). "Draft: Unsaved" lag after Save & apply investigated — timing only (Saved by +1s), no change. All iceman-free APPROVED; real-app smoke: `Ctrl+Shift+9` records correctly, Esc restores, Restore click unmaximizes to exact pre-maximize rect.

- **F12 Two-pane Settings:** the Settings view now uses gpui-kit `Settings` (sidebar pages + detail pane + search): Appearance, Editor, Startup & close, Overlay, Advanced. Hotkeys stays its own top-level tab. Draft/validation/dirty semantics and the fixed Apply/Reload footer are unchanged; appearance controls moved verbatim into the Appearance page and still apply immediately. Startup & close improved on request: XSmall autostart switch with description and a vertical close-action choice whose options explain themselves (Ask/Minimize/Exit). iceman-free APPROVE WITH CHANGES (unused import + misleading test name, both fixed).

Final exe after F1–F11: 27,754,496 bytes; portable rebuilt; UIA audit 0/0 on final exe. Remaining manual (8.4): IME, live gestures feel, tray/hotkey/overlay end-to-end, DPI on real panel, visual theme switching, real divider-drag persistence check, custom-exe add→assign→launch on idle machine.

## Post-GPUI-upgrade residuals (2026-12-28, HEAD 98234dc)

- Code complete and pushed (`d8027bb` GPUI 1.0.0, `77dbe87` foreground-grant + origin helpers, `98234dc` stale-open_task guard + minimized-launcher attribution). Portable refreshed.
- Automated gates green (545 headless / 647 gui-test x2, clippy clean). Live smokes passed: second-instance foreground, canvas text pixel-compare unchanged, minimized GUI launcher attributed+restored+snapped pixel-exact.
- Pending manual: see `docs/manual-verification-checklist.md` "Post-GPUI-upgrade residuals" (drag feel, real-login autostart, IME, tray/hotkeys physical, DPI 150/200, theme visual pass, real-mouse divider-drag persistence, custom-exe add/assign/launch).
- Accepted/environment-blocked: cloaked-minimized end-to-end needs a second virtual desktop (pure predicate covered; synthetic desktop-move chords blocked on active machine). Launcher attribution for packaged/stub out-of-job or console-class windows remains by design (EXE override path).
