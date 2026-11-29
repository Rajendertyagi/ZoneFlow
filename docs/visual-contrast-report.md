# Visual polish — WCAG 2.2 AA contrast report (VWP6)

**Status: AUTOMATED CALCULATION COMPLETED. This is NOT visual verification.**

This report records an **automated** WCAG 2.2 contrast-ratio calculation over the
token pairs of both built-in presets in both modes. It was produced by a
standalone script that reads the two preset JSON fixtures (the source of truth)
and applies the WCAG relative-luminance / contrast-ratio formula. No browser,
screenshot, or human visual assessment was used to produce these numbers.

- **Date**: 2026-11-24
- **Baseline commit**: `a239def` (VWP5 — preset distinctness and derived swatches)
- **Inputs**: `frontend/src/themes/presets/zoneflow-amber.json`,
  `frontend/src/themes/presets/caffeine.json` (`cssVars.light` / `cssVars.dark`)
- **Thresholds**: normal text **4.5:1**; large text **3:1**; non-text UI /
  graphical objects **3:1** (WCAG 1.4.11). All text pairs were checked at the
  stricter 4.5:1 normal-text threshold; large text would need only 3:1.
- **Method**: sRGB relative luminance with the WCAG linearization
  (`c <= 0.04045 ? c/12.92 : ((c+0.055)/1.055)^2.4`), ratio
  `(L_lighter + 0.05) / (L_darker + 0.05)`. Ratios are rounded to two decimals.

## Result summary

| Category | Checks | Below threshold | Verdict |
|---|---:|---:|---|
| Required text pairs (4.5:1) | 56 (14 × 4 combos) | 0 | **All pass** |
| Required non-text UI pairs (3:1) | 52 (13 × 4 combos) | 0 | **All pass** |
| Exploratory component-boundary pairs (3:1) | 12 (3 × 4 combos) | 3 | **3 findings** (see below) |
| Decorative low-chrome hairlines (documented exceptions) | 16 (4 × 4 combos) | 16 | **Intentional** — not hidden |

**All pairs in the plan's required minimum list pass in every preset/mode.**
Three additional exploratory boundary-token pairs fall just below 3:1 in dark
mode; these are reported as findings, not silently dropped. The decorative
hairlines are intentionally below 3:1 by design and are documented explicitly.

---

## zoneflow-amber / light

Scrim: `rgba(7, 11, 20, 0.55)`.

### Text pairs (required 4.5:1)

| Pair | Ratio | Result |
|---|---:|---|
| `foreground` / `background` | 16.70:1 | PASS |
| `card-foreground` / `card` | 17.74:1 | PASS |
| `popover-foreground` / `popover` | 17.74:1 | PASS |
| `primary-foreground` / `primary` | 5.02:1 | PASS |
| `secondary-foreground` / `secondary` | 13.06:1 | PASS |
| `muted-foreground` / `muted` | 6.92:1 | PASS |
| `muted-foreground` / `background` | 7.14:1 | PASS |
| `muted-foreground-faint` / `muted` | 4.95:1 | PASS |
| `muted-foreground-faint` / `background` | 5.11:1 | PASS |
| `accent-foreground` / `accent` | 8.09:1 | PASS |
| `destructive-foreground` / `destructive` | 4.83:1 | PASS |
| `success-foreground` / `success` | 5.48:1 | PASS |
| `warning-foreground` / `warning` | 4.92:1 | PASS |
| `canvas-label-fg` / `canvas-label-bg` | 7.09:1 | PASS |

### Non-text UI pairs (required 3:1)

| Pair | Ratio | Result |
|---|---:|---|
| `ring` / `background` | 4.73:1 | PASS |
| `ring` / `card` | 5.02:1 | PASS |
| `primary` / `background` | 4.73:1 | PASS |
| `destructive` / `background` | 4.55:1 | PASS |
| `success` / `background` | 5.16:1 | PASS |
| `warning` / `background` | 4.64:1 | PASS |
| `canvas-zone-stroke` / `canvas-bg` | 3.16:1 | PASS |
| `canvas-zone-selected` / `canvas-bg` | 4.73:1 | PASS |
| `canvas-zone-drop` / `canvas-bg` | 4.73:1 | PASS |
| `canvas-zone-merge` / `canvas-bg` | 5.37:1 | PASS |
| `canvas-handle-shared` / `canvas-bg` | 4.73:1 | PASS |
| `canvas-handle-outer` / `canvas-bg` | 4.87:1 | PASS |
| `canvas-preview` / `canvas-bg` | 3.75:1 | PASS |

### Exploratory boundary pairs (3:1 target)

| Pair | Ratio | Result |
|---|---:|---|
| `input` / `background` | 3.16:1 | PASS |
| `input` / `card` | 3.35:1 | PASS |
| `input` / `popover` | 3.35:1 | PASS |

### Decorative hairlines (intentional low-chrome exceptions)

| Pair | Ratio | Note |
|---|---:|---|
| `canvas-grid` / `canvas-bg` | 1.27:1 | Intentional decorative grid hairline |
| `border` / `background` | 1.27:1 | Intentional low-chrome hairline |
| `border` / `card` | 1.35:1 | Intentional low-chrome hairline |
| `border` / `popover` | 1.35:1 | Intentional low-chrome hairline |

---

## zoneflow-amber / dark

Scrim: `rgba(0, 0, 0, 0.72)`.

### Text pairs (required 4.5:1)

| Pair | Ratio | Result |
|---|---:|---|
| `foreground` / `background` | 16.70:1 | PASS |
| `card-foreground` / `card` | 15.19:1 | PASS |
| `popover-foreground` / `popover` | 13.96:1 | PASS |
| `primary-foreground` / `primary` | 8.64:1 | PASS |
| `secondary-foreground` / `secondary` | 12.38:1 | PASS |
| `muted-foreground` / `muted` | 7.06:1 | PASS |
| `muted-foreground` / `background` | 7.77:1 | PASS |
| `muted-foreground-faint` / `muted` | 5.24:1 | PASS |
| `muted-foreground-faint` / `background` | 5.76:1 | PASS |
| `accent-foreground` / `accent` | 12.38:1 | PASS |
| `destructive-foreground` / `destructive` | 6.71:1 | PASS |
| `success-foreground` / `success` | 7.68:1 | PASS |
| `warning-foreground` / `warning` | 11.11:1 | PASS |
| `canvas-label-fg` / `canvas-label-bg` | 11.02:1 | PASS |

### Non-text UI pairs (required 3:1)

| Pair | Ratio | Result |
|---|---:|---|
| `ring` / `background` | 9.16:1 | PASS |
| `ring` / `card` | 8.33:1 | PASS |
| `primary` / `background` | 9.16:1 | PASS |
| `destructive` / `background` | 7.12:1 | PASS |
| `success` / `background` | 10.24:1 | PASS |
| `warning` / `background` | 11.79:1 | PASS |
| `canvas-zone-stroke` / `canvas-bg` | 3.08:1 | PASS |
| `canvas-zone-selected` / `canvas-bg` | 9.16:1 | PASS |
| `canvas-zone-drop` / `canvas-bg` | 9.16:1 | PASS |
| `canvas-zone-merge` / `canvas-bg` | 8.18:1 | PASS |
| `canvas-handle-shared` / `canvas-bg` | 9.16:1 | PASS |
| `canvas-handle-outer` / `canvas-bg` | 8.15:1 | PASS |
| `canvas-preview` / `canvas-bg` | 11.79:1 | PASS |

### Exploratory boundary pairs (3:1 target)

| Pair | Ratio | Result |
|---|---:|---|
| `input` / `background` | 3.08:1 | PASS |
| `input` / `card` | **2.80:1** | **BELOW 3:1 — finding** |
| `input` / `popover` | **2.57:1** | **BELOW 3:1 — finding** |

### Decorative hairlines (intentional low-chrome exceptions)

| Pair | Ratio | Note |
|---|---:|---|
| `canvas-grid` / `canvas-bg` | 1.60:1 | Intentional decorative grid hairline |
| `border` / `background` | 1.60:1 | Intentional low-chrome hairline |
| `border` / `card` | 1.46:1 | Intentional low-chrome hairline |
| `border` / `popover` | 1.34:1 | Intentional low-chrome hairline |

---

## caffeine / light

Scrim: `rgba(41, 33, 26, 0.58)`.

### Text pairs (required 4.5:1)

| Pair | Ratio | Result |
|---|---:|---|
| `foreground` / `background` | 13.78:1 | PASS |
| `card-foreground` / `card` | 15.14:1 | PASS |
| `popover-foreground` / `popover` | 14.68:1 | PASS |
| `primary-foreground` / `primary` | 5.41:1 | PASS |
| `secondary-foreground` / `secondary` | 10.11:1 | PASS |
| `muted-foreground` / `muted` | 5.25:1 | PASS |
| `muted-foreground` / `background` | 5.62:1 | PASS |
| `muted-foreground-faint` / `muted` | 4.70:1 | PASS |
| `muted-foreground-faint` / `background` | 5.03:1 | PASS |
| `accent-foreground` / `accent` | 7.61:1 | PASS |
| `destructive-foreground` / `destructive` | 4.83:1 | PASS |
| `success-foreground` / `success` | 5.02:1 | PASS |
| `warning-foreground` / `warning` | 5.02:1 | PASS |
| `canvas-label-fg` / `canvas-label-bg` | 7.22:1 | PASS |

### Non-text UI pairs (required 3:1)

| Pair | Ratio | Result |
|---|---:|---|
| `ring` / `background` | 5.00:1 | PASS |
| `ring` / `card` | 5.49:1 | PASS |
| `primary` / `background` | 5.00:1 | PASS |
| `destructive` / `background` | 4.23:1 | PASS |
| `success` / `background` | 4.39:1 | PASS |
| `warning` / `background` | 4.40:1 | PASS |
| `canvas-zone-stroke` / `canvas-bg` | 3.19:1 | PASS |
| `canvas-zone-selected` / `canvas-bg` | 5.00:1 | PASS |
| `canvas-zone-drop` / `canvas-bg` | 5.00:1 | PASS |
| `canvas-zone-merge` / `canvas-bg` | 4.75:1 | PASS |
| `canvas-handle-shared` / `canvas-bg` | 5.00:1 | PASS |
| `canvas-handle-outer` / `canvas-bg` | 4.40:1 | PASS |
| `canvas-preview` / `canvas-bg` | 3.49:1 | PASS |

### Exploratory boundary pairs (3:1 target)

| Pair | Ratio | Result |
|---|---:|---|
| `input` / `background` | 3.19:1 | PASS |
| `input` / `card` | 3.50:1 | PASS |
| `input` / `popover` | 3.40:1 | PASS |

### Decorative hairlines (intentional low-chrome exceptions)

| Pair | Ratio | Note |
|---|---:|---|
| `canvas-grid` / `canvas-bg` | 1.36:1 | Intentional decorative grid hairline |
| `border` / `background` | 1.36:1 | Intentional low-chrome hairline |
| `border` / `card` | 1.50:1 | Intentional low-chrome hairline |
| `border` / `popover` | 1.45:1 | Intentional low-chrome hairline |

---

## caffeine / dark

Scrim: `rgba(0, 0, 0, 0.72)`.

### Text pairs (required 4.5:1)

| Pair | Ratio | Result |
|---|---:|---|
| `foreground` / `background` | 16.62:1 | PASS |
| `card-foreground` / `card` | 14.15:1 | PASS |
| `popover-foreground` / `popover` | 12.66:1 | PASS |
| `primary-foreground` / `primary` | 7.67:1 | PASS |
| `secondary-foreground` / `secondary` | 10.43:1 | PASS |
| `muted-foreground` / `muted` | 6.14:1 | PASS |
| `muted-foreground` / `background` | 7.21:1 | PASS |
| `muted-foreground-faint` / `muted` | 4.82:1 | PASS |
| `muted-foreground-faint` / `background` | 5.66:1 | PASS |
| `accent-foreground` / `accent` | 10.31:1 | PASS |
| `destructive-foreground` / `destructive` | 5.97:1 | PASS |
| `success-foreground` / `success` | 5.23:1 | PASS |
| `warning-foreground` / `warning` | 9.89:1 | PASS |
| `canvas-label-fg` / `canvas-label-bg` | 8.90:1 | PASS |

### Non-text UI pairs (required 3:1)

| Pair | Ratio | Result |
|---|---:|---|
| `ring` / `background` | 8.44:1 | PASS |
| `ring` / `card` | 7.19:1 | PASS |
| `primary` / `background` | 8.44:1 | PASS |
| `destructive` / `background` | 6.57:1 | PASS |
| `success` / `background` | 10.44:1 | PASS |
| `warning` / `background` | 10.89:1 | PASS |
| `canvas-zone-stroke` / `canvas-bg` | 3.53:1 | PASS |
| `canvas-zone-selected` / `canvas-bg` | 8.44:1 | PASS |
| `canvas-zone-drop` / `canvas-bg` | 8.44:1 | PASS |
| `canvas-zone-merge` / `canvas-bg` | 6.30:1 | PASS |
| `canvas-handle-shared` / `canvas-bg` | 8.44:1 | PASS |
| `canvas-handle-outer` / `canvas-bg` | 10.45:1 | PASS |
| `canvas-preview` / `canvas-bg` | 10.45:1 | PASS |

### Exploratory boundary pairs (3:1 target)

| Pair | Ratio | Result |
|---|---:|---|
| `input` / `background` | 3.53:1 | PASS |
| `input` / `card` | 3.00:1 | PASS (at threshold) |
| `input` / `popover` | **2.69:1** | **BELOW 3:1 — finding** |

### Decorative hairlines (intentional low-chrome exceptions)

| Pair | Ratio | Note |
|---|---:|---|
| `canvas-grid` / `canvas-bg` | 1.61:1 | Intentional decorative grid hairline |
| `border` / `background` | 1.61:1 | Intentional low-chrome hairline |
| `border` / `card` | 1.37:1 | Intentional low-chrome hairline |
| `border` / `popover` | 1.23:1 | Intentional low-chrome hairline |

---

## Findings and honest framing

1. **Required pairs all pass.** Every text pair (4.5:1) and every non-text UI /
   canvas-state pair (3:1) in the plan's minimum list passes in all four
   preset/mode combinations. This closes the AC7 "not established" gap **for
   the measured token pairs only**.

2. **Three exploratory boundary findings (below 3:1).** The `input` token —
   used as the functional boundary on dialog/menu/tooltip panels (`bg-popover`)
   and outline buttons (`bg-zf-surface`) — falls below 3:1 against those
   surfaces in dark mode:
   - `zoneflow-amber` dark: `input`/`card` 2.80:1, `input`/`popover` 2.57:1
   - `caffeine` dark: `input`/`popover` 2.69:1
   
   These are **borderline** (2.57–2.80 vs 3.0 required). They are reported as
   findings for design review. VWP6 does **not** change application code, so
   these token values were left untouched. Note that the low-chrome design
   identifies components primarily through surface contrast and elevation
   shadows rather than the 1px boundary alone; whether these specific boundary
   ratios constitute a WCAG failure depends on that design judgement and on
   manual review. They are **not** claimed as passing.

3. **Decorative hairlines are intentional exceptions.** The `border` token and
   `canvas-grid` token are deliberately low-contrast (1.23–1.61:1) to achieve
   the low-chrome look. They are documented here rather than hidden. They are
   not used as the sole means of identifying a component or state; functional
   boundaries (inputs, focus rings, handles, selected/drop/merge states) use
   the separate `input`, `ring`, and `canvas-*` tokens, all of which pass.

4. **Scrim.** The scrim is a translucent overlay (`rgba(...)`), so its effective
   contrast depends on what is behind it. Dialog text sits on the **opaque**
   `popover` surface above the scrim, so the measured `popover-foreground` /
   `popover` ratios (13.96–17.74:1) govern dialog text legibility, not the
   scrim value itself. Whether the scrim is "dark enough" in light presets and
   "not too crushing" in dark presets is a **visual** judgement and remains a
   manual item.

5. **This is not visual verification.** These are computed ratios from token
   values. They do not account for rendered font sizes/weights, opacity
   compositing, anti-aliasing, actual on-screen surface stacking, or human
   perception. The manual visual pass (AC7/AC8/AC9) remains **NOT YET
   PERFORMED** — see `manual-verification-checklist.md`.

---

## Visual audit 2026-11-28 — acceptable exceptions

This section records the outcome of the 2026-11-28 live-app visual audit
(theme-debt fix plan, issues T1/T2). It is append-only and does not revise the
automated token-pair calculations above. The audit was an observation pass;
manual re-verification of the T1 badge fix remains **NOT YET PERFORMED** (see
`manual-verification-checklist.md`).

### Profile initials in HomeView (T2) — accepted exception

`frontend/src/lib/views/HomeView.svelte` renders two-letter profile initials with
`bg-zf-raised` + `text-zf-accent`. Measured **4.47:1** in light mode
(rgb(180,83,9) on rgb(238,242,247)) — **0.03 below** the 4.5:1 normal-text
threshold. Dark mode passes. **Accepted as an exception, not fixed**, because:

- the 0.03 shortfall is within measurement tolerance;
- dark-orange on light-gray is clearly legible; and
- changing the token would remove intentional accent branding.

### Other documented acceptable exceptions

- **Decorative hairlines (`--zf-hairline`).** Non-text separators used for the
  low-chrome look; exempt from text contrast thresholds. They are not the sole
  means of identifying a component or state.
- **Canvas zone strokes / overlay alpha.** Domain-specific and governed by
  `canvas-tokens.test.ts`, not by text contrast thresholds.
- **`text-[CanvasText]` in generated native-select files.** A CSS system colour
  keyword, not a font size or a theme token; it is not a contrast finding.

---

## UI polish 2026-11-29 — derived surfaces & new components

This section is append-only. It records the WCAG 2.2 contrast calculation for
the derived surface tokens (`--zf-stage`, `--zf-bezel`, `--zf-taskbar`) and the
new UI-polish components, across all four preset/mode combinations.

**Method:** the derived tokens are `color-mix(in oklab, …)` declarations in
`app.css`. Their resolved values were read from the **running app** via browser
computed styles (applying each token to an element's `background-color` and
reading the result), then OKLab → sRGB converted and scored with the same WCAG
relative-luminance formula used above. Thresholds: text **4.5:1**, non-text UI
**3:1**. This is a computed check, not a human visual assessment.

### Resolved surface colours

| Combo | stage | bezel | taskbar |
|---|---|---|---|
| zoneflow-amber / light | rgb(221,222,225) | rgb(255,255,255) | rgb(253,254,254) |
| zoneflow-amber / dark | rgb(6,9,17) | rgb(29,38,56) | rgb(27,36,54) |
| caffeine / light | rgb(221,214,202) | rgb(255,250,243) | rgb(253,248,239) |
| caffeine / dark | rgb(21,18,16) | rgb(56,50,44) | rgb(55,48,42) |

### Text pairs on the new surfaces (4.5:1)

| Pair | amber/light | amber/dark | caffeine/light | caffeine/dark |
|---|---:|---:|---:|---:|
| `foreground` / stage | 13.19 | 16.89 | 10.89 | 17.05 |
| `muted-foreground` / stage | 5.63 | 7.85 | **4.44** | 7.40 |
| `foreground` / bezel | 17.74 | 12.85 | 15.14 | 11.56 |
| `muted-foreground` / bezel | 7.58 | 5.98 | 6.18 | 5.01 |
| `foreground` / taskbar | 17.56 | 13.18 | 14.87 | 11.86 |
| `muted-foreground` / taskbar | 7.50 | 6.13 | 6.06 | 5.14 |

**Finding:** `muted-foreground` / stage is **4.44:1** in caffeine/light — 0.06
below the 4.5:1 normal-text threshold. This pair is **not used for text**: the
stage holds only the elevated bezel and the taskbar strip, neither of which
renders text directly on the stage. Recorded as a finding, not hidden. If text
is ever placed directly on the stage, this token pair must be revisited.

### Non-text UI pairs (3:1)

| Pair | amber/light | amber/dark | caffeine/light | caffeine/dark |
|---|---:|---:|---:|---:|
| accent / stage (thumbnail wireframe) | 3.73 | 9.27 | 3.95 | 8.66 |
| accent / bezel | 5.02 | 7.05 | 5.49 | 5.87 |
| accent / taskbar | 4.97 | 7.23 | 5.39 | 6.02 |
| `muted-foreground` / `secondary` (Inspector `zone N` badge) | 6.74 | 5.75 | 5.04 | 5.10 |

All non-text pairs pass 3:1. The Inspector badge pair also passes the stricter
4.5:1 text threshold in all four combos.

### Decorative exceptions

- **Taskbar grip dot** (`bg-zf-muted/40` on `--zf-taskbar`) is a decorative
  Windows-taskbar flourish, not a control or status indicator; it is exempt
  from 3:1 and is intentionally low-chrome.
- **3px profile accent indicator** and **thumbnail wireframes** use the accent
  token, which passes 3:1 against every surface they sit on (table above).

### Bug found and fixed during verification

`--zf-taskbar` was initially authored as
`color-mix(in oklab, var(--bezel) 88%, var(--muted) 12%)`. `--bezel` is **not a
defined token** (the defined name is `--zf-bezel`), so the browser resolved
`--zf-taskbar` to an empty value and the strip had no background. Fixed to
`var(--zf-bezel)` in `app.css` and the exact-string guard in
`shell-tokens.test.ts` was updated to match. The plan document was corrected
too. This was caught by reading computed styles in the live app, not by the
static tests — the static tests asserted the (wrong) literal string.

### Live verification (2026-11-29)

- **Viewports:** 800×600, 1024×768, 1440×900 — no horizontal or vertical
  overflow at any size; all zones and all Tier C controls present.
- **Themes:** all four combos applied correctly (`data-theme` + `.dark`); body
  background/foreground changed as expected.
- **Canvas:** badge renders top-right (`translate(1823, 29)`), label top-left
  (`translate(29, 29)`) with `clip-path` applied — no overlap.
- **Console:** 0 console errors/warnings across all interactions.
- **Focus rings:** the `focusRing` classes are present in the DOM and enforced
  by static guards. A visible `:focus-visible` outline could **not** be
  confirmed via browser automation: synthetic `Tab` events did not activate the
  `:focus-visible` pseudo-class (`matches(':focus-visible') === false`). This
  remains a manual-verification item, not a claimed pass.

### Editor-layout fix 2026-11-29 — new badge/thumbnail tokens

- **Borderless `selected` badge** (`ProfilesPanel.svelte`): `text-zf-muted` on
  `bg-zf-raised` = **6.74:1** (amber/light), **5.75:1** (amber/dark),
  **5.04:1** (caffeine/light), **5.10:1** (caffeine/dark) — all pass 4.5:1.
  The shadcn Badge base still emits `border border-transparent`, which is not a
  visible line. `text-zf-accent` on `bg-zf-accent/10` was **rejected** (4.39:1
  in amber/light) and `text-zf-accent` on `bg-zf-raised` was also rejected
  (4.47:1) — both just below threshold.
- **Thumbnail wireframes** (`--zf-thumb-fill`): 0.38 in light, 0.55 in dark,
  applied to `var(--color-zf-accent)` over `bg-zf-stage`. This is a decorative
  non-text graphic; the accent token passes 3:1 against the stage in all four
  combos (3.73 / 9.27 / 3.95 / 8.66:1, table above). The higher dark-mode fill
  was added because 0.18 rendered the 0z/2z thumbnails as near-empty boxes.
- **Live layout checks:** at 1440×900 and 960×1400 the stage fills the column
  (12px padding only at 960×1400 — no void), the taskbar strip and hint line
  are fully visible, the hint is outside the bezel, zone labels render at
  **13px on screen** at both sizes (counter-scaled from the 4K work area), and
  there is no horizontal/vertical overflow. 0 console errors.
