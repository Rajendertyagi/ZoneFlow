//! Persisted editor panel widths (Task F8).
//!
//! GUI-owned layout state, persisted in a sidecar `panels.json` next to
//! `appearance.json` (same pattern as `theme::save_preference`): the
//! worker owns `ScreenLayout.json` and its draft/save semantics, so
//! panel widths must not ride `SettingsApply` (that would create undo
//! points / dirty state on every divider drag) and the GUI must not
//! write the worker's config file directly (concurrent-write race).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::gui::metrics::{
    CENTRE_MIN_W, INSPECTOR_MAX_W, INSPECTOR_MIN_W, SIDEBAR_MAX_W, SIDEBAR_MIN_W,
};

/// User-dragged sidebar/inspector widths (`None` = never dragged, use
/// the metrics defaults).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PanelWidths {
    #[serde(default)]
    pub sidebar_w: Option<f32>,
    #[serde(default)]
    pub inspector_w: Option<f32>,
}

fn panels_path() -> PathBuf {
    let mut p = crate::config::config_path();
    p.pop();
    p.push("panels.json");
    p
}

impl PanelWidths {
    /// Load the sidecar; missing/corrupt → defaults (corrupt files are
    /// preserved as `.bad`, mirroring `load_preference`).
    pub fn load() -> Self {
        Self::load_from(&panels_path())
    }

    pub fn load_from(path: &std::path::Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<PanelWidths>(&text) {
                Ok(prefs) => prefs,
                Err(e) => {
                    tracing::warn!(error = %e, "panels.json corrupt; preserving as .bad and using defaults");
                    let bad = path.with_extension("json.bad");
                    let _ = std::fs::rename(path, &bad);
                    PanelWidths::default()
                }
            },
            Err(_) => PanelWidths::default(),
        }
    }

    /// Persist atomically (tmp + rename); failures are logged only —
    /// panel widths are cosmetic and must never break the app.
    pub fn save_to(path: &std::path::Path, prefs: &PanelWidths) {
        let tmp = path.with_extension("json.tmp");
        let text = match serde_json::to_string_pretty(prefs) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(error = %e, "failed to serialize panel widths");
                return;
            }
        };
        if let Err(e) = std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, path)) {
            tracing::warn!(error = %e, "failed to save panel widths");
        }
    }

    /// Persist corrected widths (see `widths_from_sizes`) to the
    /// sidecar. Disk format unchanged: `{sidebar_w, inspector_w}`.
    pub fn save_widths(prefs: &PanelWidths) {
        Self::save_to(&panels_path(), prefs);
    }
}

/// Derive corrected panel widths from a drag-end
/// `ResizableState::sizes()` snapshot (Task F9): the sidebar (index 0)
/// always updates; the inspector (index 2) updates only when it was
/// effectively visible — when hidden, `sizes[2]` holds the stretched
/// centre width and must not be persisted as the inspector width.
/// Short/zero sizes keep the previous values.
pub fn widths_from_sizes(
    sizes: &[f32],
    inspector_visible: bool,
    prev: &PanelWidths,
) -> PanelWidths {
    let mut out = prev.clone();
    if let Some(w) = sizes.first() {
        if *w > 0.0 {
            out.sidebar_w = Some(*w);
        }
    }
    if inspector_visible {
        if let Some(w) = sizes.get(2) {
            if *w > 0.0 {
                out.inspector_w = Some(*w);
            }
        }
    }
    out
}

/// Clamp restored panel widths into their size ranges and guarantee
/// the centre canvas keeps at least `CENTRE_MIN_W` at the current
/// window width (Task F8). The inspector shrinks first (down to its
/// minimum), then the sidebar; panel minima always win over the
/// centre floor on extremely narrow windows.
pub fn clamp_panel_widths(
    sidebar: f32,
    inspector: f32,
    window_w: f32,
    inspector_visible: bool,
) -> (f32, f32) {
    let mut sidebar = sidebar.clamp(SIDEBAR_MIN_W, SIDEBAR_MAX_W);
    let mut inspector = inspector.clamp(INSPECTOR_MIN_W, INSPECTOR_MAX_W);
    let available = (window_w - CENTRE_MIN_W).max(0.0);
    if inspector_visible {
        let excess = sidebar + inspector - available;
        if excess > 0.0 {
            let shrink = excess.min(inspector - INSPECTOR_MIN_W);
            inspector -= shrink;
            sidebar -= (excess - shrink).min(sidebar - SIDEBAR_MIN_W);
        }
    } else {
        sidebar = sidebar.min(available.max(SIDEBAR_MIN_W));
    }
    (sidebar, inspector)
}

#[cfg(test)]
mod tests {
    use super::{clamp_panel_widths, widths_from_sizes, PanelWidths};
    use crate::gui::metrics::{INSPECTOR_W, SIDEBAR_W};

    #[test]
    fn panel_widths_round_trip() {
        let dir = std::env::temp_dir().join(format!("zoneflow-panels-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("panels.json");
        let prefs = PanelWidths {
            sidebar_w: Some(300.0),
            inspector_w: Some(360.0),
        };
        PanelWidths::save_to(&path, &prefs);
        assert_eq!(PanelWidths::load_from(&path), prefs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn widths_from_sizes_visible_updates_both() {
        let prev = PanelWidths {
            sidebar_w: Some(260.0),
            inspector_w: Some(320.0),
        };
        let out = widths_from_sizes(&[300.0, 500.0, 360.0], true, &prev);
        assert_eq!(out.sidebar_w, Some(300.0));
        assert_eq!(out.inspector_w, Some(360.0));
    }

    #[test]
    fn widths_from_sizes_hidden_preserves_inspector() {
        let prev = PanelWidths {
            sidebar_w: Some(260.0),
            inspector_w: Some(320.0),
        };
        // Hidden: sizes[2] is the stretched centre width — ignored.
        let out = widths_from_sizes(&[300.0, 660.0, 660.0], false, &prev);
        assert_eq!(out.sidebar_w, Some(300.0));
        assert_eq!(out.inspector_w, Some(320.0));
    }

    #[test]
    fn widths_from_sizes_short_vec_keeps_prev() {
        let prev = PanelWidths {
            sidebar_w: Some(260.0),
            inspector_w: Some(320.0),
        };
        assert_eq!(widths_from_sizes(&[], true, &prev), prev);
        assert_eq!(widths_from_sizes(&[0.0], true, &prev), prev);
        let out = widths_from_sizes(&[280.0], true, &prev);
        assert_eq!(out.sidebar_w, Some(280.0));
        assert_eq!(out.inspector_w, Some(320.0));
    }

    #[test]
    fn clamp_keeps_centre_viable_at_minimum_window() {
        // Restored 400px sidebar + default inspector on a 960 window:
        // centre must keep >= 380px (inspector shrinks to its minimum
        // first, then the sidebar).
        let (sidebar, inspector) = clamp_panel_widths(400.0, INSPECTOR_W, 960.0, true);
        assert_eq!((sidebar, inspector), (320.0, 260.0));
        assert!(960.0 - sidebar - inspector >= 380.0);
    }

    #[test]
    fn clamp_is_identity_at_wide_window() {
        assert_eq!(
            clamp_panel_widths(SIDEBAR_W, INSPECTOR_W, 1280.0, true),
            (SIDEBAR_W, INSPECTOR_W)
        );
        // Out-of-range values clamp into the panel ranges first.
        assert_eq!(
            clamp_panel_widths(500.0, 600.0, 1280.0, true),
            (420.0, 480.0)
        );
    }

    #[test]
    fn clamp_hidden_inspector_only_bounds_sidebar() {
        let (sidebar, inspector) = clamp_panel_widths(400.0, INSPECTOR_W, 960.0, false);
        assert_eq!(sidebar, 400.0);
        assert_eq!(inspector, INSPECTOR_W);
    }
}
