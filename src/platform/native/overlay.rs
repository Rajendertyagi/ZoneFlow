//! Layered drag-snap overlay window, DIB renderer, and flash timer (Layer 2).
//!
//! ## Thread ownership
//! - `overlay_wndproc` and all cached DIB handles (`overlay_dc`, `overlay_bitmap`,
//!   `overlay_bits`, `overlay_old`) are owned exclusively by `zoneflow-native` and
//!   released in `NativeLoop::finish()` (with a `Drop` backstop).

use super::{cursor_pos, next_span_anchor, span_union_for, NativeLoop, ACTIVE_MS, IDLE_MS};
use crate::core::contracts::commands::DockLifecycleEvent;
use crate::core::engine_core::Rect;
use std::ffi::c_void;
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetStockObject, SelectObject,
    SetBkMode, SetTextColor, TextOutW, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, BLENDFUNCTION, DEFAULT_GUI_FONT, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, TRANSPARENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, ShowWindow, UpdateLayeredWindow, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
    PBT_APMSUSPEND, SPI_SETWORKAREA, SW_HIDE, SW_SHOW, ULW_ALPHA, UPDATE_LAYERED_WINDOW_FLAGS,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_POWERBROADCAST, WM_SETTINGCHANGE, WM_WTSSESSION_CHANGE,
    WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};

pub(super) const OVERLAY_CLASS: PCWSTR = w!("ZoneFlow.Overlay.7f3a9b7c");
/// How long zones stay flashed on a profile switch (Feature A).
pub(super) const FLASH_MS: u64 = 500;

/// Pure: flash deadline for a flash starting at `now` (Feature A).
pub(super) fn flash_deadline(now: Instant) -> Instant {
    now + Duration::from_millis(FLASH_MS)
}

/// Pure: should a flash hide on this tick? Only once its deadline has
/// passed AND no gesture is active (a drag owns the overlay).
pub(super) fn flash_should_hide(
    flash_until: Option<Instant>,
    now: Instant,
    gesture_active: bool,
) -> bool {
    !gesture_active && matches!(flash_until, Some(until) if now >= until)
}

/// Pure: wait timeout for the run loop. Active drags poll fast; a pending
/// flash wakes at its deadline (clamped to the idle cadence) so the
/// 500 ms flash is not stretched by the 150 ms idle tick.
pub(super) fn loop_timeout_ms(
    gesture_active: bool,
    flash_until: Option<Instant>,
    now: Instant,
) -> u32 {
    if gesture_active {
        return ACTIVE_MS;
    }
    match flash_until {
        Some(until) => {
            let remaining = until.saturating_duration_since(now).as_millis();
            (remaining as u32).clamp(1, IDLE_MS)
        }
        None => IDLE_MS,
    }
}

/// Native-only overlay zone payload: geometry plus a short display label.
///
/// This is an **internal native message payload**, not an HTTP endpoint,
/// workspace DTO, theme API or persisted field. The cached rectangle is used
/// for visualization and hit-testing only: on release the native side sends
/// the selected `id` to the worker, which independently resolves it against
/// authoritative state before any `MoveWindow` command is issued.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverlayZone {
    pub id: i32,
    pub rect: Rect,
    /// Short display label (may be empty). Truncated by the renderer.
    pub label: String,
}

/// Pure predicate for whether a `WM_SETTINGCHANGE` message could affect the
/// desktop work area (`SPI_SETWORKAREA`, null lparam, or `"WorkArea"`).
pub(super) fn is_work_area_setting_change(wp: usize, lp: isize) -> bool {
    if wp == SPI_SETWORKAREA.0 as usize || lp == 0 {
        return true;
    }
    // String-identified WM_SETTINGCHANGE broadcasts use wParam == 0;
    // non-zero wParam values other than SPI_SETWORKAREA are unrelated SPI_* actions.
    if wp != 0 {
        return false;
    }
    // SAFETY: Windows passes a null-terminated UTF-16 string in LPARAM for
    // string-identified WM_SETTINGCHANGE broadcasts when wParam == 0 and lp != 0;
    // we read at most 9 u16 units and stop immediately on first mismatch (including NUL).
    let ptr = lp as *const u16;
    let target: [u8; 8] = *b"workarea";
    unsafe {
        for (i, &expected) in target.iter().enumerate() {
            let ch = *ptr.add(i);
            if ch > 0x7F || (ch as u8).to_ascii_lowercase() != expected {
                return false;
            }
        }
        *ptr.add(target.len()) == 0
    }
}

/// Pure classifier mapping `WM_POWERBROADCAST` and `WM_WTSSESSION_CHANGE`
/// window messages into [`DockLifecycleEvent`] transitions.
pub(super) fn classify_power_or_session_message(msg: u32, wp: usize) -> Option<DockLifecycleEvent> {
    match msg {
        WM_POWERBROADCAST => match wp as u32 {
            PBT_APMSUSPEND => Some(DockLifecycleEvent::PowerSuspend),
            PBT_APMRESUMEAUTOMATIC => Some(DockLifecycleEvent::PowerResumeAutomatic),
            PBT_APMRESUMESUSPEND => Some(DockLifecycleEvent::PowerResumeSuspend),
            _ => None,
        },
        WM_WTSSESSION_CHANGE => match wp as u32 {
            WTS_SESSION_LOCK => Some(DockLifecycleEvent::SessionLock),
            WTS_SESSION_UNLOCK => Some(DockLifecycleEvent::SessionUnlock),
            _ => None,
        },
        _ => None,
    }
}

/// Overlay window callback: click-through (WS_EX_TRANSPARENT) top-level popup
/// that also receives broadcast display/work-area/DPI, power, and WTS session
/// changes (unlike `HWND_MESSAGE` windows) and latches store-only flags for the
/// native tick (zero locks, zero Win32 calls inside the callback).
pub(super) unsafe extern "system" fn overlay_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    match msg {
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            super::hooks::mark_work_area_changed();
        }
        WM_SETTINGCHANGE if is_work_area_setting_change(wp.0, lp.0) => {
            super::hooks::mark_work_area_changed();
        }
        WM_POWERBROADCAST | WM_WTSSESSION_CHANGE => {
            if let Some(ev) = classify_power_or_session_message(msg, wp.0) {
                super::hooks::record_power_or_session_event(ev);
            }
        }
        _ => {}
    }
    // SAFETY: all arguments are the ones Windows passed to this callback.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

impl NativeLoop {
    /// Refresh the locally cached zone rectangles used by the overlay and
    /// drag-release hit testing. Driven by `NativeMessage::SetZones` from the
    /// worker after every state change.
    pub fn set_zones(&mut self, zones: Vec<OverlayZone>) {
        // Snap assist: a GEOMETRY change invalidates the offer (the
        // target zone may have moved/vanished). The worker re-pushes
        // identical geometry after every mutating command (incl. the
        // MoveWindow that just showed the assist), so only an actual
        // id/rect change hides it.
        let geometry_changed = zones.len() != self.zones.len()
            || zones
                .iter()
                .zip(self.zones.iter())
                .any(|(a, b)| a.id != b.id || a.rect != b.rect);
        self.zones = zones;
        // Perf H1b: a new zone set invalidates the painted buffer.
        self.overlay_full_dirty = true;
        if geometry_changed {
            self.hide_snap_assist();
        }
    }

    /// Refresh cached overlay colours/alpha from a Settings change so the next
    /// drag paints with the new values without a restart (§3.3 step 4).
    pub fn set_overlay_style(
        &mut self,
        tints: Vec<(u8, u8, u8)>,
        inactive_alpha: u8,
        active_alpha: u8,
    ) {
        if !tints.is_empty() {
            self.tints = tints;
        }
        self.inactive_alpha = inactive_alpha;
        self.active_alpha = active_alpha;
        // Perf H1b: restyling invalidates the painted buffer.
        self.overlay_full_dirty = true;
    }

    pub(super) fn show_overlay(&mut self) {
        // Perf H1b: the layered surface may not survive a hide/show cycle
        // (and zones may have changed while hidden), so the next paint
        // after a show is always a full repaint.
        self.overlay_full_dirty = true;
        // SAFETY: `self.overlay` is a valid window created on this thread.
        unsafe {
            let _ = ShowWindow(self.overlay, SW_SHOW);
        }
    }

    pub(super) fn hide_overlay(&mut self) {
        // SAFETY: `self.overlay` is a valid window created on this thread.
        unsafe {
            let _ = ShowWindow(self.overlay, SW_HIDE);
        }
        // Idle RAM: every hide path (gesture End/Cancel/EscapeCancel, flash
        // expiry, explicit HideOverlay) funnels through here, so release
        // the cached full-screen DIB (~31 MiB at 3840x2112) now instead of
        // retaining it until exit. `ensure_overlay_dib` recreates it lazily
        // on the next paint (which then full-repaints: release and recreate
        // both set `overlay_full_dirty`). Idempotent when never created.
        self.release_overlay_dib();
    }

    /// Feature A: flash the zones for 500 ms — show the overlay with no
    /// hovered zone (every zone at its inactive alpha) and (re)set the
    /// hide deadline. A re-flash simply resets the deadline.
    pub(super) fn flash_zones(&mut self) {
        self.hover_zone = -1;
        self.flash_until = Some(flash_deadline(Instant::now()));
        self.show_overlay();
        self.paint_overlay();
    }

    /// Feature A tick: hide the flashed overlay once its deadline has
    /// passed and no gesture owns it. A gesture Begin clears
    /// `flash_until` outright (see the run loop), so this only fires
    /// for an undisturbed flash.
    pub(super) fn tick_flash(&mut self, gesture_active: bool) {
        if flash_should_hide(self.flash_until, Instant::now(), gesture_active) {
            self.flash_until = None;
            self.hide_overlay();
        }
    }

    pub(super) fn update_overlay(&mut self, span_active: bool) {
        let (x, y) = cursor_pos();
        let hover = overlay_zone_at(&self.zones, x, y);
        self.hover_zone = hover.unwrap_or(-1);
        // F6 span tracking: the anchor is the first hovered zone while span
        // mode is engaged; with no hover yet there is no anchor and the
        // drag stays on the single-zone path.
        self.span_anchor = next_span_anchor(self.span_anchor, hover, span_active);
        self.span_union = span_union_for(
            self.span_anchor.and_then(|id| self.zone_rect(id)),
            hover.and_then(|id| self.zone_rect(id)),
        );
        self.paint_overlay();
    }

    /// Release the cached overlay DIB exactly once. Idempotent: handles are
    /// invalidated here, so the `Drop` backstop after `finish()` is a no-op.
    pub(super) fn release_overlay_dib(&mut self) {
        // Perf H1b: whatever follows a release recreates the DIB, and a
        // fresh DIB must be fully repainted before it is uploaded.
        self.overlay_full_dirty = true;
        if self.overlay_bitmap.is_invalid() {
            return;
        }
        // SAFETY: `overlay_bitmap` is selected into `overlay_dc` (since
        // creation) and both are valid handles owned by this loop on this
        // thread. Restore the displaced object first, then delete the
        // bitmap and DC exactly once.
        unsafe {
            if !self.overlay_old.is_invalid() {
                let _ = SelectObject(self.overlay_dc, self.overlay_old);
            }
            let _ = DeleteObject(self.overlay_bitmap.into());
            let _ = DeleteDC(self.overlay_dc);
        }
        self.overlay_dc = HDC::default();
        self.overlay_bitmap = HBITMAP::default();
        self.overlay_bits = std::ptr::null_mut();
        self.overlay_old = HGDIOBJ::default();
        self.overlay_size = (0, 0);
    }

    /// Ensure the cached overlay DIB exists at the current work-area size,
    /// creating it lazily on first paint (and again after a hide released
    /// it) and recreating only on a size change (perf H1: the old code
    /// allocated a full-screen DIB per frame).
    /// Returns `false` — after logging, mirroring the old per-paint failure
    /// behavior — when creation failed; the caller then skips this paint.
    /// On failure the cache is left invalid and nothing is leaked.
    pub(super) fn ensure_overlay_dib(&mut self) -> bool {
        if !self.overlay_bitmap.is_invalid() && self.overlay_size == (self.work.w, self.work.h) {
            return true;
        }
        self.release_overlay_dib();
        // SAFETY: creation discipline mirrors the old per-paint code. The
        // screen DC is released as soon as the compatible DC exists (the
        // memory DC is independent afterwards); every failure path deletes
        // what was created. On success the bitmap stays selected into the
        // DC for the cache's lifetime and `overlay_bits` is non-null.
        unsafe {
            let screen_dc = windows::Win32::Graphics::Gdi::GetDC(None);
            if screen_dc.is_invalid() {
                return false;
            }
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            let _ = windows::Win32::Graphics::Gdi::ReleaseDC(None, screen_dc);
            if mem_dc.is_invalid() {
                return false;
            }
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: self.work.w,
                biHeight: -self.work.h, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bitmap =
                match CreateDIBSection(Some(mem_dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::warn!(error = %e, "CreateDIBSection failed");
                        let _ = DeleteDC(mem_dc);
                        return false;
                    }
                };
            if bits.is_null() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(mem_dc);
                return false;
            }
            let old = SelectObject(mem_dc, bitmap.into());
            self.overlay_dc = mem_dc;
            self.overlay_bitmap = bitmap;
            self.overlay_bits = bits;
            self.overlay_old = old;
            self.overlay_size = (self.work.w, self.work.h);
            // Perf H1b: a freshly created DIB holds no valid frame.
            self.overlay_full_dirty = true;
            true
        }
    }

    /// Paint the layered overlay with per-zone alpha via `UpdateLayeredWindow`.
    /// Each zone is filled with its tint at the configured alpha and outlined;
    /// the hovered zone gets a thicker, fully opaque highlight border. The DIB
    /// is cached across frames while shown (perf H1) and released on hide
    /// (`hide_overlay`), in `finish()`, and by the `Drop` backstop.
    ///
    /// Perf H1b (Phase 2, measured): only the dynamic state (hover zone +
    /// span union) changes between drag frames, so a paint whose dynamic
    /// state matches the previous frame is skipped entirely, and otherwise
    /// only the previous + current dynamic rects are cleared and repainted
    /// (zones intersecting those clips, blits clipped to them, labels only
    /// for repainted zones). Zone-set/style/work-area/show transitions and
    /// upload failures force a full repaint. The upload itself remains the
    /// classic full-window `UpdateLayeredWindow`: measured upload share was
    /// ~29% of paint time (CPU buffer work dominated), below the >50%
    /// threshold for adopting `UpdateLayeredWindowIndirect`.
    pub(super) fn paint_overlay(&mut self) {
        if self.zones.is_empty() || self.tints.is_empty() {
            return;
        }
        if !self.ensure_overlay_dib() {
            return;
        }
        // Unchanged dynamic state: the DIB and the layered-window surface
        // already show exactly this frame (perf H1b skip).
        if !self.overlay_full_dirty
            && self.overlay_prev_hover == self.hover_zone
            && self.overlay_prev_span == self.span_union
            && self.overlay_prev_span_anchor == self.span_anchor
        {
            return;
        }
        let full_rect = (
            0usize,
            0usize,
            self.work.w.max(0) as usize,
            self.work.h.max(0) as usize,
        );
        let mut full = self.overlay_full_dirty;
        let mut clips: Vec<(usize, usize, usize, usize)> = vec![full_rect];
        if !full {
            let prev_hover_rect = if self.overlay_prev_hover >= 0 {
                self.zone_rect(self.overlay_prev_hover)
            } else {
                None
            };
            let curr_hover_rect = if self.hover_zone >= 0 {
                self.zone_rect(self.hover_zone)
            } else {
                None
            };
            clips = overlay_dirty_clips(
                prev_hover_rect,
                curr_hover_rect,
                self.overlay_prev_span,
                self.span_union,
                self.work,
            );
            if clips.is_empty() {
                // Dynamic state changed but every rect fell outside the
                // work area (or vanished): fall back to a safe full repaint.
                full = true;
                clips = vec![full_rect];
            }
        }
        // SAFETY: `ensure_overlay_dib` left a valid bitmap selected into
        // `overlay_dc` with a non-null bits pointer; the bits are used only
        // here, while the bitmap remains selected. The DIB is intentionally
        // NOT deselected/deleted per frame — it is cached and released
        // exactly once by `release_overlay_dib`.
        unsafe {
            let mem_dc = self.overlay_dc;
            let pixels = std::slice::from_raw_parts_mut(
                self.overlay_bits as *mut u8,
                (self.work.w as usize) * (self.work.h as usize) * 4,
            );
            let stride = self.work.w as usize;
            if full {
                pixels.fill(0);
            } else {
                // Clear only the dirty clips; everything outside them keeps
                // the previous frame's (still correct) pixels.
                for clip in &clips {
                    clear_buffer_rect(pixels, stride, *clip);
                }
            }
            for (idx, zone) in self.zones.iter().enumerate() {
                let Some(zrect) = buffer_rect(zone.rect, self.work) else {
                    continue;
                };
                if !clips.iter().any(|c| buf_rects_intersect(zrect, *c)) {
                    continue;
                }
                let (r, g, b) = self.tints[idx % self.tints.len()];
                let hovered = zone.id == self.hover_zone;
                let alpha = if hovered {
                    self.active_alpha
                } else {
                    self.inactive_alpha
                };
                let (x0, y0, x1, y1) = zrect;
                // Zone body at the configured alpha.
                blit_rect_clipped(pixels, stride, zrect, (r, g, b, alpha), &clips);
                // Outline: thicker and fully opaque on the hovered zone, a
                // subtle brighter edge elsewhere so every drop target is clear.
                let border = if hovered { 3usize } else { 1usize };
                let edge_alpha = if hovered {
                    255
                } else {
                    alpha.saturating_add(40).min(200)
                };
                let edge = (r, g, b, edge_alpha);
                blit_rect_clipped(
                    pixels,
                    stride,
                    (x0, y0, x1, (y0 + border).min(y1)),
                    edge,
                    &clips,
                );
                blit_rect_clipped(
                    pixels,
                    stride,
                    (x0, y1.saturating_sub(border).max(y0), x1, y1),
                    edge,
                    &clips,
                );
                blit_rect_clipped(
                    pixels,
                    stride,
                    (x0, y0, (x0 + border).min(x1), y1),
                    edge,
                    &clips,
                );
                blit_rect_clipped(
                    pixels,
                    stride,
                    (x1.saturating_sub(border).max(x0), y0, x1, y1),
                    edge,
                    &clips,
                );
            }

            // F6 span: fill the bounding-box union at the active alpha
            // with a bright outline, over the per-zone inactive paint.
            if let Some(union) = self.span_union {
                if let Some(urect) = buffer_rect(union, self.work) {
                    if clips.iter().any(|c| buf_rects_intersect(urect, *c)) {
                        let (r, g, b) = self
                            .span_anchor
                            .and_then(|id| {
                                self.zones
                                    .iter()
                                    .position(|z| z.id == id)
                                    .map(|idx| self.tints[idx % self.tints.len()])
                            })
                            .unwrap_or(self.tints[0]);
                        let (ux0, uy0, ux1, uy1) = urect;
                        blit_rect_clipped(
                            pixels,
                            stride,
                            urect,
                            (r, g, b, self.active_alpha),
                            &clips,
                        );
                        let border = 3usize;
                        let edge = (r, g, b, 255u8);
                        blit_rect_clipped(
                            pixels,
                            stride,
                            (ux0, uy0, ux1, (uy0 + border).min(uy1)),
                            edge,
                            &clips,
                        );
                        blit_rect_clipped(
                            pixels,
                            stride,
                            (ux0, uy1.saturating_sub(border).max(uy0), ux1, uy1),
                            edge,
                            &clips,
                        );
                        blit_rect_clipped(
                            pixels,
                            stride,
                            (ux0, uy0, (ux0 + border).min(ux1), uy1),
                            edge,
                            &clips,
                        );
                        blit_rect_clipped(
                            pixels,
                            stride,
                            (ux1.saturating_sub(border).max(ux0), uy0, ux1, uy1),
                            edge,
                            &clips,
                        );
                    }
                }
            }

            // Draw index badges and short labels last so they sit above the
            // zone fills. Best-effort: text failure never blocks the overlay.
            draw_zone_labels(mem_dc, pixels, stride, &self.zones, self.work, &clips);

            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let pt_src = POINT::default();
            let size = SIZE {
                cx: self.work.w,
                cy: self.work.h,
            };
            let pt_dst = POINT {
                x: self.work.x,
                y: self.work.y,
            };
            match UpdateLayeredWindow(
                self.overlay,
                None,
                Some(&pt_dst),
                Some(&size),
                Some(mem_dc),
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                UPDATE_LAYERED_WINDOW_FLAGS(ULW_ALPHA.0),
            ) {
                Ok(()) => {
                    self.overlay_prev_hover = self.hover_zone;
                    self.overlay_prev_span = self.span_union;
                    self.overlay_prev_span_anchor = self.span_anchor;
                    self.overlay_full_dirty = false;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "UpdateLayeredWindow failed");
                    // Retry as a full repaint on the next tick instead of
                    // trusting the (possibly stale) window surface.
                    self.overlay_full_dirty = true;
                }
            }
            // DIB stays cached for the next frame while shown (perf H1);
            // released on hide and by `release_overlay_dib` in finish()/Drop.
        }
    }
}

/// Hit-test the native cached overlay zones. The cache is visualization /
/// hit-testing only; the returned id is sent to the worker, which resolves it
/// independently against authoritative state before any `MoveWindow`.
pub(super) fn overlay_zone_at(zones: &[OverlayZone], x: i32, y: i32) -> Option<i32> {
    let pairs: Vec<(i32, Rect)> = zones.iter().map(|z| (z.id, z.rect)).collect();
    crate::core::engine_core::zone_at(&pairs, x, y)
}

/// Truncate a zone label to `max` characters, appending an ellipsis when cut.
/// Pure so the renderer's readability rule is unit-testable without GDI.
pub(super) fn truncate_label(label: &str, max: usize) -> String {
    let trimmed = label.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= max {
        return trimmed.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out: String = chars[..max - 1].iter().collect();
    out.push('…');
    out
}

/// Draw a 1-based index badge and a short zone name with lightweight GDI text.
///
/// GDI writes RGB into the DIB but may leave the alpha byte at 0; a final pass
/// restores alpha for drawn glyph pixels so `AC_SRC_ALPHA` blending shows them.
/// Text stays small and near each zone's top-left corner so it never obscures
/// the drop target. Rendering is best-effort: failure is ignored, never fatal
/// to the overlay or the Escape/cancel safety path.
///
/// Perf H1b: only zones intersecting `clips` are drawn, badge chips are
/// blitted clipped to `clips`, and the alpha-restore pass scans only the
/// label strip of each drawn zone instead of the whole DIB (measured at
/// ~7 ms/frame over the full 3840×2112 buffer). TextOut itself is not
/// clipped by GDI, but redrawing identical glyphs over identical glyphs is
/// idempotent, and the strip is sized generously (see
/// [`label_alpha_strip`]) to cover badge + label + spill.
///
/// # Safety
///
/// The caller must guarantee all of the following:
/// - `mem_dc` is a valid device context with the target 32bpp **top-down** DIB
///   section currently selected into it (so GDI text lands in that bitmap).
/// - `pixels` is the backing-byte slice of that exact DIB, and `stride` equals
///   `work.w` (the DIB width in pixels); each pixel is 4 BGRA bytes. The slice
///   must remain valid for the whole call and must not alias another writer.
/// - `work` is the same work-area rectangle used to create the DIB, so the
///   zone-to-overlay coordinate conversion stays in bounds.
/// - `clips` are buffer-coordinate rectangles already clipped to the DIB
///   bounds (see [`buffer_rect`]).
/// - The call happens on the owning (native main) thread, which created the
///   DC/DIB and is the only thread that touches them.
pub(super) unsafe fn draw_zone_labels(
    mem_dc: windows::Win32::Graphics::Gdi::HDC,
    pixels: &mut [u8],
    stride: usize,
    zones: &[OverlayZone],
    work: Rect,
    clips: &[(usize, usize, usize, usize)],
) {
    let font = GetStockObject(DEFAULT_GUI_FONT);
    if font.is_invalid() {
        return;
    }
    let old_font = SelectObject(mem_dc, font);
    let _ = SetBkMode(mem_dc, TRANSPARENT);
    // COLORREF is 0x00BBGGRR; 0x00FFFFFF is white.
    let _ = SetTextColor(mem_dc, COLORREF(0x00FFFFFF));

    const BADGE_W: usize = 20;
    const BADGE_H: usize = 18;
    let mut strips: Vec<(usize, usize, usize, usize)> = Vec::new();
    for (idx, zone) in zones.iter().enumerate() {
        let Some((x0, y0, x1, y1)) = buffer_rect(zone.rect, work) else {
            continue;
        };
        if !clips
            .iter()
            .any(|c| buf_rects_intersect((x0, y0, x1, y1), *c))
        {
            continue;
        }

        // Small dark chip with the 1-based index.
        let bx = x0 + 4;
        let by = y0 + 4;
        if bx + BADGE_W <= x1 && by + BADGE_H <= y1 {
            blit_rect_clipped(
                pixels,
                stride,
                (bx, by, bx + BADGE_W, by + BADGE_H),
                (16, 20, 28, 230),
                clips,
            );
            let index_text: Vec<u16> = (idx + 1).to_string().encode_utf16().collect();
            let _ = TextOutW(mem_dc, (bx + 5) as i32, (by + 2) as i32, &index_text);
        }

        // Short label to the right of the badge, ellipsized for readability.
        let label = truncate_label(&zone.label, 18);
        if !label.is_empty() {
            let text: Vec<u16> = label.encode_utf16().collect();
            let tx = (x0 + 4 + BADGE_W + 6) as i32;
            let ty = (y0 + 5) as i32;
            if (tx as usize) < x1 && (ty as usize) < y1 {
                let _ = TextOutW(mem_dc, tx, ty, &text);
            }
        }
        strips.push(label_alpha_strip(x0, y0, x1, work));
    }

    if !old_font.is_invalid() {
        let _ = SelectObject(mem_dc, old_font);
    }

    // GDI may leave the alpha byte at 0 for glyph pixels; make any drawn
    // (non-black) pixel opaque so UpdateLayeredWindow's AC_SRC_ALPHA shows
    // it. Perf H1b: restricted to the label strips of the zones drawn above
    // (the only pixels TextOut can have touched) instead of the whole DIB.
    for (sx0, sy0, sx1, sy1) in strips {
        for y in sy0..sy1 {
            for x in sx0..sx1 {
                let off = (y * stride + x) * 4;
                if off + 3 < pixels.len()
                    && pixels[off + 3] == 0
                    && (pixels[off] != 0 || pixels[off + 1] != 0 || pixels[off + 2] != 0)
                {
                    pixels[off + 3] = 255;
                }
            }
        }
    }
}

/// Convert a screen-space rect to clipped DIB buffer coordinates
/// `(x0, y0, x1, y1)` relative to `work`. Returns `None` when the rect does
/// not intersect the work area. Perf H1b: clamping is done in `i32` first,
/// so a rect entirely left/above the work area yields `None` instead of
/// wrapping through `usize` casts (the old inline conversion clamped such
/// rects to the full width).
pub(super) fn buffer_rect(rect: Rect, work: Rect) -> Option<(usize, usize, usize, usize)> {
    if work.w <= 0 || work.h <= 0 {
        return None;
    }
    let x0 = (rect.x - work.x).clamp(0, work.w);
    let y0 = (rect.y - work.y).clamp(0, work.h);
    let x1 = (rect.x - work.x + rect.w).clamp(0, work.w);
    let y1 = (rect.y - work.y + rect.h).clamp(0, work.h);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some((x0 as usize, y0 as usize, x1 as usize, y1 as usize))
}

/// Whether two buffer-coordinate rects `(x0, y0, x1, y1)` overlap with
/// positive area.
pub(super) fn buf_rects_intersect(
    a: (usize, usize, usize, usize),
    b: (usize, usize, usize, usize),
) -> bool {
    a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3
}

/// Perf H1b dirty clips for one overlay frame: the previous + current hover
/// rects and span-union rects, converted to buffer coordinates, empties
/// dropped, exact duplicates removed (order preserved). Pure so the dirty
/// set is unit-testable.
pub(super) fn overlay_dirty_clips(
    prev_hover: Option<Rect>,
    curr_hover: Option<Rect>,
    prev_span: Option<Rect>,
    curr_span: Option<Rect>,
    work: Rect,
) -> Vec<(usize, usize, usize, usize)> {
    let mut clips: Vec<(usize, usize, usize, usize)> = Vec::new();
    for rect in [prev_hover, curr_hover, prev_span, curr_span]
        .into_iter()
        .flatten()
    {
        if let Some(buf) = buffer_rect(rect, work) {
            if !clips.contains(&buf) {
                clips.push(buf);
            }
        }
    }
    clips
}

/// Fill a rectangle in a top-down 32bpp BGRA DIB, clipped to each of
/// `clips` (buffer coordinates). Overlapping clips repaint the overlap with
/// the same color, which is idempotent. Coordinates are clipped by the
/// caller to the DIB bounds; out-of-range pixels are ignored rather than
/// wrapping rows (see [`blit_rect`]).
pub(super) fn blit_rect_clipped(
    pixels: &mut [u8],
    stride: usize,
    rect: (usize, usize, usize, usize),
    color: (u8, u8, u8, u8),
    clips: &[(usize, usize, usize, usize)],
) {
    for clip in clips {
        let x0 = rect.0.max(clip.0);
        let y0 = rect.1.max(clip.1);
        let x1 = rect.2.min(clip.2);
        let y1 = rect.3.min(clip.3);
        if x1 > x0 && y1 > y0 {
            blit_rect(pixels, stride, (x0, y0, x1, y1), color);
        }
    }
}

/// Perf H1b: the strip around a zone's badge/label where GDI `TextOut` may
/// have written glyph pixels with a zero alpha byte. The label is drawn at
/// the zone's top-left (badge at +4/+4, text starting at +30/+5, at most 18
/// ellipsized chars), so the strip extends generously right (384 px past
/// the zone's right edge covers label spill past narrow zones even at high
/// DPI) and down (64 px covers the stock font at high DPI and spill below
/// short zones), clamped to the work area.
pub(super) fn label_alpha_strip(
    x0: usize,
    y0: usize,
    x1: usize,
    work: Rect,
) -> (usize, usize, usize, usize) {
    let max_x = work.w.max(0) as usize;
    let max_y = work.h.max(0) as usize;
    (
        x0.min(max_x),
        y0.min(max_y),
        x1.saturating_add(384).min(max_x),
        y0.saturating_add(64).min(max_y),
    )
}

/// Zero a buffer-coordinate rect in a top-down 32bpp BGRA DIB, one memset
/// per row (far faster than a per-pixel loop for large clips). Coordinates
/// are clipped by the caller to the DIB bounds.
pub(super) fn clear_buffer_rect(
    pixels: &mut [u8],
    stride: usize,
    (x0, y0, x1, y1): (usize, usize, usize, usize),
) {
    let row_bytes = (x1 - x0) * 4;
    for y in y0..y1 {
        let start = (y * stride + x0) * 4;
        let end = start + row_bytes;
        if end <= pixels.len() {
            pixels[start..end].fill(0);
        }
    }
}

/// Fill a rectangle in a top-down 32bpp BGRA DIB. Coordinates are clipped by
/// the caller; out-of-range pixels are ignored rather than wrapping rows.
pub(super) fn blit_rect(
    pixels: &mut [u8],
    stride: usize,
    (x0, y0, x1, y1): (usize, usize, usize, usize),
    (r, g, b, a): (u8, u8, u8, u8),
) {
    let a16 = a as u16;
    let pr = ((r as u16 * a16) / 255) as u8;
    let pg = ((g as u16 * a16) / 255) as u8;
    let pb = ((b as u16 * a16) / 255) as u8;
    for y in y0..y1 {
        for x in x0..x1 {
            let off = (y * stride + x) * 4;
            if off + 3 < pixels.len() {
                // `UpdateLayeredWindow` with `AC_SRC_ALPHA` requires premultiplied BGRA.
                pixels[off] = pb;
                pixels[off + 1] = pg;
                pixels[off + 2] = pr;
                pixels[off + 3] = a;
            }
        }
    }
}

/// Parse `#RRGGBB` into RGB; malformed values fall back to neutral grey.
pub(super) fn parse_tint(s: &str) -> (u8, u8, u8) {
    let hex = s.trim().trim_start_matches('#');
    if hex.len() == 6 && hex.is_ascii() {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&hex[0..2], 16),
            u8::from_str_radix(&hex[2..4], 16),
            u8::from_str_radix(&hex[4..6], 16),
        ) {
            return (r, g, b);
        }
    }
    (128, 128, 128)
}

#[cfg(test)]
mod setting_change_tests {
    use super::is_work_area_setting_change;
    use windows::Win32::UI::WindowsAndMessaging::SPI_SETWORKAREA;

    #[test]
    fn work_area_setting_change_handles_spi_null_and_case_insensitive_string() {
        assert!(is_work_area_setting_change(SPI_SETWORKAREA.0 as usize, 0));
        assert!(is_work_area_setting_change(0, 0));
        // Non-zero unrelated wParam must return false WITHOUT dereferencing lp.
        assert!(!is_work_area_setting_change(0x1234, 0xDEAD_BEEF_isize));

        let mixed: Vec<u16> = "WorkArea\0".encode_utf16().collect();
        let lower: Vec<u16> = "workarea\0".encode_utf16().collect();
        let other: Vec<u16> = "ImmersiveColorSet\0".encode_utf16().collect();
        assert!(is_work_area_setting_change(0, mixed.as_ptr() as isize));
        assert!(is_work_area_setting_change(0, lower.as_ptr() as isize));
        assert!(!is_work_area_setting_change(0, other.as_ptr() as isize));
    }
}
