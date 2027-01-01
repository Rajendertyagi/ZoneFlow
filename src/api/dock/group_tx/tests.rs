use super::*;
use crate::api::dock::relayout::plan_and_dispatch_relayout;
use crate::api::dock::{DockRuntime, DockSlotStatus, ManagedSlotRuntime};
use crate::api::state::Inner;
use crate::core::config::{
    AppAnchorConfig, AppAnchorMode, AppConfig, DockAnchorTargetSpec, DockConfig, DockLength,
    MakeRoomSplitPrecedence,
};
use crate::core::dock::{
    DockLayoutRequest, DockOwnerKey, DockOwnershipRegistry, DockReservationError, DockSide,
    MoveCompletion, MoveKind, ObservedWindowState, OccupiedRegion, PendingMove,
};
use crate::core::engine_core::Rect;
use crate::platform::win32::{IdentityVerification, WindowIdentity};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
    Rect { x, y, w, h }
}

fn ident(hwnd: isize) -> WindowIdentity {
    WindowIdentity {
        hwnd,
        pid: hwnd as u32,
        process_creation_time: 100,
        exe_path_normalized: format!("app_{hwnd}.exe"),
        class_name: "TestWindow".into(),
    }
}

fn make_anchor(id: &str, exe: &str, mode: AppAnchorMode) -> AppAnchorConfig {
    AppAnchorConfig {
        id: id.into(),
        name: id.into(),
        matcher: DockAnchorTargetSpec {
            exe_path: exe.into(),
            ..Default::default()
        },
        mode,
        split_precedence: MakeRoomSplitPrecedence::TopBottomFirst,
        min_target_width_px: 480,
        min_target_height_px: 320,
    }
}

#[test]
fn anchor_epoch_authority_isolated_across_applied_effective_matching_retry_reload_toggle() {
    let mut cfg = AppConfig::default();
    cfg.dock.enabled = true;
    cfg.dock
        .app_anchors
        .push(make_anchor("a1", "code.exe", AppAnchorMode::Observe));
    let mut inner = Inner::new(cfg);

    assert_eq!(inner.applied_dock_config().app_anchors.len(), 1);
    assert_eq!(
        inner.applied_dock_config().app_anchors[0].matcher.exe_path,
        "code.exe"
    );
    assert_eq!(
        inner.applied_dock_config().app_anchors[0].mode,
        AppAnchorMode::Observe
    );

    let mut next = DockConfig {
        enabled: true,
        ..Default::default()
    };
    next.app_anchors
        .push(make_anchor("a1", "idea.exe", AppAnchorMode::MakeRoom));
    next.app_anchors
        .push(make_anchor("a2", "wt.exe", AppAnchorMode::Observe));
    let ep1 = inner.begin_dock_apply_epoch(&next);
    assert_eq!(ep1, 1);

    let applied = inner.applied_dock_config();
    assert_eq!(applied.app_anchors.len(), 1);
    assert_eq!(applied.app_anchors[0].matcher.exe_path, "code.exe");
    assert_eq!(applied.app_anchors[0].mode, AppAnchorMode::Observe);
    assert_eq!(
        inner.effective_runtime_dock_config().app_anchors,
        applied.app_anchors
    );

    let matching = inner.matching_dock_config();
    assert_eq!(matching.app_anchors.len(), 2);
    assert!(matching
        .app_anchors
        .iter()
        .any(|a| a.id == "a1" && a.matcher.exe_path == "idea.exe"));
    assert!(matching.app_anchors.iter().any(|a| a.id == "a2"));

    inner
        .dock_runtime
        .update_pending_apply_anchor_tx_for_epoch("a1", ep1, 10);
    inner.dock_runtime.fail_pending_apply_anchor("a1", ep1, 10);
    assert_eq!(
        inner.applied_dock_config().app_anchors[0].matcher.exe_path,
        "code.exe"
    );

    let mut next2 = DockConfig {
        enabled: true,
        ..Default::default()
    };
    next2
        .app_anchors
        .push(make_anchor("a2", "wt.exe", AppAnchorMode::Observe));
    let ep2 = inner.begin_dock_apply_epoch(&next2);
    assert_eq!(ep2, 2);

    assert!(!inner.dock_runtime.settle_pending_apply_anchor("a2", ep1, 0));
    assert!(inner
        .matching_dock_config()
        .app_anchors
        .iter()
        .all(|a| a.id != "a1"));
    assert!(inner
        .applied_dock_config()
        .app_anchors
        .iter()
        .any(|a| a.id == "a1"));

    assert!(inner.dock_runtime.settle_pending_apply_anchor("a2", ep2, 0));
    assert!(inner
        .dock_runtime
        .settle_pending_apply_anchor_removal("a1", ep2, 0));
    let final_applied = inner.applied_dock_config();
    assert_eq!(final_applied.app_anchors.len(), 1);
    assert_eq!(final_applied.app_anchors[0].id, "a2");
}

#[test]
fn group_tx_dependency_waves_permitted_overlaps_and_cycle_rejection() {
    let p_a = GroupParticipantSpec {
        id: "a".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "a".into(),
            allow_overlap: false,
        },
        hwnd: 101,
        identity: ident(101),
        identity_epoch: 1,
        pre_tx_rect: rect(0, 0, 500, 500),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: rect(100, 0, 500, 500),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };
    let waves_self = build_dependency_waves(&[p_a]).expect("self overlap excluded");
    assert_eq!(waves_self, vec![vec![0]]);

    let target = GroupParticipantSpec {
        id: "anchor".into(),
        role: GroupParticipantRole::MakeRoomTarget {
            anchor_id: "anchor".into(),
        },
        hwnd: 201,
        identity: ident(201),
        identity_epoch: 1,
        pre_tx_rect: rect(0, 0, 1000, 800),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: Some(rect(0, 0, 1000, 800)),
        target_rect: rect(0, 0, 700, 800),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };
    let comp = GroupParticipantSpec {
        id: "comp".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "comp".into(),
            allow_overlap: false,
        },
        hwnd: 202,
        identity: ident(202),
        identity_epoch: 1,
        pre_tx_rect: rect(1100, 0, 300, 800),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: rect(700, 0, 300, 800),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };
    let waves = build_dependency_waves(&[target, comp]).expect("2-wave DAG");
    assert_eq!(waves, vec![vec![0], vec![1]]);

    let swap_a = GroupParticipantSpec {
        id: "swap_a".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "swap_a".into(),
            allow_overlap: false,
        },
        hwnd: 301,
        identity: ident(301),
        identity_epoch: 1,
        pre_tx_rect: rect(0, 0, 400, 400),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: rect(400, 0, 400, 400),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };
    let swap_b = GroupParticipantSpec {
        id: "swap_b".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "swap_b".into(),
            allow_overlap: false,
        },
        hwnd: 302,
        identity: ident(302),
        identity_epoch: 1,
        pre_tx_rect: rect(400, 0, 400, 400),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: rect(0, 0, 400, 400),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };
    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::new();
    let err = ActiveGroupTransaction::start(
        &mut rt,
        &mut own,
        GroupTxKey {
            group_id: "g_cycle".into(),
            topology_gen: 0,
            layout_generation: 1,
            apply_epoch: 0,
        },
        vec![swap_a.clone(), swap_b.clone()],
        &[],
        &[],
        None,
        None,
        |_| IdentityVerification::Match,
        Instant::now(),
    )
    .expect_err("swap cycle must be rejected at pre-flight");
    assert!(matches!(err, GroupTxPlanError::CycleConflict { .. }));
    assert!(own.is_empty());
    assert!(!rt.queue.has_any_pending());

    let mut ov_a = swap_a;
    let mut ov_b = swap_b;
    ov_a.role = GroupParticipantRole::Companion {
        slot_id: "swap_a".into(),
        allow_overlap: true,
    };
    ov_b.role = GroupParticipantRole::Companion {
        slot_id: "swap_b".into(),
        allow_overlap: true,
    };
    let waves_ov = build_dependency_waves(&[ov_a, ov_b]).expect("permitted overlap");
    assert_eq!(waves_ov, vec![vec![0, 1]]);
}

#[test]
fn bidirectional_screen_edge_and_relative_occupancy_blocks_before_dispatch() {
    let now = Instant::now();
    let raw = rect(0, 0, 1920, 1040);

    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::new();
    let screen_edge_occ = vec![OccupiedRegion {
        owner_id: "edge_left".into(),
        rect: rect(0, 0, 300, 1040),
        allow_overlap: false,
    }];
    let rel_p = GroupParticipantSpec {
        id: "rel_1".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "rel_1".into(),
            allow_overlap: false,
        },
        hwnd: 401,
        identity: ident(401),
        identity_epoch: 1,
        pre_tx_rect: rect(500, 100, 300, 400),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: rect(100, 100, 300, 400),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };
    let err = ActiveGroupTransaction::start(
        &mut rt,
        &mut own,
        GroupTxKey {
            group_id: "g1".into(),
            topology_gen: 0,
            layout_generation: 1,
            apply_epoch: 0,
        },
        vec![rel_p],
        &screen_edge_occ,
        &[],
        None,
        None,
        |_| IdentityVerification::Match,
        now,
    )
    .expect_err("relative overlapping screen edge must fail pre-flight");
    assert_eq!(
        err,
        GroupTxPlanError::OccupancyConflict {
            participant_id: "rel_1".into(),
            blocker_id: "edge_left".into(),
        }
    );
    assert!(own.is_empty());

    let mut slot_rt = ManagedSlotRuntime::new("edge_right", DockSide::Right, true);
    slot_rt.status = DockSlotStatus::Attached;
    slot_rt.attached_identity = Some(WindowIdentity {
        hwnd: 501,
        pid: 501,
        process_creation_time: 1,
        exe_path_normalized: "app.exe".into(),
        class_name: "Wnd".into(),
    });
    rt.slots.insert("edge_right".into(), slot_rt);
    rt.relative_occupancy.insert(
        "rel_right".into(),
        RelativeOccupancyEntry::committed("rel_right", rect(1500, 100, 400, 600), false, true),
    );
    let reqs = vec![DockLayoutRequest {
        slot_id: "edge_right".into(),
        side: DockSide::Right,
        requested_px: 350,
        min_px: 200,
        max_px: 600,
        gap_px: 0,
        reserve_space: true,
        is_percent: false,
        allow_min_size_expand: false,
    }];
    let gen_before = rt.layout_generation();
    let res = plan_and_dispatch_relayout(&mut rt, raw, &reqs, |_| rect(0, 0, 400, 400), now);
    assert_eq!(
        res,
        Err(DockReservationError::OverlappingDocks {
            first: rect(1570, 0, 350, 1040),
            second: rect(1500, 100, 400, 600),
        })
    );
    assert_eq!(rt.layout_generation(), gen_before);
    assert!(!rt.queue.has_any_pending());
}

#[test]
fn multi_monitor_occupancy_preserves_committed_while_inflight_and_promotes_on_commit() {
    let now = Instant::now();
    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::new();

    // Existing committed occupancy on secondary monitor (x = 2000..2400).
    let old_rect = rect(2000, 0, 400, 800);
    let new_rect = rect(2400, 0, 400, 800);
    rt.relative_occupancy.insert(
        "sec_comp".into(),
        RelativeOccupancyEntry::committed("sec_comp", old_rect, false, false),
    );

    let p = GroupParticipantSpec {
        id: "sec_comp".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "sec_comp".into(),
            allow_overlap: false,
        },
        hwnd: 777,
        identity: ident(777),
        identity_epoch: 1,
        pre_tx_rect: old_rect,
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: new_rect,
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: false,
    };

    let (mut tx, w0) = ActiveGroupTransaction::start(
        &mut rt,
        &mut own,
        GroupTxKey {
            group_id: "g_sec".into(),
            topology_gen: 0,
            layout_generation: 1,
            apply_epoch: 0,
        },
        vec![p],
        &[],
        &[],
        None,
        None,
        |_| IdentityVerification::Match,
        now,
    )
    .expect("start secondary monitor tx");

    // While in-flight: BOTH committed_rect (old_rect) and inflight_target_rect (new_rect)
    // must be protected across all_relative_occupied_regions (even on secondary monitor)!
    let entry = rt.relative_occupancy.get("sec_comp").expect("entry exists");
    assert_eq!(entry.committed_rect, Some(old_rect));
    assert_eq!(entry.inflight_target_rect, Some(new_rect));
    let all_occ = rt.all_relative_occupied_regions();
    assert!(all_occ.iter().any(|r| r.rect == old_rect));
    assert!(all_occ.iter().any(|r| r.rect == new_rect));

    // Verified commit promotes committed_rect -> new_rect and clears inflight_target_rect.
    let _ = rt
        .queue
        .finish_active(777, w0[0].tx_id, MoveCompletion::Settled, new_rect, now);
    let out = tx.record_settled(
        &mut rt,
        &mut own,
        777,
        w0[0].tx_id,
        new_rect,
        false,
        |_| IdentityVerification::Match,
        |_| Some(new_rect),
        now,
    );
    assert!(matches!(out, GroupTxStepOutcome::Committed { .. }));
    let entry_after = rt.relative_occupancy.get("sec_comp").expect("entry exists");
    assert_eq!(entry_after.committed_rect, Some(new_rect));
    assert_eq!(entry_after.inflight_target_rect, None);
}

#[test]
fn group_tx_enforces_generations_and_promotes_pending_anchor_on_commit() {
    let now = Instant::now();
    let mut cfg = AppConfig::default();
    cfg.dock.enabled = true;
    let mut inner = Inner::new(cfg);

    let mut next = DockConfig {
        enabled: true,
        ..Default::default()
    };
    next.app_anchors
        .push(make_anchor("a1", "code.exe", AppAnchorMode::MakeRoom));
    let ep1 = inner.begin_dock_apply_epoch(&next);
    assert_eq!(ep1, 1);
    assert!(inner.applied_dock_config().app_anchors.is_empty());

    let p = GroupParticipantSpec {
        id: "a1".into(),
        role: GroupParticipantRole::MakeRoomTarget {
            anchor_id: "a1".into(),
        },
        hwnd: 810,
        identity: ident(810),
        identity_epoch: 1,
        pre_tx_rect: rect(0, 0, 1000, 800),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: Some(rect(0, 0, 1000, 800)),
        target_rect: rect(0, 0, 700, 800),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };

    // Stale topology_gen rejected at pre-flight.
    let stale_err = ActiveGroupTransaction::start(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        GroupTxKey {
            group_id: "a1".into(),
            topology_gen: 99,
            layout_generation: 1,
            apply_epoch: ep1,
        },
        vec![p.clone()],
        &[],
        &[],
        None,
        None,
        |_| IdentityVerification::Match,
        now,
    )
    .expect_err("stale topology_gen must be rejected");
    assert_eq!(stale_err, GroupTxPlanError::StaleGeneration);

    // Current epoch + topology_gen succeeds and promotes pending anchor on verified commit!
    let cur_topo = inner.dock_runtime.topology_gen;
    let (mut tx, w0) = ActiveGroupTransaction::start(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        GroupTxKey {
            group_id: "a1".into(),
            topology_gen: cur_topo,
            layout_generation: 1,
            apply_epoch: ep1,
        },
        vec![p],
        &[],
        &[],
        None,
        None,
        |_| IdentityVerification::Match,
        now,
    )
    .expect("start current-epoch group tx");

    let _ = inner.dock_runtime.queue.finish_active(
        810,
        w0[0].tx_id,
        MoveCompletion::Settled,
        rect(0, 0, 700, 800),
        now,
    );
    let outcome = tx.record_settled(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        810,
        w0[0].tx_id,
        rect(0, 0, 700, 800),
        false,
        |_| IdentityVerification::Match,
        |_| Some(rect(0, 0, 700, 800)),
        now,
    );
    assert!(matches!(outcome, GroupTxStepOutcome::Committed { .. }));
    assert_eq!(inner.applied_dock_config().app_anchors.len(), 1);
    assert_eq!(inner.applied_dock_config().app_anchors[0].id, "a1");
}

#[test]
fn group_tx_aborts_cleanly_when_topology_or_apply_epoch_advances_mid_flight() {
    let now = Instant::now();
    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::new();

    let p = GroupParticipantSpec {
        id: "rel_a".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "rel_a".into(),
            allow_overlap: false,
        },
        hwnd: 820,
        identity: ident(820),
        identity_epoch: 1,
        pre_tx_rect: rect(0, 0, 300, 400),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: rect(400, 0, 300, 400),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };

    let (mut tx, w0) = ActiveGroupTransaction::start(
        &mut rt,
        &mut own,
        GroupTxKey {
            group_id: "g_stale".into(),
            topology_gen: 0,
            layout_generation: 1,
            apply_epoch: 0,
        },
        vec![p],
        &[],
        &[],
        None,
        None,
        |_| IdentityVerification::Match,
        now,
    )
    .expect("start tx");

    // Topology changes mid-flight!
    rt.topology_gen = 1;
    let _ = rt.queue.finish_active(
        820,
        w0[0].tx_id,
        MoveCompletion::Settled,
        rect(400, 0, 300, 400),
        now,
    );
    let outcome = tx.record_settled(
        &mut rt,
        &mut own,
        820,
        w0[0].tx_id,
        rect(400, 0, 300, 400),
        false,
        |_| IdentityVerification::Match,
        |_| Some(rect(400, 0, 300, 400)),
        now,
    );
    // Because hwnd 820 was already moved in Wave 0, superseding MUST roll it back
    // to its verified pre-tx rect before releasing ownership — never abandon moved windows.
    let rb_moves = match outcome {
        GroupTxStepOutcome::RollbackDispatched { moves, .. } => moves,
        other => {
            panic!("expected RollbackDispatched for already-moved superseded tx, got {other:?}")
        }
    };
    assert_eq!(rb_moves.len(), 1);
    assert_eq!(rb_moves[0].kind, MoveKind::GroupRollback);
    assert_eq!(rb_moves[0].desired_visible, rect(0, 0, 300, 400));
    assert!(own.is_dock_protected(820));

    let _ = rt.queue.finish_active(
        820,
        rb_moves[0].tx_id,
        MoveCompletion::Settled,
        rect(0, 0, 300, 400),
        now + Duration::from_millis(20),
    );
    let rb_done = tx.record_settled(
        &mut rt,
        &mut own,
        820,
        rb_moves[0].tx_id,
        rect(0, 0, 300, 400),
        false,
        |_| IdentityVerification::Match,
        |_| Some(rect(0, 0, 300, 400)),
        now + Duration::from_millis(20),
    );
    assert!(matches!(rb_done, GroupTxStepOutcome::RolledBack { .. }));
    assert_eq!(tx.phase, GroupTxPhase::RolledBack);
    assert!(!own.is_dock_protected(820));
    assert!(rt.relative_occupancy.is_empty());
}

#[test]
fn group_tx_multi_wave_partial_failure_rolls_back_all_mutated_in_dependency_order() {
    let t0 = Instant::now();
    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::new();

    let target = GroupParticipantSpec {
        id: "anchor".into(),
        role: GroupParticipantRole::MakeRoomTarget {
            anchor_id: "anchor".into(),
        },
        hwnd: 601,
        identity: ident(601),
        identity_epoch: 1,
        pre_tx_rect: rect(0, 0, 1000, 800),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: Some(rect(0, 0, 1000, 800)),
        target_rect: rect(0, 0, 700, 800),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };
    let comp = GroupParticipantSpec {
        id: "comp".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "comp".into(),
            allow_overlap: false,
        },
        hwnd: 602,
        identity: ident(602),
        identity_epoch: 1,
        pre_tx_rect: rect(1100, 0, 300, 800),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: rect(700, 0, 300, 800),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };

    let (mut tx, w0_moves) = ActiveGroupTransaction::start(
        &mut rt,
        &mut own,
        GroupTxKey {
            group_id: "g_rb".into(),
            topology_gen: 0,
            layout_generation: 1,
            apply_epoch: 0,
        },
        vec![target, comp],
        &[],
        &[],
        Some(rect(0, 0, 1000, 800)),
        Some(rect(0, 0, 1000, 800)),
        |_| IdentityVerification::Match,
        t0,
    )
    .expect("start 2-wave tx");
    assert_eq!(w0_moves.len(), 1);
    assert_eq!(w0_moves[0].hwnd, 601);

    let _ = rt.queue.finish_active(
        601,
        w0_moves[0].tx_id,
        MoveCompletion::Settled,
        rect(0, 0, 700, 800),
        t0 + Duration::from_millis(50),
    );
    let step1 = tx.record_settled(
        &mut rt,
        &mut own,
        601,
        w0_moves[0].tx_id,
        rect(0, 0, 700, 800),
        false,
        |_| IdentityVerification::Match,
        |_| Some(rect(0, 0, 700, 800)),
        t0 + Duration::from_millis(50),
    );
    let w1_tx_id = match step1 {
        GroupTxStepOutcome::DispatchedNextWave { wave_index, moves } => {
            assert_eq!(wave_index, 1);
            assert_eq!(moves.len(), 1);
            assert_eq!(moves[0].hwnd, 602);
            moves[0].tx_id
        }
        other => panic!("expected DispatchedNextWave, got {other:?}"),
    };

    let _ = rt.queue.finish_active(
        602,
        w1_tx_id,
        MoveCompletion::Settled,
        rect(650, 0, 350, 800),
        t0 + Duration::from_millis(120),
    );
    let mut observed = HashMap::new();
    observed.insert(601, rect(0, 0, 700, 800));
    observed.insert(602, rect(650, 0, 350, 800));
    let rb_step = tx.record_failed(
        &mut rt,
        &mut own,
        602,
        w1_tx_id,
        &HashSet::new(),
        &HashSet::new(),
        &observed,
        |_| IdentityVerification::Match,
        t0 + Duration::from_millis(120),
    );
    let rb0_tx = match rb_step {
        GroupTxStepOutcome::RollbackDispatched {
            rollback_wave_index,
            cycle_blocked_count,
            moves,
        } => {
            assert_eq!(rollback_wave_index, 0);
            assert_eq!(cycle_blocked_count, 0);
            assert_eq!(moves.len(), 1);
            assert_eq!(moves[0].hwnd, 602);
            assert_eq!(moves[0].kind, MoveKind::GroupRollback);
            assert_eq!(moves[0].desired_visible, rect(1100, 0, 300, 800));
            moves[0].tx_id
        }
        other => panic!("expected RollbackDispatched wave 0, got {other:?}"),
    };

    let _ = rt.queue.finish_active(
        602,
        rb0_tx,
        MoveCompletion::Settled,
        rect(1100, 0, 300, 800),
        t0 + Duration::from_millis(180),
    );
    let rb1_step = tx.record_settled(
        &mut rt,
        &mut own,
        602,
        rb0_tx,
        rect(1100, 0, 300, 800),
        false,
        |_| IdentityVerification::Match,
        |_| Some(rect(1100, 0, 300, 800)),
        t0 + Duration::from_millis(180),
    );
    let rb1_tx = match rb1_step {
        GroupTxStepOutcome::RollbackDispatched {
            rollback_wave_index,
            moves,
            ..
        } => {
            assert_eq!(rollback_wave_index, 1);
            assert_eq!(moves.len(), 1);
            assert_eq!(moves[0].hwnd, 601);
            assert_eq!(moves[0].desired_visible, rect(0, 0, 1000, 800));
            moves[0].tx_id
        }
        other => panic!("expected RollbackDispatched wave 1, got {other:?}"),
    };

    let _ = rt.queue.finish_active(
        601,
        rb1_tx,
        MoveCompletion::Settled,
        rect(0, 0, 1000, 800),
        t0 + Duration::from_millis(240),
    );
    let done = tx.record_settled(
        &mut rt,
        &mut own,
        601,
        rb1_tx,
        rect(0, 0, 1000, 800),
        false,
        |_| IdentityVerification::Match,
        |_| Some(rect(0, 0, 1000, 800)),
        t0 + Duration::from_millis(240),
    );
    assert!(matches!(done, GroupTxStepOutcome::RolledBack { .. }));
    assert_eq!(tx.phase, GroupTxPhase::RolledBack);
}

#[test]
fn rollback_cycle_quarantines_blocked_participants_instead_of_dispatching_overlap() {
    let t0 = Instant::now();
    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::new();

    // Two independent participants in Wave 0 whose current observed positions were externally
    // swapped into each other's pre_tx_rect -> rollback cycle!
    let p_a = GroupParticipantSpec {
        id: "a".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "a".into(),
            allow_overlap: false,
        },
        hwnd: 951,
        identity: ident(951),
        identity_epoch: 1,
        pre_tx_rect: rect(0, 0, 300, 300),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: rect(600, 0, 300, 300),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };
    let p_b = GroupParticipantSpec {
        id: "b".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "b".into(),
            allow_overlap: false,
        },
        hwnd: 952,
        identity: ident(952),
        identity_epoch: 1,
        pre_tx_rect: rect(300, 0, 300, 300),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: rect(900, 0, 300, 300),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };

    let (mut tx, w0) = ActiveGroupTransaction::start(
        &mut rt,
        &mut own,
        GroupTxKey {
            group_id: "g_rb_cycle".into(),
            topology_gen: 0,
            layout_generation: 1,
            apply_epoch: 0,
        },
        vec![p_a, p_b],
        &[],
        &[],
        None,
        None,
        |_| IdentityVerification::Match,
        t0,
    )
    .expect("start wave 0");
    assert_eq!(w0.len(), 2);

    // Observed positions form a cycle: 951 is at 952's pre_tx_rect, 952 is at 951's pre_tx_rect!
    let mut observed = HashMap::new();
    observed.insert(951, rect(300, 0, 300, 300));
    observed.insert(952, rect(0, 0, 300, 300));
    let _ = rt.queue.finish_active(
        952,
        w0[1].tx_id,
        MoveCompletion::Settled,
        rect(0, 0, 300, 300),
        t0,
    );

    // While sibling 951 is still in-flight in Wave 0, failure must drain before starting rollback!
    let draining = tx.record_failed(
        &mut rt,
        &mut own,
        952,
        w0[1].tx_id,
        &HashSet::new(),
        &HashSet::new(),
        &observed,
        |_| IdentityVerification::Match,
        t0,
    );
    assert!(matches!(
        draining,
        GroupTxStepOutcome::DrainingForRollback { .. }
    ));
    assert_eq!(tx.phase, GroupTxPhase::DrainingForRollback);

    // Once sibling 951 finishes, rollback waves are planned and detect the 2-window cycle.
    let _ = rt.queue.finish_active(
        951,
        w0[0].tx_id,
        MoveCompletion::Settled,
        rect(300, 0, 300, 300),
        t0,
    );
    let out = tx.record_settled(
        &mut rt,
        &mut own,
        951,
        w0[0].tx_id,
        rect(300, 0, 300, 300),
        false,
        |_| IdentityVerification::Match,
        |h| observed.get(&h).copied(),
        t0,
    );
    // Neither cyclic window is blindly dispatched into an obstructed rect; both stay quarantined
    // with ownership AND observed occupancy preserved.
    assert!(matches!(out, GroupTxStepOutcome::RolledBack { .. }));
    assert_eq!(tx.phase, GroupTxPhase::Failed);
    assert_eq!(tx.rollback_cycle_blocked_count, 2);
    assert!(own.is_dock_protected(951));
    assert!(own.is_dock_protected(952));
    assert_eq!(
        rt.relative_occupancy
            .get("a")
            .and_then(|e| e.quarantined_rect),
        Some(rect(300, 0, 300, 300))
    );
    assert_eq!(
        rt.relative_occupancy
            .get("b")
            .and_then(|e| e.quarantined_rect),
        Some(rect(0, 0, 300, 300))
    );
}

#[test]
fn coupled_make_room_shared_border_resize_valid_and_invalid_rollback() {
    use crate::core::config::{
        DockOffset, EdgeAlignment, EdgeRelation, EdgeSpan, RelativeDestination,
    };
    use crate::core::dock::MonitorInfo;

    let env_rect = rect(0, 0, 1200, 800);
    let solve_env = RelativeSolveEnv {
        monitors: vec![MonitorInfo {
            display_name: "\\\\.\\DISPLAY1".into(),
            work_area: rect(0, 0, 1920, 1040),
            monitor_rect: rect(0, 0, 1920, 1080),
            is_primary: true,
        }],
        primary_effective_work_area: Some(rect(0, 0, 1920, 1040)),
        occupied_regions: Vec::new(),
    };
    let comps = vec![MakeRoomCompanionInput {
        slot_id: "side_a".into(),
        geometry: RelativeGeometry::Edge {
            side: DockSide::Right,
            relation: EdgeRelation::Inside,
            thickness: DockLength::Px(300),
            span: EdgeSpan::Stretch,
            alignment: EdgeAlignment::Start,
            along_offset: DockOffset::Px(0),
            gap: DockLength::Px(0),
        },
        destination: RelativeDestination::AnchorMonitor,
        min_width_px: 200,
        min_height_px: 200,
    }];

    let (learned, sol) = plan_coupled_make_room_resize(
        "a1",
        env_rect,
        "side_a",
        rect(800, 0, 400, 800),
        MakeRoomSplitPrecedence::TopBottomFirst,
        480,
        320,
        &comps,
        &solve_env,
    )
    .expect("valid coupled resize");
    assert_eq!(learned, DockLength::Px(400));
    assert_eq!(sol.target_interior, rect(0, 0, 800, 800));
    assert_eq!(sol.companions[0].rect, rect(800, 0, 400, 800));

    let err = plan_coupled_make_room_resize(
        "a1",
        env_rect,
        "side_a",
        rect(400, 0, 800, 800),
        MakeRoomSplitPrecedence::TopBottomFirst,
        480,
        320,
        &comps,
        &solve_env,
    );
    assert!(err.is_err());
}

#[test]
fn visibility_follow_token_lifecycle_cancelling_minimize_and_manual_override() {
    let t0 = Instant::now();
    let mut rt = DockRuntime::new();
    let visible_rect = rect(100, 100, 300, 400);
    let iconic_rect = rect(-32000, -32000, 160, 28);

    let ignored =
        plan_minimize_follow(&mut rt, "c1", "a1", 1, 701, 1, visible_rect, true, true, t0);
    assert_eq!(ignored, VisibilityFollowAction::Ignored);
    assert!(!rt.visibility_tokens.contains_key("c1"));

    let min_tx = match plan_minimize_follow(
        &mut rt,
        "c1",
        "a1",
        1,
        701,
        1,
        visible_rect,
        false,
        true,
        t0,
    ) {
        VisibilityFollowAction::DispatchMinimize(mv) => {
            assert_eq!(mv.kind, MoveKind::MinimizeFollow);
            mv.tx_id
        }
        other => panic!("expected DispatchMinimize, got {other:?}"),
    };

    let cancel_act = on_anchor_visible_return(
        &mut rt,
        "c1",
        2,
        701,
        1,
        visible_rect,
        visible_rect,
        false,
        None,
        t0 + Duration::from_millis(15),
    );
    assert_eq!(
        cancel_act,
        VisibilityFollowAction::StateUpdated(VisibilityFollowState::CancellingMinimize {
            cancelled_tx_id: min_tx
        })
    );

    let _ = rt.queue.finish_active(
        701,
        min_tx,
        MoveCompletion::Settled,
        iconic_rect,
        t0 + Duration::from_millis(40),
    );
    let restore_tx = match on_companion_visibility_winevent(
        &mut rt,
        "c1",
        Some("a1"),
        701,
        1,
        ObservedWindowState::new(iconic_rect, false, true, false),
        visible_rect,
        None,
        t0 + Duration::from_millis(40),
    ) {
        VisibilityFollowAction::DispatchRestore(mv) => {
            assert_eq!(mv.kind, MoveKind::RestoreFollow);
            mv.tx_id
        }
        other => panic!("expected compensating DispatchRestore, got {other:?}"),
    };
    assert!(!rt.manual_visibility_overrides.contains_key("c1"));

    let cleared = on_visibility_move_settled(
        &mut rt,
        "c1",
        701,
        1,
        restore_tx,
        ObservedWindowState::new(visible_rect, false, false, false),
        visible_rect,
        None,
        t0 + Duration::from_millis(80),
    );
    assert_eq!(cleared, VisibilityFollowAction::Cleared);
    assert!(!rt.visibility_tokens.contains_key("c1"));

    let _ = rt.queue.finish_active(
        701,
        restore_tx,
        MoveCompletion::Settled,
        visible_rect,
        t0 + Duration::from_millis(80),
    );
    let min_tx2 = match plan_minimize_follow(
        &mut rt,
        "c1",
        "a1",
        3,
        701,
        1,
        visible_rect,
        false,
        true,
        t0 + Duration::from_millis(100),
    ) {
        VisibilityFollowAction::DispatchMinimize(mv) => mv.tx_id,
        other => panic!("expected DispatchMinimize, got {other:?}"),
    };
    let _ = rt.queue.finish_active(
        701,
        min_tx2,
        MoveCompletion::Settled,
        iconic_rect,
        t0 + Duration::from_millis(130),
    );
    assert_eq!(
        on_visibility_move_settled(
            &mut rt,
            "c1",
            701,
            1,
            min_tx2,
            ObservedWindowState::new(iconic_rect, false, true, false),
            visible_rect,
            None,
            t0 + Duration::from_millis(130),
        ),
        VisibilityFollowAction::StateUpdated(VisibilityFollowState::MinimizedByZoneFlow)
    );
    assert_eq!(collect_zoneflow_minimized_tokens(&rt).len(), 1);

    assert_eq!(
        on_companion_visibility_winevent(
            &mut rt,
            "c1",
            Some("a1"),
            701,
            1,
            ObservedWindowState::new(visible_rect, false, false, false),
            visible_rect,
            None,
            t0 + Duration::from_millis(200),
        ),
        VisibilityFollowAction::Cleared
    );
    assert_eq!(rt.manual_visibility_overrides.get("c1"), Some(&3));
}

#[test]
fn manual_companion_minimize_records_anchor_visibility_gen_and_blocks_minimize_follow() {
    let t0 = Instant::now();
    let mut rt = DockRuntime::new();
    let visible_rect = rect(700, 0, 300, 800);
    let iconic_rect = rect(-32000, -32000, 160, 28);

    // Anchor visibility generation is keyed by anchor_id ("anchor_ide"), NOT slot_id ("slot_term").
    rt.anchor_visibility_gens.insert("anchor_ide".into(), 5);

    let act = on_companion_visibility_winevent(
        &mut rt,
        "slot_term",
        Some("anchor_ide"),
        702,
        1,
        ObservedWindowState::new(iconic_rect, false, true, false),
        visible_rect,
        None,
        t0,
    );
    assert_eq!(act, VisibilityFollowAction::Cleared);
    assert_eq!(
        rt.manual_visibility_overrides.get("slot_term"),
        Some(&5),
        "manual minimize must record the anchor's visibility generation, not 0 from slot_id lookup"
    );

    // Even if observed visible later within the same anchor visibility generation,
    // plan_minimize_follow must honor the manual override and never mint a token.
    let follow = plan_minimize_follow(
        &mut rt,
        "slot_term",
        "anchor_ide",
        5,
        702,
        1,
        visible_rect,
        false,
        true,
        t0 + Duration::from_millis(20),
    );
    assert_eq!(follow, VisibilityFollowAction::Ignored);
    assert!(!rt.visibility_tokens.contains_key("slot_term"));
}

#[test]
fn independent_suspend_lock_topology_and_suspended_pending_verify_recovery() {
    let t0 = Instant::now();
    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::new();
    let _ = own.claim_tentative_owner(801, DockOwnerKey::Slot("s1".into()));

    let r1 = rect(0, 0, 400, 800);
    let r2 = rect(100, 0, 400, 800);
    let mv = PendingMove::new(1, 801, r1, r2, r2, t0, 3);
    assert!(rt.queue.enqueue(mv).is_some());

    rt.on_power_suspend();
    rt.on_session_lock();
    assert!(rt.is_dispatch_paused());

    let t_expired = t0 + Duration::from_secs(2);
    let suspended = rt.suspend_expired_moves_during_pause(t_expired);
    assert_eq!(suspended, vec![(801, 1)]);
    assert!(rt.queue.is_suspended_pending_verify(801));
    assert!(own.is_dock_protected(801));

    rt.on_power_resume_automatic(t_expired);
    assert!(!rt.system_suspended);
    assert!(rt.session_locked);
    assert!(rt.is_dispatch_paused());
    assert_eq!(rt.next_verify_at(), None);
    assert_eq!(
        rt.poll_topology_settle(t_expired + Duration::from_millis(500)),
        None
    );

    let t_unlock = t_expired + Duration::from_secs(1);
    rt.on_session_unlock(t_unlock);
    assert!(!rt.session_locked);
    assert!(rt.is_dispatch_paused());
    assert_eq!(
        rt.next_verify_at(),
        Some(t_unlock + Duration::from_millis(DEFAULT_TOPOLOGY_DEBOUNCE_MS))
    );

    let t_settle = t_unlock + Duration::from_millis(DEFAULT_TOPOLOGY_DEBOUNCE_MS);
    assert_eq!(rt.poll_topology_settle(t_settle), Some(1));
    assert!(!rt.is_dispatch_paused());
    assert_eq!(rt.next_verify_at(), None);

    let act = reconcile_suspended_move_after_resume(
        &mut rt.queue,
        &mut own,
        801,
        1,
        IdentityCheckOutcome::ConfirmedSame,
        Some(ObservedWindowState::rect_only(r1)),
        t_settle,
    );
    assert_eq!(
        act,
        SuspendedReconcileAction::ExtendedObservation {
            hwnd: 801,
            tx_id: 1
        }
    );
    assert!(own.is_dock_protected(801));

    rt.on_wts_registration_failed();
    assert!(rt.wts_session_notification_degraded);
    assert!(!rt.session_locked);
}

#[test]
fn rollback_uses_observed_origin_reverts_occupancy_and_releases_tentative_claims() {
    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::new();
    let now = Instant::now();

    own.claim_tentative_owner(901, DockOwnerKey::AnchorGroup("ide".into()))
        .unwrap();
    own.commit_owner(&DockOwnerKey::AnchorGroup("ide".into()));

    let pre_target = rect(0, 0, 1200, 900);
    let new_target = rect(300, 0, 900, 900);
    let pre_comp = rect(1300, 0, 300, 900);
    let new_comp = rect(0, 0, 300, 900);

    let participants = vec![
        GroupParticipantSpec {
            id: "ide".into(),
            role: GroupParticipantRole::MakeRoomTarget {
                anchor_id: "ide".into(),
            },
            hwnd: 901,
            identity: ident(901),
            identity_epoch: 1,
            pre_tx_rect: pre_target,
            pre_tx_state: PreTxWindowState::default(),
            original_state: None,
            pre_tx_accepted_envelope: Some(pre_target),
            target_rect: new_target,
            expected_topmost: None,
            cross_monitor: false,
            on_primary_monitor: true,
        },
        GroupParticipantSpec {
            id: "comp_left".into(),
            role: GroupParticipantRole::Companion {
                slot_id: "comp_left".into(),
                allow_overlap: false,
            },
            hwnd: 902,
            identity: ident(902),
            identity_epoch: 1,
            pre_tx_rect: pre_comp,
            pre_tx_state: PreTxWindowState::default(),
            original_state: None,
            pre_tx_accepted_envelope: None,
            target_rect: new_comp,
            expected_topmost: Some(true),
            cross_monitor: false,
            on_primary_monitor: true,
        },
    ];

    let (mut tx, w0) = ActiveGroupTransaction::start(
        &mut rt,
        &mut own,
        GroupTxKey {
            group_id: "ide".into(),
            topology_gen: 0,
            layout_generation: 1,
            apply_epoch: 0,
        },
        participants,
        &[],
        &[],
        Some(pre_target),
        Some(pre_target),
        |_| IdentityVerification::Match,
        now,
    )
    .unwrap();

    assert_eq!(w0.len(), 1);
    assert_eq!(w0[0].hwnd, 901);
    let _ = rt
        .queue
        .finish_active(901, w0[0].tx_id, MoveCompletion::Settled, new_target, now);
    let step = tx.record_settled(
        &mut rt,
        &mut own,
        901,
        w0[0].tx_id,
        new_target,
        false,
        |_| IdentityVerification::Match,
        |_| Some(new_target),
        now,
    );
    let GroupTxStepOutcome::DispatchedNextWave { moves: w1, .. } = step else {
        panic!("expected Wave 1 dispatch, got {step:?}");
    };
    assert_eq!(w1.len(), 1);
    assert_eq!(w1[0].hwnd, 902);
    assert!(rt.relative_occupancy.contains_key("comp_left"));
    assert!(own.is_dock_protected(902));

    let _ = rt.queue.finish_active(
        902,
        w1[0].tx_id,
        MoveCompletion::Settled,
        rect(50, 0, 300, 900),
        now,
    );
    let mut observed = HashMap::new();
    observed.insert(901, new_target);
    observed.insert(902, rect(50, 0, 300, 900));
    let rb = tx.record_failed(
        &mut rt,
        &mut own,
        902,
        w1[0].tx_id,
        &HashSet::new(),
        &HashSet::new(),
        &observed,
        |_| IdentityVerification::Match,
        now,
    );
    let GroupTxStepOutcome::RollbackDispatched { moves: rb0, .. } = rb else {
        panic!("expected RollbackDispatched, got {rb:?}");
    };
    assert_eq!(rb0.len(), 1);
    assert_eq!(rb0[0].hwnd, 902);
    assert_eq!(
        rb0[0].phase,
        crate::core::dock::MoveAttemptPhase::PendingApply {
            origin_visible: rect(50, 0, 300, 900)
        }
    );

    let _ = rt
        .queue
        .finish_active(902, rb0[0].tx_id, MoveCompletion::Settled, pre_comp, now);
    let rb1_step = tx.record_settled(
        &mut rt,
        &mut own,
        902,
        rb0[0].tx_id,
        pre_comp,
        false,
        |_| IdentityVerification::Match,
        |_| Some(pre_comp),
        now,
    );
    let GroupTxStepOutcome::RollbackDispatched { moves: rb1, .. } = rb1_step else {
        panic!("expected second rollback wave, got {rb1_step:?}");
    };
    assert_eq!(rb1[0].hwnd, 901);
    assert_eq!(
        rb1[0].phase,
        crate::core::dock::MoveAttemptPhase::PendingApply {
            origin_visible: new_target
        }
    );
    let _ = rt
        .queue
        .finish_active(901, rb1[0].tx_id, MoveCompletion::Settled, pre_target, now);
    let done = tx.record_settled(
        &mut rt,
        &mut own,
        901,
        rb1[0].tx_id,
        pre_target,
        false,
        |_| IdentityVerification::Match,
        |_| Some(pre_target),
        now,
    );
    assert!(matches!(done, GroupTxStepOutcome::RolledBack { .. }));
    assert_eq!(tx.phase, GroupTxPhase::RolledBack);

    assert!(!rt.relative_occupancy.contains_key("ide"));
    assert!(!rt.relative_occupancy.contains_key("comp_left"));
    assert!(!own.is_dock_protected(902));
    assert!(own.is_dock_protected(901));
}

#[test]
fn rollback_move_failure_preserves_quarantined_occupancy_and_drains_remaining_waves() {
    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::new();
    let now = Instant::now();

    let pre_target = rect(0, 0, 1200, 900);
    let new_target = rect(300, 0, 900, 900);
    let pre_comp = rect(1300, 0, 300, 900);
    let new_comp = rect(0, 0, 300, 900);

    let (mut tx, w0) = ActiveGroupTransaction::start(
        &mut rt,
        &mut own,
        GroupTxKey {
            group_id: "ide".into(),
            topology_gen: 0,
            layout_generation: 1,
            apply_epoch: 0,
        },
        vec![
            GroupParticipantSpec {
                id: "ide".into(),
                role: GroupParticipantRole::MakeRoomTarget {
                    anchor_id: "ide".into(),
                },
                hwnd: 911,
                identity: ident(911),
                identity_epoch: 1,
                pre_tx_rect: pre_target,
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                pre_tx_accepted_envelope: Some(pre_target),
                target_rect: new_target,
                expected_topmost: None,
                cross_monitor: false,
                on_primary_monitor: true,
            },
            GroupParticipantSpec {
                id: "comp_left".into(),
                role: GroupParticipantRole::Companion {
                    slot_id: "comp_left".into(),
                    allow_overlap: false,
                },
                hwnd: 912,
                identity: ident(912),
                identity_epoch: 1,
                pre_tx_rect: pre_comp,
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                pre_tx_accepted_envelope: None,
                target_rect: new_comp,
                expected_topmost: None,
                cross_monitor: false,
                on_primary_monitor: true,
            },
        ],
        &[],
        &[],
        None,
        None,
        |_| IdentityVerification::Match,
        now,
    )
    .unwrap();

    let _ = rt
        .queue
        .finish_active(911, w0[0].tx_id, MoveCompletion::Settled, new_target, now);
    let GroupTxStepOutcome::DispatchedNextWave { moves: w1, .. } = tx.record_settled(
        &mut rt,
        &mut own,
        911,
        w0[0].tx_id,
        new_target,
        false,
        |_| IdentityVerification::Match,
        |_| Some(new_target),
        now,
    ) else {
        panic!("expected Wave 1");
    };
    let _ = rt.queue.finish_active(
        912,
        w1[0].tx_id,
        MoveCompletion::Settled,
        rect(20, 0, 300, 900),
        now,
    );

    let mut observed = HashMap::new();
    observed.insert(911, new_target);
    observed.insert(912, rect(20, 0, 300, 900));
    let GroupTxStepOutcome::RollbackDispatched { moves: rb0, .. } = tx.record_failed(
        &mut rt,
        &mut own,
        912,
        w1[0].tx_id,
        &HashSet::new(),
        &HashSet::new(),
        &observed,
        |_| IdentityVerification::Match,
        now,
    ) else {
        panic!("expected Rollback Wave 0");
    };

    // Rollback Wave 0 (912) ITSELF fails and is quarantined: must NOT wedge,
    // AND must preserve quarantined occupancy for comp_left!
    let _ = rt.queue.finish_active(
        912,
        rb0[0].tx_id,
        MoveCompletion::Settled,
        rect(20, 0, 300, 900),
        now,
    );
    let mut quarantined = HashSet::new();
    quarantined.insert(912);
    let rb1_step = tx.record_failed(
        &mut rt,
        &mut own,
        912,
        rb0[0].tx_id,
        &HashSet::new(),
        &quarantined,
        &observed,
        |_| IdentityVerification::Match,
        now,
    );
    let GroupTxStepOutcome::RollbackDispatched { moves: rb1, .. } = rb1_step else {
        panic!("expected Rollback Wave 1 to still dispatch, got {rb1_step:?}");
    };
    assert_eq!(rb1[0].hwnd, 911);
    let _ = rt
        .queue
        .finish_active(911, rb1[0].tx_id, MoveCompletion::Settled, pre_target, now);
    let done = tx.record_settled(
        &mut rt,
        &mut own,
        911,
        rb1[0].tx_id,
        pre_target,
        false,
        |_| IdentityVerification::Match,
        |_| Some(pre_target),
        now,
    );
    assert!(matches!(done, GroupTxStepOutcome::RolledBack { .. }));
    assert_eq!(tx.phase, GroupTxPhase::Failed);

    // Quarantined 912 remains ownership-protected AND occupancy-protected at its observed rect!
    assert!(own.is_dock_protected(912));
    assert!(!own.is_dock_protected(911));
    assert!(!rt.relative_occupancy.contains_key("ide"));
    let q_entry = rt
        .relative_occupancy
        .get("comp_left")
        .expect("quarantined comp_left occupancy must be preserved");
    assert_eq!(q_entry.quarantined_rect, Some(rect(20, 0, 300, 900)));
    assert_eq!(q_entry.inflight_target_rect, None);
}

#[test]
fn group_tx_fail_closed_identity_verification_at_start_and_wave_transition() {
    let now = Instant::now();
    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::new();

    let target = GroupParticipantSpec {
        id: "anchor".into(),
        role: GroupParticipantRole::MakeRoomTarget {
            anchor_id: "anchor".into(),
        },
        hwnd: 961,
        identity: ident(961),
        identity_epoch: 1,
        pre_tx_rect: rect(0, 0, 1000, 800),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: Some(rect(0, 0, 1000, 800)),
        target_rect: rect(0, 0, 700, 800),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };
    let comp = GroupParticipantSpec {
        id: "comp".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "comp".into(),
            allow_overlap: false,
        },
        hwnd: 962,
        identity: ident(962),
        identity_epoch: 1,
        pre_tx_rect: rect(1100, 0, 300, 800),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: rect(700, 0, 300, 800),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };

    // 1. Identity mismatch at start -> fail-closed with zero claims or enqueued moves!
    let err = ActiveGroupTransaction::start(
        &mut rt,
        &mut own,
        GroupTxKey {
            group_id: "g_id".into(),
            topology_gen: 0,
            layout_generation: 1,
            apply_epoch: 0,
        },
        vec![target.clone(), comp.clone()],
        &[],
        &[],
        Some(rect(0, 0, 1000, 800)),
        Some(rect(0, 0, 1000, 800)),
        |id| {
            if id.hwnd == 962 {
                IdentityVerification::ConfirmedGoneOrReplaced
            } else {
                IdentityVerification::Match
            }
        },
        now,
    )
    .expect_err("identity mismatch must fail closed at start");
    assert_eq!(
        err,
        GroupTxPlanError::IdentityVerificationFailed {
            participant_id: "comp".into(),
        }
    );
    assert!(own.is_empty());
    assert!(!rt.queue.has_any_pending());
    assert!(rt.relative_occupancy.is_empty());

    // 2. Start succeeds when both match; Wave 0 settles, then 962 fails identity right before Wave 1!
    let (mut tx, w0) = ActiveGroupTransaction::start(
        &mut rt,
        &mut own,
        GroupTxKey {
            group_id: "g_id".into(),
            topology_gen: 0,
            layout_generation: 1,
            apply_epoch: 0,
        },
        vec![target, comp],
        &[],
        &[],
        Some(rect(0, 0, 1000, 800)),
        Some(rect(0, 0, 1000, 800)),
        |_| IdentityVerification::Match,
        now,
    )
    .expect("start succeeds when verified");
    assert!(rt.transaction_identities.contains_key(&(961, 1)));

    let _ = rt.queue.finish_active(
        961,
        w0[0].tx_id,
        MoveCompletion::Settled,
        rect(0, 0, 700, 800),
        now,
    );
    let step = tx.record_settled(
        &mut rt,
        &mut own,
        961,
        w0[0].tx_id,
        rect(0, 0, 700, 800),
        false,
        |id| {
            if id.hwnd == 962 {
                IdentityVerification::QueryFailure
            } else {
                IdentityVerification::Match
            }
        },
        |h| {
            if h == 961 {
                Some(rect(0, 0, 700, 800))
            } else {
                None
            }
        },
        now,
    );
    // Wave 1 (962) must NOT be dispatched; instead 961 rolls back via MoveKind::GroupRollback!
    match step {
        GroupTxStepOutcome::RollbackDispatched { moves, .. } => {
            assert_eq!(moves.len(), 1);
            assert_eq!(moves[0].hwnd, 961);
            assert_eq!(moves[0].kind, MoveKind::GroupRollback);
            assert_eq!(moves[0].desired_visible, rect(0, 0, 1000, 800));
        }
        other => panic!("expected RollbackDispatched on Wave 1 identity failure, got {other:?}"),
    }
}

#[test]
fn group_tx_drains_outstanding_siblings_before_starting_rollback() {
    let t0 = Instant::now();
    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::new();

    // Two independent siblings in Wave 0 (disjoint targets).
    let sib_a = GroupParticipantSpec {
        id: "sib_a".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "sib_a".into(),
            allow_overlap: false,
        },
        hwnd: 971,
        identity: ident(971),
        identity_epoch: 1,
        pre_tx_rect: rect(0, 0, 300, 300),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: rect(600, 0, 300, 300),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };
    let sib_b = GroupParticipantSpec {
        id: "sib_b".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "sib_b".into(),
            allow_overlap: false,
        },
        hwnd: 972,
        identity: ident(972),
        identity_epoch: 1,
        pre_tx_rect: rect(300, 0, 300, 300),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: rect(900, 0, 300, 300),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };

    let (mut tx, w0) = ActiveGroupTransaction::start(
        &mut rt,
        &mut own,
        GroupTxKey {
            group_id: "g_drain".into(),
            topology_gen: 0,
            layout_generation: 1,
            apply_epoch: 0,
        },
        vec![sib_a, sib_b],
        &[],
        &[],
        None,
        None,
        |_| IdentityVerification::Match,
        t0,
    )
    .expect("start 2-sibling wave 0");
    assert_eq!(w0.len(), 2);

    // Sibling A (971) fails while Sibling B (972) is still in-flight!
    let _ = rt.queue.finish_active(
        971,
        w0[0].tx_id,
        MoveCompletion::Settled,
        rect(50, 0, 300, 300),
        t0,
    );
    let mut observed = HashMap::new();
    observed.insert(971, rect(50, 0, 300, 300));
    observed.insert(972, rect(900, 0, 300, 300));
    let out1 = tx.record_failed(
        &mut rt,
        &mut own,
        971,
        w0[0].tx_id,
        &HashSet::new(),
        &HashSet::new(),
        &observed,
        |_| IdentityVerification::Match,
        t0,
    );
    assert!(matches!(
        out1,
        GroupTxStepOutcome::DrainingForRollback {
            remaining_in_wave: 1
        }
    ));
    assert_eq!(tx.phase, GroupTxPhase::DrainingForRollback);
    // Zero rollback moves dispatched yet — only 972's original Wave 0 move is still active!
    assert_eq!(rt.queue.active(971), None);
    assert_eq!(rt.queue.active(972).map(|m| m.tx_id), Some(w0[1].tx_id));

    // Once sibling B (972) finishes, rollback dispatches safely for both!
    let _ = rt.queue.finish_active(
        972,
        w0[1].tx_id,
        MoveCompletion::Settled,
        rect(900, 0, 300, 300),
        t0,
    );
    let out2 = tx.record_settled(
        &mut rt,
        &mut own,
        972,
        w0[1].tx_id,
        rect(900, 0, 300, 300),
        false,
        |_| IdentityVerification::Match,
        |h| observed.get(&h).copied(),
        t0,
    );
    match out2 {
        GroupTxStepOutcome::RollbackDispatched { moves, .. } => {
            assert!(!moves.is_empty());
            assert!(moves.iter().all(|m| m.kind == MoveKind::GroupRollback));
        }
        other => panic!("expected RollbackDispatched after sibling drain, got {other:?}"),
    }
}

#[test]
fn next_verify_at_does_not_spin_while_suspended_locked_or_topology_settling() {
    let t0 = Instant::now();
    let mut rt = DockRuntime::new();

    // Plant expired slot timers that would normally cause immediate wakeups.
    let mut slot = ManagedSlotRuntime::new("s1", DockSide::Left, true);
    slot.in_user_movesize = true;
    slot.next_movesize_probe_at = Some(t0 - Duration::from_secs(10));
    slot.startup_match_deadline = Some(t0 - Duration::from_secs(10));
    rt.slots.insert("s1".into(), slot);

    // Unpaused: expired timer surfaces immediately.
    assert!(rt.next_verify_at().is_some());

    // 1. Suspended with no active moves: MUST return None (zero CPU spin).
    rt.on_power_suspend();
    assert_eq!(rt.next_verify_at(), None);
    rt.system_suspended = false;

    // 2. Session locked with no active moves: MUST return None (zero CPU spin).
    rt.on_session_lock();
    assert_eq!(rt.next_verify_at(), None);
    rt.on_session_unlock(t0);

    // 3. Topology settling (armed by on_session_unlock): MUST return Some(settle_at),
    //    NOT the earlier expired slot timers!
    let expected_settle = rt
        .topology_settling
        .expect("on_session_unlock arms topology_settling")
        .settle_at;
    assert_eq!(rt.next_verify_at(), Some(expected_settle));
}

#[test]
fn in_flight_screen_edge_reservation_blocks_overlapping_relative_reconcile() {
    use crate::core::config::{
        AnchorMaximizePolicy, DockAnchorRef, DockConfig, DockLength, DockOffset, DockPlacement,
        DockSlotConfig, DockTargetSpec, EdgeAlignment, EdgeRelation, EdgeSpan, MonitorSelector,
        RelativeDestination, RelativeGeometry,
    };
    use crate::core::dock::{MonitorInfo, SlotDockReservation};

    let t0 = Instant::now();
    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::new();

    // Primary-monitor ScreenEdge slot is in-flight (not yet committed) on the left 300px strip.
    rt.in_flight_by_gen.insert(
        1,
        vec![SlotDockReservation {
            slot_id: "edge_left".into(),
            side: DockSide::Left,
            extent_px: 300,
            gap_px: 0,
        }],
    );

    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        monitor_rect: rect(0, 0, 1920, 1080),
        work_area: rect(0, 0, 1920, 1040),
        is_primary: true,
    }];

    let mut cfg = DockConfig {
        enabled: true,
        ..DockConfig::default()
    };
    cfg.slots.push(DockSlotConfig {
        id: "rel_overlap".into(),
        enabled: true,
        target: DockTargetSpec {
            exe_path: "tool.exe".into(),
            ..Default::default()
        },
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::Monitor {
                selector: MonitorSelector::Primary,
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Left,
                relation: EdgeRelation::Inside,
                thickness: DockLength::Px(250),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Start,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            hide_with_target: false,
            on_anchor_maximize: AnchorMaximizePolicy::default(),
            min_width_px: 120,
            min_height_px: 120,
        },
        ..DockSlotConfig::default()
    });

    // Pass full work_area (0,0,1920,1040) so only in_flight_by_gen blocks the left 300px strip.
    let moves = reconcile_relative_groups_for_config(
        &mut rt,
        &mut own,
        &cfg,
        0,
        &monitors,
        Some(rect(0, 0, 1920, 1040)),
        |_| None,
        |_| {
            Some(ResolvedRelativeWindow {
                identity: ident(8101),
                identity_epoch: 0,
                current_rect: rect(600, 100, 400, 400),
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| IdentityVerification::Match,
        t0,
    );
    assert!(
        moves.is_empty(),
        "in-flight ScreenEdge reservation must block overlapping Relative slot before dispatch"
    );
    assert!(rt.active_group_transactions.is_empty());
}

#[test]
fn make_room_persists_accepted_envelope_and_never_reshrinks_on_reapply() {
    use crate::core::config::{
        AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, DockAnchorRef, DockAnchorTargetSpec,
        DockConfig, DockLength, DockOffset, DockPlacement, DockSlotConfig, DockTargetSpec,
        EdgeAlignment, EdgeRelation, EdgeSpan, MakeRoomSplitPrecedence, RelativeDestination,
        RelativeGeometry,
    };
    use crate::core::dock::MonitorInfo;

    let t0 = Instant::now();
    let mut rt = DockRuntime::new();
    let mut own = DockOwnershipRegistry::new();

    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        monitor_rect: rect(0, 0, 1920, 1080),
        work_area: rect(0, 0, 1920, 1040),
        is_primary: true,
    }];

    let mut cfg = DockConfig {
        enabled: true,
        ..DockConfig::default()
    };
    cfg.app_anchors.push(AppAnchorConfig {
        id: "ide".into(),
        name: "IDE".into(),
        matcher: DockAnchorTargetSpec {
            exe_path: "code.exe".into(),
            ..Default::default()
        },
        mode: AppAnchorMode::MakeRoom,
        split_precedence: MakeRoomSplitPrecedence::LeftRightFirst,
        min_target_width_px: 300,
        min_target_height_px: 300,
    });
    cfg.slots.push(DockSlotConfig {
        id: "sidecar".into(),
        enabled: true,
        target: DockTargetSpec {
            exe_path: "term.exe".into(),
            ..Default::default()
        },
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "ide".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Inside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Start,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            hide_with_target: false,
            on_anchor_maximize: AnchorMaximizePolicy::default(),
            min_width_px: 120,
            min_height_px: 120,
        },
        auto_reattach: true,
        ..DockSlotConfig::default()
    });

    let outer_envelope = rect(100, 100, 1000, 800);
    let expected_interior = rect(100, 100, 700, 800);
    let expected_comp = rect(800, 100, 300, 800);

    // 1. Initial reconcile: identity_epoch == 0 auto-allocates distinct monotonic epochs.
    let w0 = reconcile_relative_groups_for_config(
        &mut rt,
        &mut own,
        &cfg,
        0,
        &monitors,
        Some(rect(0, 0, 1920, 1040)),
        |_| {
            Some(ResolvedRelativeWindow {
                identity: ident(8201),
                identity_epoch: 0,
                current_rect: outer_envelope,
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| {
            Some(ResolvedRelativeWindow {
                identity: ident(8202),
                identity_epoch: 0,
                current_rect: rect(1200, 100, 300, 800),
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| IdentityVerification::Match,
        t0,
    );
    assert_eq!(w0.len(), 1);
    assert_eq!(w0[0].hwnd, 8201);
    assert_eq!(w0[0].desired_visible, expected_interior);
    assert!(w0[0].identity_epoch > 0);
    let target_epoch = w0[0].identity_epoch;

    // Settle Wave 0 (target shrinks to 700x800) -> dispatches Wave 1 (companion).
    let _ = rt.queue.finish_active(
        8201,
        w0[0].tx_id,
        MoveCompletion::Settled,
        expected_interior,
        t0,
    );
    let (matched0, w1) = advance_active_group_tx_on_settled(
        &mut rt,
        &mut own,
        8201,
        w0[0].tx_id,
        expected_interior,
        false,
        |_| IdentityVerification::Match,
        |_| Some(expected_interior),
        t0,
    );
    assert!(matched0);
    assert_eq!(w1.len(), 1);
    assert_eq!(w1[0].hwnd, 8202);
    assert_ne!(
        w1[0].identity_epoch, target_epoch,
        "each participant must receive a distinct monotonic identity_epoch"
    );
    assert_eq!(w1[0].desired_visible, expected_comp);

    // Settle Wave 1 -> transaction commits and persists outer_envelope.
    let _ = rt.queue.finish_active(
        8202,
        w1[0].tx_id,
        MoveCompletion::Settled,
        expected_comp,
        t0,
    );
    let (matched1, more) = advance_active_group_tx_on_settled(
        &mut rt,
        &mut own,
        8202,
        w1[0].tx_id,
        expected_comp,
        false,
        |_| IdentityVerification::Match,
        |_| Some(expected_comp),
        t0,
    );
    assert!(matched1);
    assert!(more.is_empty());
    assert_eq!(
        rt.make_room_accepted_envelopes.get("ide"),
        Some(&outer_envelope)
    );

    // 2. Re-apply while live target rect is the already-shrunk 700x800 interior:
    //    MUST solve against persisted outer_envelope (1000x800), NOT re-shrink to 400x800!
    let re_moves = reconcile_relative_groups_for_config(
        &mut rt,
        &mut own,
        &cfg,
        0,
        &monitors,
        Some(rect(0, 0, 1920, 1040)),
        |_| {
            Some(ResolvedRelativeWindow {
                identity: ident(8201),
                identity_epoch: 0,
                current_rect: expected_interior,
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| {
            Some(ResolvedRelativeWindow {
                identity: ident(8202),
                identity_epoch: 0,
                current_rect: expected_comp,
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| IdentityVerification::Match,
        t0,
    );
    let target_mv = re_moves
        .iter()
        .find(|m| m.hwnd == 8201)
        .expect("target move dispatched");
    assert_eq!(
        target_mv.desired_visible, expected_interior,
        "re-applying must keep 700x800 interior from persisted 1000x800 envelope, never re-shrink to 400x800"
    );
}

#[test]
fn native_mutation_gate_blocks_group_claim_atomically_without_partial_ownership() {
    use crate::core::config::{
        AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, DockAnchorRef, DockAnchorTargetSpec,
        DockConfig, DockLength, DockOffset, DockPlacement, DockSlotConfig, DockTargetSpec,
        EdgeAlignment, EdgeRelation, EdgeSpan, MakeRoomSplitPrecedence, RelativeDestination,
        RelativeGeometry,
    };
    use crate::core::dock::MonitorInfo;

    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();
    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        monitor_rect: rect(0, 0, 1920, 1080),
        work_area: rect(0, 0, 1920, 1040),
        is_primary: true,
    }];

    let mut dock = DockConfig {
        enabled: true,
        ..DockConfig::default()
    };
    dock.app_anchors.push(AppAnchorConfig {
        id: "anchor_native_gate".into(),
        name: "Editor".into(),
        matcher: DockAnchorTargetSpec {
            exe_path: "editor.exe".into(),
            ..Default::default()
        },
        mode: AppAnchorMode::MakeRoom,
        split_precedence: MakeRoomSplitPrecedence::LeftRightFirst,
        min_target_width_px: 400,
        min_target_height_px: 300,
    });
    dock.slots.push(DockSlotConfig {
        id: "comp_native_gate".into(),
        enabled: true,
        target: DockTargetSpec {
            exe_path: "chat.exe".into(),
            ..Default::default()
        },
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "anchor_native_gate".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Inside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Start,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            hide_with_target: false,
            on_anchor_maximize: AnchorMaximizePolicy::default(),
            min_width_px: 200,
            min_height_px: 200,
        },
        ..DockSlotConfig::default()
    });

    // Simulate a native mutation already in progress on the companion HWND (8302):
    // anchor (8301) passes the native gate, companion (8302) fails.
    let moves = reconcile_relative_groups_for_config_with_native_gate(
        &mut runtime,
        &mut ownership,
        &dock,
        1,
        &monitors,
        Some(rect(0, 0, 1920, 1040)),
        |_| {
            Some(ResolvedRelativeWindow {
                identity: ident(8301),
                identity_epoch: 0,
                current_rect: rect(0, 0, 1000, 800),
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| {
            Some(ResolvedRelativeWindow {
                identity: ident(8302),
                identity_epoch: 0,
                current_rect: rect(1200, 100, 300, 800),
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| IdentityVerification::Match,
        |hwnd| hwnd != 8302,
        t0,
    );

    assert!(
        moves.is_empty(),
        "group dispatch must abort when native mutation gate rejects any participant"
    );
    assert!(runtime.active_group_transactions.is_empty());
    assert!(
        !ownership.is_dock_protected(8301) && !ownership.is_dock_protected(8302),
        "tentative ownership claims must roll back atomically on native gate conflict"
    );
}

#[test]
fn superseded_group_tx_drains_siblings_before_releasing_ownership() {
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();
    runtime.apply_epoch = 1;

    let sib_a = GroupParticipantSpec {
        id: "slot_sup_a".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "slot_sup_a".into(),
            allow_overlap: false,
        },
        hwnd: 8401,
        identity: ident(8401),
        identity_epoch: 1,
        pre_tx_rect: rect(0, 0, 300, 300),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: rect(600, 0, 300, 300),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };
    let sib_b = GroupParticipantSpec {
        id: "slot_sup_b".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "slot_sup_b".into(),
            allow_overlap: false,
        },
        hwnd: 8402,
        identity: ident(8402),
        identity_epoch: 1,
        pre_tx_rect: rect(300, 0, 300, 300),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: rect(900, 0, 300, 300),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };

    let key = GroupTxKey {
        group_id: "sup_group".into(),
        topology_gen: runtime.topology_gen,
        layout_generation: 0,
        apply_epoch: 1,
    };
    let (mut tx, wave0) = ActiveGroupTransaction::start(
        &mut runtime,
        &mut ownership,
        key,
        vec![sib_a, sib_b],
        &[],
        &[],
        None,
        None,
        |_| IdentityVerification::Match,
        t0,
    )
    .expect("both non-overlapping siblings start in Wave 0");
    assert_eq!(wave0.len(), 2);
    let tx_a = wave0.iter().find(|m| m.hwnd == 8401).unwrap().tx_id;
    let tx_b = wave0.iter().find(|m| m.hwnd == 8402).unwrap().tx_id;

    // Supersede the Apply epoch while both sibling moves are still active in PendingMoveQueue.
    runtime.apply_epoch = 2;

    // Sibling A finishes in queue and settles in tx; Sibling B is STILL active in queue.
    let _ = runtime
        .queue
        .clear_if_identity_gone_scoped(8401, tx_a, 1, false);
    let out_a = tx.record_settled(
        &mut runtime,
        &mut ownership,
        8401,
        tx_a,
        rect(600, 0, 300, 300),
        false,
        |_| IdentityVerification::Match,
        |_| None,
        t0 + Duration::from_millis(20),
    );
    assert_eq!(
        out_a,
        GroupTxStepOutcome::DrainingForRollback {
            remaining_in_wave: 1,
        },
        "superseded tx must drain unresolved siblings before aborting"
    );
    assert!(
        ownership.is_dock_protected(8401) && ownership.is_dock_protected(8402),
        "ownership must NOT be released while sibling 8402 is still unresolved"
    );

    // Sibling B now finishes in queue and settles in tx -> safe to abort and release ownership.
    let _ = runtime
        .queue
        .clear_if_identity_gone_scoped(8402, tx_b, 1, false);
    let out_b = tx.record_settled(
        &mut runtime,
        &mut ownership,
        8402,
        tx_b,
        rect(900, 0, 300, 300),
        false,
        |_| IdentityVerification::Match,
        |_| None,
        t0 + Duration::from_millis(40),
    );
    // Because both siblings already moved, draining MUST dispatch GroupRollback before
    // releasing ownership — never abandon already-moved windows on supersede!
    let rb_moves = match out_b {
        GroupTxStepOutcome::RollbackDispatched { moves, .. } => moves,
        other => panic!("expected RollbackDispatched after final sibling drained, got {other:?}"),
    };
    assert_eq!(rb_moves.len(), 2);
    assert!(
        ownership.is_dock_protected(8401) && ownership.is_dock_protected(8402),
        "ownership must remain protected while superseded rollback moves are in-flight"
    );
    for (i, mv) in rb_moves.iter().enumerate() {
        let _ = runtime
            .queue
            .clear_if_identity_gone_scoped(mv.hwnd, mv.tx_id, 1, false);
        let res = tx.record_settled(
            &mut runtime,
            &mut ownership,
            mv.hwnd,
            mv.tx_id,
            mv.desired_visible,
            false,
            |_| IdentityVerification::Match,
            |_| None,
            t0 + Duration::from_millis(60 + i as u64 * 10),
        );
        if i + 1 == rb_moves.len() {
            assert!(matches!(res, GroupTxStepOutcome::RolledBack { .. }));
        }
    }
    assert!(
        !ownership.is_dock_protected(8401) && !ownership.is_dock_protected(8402),
        "tentative ownership must be released only once superseded rollback completes"
    );
}

#[test]
fn observe_anchor_promotes_on_commit_and_fails_on_rollback() {
    use crate::core::config::{
        AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, AppConfig, DockAnchorRef,
        DockAnchorTargetSpec, DockConfig, DockLength, DockOffset, DockPlacement, DockSlotConfig,
        DockTargetSpec, EdgeAlignment, EdgeRelation, EdgeSpan, MakeRoomSplitPrecedence,
        RelativeDestination, RelativeGeometry,
    };
    use crate::core::dock::MonitorInfo;

    let mut inner = crate::api::state::Inner::new(AppConfig::default());
    let t0 = Instant::now();
    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        monitor_rect: rect(0, 0, 1920, 1080),
        work_area: rect(0, 0, 1920, 1040),
        is_primary: true,
    }];

    let mut dock = DockConfig {
        enabled: true,
        ..DockConfig::default()
    };
    let observe_anchor = AppAnchorConfig {
        id: "anchor_obs".into(),
        name: "Browser".into(),
        matcher: DockAnchorTargetSpec {
            exe_path: "browser.exe".into(),
            ..Default::default()
        },
        mode: AppAnchorMode::Observe,
        split_precedence: MakeRoomSplitPrecedence::LeftRightFirst,
        min_target_width_px: 400,
        min_target_height_px: 300,
    };
    dock.app_anchors.push(observe_anchor.clone());
    dock.slots.push(DockSlotConfig {
        id: "comp_obs".into(),
        enabled: true,
        target: DockTargetSpec {
            exe_path: "notes.exe".into(),
            ..Default::default()
        },
        placement: DockPlacement::Relative {
            anchor: DockAnchorRef::App {
                anchor_id: "anchor_obs".into(),
            },
            geometry: RelativeGeometry::Edge {
                side: DockSide::Right,
                relation: EdgeRelation::Outside,
                thickness: DockLength::Px(300),
                span: EdgeSpan::Stretch,
                alignment: EdgeAlignment::Start,
                along_offset: DockOffset::Px(0),
                gap: DockLength::Px(0),
            },
            destination: RelativeDestination::AnchorMonitor,
            hide_with_target: false,
            on_anchor_maximize: AnchorMaximizePolicy::default(),
            min_width_px: 200,
            min_height_px: 200,
        },
        ..DockSlotConfig::default()
    });

    let epoch1 = inner.begin_dock_apply_epoch(&dock);
    let moves = reconcile_relative_groups_for_config(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        &dock,
        epoch1,
        &monitors,
        Some(rect(0, 0, 1920, 1040)),
        |_| {
            Some(ResolvedRelativeWindow {
                identity: ident(8501),
                identity_epoch: 0,
                current_rect: rect(100, 100, 800, 600),
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| {
            Some(ResolvedRelativeWindow {
                identity: ident(8502),
                identity_epoch: 0,
                current_rect: rect(1200, 100, 300, 600),
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| IdentityVerification::Match,
        t0,
    );
    assert_eq!(moves.len(), 1);
    assert!(
        !inner
            .dock_runtime
            .applied_dock_anchors
            .contains_key("anchor_obs"),
        "Observe anchor must not promote before companion settles"
    );

    let comp_mv = &moves[0];
    let _ = inner.dock_runtime.queue.clear_if_identity_gone_scoped(
        comp_mv.hwnd,
        comp_mv.tx_id,
        comp_mv.identity_epoch,
        false,
    );
    let (_, next) = advance_active_group_tx_on_settled(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        comp_mv.hwnd,
        comp_mv.tx_id,
        comp_mv.desired_visible,
        false,
        |_| IdentityVerification::Match,
        |_| None,
        t0 + Duration::from_millis(20),
    );
    assert!(next.is_empty());
    assert_eq!(
        inner.dock_runtime.applied_dock_anchors.get("anchor_obs"),
        Some(&observe_anchor),
        "Observe anchor must promote into applied_dock_anchors on group commit"
    );
    assert!(inner
        .dock_runtime
        .applied_dock_slots
        .contains_key("comp_obs"));
}

#[test]
fn rollback_preserves_complete_pre_tx_window_state_not_target_topmost() {
    let mut runtime = DockRuntime::new();
    let mut ownership = DockOwnershipRegistry::new();
    let t0 = Instant::now();

    // Wave 0 participant was originally maximized and NOT topmost, while its forward target
    // requests `always_on_top = Some(true)`. Wave 1 fails -> rollback must restore
    // `expected_zoomed = Some(true)` and `expected_topmost = Some(false)`.
    let wave0_p = GroupParticipantSpec {
        id: "comp_w0".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "comp_w0".into(),
            allow_overlap: false,
        },
        hwnd: 8601,
        identity: ident(8601),
        identity_epoch: 1,
        pre_tx_rect: rect(0, 0, 1000, 800),
        pre_tx_state: PreTxWindowState {
            is_zoomed: true,
            is_iconic: false,
            is_topmost: false,
        },
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: rect(0, 0, 700, 800),
        expected_topmost: Some(true),
        cross_monitor: false,
        on_primary_monitor: true,
    };
    let wave1_p = GroupParticipantSpec {
        id: "comp_w1".into(),
        role: GroupParticipantRole::Companion {
            slot_id: "comp_w1".into(),
            allow_overlap: false,
        },
        hwnd: 8602,
        identity: ident(8602),
        identity_epoch: 1,
        pre_tx_rect: rect(1100, 0, 300, 800),
        pre_tx_state: PreTxWindowState::default(),
        original_state: None,
        pre_tx_accepted_envelope: None,
        target_rect: rect(700, 0, 300, 800),
        expected_topmost: None,
        cross_monitor: false,
        on_primary_monitor: true,
    };

    let key = GroupTxKey {
        group_id: "rb_state_group".into(),
        topology_gen: runtime.topology_gen,
        layout_generation: 0,
        apply_epoch: 0,
    };
    let (mut tx, w0_moves) = ActiveGroupTransaction::start(
        &mut runtime,
        &mut ownership,
        key,
        vec![wave0_p, wave1_p],
        &[],
        &[],
        None,
        None,
        |_| IdentityVerification::Match,
        t0,
    )
    .expect("2-wave group starts");
    assert_eq!(w0_moves.len(), 1);
    let w0_tx_id = w0_moves[0].tx_id;
    let _ = runtime
        .queue
        .clear_if_identity_gone_scoped(8601, w0_tx_id, 1, false);

    let out1 = tx.record_settled(
        &mut runtime,
        &mut ownership,
        8601,
        w0_tx_id,
        rect(0, 0, 700, 800),
        false,
        |_| IdentityVerification::Match,
        |_| None,
        t0 + Duration::from_millis(20),
    );
    let w1_moves = match out1 {
        GroupTxStepOutcome::DispatchedNextWave { moves, .. } => moves,
        other => panic!("expected DispatchedNextWave, got {other:?}"),
    };
    let w1_tx_id = w1_moves[0].tx_id;
    let _ = runtime
        .queue
        .clear_if_identity_gone_scoped(8602, w1_tx_id, 1, false);

    let mut obs = HashMap::new();
    obs.insert(8601, rect(0, 0, 700, 800));
    let out_rb = tx.record_failed(
        &mut runtime,
        &mut ownership,
        8602,
        w1_tx_id,
        &HashSet::new(),
        &HashSet::from([8602]),
        &obs,
        |_| IdentityVerification::Match,
        t0 + Duration::from_millis(40),
    );
    let rb_moves = match out_rb {
        GroupTxStepOutcome::RollbackDispatched { moves, .. } => moves,
        other => panic!("expected RollbackDispatched, got {other:?}"),
    };
    assert_eq!(rb_moves.len(), 1);
    let rb = &rb_moves[0];
    assert_eq!(rb.kind, MoveKind::GroupRollback);
    assert_eq!(
        rb.expected_zoomed,
        Some(true),
        "rollback must restore pre-tx maximized state"
    );
    assert_eq!(
        rb.expected_iconic,
        Some(false),
        "rollback must restore pre-tx iconic state"
    );
    assert_eq!(
        rb.expected_topmost,
        Some(false),
        "rollback must restore pre-tx topmost state (false), NOT forward target's Some(true)"
    );
}

#[test]
fn detach_relative_binding_verifies_identity_before_dispatch() {
    use crate::api::dock::coordinator::detach_relative_binding;
    use crate::api::dock::RelativeBinding;
    use crate::core::config::{DockConfig, DockSlotConfig, DockTargetSpec};
    use crate::core::dock::DockOwnerKey;
    use crate::platform::win32::OriginalWindowState;

    let mut inner = crate::api::state::Inner::new(crate::core::config::AppConfig::default());
    let t0 = Instant::now();

    // Case 1: ConfirmedGoneOrReplaced must NEVER dispatch a move to a recycled HWND;
    // it cleans up the binding, releases ownership, and settles pending removal.
    let dock_with = DockConfig {
        enabled: true,
        slots: vec![DockSlotConfig {
            id: "rel_gone".into(),
            enabled: true,
            target: DockTargetSpec {
                exe_path: "gone.exe".into(),
                ..Default::default()
            },
            ..DockSlotConfig::default()
        }],
        ..DockConfig::default()
    };
    inner
        .dock_runtime
        .applied_dock_slots
        .insert("rel_gone".into(), dock_with.slots[0].clone());
    let gone_id = ident(8701);
    let gone_epoch = inner.dock_runtime.next_identity_epoch();
    inner.dock_runtime.capture_original_state_once(
        8701,
        gone_epoch,
        OriginalWindowState::from_visible_rect(rect(10, 10, 400, 400), false, false, false),
    );
    inner
        .dock_ownership
        .claim_tentative_owner(8701, DockOwnerKey::Slot("rel_gone".into()))
        .unwrap();
    inner.dock_runtime.relative_bindings.insert(
        "rel_gone".into(),
        RelativeBinding {
            owner_key: DockOwnerKey::Slot("rel_gone".into()),
            hwnd: 8701,
            identity_epoch: gone_epoch,
            identity: gone_id,
        },
    );
    let empty_dock = DockConfig {
        enabled: true,
        ..DockConfig::default()
    };
    let epoch = inner.begin_dock_apply_epoch(&empty_dock);
    let dispatched_gone = detach_relative_binding(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        "rel_gone",
        rect(600, 0, 300, 400),
        epoch,
        |_| IdentityVerification::ConfirmedGoneOrReplaced,
        t0,
    );
    assert!(
        dispatched_gone.is_none(),
        "ConfirmedGoneOrReplaced must never dispatch a restore move"
    );
    assert!(inner.dock_runtime.queue.active(8701).is_none());
    assert!(!inner
        .dock_runtime
        .relative_bindings
        .contains_key("rel_gone"));
    assert!(!inner.dock_ownership.is_dock_protected(8701));
    assert!(!inner
        .dock_runtime
        .applied_dock_slots
        .contains_key("rel_gone"));

    // Case 2: QueryFailure must NOT dispatch a blind Win32 write immediately,
    // while enqueuing DetachRestore so `step_verifications` owns retrying identity verification.
    let qf_id = ident(8702);
    let qf_epoch = inner.dock_runtime.next_identity_epoch();
    inner.dock_runtime.capture_original_state_once(
        8702,
        qf_epoch,
        OriginalWindowState::from_visible_rect(rect(20, 20, 400, 400), false, false, false),
    );
    inner
        .dock_ownership
        .claim_tentative_owner(8702, DockOwnerKey::Slot("rel_qf".into()))
        .unwrap();
    inner.dock_runtime.relative_bindings.insert(
        "rel_qf".into(),
        RelativeBinding {
            owner_key: DockOwnerKey::Slot("rel_qf".into()),
            hwnd: 8702,
            identity_epoch: qf_epoch,
            identity: qf_id,
        },
    );
    let dispatched_qf = detach_relative_binding(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        "rel_qf",
        rect(700, 0, 300, 400),
        0,
        |_| IdentityVerification::QueryFailure,
        t0,
    );
    assert!(
        dispatched_qf.is_none(),
        "QueryFailure must defer Win32 dispatch until identity verifies"
    );
    assert!(
        inner.dock_runtime.queue.active(8702).is_some(),
        "QueryFailure must still enqueue DetachRestore for step_verifications retry"
    );
    assert!(inner.dock_ownership.is_dock_protected(8702));
}

#[test]
fn relative_target_change_restores_previous_window_before_rebinding() {
    use crate::api::dock::coordinator::{detach_relative_binding, step_verifications};
    use crate::api::dock::RelativeBinding;
    use crate::core::config::{
        AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, AppConfig, DockAnchorRef,
        DockAnchorTargetSpec, DockConfig, DockLength, DockOffset, DockPlacement, DockSlotConfig,
        DockTargetSpec, EdgeAlignment, EdgeRelation, EdgeSpan, MakeRoomSplitPrecedence,
        RelativeDestination, RelativeGeometry,
    };
    use crate::core::dock::{DockOwnerKey, MonitorInfo, ObservedWindowState};
    use crate::platform::win32::OriginalWindowState;

    let mut inner = crate::api::state::Inner::new(AppConfig::default());
    let t0 = Instant::now();
    let raw = rect(0, 0, 1920, 1040);
    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        monitor_rect: rect(0, 0, 1920, 1080),
        work_area: raw,
        is_primary: true,
    }];

    // Existing committed Relative binding for slot `comp_swap` -> old hwnd 8801.
    let old_orig = rect(50, 50, 320, 420);
    let old_epoch = inner.dock_runtime.next_identity_epoch();
    inner.dock_runtime.capture_original_state_once(
        8801,
        old_epoch,
        OriginalWindowState::from_visible_rect(old_orig, false, false, false),
    );
    inner
        .dock_ownership
        .claim_tentative_owner(8801, DockOwnerKey::Slot("comp_swap".into()))
        .unwrap();
    inner
        .dock_ownership
        .commit_owner(&DockOwnerKey::Slot("comp_swap".into()));
    inner.dock_runtime.relative_bindings.insert(
        "comp_swap".into(),
        RelativeBinding {
            owner_key: DockOwnerKey::Slot("comp_swap".into()),
            hwnd: 8801,
            identity_epoch: old_epoch,
            identity: ident(8801),
        },
    );

    // Step 1b detaches old window 8801 via verified DetachRestore before rebinding to new hwnd 8802.
    let detach_mv = detach_relative_binding(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        "comp_swap",
        rect(700, 0, 300, 800),
        0,
        |_| IdentityVerification::Match,
        t0,
    )
    .expect("old window must enqueue DetachRestore");
    assert_eq!(detach_mv.desired_visible, old_orig);

    let dock_new = DockConfig {
        enabled: true,
        app_anchors: vec![AppAnchorConfig {
            id: "anc_swap".into(),
            name: "Browser".into(),
            matcher: DockAnchorTargetSpec {
                exe_path: "browser.exe".into(),
                ..Default::default()
            },
            mode: AppAnchorMode::Observe,
            split_precedence: MakeRoomSplitPrecedence::LeftRightFirst,
            min_target_width_px: 400,
            min_target_height_px: 300,
        }],
        slots: vec![DockSlotConfig {
            id: "comp_swap".into(),
            enabled: true,
            target: DockTargetSpec {
                exe_path: "new_app.exe".into(),
                ..Default::default()
            },
            placement: DockPlacement::Relative {
                anchor: DockAnchorRef::App {
                    anchor_id: "anc_swap".into(),
                },
                geometry: RelativeGeometry::Edge {
                    relation: EdgeRelation::Outside,
                    side: DockSide::Right,
                    thickness: DockLength::Px(300),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Start,
                    along_offset: DockOffset::default(),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 200,
                min_height_px: 200,
                hide_with_target: false,
                on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
            },
            ..DockSlotConfig::default()
        }],
        ..DockConfig::default()
    };
    let epoch = inner.begin_dock_apply_epoch(&dock_new);

    // While 8801 is restoring, reconcile MUST NOT bind new hwnd 8802 yet!
    let blocked = reconcile_relative_groups_for_config_with_native_gate(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        &dock_new,
        epoch,
        &monitors,
        Some(raw),
        |_| {
            Some(ResolvedRelativeWindow {
                identity: ident(8800),
                identity_epoch: 0,
                current_rect: rect(0, 0, 700, 800),
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| {
            Some(ResolvedRelativeWindow {
                identity: ident(8802),
                identity_epoch: 0,
                current_rect: rect(1200, 100, 300, 500),
                pre_tx_state: PreTxWindowState::default(),
                original_state: Some(OriginalWindowState::from_visible_rect(
                    rect(1200, 100, 300, 500),
                    false,
                    false,
                    false,
                )),
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| IdentityVerification::Match,
        |_| true,
        t0,
    );
    assert!(
        blocked.is_empty(),
        "new target must NOT bind while previous window 8801 is still restoring"
    );
    assert!(inner.dock_runtime.active_group_transactions.is_empty());

    // Settle 8801's DetachRestore via two stable reads -> 8801 released, now 8802 binds cleanly!
    let t1 = t0 + Duration::from_millis(60);
    let _ = step_verifications(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        raw,
        t1,
        |_| Some(ObservedWindowState::rect_only(old_orig)),
        |_| IdentityVerification::Match,
    );
    let t1b = t1 + Duration::from_millis(30);
    let _ = step_verifications(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        raw,
        t1b,
        |_| Some(ObservedWindowState::rect_only(old_orig)),
        |_| IdentityVerification::Match,
    );
    assert!(!inner.dock_ownership.is_dock_protected(8801));
    assert!(!inner
        .dock_runtime
        .relative_bindings
        .contains_key("comp_swap"));

    let bound = reconcile_relative_groups_for_config_with_native_gate(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        &dock_new,
        epoch,
        &monitors,
        Some(raw),
        |_| {
            Some(ResolvedRelativeWindow {
                identity: ident(8800),
                identity_epoch: 0,
                current_rect: rect(0, 0, 700, 800),
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| {
            Some(ResolvedRelativeWindow {
                identity: ident(8802),
                identity_epoch: 0,
                current_rect: rect(1200, 100, 300, 500),
                pre_tx_state: PreTxWindowState::default(),
                original_state: Some(OriginalWindowState::from_visible_rect(
                    rect(1200, 100, 300, 500),
                    false,
                    false,
                    false,
                )),
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| IdentityVerification::Match,
        |_| true,
        t1b + Duration::from_millis(10),
    );
    assert_eq!(bound.len(), 1);
    assert_eq!(bound[0].hwnd, 8802);
}

#[test]
fn anchors_without_active_companions_settle_pending_apply_anchor() {
    use crate::core::config::{
        AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, AppConfig, DockAnchorRef,
        DockAnchorTargetSpec, DockConfig, DockLength, DockOffset, DockPlacement, DockSlotConfig,
        DockTargetSpec, EdgeAlignment, EdgeRelation, EdgeSpan, MakeRoomSplitPrecedence,
        RelativeDestination, RelativeGeometry,
    };
    use crate::core::dock::MonitorInfo;

    let mut inner = crate::api::state::Inner::new(AppConfig::default());
    let t0 = Instant::now();
    let raw = rect(0, 0, 1920, 1040);
    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        monitor_rect: rect(0, 0, 1920, 1080),
        work_area: raw,
        is_primary: true,
    }];

    // Anchor 1 has zero companion slots; Anchor 2 has an enabled companion whose window is not running.
    let dock = DockConfig {
        enabled: true,
        app_anchors: vec![
            AppAnchorConfig {
                id: "anc_lone".into(),
                name: "Lone".into(),
                matcher: DockAnchorTargetSpec {
                    exe_path: "lone.exe".into(),
                    ..Default::default()
                },
                mode: AppAnchorMode::Observe,
                split_precedence: MakeRoomSplitPrecedence::LeftRightFirst,
                min_target_width_px: 400,
                min_target_height_px: 300,
            },
            AppAnchorConfig {
                id: "anc_idle_comp".into(),
                name: "IdleComp".into(),
                matcher: DockAnchorTargetSpec {
                    exe_path: "idle.exe".into(),
                    ..Default::default()
                },
                mode: AppAnchorMode::MakeRoom,
                split_precedence: MakeRoomSplitPrecedence::LeftRightFirst,
                min_target_width_px: 400,
                min_target_height_px: 300,
            },
        ],
        slots: vec![DockSlotConfig {
            id: "comp_not_running".into(),
            enabled: true,
            target: DockTargetSpec {
                exe_path: "missing.exe".into(),
                ..Default::default()
            },
            placement: DockPlacement::Relative {
                anchor: DockAnchorRef::App {
                    anchor_id: "anc_idle_comp".into(),
                },
                geometry: RelativeGeometry::Edge {
                    relation: EdgeRelation::Inside,
                    side: DockSide::Right,
                    thickness: DockLength::Px(300),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Start,
                    along_offset: DockOffset::default(),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 200,
                min_height_px: 200,
                hide_with_target: false,
                on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
            },
            ..DockSlotConfig::default()
        }],
        ..DockConfig::default()
    };

    let epoch = inner.begin_dock_apply_epoch(&dock);
    assert!(inner
        .dock_runtime
        .pending_apply_anchors
        .contains_key("anc_lone"));
    assert!(inner
        .dock_runtime
        .pending_apply_anchors
        .contains_key("anc_idle_comp"));

    let moves = reconcile_relative_groups_for_config_with_native_gate(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        &dock,
        epoch,
        &monitors,
        Some(raw),
        |a| {
            Some(ResolvedRelativeWindow {
                identity: ident(if a.id == "anc_lone" { 8901 } else { 8902 }),
                identity_epoch: 0,
                current_rect: rect(0, 0, 1000, 800),
                pre_tx_state: PreTxWindowState::default(),
                original_state: None,
                origin_monitor: Some(r"\\.\DISPLAY1".into()),
            })
        },
        |_| None,
        |_| IdentityVerification::Match,
        |_| true,
        t0,
    );
    assert!(moves.is_empty());
    assert!(
        !inner
            .dock_runtime
            .pending_apply_anchors
            .contains_key("anc_lone"),
        "anchor with zero companions must settle out of pending_apply_anchors"
    );
    assert!(
        !inner
            .dock_runtime
            .pending_apply_anchors
            .contains_key("anc_idle_comp"),
        "anchor with no running companions must settle out of pending_apply_anchors"
    );
    assert!(inner
        .dock_runtime
        .applied_dock_anchors
        .contains_key("anc_lone"));
    assert!(inner
        .dock_runtime
        .applied_dock_anchors
        .contains_key("anc_idle_comp"));
}

#[test]
fn m3a_reaudit_p1_makeroom_hidden_minimized_unverifiable_companion_does_not_restore_anchor() {
    use crate::core::config::{
        AnchorMaximizePolicy, AppAnchorConfig, AppAnchorMode, AppConfig, DockAnchorRef, DockConfig,
        DockLength, DockOffset, DockPlacement, DockSlotConfig, DockTargetSpec, EdgeAlignment,
        EdgeRelation, EdgeSpan, RelativeDestination, RelativeGeometry,
    };
    use crate::core::dock::MonitorInfo;

    let t0 = Instant::now();
    let raw = rect(0, 0, 1920, 1080);
    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        monitor_rect: raw,
        work_area: raw,
        is_primary: true,
    }];
    let dock = DockConfig {
        enabled: true,
        app_anchors: vec![AppAnchorConfig {
            id: "anc_mr".into(),
            mode: AppAnchorMode::MakeRoom,
            min_target_width_px: 400,
            min_target_height_px: 300,
            ..AppAnchorConfig::default()
        }],
        slots: vec![DockSlotConfig {
            id: "comp_mr".into(),
            enabled: true,
            auto_reattach: false,
            target: DockTargetSpec {
                exe_path: "comp.exe".into(),
                ..DockTargetSpec::default()
            },
            placement: DockPlacement::Relative {
                anchor: DockAnchorRef::App {
                    anchor_id: "anc_mr".into(),
                },
                geometry: RelativeGeometry::Edge {
                    side: DockSide::Right,
                    relation: EdgeRelation::Inside,
                    thickness: DockLength::Px(300),
                    span: EdgeSpan::Stretch,
                    alignment: EdgeAlignment::Start,
                    along_offset: DockOffset::default(),
                    gap: DockLength::Px(0),
                },
                destination: RelativeDestination::AnchorMonitor,
                min_width_px: 150,
                min_height_px: 150,
                hide_with_target: false,
                on_anchor_maximize: AnchorMaximizePolicy::YieldWhileMaximized,
            },
            ..DockSlotConfig::default()
        }],
        ..DockConfig::default()
    };

    let mut cfg = AppConfig::default();
    cfg.dock = dock.clone();
    let mut inner = crate::api::state::Inner::new(cfg);

    let anc_id = ident(9101);
    let comp_id = ident(9102);
    let full_env = rect(100, 100, 1000, 700);
    let shrunk_anc = rect(100, 100, 700, 700);

    inner.dock_runtime.relative_bindings.insert(
        "anc_mr".into(),
        crate::api::dock::RelativeBinding {
            owner_key: DockOwnerKey::AnchorGroup("anc_mr".into()),
            hwnd: anc_id.hwnd,
            identity_epoch: 1,
            identity: anc_id.clone(),
        },
    );
    inner.dock_runtime.relative_bindings.insert(
        "comp_mr".into(),
        crate::api::dock::RelativeBinding {
            owner_key: DockOwnerKey::Slot("comp_mr".into()),
            hwnd: comp_id.hwnd,
            identity_epoch: 2,
            identity: comp_id.clone(),
        },
    );
    inner
        .dock_runtime
        .make_room_accepted_envelopes
        .insert("anc_mr".into(), full_env);
    let _ = inner
        .dock_ownership
        .claim_tentative(anc_id.hwnd, "anc_mr", true);
    inner
        .dock_ownership
        .commit_owner(&DockOwnerKey::AnchorGroup("anc_mr".into()));
    let _ = inner
        .dock_ownership
        .claim_tentative(comp_id.hwnd, "comp_mr", false);
    inner
        .dock_ownership
        .commit_owner(&DockOwnerKey::Slot("comp_mr".into()));

    let resolve_anchor = |_: &AppAnchorConfig| {
        Some(ResolvedRelativeWindow {
            identity: anc_id.clone(),
            identity_epoch: 1,
            current_rect: shrunk_anc,
            pre_tx_state: PreTxWindowState::default(),
            original_state: None,
            origin_monitor: Some(r"\\.\DISPLAY1".into()),
        })
    };

    // 1. Companion is temporarily hidden / minimized: resolve_slot_window returns None,
    //    but verify_identity returns Match -> MUST NOT restore/detach the MakeRoom anchor.
    let moves_hidden = reconcile_relative_groups_for_config_with_native_gate(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        &dock,
        0,
        &monitors,
        Some(raw),
        resolve_anchor,
        |_| None,
        |_| IdentityVerification::Match,
        |_| true,
        t0,
    );
    assert!(
        moves_hidden.is_empty(),
        "temporarily hidden/minimized bound companion must NOT trigger MakeRoom anchor restore"
    );
    assert!(inner.dock_runtime.relative_bindings.contains_key("anc_mr"));

    // 2. Companion is temporarily unverifiable (QueryFailure): MUST NOT restore/detach anchor.
    let moves_qf = reconcile_relative_groups_for_config_with_native_gate(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        &dock,
        0,
        &monitors,
        Some(raw),
        resolve_anchor,
        |_| None,
        |id| {
            if id.hwnd == comp_id.hwnd {
                IdentityVerification::QueryFailure
            } else {
                IdentityVerification::Match
            }
        },
        |_| true,
        t0,
    );
    assert!(
        moves_qf.is_empty(),
        "unverifiable (QueryFailure) bound companion must NOT trigger MakeRoom anchor restore"
    );
    assert!(inner.dock_runtime.relative_bindings.contains_key("anc_mr"));

    // 3. Companion is actually released (removed from relative_bindings): anchor MUST restore.
    inner.dock_runtime.relative_bindings.remove("comp_mr");
    inner
        .dock_ownership
        .release_owner(&DockOwnerKey::Slot("comp_mr".into()));
    let moves_released = reconcile_relative_groups_for_config_with_native_gate(
        &mut inner.dock_runtime,
        &mut inner.dock_ownership,
        &dock,
        0,
        &monitors,
        Some(raw),
        resolve_anchor,
        |_| None,
        |_| IdentityVerification::Match,
        |_| true,
        t0,
    );
    assert_eq!(
        moves_released.len(),
        1,
        "actually releasing the last MakeRoom companion must restore the anchor"
    );
    assert_eq!(moves_released[0].hwnd, anc_id.hwnd);
    assert_eq!(moves_released[0].last_outer, full_env);
}

#[test]
fn m3a_reaudit_p1_min_size_expand_rejects_observe_anchor_and_live_screen_edge() {
    use crate::core::dock::SlotDockReservation;

    let t0 = Instant::now();
    let raw = rect(0, 0, 1920, 1080);

    // Part A: Observe companion with allow_min_size_expand=true, allow_overlap=false
    //         expanding into the Observe anchor's rect MUST be rejected.
    {
        let mut rt = DockRuntime::new();
        let mut own = DockOwnershipRegistry::new();
        let anchor_rect = rect(200, 100, 800, 600);
        rt.anchor_observed_rects
            .insert("obs_anc".into(), anchor_rect);
        rt.pending_observe_bindings.insert(
            "obs_anc".into(),
            crate::api::dock::RelativeBinding {
                owner_key: DockOwnerKey::AnchorGroup("obs_anc".into()),
                hwnd: 9201,
                identity_epoch: 1,
                identity: ident(9201),
            },
        );
        let comp = GroupParticipantSpec {
            id: "obs_comp".into(),
            role: GroupParticipantRole::Companion {
                slot_id: "obs_comp".into(),
                allow_overlap: false,
            },
            hwnd: 9202,
            identity: ident(9202),
            identity_epoch: 2,
            pre_tx_rect: rect(1000, 100, 260, 600),
            pre_tx_state: PreTxWindowState::default(),
            original_state: None,
            pre_tx_accepted_envelope: None,
            target_rect: rect(1000, 100, 260, 600),
            expected_topmost: None,
            cross_monitor: false,
            on_primary_monitor: true,
        };
        let (tx, moves) = ActiveGroupTransaction::start_with_native_gate(
            &mut rt,
            &mut own,
            GroupTxKey {
                group_id: "obs_anc".into(),
                topology_gen: 0,
                layout_generation: 0,
                apply_epoch: 0,
            },
            vec![comp],
            &[],
            &[],
            None,
            None,
            Some("obs_anc".into()),
            |_| IdentityVerification::Match,
            |_| true,
            t0,
        )
        .expect("Observe tx should start");
        let mut bounds = HashMap::new();
        bounds.insert("obs_comp".into(), raw);
        let mut tx = tx
            .with_allow_min_size_expand(bounds, Vec::new())
            .with_primary_raw_work_area(Some(raw));

        // Companion expands leftward from x=1000 to x=950, overlapping Observe anchor [200..1000].
        let expanded_into_anchor = rect(950, 100, 310, 600);
        let out = tx.record_settled(
            &mut rt,
            &mut own,
            9202,
            moves[0].tx_id,
            expanded_into_anchor,
            true,
            |_| IdentityVerification::Match,
            |h| if h == 9201 { Some(anchor_rect) } else { None },
            t0,
        );
        assert!(
            !matches!(out, GroupTxStepOutcome::Committed { .. }),
            "min-size expansion overlapping Observe anchor must be rejected, got {out:?}"
        );
    }

    // Part B: Relative companion with allow_min_size_expand=true when a ScreenEdge reservation
    //         is added AFTER transaction start (while in flight) MUST be rejected if it overlaps.
    {
        let mut rt = DockRuntime::new();
        let mut own = DockOwnershipRegistry::new();
        let comp = GroupParticipantSpec {
            id: "mon_comp".into(),
            role: GroupParticipantRole::Companion {
                slot_id: "mon_comp".into(),
                allow_overlap: false,
            },
            hwnd: 9203,
            identity: ident(9203),
            identity_epoch: 3,
            pre_tx_rect: rect(300, 0, 260, 1080),
            pre_tx_state: PreTxWindowState::default(),
            original_state: None,
            pre_tx_accepted_envelope: None,
            target_rect: rect(300, 0, 260, 1080),
            expected_topmost: None,
            cross_monitor: false,
            on_primary_monitor: true,
        };
        let (tx, moves) = ActiveGroupTransaction::start_with_native_gate(
            &mut rt,
            &mut own,
            GroupTxKey {
                group_id: "monitor_slot:mon_comp".into(),
                topology_gen: 0,
                layout_generation: 0,
                apply_epoch: 0,
            },
            vec![comp],
            &[],
            &[],
            None,
            None,
            None,
            |_| IdentityVerification::Match,
            |_| true,
            t0,
        )
        .expect("Monitor tx should start");
        let mut bounds = HashMap::new();
        bounds.insert("mon_comp".into(), raw);
        let mut tx = tx
            .with_allow_min_size_expand(bounds, Vec::new())
            .with_primary_raw_work_area(Some(raw));

        // While tx is in flight, a ScreenEdge reservation appears on the Left 250px strip.
        rt.committed_reservations.push(SlotDockReservation {
            slot_id: "se_left".into(),
            side: DockSide::Left,
            extent_px: 250,
            gap_px: 0,
        });

        // Companion expands leftward to x=200..560, invading the newly added [0..250] ScreenEdge strip.
        let expanded_into_se = rect(200, 0, 360, 1080);
        let out = tx.record_settled(
            &mut rt,
            &mut own,
            9203,
            moves[0].tx_id,
            expanded_into_se,
            true,
            |_| IdentityVerification::Match,
            |_| None,
            t0,
        );
        assert!(
            !matches!(out, GroupTxStepOutcome::Committed { .. }),
            "min-size expansion overlapping newly changed ScreenEdge reservation must be rejected, got {out:?}"
        );
    }
}

#[test]
fn m3a_full_audit_ambiguous_anchor_stays_pending_apply_until_resolved() {
    use crate::api::dock::PendingApplyAnchor;
    use crate::core::config::{AppAnchorConfig, AppAnchorMode, DockAnchorTargetSpec, DockConfig};

    let t0 = Instant::now();
    let raw = rect(0, 0, 1920, 1080);
    let monitors = vec![MonitorInfo {
        display_name: r"\\.\DISPLAY1".into(),
        monitor_rect: raw,
        work_area: raw,
        is_primary: true,
    }];
    let anchor_cfg = AppAnchorConfig {
        id: "amb_anchor".into(),
        name: "Ambiguous Anchor".into(),
        mode: AppAnchorMode::MakeRoom,
        matcher: DockAnchorTargetSpec {
            exe_path: "editor.exe".into(),
            ..DockAnchorTargetSpec::default()
        },
        ..AppAnchorConfig::default()
    };
    let dock_cfg = DockConfig {
        enabled: true,
        app_anchors: vec![anchor_cfg.clone()],
        ..DockConfig::default()
    };

    let mut rt = DockRuntime::default();
    let mut own = DockOwnershipRegistry::new();
    rt.apply_epoch = 4;
    rt.pending_apply_anchors.insert(
        "amb_anchor".into(),
        PendingApplyAnchor {
            apply_epoch: 4,
            originating_tx_id: 0,
            config: anchor_cfg,
        },
    );
    rt.anchor_ambiguous_candidates
        .insert("amb_anchor".into(), vec![ident(9301), ident(9302)]);

    let _ = reconcile_relative_groups_for_config(
        &mut rt,
        &mut own,
        &dock_cfg,
        4,
        &monitors,
        Some(raw),
        |_| None,
        |_| None,
        |_| IdentityVerification::Match,
        t0,
    );

    assert!(
        rt.pending_apply_anchors.contains_key("amb_anchor"),
        "ambiguous App Anchor must NOT be prematurely promoted out of pending_apply_anchors"
    );
    assert!(
        !rt.applied_dock_anchors.contains_key("amb_anchor"),
        "ambiguous App Anchor must NOT be promoted into applied_dock_anchors without verification"
    );
}
