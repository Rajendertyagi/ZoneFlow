/**
 * Schematic profile thumbnails derived from `zone_count`.
 *
 * The backend `ProfileSummary` DTO exposes only `name`, `zone_count`, `applied`
 * and `selected` — it carries no per-profile zone rectangles. Exact geometry
 * would require extending that DTO (a backend API change, out of scope here).
 * These layouts are therefore SCHEMATIC: they convey how many zones a profile
 * has and a plausible partition, NOT the user's real zone geometry.
 */

export type ThumbnailRect = { x: number; y: number; w: number; h: number };

/** Normalized 0–100 partitions, one per supported zone count. */
const SCHEMATIC: Record<number, ThumbnailRect[]> = {
  // 1 — full frame.
  1: [{ x: 0, y: 0, w: 100, h: 100 }],

  // 2 — vertical halves.
  2: [
    { x: 0, y: 0, w: 50, h: 100 },
    { x: 50, y: 0, w: 50, h: 100 },
  ],

  // 3 — one full half + two stacked quarters.
  3: [
    { x: 0, y: 0, w: 50, h: 100 },
    { x: 50, y: 0, w: 50, h: 50 },
    { x: 50, y: 50, w: 50, h: 50 },
  ],

  // 4 — quadrants.
  4: [
    { x: 0, y: 0, w: 50, h: 50 },
    { x: 50, y: 0, w: 50, h: 50 },
    { x: 0, y: 50, w: 50, h: 50 },
    { x: 50, y: 50, w: 50, h: 50 },
  ],

  // 5 — three columns; the middle column is split into three stacked rows.
  5: [
    { x: 0, y: 0, w: 33, h: 100 },
    { x: 33, y: 0, w: 33, h: 34 },
    { x: 33, y: 34, w: 33, h: 33 },
    { x: 33, y: 67, w: 33, h: 33 },
    { x: 66, y: 0, w: 34, h: 100 },
  ],

  // 6 — three columns, each split into two stacked halves.
  6: [
    { x: 0, y: 0, w: 33, h: 50 },
    { x: 0, y: 50, w: 33, h: 50 },
    { x: 33, y: 0, w: 33, h: 50 },
    { x: 33, y: 50, w: 33, h: 50 },
    { x: 66, y: 0, w: 34, h: 50 },
    { x: 66, y: 50, w: 34, h: 50 },
  ],
};

/**
 * Return normalized schematic rectangles for a profile's zone count.
 * Counts outside 1–6 clamp to 1. A fresh copy is returned on every call so
 * callers cannot mutate the shared schematic definitions.
 */
export function thumbnailRects(zoneCount: number): ThumbnailRect[] {
  const count = zoneCount < 1 || zoneCount > 6 ? 1 : zoneCount;
  return SCHEMATIC[count].map((r) => ({ ...r }));
}
