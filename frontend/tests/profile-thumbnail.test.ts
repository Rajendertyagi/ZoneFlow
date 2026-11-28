/**
 * Tests for the schematic profile thumbnail helper.
 *
 * The backend `ProfileSummary` DTO carries only `zone_count` (no per-profile
 * rectangles), so thumbnails are schematic partitions, not exact previews.
 * These tests pin the count, non-overlap and bounds invariants the SVG relies on.
 */
import { describe, expect, test } from 'bun:test';
import { thumbnailRects } from '../src/lib/state/profile-thumbnail';

type Rect = { x: number; y: number; w: number; h: number };

function assertWithinBounds(rects: Rect[]): void {
  for (const r of rects) {
    expect(r.x).toBeGreaterThanOrEqual(0);
    expect(r.y).toBeGreaterThanOrEqual(0);
    expect(r.w).toBeGreaterThan(0);
    expect(r.h).toBeGreaterThan(0);
    expect(r.x + r.w).toBeLessThanOrEqual(100);
    expect(r.y + r.h).toBeLessThanOrEqual(100);
  }
}

function assertNonOverlapping(rects: Rect[]): void {
  for (let i = 0; i < rects.length; i++) {
    for (let j = i + 1; j < rects.length; j++) {
      const a = rects[i];
      const b = rects[j];
      const overlapX = a.x < b.x + b.w && b.x < a.x + a.w;
      const overlapY = a.y < b.y + b.h && b.y < a.y + a.h;
      expect(overlapX && overlapY).toBe(false);
    }
  }
}

describe('thumbnailRects', () => {
  test('count 1 returns one full rect', () => {
    expect(thumbnailRects(1)).toEqual([{ x: 0, y: 0, w: 100, h: 100 }]);
  });

  test('count 2 returns two non-overlapping vertical halves', () => {
    const rects = thumbnailRects(2);
    expect(rects.length).toBe(2);
    expect(rects[0]).toEqual({ x: 0, y: 0, w: 50, h: 100 });
    expect(rects[1]).toEqual({ x: 50, y: 0, w: 50, h: 100 });
    assertNonOverlapping(rects);
    assertWithinBounds(rects);
  });

  test('count 3 returns three non-overlapping rects', () => {
    const rects = thumbnailRects(3);
    expect(rects.length).toBe(3);
    assertNonOverlapping(rects);
    assertWithinBounds(rects);
  });

  test('counts 4, 5 and 6 return that many non-overlapping rects', () => {
    for (const count of [4, 5, 6]) {
      const rects = thumbnailRects(count);
      expect(rects.length).toBe(count);
      assertNonOverlapping(rects);
      assertWithinBounds(rects);
    }
  });

  test('every rect stays within the 0-100 box', () => {
    for (const count of [1, 2, 3, 4, 5, 6]) {
      assertWithinBounds(thumbnailRects(count));
    }
  });

  test('invalid counts (0, negative, >6) clamp to 1', () => {
    for (const count of [0, -1, -5, 7, 100]) {
      expect(thumbnailRects(count)).toEqual([{ x: 0, y: 0, w: 100, h: 100 }]);
    }
  });

  test('the same input returns a deep-equal output', () => {
    for (const count of [1, 2, 3, 4, 5, 6]) {
      expect(thumbnailRects(count)).toEqual(thumbnailRects(count));
    }
  });
});
