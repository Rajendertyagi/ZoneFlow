/**
 * Pure seeding logic shared by SettingsView's `$effect` and its Reload button.
 *
 * Kept out of the component so it can be unit-tested without a DOM/component
 * test framework, and so Reload and the initial snapshot sync cannot drift.
 */

import type { AppOptionsDto, SettingsDto, StateSnapshot } from '$lib/api/client';

export interface SettingsFormState {
  settings: SettingsDto;
  options: AppOptionsDto;
  snapText: string;
}

/**
 * Deep-copy the authoritative snapshot into fresh local form state.
 *
 * `zone_tints`, `snap_points` and `resolutions` are arrays/objects copied by
 * value: a shallow spread would leave them aliased to `store.snapshot`, so an
 * in-place edit (e.g. `setTint`) would mutate the authoritative snapshot before
 * Apply and make Reload / dirty comparison meaningless.
 */
export function seedSettingsForm(snapshot: StateSnapshot): SettingsFormState {
  const settings: SettingsDto = {
    ...snapshot.settings,
    snap_points: [...snapshot.settings.snap_points],
    zone_tints: [...snapshot.settings.zone_tints],
    resolutions: snapshot.settings.resolutions.map((r) => ({ ...r })),
  };
  return {
    settings,
    options: {
      // Seed the toggle from the real registry state, falling back to the
      // config draft. `draft.auto_start` stays the target that save applies.
      auto_start: snapshot.auto_start_registered ?? snapshot.draft.auto_start,
      close_action: snapshot.draft.close_action,
      gap: snapshot.draft.gap,
    },
    snapText: snapshot.settings.snap_points.join(', '),
  };
}

/** Stable signature of exactly the snapshot fields the settings form reads. */
export function settingsFormSignature(snapshot: StateSnapshot): string {
  return (
    JSON.stringify(snapshot.settings) +
    JSON.stringify(snapshot.draft.auto_start) +
    String(snapshot.auto_start_registered) +
    snapshot.draft.close_action +
    snapshot.draft.gap
  );
}
