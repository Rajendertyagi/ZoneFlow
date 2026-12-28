use super::super::gesture::*;
use super::super::*;

/// Legacy-signature adapter for the pre-F1 gesture tests below: `down`
/// maps to modifier+LMB held with default (Ctrl) options — exactly the
/// old `gesture_down()` semantics. Since B1, a held poll must also
/// cross the movement threshold to Begin, so this adapter simulates
/// a real drag: the LMB-down edge is anchored at (0, 0) and the
/// cursor is then reported at (100, 100) — beyond the 4px test
/// threshold — within the same adapter call. Tests that need the
/// click-without-move behaviour call `super::super::gesture::gesture_step` directly
/// with explicit cursor positions (see the B1 threshold tests).
fn gesture_step(
    enabled: bool,
    down: bool,
    escape: bool,
    state: GestureState,
) -> (GestureState, GestureStep) {
    step_moved(
        enabled,
        GestureInputs {
            modifier_down: down,
            right_down: false,
            left_down: down,
            ..GestureInputs::default()
        },
        escape,
        DragSnapOptions::default(),
        state,
    )
}

/// Drive `super::super::gesture::gesture_step` as a moved drag (B1): when LMB is
/// held and no `down_pos` is anchored yet, first poll at (0, 0) to
/// record the anchor, then poll at (100, 100) so the threshold
/// (4px in tests) is crossed. Already-anchored/active states poll
/// once at (100, 100) (offset from any anchor). This preserves the
/// pre-B1 test expectations (Begin on the first held poll) while
/// still exercising the real threshold gate.
fn step_moved(
    enabled: bool,
    inputs: GestureInputs,
    escape: bool,
    opts: DragSnapOptions,
    state: GestureState,
) -> (GestureState, GestureStep) {
    if inputs.left_down && state.down_pos.is_none() && !state.active {
        let (anchored, _) =
            super::super::gesture::gesture_step(enabled, inputs, escape, opts, state, (0, 0), 4);
        super::super::gesture::gesture_step(enabled, inputs, escape, opts, anchored, (100, 100), 4)
    } else {
        let pos = state
            .down_pos
            .map(|(x, y)| (x + 100, y + 100))
            .unwrap_or((100, 100));
        super::super::gesture::gesture_step(enabled, inputs, escape, opts, state, pos, 4)
    }
}

/* --------------------------- D3/D4 gesture -------------------------- */

fn active_state() -> GestureState {
    GestureState {
        active: true,
        // B1: the test adapters anchor the LMB-down edge at (0, 0).
        down_pos: Some((0, 0)),
        ..GestureState::default()
    }
}

fn cancelled_state() -> GestureState {
    GestureState {
        cancelled_until_release: true,
        down_pos: Some((0, 0)),
        ..GestureState::default()
    }
}

#[test]
fn gesture_step_disabled_never_shows_overlay_on_ctrl_drag() {
    // The core D-3 finding: Ctrl+drag while disabled must not highlight
    // zones, because the worker would silently ignore the drop.
    assert_eq!(
        gesture_step(false, true, false, GestureState::default()),
        (cancelled_state(), GestureStep::Idle)
    );
    assert_eq!(
        gesture_step(false, false, false, GestureState::default()),
        (GestureState::default(), GestureStep::Idle)
    );
}

#[test]
fn gesture_step_disabled_cancels_in_flight_drag_without_drop() {
    // If the layout is disabled mid-drag, hide the overlay but do NOT send
    // a drop (Cancel never calls on_drag_release).
    assert_eq!(
        gesture_step(false, true, false, active_state()),
        (cancelled_state(), GestureStep::Cancel)
    );
    assert_eq!(
        gesture_step(false, false, false, active_state()),
        (GestureState::default(), GestureStep::Cancel)
    );
}

#[test]
fn gesture_step_enabled_drives_normal_begin_track_end() {
    assert_eq!(
        gesture_step(true, true, false, GestureState::default()),
        (active_state(), GestureStep::Begin)
    );
    assert_eq!(
        gesture_step(true, true, false, active_state()),
        (active_state(), GestureStep::Track)
    );
    assert_eq!(
        gesture_step(true, false, false, active_state()),
        (GestureState::default(), GestureStep::End)
    );
    assert_eq!(
        gesture_step(true, false, false, GestureState::default()),
        (GestureState::default(), GestureStep::Idle)
    );
}

/* ---------------------- WP5: Escape cancel latch -------------------- */

#[test]
fn escape_during_active_gesture_latches_cancel_without_drop() {
    // AC10: Escape takes priority; latch set; no End (drop) step.
    let (next, step) = gesture_step(true, true, true, active_state());
    assert_eq!(step, GestureStep::EscapeCancel);
    assert_eq!(next, cancelled_state());
    assert_ne!(step, GestureStep::End, "cancel must never send MoveWindow");
}

#[test]
fn continued_ctrl_lbutton_after_escape_stays_suppressed() {
    // Keys still held after Escape: no overlay show/update, no drop.
    let (next, step) = gesture_step(true, true, false, cancelled_state());
    assert_eq!(step, GestureStep::Idle);
    assert_eq!(next, cancelled_state(), "latch must persist while held");
    assert_ne!(step, GestureStep::End);
}

#[test]
fn release_of_ctrl_or_lbutton_clears_latch() {
    // `down` is ctrl && lbtn, so releasing EITHER key makes it false.
    let (next, step) = gesture_step(true, false, false, cancelled_state());
    assert_eq!(step, GestureStep::Idle);
    assert_eq!(next, GestureState::default());
    assert!(!next.cancelled_until_release);
}

#[test]
fn fresh_gesture_requires_new_down_edge_after_release() {
    // After release, a new Ctrl+LButton down edge starts a fresh gesture.
    let released = gesture_step(true, false, false, cancelled_state()).0;
    let (next, step) = gesture_step(true, true, false, released);
    assert_eq!(step, GestureStep::Begin);
    assert_eq!(next, active_state());
}

#[test]
fn no_move_window_command_during_cancelled_gesture_sequence() {
    // Drive the full sequence and assert no End step ever occurs.
    let mut state = GestureState::default();
    let inputs = [
        (true, false),  // begin
        (true, false),  // track
        (true, true),   // Escape while held
        (true, false),  // still held after Escape
        (true, false),  // still held
        (false, false), // release
        (true, false),  // fresh gesture
    ];
    let mut steps = Vec::new();
    for (down, escape) in inputs {
        let (next, step) = gesture_step(true, down, escape, state);
        state = next;
        steps.push(step);
    }
    assert_eq!(
        steps,
        vec![
            GestureStep::Begin,
            GestureStep::Track,
            GestureStep::EscapeCancel,
            GestureStep::Idle,
            GestureStep::Idle,
            GestureStep::Idle,
            GestureStep::Begin,
        ]
    );
    assert!(
        !steps.contains(&GestureStep::End),
        "a cancelled gesture must never produce a drop"
    );
}

#[test]
fn escape_while_idle_does_not_latch() {
    let (next, step) = gesture_step(true, false, true, GestureState::default());
    assert_eq!(step, GestureStep::Idle);
    assert_eq!(next, GestureState::default());
}

#[test]
fn escape_and_release_on_same_tick_cancels_without_drop() {
    // F-3: Escape has priority over the release-clear branch on the same
    // poll. The first tick latches cancel (no End/drop); the next !down
    // tick clears the latch with no drop either.
    let (latched, step) = gesture_step(true, false, true, active_state());
    assert_eq!(step, GestureStep::EscapeCancel);
    assert_eq!(latched, cancelled_state());
    assert_ne!(step, GestureStep::End, "same-tick cancel must not drop");

    let (released, step2) = gesture_step(true, false, false, latched);
    assert_eq!(step2, GestureStep::Idle);
    assert_eq!(released, GestureState::default());
    assert_ne!(
        step2,
        GestureStep::End,
        "release after cancel must not drop"
    );
}

#[test]
fn disabled_while_latched_then_reenabled_mid_hold_cannot_restart() {
    // F-1: Escape latch -> layout disabled while still held -> re-enabled
    // while still held must stay suppressed (NO Begin), then release clears
    // the latch and a fresh down edge begins normally. No End anywhere.
    // 1) Active gesture, Escape -> latch cancel.
    let (mut state, step) = gesture_step(true, true, true, active_state());
    assert_eq!(step, GestureStep::EscapeCancel);
    assert_eq!(state, cancelled_state());
    let mut steps = vec![step];

    // 2) Layout disabled while keys still held -> Idle, latch preserved.
    let (next, step) = gesture_step(false, true, false, state);
    assert_eq!(step, GestureStep::Idle);
    assert_eq!(next, cancelled_state(), "disable must not clear the latch");
    state = next;
    steps.push(step);

    // 3) Re-enabled while STILL held -> suppressed Idle, never Begin.
    let (next, step) = gesture_step(true, true, false, state);
    assert_eq!(step, GestureStep::Idle);
    assert_eq!(
        next,
        cancelled_state(),
        "re-enable mid-hold must not restart"
    );
    assert_ne!(step, GestureStep::Begin, "no fresh down edge occurred");
    state = next;
    steps.push(step);

    // 4) Release -> latch cleared, no drop.
    let (next, step) = gesture_step(true, false, false, state);
    assert_eq!(step, GestureStep::Idle);
    assert_eq!(next, GestureState::default());
    assert!(!next.cancelled_until_release);
    state = next;
    steps.push(step);

    // 5) Fresh down edge -> Begin.
    let (next, step) = gesture_step(true, true, false, state);
    assert_eq!(step, GestureStep::Begin);
    assert_eq!(next, active_state());
    steps.push(step);

    assert!(
        !steps.contains(&GestureStep::End),
        "no step in this sequence may produce a drop"
    );
}

/* --------- WP5: disabled-layout cancellation latch (regression) ----- */

#[test]
fn disabled_during_active_gesture_sets_cancel_latch() {
    // Disabling the layout while a gesture is held must latch cancellation
    // (active=false, cancelled_until_release=true) and Cancel without a drop.
    let (next, step) = gesture_step(false, true, false, active_state());
    assert!(!next.active);
    assert!(next.cancelled_until_release, "disable must set the latch");
    assert_eq!(next, cancelled_state());
    assert_eq!(step, GestureStep::Cancel);
    assert_ne!(step, GestureStep::End, "cancel must never send MoveWindow");
}

#[test]
fn reenable_while_held_after_disable_stays_latched_idle() {
    // From a disable-induced latch, re-enabling while Ctrl+LButton remain
    // held must stay suppressed: Idle, latch intact, never Begin or End.
    let latched = gesture_step(false, true, false, active_state()).0;
    let (next, step) = gesture_step(true, true, false, latched);
    assert_eq!(step, GestureStep::Idle);
    assert!(
        next.cancelled_until_release,
        "latch must persist while held"
    );
    assert_eq!(next, cancelled_state());
    assert_ne!(step, GestureStep::Begin, "no overlay restart mid-hold");
    assert_ne!(step, GestureStep::End, "no drop mid-hold");
}

#[test]
fn disable_then_reenable_held_produces_no_begin_or_end() {
    // Across the whole disable -> re-enable-while-held sequence there must
    // be no overlay restart (Begin) and no drop (End).
    let mut state = active_state();
    let mut steps = Vec::new();
    for enabled in [false, true, true] {
        let (next, step) = gesture_step(enabled, true, false, state);
        state = next;
        steps.push(step);
    }
    assert_eq!(
        steps,
        vec![GestureStep::Cancel, GestureStep::Idle, GestureStep::Idle,]
    );
    assert!(
        !steps.contains(&GestureStep::Begin),
        "no overlay restart across disable -> re-enable-held"
    );
    assert!(
        !steps.contains(&GestureStep::End),
        "no drop across disable -> re-enable-held"
    );
}

#[test]
fn release_after_disable_latch_clears_without_drop() {
    // `down` is ctrl && lbtn, so releasing EITHER key makes it false and
    // clears the disable-induced latch with no drop.
    let latched = gesture_step(false, true, false, active_state()).0;
    let (next, step) = gesture_step(true, false, false, latched);
    assert_eq!(step, GestureStep::Idle);
    assert_eq!(next, GestureState::default());
    assert!(!next.cancelled_until_release);
    assert_ne!(step, GestureStep::End, "release after cancel must not drop");
}

#[test]
fn fresh_gesture_begins_after_disable_latch_release() {
    // After the disable-induced latch is cleared by release, a new
    // Ctrl+LButton down edge starts a fresh gesture normally.
    let latched = gesture_step(false, true, false, active_state()).0;
    let released = gesture_step(true, false, false, latched).0;
    let (next, step) = gesture_step(true, true, false, released);
    assert_eq!(step, GestureStep::Begin);
    assert_eq!(next, active_state());
}

#[test]
fn gesture_begins_while_disabled_then_reenabled_before_release() {
    // A gesture that BEGINS while disabled must latch cancellation too, so
    // re-enabling before release cannot restart it. No End anywhere.
    let (latched, step) = gesture_step(false, true, false, GestureState::default());
    assert_eq!(step, GestureStep::Idle);
    assert_eq!(latched, cancelled_state());

    let (still_latched, step) = gesture_step(true, true, false, latched);
    assert_eq!(step, GestureStep::Idle);
    assert_eq!(still_latched, cancelled_state());
    assert_ne!(
        step,
        GestureStep::Begin,
        "re-enable mid-hold must not restart"
    );
    assert_ne!(step, GestureStep::End);

    let (released, step) = gesture_step(true, false, false, still_latched);
    assert_eq!(step, GestureStep::Idle);
    assert_eq!(released, GestureState::default());

    let (next, step) = gesture_step(true, true, false, released);
    assert_eq!(step, GestureStep::Begin);
    assert_eq!(next, active_state());
    assert_ne!(step, GestureStep::End);
}

#[test]
fn disabled_layout_mid_hold_reenable_regression_no_restart_no_drop() {
    // Key regression: active gesture -> disable while held -> re-enable
    // while still held -> NO Begin/End -> release -> fresh gesture begins.
    let mut state = active_state();
    let mut steps = Vec::new();

    // 1) Disable while the gesture is active and keys are held.
    let (next, step) = gesture_step(false, true, false, state);
    assert_eq!(step, GestureStep::Cancel);
    assert_eq!(next, cancelled_state());
    state = next;
    steps.push(step);

    // 2) Re-enable while STILL held: must stay suppressed, never Begin.
    let (next, step) = gesture_step(true, true, false, state);
    assert_eq!(step, GestureStep::Idle);
    assert_eq!(next, cancelled_state());
    assert_ne!(
        step,
        GestureStep::Begin,
        "overlay must not restart mid-hold"
    );
    state = next;
    steps.push(step);

    // 3) No overlay restart and no drop across the disable -> re-enable-held sequence.
    assert!(
        !steps.contains(&GestureStep::Begin),
        "no overlay restart across disable -> re-enable-held"
    );
    assert!(
        !steps.contains(&GestureStep::End),
        "no drop across disable -> re-enable-held"
    );

    // 4) Release either key: latch cleared, no drop.
    let (next, step) = gesture_step(true, false, false, state);
    assert_eq!(step, GestureStep::Idle);
    assert_eq!(next, GestureState::default());
    assert_ne!(step, GestureStep::End, "release after cancel must not drop");
    state = next;
    steps.push(step);

    // 5) Fresh gesture begins after release.
    let (next, step) = gesture_step(true, true, false, state);
    assert_eq!(step, GestureStep::Begin);
    assert_eq!(next, active_state());
    steps.push(step);

    assert!(
        !steps.contains(&GestureStep::End),
        "no step in this sequence may produce a drop"
    );
}

/* --------------------------- F1: drag-snap options ------------------ */

fn inputs(modifier: bool, right: bool, left: bool) -> GestureInputs {
    GestureInputs {
        modifier_down: modifier,
        right_down: right,
        left_down: left,
        ..GestureInputs::default()
    }
}

fn opts(right_click: bool, always: bool) -> DragSnapOptions {
    DragSnapOptions {
        right_click,
        always,
        ..DragSnapOptions::default()
    }
}

#[test]
fn f1_modifier_matrix_normal_and_always() {
    // Normal mode: modifier held + LMB begins; no modifier stays idle.
    let (s, step) = step_moved(
        true,
        inputs(true, false, true),
        false,
        opts(false, false),
        GestureState::default(),
    );
    assert_eq!(step, GestureStep::Begin);
    assert!(s.active);
    let (s, step) = step_moved(
        true,
        inputs(false, false, true),
        false,
        opts(false, false),
        GestureState::default(),
    );
    assert_eq!(step, GestureStep::Idle);
    assert!(!s.active && !s.cancelled_until_release);

    // Always mode: no modifier begins; holding the modifier disables.
    let (_, step) = step_moved(
        true,
        inputs(false, false, true),
        false,
        opts(false, true),
        GestureState::default(),
    );
    assert_eq!(step, GestureStep::Begin);
    let (s, step) = step_moved(
        true,
        inputs(true, false, true),
        false,
        opts(false, true),
        GestureState::default(),
    );
    assert_eq!(step, GestureStep::Idle);
    assert!(!s.active);
}

#[test]
fn f1_snap_off_mid_drag_suppresses_without_latch_and_rebegins() {
    // Always mode: drag begins without modifier; pressing the modifier
    // mid-drag turns snap off -> Cancel step (hide overlay, never
    // End/drop) but NO latch, so releasing the modifier in the same
    // drag Begins again.
    let (s, step) = step_moved(
        true,
        inputs(false, false, true),
        false,
        opts(false, true),
        GestureState::default(),
    );
    assert_eq!(step, GestureStep::Begin);
    let (s, step) = step_moved(true, inputs(true, false, true), false, opts(false, true), s);
    assert_eq!(step, GestureStep::Cancel);
    assert_ne!(step, GestureStep::End, "snap-off must not drop");
    assert!(
        !s.cancelled_until_release && !s.active,
        "snap-off must not latch"
    );
    // Still held with snap off: suppressed Idle, no latch set.
    let (s, step) = step_moved(true, inputs(true, false, true), false, opts(false, true), s);
    assert_eq!(step, GestureStep::Idle);
    assert!(!s.active && !s.cancelled_until_release);
    // Releasing the modifier while LMB still held re-Begins same drag.
    let (s, step) = step_moved(
        true,
        inputs(false, false, true),
        false,
        opts(false, true),
        s,
    );
    assert_eq!(step, GestureStep::Begin, "snap back on must re-Begin");
    assert!(s.active);
    // LMB release now ends the re-begun drag with a drop.
    let (s, step) = step_moved(
        true,
        inputs(false, false, false),
        false,
        opts(false, true),
        s,
    );
    assert_eq!(step, GestureStep::End);
    assert_eq!(s, GestureState::default());

    // Normal mode: releasing the modifier mid-drag (LMB held) also
    // suppresses without a drop or latch; re-pressing re-Begins.
    let (s, _) = step_moved(
        true,
        inputs(true, false, true),
        false,
        opts(false, false),
        GestureState::default(),
    );
    let (s, step) = step_moved(
        true,
        inputs(false, false, true),
        false,
        opts(false, false),
        s,
    );
    assert_eq!(step, GestureStep::Cancel);
    assert_ne!(step, GestureStep::End);
    assert!(!s.cancelled_until_release && !s.active);
    let (s, step) = step_moved(
        true,
        inputs(true, false, true),
        false,
        opts(false, false),
        s,
    );
    assert_eq!(step, GestureStep::Begin, "modifier re-press must re-Begin");
    assert!(s.active);
}

#[test]
fn f1_lmb_release_while_snap_suppressed_is_idle_no_drop() {
    // Snap-off suppressed (active=false, no latch): LMB release must
    // be Idle (never End/drop) and reset to default.
    let (s, _) = step_moved(
        true,
        inputs(true, false, true),
        false,
        opts(false, false),
        GestureState::default(),
    );
    let (s, step) = step_moved(
        true,
        inputs(false, false, true),
        false,
        opts(false, false),
        s,
    );
    assert_eq!(step, GestureStep::Cancel);
    assert!(!s.active && !s.cancelled_until_release);
    let (s, step) = step_moved(
        true,
        inputs(false, false, false),
        false,
        opts(false, false),
        s,
    );
    assert_eq!(step, GestureStep::Idle, "release while suppressed: no drop");
    assert_eq!(s, GestureState::default());
}

#[test]
fn f1_escape_latch_survives_snap_off_on_cycle() {
    // Escape latch is preserved through a snap-off/on cycle in the
    // same drag: snap-off must not clear a pre-existing latch, so
    // re-enabling snap mid-hold still cannot restart after Escape.
    let o = opts(false, false);
    let (s, step) = step_moved(
        true,
        inputs(true, false, true),
        false,
        o,
        GestureState::default(),
    );
    assert_eq!(step, GestureStep::Begin);
    let (s, step) = step_moved(true, inputs(true, false, true), true, o, s);
    assert_eq!(step, GestureStep::EscapeCancel);
    assert!(s.cancelled_until_release && !s.active);
    // Snap off (modifier released, LMB held): Idle, latch preserved.
    let (s, step) = step_moved(true, inputs(false, false, true), false, o, s);
    assert_eq!(step, GestureStep::Idle);
    assert!(s.cancelled_until_release && !s.active);
    // Snap back on: still latched, never Begin.
    let (s, step) = step_moved(true, inputs(true, false, true), false, o, s);
    assert_eq!(step, GestureStep::Idle);
    assert_ne!(step, GestureStep::Begin);
    assert!(s.cancelled_until_release && !s.active);
    // LMB release clears with no drop.
    let (s, step) = step_moved(true, inputs(true, false, false), false, o, s);
    assert_eq!(step, GestureStep::Idle);
    assert_eq!(s, GestureState::default());
}

#[test]
fn f1_right_click_toggle_edges_rebegin_and_release() {
    let o = opts(true, false);
    // LMB held, no modifier: idle. RMB edge flips toggle -> Begin.
    let (s, step) = step_moved(
        true,
        inputs(false, false, true),
        false,
        o,
        GestureState::default(),
    );
    assert_eq!(step, GestureStep::Idle);
    let (s, step) = step_moved(true, inputs(false, true, true), false, o, s);
    assert_eq!(step, GestureStep::Begin);
    assert!(s.right_toggle && s.active);
    // RMB held (no new edge): still tracking, toggle unchanged.
    let (s, step) = step_moved(true, inputs(false, true, true), false, o, s);
    assert_eq!(step, GestureStep::Track);
    assert!(s.right_toggle);
    // RMB released: no edge, still tracking.
    let (s, step) = step_moved(true, inputs(false, false, true), false, o, s);
    assert_eq!(step, GestureStep::Track);
    // Second RMB edge toggles snap off: Cancel (hide), never End/drop,
    // and NO latch — a third RMB edge in the same drag re-Begins.
    let (s, step) = step_moved(true, inputs(false, true, true), false, o, s);
    assert_eq!(step, GestureStep::Cancel);
    assert_ne!(step, GestureStep::End, "toggle-off must not drop");
    assert!(!s.right_toggle && !s.cancelled_until_release && !s.active);
    // RMB released (still suppressed), then a fresh edge toggles on.
    let (s, step) = step_moved(true, inputs(false, false, true), false, o, s);
    assert_eq!(step, GestureStep::Idle);
    let (s, step) = step_moved(true, inputs(false, true, true), false, o, s);
    assert_eq!(step, GestureStep::Begin, "toggle back on must re-Begin");
    assert!(s.right_toggle && s.active);
    // LMB release ends the re-begun drag (End/drop) and clears toggle;
    // fresh plain drag stays idle.
    let (s, step) = step_moved(true, inputs(false, false, false), false, o, s);
    assert_eq!(step, GestureStep::End);
    assert_eq!(s, GestureState::default());
    let (_, step) = step_moved(true, inputs(false, false, true), false, o, s);
    assert_eq!(
        step,
        GestureStep::Idle,
        "toggle must not persist across drags"
    );
}

#[test]
fn f1_right_click_disabled_and_edge_requires_lmb() {
    // Option off: RMB edges never flip anything.
    let o = opts(false, false);
    let (s, step) = step_moved(
        true,
        inputs(false, true, true),
        false,
        o,
        GestureState::default(),
    );
    assert_eq!(step, GestureStep::Idle);
    assert!(!s.right_toggle);

    // Option on but RMB pressed BEFORE LMB: no edge while LMB held
    // (prev_right_down already true), so no toggle.
    let o = opts(true, false);
    let (s, step) = step_moved(
        true,
        inputs(false, true, false),
        false,
        o,
        GestureState::default(),
    );
    assert_eq!(step, GestureStep::Idle);
    let (s, step) = step_moved(true, inputs(false, true, true), false, o, s);
    assert_eq!(step, GestureStep::Idle);
    assert!(!s.right_toggle);
    // Release + fresh RMB edge while LMB held toggles on.
    let (s, _) = step_moved(true, inputs(false, false, true), false, o, s);
    let (s, step) = step_moved(true, inputs(false, true, true), false, o, s);
    assert_eq!(step, GestureStep::Begin);
    assert!(s.right_toggle);
}

#[test]
fn f1_escape_wins_over_toggle_and_disabled_mid_gesture() {
    let o = opts(true, false);
    // Active via toggle; Escape + simultaneous RMB edge -> EscapeCancel.
    let (s, _) = step_moved(
        true,
        inputs(false, true, true),
        false,
        o,
        GestureState::default(),
    );
    let (s, step) = step_moved(true, inputs(false, false, true), false, o, s);
    assert_eq!(step, GestureStep::Track);
    let (s, step) = step_moved(true, inputs(false, true, true), true, o, s);
    assert_eq!(step, GestureStep::EscapeCancel);
    assert_ne!(step, GestureStep::End);
    assert!(s.cancelled_until_release && !s.active);

    // Disabled mid-gesture (always mode): Cancel + latch; re-enable
    // while held stays suppressed; LMB release clears without drop.
    let oa = opts(false, true);
    let (s, _) = step_moved(
        true,
        inputs(false, false, true),
        false,
        oa,
        GestureState::default(),
    );
    let (s, step) = step_moved(false, inputs(false, false, true), false, oa, s);
    assert_eq!(step, GestureStep::Cancel);
    assert!(s.cancelled_until_release);
    let (s, step) = step_moved(true, inputs(false, false, true), false, oa, s);
    assert_eq!(step, GestureStep::Idle);
    assert_ne!(step, GestureStep::Begin);
    let (s, step) = step_moved(true, inputs(false, false, false), false, oa, s);
    assert_eq!(step, GestureStep::Idle);
    assert_eq!(s, GestureState::default());
}

#[test]
fn f1_notifier_sync_drag_snap_options_maps_modifier_vk() {
    let queue = Arc::new(NativeQueue::new());
    let notifier = NativeNotifier::new(queue.clone(), Arc::new(OnceLock::new()));
    let mut settings = crate::core::config::default_config().settings;
    settings.drag_snap_modifier = crate::core::config::DragSnapModifier::Alt;
    settings.drag_snap_right_click = true;
    settings.drag_snap_always = true;
    settings.drag_transparent_window = true;
    notifier.sync_drag_snap_options(&settings);
    let drained = queue.drain();
    assert_eq!(drained.len(), 1);
    match &drained[0] {
        NativeMessage::SetDragSnapOptions {
            modifier_vk,
            right_click,
            always,
            restore_unsnap_size,
            drag_transparent,
        } => {
            assert_eq!(*modifier_vk, VK_MENU);
            assert!(*right_click);
            assert!(*always);
            assert!(*restore_unsnap_size);
            assert!(*drag_transparent);
        }
        other => panic!("unexpected message: {other:?}"),
    }
    // Defaults map to Ctrl/false/false.
    let queue2 = Arc::new(NativeQueue::new());
    let notifier2 = NativeNotifier::new(queue2.clone(), Arc::new(OnceLock::new()));
    notifier2.sync_drag_snap_options(&crate::core::config::Settings::default());
    let drained = queue2.drain();
    match &drained[0] {
        NativeMessage::SetDragSnapOptions {
            modifier_vk,
            right_click,
            always,
            restore_unsnap_size,
            drag_transparent,
        } => {
            assert_eq!(*modifier_vk, VK_CONTROL);
            assert!(!*right_click);
            assert!(!*always);
            assert!(*restore_unsnap_size);
            assert!(!*drag_transparent);
        }
        other => panic!("unexpected message: {other:?}"),
    }
}

/* --------------------------- F6: span ------------------------------- */

fn span_inputs(modifier: bool, secondary: bool, middle: bool, left: bool) -> GestureInputs {
    GestureInputs {
        modifier_down: modifier,
        secondary_down: secondary,
        middle_down: middle,
        left_down: left,
        ..GestureInputs::default()
    }
}

#[test]
fn f6_secondary_modifier_mapping_per_trigger() {
    // Ctrl trigger -> Shift secondary; Shift/Alt triggers -> Ctrl.
    assert_eq!(secondary_vk(VK_CONTROL), VK_SHIFT);
    assert_eq!(secondary_vk(VK_SHIFT), VK_CONTROL);
    assert_eq!(secondary_vk(VK_MENU), VK_CONTROL);
}

#[test]
fn f6_secondary_modifier_engages_span_and_release_disengages() {
    let o = opts(false, false);
    // Begin with trigger held, no secondary: single-zone.
    let (s, step) = step_moved(
        true,
        span_inputs(true, false, false, true),
        false,
        o,
        GestureState::default(),
    );
    assert_eq!(step, GestureStep::Begin);
    assert!(!s.span_active && !s.span_latch);
    // Pressing the secondary modifier mid-drag engages span.
    let (s, step) = step_moved(true, span_inputs(true, true, false, true), false, o, s);
    assert_eq!(step, GestureStep::Track);
    assert!(s.span_active, "secondary held must engage span");
    // Releasing it disengages (drag continues single-zone).
    let (s, step) = step_moved(true, span_inputs(true, false, false, true), false, o, s);
    assert_eq!(step, GestureStep::Track);
    assert!(!s.span_active);
    // LMB release ends the drag and resets span state.
    let (s, step) = step_moved(true, span_inputs(true, false, false, false), false, o, s);
    assert_eq!(step, GestureStep::End);
    assert_eq!(s, GestureState::default());
}

#[test]
fn f6_middle_click_edge_toggles_span_latch() {
    let o = opts(false, false);
    let (s, step) = step_moved(
        true,
        span_inputs(true, false, false, true),
        false,
        o,
        GestureState::default(),
    );
    assert_eq!(step, GestureStep::Begin);
    // Middle-click edge while LMB held: latch on, span active even
    // without the secondary modifier.
    let (s, step) = step_moved(true, span_inputs(true, false, true, true), false, o, s);
    assert_eq!(step, GestureStep::Track);
    assert!(s.span_latch && s.span_active);
    // Holding middle: no new edge, latch stays on.
    let (s, _) = step_moved(true, span_inputs(true, false, true, true), false, o, s);
    assert!(s.span_latch);
    // Release middle, press again: second edge toggles latch off.
    let (s, _) = step_moved(true, span_inputs(true, false, false, true), false, o, s);
    assert!(s.span_latch, "latch persists while LMB held");
    let (s, _) = step_moved(true, span_inputs(true, false, true, true), false, o, s);
    assert!(!s.span_latch && !s.span_active, "second edge toggles off");
    // LMB release (middle released too) resets the latch for the
    // next drag.
    let (s, step) = step_moved(true, span_inputs(true, false, false, false), false, o, s);
    assert_eq!(step, GestureStep::End);
    assert_eq!(s, GestureState::default());
}

#[test]
fn f6_middle_edge_without_lmb_does_not_toggle() {
    let o = opts(false, false);
    // Middle pressed before LMB: prev_middle_down already true when
    // LMB goes down, so no edge fires during the drag.
    let (s, step) = step_moved(
        true,
        span_inputs(true, false, true, false),
        false,
        o,
        GestureState::default(),
    );
    assert_eq!(step, GestureStep::Idle);
    assert!(!s.span_latch);
    let (s, step) = step_moved(true, span_inputs(true, false, true, true), false, o, s);
    assert_eq!(step, GestureStep::Begin);
    assert!(!s.span_latch, "stale middle press must not toggle");
}

#[test]
fn f6_anchor_fallback_and_union_helpers() {
    // Span engaged with no hover: no anchor, no union (single-zone).
    assert_eq!(next_span_anchor(None, None, true), None);
    assert_eq!(
        span_union_for(
            None,
            Some(Rect {
                x: 0,
                y: 0,
                w: 10,
                h: 10
            })
        ),
        None
    );
    assert_eq!(
        span_union_for(
            Some(Rect {
                x: 0,
                y: 0,
                w: 10,
                h: 10
            }),
            None
        ),
        None
    );
    // First hover becomes the anchor and sticks while span is active.
    assert_eq!(next_span_anchor(None, Some(3), true), Some(3));
    assert_eq!(next_span_anchor(Some(3), Some(5), true), Some(3));
    // Disengaging clears the anchor.
    assert_eq!(next_span_anchor(Some(3), Some(5), false), None);
    // Union is the bounding box of anchor + hover.
    let a = Rect {
        x: 0,
        y: 0,
        w: 100,
        h: 100,
    };
    let b = Rect {
        x: 100,
        y: 0,
        w: 100,
        h: 100,
    };
    assert_eq!(
        span_union_for(Some(a), Some(b)),
        Some(Rect {
            x: 0,
            y: 0,
            w: 200,
            h: 100
        })
    );
}

#[test]
fn f6_resize_cursor_suppresses_snap_entirely() {
    let o = opts(false, false);
    let resize = GestureInputs {
        resize_cursor: true,
        ..span_inputs(true, false, false, true)
    };
    // Resize drag from the start: never Begin, latched until release.
    let (s, step) = step_moved(true, resize, false, o, GestureState::default());
    assert_eq!(step, GestureStep::Idle);
    assert!(!s.active && s.cancelled_until_release);
    // Cursor changes shape mid-hold: still suppressed (latched).
    let (s, step) = step_moved(true, span_inputs(true, false, false, true), false, o, s);
    assert_eq!(step, GestureStep::Idle);
    assert!(!s.active);
    // Release clears; a fresh non-resize drag begins normally.
    let (s, step) = step_moved(true, span_inputs(true, false, false, false), false, o, s);
    assert_eq!(step, GestureStep::Idle);
    assert_eq!(s, GestureState::default());
    let (_, step) = step_moved(true, span_inputs(true, false, false, true), false, o, s);
    assert_eq!(step, GestureStep::Begin);

    // Resize cursor appearing mid-drag cancels without a drop.
    let (s, _) = step_moved(
        true,
        span_inputs(true, false, false, true),
        false,
        o,
        GestureState::default(),
    );
    assert!(s.active);
    let (s, step) = step_moved(true, resize, false, o, s);
    assert_eq!(step, GestureStep::Cancel);
    assert_ne!(step, GestureStep::End, "resize cancel must not drop");
    assert!(s.cancelled_until_release && !s.active);
}

#[test]
fn f6_escape_still_cancels_span_drag_without_drop() {
    let o = opts(false, false);
    let (s, _) = step_moved(
        true,
        span_inputs(true, true, false, true),
        false,
        o,
        GestureState::default(),
    );
    assert!(s.active && s.span_active);
    let (s, step) = step_moved(true, span_inputs(true, true, false, true), true, o, s);
    assert_eq!(step, GestureStep::EscapeCancel);
    assert_ne!(step, GestureStep::End);
    assert!(s.cancelled_until_release && !s.active);
}

/* --------------------- B1: movement threshold --------------------- */

#[test]
fn b1_click_without_move_never_begins_or_drops_in_any_mode() {
    // Direct super::super::gesture::gesture_step calls with explicit cursor/threshold:
    // a plain click (LMB down, no movement, release) must stay Idle
    // in normal, always and right-click modes — never Begin, never End.
    for (name, o) in [
        ("normal", opts(false, false)),
        ("always", opts(false, true)),
        ("right-click", opts(true, false)),
    ] {
        // Normal/always: LMB held at the anchor, then released.
        // Right-click mode needs the RMB toggle edge to engage snap;
        // that is covered separately below — here the plain click
        // (no RMB) is idle in every mode.
        let held = if name == "always" {
            inputs(false, false, true)
        } else {
            inputs(true, false, true)
        };
        let (s, step) = super::super::gesture::gesture_step(
            true,
            held,
            false,
            o,
            GestureState::default(),
            (500, 500),
            4,
        );
        assert_eq!(step, GestureStep::Idle, "{name}: click must not Begin");
        assert!(!s.active, "{name}: click must not activate");
        assert_eq!(s.down_pos, Some((500, 500)), "{name}: anchor recorded");
        // Still held, still no movement: still Idle.
        let (s, step) = super::super::gesture::gesture_step(true, held, false, o, s, (500, 500), 4);
        assert_eq!(step, GestureStep::Idle, "{name}: held click stays Idle");
        // Release: Idle, never End (no drop), state reset.
        let released = GestureInputs {
            left_down: false,
            ..held
        };
        let (s, step) =
            super::super::gesture::gesture_step(true, released, false, o, s, (500, 500), 4);
        assert_eq!(
            step,
            GestureStep::Idle,
            "{name}: click release must not drop"
        );
        assert_ne!(step, GestureStep::End);
        assert_eq!(s, GestureState::default());
    }
}

#[test]
fn b1_movement_beyond_threshold_begins_on_either_axis() {
    let o = opts(false, true); // always mode: the B1 regression mode
    let held = inputs(false, false, true);
    // Anchor at (500,500).
    let (s, step) = super::super::gesture::gesture_step(
        true,
        held,
        false,
        o,
        GestureState::default(),
        (500, 500),
        4,
    );
    assert_eq!(step, GestureStep::Idle);
    // Exactly at threshold (4px) on x: not > threshold, no Begin.
    let (s, step) = super::super::gesture::gesture_step(true, held, false, o, s, (504, 500), 4);
    assert_eq!(step, GestureStep::Idle, "4px == threshold must not Begin");
    assert!(!s.active);
    // Beyond threshold on x: Begin.
    let (s, step) = super::super::gesture::gesture_step(true, held, false, o, s, (505, 500), 4);
    assert_eq!(step, GestureStep::Begin, "5px on x must Begin");
    assert!(s.active);
    // Once active, moving back to the anchor still Tracks (stays
    // active until release/snap-off), and release Ends with a drop.
    let (s, step) = super::super::gesture::gesture_step(true, held, false, o, s, (500, 500), 4);
    assert_eq!(step, GestureStep::Track, "active gesture must stay active");
    let released = GestureInputs {
        left_down: false,
        ..held
    };
    let (s, step) = super::super::gesture::gesture_step(true, released, false, o, s, (500, 500), 4);
    assert_eq!(step, GestureStep::End);
    assert_eq!(s, GestureState::default());

    // Y axis alone beyond threshold also Begins (normal mode).
    let o = opts(false, false);
    let held = inputs(true, false, true);
    let (s, _) = super::super::gesture::gesture_step(
        true,
        held,
        false,
        o,
        GestureState::default(),
        (500, 500),
        4,
    );
    let (s, step) = super::super::gesture::gesture_step(true, held, false, o, s, (500, 506), 4);
    assert_eq!(step, GestureStep::Begin, "6px on y must Begin");
    assert!(s.active);
    // Negative direction beyond threshold also Begins.
    let (s, _) = super::super::gesture::gesture_step(
        true,
        held,
        false,
        o,
        GestureState::default(),
        (500, 500),
        4,
    );
    let (_, step) = super::super::gesture::gesture_step(true, held, false, o, s, (494, 500), 4);
    assert_eq!(step, GestureStep::Begin, "-6px on x must Begin");
}

#[test]
fn b1_threshold_applies_after_snap_engages_mid_drag() {
    // LMB goes down (snap off in normal mode), cursor moves a lot,
    // then the modifier engages snap: down_pos was anchored at the
    // LMB-down edge, so the already-moved cursor Begins immediately.
    let o = opts(false, false);
    let (s, step) = super::super::gesture::gesture_step(
        true,
        inputs(false, false, true),
        false,
        o,
        GestureState::default(),
        (100, 100),
        4,
    );
    assert_eq!(step, GestureStep::Idle);
    assert_eq!(s.down_pos, Some((100, 100)));
    let (s, step) = super::super::gesture::gesture_step(
        true,
        inputs(false, false, true),
        false,
        o,
        s,
        (300, 100),
        4,
    );
    assert_eq!(step, GestureStep::Idle, "snap still off: no Begin");
    let (s, step) = super::super::gesture::gesture_step(
        true,
        inputs(true, false, true),
        false,
        o,
        s,
        (300, 100),
        4,
    );
    assert_eq!(step, GestureStep::Begin, "already moved past threshold");
    assert!(s.active);
}

#[test]
fn b1_own_pid_guard_skips_only_own_windows() {
    assert!(is_own_pid(4242, 4242), "own window must be skipped");
    assert!(!is_own_pid(4243, 4242), "other windows must not be skipped");
    assert!(!is_own_pid(0, 4242), "failed pid query must not skip");
    assert!(
        !is_own_pid(4242, 0),
        "zero own pid never matches a real window"
    );
}
