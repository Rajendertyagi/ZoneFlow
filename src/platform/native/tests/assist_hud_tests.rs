use super::super::gesture::{
    should_make_transparent, transparency_apply_exstyle, transparency_clear_exstyle,
    transparency_restore, DragTransparency, TransparencyRestore, DRAG_TRANSPARENT_ALPHA,
};
use super::super::hud::*;
use super::super::overlay::*;
use super::super::snap_assist::*;
use super::super::*;
use std::time::Duration;

#[test]
fn parse_tint_handles_valid_and_invalid_hex() {
    assert_eq!(parse_tint("#010203"), (1, 2, 3));
    assert_eq!(parse_tint("F5B544"), (0xF5, 0xB5, 0x44));
    assert_eq!(parse_tint("nonsense"), (128, 128, 128));
}

/* ------------------------- snap assist ------------------------------ */

#[test]
fn assist_layout_single_row_up_to_six() {
    let work = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    let (cols, rows, win_w, win_h) = assist_layout(6, work);
    assert_eq!((cols, rows), (6, 1));
    assert_eq!(win_w, 20 + 6 * 176 + 5 * 8);
    assert_eq!(win_h, 20 + 132);
    let (cols, rows, _, _) = assist_layout(1, work);
    assert_eq!((cols, rows), (1, 1));
    assert_eq!(assist_layout(0, work), (0, 0, 0, 0));
    assert!(assist_card_rects(0, work).is_empty());
}

#[test]
fn assist_layout_wraps_two_rows_when_too_wide() {
    let work = Rect {
        x: 0,
        y: 0,
        w: 800,
        h: 1040,
    };
    let (cols, rows, win_w, win_h) = assist_layout(6, work);
    assert_eq!((cols, rows), (3, 2));
    assert_eq!(win_w, 20 + 3 * 176 + 2 * 8);
    assert_eq!(win_h, 20 + 2 * 132 + 8);
    let cards = assist_card_rects(6, work);
    assert_eq!(cards.len(), 6);
    // Second row starts below the first.
    assert_eq!(cards[3].x, cards[0].x);
    assert!(cards[3].y > cards[0].y);
}

#[test]
fn assist_thumb_rect_inside_card_with_title_below() {
    let work = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    let cards = assist_card_rects(3, work);
    let card = cards[0];
    assert_eq!(
        card,
        Rect {
            x: 10,
            y: 10,
            w: 176,
            h: 132
        }
    );
    let thumb = assist_thumb_rect(card);
    assert_eq!(
        thumb,
        Rect {
            x: 16,
            y: 16,
            w: 164,
            h: 98
        }
    );
    // Thumb dest stays strictly inside the card; the title strip
    // (bottom ASSIST_TITLE_H) lies below the thumb rect.
    assert!(thumb.x > card.x && thumb.y > card.y);
    assert!(thumb.x + thumb.w < card.x + card.w);
    assert!(thumb.y + thumb.h <= card.y + card.h - ASSIST_TITLE_H);
}

#[test]
fn assist_window_rect_centers_in_zone_and_clamps_to_work() {
    let work = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    let target = Rect {
        x: 100,
        y: 100,
        w: 400,
        h: 300,
    };
    assert_eq!(
        assist_window_rect(target, 200, 100, work),
        Rect {
            x: 200,
            y: 200,
            w: 200,
            h: 100
        }
    );
    // Near the right edge: centered would overflow, so it clamps.
    let edge = Rect {
        x: 1800,
        y: 0,
        w: 120,
        h: 100,
    };
    let placed = assist_window_rect(edge, 200, 100, work);
    assert_eq!(placed.x, 1920 - 200);
    assert_eq!(placed.y, 0);
    // Window larger than the work area pins to the origin.
    let huge = assist_window_rect(target, 3000, 100, work);
    assert_eq!(huge.x, work.x);
}

#[test]
fn assist_hit_test_cards_and_gaps() {
    let work = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    let cards = assist_card_rects(3, work);
    assert_eq!(assist_hit_test(&cards, 20, 20), Some(0));
    assert_eq!(assist_hit_test(&cards, cards[1].x + 5, 20), Some(1));
    // The 8px gap between cards hits nothing.
    assert_eq!(
        assist_hit_test(&cards, cards[0].x + cards[0].w + 2, 20),
        None
    );
    assert_eq!(assist_hit_test(&cards, 0, 0), None);
    assert_eq!(assist_hit_test(&[], 20, 20), None);
}

#[test]
fn assist_arming_and_dismiss_edges() {
    // Arming: only an observed LMB-up arms (the drag-release click
    // that showed the assist must not dismiss it).
    assert!(!assist_arm_update(false, true));
    assert!(assist_arm_update(false, false));
    assert!(assist_arm_update(true, true));
    // Click-outside: armed + fresh edge + outside only.
    assert!(assist_should_hide_on_click(true, false, true, false));
    assert!(!assist_should_hide_on_click(true, false, true, true));
    assert!(!assist_should_hide_on_click(false, false, true, false));
    assert!(!assist_should_hide_on_click(true, true, true, false));
    assert!(!assist_should_hide_on_click(true, false, false, false));
    // Esc edge while visible only.
    assert!(assist_should_hide_on_esc(true, false, true));
    assert!(!assist_should_hide_on_esc(true, true, true));
    assert!(!assist_should_hide_on_esc(false, false, true));
}

/* --------------------------- F5: HUD -------------------------------- */

#[test]
fn hud_window_pos_is_bottom_centre() {
    let work = Rect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1040,
    };
    assert_eq!(hud_window_pos(work, 220, 110), (850, 914));
    // Offset work area (secondary monitor origin) shifts accordingly.
    let work2 = Rect {
        x: -1920,
        y: 0,
        w: 1920,
        h: 1040,
    };
    assert_eq!(hud_window_pos(work2, 220, 110), (-1070, 914));
}

#[test]
fn hud_preview_rects_scale_percent_zones() {
    use crate::core::ui_core::geometry::RectPct;
    let zones = vec![
        RectPct {
            x: 0.0,
            y: 0.0,
            w: 50.0,
            h: 100.0,
        },
        RectPct {
            x: 50.0,
            y: 0.0,
            w: 50.0,
            h: 100.0,
        },
        RectPct {
            x: 25.0,
            y: 25.0,
            w: 50.0,
            h: 50.0,
        },
    ];
    let rects = hud_preview_rects(&zones, (10, 34, 200, 66));
    assert_eq!(rects[0], (10, 34, 110, 100));
    assert_eq!(rects[1], (110, 34, 210, 100));
    assert_eq!(rects[2], (60, 51, 160, 84));
    assert!(hud_preview_rects(&[], (10, 34, 200, 66)).is_empty());
}

#[test]
fn f5_notifier_show_profile_hud_pushes_message() {
    use crate::core::ui_core::geometry::RectPct;
    let queue = Arc::new(NativeQueue::new());
    let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
    notifier.show_profile_hud(
        "Coding",
        vec![RectPct {
            x: 0.0,
            y: 0.0,
            w: 50.0,
            h: 100.0,
        }],
    );
    let drained = queue.drain();
    assert_eq!(drained.len(), 1);
    match &drained[0] {
        NativeMessage::ShowProfileHud { name, zones } => {
            assert_eq!(name, "Coding");
            assert_eq!(zones.len(), 1);
            assert_eq!(zones[0].w, 50.0);
        }
        other => panic!("unexpected message: {other:?}"),
    }
    // Kind-coalesced: a second show replaces the first.
    notifier.show_profile_hud("Trading", vec![]);
    let drained = queue.drain();
    assert_eq!(drained.len(), 1);
    match &drained[0] {
        NativeMessage::ShowProfileHud { name, .. } => assert_eq!(name, "Trading"),
        other => panic!("unexpected message: {other:?}"),
    }
}

/* --------------------- Feature A: flash zones ----------------------- */

#[test]
fn flash_deadline_and_hide_decision() {
    let now = Instant::now();
    let until = flash_deadline(now);
    assert_eq!(until.duration_since(now), Duration::from_millis(500));
    // Before the deadline: keep showing.
    assert!(!flash_should_hide(Some(until), now, false));
    // At/after the deadline with no gesture: hide.
    assert!(flash_should_hide(Some(until), until, false));
    assert!(flash_should_hide(
        Some(until),
        until + Duration::from_millis(1),
        false
    ));
    // A gesture owns the overlay: never hide mid-drag.
    assert!(!flash_should_hide(Some(until), until, true));
    // No flash pending: never hide.
    assert!(!flash_should_hide(None, until, false));
    // Re-flash resets the deadline (a later deadline hides later).
    let later = flash_deadline(now + Duration::from_millis(400));
    assert!(later > until);
    assert!(!flash_should_hide(Some(later), until, false));
}

#[test]
fn loop_timeout_wakes_at_flash_deadline() {
    let now = Instant::now();
    assert_eq!(loop_timeout_ms(true, None, now), ACTIVE_MS);
    assert_eq!(loop_timeout_ms(false, None, now), IDLE_MS);
    // 500 ms out clamps to the idle cadence; 50 ms out wakes in 50 ms.
    assert_eq!(
        loop_timeout_ms(false, Some(flash_deadline(now)), now),
        IDLE_MS
    );
    assert_eq!(
        loop_timeout_ms(false, Some(now + Duration::from_millis(50)), now),
        50
    );
    // Past deadline clamps to 1 ms (hide on the next tick).
    assert_eq!(
        loop_timeout_ms(false, Some(now), now + Duration::from_millis(10)),
        1
    );
    // Active drag always wins over the flash deadline.
    assert_eq!(
        loop_timeout_ms(true, Some(now + Duration::from_millis(50)), now),
        ACTIVE_MS
    );
}

#[test]
fn notifier_flash_zones_pushes_coalesced_message() {
    let queue = Arc::new(NativeQueue::new());
    let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
    notifier.flash_zones();
    notifier.flash_zones();
    let drained = queue.drain();
    assert_eq!(drained.len(), 1, "re-flash must coalesce: {drained:?}");
    assert!(matches!(drained[0], NativeMessage::FlashZones));
    assert_eq!(NativeMessage::FlashZones.kind(), 12);
}

/* ---------------- Feature B: drag transparency ---------------------- */

#[test]
fn transparency_decision_and_exstyle_helpers() {
    // Only when enabled, not own, not elevation-blocked.
    assert!(should_make_transparent(true, false, false));
    assert!(!should_make_transparent(false, false, false));
    assert!(!should_make_transparent(true, true, false));
    assert!(!should_make_transparent(true, false, true));

    let layered_bit = WS_EX_LAYERED.0 as isize;
    // Apply sets the bit, preserving other bits; idempotent.
    assert_eq!(transparency_apply_exstyle(0), layered_bit);
    assert_eq!(
        transparency_apply_exstyle(0x10 | layered_bit),
        0x10 | layered_bit
    );
    // Clear removes only the layered bit.
    assert_eq!(transparency_clear_exstyle(0x10 | layered_bit), 0x10);
    assert_eq!(transparency_clear_exstyle(0x10), 0x10);

    // Restore: previously layered -> full attributes back; otherwise clear bit.
    let was = DragTransparency {
        hwnd: 42,
        was_layered: true,
        prev_colorkey: 0x112233,
        prev_alpha: 200,
        prev_flags: 0x3,
    };
    assert_eq!(
        transparency_restore(&was),
        TransparencyRestore::RestoreLayered {
            colorkey: 0x112233,
            alpha: 200,
            flags: 0x3,
        }
    );
    let was_not = DragTransparency {
        hwnd: 42,
        was_layered: false,
        prev_colorkey: 0,
        prev_alpha: 255,
        prev_flags: 0,
    };
    assert_eq!(
        transparency_restore(&was_not),
        TransparencyRestore::ClearLayered
    );
    assert_eq!(DRAG_TRANSPARENT_ALPHA, 160);
}

/* ------------------------ WP5: overlay labels ----------------------- */

#[test]
fn set_zones_message_carries_labels() {
    let queue = Arc::new(NativeQueue::new());
    let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
    let zones = vec![OverlayZone {
        id: 7,
        rect: Rect {
            x: 1,
            y: 2,
            w: 3,
            h: 4,
        },
        label: "Editor".into(),
    }];
    notifier.set_zones(zones.clone());
    let drained = queue.drain();
    assert_eq!(drained.len(), 1);
    match &drained[0] {
        NativeMessage::SetZones { zones: got } => assert_eq!(got, &zones),
        other => panic!("unexpected message: {other:?}"),
    }
}

#[test]
fn truncate_label_ellipsizes_long_names() {
    assert_eq!(truncate_label("Editor", 18), "Editor");
    assert_eq!(truncate_label("  Browser  ", 18), "Browser");
    let short = truncate_label("A very long zone name that should be shortened", 10);
    assert_eq!(short.chars().count(), 10);
    assert!(short.ends_with('…'));
    assert_eq!(truncate_label("Anything", 0), "");
}

#[test]
fn buffer_rect_converts_and_clamps_to_work() {
    let work = Rect {
        x: 100,
        y: 50,
        w: 800,
        h: 600,
    };
    // Fully inside: plain offset.
    assert_eq!(
        buffer_rect(
            Rect {
                x: 200,
                y: 150,
                w: 300,
                h: 200
            },
            work
        ),
        Some((100, 100, 400, 300))
    );
    // Partially off the left/top and right/bottom edges: clamped.
    assert_eq!(
        buffer_rect(
            Rect {
                x: 0,
                y: 0,
                w: 300,
                h: 200
            },
            work
        ),
        Some((0, 0, 200, 150))
    );
    assert_eq!(
        buffer_rect(
            Rect {
                x: 800,
                y: 550,
                w: 300,
                h: 200
            },
            work
        ),
        Some((700, 500, 800, 600))
    );
}

#[test]
fn buffer_rect_outside_work_is_none() {
    let work = Rect {
        x: 100,
        y: 50,
        w: 800,
        h: 600,
    };
    // Entirely left of the work area (must not wrap to full width).
    assert_eq!(
        buffer_rect(
            Rect {
                x: 0,
                y: 100,
                w: 50,
                h: 100
            },
            work
        ),
        None
    );
    // Entirely below the work area.
    assert_eq!(
        buffer_rect(
            Rect {
                x: 200,
                y: 700,
                w: 100,
                h: 100
            },
            work
        ),
        None
    );
    // Degenerate work area.
    assert_eq!(
        buffer_rect(
            Rect {
                x: 0,
                y: 0,
                w: 10,
                h: 10
            },
            Rect {
                x: 0,
                y: 0,
                w: 0,
                h: 0
            }
        ),
        None
    );
}

#[test]
fn overlay_dirty_clips_cover_prev_and_curr_hover_and_span() {
    let work = Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 800,
    };
    let a = Rect {
        x: 0,
        y: 0,
        w: 500,
        h: 800,
    };
    let b = Rect {
        x: 500,
        y: 0,
        w: 500,
        h: 800,
    };
    let span = Rect {
        x: 100,
        y: 100,
        w: 800,
        h: 600,
    };
    // Hover moved A -> B: both rects are dirty, in order.
    assert_eq!(
        overlay_dirty_clips(Some(a), Some(b), None, None, work),
        vec![(0, 0, 500, 800), (500, 0, 1000, 800)]
    );
    // Hover unchanged + span appeared: hover rect once (deduped), span.
    assert_eq!(
        overlay_dirty_clips(Some(a), Some(a), None, Some(span), work),
        vec![(0, 0, 500, 800), (100, 100, 900, 700)]
    );
    // Nothing dynamic on either frame: no clips.
    assert!(overlay_dirty_clips(None, None, None, None, work).is_empty());
    // Span shrank: previous (larger) span rect stays dirty.
    let small_span = Rect {
        x: 200,
        y: 200,
        w: 200,
        h: 200,
    };
    assert_eq!(
        overlay_dirty_clips(None, None, Some(span), Some(small_span), work),
        vec![(100, 100, 900, 700), (200, 200, 400, 400)]
    );
}

#[test]
fn blit_rect_clipped_paints_only_the_intersection() {
    // 8x4 BGRA buffer, stride 8.
    let mut pixels = vec![0u8; 8 * 4 * 4];
    blit_rect_clipped(
        &mut pixels,
        8,
        (2, 1, 6, 3),
        (10, 20, 30, 40),
        &[(0, 0, 4, 4)],
    );
    let px = |x: usize, y: usize| {
        let off = (y * 8 + x) * 4;
        (
            pixels[off],
            pixels[off + 1],
            pixels[off + 2],
            pixels[off + 3],
        )
    };
    // Inside both rect and clip: painted in premultiplied BGRA for AC_SRC_ALPHA.
    // (10, 20, 30, 40) -> b=30*40/255=4, g=20*40/255=3, r=10*40/255=1, a=40.
    assert_eq!(px(3, 2), (4, 3, 1, 40));
    assert_eq!(px(2, 1), (4, 3, 1, 40));
    // Inside rect but outside clip: untouched.
    assert_eq!(px(5, 2), (0, 0, 0, 0));
    // Inside clip but outside rect: untouched.
    assert_eq!(px(2, 0), (0, 0, 0, 0));
    // Alpha=255 passes RGB through unchanged; alpha=0 zeroes RGB.
    blit_rect_clipped(
        &mut pixels,
        8,
        (0, 0, 1, 1),
        (10, 20, 30, 255),
        &[(0, 0, 8, 4)],
    );
    let px_at = |buf: &[u8], x: usize, y: usize| {
        let off = (y * 8 + x) * 4;
        (buf[off], buf[off + 1], buf[off + 2], buf[off + 3])
    };
    assert_eq!(px_at(&pixels, 0, 0), (30, 20, 10, 255));
    blit_rect_clipped(
        &mut pixels,
        8,
        (1, 0, 2, 1),
        (10, 20, 30, 0),
        &[(0, 0, 8, 4)],
    );
    assert_eq!(px_at(&pixels, 1, 0), (0, 0, 0, 0));
}

#[test]
fn clear_buffer_rect_zeroes_only_the_rect() {
    let mut pixels = vec![7u8; 8 * 4 * 4];
    clear_buffer_rect(&mut pixels, 8, (2, 1, 5, 3));
    let px = |x: usize, y: usize| {
        let off = (y * 8 + x) * 4;
        (
            pixels[off],
            pixels[off + 1],
            pixels[off + 2],
            pixels[off + 3],
        )
    };
    assert_eq!(px(2, 1), (0, 0, 0, 0));
    assert_eq!(px(4, 2), (0, 0, 0, 0));
    assert_eq!(px(5, 2), (7, 7, 7, 7));
    assert_eq!(px(2, 0), (7, 7, 7, 7));
    assert_eq!(px(2, 3), (7, 7, 7, 7));
}

#[test]
fn label_alpha_strip_extends_right_and_down_clamped_to_work() {
    let work = Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 800,
    };
    assert_eq!(label_alpha_strip(10, 20, 200, work), (10, 20, 584, 84));
    // Near the right/bottom edges the strip clamps to the work area.
    assert_eq!(
        label_alpha_strip(900, 780, 990, work),
        (900, 780, 1000, 800)
    );
}
