/**
 * WP4 — static guard for the theme-aware canvas token migration.
 *
 * No DOM harness and no new dependencies: this reads the Canvas sources as
 * text and asserts (a) no hardcoded hex colours remain outside the single
 * documented exception, (b) the expected semantic var() references are present
 * with distinct states preserved, and (c) the generated CSS exposes every
 * `--canvas-*` token in EVERY preset/mode selector block (`:root`, `:root.dark`
 * and each `:root[data-theme="..."]` / `.dark` variant) so SVG
 * `fill="var(--canvas-*)"` resolves in every built-in preset and mode.
 */
/// <reference types="node" />
// @ts-ignore - bun:test types are provided by the Bun runtime, not @types/node.
import { describe, expect, test } from 'bun:test';
import { readFileSync, readdirSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { PRESET_IDS } from '../src/themes/manifest';

const here = dirname(fileURLToPath(import.meta.url));
const canvasDir = resolve(here, '..', 'src', 'lib', 'components', 'Canvas');
const generatedCssPath = resolve(here, '..', 'src', 'themes', 'generated', 'presets.css');

const HEX = /#[0-9a-fA-F]{3,8}\b/g;

function read(name: string): string {
  return readFileSync(resolve(canvasDir, name), 'utf8');
}

/**
 * Documented exception: `zone_tints` are user-configurable overlay/zone tint
 * defaults from workspace settings, independent of the editor theme (Locked
 * Decision 9 and the plan's hardcoded-colour inventory). They are not theme
 * colours and have no sensible existing semantic token, so they stay literal.
 */
const ZONE_TINTS_LINE =
  "    zone_tints: ['#F5B544', '#6EA8FE', '#5BD6A0', '#C792EA', '#FF8A65', '#4DD0E1'],";
const ZONE_TINT_HEX = ['#F5B544', '#6EA8FE', '#5BD6A0', '#C792EA', '#FF8A65', '#4DD0E1'];

function withoutExceptions(source: string): string {
  return source.split(ZONE_TINTS_LINE).join('');
}

/** The complete canvas-specific token set required by the plan (WP1 schema). */
const CANVAS_TOKENS = [
  'canvas-bg',
  'canvas-grid',
  'canvas-zone-stroke',
  'canvas-zone-selected',
  'canvas-zone-drop',
  'canvas-zone-merge',
  'canvas-handle-shared',
  'canvas-handle-outer',
  'canvas-preview',
  'canvas-label-bg',
  'canvas-label-fg',
] as const;

/** Parse every top-level `selector { ... }` block in the generated CSS. */
function parseBlocks(css: string): Map<string, string> {
  const withoutComments = css.replace(/\/\*[\s\S]*?\*\//g, '');
  const blocks = new Map<string, string>();
  const pattern = /([^{}]+)\{([^{}]*)\}/g;
  let match: RegExpExecArray | null;
  while ((match = pattern.exec(withoutComments)) !== null) {
    blocks.set(match[1].trim(), match[2]);
  }
  return blocks;
}

describe('WP4 canvas token migration', () => {
  const files = readdirSync(canvasDir).filter((file) => file.endsWith('.svelte'));

  test('Canvas sources contain no hardcoded hex colours outside documented exceptions', () => {
    expect(files.length).toBeGreaterThan(0);
    for (const file of files) {
      const cleaned = withoutExceptions(read(file));
      const matches = cleaned.match(HEX) ?? [];
      expect(matches, `${file} still has hardcoded hex: ${matches.join(', ')}`).toEqual([]);
    }
  });

  test('the only remaining hex colours are the documented zone_tints fallback', () => {
    const source = read('ZoneCanvas.svelte');
    expect(source).toContain(ZONE_TINTS_LINE);
    for (const hex of source.match(HEX) ?? []) {
      expect(ZONE_TINT_HEX, `unexpected hex ${hex}`).toContain(hex);
    }
  });

  test('ZoneCanvas uses canvas-grid / label / muted-faint / primary tokens', () => {
    const source = read('ZoneCanvas.svelte');
    expect(source).toContain('stroke="var(--canvas-grid)"');
    expect(source).toContain('fill="var(--canvas-label-fg)"');
    expect(source).toContain('fill="var(--muted-foreground-faint)"');
    expect(source).toContain("?? 'var(--primary)'");
  });

  test('ZoneRect preserves distinct selected/drop/merge/stroke/handle/label states', () => {
    const source = read('ZoneRect.svelte');
    // Four distinct zone-border states — none collapsed into one colour.
    expect(source).toContain("'var(--canvas-zone-drop)'");
    expect(source).toContain("'var(--canvas-zone-merge)'");
    expect(source).toContain("'var(--canvas-zone-selected)'");
    expect(source).toContain("'var(--canvas-zone-stroke)'");
    // Badge background, primary label, secondary label, on-accent text.
    expect(source).toContain('fill="var(--canvas-label-bg)"');
    expect(source).toContain('fill="var(--canvas-label-fg)"');
    expect(source).toContain('fill="var(--muted-foreground)"');
    expect(source).toContain('fill="var(--primary-foreground)"');
    // Shared vs outer handles stay visually distinct.
    expect(source).toContain("'var(--canvas-handle-outer)'");
    expect(source).toContain("'var(--canvas-handle-shared)'");
  });

  test('DragPreview uses canvas-preview for fill/stroke and canvas-label-fg for text', () => {
    const source = read('DragPreview.svelte');
    expect(source).toContain('stroke="var(--canvas-preview)"');
    expect(source).toContain('fill="var(--canvas-preview)"');
    expect(source).toContain('fill="var(--canvas-label-fg)"');
    expect(source).toContain("?? 'var(--canvas-preview)'");
  });

  test('SnapGuides uses the exact locked mapping', () => {
    const source = read('SnapGuides.svelte');
    // guide strokes -> canvas-preview; HUD bg -> canvas-label-bg;
    // HUD border -> canvas-preview; HUD text -> canvas-label-fg.
    expect(source).toContain('stroke="var(--canvas-preview)"');
    expect(source).toContain('fill="var(--canvas-label-bg)"');
    expect(source).toContain('fill="var(--canvas-label-fg)"');
  });

  test('generated CSS exposes every canvas token in every preset/mode selector block', () => {
    const css = readFileSync(generatedCssPath, 'utf8');
    const blocks = parseBlocks(css);

    // Default light/dark blocks plus both modes of every built-in preset.
    const expectedSelectors = [
      ':root',
      ':root.dark',
      ...PRESET_IDS.flatMap((id) => [
        `:root[data-theme="${id}"]`,
        `:root[data-theme="${id}"].dark`,
      ]),
    ];

    // No block may be silently skipped: the parsed set must match exactly.
    expect([...blocks.keys()].sort()).toEqual([...expectedSelectors].sort());

    for (const selector of expectedSelectors) {
      const body = blocks.get(selector);
      expect(body, `missing CSS block for ${selector}`).toBeDefined();
      for (const token of CANVAS_TOKENS) {
        expect(body, `--${token} missing in ${selector}`).toContain(`--${token}:`);
      }
    }
  });
});

/**
 * VWP4 — visual refinement guards. These lock in the token-only treatment so a
 * later edit cannot silently reintroduce a hardcoded colour or a new token.
 * Geometry, snapping and pointer logic are deliberately NOT asserted here.
 */
describe('VWP4 canvas visual refinement', () => {
  const files = readdirSync(canvasDir).filter((file) => file.endsWith('.svelte'));

  test('ZoneCanvas uses the canvas-bg token and a subtler resting grid', () => {
    const source = read('ZoneCanvas.svelte');
    expect(source).toContain('fill="var(--canvas-bg)"');
    expect(source).toContain("mode === 'draw' ? 0.5 : 0.14");
  });

  test('ZoneCanvas empty state is a tokenized placeholder card', () => {
    const source = read('ZoneCanvas.svelte');
    expect(source).toContain('No zones yet');
    expect(source).toContain('fill="var(--canvas-label-bg)"');
    expect(source).toContain('stroke="var(--canvas-zone-stroke)"');
    expect(source).toContain('stroke="var(--canvas-preview)"');
  });

  test('ZoneRect keeps four distinct fill opacities and a label halo', () => {
    const source = read('ZoneRect.svelte');
    expect(source).toContain(
      'fill-opacity={dropTarget ? 0.24 : selected ? 0.2 : mergeSource ? 0.16 : 0.08}',
    );
    expect(source).toContain('paint-order="stroke"');
    expect(source).toContain('stroke="var(--canvas-label-bg)"');
    // Badge number and the primary label both use the legible label foreground.
    expect(source.match(/fill="var\(--canvas-label-fg\)"/g)?.length ?? 0).toBeGreaterThanOrEqual(2);
  });

  test('ZoneRect handles are larger and higher-contrast', () => {
    const source = read('ZoneRect.svelte');
    expect(source).toContain('Math.min(12 / scale, Math.min(w, h) * 0.08)');
    expect(source).toContain('stroke-opacity={0.85}');
    expect(source).toContain('stroke-width={1.5}');
  });

  test('ZoneRect badge is top-right and the label row is clipped before it', () => {
    const source = read('ZoneRect.svelte');
    // Badge moved to the top-right; label shares its row at the top-left.
    expect(source).toContain('translate(${x + w - pad - badgeSize}, ${y + pad})');
    expect(source).toContain('translate(${x + pad}, ${y + pad})');
    // Narrow-zone truncation: one `pad` of clearance before the badge.
    expect(source).toContain('labelMaxWidth = $derived(Math.max(0, w - (mergeSource ? badgeSize * 2.5 + pad * 4 : badgeSize + pad * 3)))');
    expect(source).toContain('zf-label-clip-${zone.id}');
    const clip = 'clip-path={`url(#zf-label-clip-${zone.id})`}';
    expect(source.split(clip).length - 1, 'label and subtext must both be clipped').toBe(2);
  });

  test('ZoneRect shared divider grips carry a high-contrast tokenized pill and bars', () => {
    const source = read('ZoneRect.svelte');
    expect(source).toContain("fill-opacity={rh.handle.kind === 'outer' ? 0.2 : 0.38}");
    // Opaque label-bg pill gives the amber bars contrast against the amber bar.
    expect(source).toMatch(/fill="var\(--canvas-label-bg\)"\s+fill-opacity=\{0\.9\}/);
    // Bars are counter-scaled and high-contrast against the pill.
    const bar = 'stroke="var(--canvas-handle-shared)" stroke-opacity={0.95} stroke-width={Math.max(1.5, 2 / scale)}';
    // Three bars for each of the two divider axes.
    expect(source.split(bar).length - 1).toBeGreaterThanOrEqual(6);
  });

  test('SnapGuides resting guides are subtler than the snapped state', () => {
    const source = read('SnapGuides.svelte');
    expect(source).toContain('emphasized ? 0.22 : 0.08');
    expect(source).toContain('? 2.5 : 1');
  });

  test('DragPreview readouts sit on a tokenized backdrop', () => {
    const source = read('DragPreview.svelte');
    expect(source).toContain('fill="var(--canvas-label-bg)"');
    expect(source).toContain('labelWidth(coordText)');
    expect(source).toContain('labelWidth(drawText)');
    expect(source).toContain('fill-opacity={0.2}');
    expect(source).toContain('fill-opacity={0.18}');
  });

  test('canvas sources reference only the existing token vocabulary (no new tokens)', () => {
    // canvas-* tokens plus the semantic tokens already used by the canvas.
    const allowed = new Set<string>([
      ...CANVAS_TOKENS.map((token) => `--${token}`),
      '--muted-foreground',
      '--muted-foreground-faint',
      '--primary',
      '--primary-foreground',
      '--font-mono',
    ]);
    const varPattern = /var\((--[a-z0-9-]+)\)/g;
    for (const file of files) {
      const source = read(file);
      const used = new Set<string>();
      let match: RegExpExecArray | null;
      while ((match = varPattern.exec(source)) !== null) used.add(match[1]);
      for (const token of used) {
        expect(allowed.has(token), `${file} references unexpected token ${token}`).toBe(true);
      }
    }
  });
});

/**
 * Editor-layout fixes (Issues 3 & 5): counter-scaled canvas text at large work
 * areas, and no overlap between the SRC merge badge and the zone number badge.
 */
describe('editor-layout fixes (Issues 3 & 5)', () => {
  test('ZoneRect counter-scales all text/geometry by a guarded uiScale', () => {
    const source = read('ZoneRect.svelte');
    // Guarded scale: never divide by a raw/zero/NaN uiScale.
    expect(source).toContain('Math.max(0.05, Number.isFinite(uiScale) ? uiScale : 1)');
    expect(source).not.toContain('/ uiScale');
    // All eight derived sizes are counter-scaled and clamped.
    for (const derived of [
      'labelSize = $derived(Math.min(13 / scale, w * 0.18))',
      'subSize = $derived(Math.min(11 / scale, w * 0.15))',
      'infoFont = $derived(Math.min(12 / scale, w * 0.16))',
      'badgeSize = $derived(Math.min(20 / scale, w * 0.22, h * 0.22))',
      'pad = $derived(Math.min(8 / scale, Math.min(w, h) * 0.06))',
      'barH = $derived(Math.min(3 / scale, h * 0.02))',
      'handleSize = $derived(Math.min(12 / scale, Math.min(w, h) * 0.08))',
      'infoPad = $derived(8 / scale)',
    ]) {
      expect(source, `missing counter-scaled ${derived}`).toContain(derived);
    }
    // Visibility is decided on rendered (screen) size, not user units.
    expect(source).toContain('w * scale >= 180 && h * scale >= 140 && infoLines.length > 0');
  });

  test('ZoneCanvas observes the SVG screen scale and passes it to ZoneRect', () => {
    const source = read('ZoneCanvas.svelte');
    expect(source).toContain('let uiScale = $state(1)');
    expect(source).toContain('uiScale = svgEl.getScreenCTM()?.a ?? 1');
    expect(source).toContain('new ResizeObserver(measure)');
    expect(source).toContain('observer.disconnect()');
    expect(source).toContain('uiScale={uiScale}');
  });

  test('SRC merge badge is offset left of the number badge and label clips for it', () => {
    const source = read('ZoneRect.svelte');
    // SRC group's right edge ends one `pad` left of the number badge's left edge.
    expect(source).toContain('translate(${x + w - pad - badgeSize - pad}, ${y + pad})');
    // labelMaxWidth reserves room for the SRC badge when merging.
    expect(source).toContain('mergeSource ? badgeSize * 2.5 + pad * 4 : badgeSize + pad * 3');
  });
});

/**
 * ZoneFlow canvas polish — Task A (Issues 1 & 3). Issue 1 hangs both label
 * texts from their origin and top-anchors the clip so titles are never cut off
 * at the zone's top edge; Issue 3 adds a high-contrast grip pill on shared
 * dividers (asserted above). Geometry/pointer logic is deliberately untouched.
 */
describe('canvas polish (Task A: Issues 1 & 3)', () => {
  test('ZoneRect label and subtext hang from their origin inside a top-anchored clip', () => {
    const source = read('ZoneRect.svelte');
    // Both the primary label and the executable subtext hang from the group
    // origin so glyphs never extend above it and get clipped at the top edge.
    expect(source.split('dominant-baseline="hanging"').length - 1).toBe(2);
    // Subtext sits just below the hanging label (no overlap).
    expect(source).toContain('y={labelSize * 1.1}');
    // Clip starts at the group origin and leaves 2.5 label-heights of room so
    // descenders on the .exe line have breathing room.
    expect(source).toContain('<rect x={0} y={0} width={labelMaxWidth} height={labelSize * 2.5} />');
  });
});
