//! Multi-monitor non-overwriting relative dock occupancy tracking and
//! bidirectional `ScreenEdge` ↔ `Relative` pre-dispatch conflict validation.

use super::transaction::{GroupParticipantSpec, GroupTxPlanError};
use crate::core::dock::{rects_overlap, DockSlotPlacement, OccupiedRegion};
use crate::core::engine_core::Rect;
use std::collections::{BTreeMap, HashSet};

/// Non-overwriting multi-monitor occupancy record for one relative dock participant.
///
/// Preserves prior `committed_rect` while a new move is in-flight (`inflight_target_rect`)
/// and preserves `quarantined_rect` across failed/rolled-back transactions until the
/// quarantined window reconciles or disappears.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelativeOccupancyEntry {
    pub owner_id: String,
    pub allow_overlap: bool,
    pub on_primary_monitor: bool,
    pub committed_rect: Option<Rect>,
    pub inflight_target_rect: Option<Rect>,
    pub quarantined_rect: Option<Rect>,
}

impl RelativeOccupancyEntry {
    /// Construct a committed occupancy entry (helper for tests & verified commits).
    pub fn committed(
        owner_id: impl Into<String>,
        rect: Rect,
        allow_overlap: bool,
        on_primary_monitor: bool,
    ) -> Self {
        Self {
            owner_id: owner_id.into(),
            allow_overlap,
            on_primary_monitor,
            committed_rect: Some(rect),
            inflight_target_rect: None,
            quarantined_rect: None,
        }
    }

    /// Iterate all currently occupied rectangles for this entry (committed, in-flight, quarantined).
    pub fn active_rects(&self) -> Vec<Rect> {
        let mut out = Vec::with_capacity(3);
        if let Some(r) = self.committed_rect {
            out.push(r);
        }
        if let Some(r) = self.inflight_target_rect {
            if !out.contains(&r) {
                out.push(r);
            }
        }
        if let Some(r) = self.quarantined_rect {
            if !out.contains(&r) {
                out.push(r);
            }
        }
        out
    }

    /// True when no committed, in-flight, or quarantined rectangle remains protected.
    pub fn is_empty(&self) -> bool {
        self.committed_rect.is_none()
            && self.inflight_target_rect.is_none()
            && self.quarantined_rect.is_none()
    }
}

/// Flatten all active relative dock occupancy entries across ALL monitors into
/// [`OccupiedRegion`] records for pre-dispatch relative group validation.
pub fn all_relative_occupied_regions(
    relative_occupancy: &BTreeMap<String, RelativeOccupancyEntry>,
) -> Vec<OccupiedRegion> {
    let mut regions = Vec::new();
    for entry in relative_occupancy.values() {
        for rect in entry.active_rects() {
            regions.push(OccupiedRegion {
                owner_id: entry.owner_id.clone(),
                rect,
                allow_overlap: entry.allow_overlap,
            });
        }
    }
    regions
}

/// Validate every relative group participant's `target_rect` against Stage 1 `ScreenEdge`
/// reservations/exclusions (on primary monitor) and all other relative groups' occupied rects
/// across ALL monitors.
pub fn validate_relative_against_shared_occupancy(
    participants: &[GroupParticipantSpec],
    screen_edge_occupied: &[OccupiedRegion],
    other_relative_occupied: &[OccupiedRegion],
) -> Result<(), GroupTxPlanError> {
    let participant_ids: HashSet<&str> = participants.iter().map(|p| p.id.as_str()).collect();

    for p in participants {
        if p.on_primary_monitor {
            for occ in screen_edge_occupied {
                if participant_ids.contains(occ.owner_id.as_str()) {
                    continue;
                }
                if rects_overlap(p.target_rect, occ.rect) {
                    return Err(GroupTxPlanError::OccupancyConflict {
                        participant_id: p.id.clone(),
                        blocker_id: occ.owner_id.clone(),
                    });
                }
            }
        }
        for occ in other_relative_occupied {
            if participant_ids.contains(occ.owner_id.as_str()) {
                continue;
            }
            let permitted = p.role.allows_overlap() && occ.allow_overlap;
            if !permitted && rects_overlap(p.target_rect, occ.rect) {
                return Err(GroupTxPlanError::OccupancyConflict {
                    participant_id: p.id.clone(),
                    blocker_id: occ.owner_id.clone(),
                });
            }
        }
    }

    Ok(())
}

/// Check whether any candidate Stage 1 `ScreenEdge` placement overlaps committed, in-flight,
/// or quarantined primary-monitor relative dock occupancy (bidirectional pre-dispatch gate).
pub fn find_screen_edge_conflict_with_relative(
    placements: &[DockSlotPlacement],
    relative_occupancy: &BTreeMap<String, RelativeOccupancyEntry>,
) -> Option<(Rect, Rect)> {
    for p in placements {
        for (rel_owner, entry) in relative_occupancy {
            if !entry.on_primary_monitor || p.slot_id == *rel_owner {
                continue;
            }
            for occ_rect in entry.active_rects() {
                if rects_overlap(p.rect, occ_rect) {
                    return Some((p.rect, occ_rect));
                }
            }
        }
    }
    None
}
