//! Profile-switch floating HUD window (F5) (Layer 2).
//!
//! ## Thread ownership
//! - `hud_wndproc`, lazy window creation (`ensure_hud_window`), and `TIMER_PROFILE_HUD`
//!   live exclusively on `zoneflow-native` with zero shared mutable state.

use super::{blit_rect, truncate_label, NativeLoop};
use crate::core::engine_core::Rect;
use std::ffi::c_void;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetStockObject, SelectObject,
    SetBkMode, SetTextColor, TextOutW, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, BLENDFUNCTION, DEFAULT_GUI_FONT, DIB_RGB_COLORS, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, KillTimer, SetTimer, ShowWindow, UpdateLayeredWindow, SW_HIDE,
    SW_SHOW, ULW_ALPHA, UPDATE_LAYERED_WINDOW_FLAGS, WM_TIMER, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

pub(super) const HUD_CLASS: PCWSTR = w!("ZoneFlow.Hud.7f3a9b7c");
const TIMER_PROFILE_HUD: usize = 2;
/// Profile HUD size (F5): small layered preview at the bottom-centre of
/// the work area, auto-hidden after 1500 ms.
pub(super) const HUD_W: i32 = 220;
pub(super) const HUD_H: i32 = 110;
const HUD_HIDE_MS: u32 = 1500;

/// Profile HUD callback (F5): the auto-hide timer lives on the HUD window
/// itself, so `WM_TIMER` with `TIMER_PROFILE_HUD` hides it (and kills the
/// timer) without any shared state. Everything else is default handling;
/// the HUD is click-through/no-activate and never receives input.
pub(super) unsafe extern "system" fn hud_wndproc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    if msg == WM_TIMER && wp.0 == TIMER_PROFILE_HUD {
        // SAFETY: `hwnd` is the HUD window being timed; both calls take no
        // caller pointers and tolerate an already-hidden window.
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_PROFILE_HUD);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        return LRESULT(0);
    }
    // SAFETY: all arguments are the ones Windows passed to this callback.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

impl NativeLoop {
    /// Create the HUD window on first use (F5). Native-thread owned,
    /// layered/click-through/no-activate/topmost/tool, hidden until shown.
    fn ensure_hud_window(&mut self) -> bool {
        if !self.hud.is_invalid() {
            return true;
        }
        // SAFETY: GetModuleHandleW(None) returns the current module's
        // HINSTANCE or an error; no caller pointers are involved.
        let hinstance = match unsafe { GetModuleHandleW(None) } {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(error = %e, "HUD: GetModuleHandleW failed");
                return false;
            }
        };
        let (hx, hy) = hud_window_pos(self.work, HUD_W, HUD_H);
        // SAFETY: HUD_CLASS is registered in `new`; all coordinates are by
        // value. The window starts hidden (no SW_SHOW) and is painted via
        // UpdateLayeredWindow before it is shown.
        match unsafe {
            CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE,
                HUD_CLASS,
                w!(""),
                WS_POPUP,
                hx,
                hy,
                HUD_W,
                HUD_H,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
        } {
            Ok(h) => {
                self.hud = h;
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "HUD window creation failed");
                false
            }
        }
    }

    /// Show the profile HUD (F5): paint once, show, and (re)start the
    /// 1500 ms auto-hide timer. Re-show kills the previous timer first so
    /// rapid profile switches reset the hide deadline.
    pub(super) fn show_profile_hud(
        &mut self,
        name: &str,
        zones: &[crate::core::ui_core::geometry::RectPct],
    ) {
        tracing::info!(profile = %name, zones = zones.len(), "showing profile HUD");
        if !self.ensure_hud_window() {
            return;
        }
        self.paint_hud(name, zones);
        // SAFETY: `self.hud` is a valid window created on this thread.
        unsafe {
            let _ = KillTimer(Some(self.hud), TIMER_PROFILE_HUD);
            let _ = ShowWindow(self.hud, SW_SHOW);
            let timer_id = SetTimer(Some(self.hud), TIMER_PROFILE_HUD, HUD_HIDE_MS, None);
            if timer_id == 0 {
                // N6: without the auto-hide timer the HUD would stick
                // forever — hide it immediately instead.
                tracing::warn!("HUD SetTimer failed; hiding HUD immediately");
                let _ = ShowWindow(self.hud, SW_HIDE);
            }
        }
    }

    pub(super) fn hide_hud(&self) {
        if self.hud.is_invalid() {
            return;
        }
        // SAFETY: `self.hud` is a valid window created on this thread.
        unsafe {
            let _ = KillTimer(Some(self.hud), TIMER_PROFILE_HUD);
            let _ = ShowWindow(self.hud, SW_HIDE);
        }
    }

    /// Paint the HUD once per show (F5): dark card, profile name, and a
    /// mini zone preview scaled into the card. Same DIB/GDI pattern as the
    /// overlay; handles are local and released before returning.
    fn paint_hud(&self, name: &str, zones: &[crate::core::ui_core::geometry::RectPct]) {
        if self.hud.is_invalid() {
            return;
        }
        // SAFETY: all GDI handles below are local, checked, and released
        // exactly once before returning. The DIB bits pointer is used only
        // while the bitmap is selected into the DC.
        unsafe {
            let screen_dc = windows::Win32::Graphics::Gdi::GetDC(None);
            if screen_dc.is_invalid() {
                return;
            }
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.is_invalid() {
                let _ = windows::Win32::Graphics::Gdi::ReleaseDC(None, screen_dc);
                return;
            }
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: HUD_W,
                biHeight: -HUD_H, // top-down DIB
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
                        tracing::warn!(error = %e, "HUD CreateDIBSection failed");
                        let _ = DeleteDC(mem_dc);
                        let _ = windows::Win32::Graphics::Gdi::ReleaseDC(None, screen_dc);
                        return;
                    }
                };
            if bits.is_null() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(mem_dc);
                let _ = windows::Win32::Graphics::Gdi::ReleaseDC(None, screen_dc);
                return;
            }
            let old = SelectObject(mem_dc, bitmap.into());
            let pixels = std::slice::from_raw_parts_mut(
                bits as *mut u8,
                (HUD_W as usize) * (HUD_H as usize) * 4,
            );
            pixels.fill(0);
            let stride = HUD_W as usize;
            // Card background.
            blit_rect(
                pixels,
                stride,
                (0, 0, HUD_W as usize, HUD_H as usize),
                (24, 28, 38, 235),
            );
            // Mini zone preview.
            let preview = (10i32, 34i32, 200i32, 66i32);
            let rects = hud_preview_rects(zones, preview);
            for (idx, (x0, y0, x1, y1)) in rects.iter().enumerate() {
                let (r, g, b) = if self.tints.is_empty() {
                    (110, 168, 254)
                } else {
                    self.tints[idx % self.tints.len()]
                };
                blit_rect(
                    pixels,
                    stride,
                    (*x0 as usize, *y0 as usize, *x1 as usize, *y1 as usize),
                    (r, g, b, 210),
                );
                let edge = (r, g, b, 255u8);
                blit_rect(
                    pixels,
                    stride,
                    (*x0 as usize, *y0 as usize, *x1 as usize, (*y0 + 1) as usize),
                    edge,
                );
                blit_rect(
                    pixels,
                    stride,
                    (*x0 as usize, (*y1 - 1) as usize, *x1 as usize, *y1 as usize),
                    edge,
                );
                blit_rect(
                    pixels,
                    stride,
                    (*x0 as usize, *y0 as usize, (*x0 + 1) as usize, *y1 as usize),
                    edge,
                );
                blit_rect(
                    pixels,
                    stride,
                    ((*x1 - 1) as usize, *y0 as usize, *x1 as usize, *y1 as usize),
                    edge,
                );
            }
            // Profile name (best-effort GDI text, like the overlay labels).
            let font = GetStockObject(DEFAULT_GUI_FONT);
            if !font.is_invalid() {
                let old_font = SelectObject(mem_dc, font);
                let _ = SetBkMode(mem_dc, TRANSPARENT);
                let _ = SetTextColor(mem_dc, COLORREF(0x00FFFFFF));
                let text: Vec<u16> = truncate_label(name, 28).encode_utf16().collect();
                let _ = TextOutW(mem_dc, 10, 8, &text);
                if !old_font.is_invalid() {
                    let _ = SelectObject(mem_dc, old_font);
                }
                // GDI may leave glyph alpha at 0; make drawn pixels opaque.
                for px in pixels.as_chunks_mut::<4>().0 {
                    if px[3] == 0 && (px[0] != 0 || px[1] != 0 || px[2] != 0) {
                        px[3] = 255;
                    }
                }
            }
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let (hx, hy) = hud_window_pos(self.work, HUD_W, HUD_H);
            let pt_src = POINT::default();
            let size = SIZE {
                cx: HUD_W,
                cy: HUD_H,
            };
            let pt_dst = POINT { x: hx, y: hy };
            if let Err(e) = UpdateLayeredWindow(
                self.hud,
                None,
                Some(&pt_dst),
                Some(&size),
                Some(mem_dc),
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                UPDATE_LAYERED_WINDOW_FLAGS(ULW_ALPHA.0),
            ) {
                tracing::warn!(error = %e, "HUD UpdateLayeredWindow failed");
            }
            if !old.is_invalid() {
                let _ = SelectObject(mem_dc, old);
            }
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(mem_dc);
            let _ = windows::Win32::Graphics::Gdi::ReleaseDC(None, screen_dc);
        }
    }

    /// Cached overlay zones converted to percent rects of the work area
    /// (F5 tray HUD preview source).
    pub(super) fn cached_zones_pct(&self) -> Vec<crate::core::ui_core::geometry::RectPct> {
        self.zones
            .iter()
            .map(|z| crate::core::ui_core::geometry::RectPct {
                x: if self.work.w > 0 {
                    (z.rect.x - self.work.x) as f32 / self.work.w as f32 * 100.0
                } else {
                    0.0
                },
                y: if self.work.h > 0 {
                    (z.rect.y - self.work.y) as f32 / self.work.h as f32 * 100.0
                } else {
                    0.0
                },
                w: if self.work.w > 0 {
                    z.rect.w as f32 / self.work.w as f32 * 100.0
                } else {
                    0.0
                },
                h: if self.work.h > 0 {
                    z.rect.h as f32 / self.work.h as f32 * 100.0
                } else {
                    0.0
                },
            })
            .collect()
    }
}

/// HUD window position (F5): bottom-centre of the work area with a small
/// bottom margin. Pure so the placement is unit-testable.
pub(super) fn hud_window_pos(work: Rect, hud_w: i32, hud_h: i32) -> (i32, i32) {
    let x = work.x + ((work.w - hud_w) / 2).max(0);
    let y = work.y + (work.h - hud_h - 16).max(0);
    (x, y)
}

/// Scale percent zone rects into HUD preview pixel rects (F5). Pure so the
/// preview math is unit-testable. `preview` is (x, y, w, h) in HUD pixels.
pub(super) fn hud_preview_rects(
    zones: &[crate::core::ui_core::geometry::RectPct],
    preview: (i32, i32, i32, i32),
) -> Vec<(i32, i32, i32, i32)> {
    let (px, py, pw, ph) = preview;
    zones
        .iter()
        .map(|z| {
            let x0 = px + (z.x / 100.0 * pw as f32).round() as i32;
            let y0 = py + (z.y / 100.0 * ph as f32).round() as i32;
            let x1 = px + ((z.x + z.w) / 100.0 * pw as f32).round() as i32;
            let y1 = py + ((z.y + z.h) / 100.0 * ph as f32).round() as i32;
            (
                x0,
                y0,
                x1.max(x0 + 1).min(px + pw),
                y1.max(y0 + 1).min(py + ph),
            )
        })
        .collect()
}
