/**
 * VWP3 — static guard for the low-chrome views & panels treatment.
 *
 * No DOM harness and no new dependencies: this reads the VWP3 sources as text
 * and asserts that (a) decorative `border border-zf-border` card/row wrappers
 * are gone from views and panels, (b) grouping is carried by surface contrast
 * plus the VWP2 elevation tokens (shadow-zf-1/2/3) and low-chrome hairlines,
 * (c) no hardcoded shadow hex or built-in heavy shadow utilities remain,
 * (d) meaningful separators, input borders, focus rings, keyboard helpers and
 * reduced motion survive, (e) pane widths/splits and 24x24 targets are kept,
 * and (f) AppearanceSettings stays isolated and outside the loaded-draft block.
 */
/// <reference types="node" />
// @ts-ignore - bun:test types are provided by the Bun runtime, not @types/node.
import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const src = resolve(here, '..', 'src');
const views = resolve(src, 'lib', 'views');
const components = resolve(src, 'lib', 'components');
const ui = resolve(components, 'ui');

const paths = {
  home: resolve(views, 'HomeView.svelte'),
  editor: resolve(views, 'EditorView.svelte'),
  settings: resolve(views, 'SettingsView.svelte'),
  hotkeys: resolve(views, 'HotkeysView.svelte'),
  profiles: resolve(components, 'LeftRail', 'ProfilesPanel.svelte'),
  library: resolve(components, 'LeftRail', 'AppLibrary.svelte'),
  inspector: resolve(components, 'Inspector', 'ZoneInspector.svelte'),
  results: resolve(components, 'ApplyResults.svelte'),
  appearance: resolve(components, 'AppearanceSettings.svelte'),
  // WP-O3: tabs/context-menu now point at the generated official sources.
  tabs: resolve(ui, 'tabs', 'tabs.svelte'),
  // WP-O2: input/select/switch now point at the generated official sources.
  input: resolve(ui, 'input', 'input.svelte'),
  select: resolve(ui, 'native-select', 'native-select.svelte'),
  switch: resolve(ui, 'switch', 'switch.svelte'),
  contextMenu: resolve(ui, 'context-menu', 'context-menu.svelte'),
} as const;

function read(path: string): string {
  return readFileSync(path, 'utf8');
}

const HEX = /#[0-9a-fA-F]{3,8}\b/g;

/** All VWP3 sources, including the UI primitives that were selectively restyled. */
const allFiles = Object.entries(paths) as Array<[keyof typeof paths, string]>;

/**
 * Documented exception: `zone_tints` are user-configurable overlay/zone tint
 * defaults from workspace settings, independent of the editor theme (Locked
 * Decision 5). SettingsView keeps the literal fallback array; strip that one
 * line before checking for hardcoded styling hex.
 */
function withoutDocumentedExceptions(source: string): string {
  return source
    .split('\n')
    .filter((line) => !line.includes('zone_tints:'))
    .join('\n');
}

describe('VWP3 views & panels low-chrome treatment', () => {
  test('no hardcoded styling hex in any VWP3 source (zone_tints fallback excepted)', () => {
    for (const [name, path] of allFiles) {
      const matches = withoutDocumentedExceptions(read(path)).match(HEX) ?? [];
      expect(matches, `${name} has hardcoded hex: ${matches.join(', ')}`).toEqual([]);
    }
  });

  test('only VWP2 elevation tokens are used — no arbitrary or built-in heavy shadows', () => {
    const allowed = new Set([
      'shadow-zf-1', 'shadow-zf-2', 'shadow-zf-3',
      'shadow-zf-topbar', 'shadow-zf-rail', 'shadow-zf-inspector',
      'shadow-zf-status', 'shadow-zf-inset-ring',
    ]);
    const shadowUtility =
      /(?<![\w-])((?:[a-z][a-z0-9-]*:)*!?shadow(?:-(?:\[[^\]]+\]|[a-z0-9-]+))?)/g;
    for (const [name, path] of allFiles) {
      const source = read(path);
      for (const match of source.matchAll(shadowUtility)) {
        const token = match[1];
        const base = token.replace(/^([a-z][a-z0-9-]*:)*!?/, '');
        expect(
          allowed.has(base),
          `${name} uses disallowed shadow utility "${token}" (base "${base}")`,
        ).toBe(true);
      }
    }
    // The canvas frame and notice use elevation, not a hardcoded ring/shadow.
    expect(read(paths.editor)).not.toContain('shadow-[');
    expect(read(paths.editor)).not.toContain('shadow-xl');
  });

  test('decorative card/row wrappers are removed from views and panels', () => {
    expect(read(paths.home)).not.toContain('rounded-lg border border-zf-border bg-zf-surface');
    expect(read(paths.home)).not.toContain('border-b border-zf-border bg-zf-surface');
    expect(read(paths.home)).not.toContain('overflow-hidden rounded-lg border border-zf-border');

    expect(read(paths.editor)).not.toContain('rounded-md border border-zf-border bg-zf-bg p-0.5');
    expect(read(paths.editor)).not.toContain('border border-zf-border bg-zf-surface shadow-[');

    expect(read(paths.profiles)).not.toContain('border-zf-accent/60');
    expect(read(paths.profiles)).not.toContain('hover:border-zf-border-strong');
    expect(read(paths.profiles)).not.toContain('rounded-md border px-2.5');

    expect(read(paths.library)).not.toContain('rounded-md border border-zf-border bg-zf-surface');
    expect(read(paths.library)).not.toContain('border-b border-zf-border/60');

    expect(read(paths.inspector)).not.toContain('rounded-md border border-zf-border bg-zf-bg');

    expect(read(paths.settings)).not.toContain('rounded-lg border border-zf-border bg-zf-surface');
    // Input borders are intentionally kept; only the callout boxes were de-boxed.
    expect(read(paths.settings)).not.toContain('justify-between rounded-md border border-zf-border bg-zf-bg');

    expect(read(paths.hotkeys)).not.toContain('overflow-hidden rounded-lg border border-zf-border');
    expect(read(paths.hotkeys)).not.toContain('border-b border-zf-border bg-zf-surface');
  });

  test('grouping uses surface contrast + elevation tokens and low-chrome hairlines', () => {
    expect(read(paths.home)).toContain('bg-zf-surface shadow-zf-1');
    // Profile rows are borderless: separation comes from gap + hover surface.
    expect(read(paths.home)).toContain('hover:bg-zf-raised');
    expect(read(paths.home)).not.toContain('border-b border-[color:var(--zf-hairline)]');
    expect(read(paths.home)).toContain("profile.selected ? 'bg-zf-accent/10' : ''");

    // Canvas frame is now the elevated bezel inside the recessed stage; the
    // old `bg-zf-surface shadow-zf-1` frame is fully replaced, not retained.
    expect(read(paths.editor)).toContain('bg-zf-bezel shadow-zf-2'); // canvas frame (bezel)
    expect(read(paths.editor)).not.toContain('bg-zf-surface shadow-zf-1'); // old frame gone
    expect(read(paths.editor)).toContain('bg-zf-panel px-3 py-2 text-xs text-zf-accent shadow-zf-2'); // notice

    expect(read(paths.profiles)).toContain('bg-zf-accent/10 shadow-zf-1');
    expect(read(paths.profiles)).toContain("'hover:bg-zf-raised'");

    // Library rows are borderless: separation comes from gap + hover surface.
    expect(read(paths.library)).toContain('hover:bg-zf-raised');
    expect(read(paths.library)).not.toContain('border-b border-[color:var(--zf-hairline)]');

    expect(read(paths.inspector)).toContain('bg-zf-bg p-3 shadow-zf-1'); // launcher
    expect(read(paths.inspector)).toContain('leading-relaxed shadow-zf-1'); // log

    expect(read(paths.settings)).toContain('rounded-lg bg-zf-surface p-4 shadow-zf-1');
    expect(read(paths.hotkeys)).toContain('bg-zf-surface shadow-zf-1');
    expect(read(paths.results)).toContain('border-t border-zf-border bg-zf-raised');
  });

  test('meaningful region separators are preserved', () => {
    const editor = read(paths.editor);
    expect(editor).toContain('shadow-zf-topbar bg-zf-surface'); // canvas tools
    expect(editor).toContain('shadow-zf-topbar bg-zf-bg'); // action bar
    expect(editor).toContain('shadow-zf-rail bg-zf-surface'); // left rail
    expect(editor).toContain('shadow-zf-inspector'); // inspector pane separation
    expect(editor).toContain('max-h-[40%] shrink-0 overflow-y-auto shadow-zf-1'); // profiles split
    expect(editor).not.toContain('border-b border-zf-border bg-zf-surface');
    expect(editor).not.toContain('border-b border-zf-border bg-zf-bg');
    expect(editor).not.toContain('border-r border-zf-border bg-zf-surface');

    const inspector = read(paths.inspector);
    expect(inspector).toContain('shadow-zf-topbar px-4 py-3'); // header separator
    expect(inspector).toContain('shadow-zf-inset-ring'); // empty state
    expect(inspector).not.toContain('border-l border-zf-border bg-zf-surface');
    expect(inspector).not.toContain('border-b border-zf-border px-4 py-3');

    expect(read(paths.profiles)).toContain('shadow-zf-topbar px-3 py-2');
    expect(read(paths.library)).toContain('shadow-zf-topbar px-3 py-2');
    expect(read(paths.library)).toContain('shadow-zf-status p-3');
    expect(read(paths.results)).toContain('border-t border-zf-border');
  });

  test('Task 4 (Issues 6-11): low-chrome rail details and segmented library tabs', () => {
    const profiles = read(paths.profiles);
    const library = read(paths.library);
    const appCss = read(resolve(src, 'app.css'));

    // Issue 6 — interpolated tooltip, not a literal `${...}` string.
    expect(profiles).toContain('title={`Load ${profile.name} into the draft`}');
    expect(profiles).not.toContain('title="Load ${profile.name} into the draft"');

    // Issue 7 — the five hard 1px separators are shadow-based now.
    expect(profiles).not.toContain('border-b border-zf-border px-3 py-2');
    expect(library).not.toContain('border-b border-zf-border px-3 py-2');
    expect(library).not.toContain('border-t border-zf-border p-3');
    expect(library).not.toContain('border-b border-border bg-transparent p-0');

    // Issue 8 — Browse is a secondary button with elevation on hover.
    expect(library).toContain('variant="secondary" size="sm" class={`h-7 text-xs hover:shadow-zf-1 ${focusRing}`} onclick={() => void browse()}');
    expect(library).not.toContain('variant="outline" size="sm"');

    // Issue 9 — segmented tab track + active-state elevation. Bits UI emits
    // `data-state="active"`, so `data-[state=active]:` is the matching variant.
    expect(library).toContain('class="flex w-full shrink-0 gap-1 rounded-md bg-zf-bg p-0.5 shadow-zf-1"');
    expect(library).toContain('data-[state=active]:bg-zf-surface data-[state=active]:text-zf-text data-[state=active]:shadow-zf-1');
    expect(library).toContain('value="installed"');
    expect(library).toContain('value="running"');

    // Issue 10 — compact rows with a lucide app-window icon and rounded hover elevation.
    expect(library).toContain('rounded-md px-3 py-2 transition-colors hover:bg-zf-raised hover:shadow-zf-1');
    expect(library).toContain('<AppWindow size={16}');
    expect(library).toContain('group-hover:text-zf-muted');
    expect(library).not.toContain('GripVertical');
    expect(library).not.toContain('line-clamp-2 break-words');

    // Issue 11 — mode-aware thumbnail fill + borderless selected badge.
    expect(appCss).toContain('--zf-thumb-fill: 0.38;');
    expect(appCss).toContain('--zf-thumb-fill: 0.55;');
    expect(profiles).toContain('fill-opacity="var(--zf-thumb-fill)"');
    expect(profiles).toContain('stroke-width={2.5}');
    expect(profiles).toContain('bg-zf-raised text-zf-muted !px-1.5 !py-0 !text-xs');
    expect(profiles).not.toContain('bg-transparent border border-input text-muted-foreground');
  });

  test('input/select/textarea borders remain (accessibility affordance)', () => {
    expect(read(paths.settings).match(/border border-zf-border/g)?.length ?? 0).toBeGreaterThanOrEqual(10);
    expect(read(paths.editor)).toContain('border border-zf-border bg-zf-bg'); // profile select + ratio
    expect(read(paths.inspector)).toContain('border border-zf-border bg-zf-surface'); // textarea + key delay
    expect(read(paths.hotkeys)).toContain('<Input');
    // Official Input/NativeSelect carry `border-input`; the repo's
    // `border border-border` affordance is preserved via class overrides at
    // every migrated call site.
    for (const path of [paths.settings, paths.inspector, paths.appearance]) {
      expect(read(path), `${path} missing border border-border`).toContain('border border-border');
    }
  });

  test('Task D (Issue 5): Inspector leftovers — ghost button, truncating path, shared focus rings', () => {
    const inspector = read(paths.inspector);

    // Remove assignment is a ghost button. Scope the assertion to that button
    // so other components may legitimately keep `variant="outline"`.
    const removeAt = inspector.indexOf('Remove assignment');
    expect(removeAt).toBeGreaterThan(-1);
    const removeButton = inspector.slice(inspector.lastIndexOf('<Button', removeAt), removeAt);
    expect(removeButton).toContain('variant="ghost"');
    expect(removeButton).not.toContain('variant="outline"');
    expect(removeButton).toContain('size="sm"');
    expect(removeButton).toContain('disabled={!zone.exe}');
    expect(removeButton).toContain('class={`h-7 text-xs ${focusRing}`}');
    expect(removeButton).toContain('onclick={() => void unassignApp(zone)}');

    // Full path truncates on one line with a hover title instead of wrapping
    // mid-filename; the read-only chrome is otherwise unchanged.
    expect(inspector).toContain('title={zone.path}');
    expect(inspector).toContain('class="truncate rounded-md bg-zf-bg px-3 py-2 font-mono text-xs text-zf-muted"');
    expect(inspector).not.toContain('break-all');

    // Notes textarea and key-delay input use the shared focus ring instead of
    // suppressing the outline; their borders/backgrounds/text are untouched.
    expect(inspector).toContain('placeholder:text-zf-faint focus-visible:border-zf-accent ${focusRing}`}');
    expect(inspector).toContain('px-3 text-sm text-zf-text focus-visible:border-zf-accent ${focusRing}`}');
    const notesAt = inspector.indexOf('id="insp-notes"');
    const notesBlock = inspector.slice(notesAt, inspector.indexOf('</textarea>', notesAt));
    expect(notesBlock).toContain('${focusRing}');
    expect(notesBlock).not.toContain('focus-visible:outline-none');
    const delayAt = inspector.indexOf('id="insp-delay"');
    const delayBlock = inspector.slice(delayAt, inspector.indexOf('/>', delayAt));
    expect(delayBlock).toContain('${focusRing}');
    expect(delayBlock).not.toContain('focus-visible:outline-none');
  });

  test('focus rings, keyboard helpers and reduced motion survive in UI primitives', () => {
    // WP-O3: Tabs now use the official composition API. Bits UI owns arrow /
    // Home / End navigation and roving tabindex; the call sites assert the
    // composition, the tablist accessible name and the preserved focus-ring
    // convention, and no hand-rolled tablist markup remains.
    const picker = resolve(components, 'dialogs', 'PickerDialog.svelte');
    const tabCallSites = [picker, paths.inspector, paths.library];
    for (const path of tabCallSites) {
      const source = read(path);
      expect(source, `${path} missing Tabs namespace import`).toContain(
        "import * as Tabs from '$lib/components/ui/tabs/index.js'",
      );
      expect(source, `${path} missing Tabs.Root`).toContain('<Tabs.Root');
      expect(source, `${path} missing Tabs.List`).toContain('<Tabs.List');
      expect(source, `${path} missing Tabs.Trigger`).toContain('<Tabs.Trigger');
      expect(source, `${path} missing Tabs.Content`).toContain('<Tabs.Content');
      expect(source, `${path} missing tablist aria-label`).toContain('<Tabs.List aria-label=');
      expect(source, `${path} missing tab focus-ring override`).toContain('focus-visible:outline-2');
      expect(source, `${path} missing tab reduced-motion override`).toContain('motion-reduce:transition-none');
      expect(source, `${path} still has hand-rolled tablist`).not.toContain('role="tablist"');
      expect(source, `${path} still has hand-rolled tablist keydown`).not.toContain('onTablistKeydown');
      expect(source, `${path} still has hand-rolled arrow handling`).not.toContain("case 'ArrowRight'");
    }

    const toggle = read(paths.switch);
    expect(toggle).toContain('SwitchPrimitive.Root');
    expect(toggle).toContain('bind:checked');
    expect(toggle).toContain('focus-visible:ring-3');
    // The repo focus-ring / reduced-motion convention is preserved at the
    // migrated Switch call sites via class overrides; side-effecting switches
    // use Bits UI's onCheckedChange.
    for (const path of [paths.settings, paths.inspector]) {
      const source = read(path);
      expect(source, `${path} missing switch focus-ring override`).toContain('focus-visible:outline-2');
      expect(source, `${path} missing switch reduced-motion override`).toContain('motion-reduce:transition-none');
    }
    expect(read(paths.inspector)).toContain('onCheckedChange');

    // WP-O3: ContextMenu now uses the official composition API. Bits UI owns
    // roving focus, disabled-item skipping, Escape dismissal and focus restore.
    // Keyboard opening uses the bindable `open` state (no synthetic event), and
    // the trigger stays focusable via tabindex + the preserved focus ring.
    const canvas = resolve(components, 'Canvas', 'ZoneCanvas.svelte');
    const menu = read(canvas);
    expect(menu).toContain("import * as ContextMenu from '$lib/components/ui/context-menu/index.js'");
    expect(menu).toContain('<ContextMenu.Root');
    expect(menu).toContain('bind:open={menuOpen}'); // keyboard opening via bindable open state
    expect(menu).toContain('<ContextMenu.Trigger');
    expect(menu).toContain('<ContextMenu.Content');
    expect(menu).toContain('<ContextMenu.Item');
    expect(menu).toContain('onSelect={() => item.onselect?.()}');
    expect(menu).toContain('focus-visible:outline-2'); // focus ring on the trigger
    expect(menu).toContain('tabindex={0}'); // keyboard-openable trigger
    expect(menu).toContain('menuOpen = true'); // ContextMenu key / Shift+F10 sets bindable open
    expect(menu).toContain("event.key !== 'ContextMenu'"); // ContextMenu key / Shift+F10
    expect(menu).not.toContain('role="menu"');
    expect(menu).not.toContain('onMenuKeydown');
    expect(menu).not.toContain("case 'Escape'");

    for (const path of [paths.hotkeys, paths.settings, paths.inspector, paths.appearance]) {
      expect(read(path), `${path} missing focus-visible:border-primary`).toContain('focus-visible:border-primary');
    }
  });

  test('EditorView canvas is a recessed stage with bezel and taskbar strip', () => {
    const editor = read(paths.editor);
    // One sizing model: `main` is a size container, and the stage width is the
    // largest value that fits BOTH 100cqw and 100cqh (minus chrome) at the
    // work-area ratio. No auto-width collapse, no viewport caps, no flex-1.
    expect(editor).toContain('items-center justify-center p-3" style="container-type: size;"');
    expect(editor).toContain('style:width={`min(100cqw, calc((100cqh - var(--zf-stage-chrome)) * ${workArea.w} / ${workArea.h}))`}');
    expect(editor).toContain('flex flex-col overflow-hidden rounded-lg bg-zf-stage shadow-zf-inset-ring p-2');
    expect(editor).not.toContain('h-full w-full');
    expect(editor).not.toContain('max-h-full max-w-full');
    expect(editor).not.toContain('my-auto');
    expect(editor).not.toContain('max-h-[calc(');
    expect(editor).not.toContain('min-h-[320px]');
    const stageLine = editor.split('\n').find((line) => line.includes('bg-zf-stage')) ?? '';
    expect(stageLine).not.toContain('flex-1');
    expect(stageLine).not.toContain('min-h-0');
    // The bezel carries the exact work-area ratio; it no longer flexes.
    expect(editor).toContain('relative w-full overflow-hidden rounded-md bg-zf-bezel shadow-zf-2" style:aspect-ratio={`${workArea.w} / ${workArea.h}`}');
    expect(read(resolve(src, 'app.css'))).toContain('--zf-stage-chrome: 2.75rem;');
    // Bottom taskbar strip with its centered grip dot.
    expect(editor).toContain('flex h-1.5 shrink-0 items-center justify-center bg-zf-taskbar');
    expect(editor).toContain('h-1 w-6 rounded-full bg-zf-muted/40');
    // Mode hint is a slim line below the strip, never an overlay on the SVG.
    expect(editor).toContain('DRAW · drag on the grid to paint a zone');
    expect(editor).toContain('LAYOUT · drag body to move · drag divider to resize');
    expect(editor).not.toContain('absolute bottom-2');
    const taskbarAt = editor.indexOf('bg-zf-taskbar');
    const hintAt = editor.indexOf('DRAW · drag on the grid to paint a zone');
    expect(taskbarAt).toBeGreaterThan(-1);
    expect(hintAt).toBeGreaterThan(taskbarAt);
  });

  test('pane widths and the capped profiles split are unchanged', () => {
    const editor = read(paths.editor);
    expect(editor).toContain('w-60 shrink-0');
    expect(editor).toContain('w-72 shrink-0');
    expect(editor).not.toContain('w-80 shrink-0');
    expect(editor).toContain('max-h-[40%] shrink-0 overflow-y-auto');
    expect(editor).not.toContain('h-2/5');
  });

  test('EditorView keeps every toolbar control across the two toolbar rows', () => {
    const editor = read(paths.editor);
    // Every control survives the row consolidation — by visible label, or by
    // aria-label/title for the icon-only buttons.
    const controls = [
      'Undo', 'Redo', 'Split ↔', 'Split ↕', 'Merge', 'Remove', 'ratio', 'Gap',
      'Wizard', 'Assign app', 'Inspector', 'Preview', 'Revert',
      'Disable layout', 'Enable layout', 'Save', 'Apply', 'Launch & Arrange',
    ];
    for (const control of controls) {
      expect(editor, `EditorView is missing control "${control}"`).toContain(control);
    }

    // The three tiers are consolidated into at most two toolbar rows.
    expect(editor.match(/shadow-zf-topbar/g)?.length ?? 0).toBeLessThanOrEqual(2);

    // No disclosure wrapper hides controls at any width.
    expect(editor).not.toContain('<details');
    expect(editor).not.toContain('<summary');
    expect(editor).not.toContain('</details>');
    expect(editor).not.toContain('</summary>');

    // Inspector stays a short-label button (icon + text), not icon-only.
    expect(editor).toContain('<PanelRight size={14} /> Inspector');

    // Icon-only buttons keep a >=24x24 target and both tooltip attrs.
    expect(editor).toContain('const btnIcon = `h-7 w-7 ${focusRing}`;');
    const iconOnlyTitles: Record<string, string> = {
      Wizard: 'Start from a template',
      'Assign app': 'Assign an app to the selected zone',
      Preview: 'Preview',
      Revert: 'Revert',
      'Disable layout': 'Disable layout',
      'Enable layout': 'Enable layout',
    };
    for (const [label, title] of Object.entries(iconOnlyTitles)) {
      expect(editor, `${label} missing aria-label`).toContain(`aria-label="${label}"`);
      expect(editor, `${label} missing title`).toContain(`title="${title}"`);
    }
  });

  test('icon-only buttons keep at least a 24x24 target', () => {
    expect(read(paths.profiles).match(/h-6 w-6/g)?.length ?? 0).toBeGreaterThanOrEqual(3);
    expect(read(paths.inspector)).toContain('h-6 w-6');
    expect(read(paths.results)).toContain('h-6 w-6');
  });

  test('AppearanceSettings stays isolated and outside the loaded-draft block', () => {
    const appearance = read(paths.appearance);
    expect(appearance).not.toContain("$lib/state/app");
    expect(appearance).not.toContain("$lib/api");
    expect(appearance).not.toContain('setSettings(');
    expect(appearance).not.toContain('applySettings(');
    expect(appearance).toContain('mode-watcher');
    expect(appearance).toContain('localStorage');
    // Documentation note about preset identities (no behaviour change).
    expect(appearance).toContain('zoneflow-amber');
    expect(appearance).toContain('caffeine');

    const settings = read(paths.settings);
    const appearanceAt = settings.indexOf('<AppearanceSettings />');
    const loadedAt = settings.indexOf('{#if !loaded}');
    expect(appearanceAt).toBeGreaterThan(-1);
    expect(loadedAt).toBeGreaterThan(-1);
    expect(appearanceAt).toBeLessThan(loadedAt);
  });
});
