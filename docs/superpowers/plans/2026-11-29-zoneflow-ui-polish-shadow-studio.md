# ZoneFlow UI Polish — "Borderless Shadow Studio" Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Upgrade ZoneFlow into a clean, borderless, shadow-layered desktop studio (Fluent 2 / FancyZones inspired) with zero removed features, controls, or functionality.

**Architecture:** Keep the Rust+Axum backend, authoritative worker state, and all D1–D6 behavior untouched. All changes are frontend-only: new derived surface/elevation tokens in `app.css`, class/variant swaps in Svelte components, one pure thumbnail helper, and updates to the existing static token guards. No new dependencies, no backend API changes.

**Tech Stack:** Svelte 5 runes, Tailwind 4 (`@theme inline`), shadcn-svelte/Bits UI, Bun tests, rust-embed for `dist/`.

**Spec:** User's five-area brief (surface hierarchy & dual-layer shadows; borderless controls & micro-polish; profiles thumbnails & canvas tactility; contextual & compact layout with zero removed features; verification & contrast).

## Global Constraints

- No new dependencies. No backend API / workspace config changes. No new framework/runtime.
- Preserve D1–D6, authoritative worker state, native message loop, MoveWindow authority boundary.
- Preserve ≥24×24px interactive targets, focus rings, keyboard traversal, `prefers-reduced-motion`.
- Elevation/shadow tokens stay in `app.css` **only** — never in preset JSON or generated CSS (enforced by `shell-tokens.test.ts`).
- No hardcoded hex in shell/view/canvas components (enforced by static guards); `zone_tints` fallback is the sole documented exception.
- All existing controls remain in the DOM and keyboard-accessible — grouping is visual only.
- No multi-monitor support.

## Review Focus

1. **Dark-mode shadow strength** — weak `0.16` shadows vanish on dark surfaces; expect visible dual-layer key+ambient in all 4 combos. Test: updated `shell-tokens.test.ts` exact-token assertions (Task 1 Step 4).
2. **Exact-string static guards** — `shell-tokens.test.ts` and `views-tokens.test.ts` assert verbatim token/class strings; any rename breaks them. Test: run `bun test` after each task.
3. **Profile thumbnails without backend data** — `ProfileSummary` has only `zone_count`, no geometry. Expect a schematic wireframe derived from `zone_count`, not a fake "exact" preview. Test: new pure helper test (Task 3 Step 2).
4. **ZoneRect badge/title collision at small zones** — expect no overlap at 800×600 and with long labels. Test: geometry helper test + live viewport check (Task 4 Step 6, Task 7 Step 5).
5. **"Zero removed features"** — expect every secondary control still present and reachable after contextual grouping. Test: updated `views-tokens.test.ts` presence assertions + live keyboard traversal (Task 5 Step 4, Task 7 Step 5).

---

## File-by-file change map

| File | Responsibility in this plan |
|---|---|
| `frontend/src/app.css` | Derived surface tokens (`stage`, `bezel`, `taskbar`), dual-layer shadows, thin scrollbars, `tabular-nums` utility |
| `frontend/src/themes/presets/*.json` | **No change** (surface stepping derived in app.css, not per-preset) |
| `frontend/src/themes/generated/presets.css` | **No change** (regenerated only if presets change — they don't) |
| `frontend/src/lib/components/TopBar.svelte` | Nav/close micro-polish; no status chips added (guard forbids) |
| `frontend/src/lib/views/EditorView.svelte` | Recessed stage + bezel + taskbar strip; contextual control grouping |
| `frontend/src/lib/components/LeftRail/ProfilesPanel.svelte` | Wireframe thumbnails, 3px accent indicator, borderless cards |
| `frontend/src/lib/components/LeftRail/AppLibrary.svelte` | Borderless rows, monochrome icon polish |
| `frontend/src/lib/components/Canvas/ZoneCanvas.svelte` | Stage-aware canvas framing (no gesture changes) |
| `frontend/src/lib/components/Canvas/ZoneRect.svelte` | Badge/title layout fix, divider grip visibility |
| `frontend/src/lib/components/Inspector/ZoneInspector.svelte` | Borderless badges, input borders retained |
| `frontend/src/lib/components/StatusBar.svelte` | Consolidated status info, `tabular-nums`, borderless pill |
| `frontend/src/lib/views/HomeView.svelte` | Consolidated status chips, borderless rows |
| `frontend/src/lib/views/SettingsView.svelte` | `tabular-nums` on numeric inputs (focus rings already fixed) |
| `frontend/src/lib/state/profile-thumbnail.ts` | **New** pure helper: schematic wireframe from `zone_count` |
| `frontend/tests/shell-tokens.test.ts` | Update exact shadow-token assertions + allowlists |
| `frontend/tests/views-tokens.test.ts` | Update border/row assertions + control-presence assertions |
| `frontend/tests/canvas-tokens.test.ts` | Update grip/badge assertions if tokens added |
| `frontend/tests/profile-thumbnail.test.ts` | **New** test for the pure helper |
| `docs/visual-contrast-report.md` | Append new 4-combo contrast results |

---

## Task 1 — Surface hierarchy & dual-layer shadows

**Files:**
- Modify: `frontend/src/app.css`
- Test: `frontend/tests/shell-tokens.test.ts`

**Interfaces:**
- Consumes: existing `--background`, `--card`, `--muted`, `--foreground` preset tokens (unchanged).
- Produces: `--zf-stage`, `--zf-bezel`, `--zf-taskbar`, `--zf-shadow-key`, `--zf-shadow-ambient`, updated `--zf-shadow-1/2/3` and directional shadows; Tailwind utilities `--color-zf-stage`, `--color-zf-bezel`, `--color-zf-taskbar`.

- [ ] **Step 1: Add derived surface tokens.** In `app.css :root`, add:
  - `--zf-stage: color-mix(in oklab, var(--background) 92%, black 8%);` (recessed monitor well, light)
  - `--zf-bezel: color-mix(in oklab, var(--card) 96%, white 4%);` (elevated frame, light)
  - `--zf-taskbar: color-mix(in oklab, var(--zf-bezel) 88%, var(--muted) 12%);`
  In `app.css :root.dark`, override:
  - `--zf-stage: color-mix(in oklab, var(--background) 94%, black 6%);`
  - `--zf-bezel: color-mix(in oklab, var(--card) 92%, white 8%);`
  In `@theme`, map `--color-zf-stage: var(--zf-stage);`, `--color-zf-bezel: var(--zf-bezel);`, `--color-zf-taskbar: var(--zf-taskbar);`.

- [ ] **Step 2: Replace single-color shadow base with dual-layer key+ambient.** In `:root`:
  - `--zf-shadow-key: rgb(15 23 42 / 0.18);`
  - `--zf-shadow-ambient: rgb(15 23 42 / 0.10);`
  - `--zf-shadow-1: 0 1px 2px var(--zf-shadow-key), 0 2px 6px var(--zf-shadow-ambient);`
  - `--zf-shadow-2: 0 4px 10px var(--zf-shadow-key), 0 12px 28px var(--zf-shadow-ambient);`
  - `--zf-shadow-3: 0 12px 28px var(--zf-shadow-key), 0 32px 64px var(--zf-shadow-ambient);`
  In `:root.dark`:
  - `--zf-shadow-key: rgb(0 0 0 / 0.65);`
  - `--zf-shadow-ambient: rgb(0 0 0 / 0.40);`

- [ ] **Step 3: Remove inset white edge lines.** Replace `--zf-shadow-topbar/rail/inspector/status` with pure dual-layer directional shadows (no `inset … rgba(255,255,255,.05)`):
  - topbar: `0 2px 6px var(--zf-shadow-key), 0 8px 20px var(--zf-shadow-ambient);`
  - rail: `4px 0 10px var(--zf-shadow-key), 12px 0 28px var(--zf-shadow-ambient);`
  - inspector: `-4px 0 10px var(--zf-shadow-key), -12px 0 28px var(--zf-shadow-ambient);`
  - status: `0 -2px 6px var(--zf-shadow-key), 0 -8px 20px var(--zf-shadow-ambient);`
  - inset-ring: `inset 0 2px 6px var(--zf-shadow-key), inset 0 1px 2px var(--zf-shadow-ambient);`
  Keep the `@theme` utility mappings (`--shadow-zf-*` → `var(--zf-shadow-*)`) unchanged.

- [ ] **Step 4: Update `shell-tokens.test.ts`.** Replace the 14 verbatim old shadow strings with the new dual-layer strings. Change the "exactly 2 `--zf-shadow-color` declarations" check to assert two `--zf-shadow-key` and two `--zf-shadow-ambient` declarations, dark alpha > light alpha, and no `var(--foreground)` derivation. Keep the "app.css only" and allowlist checks intact.

- [ ] **Step 5: Verify.** Run `bun test frontend/tests/shell-tokens.test.ts` → PASS; `bun run check` → 0 errors/0 warnings.

## Task 2 — Borderless controls & micro-polish

**Files:**
- Modify: `frontend/src/app.css`, `frontend/src/lib/components/TopBar.svelte`, `frontend/src/lib/views/EditorView.svelte`, `frontend/src/lib/views/HomeView.svelte`, `frontend/src/lib/components/LeftRail/ProfilesPanel.svelte`, `frontend/src/lib/components/LeftRail/AppLibrary.svelte`, `frontend/src/lib/components/Inspector/ZoneInspector.svelte`, `frontend/src/lib/components/StatusBar.svelte`, `frontend/src/lib/views/SettingsView.svelte`
- Test: `frontend/tests/views-tokens.test.ts`, `frontend/tests/shell-tokens.test.ts`

**Interfaces:**
- Consumes: `focusRing` const convention, `shadow-zf-1/2/3` utilities from Task 1, `--color-zf-*` surface tokens.
- Produces: borderless card/row/pill styling, `tabular-nums` utility, thin scrollbars.

- [ ] **Step 1: Scrollbars + tabular utility.** In `app.css @layer base`, add `scrollbar-width: thin; scrollbar-color: color-mix(in oklab, var(--muted-foreground) 45%, transparent) transparent;` plus `::-webkit-scrollbar { width: 8px; height: 8px }`, `::-webkit-scrollbar-thumb { background: color-mix(in oklab, var(--muted-foreground) 45%, transparent); border-radius: 999px }`, `::-webkit-scrollbar-track { background: transparent }`. Add `.tabular-nums { font-variant-numeric: tabular-nums; }`.

- [ ] **Step 2: Button variant swaps.** In `EditorView.svelte`, change `variant="outline"` → `variant="secondary"` for Add, Split ↔, Split ↕, Merge, Wizard, Assign app, Apply, Launch & Arrange; keep `variant="default"` on Save and Enable layout; keep `variant="ghost"` on Undo/Redo/Remove/Inspector/Preview/Revert/Disable layout. In `HomeView.svelte`, change `variant="outline"` → `variant="secondary"` for Apply, Launch & Arrange, New profile, per-profile Apply. Add `hover:shadow-zf-1` to swapped buttons; keep `focusRing` on every button.

- [ ] **Step 3: Remove decorative 1px borders.** In `ProfilesPanel.svelte`, replace selected card `ring-1 ring-inset ring-zf-accent/50` with `shadow-zf-1` (the 3px accent bar is added in Task 3). In `AppLibrary.svelte`, remove `border-b border-[color:var(--zf-hairline)]` from draggable rows; rely on `gap` + `hover:bg-zf-raised`. In `HomeView.svelte`, remove `border-b border-[color:var(--zf-hairline)]` from profile rows. Keep `border border-border` / `focus-visible:border-primary` on all `<input>`/`<select>` call sites.

- [ ] **Step 4: tabular-nums.** Add `tabular-nums` to `StatusBar.svelte` numeric spans (zones, work area, grid, selected), `EditorView.svelte` ratio input, `SettingsView.svelte` numeric inputs. Keep the inline `font-variant-numeric: tabular-nums` in `ZoneRect.svelte`.

- [ ] **Step 5: Monochrome icon polish.** Standardize toolbar icons to `size={14}` with `text-zf-muted`; active state `text-zf-accent`. Remove colored icon variants where present.

- [ ] **Step 6: Update static guards.** In `views-tokens.test.ts`, replace the `border-[color:var(--zf-hairline)]` presence assertions for `library`/`home` with assertions that rows use `hover:bg-zf-raised` and no `border-b border-[color:var(--zf-hairline)]`; keep input-border and focus-ring assertions unchanged. In `shell-tokens.test.ts`, keep `expect(read(topBarPath)).toContain('shadow-zf-1')` and the no-status-chips assertions unchanged.

- [ ] **Step 7: Verify.** Run `bun test` → PASS; `bun run check` → 0 errors/0 warnings.

## Task 3 — Profile thumbnails & accent indicator

**Files:**
- Create: `frontend/src/lib/state/profile-thumbnail.ts`
- Test: `frontend/tests/profile-thumbnail.test.ts`
- Modify: `frontend/src/lib/components/LeftRail/ProfilesPanel.svelte`

**Interfaces:**
- Consumes: `profile.zone_count` from `ProfileSummary` (`name`, `zone_count`, `applied`, `selected`).
- Produces: `thumbnailRects(zoneCount: number): Array<{ x: number; y: number; w: number; h: number }>` — normalized 0–100 schematic rectangles.

- [ ] **Step 1: Write the failing test.** Create `frontend/tests/profile-thumbnail.test.ts` importing `thumbnailRects` from `../src/lib/state/profile-thumbnail`. Assert: count 1 → one full rect `{x:0,y:0,w:100,h:100}`; count 2 → two non-overlapping vertical halves; count 3 → three non-overlapping rects; counts 4/5/6 → that many non-overlapping rects; all rects within 0–100; invalid counts (0, negative, >6) clamp to 1; same input returns deep-equal output.

- [ ] **Step 2: Run test to verify it fails.** Run `bun test frontend/tests/profile-thumbnail.test.ts` → FAIL with "Cannot find module".

- [ ] **Step 3: Implement the helper.** Create `profile-thumbnail.ts` with a `SCHEMATIC` map for counts 1–6 (1 = full; 2 = vertical halves; 3 = one half + two stacked quarters; 4 = quadrants; 5 = three columns with one split; 6 = three columns each split). Clamp `zoneCount < 1 || zoneCount > 6` to 1. Document in a comment that this is schematic, not exact geometry (backend DTO has no per-profile rectangles).

- [ ] **Step 4: Run test to verify it passes.** Run `bun test frontend/tests/profile-thumbnail.test.ts` → PASS.

- [ ] **Step 5: Render in ProfilesPanel.** In `ProfilesPanel.svelte`, import `thumbnailRects`. Inside each profile card, before the load button, render a 40×24 `<svg viewBox="0 0 100 100" class="h-6 w-10 shrink-0 rounded-sm bg-zf-stage">` with `{#each thumbnailRects(profile.zone_count) as r}` → `<rect x={r.x} y={r.y} width={r.w} height={r.h} fill="var(--zf-accent)" fill-opacity={0.18} stroke="var(--zf-accent)" stroke-width={2} />`. Add a `w-[3px] shrink-0 rounded-full bg-zf-accent` vertical indicator on the selected card and `bg-zf-border` on others. Keep load button, badges, and Rename/Duplicate/Delete buttons unchanged.

- [ ] **Step 6: Verify.** Run `bun test` → PASS; `bun run check` → 0 errors/0 warnings.

> **Constraint note:** Exact per-profile geometry would require extending the backend `ProfileSummary` DTO with zone rectangles — a backend API change out of scope under the frozen constraints. This plan uses the schematic approach; exact thumbnails require separate approval.

## Task 4 — Canvas stage & ZoneRect tactility

**Files:**
- Modify: `frontend/src/lib/views/EditorView.svelte`, `frontend/src/lib/components/Canvas/ZoneCanvas.svelte`, `frontend/src/lib/components/Canvas/ZoneRect.svelte`
- Test: `frontend/tests/canvas-tokens.test.ts`, `frontend/tests/views-tokens.test.ts`

**Interfaces:**
- Consumes: `--zf-stage`, `--zf-bezel`, `--zf-taskbar` from Task 1; existing `canvas-*` tokens.
- Produces: recessed stage markup, badge top-right transform, grip stroke dashes.

- [ ] **Step 1: Recessed stage in EditorView.** Replace the current canvas frame `<div class="relative my-auto min-h-[320px] … rounded-lg bg-zf-surface shadow-zf-1 …">` with a three-layer structure: outer `<div class="relative my-auto min-h-[320px] … rounded-lg bg-zf-stage shadow-zf-inset-ring p-2">`, inner `<div class="relative h-full w-full overflow-hidden rounded-md bg-zf-bezel shadow-zf-2">` containing `<ZoneCanvas … />`, and a bottom strip `<div class="flex h-1.5 items-center justify-center bg-zf-taskbar"><span class="h-1 w-6 rounded-full bg-zf-muted-foreground/40"></span></div>`. Keep the existing `max-h-[calc(...)]` aspect-ratio caps and `my-auto` centering on the outer div. Keep the mode hint overlay inside the inner div.

- [ ] **Step 2: ZoneCanvas unchanged behavior.** Confirm `ZoneCanvas.svelte` still uses `fill="var(--canvas-bg)"` for the background rect and `var(--canvas-grid)` for the grid — no gesture/geometry changes.

- [ ] **Step 3: Fix badge/title overlap in ZoneRect.** Change the number badge group transform from `translate(${x + pad}, ${y + pad})` to `translate(${x + w - pad - badgeSize}, ${y + pad})` (top-right). Change the label group transform from `translate(${x + pad}, ${y + pad + badgeSize + pad * 0.6})` to `translate(${x + pad}, ${y + pad})` (top-left, same row as badge). Truncate the zone label so it never reaches the badge: compute `labelMaxWidth = Math.max(0, w - badgeSize - pad * 3)` and clip the label text with an SVG `<clipPath>` rect of that width (or use `textLength`/`lengthAdjust` only when needed). Keep the `showInfo` bottom-right readout unchanged.

- [ ] **Step 4: Divider grip visibility.** In `ZoneRect.svelte`, raise shared handle `fill-opacity` from `0.24` to `0.38` (outer stays `0.2`). For each shared handle, add three short centered dashes along the divider axis using `stroke="var(--canvas-handle-shared)" stroke-opacity={0.9} stroke-width={1.5}` (vertical: three horizontal lines at 1/3, 1/2, 2/3 of handle height; horizontal: three vertical lines at 1/3, 1/2, 2/3 of handle width). Keep pointer geometry and `onpointerdown` unchanged.

- [ ] **Step 5: Update static guards.** In `canvas-tokens.test.ts`, add assertions that `ZoneRect.svelte` contains `var(--canvas-handle-shared)` stroke dashes and the top-right badge transform. In `views-tokens.test.ts`, add assertions that `EditorView.svelte` contains `bg-zf-stage`, `bg-zf-bezel`, `bg-zf-taskbar`; keep the existing `bg-zf-surface shadow-zf-1` canvas-frame assertion by applying it to the new bezel div.

- [ ] **Step 6: Verify.** Run `bun test` → PASS; `bun run check` → 0 errors/0 warnings.

## Task 5 — Contextual & compact Editor layout (zero removed features)

**Files:**
- Modify: `frontend/src/lib/views/EditorView.svelte`
- Test: `frontend/tests/views-tokens.test.ts`

**Interfaces:**
- Consumes: all existing canvas command methods (`addZone`, `undo`, `redo`, `splitSelected`, `startMerge`, `removeSelected`), action helpers (`doSave`, `doApply`, `doPreview`, `doRevert`, `doDisable`, `doEnable`), callbacks (`onwizard`, `onpick`).
- Produces: three visual tiers; every control still present in DOM.

- [ ] **Step 1: Restructure toolbars into three tiers.** Tier A (always visible, primary): mode toggle, compact profile selector, `Add`, `Save`, `Apply`, `Launch & Arrange`. Tier B (always visible, compact): `Undo`/`Redo`, `Split ↔`/`↕`, `Merge`, `Remove`, `ratio`, `Gap`. Tier C (always visible, compact icon-only with tooltips): `Wizard`, `Assign app`, `Inspector`, `Preview`, `Revert`, `Disable layout`/`Enable layout`. `Inspector` stays a short-label button always one click away; the rest are icon-only with `title` + `aria-label` tooltips. **No `<details>`/`<summary>`** — all controls remain visible in the DOM and keyboard-reachable at every breakpoint.

- [ ] **Step 2: Replace 1px separators.** Remove the three `<span class="mx-2 h-5 w-px bg-zf-border">` separators; use `gap-3` spacing plus a subtle `shadow-zf-1` group container per tier.

- [ ] **Step 3: Keep banner and results in place.** The warning/dirty banner and `<ApplyResults />` stay exactly where they are in the file.

- [ ] **Step 4: Update static guard.** In `views-tokens.test.ts`, add assertions that `EditorView.svelte` still contains every control (label or `aria-label`/`title`): `Undo`, `Redo`, `Split ↔`, `Split ↕`, `Merge`, `Remove`, `ratio`, `Gap`, `Wizard`, `Assign app`, `Inspector`, `Preview`, `Revert`, `Disable layout`, `Enable layout`, `Save`, `Apply`, `Launch & Arrange`; assert `Inspector` is a short-label button (not icon-only) and that no `<details>`/`<summary>` wrapper exists. Keep pane-width assertions (`w-60 shrink-0`, `w-80 shrink-0`, `h-2/5 min-h-0`) unchanged.

- [ ] **Step 5: Verify.** Run `bun test` → PASS; `bun run check` → 0 errors/0 warnings.

## Task 6 — Status consolidation (all info retained)

**Files:**
- Modify: `frontend/src/lib/components/StatusBar.svelte`, `frontend/src/lib/views/HomeView.svelte`
- Test: `frontend/tests/shell-tokens.test.ts`, `frontend/tests/views-tokens.test.ts`

**Interfaces:**
- Consumes: `store.snapshot` fields (`zones`, `status.work_area`, `settings.grid_cols/grid_rows`, `selected_zone`, `enabled`, `dirty`, `applied`, `selected`), `store.connection`, `duplicateAssignments(zones)`.
- Produces: two borderless status clusters; all six state facts still visible.

- [ ] **Step 1: Confirm TopBar has no chips.** `shell-tokens.test.ts` asserts TopBar contains no `applied`/`selected`/`saved`/`layout` chips and no `<Badge>`. Do not add chips to `TopBar.svelte`. Consolidation happens in `StatusBar.svelte` and `HomeView.svelte`.

- [ ] **Step 2: StatusBar clusters.** In `StatusBar.svelte`, group into two borderless clusters: left `zones · work area · grid · selected` with `tabular-nums` on numeric values; right `layout enabled/disabled` + duplicate warning + `connected` pill. Keep every existing `<span>` and the `AlertTriangle` warning; remove no information.

- [ ] **Step 3: HomeView borderless badges.** In `HomeView.svelte`, keep the hero's `Applied profile`, `Selected`, `Work area`, `Layout enabled/disabled`, `Unsaved draft` badges but remove any `border` class from them; use `bg-success/15`, `bg-warning/15`, `bg-destructive/15` tinted pills. Keep all action buttons unchanged.

- [ ] **Step 4: Update static guards only if class strings change.** Keep `shell-tokens.test.ts` no-chips assertions and `views-tokens.test.ts` presence assertions intact; update only exact class strings that were intentionally changed.

- [ ] **Step 5: Verify.** Run `bun test` → PASS; `bun run check` → 0 errors/0 warnings.

## Task 7 — Verification & contrast

**Files:**
- Modify: `docs/visual-contrast-report.md`
- Gates: frontend + Rust + deployment

**Interfaces:**
- Consumes: all tokens from Tasks 1–6.
- Produces: append-only contrast section; green gates; deployed binary.

- [ ] **Step 1: Contrast calculation.** Extend the WCAG calculation to `--zf-stage`, `--zf-bezel`, `--zf-taskbar`, and the accent bar against each surface, for all 4 combos (zoneflow-amber/caffeine × light/dark). Append results to `docs/visual-contrast-report.md` with the same method/threshold framing as the existing report. Mark any below-threshold pair as a finding, not a silent pass.

- [ ] **Step 2: Frontend gates.** Run `bun run check` → 0 errors/0 warnings; `bun test` → all pass; `bun run build` → success; `bun run themes:check` → current.

- [ ] **Step 3: Deploy locally.** Sync `frontend/dist/*` → root `dist/` (clear first), touch `src/web/assets.rs`, stop the running app, `cargo build --release`, relaunch, verify served HTML is byte-identical to `frontend/dist/index.html` and hashed assets return HTTP 200.

- [ ] **Step 4: Rust gates.** Run `cargo test` → pass; `cargo clippy --all-targets -- -D warnings` → clean; `cargo fmt --check` → clean.

- [ ] **Step 5: Live browser pass.** At 1440×900, 1024×768, 800×600 across all 4 theme combos: verify no badge/title overlap, visible focus rings, all Tier C controls reachable by keyboard, no console errors. Report honestly what was and wasn't visually verified — do not claim manual verification that was not performed.

---

## Approval — GRANTED 2026-11-29

1. **Schematic thumbnails** approved (no backend DTO change). Exact geometry can be added later if desired.
2. **Tier C flattened** — no `<details>`/`<summary>`. Compact icon-only row with tooltips; `Inspector` stays a short-label button always one click away.
3. **Derived tokens in `app.css`** approved — preset JSON and schema/generator untouched.
4. **Execution:** task-by-task with verification after each task, one code subagent at a time followed by one audit subagent, per the standing rule.
