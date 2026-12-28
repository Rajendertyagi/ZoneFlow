//! Canvas selection reconciliation — a port of
//! `frontend/src/lib/state/selection.ts`.
//!
//! The canvas owns the selection locally; the backend's `selected_zone` is
//! only a fallback consulted after undo/redo. There is no command to set
//! the backend selection directly.

use crate::core::ui_core::geometry::ZoneRect;

/// Reconcile the local selection against a fresh snapshot after undo/redo:
/// keep a still-valid local id, otherwise fall back to the backend's
/// recorded selection if it names a real zone, otherwise clear.
pub fn reconcile_selection(
    zones: &[ZoneRect],
    backend_selected: i32,
    current: Option<i32>,
) -> Option<i32> {
    if let Some(id) = current {
        if zones.iter().any(|z| z.id == id) {
            return Some(id);
        }
    }
    if backend_selected >= 0 && zones.iter().any(|z| z.id == backend_selected) {
        Some(backend_selected)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::ui_core::geometry::ZoneRect;

    fn zones(ids: &[i32]) -> Vec<ZoneRect> {
        ids.iter()
            .map(|&id| ZoneRect::new(id, 0.0, 0.0, 10.0, 10.0, 0))
            .collect()
    }

    #[test]
    fn keeps_valid_local_selection() {
        assert_eq!(reconcile_selection(&zones(&[1, 2, 3]), 2, Some(3)), Some(3));
    }

    #[test]
    fn stale_local_falls_back_to_backend() {
        assert_eq!(reconcile_selection(&zones(&[1, 2, 3]), 2, Some(9)), Some(2));
    }

    #[test]
    fn no_local_uses_backend() {
        assert_eq!(reconcile_selection(&zones(&[1, 2, 3]), 1, None), Some(1));
    }

    #[test]
    fn invalid_backend_clears() {
        assert_eq!(reconcile_selection(&zones(&[1, 2, 3]), -1, None), None);
        assert_eq!(reconcile_selection(&zones(&[1, 2, 3]), 99, Some(9)), None);
        assert_eq!(reconcile_selection(&[], 1, Some(1)), None);
    }
}
