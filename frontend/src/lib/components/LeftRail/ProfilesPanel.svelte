<script lang="ts">
  import { Copy, Pencil, Plus, Trash2 } from '@lucide/svelte';
  import { api } from '$lib/api/client';
  import {
    createProfile,
    deleteProfile,
    duplicateProfile,
    guardedProfileOp,
    renameProfile,
  } from '$lib/actions';
  import { getProfiles, isDirty, store } from '$lib/state/app.svelte';
  import { thumbnailRects } from '$lib/state/profile-thumbnail';
  import { compactProfileLoadOptions } from '$lib/state/profile-switch';
  import { prompt } from '$lib/state/ui.svelte';
  import { Badge } from '$lib/components/ui/badge/index.js';
  import { Button } from '$lib/components/ui/button/index.js';

  const focusRing = 'focus-visible:outline-2 focus-visible:outline focus-visible:outline-offset-2 focus-visible:outline-primary focus-visible:ring-0 motion-reduce:transition-none';

  const profiles = $derived(getProfiles());
  const selected = $derived(store.snapshot?.selected ?? '');

  async function newProfile(): Promise<void> {
    const name = await prompt({
      title: 'New profile',
      description: 'Profiles keep their own zones and application assignments.',
      label: 'Profile name',
      placeholder: 'e.g. Trading',
      confirmLabel: 'Create',
    });
    if (name) await createProfile(name);
  }

  async function rename(name: string): Promise<void> {
    const next = await prompt({
      title: 'Rename profile',
      description: `Renaming ${name} keeps its zones and assignments.`,
      label: 'New name',
      initialValue: name,
      confirmLabel: 'Rename',
    });
    if (next && next !== name) await renameProfile(name, next);
  }

  async function duplicate(name: string): Promise<void> {
    const next = await prompt({
      title: 'Duplicate profile',
      description: `Create an independent copy of ${name}.`,
      label: 'Copy name',
      initialValue: `${name} copy`,
      confirmLabel: 'Duplicate',
    });
    if (next) await duplicateProfile(name, next);
  }

  async function load(name: string): Promise<void> {
    await guardedProfileOp((discard) => api.loadProfile(name, discard), compactProfileLoadOptions(name));
  }
</script>

<div class="flex h-full min-h-0 flex-col">
  <div class="flex items-center justify-between border-b border-zf-border px-3 py-2">
    <div>
      <h3 class="text-xs font-semibold uppercase tracking-wider text-zf-text">Profiles</h3>
      <p class="text-xs text-zf-faint">Click to load a draft for editing</p>
    </div>
    <Button variant="ghost" size="icon" title="New profile" class={`h-9 w-9 p-0 ${focusRing}`} onclick={() => void newProfile()}>
      <Plus size={14} />
    </Button>
  </div>

  {#if isDirty()}
    <div class="mx-3 mt-2 rounded border border-zf-warn/30 bg-zf-warn/10 px-2 py-1 text-xs text-zf-warn">
      Unsaved draft — switching will ask before discarding.
    </div>
  {/if}

  <div class="min-h-0 flex-1 overflow-auto p-2">
    {#each profiles as profile (profile.name)}
      <div
        class="group mb-1 flex overflow-hidden rounded-md transition-colors motion-reduce:transition-none {profile.selected
          ? 'bg-zf-accent/10 shadow-zf-1'
          : 'hover:bg-zf-raised'}"
      >
        <span
          class="w-[3px] shrink-0 rounded-full {profile.selected ? 'bg-zf-accent' : 'bg-zf-border'}"
          aria-hidden="true"
        ></span>
        <div class="min-w-0 flex-1 px-2.5 py-2">
          <button
            type="button"
            class={`flex w-full items-center gap-2 text-left ${focusRing}`}
            onclick={() => void load(profile.name)}
            title="Load ${profile.name} into the draft"
          >
            <svg viewBox="0 0 100 100" class="h-6 w-10 shrink-0 rounded-sm bg-zf-stage" aria-hidden="true">
              {#each thumbnailRects(profile.zone_count) as r}
                <rect x={r.x} y={r.y} width={r.w} height={r.h} fill="var(--color-zf-accent)" fill-opacity={0.18} stroke="var(--color-zf-accent)" stroke-width={2} />
              {/each}
            </svg>
            <span class="min-w-0 flex-1 truncate text-sm font-medium text-zf-text">{profile.name}</span>
            <span class="shrink-0 font-mono text-xs text-zf-faint">{profile.zone_count}z</span>
          </button>
          <div class="mt-1.5 flex items-center gap-1">
            {#if profile.applied}
              <Badge class="bg-success/15 text-success !px-1.5 !py-0 !text-xs">applied</Badge>
            {/if}
            {#if profile.selected}
              <Badge class="bg-transparent border border-input text-muted-foreground !px-1.5 !py-0 !text-xs">selected</Badge>
            {/if}
            <span class="ml-auto flex gap-0.5 opacity-60 transition-opacity group-hover:opacity-100">
              <button type="button" title="Rename" aria-label={`Rename ${profile.name}`} class={`inline-flex h-6 w-6 items-center justify-center rounded p-1 text-zf-faint hover:bg-zf-raised hover:text-zf-text ${focusRing}`} onclick={() => void rename(profile.name)}>
                <Pencil size={12} />
              </button>
              <button type="button" title="Duplicate" aria-label={`Duplicate ${profile.name}`} class={`inline-flex h-6 w-6 items-center justify-center rounded p-1 text-zf-faint hover:bg-zf-raised hover:text-zf-text ${focusRing}`} onclick={() => void duplicate(profile.name)}>
                <Copy size={12} />
              </button>
              <button type="button" title="Delete" aria-label={`Delete ${profile.name}`} class={`inline-flex h-6 w-6 items-center justify-center rounded p-1 text-zf-faint hover:bg-zf-error/15 hover:text-zf-error ${focusRing}`} onclick={() => void deleteProfile(profile.name)}>
                <Trash2 size={12} />
              </button>
            </span>
          </div>
        </div>
      </div>
    {/each}
  </div>
</div>
