use super::super::gesture::VK_CONTROL;
use super::super::queue::QUEUE_CAP;
use super::super::*;
use crate::core::contracts::commands::TrayMenuState;
use crate::core::contracts::dto::RectDto;
use std::collections::BTreeMap;
use tokio::sync::watch;

#[test]
fn queue_coalesces_same_kind_keeping_newest() {
    let q = NativeQueue::new();
    q.push(NativeMessage::RebuildMenu {
        applied: "A".into(),
        selected: "A".into(),
        profiles: vec!["A".into()],
        enabled: true,
        dock_enabled: false,
        dock_slots: Vec::new(),
    });
    q.push(NativeMessage::SetToggleLabel { enabled: false });
    q.push(NativeMessage::RebuildMenu {
        applied: "B".into(),
        selected: "B".into(),
        profiles: vec!["B".into(), "C".into()],
        enabled: false,
        dock_enabled: true,
        dock_slots: Vec::new(),
    });
    let drained = q.drain();
    assert_eq!(drained.len(), 2);
    match &drained[0] {
        NativeMessage::SetToggleLabel { enabled } => assert!(!enabled),
        other => panic!("unexpected message: {other:?}"),
    }
    match &drained[1] {
        NativeMessage::RebuildMenu {
            applied, profiles, ..
        } => {
            assert_eq!(applied, "B");
            assert_eq!(profiles.len(), 2);
        }
        other => panic!("unexpected message: {other:?}"),
    }
}

#[test]
fn queue_never_drops_must_not_drop_on_overflow() {
    let q = NativeQueue::new();
    for i in 0..QUEUE_CAP + 10 {
        q.push(NativeMessage::RebuildMenu {
            applied: format!("A{i}"),
            selected: String::new(),
            profiles: Vec::new(),
            enabled: true,
            dock_enabled: false,
            dock_slots: Vec::new(),
        });
    }
    q.push(NativeMessage::Shutdown);
    let drained = q.drain();
    assert!(drained.iter().any(|m| matches!(m, NativeMessage::Shutdown)));
    // Replaceable notifications are coalesced to a bounded set.
    assert!(drained.len() <= QUEUE_CAP + 1);
}

#[test]
fn queue_stops_accepting_after_shutdown_flag() {
    let q = NativeQueue::new();
    q.set_accepting(false);
    assert!(!q.push(NativeMessage::HideOverlay));
    assert_eq!(q.len(), 0);
    assert!(!q.accepting());
}

/* --------------------- F7/F4 Pass 3: queue keys --------------------- */

#[test]
fn queue_keyed_coalesce_per_hwnd_results() {
    let q = NativeQueue::new();
    // Two AutoSnapResults for DIFFERENT hwnds both survive (§12).
    q.push(NativeMessage::AutoSnapResult {
        hwnd: 111,
        snapped: true,
    });
    q.push(NativeMessage::AutoSnapResult {
        hwnd: 222,
        snapped: false,
    });
    let drained = q.drain();
    assert_eq!(drained.len(), 2);
    match (&drained[0], &drained[1]) {
        (
            NativeMessage::AutoSnapResult {
                hwnd: a,
                snapped: sa,
            },
            NativeMessage::AutoSnapResult {
                hwnd: b,
                snapped: sb,
            },
        ) => {
            assert_eq!((*a, *sa), (111, true));
            assert_eq!((*b, *sb), (222, false));
        }
        other => panic!("unexpected messages: {other:?}"),
    }

    // Same-hwnd repeats collapse to the latest only.
    q.push(NativeMessage::AutoSnapResult {
        hwnd: 111,
        snapped: false,
    });
    q.push(NativeMessage::AutoSnapResult {
        hwnd: 111,
        snapped: true,
    });
    let drained = q.drain();
    assert_eq!(drained.len(), 1);
    match &drained[0] {
        NativeMessage::AutoSnapResult { hwnd, snapped } => {
            assert_eq!(*hwnd, 111);
            assert!(*snapped, "latest same-hwnd result wins");
        }
        other => panic!("unexpected message: {other:?}"),
    }
}

#[test]
fn queue_full_state_messages_still_collapse_by_kind() {
    let q = NativeQueue::new();
    q.push(NativeMessage::SetAutoSnap { enabled: true });
    q.push(NativeMessage::SetAutoSnap { enabled: false });
    q.push(NativeMessage::UnsnapMirror {
        entries: vec![],
        applied_zones: vec![],
    });
    q.push(NativeMessage::UnsnapMirror {
        entries: vec![(
            7,
            RectDto {
                x: 1,
                y: 2,
                w: 3,
                h: 4,
            },
        )],
        applied_zones: vec![],
    });
    let drained = q.drain();
    assert_eq!(drained.len(), 2, "full-state kinds collapse to latest");
    match (&drained[0], &drained[1]) {
        (NativeMessage::SetAutoSnap { enabled }, NativeMessage::UnsnapMirror { entries, .. }) => {
            assert!(!enabled);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].0, 7);
        }
        other => panic!("unexpected messages: {other:?}"),
    }
}

#[test]
fn message_kinds_are_distinct() {
    let kinds = [
        NativeMessage::RebuildMenu {
            applied: String::new(),
            selected: String::new(),
            profiles: Vec::new(),
            enabled: true,
            dock_enabled: false,
            dock_slots: Vec::new(),
        }
        .kind(),
        NativeMessage::SetToggleLabel { enabled: true }.kind(),
        NativeMessage::ReregisterHotkeys {
            hotkeys: BTreeMap::new(),
        }
        .kind(),
        NativeMessage::SetZones { zones: Vec::new() }.kind(),
        NativeMessage::SetOverlayStyle {
            tints: Vec::new(),
            inactive_alpha: 0,
            active_alpha: 0,
        }
        .kind(),
        NativeMessage::ShowOverlay.kind(),
        NativeMessage::HideOverlay.kind(),
        NativeMessage::SetDragSnapOptions {
            modifier_vk: VK_CONTROL,
            right_click: false,
            always: false,
            restore_unsnap_size: true,
            drag_transparent: false,
        }
        .kind(),
        NativeMessage::ShowProfileHud {
            name: "Coding".into(),
            zones: Vec::new(),
        }
        .kind(),
        NativeMessage::FlashZones.kind(),
        NativeMessage::SetAutoSnap { enabled: true }.kind(),
        NativeMessage::AutoSnapResult {
            hwnd: 1,
            snapped: true,
        }
        .kind(),
        NativeMessage::UnsnapMirror {
            entries: Vec::new(),
            applied_zones: Vec::new(),
        }
        .kind(),
        NativeMessage::Shutdown.kind(),
    ];
    let mut unique = kinds.to_vec();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), kinds.len());
    assert_eq!(unique.len(), 14);
}

#[test]
fn dock_protected_sync_is_immediate_and_survives_queue_overflow() {
    let queue = Arc::new(NativeQueue::new());
    let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));

    let mut protected = std::collections::HashSet::new();
    protected.insert(0x4242);
    protected.insert(0x9999);
    notifier.sync_dock_protected(&protected);

    // Synchronous publication: visible immediately without draining the FIFO.
    assert_eq!(queue.len(), 0);
    assert!(queue.is_dock_protected(0x4242));
    assert!(queue.is_dock_protected(0x9999));
    assert!(!queue.is_dock_protected(0x1111));

    // Overflow the bounded FIFO queue past QUEUE_CAP with distinct replaceable messages.
    for i in 0..(QUEUE_CAP as isize + 64) {
        assert!(queue.push(NativeMessage::AutoSnapResult {
            hwnd: i + 1,
            snapped: false,
        }));
    }
    assert_eq!(queue.len(), QUEUE_CAP);

    // Authoritative dock protection must remain completely intact despite FIFO eviction.
    assert!(queue.is_dock_protected(0x4242));
    assert!(queue.is_dock_protected(0x9999));
    assert_eq!(queue.dock_protected_snapshot(), protected);

    // Clearing takes effect synchronously as well.
    notifier.sync_dock_protected(&std::collections::HashSet::new());
    assert!(!queue.is_dock_protected(0x4242));
    assert!(queue.dock_protected_snapshot().is_empty());
}

#[test]
fn per_hwnd_native_mutation_gate_defers_same_hwnd_without_blocking_unrelated_claims() {
    use std::sync::mpsc;

    let queue = Arc::new(NativeQueue::new());
    let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
    let hwnd_a: isize = 0x5555;
    let hwnd_b: isize = 0x6666;

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();

    // Native thread acquires a per-HWND mutation guard for A, then pauses
    // simulating a slow Win32 restore / drag-transparency lifecycle.
    let q_native = queue.clone();
    let native_handle = std::thread::spawn(move || {
        let _guard = q_native
            .try_begin_native_mutation(hwnd_a)
            .expect("unprotected hwnd_a must acquire native mutation guard");
        entered_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        true
    });

    entered_rx.recv().unwrap();
    assert!(queue.is_native_mutation_in_progress(hwnd_a));
    assert!(!queue.is_native_mutation_in_progress(hwnd_b));

    // Worker claiming unrelated HWND B must succeed immediately without waiting.
    let t_b = std::time::Instant::now();
    assert!(
        notifier.try_claim_dock_protected(hwnd_b),
        "claim for unrelated hwnd_b must succeed immediately while hwnd_a is mutating"
    );
    assert!(t_b.elapsed() < std::time::Duration::from_millis(50));
    assert!(queue.is_dock_protected(hwnd_b));

    // Ordinary native FIFO commands also proceed immediately while A is mutating.
    notifier.flash_zones();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue.drain().len(), 1);

    // Worker claiming HWND A while A's native mutation/cleanup is active must
    // return false immediately (non-blocking defer), never stalling the worker
    // and never marking A protected prematurely.
    let t_a = std::time::Instant::now();
    assert!(
        !notifier.try_claim_dock_protected(hwnd_a),
        "claim for hwnd_a must defer non-blockingly while native mutation is active"
    );
    assert!(t_a.elapsed() < std::time::Duration::from_millis(50));
    assert!(!queue.is_dock_protected(hwnd_a));

    // Release A's native mutation guard; now worker claim on A succeeds.
    release_tx.send(()).unwrap();
    assert!(native_handle.join().unwrap());
    assert!(!queue.is_native_mutation_in_progress(hwnd_a));
    assert!(
        notifier.try_claim_dock_protected(hwnd_a),
        "claim for hwnd_a must succeed once native mutation guard drops"
    );
    assert!(queue.is_dock_protected(hwnd_a));

    // No new native mutation may start on A once it is dock-protected.
    assert!(
        queue.try_begin_native_mutation(hwnd_a).is_none(),
        "protected hwnd_a must reject subsequent native mutation attempts"
    );
}

/* ------------------------- reverse updates ------------------------- */

#[test]
fn notifier_rebuild_menu_pushes_full_state() {
    let queue = Arc::new(NativeQueue::new());
    let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
    let cfg = crate::core::config::default_config();
    notifier.rebuild_menu(TrayMenuState {
        applied: "Coding".into(),
        selected: "Trading".into(),
        profiles: cfg.profiles.keys().cloned().collect(),
        enabled: false,
        dock_enabled: true,
        dock_slots: Vec::new(),
    });
    let drained = queue.drain();
    assert_eq!(drained.len(), 1);
    match &drained[0] {
        NativeMessage::RebuildMenu {
            applied,
            selected,
            profiles,
            enabled,
            dock_enabled,
            ..
        } => {
            assert_eq!(applied, "Coding");
            assert_eq!(selected, "Trading");
            assert_eq!(profiles.len(), 3);
            assert!(!enabled);
            assert!(*dock_enabled);
        }
        other => panic!("unexpected message: {other:?}"),
    }
}

#[test]
fn notifier_reregister_hotkeys_pushes_bindings() {
    let queue = Arc::new(NativeQueue::new());
    let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
    let mut hotkeys = BTreeMap::new();
    hotkeys.insert("clear_layout".to_string(), "Ctrl+Shift+1".to_string());
    notifier.reregister_hotkeys(&hotkeys);
    let drained = queue.drain();
    assert_eq!(drained.len(), 1);
    match &drained[0] {
        NativeMessage::ReregisterHotkeys { hotkeys } => {
            assert_eq!(hotkeys.get("clear_layout").unwrap(), "Ctrl+Shift+1");
        }
        other => panic!("unexpected message: {other:?}"),
    }
}

#[test]
fn notifier_sync_overlay_style_pushes_tints_and_alpha() {
    let queue = Arc::new(NativeQueue::new());
    let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
    let mut settings = crate::core::config::default_config().settings;
    settings.zone_tints = vec!["#010203".into()];
    settings.overlay_inactive_alpha = 111;
    settings.overlay_active_alpha = 222;
    notifier.sync_overlay_style(&settings);
    let drained = queue.drain();
    assert_eq!(drained.len(), 1);
    match &drained[0] {
        NativeMessage::SetOverlayStyle {
            tints,
            inactive_alpha,
            active_alpha,
        } => {
            assert_eq!(tints, &vec![(1, 2, 3)]);
            assert_eq!(*inactive_alpha, 111);
            assert_eq!(*active_alpha, 222);
        }
        other => panic!("unexpected message: {other:?}"),
    }
}

/* ----------------------------- D2 dialog --------------------------- */

/// Answer the pending dirty-confirm the way the GPUI dialog would.
fn answer_confirm(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    outcome: crate::platform::host::DirtyOutcome,
) -> bool {
    match rx.try_recv() {
        Ok(UiEvent::DirtyConfirm { reply, .. }) => {
            let _ = reply.send(outcome);
            true
        }
        _ => false,
    }
}

#[test]
fn d2_discard_resends_profile_apply_with_discard_flag() {
    let (tx, rx) = mpsc::channel::<Command>();
    let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
    let mut pending = handle_tray_apply_reply(Err(ApiError::DirtyState), "Coding", &to_ui);
    assert!(pending.is_some(), "DirtyState must start a confirmation");
    assert!(
        answer_confirm(&mut ui_rx, crate::platform::host::DirtyOutcome::Discard),
        "the dialog must be shown once"
    );
    let mut pending_applies = Vec::new();
    let mut pending_save = None;
    poll_pending_confirm(&mut pending, &tx, &mut pending_applies, &mut pending_save);
    assert!(pending_save.is_none(), "Discard must not park a Save");
    assert_eq!(
        pending_applies.len(),
        1,
        "discard re-send must keep its reply for the HUD path"
    );
    let cmd = rx.try_recv().expect("Discard must re-send the command");
    match cmd.payload {
        CommandPayload::ProfileApply {
            name,
            discard_dirty,
        } => {
            assert_eq!(name, "Coding");
            assert!(discard_dirty, "Discard must set discard_dirty=true");
        }
        other => panic!("unexpected payload: {other:?}"),
    }
}

#[test]
fn d2_cancel_sends_no_command() {
    let (tx, rx) = mpsc::channel::<Command>();
    let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
    let mut pending = handle_tray_apply_reply(Err(ApiError::DirtyState), "Coding", &to_ui);
    assert!(answer_confirm(
        &mut ui_rx,
        crate::platform::host::DirtyOutcome::Cancel
    ));
    let mut pending_applies = Vec::new();
    let mut pending_save = None;
    poll_pending_confirm(&mut pending, &tx, &mut pending_applies, &mut pending_save);
    assert!(pending_save.is_none(), "Cancel must not park a Save");
    assert!(pending_applies.is_empty(), "Cancel must not queue an apply");
    assert!(rx.try_recv().is_err(), "Cancel must not send a command");
}

/// Tray Save path: the Save answer dispatches a worker Save (parked
/// outside `pending_applies`), and the clean
/// `ProfileApply{discard_dirty:false}` retry is dispatched only after
/// the Save reply succeeds — its reply receiver then joins
/// `pending_applies` for the HUD path.
#[test]
fn d2_save_dispatches_save_then_clean_apply_after_save_success() {
    let (tx, rx) = mpsc::channel::<Command>();
    let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
    let mut pending = handle_tray_apply_reply(Err(ApiError::DirtyState), "Coding", &to_ui);
    assert!(answer_confirm(
        &mut ui_rx,
        crate::platform::host::DirtyOutcome::Save
    ));
    let mut pending_applies = Vec::new();
    let mut pending_save = None;
    poll_pending_confirm(&mut pending, &tx, &mut pending_applies, &mut pending_save);
    assert!(pending.is_none());
    assert!(
        pending_applies.is_empty(),
        "the Save reply must not enter pending_applies (it would be misread as an apply result)"
    );
    assert!(pending_save.is_some(), "Save must park its reply receiver");
    let save_cmd = rx.try_recv().expect("Save answer must dispatch Save");
    assert!(
        matches!(save_cmd.payload, CommandPayload::Save),
        "expected Save, got {:?}",
        save_cmd.payload
    );

    // Before the Save reply lands, polling must not dispatch the apply.
    poll_pending_save_for_switch(&mut pending_save, &tx, &mut pending_applies);
    assert!(pending_save.is_some(), "still waiting on the Save reply");
    assert!(pending_applies.is_empty());
    assert!(rx.try_recv().is_err(), "no apply before Save succeeds");

    // Save succeeds: the clean retry is dispatched now.
    save_cmd
        .reply
        .send(Ok(serde_json::json!({ "ok": true })))
        .unwrap();
    poll_pending_save_for_switch(&mut pending_save, &tx, &mut pending_applies);
    assert!(pending_save.is_none());
    assert_eq!(
        pending_applies.len(),
        1,
        "clean retry must keep its reply for the HUD path"
    );
    let apply_cmd = rx.try_recv().expect("Save success must dispatch the apply");
    match apply_cmd.payload {
        CommandPayload::ProfileApply {
            name,
            discard_dirty,
        } => {
            assert_eq!(name, "Coding");
            assert!(
                !discard_dirty,
                "Save retry must be clean (discard_dirty=false)"
            );
        }
        other => panic!("unexpected payload: {other:?}"),
    }
    // The apply reply channel is the one parked in pending_applies.
    apply_cmd
        .reply
        .send(Ok(serde_json::json!({ "ok": true })))
        .unwrap();
    assert!(matches!(pending_applies[0].1.try_recv(), Ok(Ok(_))));
}

/// Tray Save path failure: a failed Save reply aborts the switch — no
/// apply is dispatched and nothing is queued.
#[test]
fn d2_save_failure_dispatches_no_apply() {
    let (tx, rx) = mpsc::channel::<Command>();
    let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
    let mut pending = handle_tray_apply_reply(Err(ApiError::DirtyState), "Coding", &to_ui);
    assert!(answer_confirm(
        &mut ui_rx,
        crate::platform::host::DirtyOutcome::Save
    ));
    let mut pending_applies = Vec::new();
    let mut pending_save = None;
    poll_pending_confirm(&mut pending, &tx, &mut pending_applies, &mut pending_save);
    let save_cmd = rx.try_recv().expect("Save answer must dispatch Save");
    assert!(matches!(save_cmd.payload, CommandPayload::Save));
    save_cmd
        .reply
        .send(Err(ApiError::Internal("boom".into())))
        .unwrap();
    poll_pending_save_for_switch(&mut pending_save, &tx, &mut pending_applies);
    assert!(
        pending_save.is_none(),
        "failed Save must clear the parked state"
    );
    assert!(
        pending_applies.is_empty(),
        "failed Save must not queue an apply"
    );
    assert!(
        rx.try_recv().is_err(),
        "failed Save must not dispatch an apply"
    );
}

#[test]
fn d2_non_dirty_error_does_not_open_dialog() {
    let (_tx, rx) = mpsc::channel::<Command>();
    let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
    let pending =
        handle_tray_apply_reply(Err(ApiError::NotFound("profile".into())), "Coding", &to_ui);
    assert!(pending.is_none());
    assert!(
        ui_rx.try_recv().is_err(),
        "only DirtyState opens the dialog"
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn d2_success_does_not_open_dialog() {
    let (_tx, rx) = mpsc::channel::<Command>();
    let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
    let pending = handle_tray_apply_reply(Ok(serde_json::json!({ "ok": true })), "Coding", &to_ui);
    assert!(pending.is_none());
    assert!(ui_rx.try_recv().is_err());
    assert!(rx.try_recv().is_err());
}

/* ------------------------- exit confirmation ------------------------ */

fn test_shutdown() -> ShutdownHandle {
    ShutdownHandle::new(
        Arc::new(NativeQueue::new()),
        SharedEvent::new_test(),
        Arc::new(std::sync::OnceLock::new()),
        tokio::sync::watch::Sender::new(false),
    )
}

type ProbeTx = oneshot::Sender<Result<Value, ApiError>>;
type ProbeRx = Option<oneshot::Receiver<Result<Value, ApiError>>>;

/// Start an exit probe the way the Action::Exit arm does.
fn start_exit_probe() -> (ProbeTx, ProbeRx) {
    let (tx, rx) = oneshot::channel();
    (tx, Some(rx))
}

/// Answer the pending exit dirty-confirm the way the GPUI dialog would.
fn answer_exit_confirm(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    proceed: bool,
) -> bool {
    match rx.try_recv() {
        Ok(UiEvent::DirtyConfirm {
            intent: DirtyIntent::Exit,
            reply,
            ..
        }) => {
            let _ = reply.send(if proceed {
                crate::platform::host::DirtyOutcome::Discard
            } else {
                crate::platform::host::DirtyOutcome::Cancel
            });
            true
        }
        _ => false,
    }
}

fn assert_exit_command_sent(rx: &mpsc::Receiver<Command>) {
    let cmd = rx.try_recv().expect("exit must be forwarded to the worker");
    assert!(
        matches!(cmd.payload, CommandPayload::Action(Action::Exit)),
        "expected Action::Exit, got {:?}",
        cmd.payload
    );
}

/// Task 1.6: even a clean worker probe must route through the GUI
/// decider (it alone can see unapplied form edits) — no exit command
/// may be sent before the GUI answers.
#[test]
fn clean_exit_probe_waits_for_gui_answer_before_exit() {
    let (tx, rx) = mpsc::channel::<Command>();
    let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
    let shutdown = test_shutdown();
    let (probe_tx, mut probe) = start_exit_probe();
    let mut pending = None;
    probe_tx
        .send(Ok(serde_json::json!({ "dirty": false })))
        .unwrap();
    poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
    assert!(probe.is_none() && pending.is_some());
    assert!(
        rx.try_recv().is_err(),
        "no exit command before the GUI answers"
    );
    match ui_rx.try_recv() {
        Ok(UiEvent::DirtyConfirm {
            intent: DirtyIntent::Exit,
            worker_dirty: false,
            reply,
            ..
        }) => {
            reply
                .send(crate::platform::host::DirtyOutcome::Discard)
                .unwrap();
        }
        _ => panic!("expected clean exit confirm request"),
    }
    poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
    assert!(pending.is_none());
    assert_exit_command_sent(&rx);
}

#[test]
fn dirty_exit_proceed_sends_exit_after_confirm() {
    let (tx, rx) = mpsc::channel::<Command>();
    let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
    let shutdown = test_shutdown();
    let (probe_tx, mut probe) = start_exit_probe();
    let mut pending = None;
    probe_tx
        .send(Ok(serde_json::json!({ "dirty": true })))
        .unwrap();
    poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
    assert!(pending.is_some(), "dirty exit must wait for confirmation");
    assert!(rx.try_recv().is_err(), "no exit before the answer");
    // `true` = proceed (GUI saved the draft, or user discarded it).
    match ui_rx.try_recv() {
        Ok(UiEvent::DirtyConfirm {
            intent: DirtyIntent::Exit,
            worker_dirty: true,
            reply,
            ..
        }) => {
            reply
                .send(crate::platform::host::DirtyOutcome::Discard)
                .unwrap();
        }
        _ => panic!("expected dirty exit confirm request"),
    }
    poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
    assert!(pending.is_none());
    assert_exit_command_sent(&rx);
}

#[test]
fn dirty_exit_cancel_aborts_without_command() {
    // Covers both explicit Cancel and the GUI Save&Exit failure path:
    // both answer `false`, and the app must stay alive untouched.
    let (tx, rx) = mpsc::channel::<Command>();
    let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
    let shutdown = test_shutdown();
    let (probe_tx, mut probe) = start_exit_probe();
    let mut pending = None;
    probe_tx
        .send(Ok(serde_json::json!({ "dirty": true })))
        .unwrap();
    poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
    assert!(answer_exit_confirm(&mut ui_rx, false));
    poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
    assert!(pending.is_none());
    assert!(rx.try_recv().is_err(), "cancel must not send exit");
    assert!(!shutdown.is_shutting_down());
}

#[test]
fn exit_probe_error_aborts_without_command() {
    let (tx, rx) = mpsc::channel::<Command>();
    let (to_ui, mut ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
    let shutdown = test_shutdown();
    let (probe_tx, mut probe) = start_exit_probe();
    let mut pending = None;
    probe_tx
        .send(Err(ApiError::Internal("boom".into())))
        .unwrap();
    poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
    assert!(probe.is_none() && pending.is_none());
    assert!(rx.try_recv().is_err(), "an errored probe must not exit");
    assert!(ui_rx.try_recv().is_err());
    assert!(!shutdown.is_shutting_down());
}

#[test]
fn exit_probe_closed_channel_triggers_shutdown() {
    let (tx, rx) = mpsc::channel::<Command>();
    let (to_ui, _ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
    let shutdown = test_shutdown();
    let (probe_tx, mut probe) = start_exit_probe();
    let mut pending = None;
    drop(probe_tx); // worker gone without replying
    poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
    assert!(probe.is_none());
    assert!(
        shutdown.is_shutting_down(),
        "a dead worker must not strand tray Exit"
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn exit_probe_bridge_gone_treated_as_cancel() {
    let (tx, rx) = mpsc::channel::<Command>();
    let (to_ui, ui_rx) = tokio::sync::mpsc::unbounded_channel::<UiEvent>();
    drop(ui_rx); // bridge receiver gone: the confirm send will fail
    let shutdown = test_shutdown();
    let (probe_tx, mut probe) = start_exit_probe();
    let mut pending = None;
    probe_tx
        .send(Ok(serde_json::json!({ "dirty": true })))
        .unwrap();
    poll_pending_exit(&mut probe, &mut pending, &tx, &shutdown, &to_ui);
    assert!(probe.is_none() && pending.is_none());
    assert!(rx.try_recv().is_err(), "bridge gone must not exit");
    assert!(!shutdown.is_shutting_down());
}

/* ---------------------------- shutdown ----------------------------- */

#[test]
fn shutdown_trigger_is_idempotent_and_stops_producers() {
    let queue = Arc::new(NativeQueue::new());
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let shutdown = ShutdownHandle::new(
        queue.clone(),
        SharedEvent::new_test(),
        Arc::new(OnceLock::new()),
        stop_tx,
    );
    assert!(!shutdown.is_shutting_down());
    shutdown.trigger();
    shutdown.trigger(); // second call must be a no-op
    assert!(shutdown.is_shutting_down());
    assert!(!queue.accepting(), "no producer may post after shutdown");
    assert!(
        *stop_rx.borrow_and_update(),
        "the UI event stream must be closed"
    );
}

#[test]
fn shutdown_event_is_signaled_even_without_hwnd() {
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    // SAFETY: CreateEventW takes no caller pointers; manual-reset, initially
    // non-signaled, unnamed. Returns a valid handle or an error.
    let event = unsafe { CreateEventW(None, true, false, None) }.expect("CreateEventW failed");
    let queue = Arc::new(NativeQueue::new());
    let (stop_tx, _) = watch::channel(false);
    // Publish an invalid HWND so PostMessageW(WM_STOP) is attempted and
    // fails; the guaranteed SetEvent path must still latch (§3.6 step 4a).
    let hwnd_slot = Arc::new(OnceLock::new());
    let _ = hwnd_slot.set(HwndSend(std::ptr::dangling_mut::<c_void>()));
    let shutdown = ShutdownHandle::new(queue.clone(), SharedEvent(event), hwnd_slot, stop_tx);
    shutdown.trigger();
    // SAFETY: `event` is a valid open handle; a zero timeout only queries
    // its current state without blocking.
    let wait = unsafe { WaitForSingleObject(event, 0) };
    assert_eq!(wait, WAIT_OBJECT_0, "SetEvent must latch without an HWND");
    // SAFETY: close exactly once, after the wait and with no other users.
    unsafe { CloseHandle(event).expect("CloseHandle failed") };
}
