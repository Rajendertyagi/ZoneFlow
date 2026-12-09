//! Persisted editor window bounds (Task F9).
//!
//! GUI-owned layout state in a sidecar `window.json` next to
//! `appearance.json`/`panels.json` (same pattern: atomic tmp+rename,
//! warn-only failures, corrupt→`.bad`). Restored at window open and
//! clamped into a current display's work area so a window saved on a
//! since-disconnected monitor cannot open off-screen.

use std::path::PathBuf;

use gpui_kit::{point, px, size, Bounds, Pixels, WindowBounds};
use serde::{Deserialize, Serialize};

/// Saved window placement (logical px).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowPrefs {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Restore maximized (inner bounds are the restore size).
    #[serde(default)]
    pub maximized: bool,
}

pub fn window_prefs_path() -> PathBuf {
    let mut p = crate::config::config_path();
    p.pop();
    p.push("window.json");
    p
}

impl WindowPrefs {
    pub fn from_window_bounds(bounds: &WindowBounds) -> Self {
        let inner = bounds.get_bounds();
        Self {
            x: f32::from(inner.origin.x),
            y: f32::from(inner.origin.y),
            w: f32::from(inner.size.width),
            h: f32::from(inner.size.height),
            // Fullscreen restores as windowed with its restore bounds.
            maximized: matches!(bounds, WindowBounds::Maximized(_)),
        }
    }

    pub fn to_window_bounds(&self) -> WindowBounds {
        let bounds = Bounds::new(point(px(self.x), px(self.y)), size(px(self.w), px(self.h)));
        if self.maximized {
            WindowBounds::Maximized(bounds)
        } else {
            WindowBounds::Windowed(bounds)
        }
    }

    /// Load the sidecar; missing/corrupt → `None` (corrupt files are
    /// preserved as `.bad`, mirroring `load_preference`).
    pub fn load() -> Option<Self> {
        Self::load_from(&window_prefs_path())
    }

    pub fn load_from(path: &std::path::Path) -> Option<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<WindowPrefs>(&text) {
                Ok(prefs) => Some(prefs),
                Err(e) => {
                    tracing::warn!(error = %e, "window.json corrupt; preserving as .bad and ignoring");
                    let bad = path.with_extension("json.bad");
                    let _ = std::fs::rename(path, &bad);
                    None
                }
            },
            Err(_) => None,
        }
    }

    /// Persist atomically (tmp + rename); failures are logged only.
    pub fn save_to(path: &std::path::Path, prefs: &WindowPrefs) {
        let tmp = path.with_extension("json.tmp");
        let text = match serde_json::to_string_pretty(prefs) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(error = %e, "failed to serialize window bounds");
                return;
            }
        };
        if let Err(e) = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, path)) {
            tracing::warn!(error = %e, "failed to save window bounds");
        }
    }
}

/// Windows reports a minimized window at a physical (-32000, -32000).
/// GPUI coordinates here are logical pixels (physical / scale), so the
/// same sentinel arrives between -32000 (100% DPI) and -8000 (400% DPI);
/// -10000 is the conservative logical threshold (Task P3). Rejecting a
/// legitimate placement only skips persistence - the old file stays.
const MINIMIZED_SENTINEL_COORD: f32 = -10000.0;

/// Pure guard for persistence (Task P3): `Some(prefs)` only when
/// `bounds` is a real, restorable placement; `None` for minimized /
/// degenerate bounds, in which case the caller must not write at all
/// (the existing `window.json` stays untouched).
///
/// Rejects non-finite coordinates/sizes, the Windows minimized
/// sentinel (`x` or `y <= -10000` logical), and sizes below the app's real
/// minimum window size (`WINDOW_MIN_W`/`WINDOW_MIN_H`, the same
/// constants `open_editor_window` passes as `window_min_size`) —
/// which also covers zero/negative sizes.
///
/// Maximized/Fullscreen: the pinned gpui-pre Windows backend returns
/// `Maximized(rcNormalPosition)` / `Fullscreen(restore_bounds)`, so
/// the inner bounds are the *restore* size, not the current
/// maximized/fullscreen rect. Validating the inner bounds and
/// delegating to `from_window_bounds` therefore preserves the
/// maximized flag without corrupting the saved windowed size; a
/// degenerate inner rect is rejected whole rather than persisted
/// with the flag.
pub fn persistable_prefs(bounds: &WindowBounds) -> Option<WindowPrefs> {
    let inner = bounds.get_bounds();
    let (x, y, w, h) = (
        f32::from(inner.origin.x),
        f32::from(inner.origin.y),
        f32::from(inner.size.width),
        f32::from(inner.size.height),
    );
    if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() {
        return None;
    }
    if x <= MINIMIZED_SENTINEL_COORD || y <= MINIMIZED_SENTINEL_COORD {
        return None;
    }
    if w < crate::gui::metrics::WINDOW_MIN_W || h < crate::gui::metrics::WINDOW_MIN_H {
        return None;
    }
    Some(WindowPrefs::from_window_bounds(bounds))
}

/// Persist the current window bounds to the sidecar. Degenerate /
/// minimized bounds are dropped (existing file untouched) instead of
/// overwriting the last good placement.
pub fn persist_window_bounds(bounds: &WindowBounds) {
    persist_window_bounds_to(&window_prefs_path(), bounds);
}

fn persist_window_bounds_to(path: &std::path::Path, bounds: &WindowBounds) {
    match persistable_prefs(bounds) {
        Some(prefs) => WindowPrefs::save_to(path, &prefs),
        None => {
            tracing::warn!(
                bounds = ?bounds,
                "not persisting degenerate/minimized window bounds; keeping existing window.json"
            );
        }
    }
}

fn overlap_area(a: Bounds<Pixels>, b: Bounds<Pixels>) -> f32 {
    let w = (f32::from(a.origin.x + a.size.width).min(f32::from(b.origin.x + b.size.width))
        - f32::from(a.origin.x).max(f32::from(b.origin.x)))
    .max(0.0);
    let h = (f32::from(a.origin.y + a.size.height).min(f32::from(b.origin.y + b.size.height))
        - f32::from(a.origin.y).max(f32::from(b.origin.y)))
    .max(0.0);
    w * h
}

/// Shift bounds fully inside a work area (size unchanged unless the
/// window is larger than the area, in which case it pins to the
/// area origin and the OS/min-size handling takes over).
fn shift_into(bounds: Bounds<Pixels>, area: Bounds<Pixels>) -> Bounds<Pixels> {
    let (x, y, w, h) = (
        f32::from(bounds.origin.x),
        f32::from(bounds.origin.y),
        f32::from(bounds.size.width),
        f32::from(bounds.size.height),
    );
    let (ax, ay, aw, ah) = (
        f32::from(area.origin.x),
        f32::from(area.origin.y),
        f32::from(area.size.width),
        f32::from(area.size.height),
    );
    let nx = if w <= aw {
        x.clamp(ax, ax + aw - w)
    } else {
        ax
    };
    let ny = if h <= ah {
        y.clamp(ay, ay + ah - h)
    } else {
        ay
    };
    Bounds::new(point(px(nx), px(ny)), size(px(w), px(h)))
}

/// Clamp restored bounds into a current display work area.
/// `None` means no saved placement intersects any work area — the
/// caller falls back to its default (centred) placement. Empty
/// `work_areas` (headless) passes the saved bounds through.
pub fn clamp_window_bounds(
    saved: WindowBounds,
    work_areas: &[Bounds<Pixels>],
) -> Option<WindowBounds> {
    if work_areas.is_empty() {
        return Some(saved);
    }
    match saved {
        WindowBounds::Fullscreen(_) => Some(saved),
        WindowBounds::Maximized(bounds) => {
            if work_areas.iter().any(|a| overlap_area(bounds, *a) > 0.0) {
                Some(saved)
            } else {
                Some(WindowBounds::Maximized(shift_into(bounds, work_areas[0])))
            }
        }
        WindowBounds::Windowed(bounds) => {
            let best = work_areas.iter().max_by(|a, b| {
                overlap_area(bounds, **a)
                    .partial_cmp(&overlap_area(bounds, **b))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })?;
            if overlap_area(bounds, *best) > 0.0 {
                Some(WindowBounds::Windowed(shift_into(bounds, *best)))
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{clamp_window_bounds, persist_window_bounds_to, persistable_prefs, WindowPrefs};
    use gpui_kit::{point, px, size, Bounds, WindowBounds};

    fn bounds(x: f32, y: f32, w: f32, h: f32) -> Bounds<gpui_kit::Pixels> {
        Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
    }

    #[test]
    fn window_prefs_round_trip() {
        let dir = std::env::temp_dir().join(format!("zoneflow-window-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("window.json");
        let prefs = WindowPrefs {
            x: 100.0,
            y: 50.0,
            w: 1280.0,
            h: 800.0,
            maximized: false,
        };
        WindowPrefs::save_to(&path, &prefs);
        assert_eq!(WindowPrefs::load_from(&path), Some(prefs.clone()));
        assert_eq!(
            prefs.to_window_bounds(),
            WindowBounds::Windowed(bounds(100.0, 50.0, 1280.0, 800.0))
        );
        let maxed = WindowPrefs {
            maximized: true,
            ..prefs
        };
        assert!(matches!(
            maxed.to_window_bounds(),
            WindowBounds::Maximized(_)
        ));
        assert_eq!(
            WindowPrefs::from_window_bounds(&maxed.to_window_bounds()),
            maxed
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persistable_prefs_accepts_valid_windowed_and_min_size() {
        let valid = WindowBounds::Windowed(bounds(100.0, 50.0, 1280.0, 800.0));
        assert_eq!(
            persistable_prefs(&valid),
            Some(WindowPrefs {
                x: 100.0,
                y: 50.0,
                w: 1280.0,
                h: 800.0,
                maximized: false,
            })
        );
        // Exactly at the app minimum is a real window size.
        let at_min = WindowBounds::Windowed(bounds(
            0.0,
            0.0,
            crate::gui::metrics::WINDOW_MIN_W,
            crate::gui::metrics::WINDOW_MIN_H,
        ));
        assert!(persistable_prefs(&at_min).is_some());
    }

    #[test]
    fn persistable_prefs_preserves_maximized_and_fullscreen_restore_bounds() {
        // Pinned gpui-pre: inner bounds of Maximized/Fullscreen are the
        // restore size, so the flag persists without corrupting it.
        let maximized = WindowBounds::Maximized(bounds(100.0, 50.0, 1280.0, 800.0));
        assert_eq!(
            persistable_prefs(&maximized),
            Some(WindowPrefs {
                x: 100.0,
                y: 50.0,
                w: 1280.0,
                h: 800.0,
                maximized: true,
            })
        );
        // Fullscreen restores as windowed (existing from_window_bounds).
        let fullscreen = WindowBounds::Fullscreen(bounds(100.0, 50.0, 1280.0, 800.0));
        assert_eq!(
            persistable_prefs(&fullscreen),
            Some(WindowPrefs {
                x: 100.0,
                y: 50.0,
                w: 1280.0,
                h: 800.0,
                maximized: false,
            })
        );
    }

    #[test]
    fn persistable_prefs_rejects_minimized_sentinel() {
        for b in [
            WindowBounds::Windowed(bounds(-32000.0, -32000.0, 1280.0, 800.0)),
            WindowBounds::Windowed(bounds(-32000.0, 50.0, 1280.0, 800.0)),
            WindowBounds::Windowed(bounds(100.0, -32000.0, 1280.0, 800.0)),
            WindowBounds::Windowed(bounds(-30000.0, 50.0, 1280.0, 800.0)),
            WindowBounds::Maximized(bounds(-32000.0, -32000.0, 1280.0, 800.0)),
            WindowBounds::Fullscreen(bounds(-32000.0, -32000.0, 1280.0, 800.0)),
        ] {
            assert_eq!(persistable_prefs(&b), None, "must reject {b:?}");
        }
    }

    #[test]
    fn persistable_prefs_rejects_degenerate_and_below_min_sizes() {
        for b in [
            WindowBounds::Windowed(bounds(100.0, 50.0, 0.0, 0.0)),
            WindowBounds::Windowed(bounds(100.0, 50.0, -1280.0, 800.0)),
            WindowBounds::Windowed(bounds(100.0, 50.0, 1280.0, -800.0)),
            WindowBounds::Windowed(bounds(
                100.0,
                50.0,
                crate::gui::metrics::WINDOW_MIN_W - 1.0,
                800.0,
            )),
            WindowBounds::Windowed(bounds(
                100.0,
                50.0,
                1280.0,
                crate::gui::metrics::WINDOW_MIN_H - 1.0,
            )),
            WindowBounds::Maximized(bounds(100.0, 50.0, 0.0, 0.0)),
        ] {
            assert_eq!(persistable_prefs(&b), None, "must reject {b:?}");
        }
    }

    #[test]
    fn persistable_prefs_rejects_non_finite() {
        for b in [
            WindowBounds::Windowed(bounds(f32::NAN, 50.0, 1280.0, 800.0)),
            WindowBounds::Windowed(bounds(100.0, f32::NAN, 1280.0, 800.0)),
            WindowBounds::Windowed(bounds(100.0, 50.0, f32::NAN, 800.0)),
            WindowBounds::Windowed(bounds(100.0, 50.0, 1280.0, f32::NAN)),
            WindowBounds::Windowed(bounds(f32::INFINITY, 50.0, 1280.0, 800.0)),
            WindowBounds::Windowed(bounds(100.0, f32::NEG_INFINITY, 1280.0, 800.0)),
            WindowBounds::Windowed(bounds(100.0, 50.0, f32::INFINITY, 800.0)),
            WindowBounds::Windowed(bounds(100.0, 50.0, 1280.0, f32::INFINITY)),
        ] {
            assert_eq!(persistable_prefs(&b), None, "must reject {b:?}");
        }
    }

    #[test]
    fn persist_window_bounds_to_keeps_existing_file_on_degenerate_bounds() {
        let dir = std::env::temp_dir().join(format!(
            "zoneflow-window-persist-guard-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("window.json");
        let _ = std::fs::remove_file(&path);

        // Degenerate bounds with no existing file must not create one.
        persist_window_bounds_to(
            &path,
            &WindowBounds::Windowed(bounds(-32000.0, -32000.0, 0.0, 0.0)),
        );
        assert!(
            !path.exists(),
            "degenerate bounds must not create window.json"
        );

        // Seed a good file, then degenerate persists must leave it
        // byte-for-byte unchanged.
        let seeded = WindowPrefs {
            x: 100.0,
            y: 50.0,
            w: 1280.0,
            h: 800.0,
            maximized: false,
        };
        WindowPrefs::save_to(&path, &seeded);
        let before = std::fs::read(&path).expect("seeded window.json");
        for b in [
            WindowBounds::Windowed(bounds(-32000.0, -32000.0, 1280.0, 800.0)),
            WindowBounds::Windowed(bounds(100.0, 50.0, 0.0, 0.0)),
            WindowBounds::Windowed(bounds(f32::NAN, 50.0, 1280.0, 800.0)),
            WindowBounds::Maximized(bounds(-32000.0, -32000.0, 0.0, 0.0)),
        ] {
            persist_window_bounds_to(&path, &b);
            assert_eq!(
                std::fs::read(&path).expect("window.json after degenerate persist"),
                before,
                "degenerate bounds {b:?} must leave window.json unchanged"
            );
        }
        assert_eq!(WindowPrefs::load_from(&path), Some(seeded));

        // Valid bounds do write (same JSON shape via save_to).
        persist_window_bounds_to(
            &path,
            &WindowBounds::Windowed(bounds(200.0, 100.0, 1280.0, 800.0)),
        );
        assert_eq!(
            WindowPrefs::load_from(&path),
            Some(WindowPrefs {
                x: 200.0,
                y: 100.0,
                w: 1280.0,
                h: 800.0,
                maximized: false,
            })
        );
        // Valid maximized bounds persist the flag with the restore size.
        persist_window_bounds_to(
            &path,
            &WindowBounds::Maximized(bounds(200.0, 100.0, 1280.0, 800.0)),
        );
        assert_eq!(
            WindowPrefs::load_from(&path),
            Some(WindowPrefs {
                x: 200.0,
                y: 100.0,
                w: 1280.0,
                h: 800.0,
                maximized: true,
            })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clamp_offscreen_falls_back() {
        let areas = [bounds(0.0, 0.0, 1920.0, 1040.0)];
        let saved = WindowBounds::Windowed(bounds(5000.0, 5000.0, 800.0, 600.0));
        assert_eq!(clamp_window_bounds(saved, &areas), None);
    }

    #[test]
    fn clamp_partial_shifts_inside() {
        let areas = [bounds(0.0, 0.0, 1920.0, 1040.0)];
        // Hanging off the right/bottom edges → shifted fully inside.
        let saved = WindowBounds::Windowed(bounds(1800.0, 900.0, 800.0, 600.0));
        assert_eq!(
            clamp_window_bounds(saved, &areas),
            Some(WindowBounds::Windowed(bounds(1120.0, 440.0, 800.0, 600.0)))
        );
        // Fully inside → unchanged.
        let inside = WindowBounds::Windowed(bounds(100.0, 100.0, 800.0, 600.0));
        assert_eq!(clamp_window_bounds(inside, &areas), Some(inside));
    }

    #[test]
    fn clamp_maximized_passthrough_and_empty_areas() {
        let areas = [bounds(0.0, 0.0, 1920.0, 1040.0)];
        let saved = WindowBounds::Maximized(bounds(100.0, 100.0, 1280.0, 800.0));
        assert_eq!(clamp_window_bounds(saved, &areas), Some(saved));
        // No work-area knowledge (headless) → passthrough.
        let offscreen = WindowBounds::Windowed(bounds(5000.0, 5000.0, 800.0, 600.0));
        assert_eq!(clamp_window_bounds(offscreen, &[]), Some(offscreen));
    }
}
