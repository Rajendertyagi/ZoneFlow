//! Bounded dependency-ordered group transaction barrier (`ActiveGroupTransaction`),
//! epoch/topology-generation enforcement, atomic Apply promotion, and safe
//! compensating rollback with quarantined occupancy preservation.

use super::occupancy::{validate_relative_against_shared_occupancy, RelativeOccupancyEntry};
use crate::api::dock::{DockRuntime, RelativeBinding};
use crate::core::dock::{
    rect_within_tolerance, rects_overlap, DockOwnerKey, DockOwnershipRegistry, MoveKind,
    OccupiedRegion, PendingMove,
};
use crate::core::engine_core::Rect;
use crate::platform::win32::{IdentityVerification, OriginalWindowState, WindowIdentity};
use std::collections::{HashMap, HashSet};
use std::time::Instant;

/// Composite key binding a group transaction to its exact topology, layout, and Apply epochs.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GroupTxKey {
    pub group_id: String,
    pub topology_gen: u64,
    pub layout_generation: u64,
    pub apply_epoch: u64,
}

/// Role of one participant in a relative / MakeRoom group transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupParticipantRole {
    Companion {
        slot_id: String,
        allow_overlap: bool,
    },
    MakeRoomTarget {
        anchor_id: String,
    },
}

impl GroupParticipantRole {
    pub fn owner_key(&self) -> DockOwnerKey {
        match self {
            Self::Companion { slot_id, .. } => DockOwnerKey::Slot(slot_id.clone()),
            Self::MakeRoomTarget { anchor_id } => DockOwnerKey::AnchorGroup(anchor_id.clone()),
        }
    }

    pub fn is_target(&self) -> bool {
        matches!(self, Self::MakeRoomTarget { .. })
    }

    pub fn allows_overlap(&self) -> bool {
        match self {
            Self::Companion { allow_overlap, .. } => *allow_overlap,
            Self::MakeRoomTarget { .. } => false,
        }
    }
}

/// Captured pre-transaction window state (zoomed / iconic / topmost) restored verbatim on rollback.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreTxWindowState {
    pub is_zoomed: bool,
    pub is_iconic: bool,
    pub is_topmost: bool,
}

/// Pre-flight participant specification for an [`ActiveGroupTransaction`].
#[derive(Clone, Debug, PartialEq)]
pub struct GroupParticipantSpec {
    pub id: String,
    pub role: GroupParticipantRole,
    pub hwnd: isize,
    pub identity: WindowIdentity,
    pub identity_epoch: u64,
    pub pre_tx_rect: Rect,
    pub pre_tx_state: PreTxWindowState,
    pub original_state: Option<OriginalWindowState>,
    pub pre_tx_accepted_envelope: Option<Rect>,
    pub target_rect: Rect,
    pub expected_topmost: Option<bool>,
    pub cross_monitor: bool,
    pub on_primary_monitor: bool,
}

/// Ledger entry for any participant whose move was dispatched or settled in any wave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MutatedParticipant {
    pub id: String,
    pub role: GroupParticipantRole,
    pub hwnd: isize,
    pub identity: WindowIdentity,
    pub identity_epoch: u64,
    pub pre_tx_rect: Rect,
    pub pre_tx_state: PreTxWindowState,
    pub pre_tx_accepted_envelope: Option<Rect>,
    pub expected_topmost: Option<bool>,
    pub cross_monitor: bool,
    pub on_primary_monitor: bool,
}

/// Phase of an [`ActiveGroupTransaction`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupTxPhase {
    DispatchingWave {
        wave_index: usize,
    },
    /// A failure occurred while sibling moves in the same wave are still in-flight;
    /// wait for all remaining sibling moves to settle/fail before dispatching any rollback.
    DrainingForRollback,
    RollingBack {
        rollback_wave_index: usize,
    },
    Committed,
    RolledBack,
    Failed,
}

/// Pre-flight rejection error for an [`ActiveGroupTransaction`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupTxPlanError {
    DispatchPaused,
    EmptyGroup,
    StaleGeneration,
    IdentityVerificationFailed {
        participant_id: String,
    },
    CycleConflict {
        involved_ids: Vec<String>,
    },
    OccupancyConflict {
        participant_id: String,
        blocker_id: String,
    },
    ClaimConflict {
        detail: String,
    },
}

/// Result of planning dependency-ordered rollback waves.
///
/// Any participant involved in an externally-induced rollback cycle is placed in
/// `cycle_blocked` rather than blindly dispatched into an obstructed rectangle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RollbackWavePlan {
    pub waves: Vec<Vec<usize>>,
    pub cycle_blocked: Vec<usize>,
}

/// Outcome of advancing an [`ActiveGroupTransaction`] after a participant settles or fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupTxStepOutcome {
    /// Ignored because key/tx_id is stale or transaction is not active.
    StaleOrInactive,
    /// Waiting for other participants in the current wave.
    InProgress { remaining_in_wave: usize },
    /// Current wave drained cleanly; next wave moves were enqueued.
    DispatchedNextWave {
        wave_index: usize,
        moves: Vec<PendingMove>,
    },
    /// All waves settled cleanly under current topology/Apply generations; ownership,
    /// occupancy, and pending Apply slots/anchors were atomically promoted.
    Committed { key: GroupTxKey },
    /// Topology generation or Apply epoch advanced while this transaction was in-flight;
    /// aborted cleanly without promoting pending config or overwriting committed occupancy.
    AbortedStaleGeneration { key: GroupTxKey },
    /// Partial failure occurred while sibling moves in the current wave are still
    /// in-flight; waiting for them to settle/fail before building and dispatching rollback.
    DrainingForRollback { remaining_in_wave: usize },
    /// Partial failure in a wave triggered dependency-ordered compensating rollback.
    RollbackDispatched {
        rollback_wave_index: usize,
        cycle_blocked_count: usize,
        moves: Vec<PendingMove>,
    },
    /// Compensating rollback completed across all safely restorable mutated participants.
    RolledBack {
        key: GroupTxKey,
        failed_participant_id: String,
    },
}

/// Returns true if overlap between two distinct participants `a` and `b` is explicitly permitted:
/// - `allow_overlap: true` on both companions, OR
/// - `allow_overlap: true` on a companion paired with a `MakeRoomTarget` anchor.
pub fn pair_overlap_permitted(a: &GroupParticipantRole, b: &GroupParticipantRole) -> bool {
    matches!(
        (a, b),
        (
            GroupParticipantRole::Companion {
                allow_overlap: true,
                ..
            },
            GroupParticipantRole::Companion {
                allow_overlap: true,
                ..
            },
        ) | (
            GroupParticipantRole::Companion {
                allow_overlap: true,
                ..
            },
            GroupParticipantRole::MakeRoomTarget { .. },
        ) | (
            GroupParticipantRole::MakeRoomTarget { .. },
            GroupParticipantRole::Companion {
                allow_overlap: true,
                ..
            },
        )
    )
}

/// Build bounded topological wave layers via Kahn's algorithm over distinct participants (`u != v`).
///
/// - Adds directed edge `u -> v` whenever participant `u`'s verified pre-transaction rect
///   intersects participant `v`'s target rect (`u` must vacate before `v` enters).
/// - Explicitly excludes self-overlap (`u == v`) and any pair whose overlap is permitted.
/// - Returns `Ok(waves)` (`waves.len() <= participants.len()`), with a single Wave 0 fast path
///   when the graph has 0 edges.
/// - Returns `Err(involved_ids)` on any cycle so the caller rejects at pre-flight with zero moves.
pub fn build_dependency_waves(
    participants: &[GroupParticipantSpec],
) -> Result<Vec<Vec<usize>>, Vec<String>> {
    let n = participants.len();
    if n == 0 {
        return Ok(Vec::new());
    }

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_degree: Vec<usize> = vec![0; n];
    let mut edge_count = 0usize;

    for u in 0..n {
        for v in 0..n {
            if u == v {
                continue;
            }
            if pair_overlap_permitted(&participants[u].role, &participants[v].role) {
                continue;
            }
            if rects_overlap(participants[u].pre_tx_rect, participants[v].target_rect) {
                adj[u].push(v);
                in_degree[v] += 1;
                edge_count += 1;
            }
        }
    }

    if edge_count == 0 {
        return Ok(vec![(0..n).collect()]);
    }

    let mut waves: Vec<Vec<usize>> = Vec::new();
    let mut placed = 0usize;
    let mut current_wave: Vec<usize> = (0..n).filter(|&i| in_degree[i] == 0).collect();

    while !current_wave.is_empty() {
        placed += current_wave.len();
        let mut next_wave = Vec::new();
        for &u in &current_wave {
            for &v in &adj[u] {
                in_degree[v] -= 1;
                if in_degree[v] == 0 {
                    next_wave.push(v);
                }
            }
        }
        next_wave.sort_unstable();
        waves.push(current_wave);
        current_wave = next_wave;
    }

    if placed < n {
        let involved: Vec<String> = (0..n)
            .filter(|&i| in_degree[i] > 0)
            .map(|i| participants[i].id.clone())
            .collect();
        return Err(involved);
    }

    Ok(waves)
}

/// Build dependency-ordered compensating rollback waves over `mutated` participants.
///
/// Edge `u -> v` (`u != v`, excluding permitted overlaps) means `u`'s current observed rect
/// intersects `v`'s verified `pre_tx_rect` (`u` must vacate before `v` restores).
///
/// If external movement induced a rollback cycle, any cycle-blocked participants are returned
/// in `RollbackWavePlan::cycle_blocked` rather than blindly dispatched into obstructed rects;
/// callers quarantine those HWNDs and preserve their observed occupancy + ownership.
pub fn build_rollback_waves(
    mutated: &[MutatedParticipant],
    observed_rects: &HashMap<isize, Rect>,
) -> RollbackWavePlan {
    let n = mutated.len();
    if n == 0 {
        return RollbackWavePlan {
            waves: Vec::new(),
            cycle_blocked: Vec::new(),
        };
    }

    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_degree: Vec<usize> = vec![0; n];

    for u in 0..n {
        let Some(&u_obs) = observed_rects.get(&mutated[u].hwnd) else {
            continue;
        };
        for v in 0..n {
            if u == v {
                continue;
            }
            if pair_overlap_permitted(&mutated[u].role, &mutated[v].role) {
                continue;
            }
            if rects_overlap(u_obs, mutated[v].pre_tx_rect) {
                adj[u].push(v);
                in_degree[v] += 1;
            }
        }
    }

    let mut waves: Vec<Vec<usize>> = Vec::new();
    let mut placed = vec![false; n];
    let mut current: Vec<usize> = (0..n).filter(|&i| in_degree[i] == 0).collect();

    while !current.is_empty() {
        let mut next = Vec::new();
        for &u in &current {
            placed[u] = true;
            for &v in &adj[u] {
                in_degree[v] = in_degree[v].saturating_sub(1);
                if in_degree[v] == 0 && !placed[v] {
                    next.push(v);
                }
            }
        }
        next.sort_unstable();
        waves.push(current);
        current = next;
    }

    let cycle_blocked: Vec<usize> = (0..n).filter(|&i| !placed[i]).collect();
    RollbackWavePlan {
        waves,
        cycle_blocked,
    }
}

/// Worker-owned bounded dependency-ordered group transaction barrier.
#[derive(Clone, Debug)]
pub struct ActiveGroupTransaction {
    pub key: GroupTxKey,
    pub phase: GroupTxPhase,
    pub participants: Vec<GroupParticipantSpec>,
    pub waves: Vec<Vec<usize>>,
    /// Active `(hwnd -> (participant_index, tx_id))` in the current wave.
    pub pending_in_wave: HashMap<isize, (usize, u64)>,
    /// Dispatched `tx_id` per participant ID for atomic Apply slot/anchor promotion on commit.
    pub participant_tx_ids: HashMap<String, u64>,
    /// Ledger of every participant whose move was dispatched or settled across ANY wave.
    pub mutated_participants: Vec<MutatedParticipant>,
    /// Rollback waves computed if a partial failure occurs in any wave.
    pub rollback_waves: Vec<Vec<usize>>,
    /// Active `(hwnd -> (mutated_index, tx_id))` in the current rollback wave.
    pub pending_rollback_in_wave: HashMap<isize, (usize, u64)>,
    /// Participant ID that triggered rollback (if any).
    pub failed_participant_id: Option<String>,
    /// Updated `accepted_envelope` proposed by this transaction (promoted only on `Committed`).
    pub proposed_accepted_envelope: Option<Rect>,
    /// Prior `accepted_envelope` preserved for rollback.
    pub prior_accepted_envelope: Option<Rect>,
    /// HWNDs whose tentative ownership claim was newly acquired by this transaction
    /// (not already dock-protected before `start`), released on rollback unless quarantined.
    pub newly_claimed_hwnds: Vec<isize>,
    /// Observed rects recorded when rollback begins so `RollbackRestore` uses the window's
    /// true current rect as `origin_visible` and quarantined entries preserve exact observed rects.
    pub rollback_observed_rects: HashMap<isize, Rect>,
    /// Quarantined or cycle-blocked HWNDs whose ownership and occupancy must remain protected
    /// across rollback cleanup.
    pub rollback_quarantined_hwnds: HashSet<isize>,
    /// HWNDs confirmed GoneOrReplaced while draining or failing so rollback excludes them.
    pub rollback_gone_hwnds: HashSet<isize>,
    /// Number of participants blocked by an externally-induced rollback cycle.
    pub rollback_cycle_blocked_count: usize,
    /// Whether any `GroupRollback` move failed or was cycle-blocked during `RollingBack`.
    pub rollback_had_failure: bool,
    /// For `AppAnchorMode::Observe` groups (which have no `MakeRoomTarget` participant),
    /// the anchor ID whose pending Apply config must promote on `Committed` or fail on rollback.
    pub observe_anchor_id: Option<String>,
    /// Originating Wave 0 `tx_id` bound to `observe_anchor_id` for atomic Apply settlement.
    pub observe_anchor_tx_id: u64,
    /// True when topology/Apply generation advanced while sibling moves were still in-flight,
    /// so draining completes with `AbortedStaleGeneration` instead of dispatching rollback moves.
    pub stale_generation_aborted: bool,
    /// Learned relative geometries bound specifically to THIS transaction's solved participants
    /// (promoted to `runtime.committed_relative_geometry_saves` ONLY when this exact transaction
    /// reaches `GroupTxPhase::Committed`, and discarded on rollback/abort without touching newer
    /// staged entries in `runtime.pending_relative_geometry_saves`).
    pub proposed_relative_geometry_saves: HashMap<String, crate::core::config::RelativeGeometry>,
    /// Per-participant monitor work-area bounds for `allow_min_size_expand` companions.
    /// When a companion settles clamped due to its own minimum window size, it is accepted
    /// only if it stays within bounds and does not overlap any non-overlap-permitted sibling,
    /// committed relative occupancy, or ScreenEdge reservation.
    pub allow_min_size_expand_bounds: HashMap<String, Rect>,
    /// Stage 1 ScreenEdge reservations/exclusions active when the group transaction started,
    /// checked during `allow_min_size_expand` acceptance so expansion never invades ScreenEdge strips.
    pub screen_edge_occupied_regions: Vec<crate::core::dock::OccupiedRegion>,
    /// Primary monitor raw work area at transaction start so `record_settled` can evaluate
    /// live ScreenEdge reservations that changed while this transaction was in flight.
    pub primary_raw_work_area: Option<Rect>,
}

impl ActiveGroupTransaction {
    /// Pre-flight validate (including full 5-field `WindowIdentity` verification for every
    /// participant), compute dependency waves, atomically acquire tentative ownership
    /// claims, and dispatch Wave 0 through `PendingMoveQueue`.
    #[allow(clippy::too_many_arguments)]
    pub fn start<FId>(
        runtime: &mut DockRuntime,
        ownership: &mut DockOwnershipRegistry,
        key: GroupTxKey,
        participants: Vec<GroupParticipantSpec>,
        screen_edge_occupied: &[OccupiedRegion],
        other_relative_occupied: &[OccupiedRegion],
        prior_accepted_envelope: Option<Rect>,
        proposed_accepted_envelope: Option<Rect>,
        verify_identity: FId,
        now: Instant,
    ) -> Result<(Self, Vec<PendingMove>), GroupTxPlanError>
    where
        FId: FnMut(&WindowIdentity) -> IdentityVerification,
    {
        Self::start_with_native_gate(
            runtime,
            ownership,
            key,
            participants,
            screen_edge_occupied,
            other_relative_occupied,
            prior_accepted_envelope,
            proposed_accepted_envelope,
            None,
            verify_identity,
            |_| true,
            now,
        )
    }

    /// Pre-flight validate (including full 5-field `WindowIdentity` verification and native
    /// mutation synchronization gate `try_claim_native`), compute dependency waves, capture
    /// `OriginalWindowState` for every wave's participants, atomically acquire tentative
    /// ownership claims, and dispatch Wave 0 through `PendingMoveQueue`.
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_native_gate<FId, FClaim>(
        runtime: &mut DockRuntime,
        ownership: &mut DockOwnershipRegistry,
        key: GroupTxKey,
        participants: Vec<GroupParticipantSpec>,
        screen_edge_occupied: &[OccupiedRegion],
        other_relative_occupied: &[OccupiedRegion],
        prior_accepted_envelope: Option<Rect>,
        proposed_accepted_envelope: Option<Rect>,
        observe_anchor_id: Option<String>,
        mut verify_identity: FId,
        mut try_claim_native: FClaim,
        now: Instant,
    ) -> Result<(Self, Vec<PendingMove>), GroupTxPlanError>
    where
        FId: FnMut(&WindowIdentity) -> IdentityVerification,
        FClaim: FnMut(isize) -> bool,
    {
        if runtime.is_dispatch_paused() {
            return Err(GroupTxPlanError::DispatchPaused);
        }
        if participants.is_empty() {
            return Err(GroupTxPlanError::EmptyGroup);
        }
        if key.topology_gen != runtime.topology_gen
            || (key.apply_epoch > 0 && key.apply_epoch != runtime.apply_epoch)
        {
            return Err(GroupTxPlanError::StaleGeneration);
        }

        // 1. Fail-closed full 5-field WindowIdentity verification for every participant
        //    BEFORE acquiring ownership claims or dispatching any move.
        for p in &participants {
            if verify_identity(&p.identity) != IdentityVerification::Match {
                return Err(GroupTxPlanError::IdentityVerificationFailed {
                    participant_id: p.id.clone(),
                });
            }
        }

        // 2. Bidirectional pre-dispatch occupancy validation across all monitors.
        validate_relative_against_shared_occupancy(
            &participants,
            screen_edge_occupied,
            other_relative_occupied,
        )?;

        // 3. Build bounded dependency waves; reject impossible cycles before any claim/move.
        let waves = build_dependency_waves(&participants)
            .map_err(|involved_ids| GroupTxPlanError::CycleConflict { involved_ids })?;

        // 4. Atomically acquire tentative ownership claims for all participants,
        //    synchronized with the native Win32 mutation gate (`try_claim_native`).
        let newly_claimed_hwnds: Vec<isize> = participants
            .iter()
            .filter(|p| !ownership.is_dock_protected(p.hwnd))
            .map(|p| p.hwnd)
            .collect();
        let claim_specs: Vec<(isize, DockOwnerKey)> = participants
            .iter()
            .map(|p| (p.hwnd, p.role.owner_key()))
            .collect();
        ownership
            .claim_group_atomic(&claim_specs)
            .map_err(|detail| GroupTxPlanError::ClaimConflict { detail })?;

        let mut native_conflict = false;
        for &hwnd in &newly_claimed_hwnds {
            if !try_claim_native(hwnd) {
                native_conflict = true;
                break;
            }
        }
        if native_conflict {
            for &hwnd in &newly_claimed_hwnds {
                ownership.release_hwnd(hwnd);
            }
            runtime.mark_native_sync_dirty();
            return Err(GroupTxPlanError::ClaimConflict {
                detail: "native_mutation_in_progress".to_string(),
            });
        }
        runtime.mark_native_sync_dirty();

        // 5. Capture pre-dock `OriginalWindowState` for ALL participants across ALL waves
        //    before Wave 0 dispatches so Wave 1+ windows never lose pre-dock restore state.
        for p in &participants {
            if let Some(orig) = p.original_state {
                runtime.capture_original_state_once(p.hwnd, p.identity_epoch, orig);
            }
        }

        let mut tx = Self {
            key,
            phase: GroupTxPhase::DispatchingWave { wave_index: 0 },
            participants,
            waves,
            pending_in_wave: HashMap::new(),
            participant_tx_ids: HashMap::new(),
            mutated_participants: Vec::new(),
            rollback_waves: Vec::new(),
            pending_rollback_in_wave: HashMap::new(),
            failed_participant_id: None,
            proposed_accepted_envelope,
            prior_accepted_envelope,
            newly_claimed_hwnds,
            rollback_observed_rects: HashMap::new(),
            rollback_quarantined_hwnds: HashSet::new(),
            rollback_gone_hwnds: HashSet::new(),
            rollback_cycle_blocked_count: 0,
            rollback_had_failure: false,
            observe_anchor_id,
            observe_anchor_tx_id: 0,
            stale_generation_aborted: false,
            proposed_relative_geometry_saves: HashMap::new(),
            allow_min_size_expand_bounds: HashMap::new(),
            screen_edge_occupied_regions: Vec::new(),
            primary_raw_work_area: None,
        };
        let dispatched = tx.dispatch_wave_unchecked(runtime, 0, now);
        Ok((tx, dispatched))
    }

    /// Bind learned relative geometries solved for this transaction so only this transaction
    /// can promote them upon `GroupTxPhase::Committed`.
    pub fn with_proposed_relative_geometry_saves(
        mut self,
        saves: HashMap<String, crate::core::config::RelativeGeometry>,
    ) -> Self {
        self.proposed_relative_geometry_saves = saves;
        self
    }

    /// Bind per-participant monitor work-area bounds and ScreenEdge reservations for
    /// `allow_min_size_expand` companions.
    pub fn with_allow_min_size_expand(
        mut self,
        bounds: HashMap<String, Rect>,
        screen_edge_occupied: Vec<crate::core::dock::OccupiedRegion>,
    ) -> Self {
        self.allow_min_size_expand_bounds = bounds;
        self.screen_edge_occupied_regions = screen_edge_occupied;
        self
    }

    /// Record the primary monitor raw work area so `record_settled` can re-evaluate live
    /// ScreenEdge reservations that changed while this group transaction was in flight.
    pub fn with_primary_raw_work_area(mut self, primary_raw_work_area: Option<Rect>) -> Self {
        self.primary_raw_work_area = primary_raw_work_area;
        self
    }

    fn is_generation_current(&self, runtime: &DockRuntime) -> bool {
        self.key.topology_gen == runtime.topology_gen
            && (self.key.apply_epoch == 0 || self.key.apply_epoch == runtime.apply_epoch)
    }

    /// True when this transaction owns an active move for `(hwnd, tx_id)`.
    pub fn tracks_move(&self, hwnd: isize, tx_id: u64) -> bool {
        match self.phase {
            GroupTxPhase::DispatchingWave { .. } | GroupTxPhase::DrainingForRollback => self
                .pending_in_wave
                .get(&hwnd)
                .is_some_and(|&(_, expected)| expected == tx_id),
            GroupTxPhase::RollingBack { .. } => self
                .pending_rollback_in_wave
                .get(&hwnd)
                .is_some_and(|&(_, expected)| expected == tx_id),
            GroupTxPhase::Committed | GroupTxPhase::RolledBack | GroupTxPhase::Failed => false,
        }
    }

    /// Return the active `tx_id` tracked for `hwnd` in the current wave, drain, or rollback wave.
    pub fn active_tx_id_for_hwnd(&self, hwnd: isize) -> Option<u64> {
        match self.phase {
            GroupTxPhase::DispatchingWave { .. } | GroupTxPhase::DrainingForRollback => {
                self.pending_in_wave.get(&hwnd).map(|&(_, tx_id)| tx_id)
            }
            GroupTxPhase::RollingBack { .. } => self
                .pending_rollback_in_wave
                .get(&hwnd)
                .map(|&(_, tx_id)| tx_id),
            GroupTxPhase::Committed | GroupTxPhase::RolledBack | GroupTxPhase::Failed => None,
        }
    }

    /// True once this transaction has reached a terminal phase (`Committed`, `RolledBack`, `Failed`).
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.phase,
            GroupTxPhase::Committed | GroupTxPhase::RolledBack | GroupTxPhase::Failed
        )
    }

    /// Enqueue all moves in `wave_index` after identity verification has succeeded.
    fn dispatch_wave_unchecked(
        &mut self,
        runtime: &mut DockRuntime,
        wave_index: usize,
        now: Instant,
    ) -> Vec<PendingMove> {
        self.phase = GroupTxPhase::DispatchingWave { wave_index };
        self.pending_in_wave.clear();
        let mut dispatched = Vec::new();
        let Some(indices) = self.waves.get(wave_index).cloned() else {
            return dispatched;
        };

        for idx in indices {
            let p = &self.participants[idx];
            let tx_id = runtime.next_tx_id();
            let mv = PendingMove::new(
                tx_id,
                p.hwnd,
                p.pre_tx_rect,
                p.target_rect,
                p.target_rect,
                now,
                crate::core::dock::DEFAULT_MOVE_MAX_ATTEMPTS,
            )
            .with_expected_state(Some(false), Some(false), p.expected_topmost)
            .with_layout_generation(self.key.layout_generation)
            .with_identity_epoch(p.identity_epoch)
            .with_apply_epoch(self.key.apply_epoch)
            .with_cross_monitor(p.cross_monitor, now);

            // Register full 5-field WindowIdentity so step_verifications and resume
            // reconciliation always verify this participant's identity on every tick.
            runtime.transaction_identities.insert(
                (p.hwnd, p.identity_epoch),
                (p.id.clone(), p.identity.clone()),
            );

            self.pending_in_wave.insert(p.hwnd, (idx, tx_id));
            self.participant_tx_ids.insert(p.id.clone(), tx_id);

            if self.key.apply_epoch > 0 {
                match &p.role {
                    GroupParticipantRole::Companion { slot_id, .. } => {
                        runtime.update_pending_apply_tx_for_epoch(
                            slot_id,
                            self.key.apply_epoch,
                            tx_id,
                        );
                    }
                    GroupParticipantRole::MakeRoomTarget { anchor_id } => {
                        runtime.update_pending_apply_anchor_tx_for_epoch(
                            anchor_id,
                            self.key.apply_epoch,
                            tx_id,
                        );
                    }
                }
                if wave_index == 0 && self.observe_anchor_tx_id == 0 {
                    if let Some(ref anchor_id) = self.observe_anchor_id {
                        self.observe_anchor_tx_id = tx_id;
                        runtime.update_pending_apply_anchor_tx_for_epoch(
                            anchor_id,
                            self.key.apply_epoch,
                            tx_id,
                        );
                    }
                }
            }

            if !self
                .mutated_participants
                .iter()
                .any(|m| m.hwnd == p.hwnd && m.identity_epoch == p.identity_epoch)
            {
                self.mutated_participants.push(MutatedParticipant {
                    id: p.id.clone(),
                    role: p.role.clone(),
                    hwnd: p.hwnd,
                    identity: p.identity.clone(),
                    identity_epoch: p.identity_epoch,
                    pre_tx_rect: p.pre_tx_rect,
                    pre_tx_state: p.pre_tx_state,
                    pre_tx_accepted_envelope: p.pre_tx_accepted_envelope,
                    expected_topmost: p.expected_topmost,
                    cross_monitor: p.cross_monitor,
                    on_primary_monitor: p.on_primary_monitor,
                });
            }

            // Record in-flight target rect across ALL monitors WITHOUT overwriting any prior
            // committed_rect or quarantined_rect until verified settlement.
            let occ = runtime
                .relative_occupancy
                .entry(p.id.clone())
                .or_insert_with(|| RelativeOccupancyEntry {
                    owner_id: p.id.clone(),
                    allow_overlap: p.role.allows_overlap(),
                    on_primary_monitor: p.on_primary_monitor,
                    committed_rect: None,
                    inflight_target_rect: None,
                    quarantined_rect: None,
                });
            occ.allow_overlap = p.role.allows_overlap();
            occ.on_primary_monitor = occ.on_primary_monitor || p.on_primary_monitor;
            occ.inflight_target_rect = Some(p.target_rect);

            if let Some(active_mv) = runtime.queue.enqueue(mv) {
                dispatched.push(active_mv.clone());
            }
        }

        dispatched
    }

    /// Verify every participant's full 5-field identity before dispatching `wave_index`.
    /// Returns `Ok(moves)` if all match, or `Err(failed_id)` (recording gone/quarantined
    /// state without dispatching any move in `wave_index`) if any participant fails.
    fn try_dispatch_verified_wave<FId>(
        &mut self,
        runtime: &mut DockRuntime,
        ownership: &mut DockOwnershipRegistry,
        wave_index: usize,
        verify_identity: &mut FId,
        now: Instant,
    ) -> Result<Vec<PendingMove>, String>
    where
        FId: FnMut(&WindowIdentity) -> IdentityVerification,
    {
        let Some(indices) = self.waves.get(wave_index).cloned() else {
            return Ok(Vec::new());
        };
        let mut first_failed: Option<String> = None;
        for idx in &indices {
            let p = &self.participants[*idx];
            match verify_identity(&p.identity) {
                IdentityVerification::Match => {}
                IdentityVerification::ConfirmedGoneOrReplaced => {
                    self.rollback_gone_hwnds.insert(p.hwnd);
                    ownership.release_hwnd(p.hwnd);
                    if first_failed.is_none() {
                        first_failed = Some(p.id.clone());
                    }
                }
                IdentityVerification::QueryFailure => {
                    self.rollback_quarantined_hwnds.insert(p.hwnd);
                    if first_failed.is_none() {
                        first_failed = Some(p.id.clone());
                    }
                }
            }
        }
        if let Some(failed_id) = first_failed {
            return Err(failed_id);
        }
        Ok(self.dispatch_wave_unchecked(runtime, wave_index, now))
    }

    /// Record verified settlement of one participant move `(hwnd, tx_id)`.
    ///
    /// Rejects clamped or out-of-tolerance geometry so unverified rects never advance
    /// the group barrier or commit occupancy/config.
    #[allow(clippy::too_many_arguments)]
    pub fn record_settled<FId, FObs>(
        &mut self,
        runtime: &mut DockRuntime,
        ownership: &mut DockOwnershipRegistry,
        hwnd: isize,
        tx_id: u64,
        landed: Rect,
        clamped: bool,
        mut verify_identity: FId,
        mut observe_rect: FObs,
        now: Instant,
    ) -> GroupTxStepOutcome
    where
        FId: FnMut(&WindowIdentity) -> IdentityVerification,
        FObs: FnMut(isize) -> Option<Rect>,
    {
        match self.phase {
            GroupTxPhase::DispatchingWave { wave_index } => {
                let Some(&(idx, expected_tx)) = self.pending_in_wave.get(&hwnd) else {
                    return GroupTxStepOutcome::StaleOrInactive;
                };
                if expected_tx != tx_id {
                    return GroupTxStepOutcome::StaleOrInactive;
                }

                // Never advance the group barrier or commit unverified/clamped geometry unless
                // `allow_min_size_expand` explicitly permits bounded, non-overlapping expansion.
                let expected_target = self.participants[idx].target_rect;
                let geometry_ok = if clamped || !rect_within_tolerance(landed, expected_target, 1) {
                    if let Some(&mon_bounds) = self
                        .allow_min_size_expand_bounds
                        .get(&self.participants[idx].id)
                    {
                        let within_bounds = landed.x >= mon_bounds.x - 1
                            && landed.y >= mon_bounds.y - 1
                            && landed.x + landed.w <= mon_bounds.x + mon_bounds.w + 1
                            && landed.y + landed.h <= mon_bounds.y + mon_bounds.h + 1
                            && landed.w >= expected_target.w - 1
                            && landed.h >= expected_target.h - 1;
                        let overlaps_sibling =
                            self.participants
                                .iter()
                                .enumerate()
                                .any(|(other_idx, other)| {
                                    if other_idx == idx {
                                        return false;
                                    }
                                    if pair_overlap_permitted(
                                        &self.participants[idx].role,
                                        &other.role,
                                    ) {
                                        return false;
                                    }
                                    let other_rect = self
                                        .rollback_observed_rects
                                        .get(&other.hwnd)
                                        .copied()
                                        .unwrap_or(other.target_rect);
                                    rects_overlap(landed, other_rect)
                                });
                        let self_allows = self.participants[idx].role.allows_overlap();
                        let live_screen_edge = runtime
                            .current_screen_edge_occupied_regions(self.primary_raw_work_area);
                        let overlaps_screen_edge = live_screen_edge
                            .iter()
                            .any(|r| rects_overlap(landed, r.rect))
                            || (self.primary_raw_work_area.is_none()
                                && self
                                    .screen_edge_occupied_regions
                                    .iter()
                                    .any(|r| rects_overlap(landed, r.rect)));
                        let overlaps_observe_anchor = if !self_allows {
                            self.observe_anchor_id.as_ref().is_some_and(|anchor_id| {
                                let anchor_hwnd = runtime
                                    .pending_observe_bindings
                                    .get(anchor_id)
                                    .or_else(|| runtime.relative_bindings.get(anchor_id))
                                    .map(|b| b.hwnd);
                                let anchor_rect =
                                    anchor_hwnd.and_then(&mut observe_rect).or_else(|| {
                                        runtime.anchor_observed_rects.get(anchor_id).copied()
                                    });
                                anchor_rect.is_some_and(|r| rects_overlap(landed, r))
                            })
                        } else {
                            false
                        };
                        let overlaps_other_occ =
                            runtime.all_relative_occupied_regions().iter().any(|r| {
                                r.owner_id != self.participants[idx].id
                                    && !self.participants.iter().any(|p| p.id == r.owner_id)
                                    && !(self_allows && r.allow_overlap)
                                    && rects_overlap(landed, r.rect)
                            }) || overlaps_screen_edge
                                || overlaps_observe_anchor;
                        within_bounds && !overlaps_sibling && !overlaps_other_occ
                    } else {
                        false
                    }
                } else {
                    true
                };
                if !geometry_ok {
                    let mut observed = HashMap::new();
                    for m in &self.mutated_participants {
                        if let Some(r) = observe_rect(m.hwnd) {
                            observed.insert(m.hwnd, r);
                        }
                    }
                    observed.insert(hwnd, landed);
                    return self.record_failed(
                        runtime,
                        ownership,
                        hwnd,
                        tx_id,
                        &HashSet::new(),
                        &HashSet::new(),
                        &observed,
                        verify_identity,
                        now,
                    );
                }
                if !rect_within_tolerance(landed, expected_target, 1) {
                    self.participants[idx].target_rect = landed;
                }

                self.pending_in_wave.remove(&hwnd);
                self.rollback_observed_rects.insert(hwnd, landed);

                if !self.is_generation_current(runtime) {
                    self.stale_generation_aborted = true;
                    if !self.pending_in_wave.is_empty() {
                        self.phase = GroupTxPhase::DrainingForRollback;
                        return GroupTxStepOutcome::DrainingForRollback {
                            remaining_in_wave: self.pending_in_wave.len(),
                        };
                    }
                    if !self.mutated_participants.is_empty() {
                        for m in &self.mutated_participants {
                            if let Some(r) = observe_rect(m.hwnd) {
                                self.rollback_observed_rects.insert(m.hwnd, r);
                            }
                        }
                        return self.begin_rollback_waves(runtime, ownership, verify_identity, now);
                    }
                    self.abort_stale_generation(runtime, ownership);
                    return GroupTxStepOutcome::AbortedStaleGeneration {
                        key: self.key.clone(),
                    };
                }

                if !self.pending_in_wave.is_empty() {
                    return GroupTxStepOutcome::InProgress {
                        remaining_in_wave: self.pending_in_wave.len(),
                    };
                }
                let next_wave = wave_index + 1;
                if next_wave < self.waves.len() {
                    match self.try_dispatch_verified_wave(
                        runtime,
                        ownership,
                        next_wave,
                        &mut verify_identity,
                        now,
                    ) {
                        Ok(moves) => GroupTxStepOutcome::DispatchedNextWave {
                            wave_index: next_wave,
                            moves,
                        },
                        Err(failed_id) => {
                            self.failed_participant_id = Some(failed_id);
                            for m in &self.mutated_participants {
                                if let Some(r) = observe_rect(m.hwnd) {
                                    self.rollback_observed_rects.insert(m.hwnd, r);
                                }
                            }
                            self.begin_rollback_waves(runtime, ownership, verify_identity, now)
                        }
                    }
                } else {
                    // All waves settled cleanly under current topology/Apply generations:
                    // atomically promote ownership, live bindings, committed occupancy, and
                    // pending Apply configs (including `Observe` anchors).
                    for p in &self.participants {
                        ownership.commit_owner(&p.role.owner_key());

                        runtime.relative_bindings.insert(
                            p.id.clone(),
                            RelativeBinding {
                                owner_key: p.role.owner_key(),
                                hwnd: p.hwnd,
                                identity_epoch: p.identity_epoch,
                                identity: p.identity.clone(),
                            },
                        );

                        let occ = runtime
                            .relative_occupancy
                            .entry(p.id.clone())
                            .or_insert_with(|| RelativeOccupancyEntry {
                                owner_id: p.id.clone(),
                                allow_overlap: p.role.allows_overlap(),
                                on_primary_monitor: p.on_primary_monitor,
                                committed_rect: None,
                                inflight_target_rect: None,
                                quarantined_rect: None,
                            });
                        occ.allow_overlap = p.role.allows_overlap();
                        occ.on_primary_monitor = p.on_primary_monitor;
                        occ.committed_rect = Some(p.target_rect);
                        occ.inflight_target_rect = None;
                        occ.quarantined_rect = None;

                        if self.key.apply_epoch > 0 {
                            let p_tx_id = self.participant_tx_ids.get(&p.id).copied().unwrap_or(0);
                            match &p.role {
                                GroupParticipantRole::Companion { slot_id, .. } => {
                                    let _ = runtime.settle_pending_apply_slot(
                                        slot_id,
                                        self.key.apply_epoch,
                                        p_tx_id,
                                    );
                                }
                                GroupParticipantRole::MakeRoomTarget { anchor_id } => {
                                    let _ = runtime.settle_pending_apply_anchor(
                                        anchor_id,
                                        self.key.apply_epoch,
                                        p_tx_id,
                                    );
                                }
                            }
                        }
                        if let (
                            GroupParticipantRole::MakeRoomTarget { anchor_id },
                            Some(env_rect),
                        ) = (&p.role, self.proposed_accepted_envelope)
                        {
                            runtime
                                .make_room_accepted_envelopes
                                .insert(anchor_id.clone(), env_rect);
                        }
                        if let GroupParticipantRole::Companion { slot_id, .. } = &p.role {
                            if let Some(slot_rt) = runtime.slots.get_mut(slot_id) {
                                slot_rt.startup_match_deadline = None;
                                slot_rt.last_error = None;
                            }
                            if let Some(learned_geom) =
                                self.proposed_relative_geometry_saves.remove(slot_id)
                            {
                                runtime
                                    .committed_relative_geometry_saves
                                    .push((slot_id.clone(), learned_geom));
                            }
                        }
                    }
                    if let Some(ref anchor_id) = self.observe_anchor_id {
                        if let Some(binding) = runtime.pending_observe_bindings.remove(anchor_id) {
                            runtime.relative_bindings.insert(anchor_id.clone(), binding);
                        }
                        if self.key.apply_epoch > 0 {
                            let _ = runtime.settle_pending_apply_anchor(
                                anchor_id,
                                self.key.apply_epoch,
                                self.observe_anchor_tx_id,
                            );
                        }
                    }
                    runtime.mark_native_sync_dirty();
                    self.phase = GroupTxPhase::Committed;
                    GroupTxStepOutcome::Committed {
                        key: self.key.clone(),
                    }
                }
            }
            GroupTxPhase::DrainingForRollback => {
                let Some(&(_, expected_tx)) = self.pending_in_wave.get(&hwnd) else {
                    return GroupTxStepOutcome::StaleOrInactive;
                };
                if expected_tx != tx_id {
                    return GroupTxStepOutcome::StaleOrInactive;
                }
                self.pending_in_wave.remove(&hwnd);
                self.rollback_observed_rects.insert(hwnd, landed);
                if !self.pending_in_wave.is_empty() {
                    return GroupTxStepOutcome::DrainingForRollback {
                        remaining_in_wave: self.pending_in_wave.len(),
                    };
                }
                if self.stale_generation_aborted && self.mutated_participants.is_empty() {
                    self.abort_stale_generation(runtime, ownership);
                    return GroupTxStepOutcome::AbortedStaleGeneration {
                        key: self.key.clone(),
                    };
                }
                for m in &self.mutated_participants {
                    if let Some(r) = observe_rect(m.hwnd) {
                        self.rollback_observed_rects.insert(m.hwnd, r);
                    }
                }
                self.begin_rollback_waves(runtime, ownership, verify_identity, now)
            }
            GroupTxPhase::RollingBack {
                rollback_wave_index,
            } => {
                let Some(&(m_idx, expected_tx)) = self.pending_rollback_in_wave.get(&hwnd) else {
                    return GroupTxStepOutcome::StaleOrInactive;
                };
                if expected_tx != tx_id {
                    return GroupTxStepOutcome::StaleOrInactive;
                }
                self.pending_rollback_in_wave.remove(&hwnd);
                if let Some(m) = self.mutated_participants.get(m_idx) {
                    if clamped || !rect_within_tolerance(landed, m.pre_tx_rect, 1) {
                        self.rollback_had_failure = true;
                        self.rollback_quarantined_hwnds.insert(hwnd);
                        self.rollback_observed_rects.insert(hwnd, landed);
                    }
                }
                if !self.pending_rollback_in_wave.is_empty() {
                    return GroupTxStepOutcome::InProgress {
                        remaining_in_wave: self.pending_rollback_in_wave.len(),
                    };
                }
                self.advance_rollback_waves(
                    runtime,
                    ownership,
                    rollback_wave_index + 1,
                    &mut verify_identity,
                    now,
                )
            }
            GroupTxPhase::Committed | GroupTxPhase::RolledBack | GroupTxPhase::Failed => {
                GroupTxStepOutcome::StaleOrInactive
            }
        }
    }

    fn abort_stale_generation(
        &mut self,
        runtime: &mut DockRuntime,
        ownership: &mut DockOwnershipRegistry,
    ) {
        self.pending_in_wave.clear();
        self.finalize_rollback_cleanup(runtime, ownership);
        self.phase = GroupTxPhase::Failed;
    }

    /// Record failure of one participant in ANY wave (Wave 0, intermediate, or final wave).
    ///
    /// Cancels all undispatched subsequent waves. If sibling moves in the current wave are
    /// still in-flight, transitions to `DrainingForRollback` until every sibling settles or
    /// fails so rollback moves never race or overlap unresolved sibling moves. Once drained,
    /// builds dependency-ordered compensating rollback waves over `mutated_participants`,
    /// verifies full 5-field identity before dispatch, quarantines any externally cycle-blocked
    /// participants, and dispatches `MoveKind::GroupRollback` to each participant's verified
    /// `pre_tx_rect`.
    #[allow(clippy::too_many_arguments)]
    pub fn record_failed<FId>(
        &mut self,
        runtime: &mut DockRuntime,
        ownership: &mut DockOwnershipRegistry,
        failed_hwnd: isize,
        tx_id: u64,
        gone_or_replaced_hwnds: &HashSet<isize>,
        quarantined_hwnds: &HashSet<isize>,
        observed_rects: &HashMap<isize, Rect>,
        mut verify_identity: FId,
        now: Instant,
    ) -> GroupTxStepOutcome
    where
        FId: FnMut(&WindowIdentity) -> IdentityVerification,
    {
        match self.phase {
            GroupTxPhase::DispatchingWave { .. } => {
                let Some(&(idx, expected_tx)) = self.pending_in_wave.get(&failed_hwnd) else {
                    return GroupTxStepOutcome::StaleOrInactive;
                };
                if expected_tx != tx_id {
                    return GroupTxStepOutcome::StaleOrInactive;
                }
                self.pending_in_wave.remove(&failed_hwnd);
                let failed_id = self.participants[idx].id.clone();
                self.failed_participant_id = Some(failed_id);
                for (&h, &r) in observed_rects {
                    self.rollback_observed_rects.insert(h, r);
                }
                self.rollback_gone_hwnds
                    .extend(gone_or_replaced_hwnds.iter().copied());
                self.rollback_quarantined_hwnds
                    .extend(quarantined_hwnds.iter().copied());

                // Release ownership for any GoneOrReplaced HWNDs immediately; retain ownership
                // for unresolved quarantined HWNDs.
                for &gone_hwnd in gone_or_replaced_hwnds {
                    ownership.release_hwnd(gone_hwnd);
                }

                // Wait for any remaining in-flight sibling moves in this wave to settle/fail
                // BEFORE computing and dispatching rollback waves.
                if !self.pending_in_wave.is_empty() {
                    self.phase = GroupTxPhase::DrainingForRollback;
                    return GroupTxStepOutcome::DrainingForRollback {
                        remaining_in_wave: self.pending_in_wave.len(),
                    };
                }

                self.begin_rollback_waves(runtime, ownership, verify_identity, now)
            }
            GroupTxPhase::DrainingForRollback => {
                let Some(&(_, expected_tx)) = self.pending_in_wave.get(&failed_hwnd) else {
                    return GroupTxStepOutcome::StaleOrInactive;
                };
                if expected_tx != tx_id {
                    return GroupTxStepOutcome::StaleOrInactive;
                }
                self.pending_in_wave.remove(&failed_hwnd);
                for (&h, &r) in observed_rects {
                    self.rollback_observed_rects.insert(h, r);
                }
                self.rollback_gone_hwnds
                    .extend(gone_or_replaced_hwnds.iter().copied());
                self.rollback_quarantined_hwnds
                    .extend(quarantined_hwnds.iter().copied());
                for &gone_hwnd in gone_or_replaced_hwnds {
                    ownership.release_hwnd(gone_hwnd);
                }

                if !self.pending_in_wave.is_empty() {
                    return GroupTxStepOutcome::DrainingForRollback {
                        remaining_in_wave: self.pending_in_wave.len(),
                    };
                }

                if self.stale_generation_aborted && self.mutated_participants.is_empty() {
                    self.abort_stale_generation(runtime, ownership);
                    return GroupTxStepOutcome::AbortedStaleGeneration {
                        key: self.key.clone(),
                    };
                }

                self.begin_rollback_waves(runtime, ownership, verify_identity, now)
            }
            GroupTxPhase::RollingBack {
                rollback_wave_index,
            } => {
                let Some(&(_, expected_tx)) = self.pending_rollback_in_wave.get(&failed_hwnd)
                else {
                    return GroupTxStepOutcome::StaleOrInactive;
                };
                if expected_tx != tx_id {
                    return GroupTxStepOutcome::StaleOrInactive;
                }
                self.pending_rollback_in_wave.remove(&failed_hwnd);
                self.rollback_had_failure = true;
                self.rollback_gone_hwnds
                    .extend(gone_or_replaced_hwnds.iter().copied());
                self.rollback_quarantined_hwnds
                    .extend(quarantined_hwnds.iter().copied());
                for (&h, &r) in observed_rects {
                    self.rollback_observed_rects.insert(h, r);
                }
                for &gone_hwnd in gone_or_replaced_hwnds {
                    ownership.release_hwnd(gone_hwnd);
                }
                if !self.pending_rollback_in_wave.is_empty() {
                    return GroupTxStepOutcome::InProgress {
                        remaining_in_wave: self.pending_rollback_in_wave.len(),
                    };
                }
                self.advance_rollback_waves(
                    runtime,
                    ownership,
                    rollback_wave_index + 1,
                    &mut verify_identity,
                    now,
                )
            }
            GroupTxPhase::Committed | GroupTxPhase::RolledBack | GroupTxPhase::Failed => {
                GroupTxStepOutcome::StaleOrInactive
            }
        }
    }

    fn begin_rollback_waves<FId>(
        &mut self,
        runtime: &mut DockRuntime,
        ownership: &mut DockOwnershipRegistry,
        mut verify_identity: FId,
        now: Instant,
    ) -> GroupTxStepOutcome
    where
        FId: FnMut(&WindowIdentity) -> IdentityVerification,
    {
        let failed_id = self.failed_participant_id.clone().unwrap_or_default();

        // Filter mutated participants eligible for compensating GroupRollback:
        // exclude GoneOrReplaced and unresolved quarantined HWNDs.
        let gone_ref = &self.rollback_gone_hwnds;
        let quar_ref = &self.rollback_quarantined_hwnds;
        self.mutated_participants
            .retain(|m| !gone_ref.contains(&m.hwnd) && !quar_ref.contains(&m.hwnd));

        if self.mutated_participants.is_empty() {
            self.finalize_rollback_cleanup(runtime, ownership);
            self.phase = if self.rollback_quarantined_hwnds.is_empty() && !self.rollback_had_failure
            {
                GroupTxPhase::RolledBack
            } else {
                GroupTxPhase::Failed
            };
            return GroupTxStepOutcome::RolledBack {
                key: self.key.clone(),
                failed_participant_id: failed_id,
            };
        }

        let plan = build_rollback_waves(&self.mutated_participants, &self.rollback_observed_rects);
        self.rollback_waves = plan.waves;
        self.rollback_cycle_blocked_count = plan.cycle_blocked.len();

        // Never blindly dispatch cycle-blocked moves into obstructed rects:
        // quarantine them and preserve their observed occupancy + ownership.
        if !plan.cycle_blocked.is_empty() {
            self.rollback_had_failure = true;
            for &blocked_idx in &plan.cycle_blocked {
                let m = &self.mutated_participants[blocked_idx];
                self.rollback_quarantined_hwnds.insert(m.hwnd);
            }
        }

        if self.rollback_waves.is_empty() {
            self.finalize_rollback_cleanup(runtime, ownership);
            self.phase = GroupTxPhase::Failed;
            return GroupTxStepOutcome::RolledBack {
                key: self.key.clone(),
                failed_participant_id: failed_id,
            };
        }

        self.advance_rollback_waves(runtime, ownership, 0, &mut verify_identity, now)
    }

    fn advance_rollback_waves<FId>(
        &mut self,
        runtime: &mut DockRuntime,
        ownership: &mut DockOwnershipRegistry,
        mut next_rb: usize,
        verify_identity: &mut FId,
        now: Instant,
    ) -> GroupTxStepOutcome
    where
        FId: FnMut(&WindowIdentity) -> IdentityVerification,
    {
        while next_rb < self.rollback_waves.len() {
            let moves =
                self.dispatch_rollback_wave(runtime, ownership, next_rb, verify_identity, now);
            if !moves.is_empty() {
                return GroupTxStepOutcome::RollbackDispatched {
                    rollback_wave_index: next_rb,
                    cycle_blocked_count: self.rollback_cycle_blocked_count,
                    moves,
                };
            }
            next_rb += 1;
        }
        self.finalize_rollback_cleanup(runtime, ownership);
        self.phase = if self.rollback_had_failure || !self.rollback_quarantined_hwnds.is_empty() {
            GroupTxPhase::Failed
        } else {
            GroupTxPhase::RolledBack
        };
        GroupTxStepOutcome::RolledBack {
            key: self.key.clone(),
            failed_participant_id: self.failed_participant_id.clone().unwrap_or_default(),
        }
    }

    fn finalize_rollback_cleanup(
        &mut self,
        runtime: &mut DockRuntime,
        ownership: &mut DockOwnershipRegistry,
    ) {
        for p in &self.participants {
            let still_unresolved_in_queue = runtime.queue.has_any_for_hwnd(p.hwnd);
            let is_quarantined =
                self.rollback_quarantined_hwnds.contains(&p.hwnd) || still_unresolved_in_queue;
            if let Some(entry) = runtime.relative_occupancy.get_mut(&p.id) {
                entry.inflight_target_rect = None;
                if is_quarantined {
                    let q_rect = self
                        .rollback_observed_rects
                        .get(&p.hwnd)
                        .copied()
                        .unwrap_or(p.target_rect);
                    entry.quarantined_rect = Some(q_rect);
                    entry.on_primary_monitor = entry.on_primary_monitor || p.on_primary_monitor;
                }
            } else if is_quarantined {
                let q_rect = self
                    .rollback_observed_rects
                    .get(&p.hwnd)
                    .copied()
                    .unwrap_or(p.target_rect);
                runtime.relative_occupancy.insert(
                    p.id.clone(),
                    RelativeOccupancyEntry {
                        owner_id: p.id.clone(),
                        allow_overlap: p.role.allows_overlap(),
                        on_primary_monitor: p.on_primary_monitor,
                        committed_rect: None,
                        inflight_target_rect: None,
                        quarantined_rect: Some(q_rect),
                    },
                );
            }
            if runtime
                .relative_occupancy
                .get(&p.id)
                .is_some_and(RelativeOccupancyEntry::is_empty)
            {
                runtime.relative_occupancy.remove(&p.id);
            }

            if self.key.apply_epoch > 0 {
                let p_tx_id = self.participant_tx_ids.get(&p.id).copied().unwrap_or(0);
                match &p.role {
                    GroupParticipantRole::Companion { slot_id, .. } => {
                        runtime.fail_pending_apply_slot(slot_id, self.key.apply_epoch, p_tx_id);
                    }
                    GroupParticipantRole::MakeRoomTarget { anchor_id } => {
                        runtime.fail_pending_apply_anchor(anchor_id, self.key.apply_epoch, p_tx_id);
                    }
                }
            }
        }
        self.proposed_relative_geometry_saves.clear();

        if let Some(ref anchor_id) = self.observe_anchor_id {
            runtime.pending_observe_bindings.remove(anchor_id);
            if self.key.apply_epoch > 0 {
                runtime.fail_pending_apply_anchor(
                    anchor_id,
                    self.key.apply_epoch,
                    self.observe_anchor_tx_id,
                );
            }
        }

        let waves_drained =
            self.pending_in_wave.is_empty() && self.pending_rollback_in_wave.is_empty();
        for hwnd in self.newly_claimed_hwnds.drain(..) {
            if waves_drained
                && !self.rollback_quarantined_hwnds.contains(&hwnd)
                && !runtime.queue.has_any_for_hwnd(hwnd)
            {
                ownership.release_hwnd(hwnd);
            }
        }
        runtime.mark_native_sync_dirty();
    }

    fn dispatch_rollback_wave<FId>(
        &mut self,
        runtime: &mut DockRuntime,
        ownership: &mut DockOwnershipRegistry,
        rb_wave_index: usize,
        verify_identity: &mut FId,
        now: Instant,
    ) -> Vec<PendingMove>
    where
        FId: FnMut(&WindowIdentity) -> IdentityVerification,
    {
        self.phase = GroupTxPhase::RollingBack {
            rollback_wave_index: rb_wave_index,
        };
        self.pending_rollback_in_wave.clear();
        let mut dispatched = Vec::new();
        let Some(indices) = self.rollback_waves.get(rb_wave_index).cloned() else {
            return dispatched;
        };

        for idx in indices {
            let m = &self.mutated_participants[idx];
            match verify_identity(&m.identity) {
                IdentityVerification::Match => {}
                IdentityVerification::ConfirmedGoneOrReplaced => {
                    self.rollback_gone_hwnds.insert(m.hwnd);
                    ownership.release_hwnd(m.hwnd);
                    continue;
                }
                IdentityVerification::QueryFailure => {
                    self.rollback_had_failure = true;
                    self.rollback_quarantined_hwnds.insert(m.hwnd);
                    continue;
                }
            }

            let rb_tx_id = runtime.next_tx_id();
            let origin_visible = self
                .rollback_observed_rects
                .get(&m.hwnd)
                .copied()
                .unwrap_or(m.pre_tx_rect);
            let mv = PendingMove::new(
                rb_tx_id,
                m.hwnd,
                origin_visible,
                m.pre_tx_rect,
                m.pre_tx_rect,
                now,
                crate::core::dock::DEFAULT_MOVE_MAX_ATTEMPTS,
            )
            .with_kind(MoveKind::GroupRollback)
            .with_expected_state(
                Some(m.pre_tx_state.is_zoomed),
                Some(m.pre_tx_state.is_iconic),
                Some(m.pre_tx_state.is_topmost),
            )
            .with_layout_generation(self.key.layout_generation)
            .with_identity_epoch(m.identity_epoch)
            .with_cross_monitor(m.cross_monitor, now);

            runtime.transaction_identities.insert(
                (m.hwnd, m.identity_epoch),
                (m.id.clone(), m.identity.clone()),
            );

            self.pending_rollback_in_wave
                .insert(m.hwnd, (idx, rb_tx_id));
            if let Some(active_mv) = runtime.queue.enqueue(mv) {
                dispatched.push(active_mv.clone());
            }
        }

        dispatched
    }
}

// ---------------------------------------------------------------------------
// Production Worker Routing Helpers
// ---------------------------------------------------------------------------

/// Advance any active group transaction tracking `(hwnd, tx_id)` on verified move settlement.
///
/// Enforces `!clamped` and target-rect tolerance, verifies full 5-field identity before
/// dispatching any next wave or rollback wave, removes terminal transactions from
/// `runtime.active_group_transactions`, and returns any moves the worker must dispatch.
#[allow(clippy::too_many_arguments)]
pub fn advance_active_group_tx_on_settled<FId, FObs>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    hwnd: isize,
    tx_id: u64,
    landed: Rect,
    clamped: bool,
    verify_identity: FId,
    observe_rect: FObs,
    now: Instant,
) -> (bool, Vec<PendingMove>)
where
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
    FObs: FnMut(isize) -> Option<Rect>,
{
    let target_group = runtime
        .active_group_transactions
        .iter()
        .find(|(_, tx)| tx.tracks_move(hwnd, tx_id))
        .map(|(gid, _)| gid.clone());
    let Some(group_id) = target_group else {
        return (false, Vec::new());
    };
    let Some(mut tx) = runtime.active_group_transactions.remove(&group_id) else {
        return (false, Vec::new());
    };
    let outcome = tx.record_settled(
        runtime,
        ownership,
        hwnd,
        tx_id,
        landed,
        clamped,
        verify_identity,
        observe_rect,
        now,
    );
    let moves = match outcome {
        GroupTxStepOutcome::DispatchedNextWave { moves, .. }
        | GroupTxStepOutcome::RollbackDispatched { moves, .. } => moves,
        _ => Vec::new(),
    };
    if !tx.is_terminal() {
        runtime.active_group_transactions.insert(group_id, tx);
    }
    (true, moves)
}

/// Advance any active group transaction tracking `(failed_hwnd, tx_id)` on quarantine/cancellation.
#[allow(clippy::too_many_arguments)]
pub fn advance_active_group_tx_on_failed<FId, FObs>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    failed_hwnd: isize,
    tx_id: u64,
    is_gone: bool,
    is_quarantined: bool,
    verify_identity: FId,
    mut observe_rect: FObs,
    now: Instant,
) -> (bool, Vec<PendingMove>)
where
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
    FObs: FnMut(isize) -> Option<Rect>,
{
    let target_group = runtime
        .active_group_transactions
        .iter()
        .find(|(_, tx)| tx.tracks_move(failed_hwnd, tx_id))
        .map(|(gid, _)| gid.clone());
    let Some(group_id) = target_group else {
        return (false, Vec::new());
    };
    let Some(mut tx) = runtime.active_group_transactions.remove(&group_id) else {
        return (false, Vec::new());
    };

    let mut gone_set = HashSet::new();
    if is_gone {
        gone_set.insert(failed_hwnd);
    }
    let mut quarantined_set = HashSet::new();
    if is_quarantined {
        quarantined_set.insert(failed_hwnd);
    }
    let mut observed = HashMap::new();
    for m in &tx.mutated_participants {
        if let Some(r) = observe_rect(m.hwnd) {
            observed.insert(m.hwnd, r);
        }
    }
    if let Some(r) = observe_rect(failed_hwnd) {
        observed.insert(failed_hwnd, r);
    }

    let outcome = tx.record_failed(
        runtime,
        ownership,
        failed_hwnd,
        tx_id,
        &gone_set,
        &quarantined_set,
        &observed,
        verify_identity,
        now,
    );
    let moves = match outcome {
        GroupTxStepOutcome::RollbackDispatched { moves, .. } => moves,
        _ => Vec::new(),
    };
    if !tx.is_terminal() {
        runtime.active_group_transactions.insert(group_id, tx);
    }
    (true, moves)
}

/// Handle `IdentityGone` for any active group transaction currently awaiting `hwnd`.
pub fn handle_active_group_tx_on_identity_gone<FId, FObs>(
    runtime: &mut DockRuntime,
    ownership: &mut DockOwnershipRegistry,
    hwnd: isize,
    verify_identity: FId,
    observe_rect: FObs,
    now: Instant,
) -> (bool, Vec<PendingMove>)
where
    FId: FnMut(&WindowIdentity) -> IdentityVerification,
    FObs: FnMut(isize) -> Option<Rect>,
{
    let tx_id = runtime
        .active_group_transactions
        .values()
        .find_map(|tx| tx.active_tx_id_for_hwnd(hwnd));
    let Some(tx_id) = tx_id else {
        return (false, Vec::new());
    };
    advance_active_group_tx_on_failed(
        runtime,
        ownership,
        hwnd,
        tx_id,
        true,
        false,
        verify_identity,
        observe_rect,
        now,
    )
}
