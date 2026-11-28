/// <reference types="node" />
// @ts-ignore - bun:test types are provided by the Bun runtime, not @types/node.
import { describe, expect, test } from 'bun:test';
import type { StateSnapshot } from '$lib/api/client';
import { seedSettingsForm, settingsFormSignature } from './settings-form';

/** Minimal authoritative snapshot with just the fields the settings form reads. */
function snapshot(): StateSnapshot {
  const settings: StateSnapshot['settings'] = {
    snap_points: [25, 50, 75],
    grid_cols: 12,
    grid_rows: 8,
    min_zone_pct: 15,
    resize_step_pct: 1,
    boundary_tolerance_pct: 1.5,
    undo_depth: 60,
    display_debounce_ms: 200,
    overlay_inactive_alpha: 200,
    overlay_active_alpha: 255,
    dwm_snap_retries: 2,
    min_window_px: 150,
    zone_tints: ['#F5B544', '#6EA8FE', '#5BD6A0'],
    auto_launch_on_startup: false,
    resolutions: [{ label: '1080p', width: 1920, work_height: 1040 }],
    app_list_cap: 300,
    running_apps_ttl_secs: 2,
    taskbar_h: 0,
    stage_lower_h: 0,
  };
  return {
    draft: {
      schema_version: 1,
      profiles: {},
      active_profile: 'Visual QA',
      gap: 8,
      close_action: 'ask',
      auto_start: false,
      hotkeys: {},
      settings,
    },
    dirty: false,
    applied: 'Visual QA',
    selected: 'Visual QA',
    enabled: true,
    selected_zone: -1,
    profiles: [],
    zones: [],
    settings,
    hotkeys: [],
    logs: [],
    status: {} as StateSnapshot['status'],
    hotkey_failures: [],
    auto_start_registered: false,
    can_undo: false,
    can_redo: false,
  };
}

describe('SettingsView seeding (reload/reset logic)', () => {
  test('zone_tints is deep-copied: setTint cannot mutate store.snapshot', () => {
    const snap = snapshot();
    const form = seedSettingsForm(snap);

    // Simulate setTint() on the local form state.
    form.settings.zone_tints[0] = '#000000';

    expect(form.settings.zone_tints[0]).toBe('#000000');
    expect(snap.settings.zone_tints[0]).toBe('#F5B544');
    expect(form.settings.zone_tints).not.toBe(snap.settings.zone_tints);
  });

  test('snap_points and resolutions are deep-copied too', () => {
    const snap = snapshot();
    const form = seedSettingsForm(snap);

    form.settings.snap_points.push(90);
    form.settings.resolutions[0].width = 999;

    expect(snap.settings.snap_points).toEqual([25, 50, 75]);
    expect(snap.settings.resolutions[0].width).toBe(1920);
  });

  test('re-seeding after local edits restores authoritative values (Reload)', () => {
    const snap = snapshot();
    const edited = seedSettingsForm(snap);
    edited.settings.grid_cols = 4;
    edited.options.gap = 99;
    edited.snapText = '10, 20';
    edited.settings.zone_tints[1] = '#FFFFFF';

    // Reload/reset re-runs the same helper against the unchanged snapshot.
    const reloaded = seedSettingsForm(snap);

    expect(reloaded.settings.grid_cols).toBe(12);
    expect(reloaded.options.gap).toBe(8);
    expect(reloaded.snapText).toBe('25, 50, 75');
    expect(reloaded.settings.zone_tints[1]).toBe('#6EA8FE');
  });

  test('options seed auto_start from the registry state, not the draft', () => {
    const snap = snapshot();
    snap.draft.auto_start = false;
    snap.auto_start_registered = true;

    expect(seedSettingsForm(snap).options.auto_start).toBe(true);
  });

  test('signature tracks only the fields the form reads', () => {
    const snap = snapshot();
    const before = settingsFormSignature(snap);

    expect(settingsFormSignature(snap)).toBe(before);

    snap.settings.grid_cols = 6;
    expect(settingsFormSignature(snap)).not.toBe(before);

    const afterSettings = settingsFormSignature(snap);
    snap.draft.gap = 12;
    expect(settingsFormSignature(snap)).not.toBe(afterSettings);
  });
});
